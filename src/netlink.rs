//! rtnetlink (NETLINK_ROUTE) for the network layer's interface data, through plain libc calls:
//! - per-interface counters: one RTM_GETSTATS request filtered to IFLA_STATS_LINK_64, answered
//!   with just the binary counters, instead of the kernel formatting /proc/net/dev for every
//!   interface;
//! - link state: a socket subscribed to RTMGRP_LINK, so carrier changes arrive as messages
//!   instead of scanning /sys/class/net/*/carrier.
//!
//! Link "up" means administratively up (IFF_UP) with carrier (IFF_LOWER_UP), the same as a
//! readable carrier file reading 1. LiveSource falls back to procfs/sysfs if this can't open.

use std::collections::BTreeMap;
use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

extern "C" {
    fn socket(domain: c_int, ty: c_int, proto: c_int) -> c_int;
    fn bind(fd: c_int, addr: *const c_void, len: u32) -> c_int;
    fn send(fd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
    fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    fn if_nametoindex(name: *const std::ffi::c_char) -> u32;
}

const AF_NETLINK: c_int = 16;
const SOCK_RAW: c_int = 3;
const SOCK_NONBLOCK: c_int = 0o4000;
const SOCK_CLOEXEC: c_int = 0o2000000;
const NETLINK_ROUTE: c_int = 0;
const RTMGRP_LINK: u32 = 1;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_NEWSTATS: u16 = 92;
const RTM_GETSTATS: u16 = 94;
const IFLA_STATS_LINK_64: u16 = 1;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;

const IFLA_IFNAME: u16 = 3;
const IFF_UP: u32 = 0x1;
const IFF_LOWER_UP: u32 = 0x10000;

const ENOBUFS: i32 = 105;

#[repr(C)]
struct SockaddrNl {
    family: u16,
    pad: u16,
    pid: u32,
    groups: u32,
}

fn open_socket(groups: u32, nonblock: bool) -> io::Result<OwnedFd> {
    let ty = SOCK_RAW | SOCK_CLOEXEC | if nonblock { SOCK_NONBLOCK } else { 0 };
    let fd = unsafe { socket(AF_NETLINK, ty, NETLINK_ROUTE) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let sa = SockaddrNl { family: AF_NETLINK as u16, pad: 0, pid: 0, groups };
    let r = unsafe { bind(fd.as_raw_fd(), &sa as *const SockaddrNl as *const c_void, std::mem::size_of::<SockaddrNl>() as u32) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_ne_bytes([b[i], b[i + 1]])
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes(b[i..i + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_ne_bytes(b[i..i + 8].try_into().unwrap())
}

/// Netlink messages in a buffer: (type, payload).
fn messages(buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut off = 0;
    std::iter::from_fn(move || {
        if off + 16 > buf.len() {
            return None;
        }
        let len = u32_at(buf, off) as usize;
        if len < 16 || off + len > buf.len() {
            return None;
        }
        let item = (u16_at(buf, off + 4), &buf[off + 16..off + len]);
        off += align4(len);
        Some(item)
    })
}

struct Link {
    name: String,
    up: bool,
}

/// Parse an RTM_NEWLINK / RTM_DELLINK payload (ifinfomsg + attributes).
fn parse_link(p: &[u8]) -> Option<Link> {
    if p.len() < 16 {
        return None;
    }
    let flags = u32_at(p, 8);
    let mut name = None;
    let mut off = 16;
    while off + 4 <= p.len() {
        let len = u16_at(p, off) as usize;
        if len < 4 || off + len > p.len() {
            break;
        }
        let data = &p[off + 4..off + len];
        if u16_at(p, off + 2) & 0x3fff == IFLA_IFNAME {
            name = Some(String::from_utf8_lossy(data.split(|&c| c == 0).next()?).into_owned());
        }
        off += align4(len);
    }
    Some(Link { name: name?, up: flags & IFF_UP != 0 && flags & IFF_LOWER_UP != 0 })
}

pub struct Netlink {
    req: OwnedFd,
    events: OwnedFd,
    seq: u32,
    buf: Vec<u8>,
    index: Option<(String, u32)>, // cached interface index for link_stats
}

impl Netlink {
    /// Subscribes to link events first, so nothing is missed before the caller's first dump.
    pub fn open() -> io::Result<Netlink> {
        let events = open_socket(RTMGRP_LINK, true)?;
        let req = open_socket(0, false)?;
        Ok(Netlink { req, events, seq: 0, buf: vec![0; 64 << 10], index: None })
    }

    fn request(&mut self, flags: u16, name: Option<&str>) -> io::Result<()> { // RTM_GETLINK
        self.seq = self.seq.wrapping_add(1);
        let mut m = Vec::with_capacity(64);
        m.extend_from_slice(&0u32.to_ne_bytes()); // length, patched below
        m.extend_from_slice(&RTM_GETLINK.to_ne_bytes());
        m.extend_from_slice(&(NLM_F_REQUEST | flags).to_ne_bytes());
        m.extend_from_slice(&self.seq.to_ne_bytes());
        m.extend_from_slice(&0u32.to_ne_bytes()); // pid: kernel
        m.extend_from_slice(&[0u8; 16]); // ifinfomsg: AF_UNSPEC, index 0 = look up by name
        if let Some(name) = name {
            let alen = 4 + name.len() + 1;
            m.extend_from_slice(&(alen as u16).to_ne_bytes());
            m.extend_from_slice(&IFLA_IFNAME.to_ne_bytes());
            m.extend_from_slice(name.as_bytes());
            m.push(0);
            m.resize(align4(m.len()), 0);
        }
        let len = m.len() as u32;
        m[..4].copy_from_slice(&len.to_ne_bytes());
        let r = unsafe { send(self.req.as_raw_fd(), m.as_ptr() as *const c_void, m.len(), 0) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn recv(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
        let r = unsafe { recv(fd.as_raw_fd(), buf.as_mut_ptr() as *mut c_void, buf.len(), 0) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r as usize) }
    }

    fn ifindex(&mut self, name: &str) -> Option<u32> {
        if let Some((n, i)) = &self.index {
            if n == name {
                return Some(*i);
            }
        }
        let c = std::ffi::CString::new(name).ok()?;
        let i = unsafe { if_nametoindex(c.as_ptr()) };
        if i == 0 {
            return None;
        }
        self.index = Some((name.to_string(), i));
        Some(i)
    }

    /// Counters of one interface: rx_bytes, rx_packets, tx_bytes, tx_packets.
    /// RTM_GETSTATS filtered to IFLA_STATS_LINK_64 returns just the counters (~200 bytes),
    /// where RTM_GETLINK would build the whole interface description.
    pub fn link_stats(&mut self, name: &str) -> Option<[u64; 4]> {
        for _ in 0..2 {
            let index = self.ifindex(name)?;
            self.seq = self.seq.wrapping_add(1);
            let mut m = [0u8; 28];
            m[..4].copy_from_slice(&28u32.to_ne_bytes());
            m[4..6].copy_from_slice(&RTM_GETSTATS.to_ne_bytes());
            m[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
            m[8..12].copy_from_slice(&self.seq.to_ne_bytes());
            // if_stats_msg: family 0, pads, ifindex, filter_mask = IFLA_STATS_LINK_64 only
            m[20..24].copy_from_slice(&index.to_ne_bytes());
            m[24..28].copy_from_slice(&(1u32 << (IFLA_STATS_LINK_64 - 1)).to_ne_bytes());
            let r = unsafe { send(self.req.as_raw_fd(), m.as_ptr() as *const c_void, m.len(), 0) };
            if r < 0 {
                return None;
            }
            let n = Self::recv(&self.req, &mut self.buf).ok()?;
            let (ty, p) = messages(&self.buf[..n]).next()?;
            if ty != RTM_NEWSTATS {
                self.index = None; // ENODEV: interface re-created under a new index, look it up again
                continue;
            }
            let mut off = 12; // after if_stats_msg
            while off + 4 <= p.len() {
                let len = u16_at(p, off) as usize;
                if len < 4 || off + len > p.len() {
                    break;
                }
                if u16_at(p, off + 2) & 0x3fff == IFLA_STATS_LINK_64 && len >= 4 + 32 {
                    let d = &p[off + 4..];
                    // rtnl_link_stats64: rx_packets, tx_packets, rx_bytes, tx_bytes, ...
                    return Some([u64_at(d, 16), u64_at(d, 0), u64_at(d, 24), u64_at(d, 8)]);
                }
                off += align4(len);
            }
            return None;
        }
        None
    }

    /// Up/down state of every interface except lo.
    pub fn dump_links(&mut self) -> Option<BTreeMap<String, bool>> {
        self.request(NLM_F_DUMP, None).ok()?;
        let mut links = BTreeMap::new();
        loop {
            let n = Self::recv(&self.req, &mut self.buf).ok()?;
            for (ty, p) in messages(&self.buf[..n]) {
                match ty {
                    NLMSG_DONE => return Some(links),
                    NLMSG_ERROR => return None,
                    RTM_NEWLINK => {
                        if let Some(l) = parse_link(p).filter(|l| l.name != "lo") {
                            links.insert(l.name, l.up);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Link notifications received since the last call, as (name, up, deleted). None if the
    /// kernel dropped some (socket buffer overflow): the caller should dump and compare.
    pub fn link_changes(&mut self) -> Option<Vec<(String, bool, bool)>> {
        let mut out = Vec::new();
        loop {
            let n = match Self::recv(&self.events, &mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Some(out),
                Err(e) if e.raw_os_error() == Some(ENOBUFS) => {
                    while Self::recv(&self.events, &mut self.buf).is_ok() {} // discard the rest
                    return None;
                }
                Err(_) => return Some(out),
            };
            for (ty, p) in messages(&self.buf[..n]) {
                if ty == RTM_NEWLINK || ty == RTM_DELLINK {
                    if let Some(l) = parse_link(p).filter(|l| l.name != "lo") {
                        out.push((l.name, l.up && ty == RTM_NEWLINK, ty == RTM_DELLINK));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Netlink sees the same interfaces as /sys/class/net, and the same counters as /proc/net/dev.
    #[test]
    fn matches_procfs() {
        let Ok(mut nl) = Netlink::open() else { return }; // sandbox without netlink
        let links = nl.dump_links().expect("dump");
        let mut sys: Vec<String> = std::fs::read_dir("/sys/class/net").unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n != "lo").collect();
        sys.sort();
        assert_eq!(links.keys().cloned().collect::<Vec<_>>(), sys);

        let dev = std::fs::read_to_string("/proc/net/dev").unwrap();
        let lo: Vec<u64> = dev.lines().find_map(|l| l.trim_start().strip_prefix("lo:"))
            .unwrap().split_whitespace().map(|x| x.parse().unwrap()).collect();
        let s = nl.link_stats("lo").expect("lo stats");
        // counters only grow between the two reads
        assert!(s[0] >= lo[0] && s[1] >= lo[1] && s[2] >= lo[8] && s[3] >= lo[9], "{s:?} vs {lo:?}");
        assert!(s[0] - lo[0] < 1 << 20);
        assert!(nl.link_stats("no-such-if0").is_none());
        assert!(nl.link_changes().is_some());
    }

    /// Cost per read, netlink vs procfs: `cargo test --release netlink_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn netlink_cost() {
        let mut nl = Netlink::open().unwrap();
        let iface = crate::source::default_iface().unwrap_or("lo".into());
        let t = std::time::Instant::now();
        for _ in 0..5000 {
            nl.link_stats(&iface).unwrap();
        }
        println!("netlink link_stats({iface}): {:.1} µs", t.elapsed().as_secs_f64() / 5000.0 * 1e6);
        let mut f = crate::source::ProcFile::new("/proc/net/dev");
        let t = std::time::Instant::now();
        for _ in 0..5000 {
            f.read().unwrap();
        }
        println!("/proc/net/dev pread:  {:.1} µs", t.elapsed().as_secs_f64() / 5000.0 * 1e6);
        let t = std::time::Instant::now();
        for _ in 0..5000 {
            nl.link_changes().unwrap();
        }
        println!("netlink link_changes (idle): {:.1} µs", t.elapsed().as_secs_f64() / 5000.0 * 1e6);
    }
}
