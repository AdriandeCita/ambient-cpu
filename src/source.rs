//! Metric sources (SPEC §3). Both produce the same `Metrics` contract; event fields are
//! deltas since the previous poll.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use crate::dsp::Rng;
use crate::netlink::Netlink;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkEvent {
    Up,
    Down,
}

impl LinkEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkEvent::Up => "up",
            LinkEvent::Down => "down",
        }
    }
}

/// One poll's metrics (the metrics dict contract of SPEC §5).
#[derive(Clone, Default, Debug)]
pub struct Metrics {
    pub cpu: f64,
    pub cores: Option<Vec<f64>>,
    pub ctxt: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_pps: f64,
    pub tx_pps: f64,
    pub conns: u64,
    pub retrans: u64,
    pub link_event: Option<LinkEvent>,
    pub link_iface: Option<String>,
    pub iface: Option<String>,
}

// --------------------------------------------------------------------------- procfs / sysfs

/// A procfs/sysfs file kept open and re-read from offset 0 with pread: the kernel regenerates
/// the content on every read, and we skip the path lookup and open/close per poll.
pub struct ProcFile {
    path: String,
    file: Option<File>,
    buf: Vec<u8>,
    len: usize,
}

impl ProcFile {
    pub fn new(path: impl Into<String>) -> Self {
        ProcFile { path: path.into(), file: None, buf: vec![0; 4096], len: 0 }
    }

    fn read_at_0(&mut self) -> io::Result<()> {
        let f = match &self.file {
            Some(f) => f,
            None => self.file.insert(File::open(&self.path)?),
        };
        // procfs/sysfs files are generated whole on each read, and a read returns all of it that
        // fits; a short read means end of file. Reading on to get a 0 would cost a second
        // syscall, and a read at offset > 0 makes the kernel generate the whole file again.
        self.len = 0;
        loop {
            match f.read_at(&mut self.buf[self.len..], self.len as u64)? {
                0 => return Ok(()),
                k => self.len += k,
            }
            if self.len < self.buf.len() {
                return Ok(());
            }
            self.buf.resize(self.buf.len() * 2, 0); // filled the buffer: there may be more
        }
    }

    /// The file's current content. On error the file is reopened once (an interface may have
    /// been re-created under the same name).
    pub fn read(&mut self) -> Option<&str> {
        if self.read_at_0().is_err() {
            self.file = None;
            if self.read_at_0().is_err() {
                self.file = None;
                return None;
            }
        }
        std::str::from_utf8(&self.buf[..self.len]).ok()
    }
}

/// (busy, total) jiffies.
type Pair = (u64, u64);

pub struct Stat {
    pub total: Pair,
    pub cores: Vec<Pair>,
    pub ctxt: u64,
}

pub fn parse_stat(text: Option<&str>) -> Stat {
    let mut st = Stat { total: (0, 0), cores: Vec::new(), ctxt: 0 };
    for line in text.unwrap_or("").lines() {
        if line.starts_with("cpu") {
            let mut it = line.split_ascii_whitespace();
            let name = it.next().unwrap_or("");
            let mut v = [0u64; 8]; // user nice system idle iowait irq softirq steal
            for (slot, f) in v.iter_mut().zip(it) {
                *slot = f.parse().unwrap_or(0);
            }
            let total: u64 = v.iter().sum();
            let pair = (total - v[3] - v[4], total);
            if name == "cpu" {
                st.total = pair;
            } else {
                st.cores.push(pair);
            }
        } else if let Some(rest) = line.strip_prefix("ctxt ") {
            st.ctxt = rest.trim().parse().unwrap_or(0);
        }
    }
    st
}

pub fn default_iface() -> Option<String> {
    let mut best: Option<(String, i64)> = None;
    if let Ok(s) = fs::read_to_string("/proc/net/route") {
        for line in s.lines().skip(1) {
            let p: Vec<&str> = line.split_ascii_whitespace().collect();
            if p.len() < 7 || p[1] != "00000000" {
                continue;
            }
            if u32::from_str_radix(p[3], 16).unwrap_or(0) & 1 == 0 {
                continue; // RTF_UP
            }
            let metric: i64 = p[6].parse().unwrap_or(i64::MAX);
            if best.as_ref().is_none_or(|b| metric < b.1) {
                best = Some((p[0].to_string(), metric));
            }
        }
    }
    if let Some((name, _)) = best {
        return Some(name);
    }
    // IPv6-only or no default route: first interface backed by a device
    let mut names = list_ifaces();
    names.sort();
    names.into_iter().find(|n| n != "lo" && Path::new(&format!("/sys/class/net/{n}/device")).exists())
}

fn list_ifaces() -> Vec<String> {
    let Ok(dir) = fs::read_dir("/sys/class/net") else { return Vec::new() };
    dir.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect()
}

/// rx_bytes, rx_packets, tx_bytes, tx_packets
fn parse_netdev(text: &str, iface: &str) -> Option<[u64; 4]> {
    for line in text.lines() {
        let Some((name, data)) = line.split_once(':') else { continue };
        if name.trim() == iface {
            let mut v = [0u64; 10];
            let mut k = 0;
            for (slot, x) in v.iter_mut().zip(data.split_ascii_whitespace()) {
                *slot = x.parse().unwrap_or(0);
                k += 1;
            }
            return (k == 10).then_some([v[0], v[1], v[8], v[9]]);
        }
    }
    None
}

/// (ActiveOpens + PassiveOpens, RetransSegs)
fn parse_tcp(text: &str) -> Option<(u64, u64)> {
    let mut tcp = text.lines().filter(|l| l.starts_with("Tcp:"));
    let (head, vals) = (tcp.next()?, tcp.next()?);
    let mut opens = 0;
    let mut retrans = None;
    for (k, v) in head.split_ascii_whitespace().zip(vals.split_ascii_whitespace()).skip(1) {
        let v: u64 = v.parse().ok()?;
        match k {
            "ActiveOpens" | "PassiveOpens" => opens += v,
            "RetransSegs" => retrans = Some(v),
            _ => {}
        }
    }
    Some((opens, retrans?))
}

/// Carrier state of every interface except lo (physical, VPN, Docker veth/bridges...).
/// An interface that is admin-down or unreadable counts as down.
fn scan_links(carriers: &mut HashMap<String, ProcFile>) -> BTreeMap<String, bool> {
    let names: Vec<String> = list_ifaces().into_iter().filter(|n| n != "lo").collect();
    carriers.retain(|n, _| names.contains(n)); // close files of vanished interfaces
    names
        .into_iter()
        .map(|n| {
            let f = carriers.entry(n.clone()).or_insert_with(|| ProcFile::new(format!("/sys/class/net/{n}/carrier")));
            let up = f.read().is_some_and(|s| s.trim() == "1");
            (n, up)
        })
        .collect()
}

// --------------------------------------------------------------------------- live

/// Main-thread CPU time between marks, for --debug.
struct Lap {
    on: bool,
    t: f64,
    acc: [f64; 5],
}

impl Lap {
    fn new(on: bool) -> Self {
        Lap { on, t: if on { crate::sys::thread_time() } else { 0.0 }, acc: [0.0; 5] }
    }

    fn mark(&mut self, i: usize) {
        if self.on {
            let t = crate::sys::thread_time();
            self.acc[i] += t - self.t;
            self.t = t;
        }
    }
}

pub struct LiveSource {
    fixed_iface: bool,
    want_net: bool,
    pub iface: Option<String>,
    last_detect: Instant,
    prev_stat: Stat,
    stat_t: Instant,
    polls: u64,
    cpu: (f64, Option<Vec<f64>>, f64), // last cpu, cores, ctxt rates, repeated between /proc/stat reads
    prev_t: Instant,
    prev_net: Option<[u64; 6]>,
    links: BTreeMap<String, bool>,
    last_link_scan: Instant,
    link_queue: VecDeque<(LinkEvent, String)>, // at most one event per poll goes out
    stat: ProcFile,
    netdev: ProcFile,
    snmp: ProcFile,
    carriers: HashMap<String, ProcFile>,
    nl: Option<Netlink>, // interface counters and link events; None = procfs/sysfs fallback
    prof: Option<[f64; 5]>,
}

const LINK_SCAN: f64 = 0.25; // seconds between carrier scans of all interfaces
/// /proc/stat is the most expensive read; CPU is smoothed over >= 0.6 s, so ~6 Hz is plenty.
const STAT_EVERY: u64 = 4; // polls (blocks)

impl LiveSource {
    pub fn new(iface: Option<String>, want_net: bool, netlink: bool, profile: bool) -> Self {
        let mut stat = ProcFile::new("/proc/stat");
        let fixed_iface = iface.is_some();
        let iface = if want_net { iface.or_else(default_iface) } else { None };
        let prev_stat = parse_stat(stat.read());
        let now = Instant::now();
        let mut s = LiveSource {
            fixed_iface,
            want_net,
            iface,
            last_detect: now,
            prev_stat,
            stat_t: now,
            polls: 0,
            cpu: (0.0, None, 0.0),
            prev_t: now,
            prev_net: None,
            links: BTreeMap::new(),
            last_link_scan: now,
            link_queue: VecDeque::new(),
            stat,
            netdev: ProcFile::new("/proc/net/dev"),
            snmp: ProcFile::new("/proc/net/snmp"),
            carriers: HashMap::new(),
            nl: if want_net && netlink { Netlink::open().ok() } else { None },
            prof: profile.then_some([0.0; 5]),
        };
        s.prev_net = s.net_snapshot(&mut Lap::new(false));
        if want_net {
            s.links = s.all_links();
        }
        s
    }

    /// Re-baseline every counter, e.g. after a pause, so the pause doesn't come out as one
    /// burst of connections, retransmits and link changes.
    pub fn reset(&mut self) {
        let now = Instant::now();
        self.prev_stat = parse_stat(self.stat.read());
        self.prev_t = now;
        self.stat_t = now;
        self.polls = 0;
        self.prev_net = self.net_snapshot(&mut Lap::new(false));
        self.link_queue.clear();
        if self.want_net {
            if let Some(nl) = &mut self.nl {
                let _ = nl.link_changes(); // drop what happened while paused
            }
            self.links = self.all_links();
            self.last_link_scan = now;
        }
    }

    /// Whether interface data comes from netlink (else /proc/net/dev and /sys carrier files).
    pub fn uses_netlink(&self) -> bool {
        self.nl.is_some()
    }

    /// Up/down state of every interface except lo.
    fn all_links(&mut self) -> BTreeMap<String, bool> {
        self.nl.as_mut().and_then(|nl| nl.dump_links()).unwrap_or_else(|| scan_links(&mut self.carriers))
    }

    /// Queue one event per interface whose state differs between `self.links` and `cur`.
    /// Appearing with carrier = up, vanishing while up = down.
    fn diff_links(&mut self, cur: BTreeMap<String, bool>) {
        let names: BTreeSet<&String> = cur.keys().chain(self.links.keys()).collect();
        for name in names {
            let was = self.links.get(name).copied().unwrap_or(false);
            let is_up = cur.get(name).copied().unwrap_or(false);
            if was != is_up {
                self.link_queue.push_back((if is_up { LinkEvent::Up } else { LinkEvent::Down }, name.clone()));
            }
        }
        self.links = cur;
    }

    pub fn ncores(&self) -> usize {
        self.prev_stat.cores.len()
    }

    fn net_snapshot(&mut self, lap: &mut Lap) -> Option<[u64; 6]> {
        let iface = self.iface.as_deref()?;
        let dev = match &mut self.nl {
            Some(nl) => nl.link_stats(iface),
            None => self.netdev.read().and_then(|t| parse_netdev(t, iface)),
        };
        lap.mark(3);
        let (conns, retrans) = self.snmp.read().and_then(parse_tcp).unwrap_or((0, 0));
        lap.mark(4);
        let dev = dev?;
        Some([dev[0], dev[1], dev[2], dev[3], conns, retrans])
    }

    /// With profiling on (--debug), main-thread seconds spent per source since the last call:
    /// /proc/stat, default route, link events, interface counters, /proc/net/snmp.
    pub fn take_profile(&mut self) -> Option<[f64; 5]> {
        self.prof.as_mut().map(std::mem::take)
    }

    pub fn poll(&mut self, m: &mut Metrics) {
        let mut lap = Lap::new(self.prof.is_some());
        self.poll_inner(m, &mut lap);
        if let Some(p) = &mut self.prof {
            p.iter_mut().zip(lap.acc).for_each(|(a, b)| *a += b);
        }
    }

    fn poll_inner(&mut self, m: &mut Metrics, lap: &mut Lap) {
        let now = Instant::now();
        let dt = now.duration_since(self.prev_t).as_secs_f64().max(1e-3);
        self.prev_t = now;
        *m = Metrics { iface: self.iface.clone(), ..Metrics::default() };

        if self.polls.is_multiple_of(STAT_EVERY) {
            let st = parse_stat(self.stat.read());
            let (p, c) = (&self.prev_stat, &st);
            let stat_dt = now.duration_since(self.stat_t).as_secs_f64().max(1e-3);
            self.stat_t = now;
            let mut cpu = 0.0;
            if c.total.1 > p.total.1 {
                cpu = c.total.0.saturating_sub(p.total.0) as f64 / (c.total.1 - p.total.1) as f64;
            }
            let cores = (c.cores.len() == p.cores.len()).then(|| {
                c.cores.iter().zip(&p.cores)
                    .map(|(&(b, t), &(pb, pt))| if t > pt { b.saturating_sub(pb) as f64 / (t - pt) as f64 } else { 0.0 })
                    .collect()
            });
            self.cpu = (cpu, cores, c.ctxt.saturating_sub(p.ctxt) as f64 / stat_dt);
            self.prev_stat = st;
        }
        lap.mark(0);
        self.polls += 1;
        (m.cpu, m.ctxt) = (self.cpu.0, self.cpu.2);
        m.cores.clone_from(&self.cpu.1);

        if !self.want_net {
            return;
        }
        if !self.fixed_iface && now.duration_since(self.last_detect).as_secs_f64() > 5.0 {
            self.last_detect = now;
            let new = default_iface();
            if new != self.iface {
                self.iface = new;
                self.prev_net = None;
                m.iface = self.iface.clone();
            }
        }
        lap.mark(1);

        // Link events on all interfaces: netlink notifications, collected every 4th block
        // (<= ~170 ms late; each check is a syscall), or a carrier scan every 0.25 s.
        if let Some(nl) = self.nl.as_mut().filter(|_| self.polls % STAT_EVERY == STAT_EVERY / 2) {
            match nl.link_changes() {
                Some(changes) => {
                    for (name, up, deleted) in changes {
                        let was = self.links.get(&name).copied().unwrap_or(false);
                        if was != up {
                            self.link_queue.push_back((if up { LinkEvent::Up } else { LinkEvent::Down }, name.clone()));
                        }
                        if deleted {
                            self.links.remove(&name);
                        } else {
                            self.links.insert(name, up);
                        }
                    }
                }
                None => {
                    let cur = self.all_links(); // notifications were dropped: resync
                    self.diff_links(cur);
                }
            }
        } else if self.nl.is_none() && now.duration_since(self.last_link_scan).as_secs_f64() >= LINK_SCAN {
            self.last_link_scan = now;
            let cur = scan_links(&mut self.carriers);
            self.diff_links(cur);
        }
        lap.mark(2);
        if let Some((ev, name)) = self.link_queue.pop_front() {
            m.link_event = Some(ev);
            m.link_iface = Some(name);
        }

        if self.iface.is_none() {
            return;
        }
        let snap = self.net_snapshot(lap);
        if let (Some(s), Some(p)) = (snap, self.prev_net) {
            let d: Vec<u64> = s.iter().zip(&p).map(|(a, b)| a.saturating_sub(*b)).collect(); // counter reset -> 0
            m.rx_bps = d[0] as f64 / dt;
            m.rx_pps = d[1] as f64 / dt;
            m.tx_bps = d[2] as f64 / dt;
            m.tx_pps = d[3] as f64 / dt;
            m.conns = d[4];
            m.retrans = d[5];
        }
        self.prev_net = snap;
    }
}

// --------------------------------------------------------------------------- simulation

/// Scripted 60 s scenario for demos and tuning without loading the machine.
///    0-8 idle + light browsing | 8-24 CPU ramps to 100%, download from 14 s
///    24-32 full load, retransmits ~28 s | 32-42 one core pinned, upload
///    ~46 s connection storm | 52-55 link down then up | rest idle
pub struct SimSource {
    pub n: usize,
    t: f64,
    burst: f64,
    rng: Rng,
}

impl SimSource {
    pub fn new(rng: Rng) -> Self {
        SimSource { n: 8, t: 0.0, burst: 0.0, rng }
    }

    pub fn poll(&mut self, dt: f64, m: &mut Metrics) {
        self.t += dt;
        let t = self.t;
        let rng = &mut self.rng;
        let base: Vec<f64> = (0..self.n).map(|_| (0.05 + 0.03 * rng.normal()).clamp(0.0, 1.0)).collect();
        let cores: Vec<f64> = if (8.0..24.0).contains(&t) {
            base.iter().map(|b| (b + (t - 8.0) / 16.0 * (0.95 + 0.05 * rng.normal())).clamp(0.0, 1.0)).collect()
        } else if (24.0..32.0).contains(&t) {
            (0..self.n).map(|_| (0.97 + 0.03 * rng.normal()).clamp(0.0, 1.0)).collect()
        } else if (32.0..42.0).contains(&t) {
            let mut c = base;
            c[2] = 1.0;
            c
        } else {
            base
        };
        let cpu = cores.iter().sum::<f64>() / self.n as f64;
        let mut ctxt = if (32.0..42.0).contains(&t) { 1.8e4 } else { 6e3 + cpu * 2.5e5 };
        ctxt *= (0.15 * rng.normal()).exp();

        let mut rx = 1.5e3 * (0.5 * rng.normal()).exp();
        let mut tx = 800.0 * (0.5 * rng.normal()).exp();
        if t < 8.0 || (46.0 < t && t < 52.0) {
            // browsing: random bursts
            if rng.uniform() < 0.06 {
                self.burst = 0.4;
            }
            if self.burst > 0.0 {
                self.burst -= dt;
                rx += 4e5 * rng.normal().exp();
                tx += 2e4 * rng.normal().exp();
            }
        }
        if (14.0..26.0).contains(&t) {
            rx += 3e7 * (0.8 + 0.2 * rng.uniform());
            tx += 6e5;
        }
        if (34.0..44.0).contains(&t) {
            tx += 3e6 * (0.8 + 0.2 * rng.uniform());
            rx += 8e4;
        }
        if (52.0..55.0).contains(&t) {
            rx = 0.0;
            tx = 0.0;
        }
        let mut conns = rng.poisson(0.3 * dt);
        if (5.0..6.0).contains(&t) {
            conns += rng.poisson(12.0 * dt);
        }
        if (46.0..47.5).contains(&t) {
            conns += rng.poisson(25.0 * dt);
        }
        let retrans = if (28.0..28.1).contains(&t) || (29.5..29.6).contains(&t) { rng.poisson(40.0 * dt / 0.1) } else { 0 };
        let mut ev = None;
        if t - dt < 52.0 && 52.0 <= t {
            ev = Some(LinkEvent::Down);
        }
        if t - dt < 55.0 && 55.0 <= t {
            ev = Some(LinkEvent::Up);
        }
        *m = Metrics {
            cpu,
            cores: Some(cores),
            ctxt,
            rx_bps: rx,
            tx_bps: tx,
            rx_pps: rx / 1200.0,
            tx_pps: tx / 900.0,
            conns,
            retrans,
            link_event: ev,
            link_iface: ev.map(|_| "sim0".to_string()),
            iface: Some("sim0".to_string()),
        };
    }
}
