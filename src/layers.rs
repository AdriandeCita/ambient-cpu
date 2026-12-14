//! Sound layers (SPEC §4). Each `render` *adds* one block into the stereo buffers (l, r)
//! and records the layer's own block RMS for the TUI.
//!
//! Every audible channel has a linear gain in `Mix` (0 = muted), applied on top of the SPEC §4
//! levels: continuous channels fold it into their ramped gain, so a change is click-free; event
//! channels scale each new one-shot and skip it when muted.

use std::f64::consts::PI;

use crate::dsp::*;
use crate::source::{LinkEvent, Metrics};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    Cpu,
    Ctxt,
    Net,
    Evt,
}

/// The audible channels (SPEC §4), as named in the config file and `--mute` / `--solo` / `--gain`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ch {
    Water,
    Fan,
    Blade,
    Cores,
    Crackle,
    Rx,
    Tx,
    Ticks,
    Ping,
    Glitch,
    Sweep,
}

pub const NCH: usize = 11;

impl Ch {
    pub const ALL: [Ch; NCH] =
        [Ch::Water, Ch::Fan, Ch::Blade, Ch::Cores, Ch::Crackle, Ch::Rx, Ch::Tx, Ch::Ticks, Ch::Ping, Ch::Glitch, Ch::Sweep];

    pub fn name(self) -> &'static str {
        ["water", "fan", "blade", "cores", "crackle", "rx", "tx", "ticks", "ping", "glitch", "sweep"][self as usize]
    }

    pub fn from_name(s: &str) -> Option<Ch> {
        Ch::ALL.into_iter().find(|c| c.name() == s)
    }

    /// A channel name, or a group: `cpu` (water, fan, blade, cores), `net` (rx, tx),
    /// `events` (ticks, ping, glitch, sweep).
    pub fn expand(s: &str) -> Option<Vec<Ch>> {
        use Ch::*;
        match s {
            "cpu" => Some(vec![Water, Fan, Blade, Cores]),
            "net" => Some(vec![Rx, Tx]),
            "events" => Some(vec![Ticks, Ping, Glitch, Sweep]),
            _ => Ch::from_name(s).map(|c| vec![c]),
        }
    }
}

/// logmap ranges (SPEC §4.3, §4.4): (lo, hi) of the metric mapped to 0 ... 1.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Ranges {
    pub ctxt: (f64, f64),        // context switches/s -> crackle density
    pub net_bytes: (f64, f64),   // rx / tx bytes/s -> hiss level
    pub net_packets: (f64, f64), // rx + tx packets/s -> tick density
    pub retrans: (f64, f64),     // retransmits per poll -> glitch intensity
}

impl Default for Ranges {
    fn default() -> Self {
        Ranges { ctxt: (3e3, 5e5), net_bytes: (2e3, 6e7), net_packets: (20.0, 5e4), retrans: (1.0, 300.0) }
    }
}

/// The noise under the CPU tones (`cpu-mode`, SPEC §4.1): only one of the two plays.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bed {
    Water,
    Fan,
}

impl Bed {
    pub fn name(self) -> &'static str {
        match self {
            Bed::Water => "water",
            Bed::Fan => "fan",
        }
    }

    /// The channel of the bed that is *not* playing.
    fn other(self) -> Ch {
        match self {
            Bed::Water => Ch::Fan,
            Bed::Fan => Ch::Water,
        }
    }
}

/// How rx / tx traffic sounds (`net-mode`, SPEC §4.4): data hiss or dial-up modem.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetMode {
    Hiss,
    Modem,
}

impl NetMode {
    pub fn name(self) -> &'static str {
        match self {
            NetMode::Hiss => "hiss",
            NetMode::Modem => "modem",
        }
    }
}

/// How context switches sound (`ctxt-mode`, SPEC §4.3): wooden knocks or Geiger-counter clicks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CtxtMode {
    Wood,
    Geiger,
}

impl CtxtMode {
    pub fn name(self) -> &'static str {
        match self {
            CtxtMode::Wood => "wood",
            CtxtMode::Geiger => "geiger",
        }
    }
}

/// What the config file can change while running (reloaded on SIGHUP / tray).
#[derive(Clone, PartialEq, Debug)]
pub struct Mix {
    pub gain: [f64; NCH], // linear, per `Ch`; 0 = muted
    pub volume_db: f64,
    pub ranges: Ranges,
    pub bed: Bed,
    pub net_mode: NetMode,
    pub ctxt_mode: CtxtMode,
}

impl Default for Mix {
    fn default() -> Self {
        Mix { gain: [1.0; NCH], volume_db: 0.0, ranges: Ranges::default(), bed: Bed::Water, net_mode: NetMode::Modem, ctxt_mode: CtxtMode::Geiger }
    }
}

impl Mix {
    /// Linear gain of a channel; 0 for the bed that `cpu-mode` didn't pick.
    pub fn g(&self, c: Ch) -> f64 {
        if c == self.bed.other() { 0.0 } else { self.gain[c as usize] }
    }
}

/// One TUI row: what a channel sounds like right now and what drives it.
pub struct Channel {
    pub id: Ch,
    pub muted: bool,
    pub group: Group,
    pub label: &'static str,
    pub level: f64,
    pub bands: Vec<(f64, f64, f64)>, // (f_lo, f_hi, weight)
    pub info: String,
}

fn ch(id: Ch, group: Group, label: &'static str, level: f64, bands: Vec<(f64, f64, f64)>, info: String) -> Channel {
    Channel { id, muted: false, group, label, level, bands, info }
}

fn rms_of(sumsq: f64, n: usize) -> f64 {
    (sumsq / (2 * n).max(1) as f64).sqrt()
}

fn fit(v: &mut Vec<f64>, n: usize) {
    if v.len() != n {
        v.resize(n, 0.0);
    }
}

// --------------------------------------------------------------------------- CPU: water bed

/// Brown-noise water: a trickle at idle that deepens into a rushing torrent with load.
pub struct Water {
    sr: f64,
    rng: Rng,
    hp: [Biquad; 2],
    lp: [Biquad; 2],
    brown: [f64; 2],
    norm: Norm,
    flow: Smooth,
    flow_target: f64,
    g: f64,
    buf: [Vec<f64>; 2],
    // for the TUI
    level: f64,
    load: f64,
    f_hp: f64,
    f_lp: f64,
}

impl Water {
    pub fn new(sr: f64, rng: Rng) -> Self {
        Water {
            sr,
            rng,
            hp: Default::default(),
            lp: Default::default(),
            brown: [0.0; 2],
            norm: Norm::new(),
            flow: Smooth::new(0.3, 0.3, 0.0),
            flow_target: 0.0,
            g: 0.0,
            buf: [Vec::new(), Vec::new()],
            level: 0.0,
            load: 0.0,
            f_hp: WATER_HP.0,
            f_lp: WATER_LP.0,
        }
    }

    pub fn render(&mut self, load: f64, mix: &Mix, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let dt = n as f64 / sr;
        self.load = load;
        self.f_hp = explerp(WATER_HP.0, WATER_HP.1, load); // band opens downward
        self.f_lp = explerp(WATER_LP.0, WATER_LP.1, load); // and a little upward
        // slow irregular swell, so it flows instead of hissing statically
        if self.rng.uniform() < 0.08 {
            self.flow_target = self.rng.range(-1.0, 1.0);
        }
        let m = self.flow.step(self.flow_target, dt);
        let g = db(lerp(WATER_DB.0, WATER_DB.1, load)) * (1.0 + 0.25 * m) * mix.g(Ch::Water);
        if g == 0.0 && self.g == 0.0 {
            self.level = 0.0;
            return; // not playing (other cpu-mode, or muted): skip the noise and filters
        }
        // Mostly brown (the body of the water), a little white for the surface.
        let (cw, cb) = (lerp(0.35, 0.15, load), lerp(0.6, 1.0, load));
        let (hc, lc) = (Coefs::hp2(self.f_hp, sr), Coefs::lp1(self.f_lp, sr));
        for c in 0..2 {
            fit(&mut self.buf[c], n);
            self.hp[c].c = hc;
            self.lp[c].c = lc;
        }
        // both channels in one loop: two independent filter chains keep the CPU's pipelines busy
        let [hl, hr] = &mut self.hp;
        let [ll, lr] = &mut self.lp;
        let [bl, br] = &mut self.buf;
        let [mut brl, mut brr] = self.brown;
        let mut ss = 0.0;
        for i in 0..n {
            let (wl, wr) = (self.rng.normal(), self.rng.normal()); // independent L/R = wide, enveloping
            brl = 0.1 * wl + 0.995 * brl;
            brr = 0.1 * wr + 0.995 * brr;
            let a = ll.tick(hl.tick(wl * cw + brl * cb));
            let b = lr.tick(hr.tick(wr * cw + brr * cb));
            ss += a * a + b * b;
            bl[i] = a;
            br[i] = b;
        }
        self.brown = [brl, brr];
        let k = self.norm.gain(ss, 2 * n, dt);
        let (g0, dg) = (self.g * k, (g - self.g) * k / n as f64);
        let mut ss = 0.0;
        for i in 0..n {
            let gi = g0 + dg * i as f64;
            let (a, b) = (self.buf[0][i] * gi, self.buf[1][i] * gi);
            l[i] += a;
            r[i] += b;
            ss += a * a + b * b;
        }
        self.g = g;
        self.level = rms_of(ss, n);
    }

    fn channel(&self) -> Channel {
        ch(Ch::Water, Group::Cpu, "cpu water", self.level, vec![(self.f_hp, self.f_lp, 1.0)],
            format!("load {:3.0}%  band {} – {}", self.load * 100.0, hz(self.f_hp), hz(self.f_lp)))
    }
}

// --------------------------------------------------------------------------- CPU: fan bed

/// Fan: mostly-correlated noise (sounds like one source) whose low-pass spins up with load.
pub struct Fan {
    sr: f64,
    rng: Rng,
    lp: [Biquad; 2],
    norm: Norm,
    g: f64,
    buf: [Vec<f64>; 2],
    // for the TUI
    level: f64,
    load: f64,
    f_lp: f64,
}

impl Fan {
    pub fn new(sr: f64, rng: Rng) -> Self {
        Fan { sr, rng, lp: Default::default(), norm: Norm::new(), g: 0.0, buf: [Vec::new(), Vec::new()], level: 0.0, load: 0.0, f_lp: FAN_LP.0 }
    }

    pub fn render(&mut self, load: f64, mix: &Mix, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let dt = n as f64 / sr;
        self.load = load;
        self.f_lp = explerp(FAN_LP.0, FAN_LP.1, load);
        let g = db(lerp(FAN_DB.0, FAN_DB.1, load)) * mix.g(Ch::Fan);
        if g == 0.0 && self.g == 0.0 {
            self.level = 0.0;
            return;
        }
        let c = Coefs::lp2(self.f_lp, sr);
        self.lp[0].c = c;
        self.lp[1].c = c;
        fit(&mut self.buf[0], n);
        fit(&mut self.buf[1], n);
        let mut ss = 0.0;
        for i in 0..n {
            let (w0, w1) = (self.rng.normal(), self.rng.normal());
            let a = self.lp[0].tick(1.1 * w0);
            let b = self.lp[1].tick(0.75 * w0 + 0.35 * w1);
            self.buf[0][i] = a;
            self.buf[1][i] = b;
            ss += a * a + b * b;
        }
        let k = self.norm.gain(ss, 2 * n, dt);
        let (g0, dg) = (self.g * k, (g - self.g) * k / n as f64);
        let mut ss = 0.0;
        for i in 0..n {
            let gi = g0 + dg * i as f64;
            let (a, b) = (self.buf[0][i] * gi, self.buf[1][i] * gi);
            l[i] += a;
            r[i] += b;
            ss += a * a + b * b;
        }
        self.g = g;
        self.level = rms_of(ss, n);
    }

    fn channel(&self) -> Channel {
        ch(Ch::Fan, Group::Cpu, "cpu fan", self.level, vec![(20.0, self.f_lp, 1.0)],
            format!("load {:3.0}%  lowpass {}", self.load * 100.0, hz(self.f_lp)))
    }
}

// Bed constants (SPEC §4.1): (idle, full load).
const WATER_HP: (f64, f64) = (420.0, 30.0); // Hz, 2nd-order high-pass
const WATER_LP: (f64, f64) = (1100.0, 2000.0); // Hz, 1st-order low-pass
const WATER_DB: (f64, f64) = (-42.0, -18.0);
const FAN_LP: (f64, f64) = (140.0, 1300.0); // Hz, 2nd-order low-pass
const FAN_DB: (f64, f64) = (-45.0, -21.0);

// --------------------------------------------------------------------------- CPU: tones

const HARM: [f64; 12] = [2., 3., 4., 5., 6., 8., 10., 12., 15., 16., 20., 24.]; // of 55 Hz: always consonant
const BASE: f64 = 55.0;

struct Voice {
    freq: f64,
    rot: (f64, f64), // per-sample phasor rotation (cos, sin)
    ph: (f64, f64),  // phasor (cos, sin)
    pan: (f64, f64),
    amp: f64,
    bright: f64,
}

/// The CPU layer: a noise bed (water or fan) and a blade tone for total load, one voice per core.
pub struct Cpu {
    sr: f64,
    water: Water,
    fan: Fan,
    blade_g: f64,
    blade_ph: (f64, f64),
    voices: Vec<Voice>,
    vbuf: [Vec<f64>; 2],
    // for the TUI
    f_blade: f64,
    lv_blade: f64,
    lv_cores: f64,
}

impl Cpu {
    pub fn new(sr: f64, ncores: usize, mut rng: Rng) -> Self {
        let voices = (0..ncores)
            .map(|i| {
                let freq = BASE * HARM[i % HARM.len()] * (1.0 + 0.004 * (i / HARM.len()) as f64);
                let w = 2.0 * PI * freq / sr;
                let ph = rng.range(0.0, 2.0 * PI);
                let p = if ncores == 1 { 0.5 } else { 0.15 + 0.7 * i as f64 / (ncores - 1) as f64 };
                Voice { freq, rot: (w.cos(), w.sin()), ph: (ph.cos(), ph.sin()), pan: pan_gains(p), amp: 0.0, bright: 0.0 }
            })
            .collect();
        Cpu {
            sr,
            water: Water::new(sr, rng.fork()),
            fan: Fan::new(sr, rng.fork()),
            blade_g: 0.0,
            blade_ph: (1.0, 0.0),
            voices,
            vbuf: [Vec::new(), Vec::new()],
            f_blade: 36.0,
            lv_blade: 0.0,
            lv_cores: 0.0,
        }
    }

    pub fn render(&mut self, load: f64, cores: Option<&[f64]>, mix: &Mix, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let nf = n as f64;

        self.water.render(load, mix, l, r);
        self.fan.render(load, mix, l, r);

        // blade-pass tone with a couple of harmonics (mono, both channels)
        let f = lerp(36.0, 125.0, load);
        self.f_blade = f;
        let w = 2.0 * PI * f / sr;
        let (rc, rs) = (w.cos(), w.sin());
        let (mut pc, mut ps) = self.blade_ph;
        let g = db(lerp(-50.0, -30.0, load)) * mix.g(Ch::Blade);
        let (g0, dg) = (self.blade_g, (g - self.blade_g) / nf);
        let mut ss = 0.0;
        for i in 0..n {
            (pc, ps) = (pc * rc - ps * rs, ps * rc + pc * rs);
            // sin φ + 0.35 sin 2φ + 0.12 sin 3φ, harmonics by the double/triple-angle formulas
            let s = ps + 0.35 * 2.0 * ps * pc + 0.12 * ps * (3.0 - 4.0 * ps * ps);
            let x = s * (g0 + dg * i as f64);
            l[i] += x;
            r[i] += x;
            ss += x * x;
        }
        let m = (pc * pc + ps * ps).sqrt();
        self.blade_ph = (pc / m, ps / m);
        self.blade_g = g;
        self.lv_blade = (ss / nf).sqrt();

        // per-core voices
        let Some(cores) = cores.filter(|c| c.len() == self.voices.len()) else { return };
        let norm = db(-30.0) / (self.voices.len() as f64 / 4.0).max(1.0).sqrt() * mix.g(Ch::Cores);
        fit(&mut self.vbuf[0], n);
        fit(&mut self.vbuf[1], n);
        self.vbuf[0].fill(0.0);
        self.vbuf[1].fill(0.0);
        // Four voices at a time: four independent phasor recurrences per sample instead of one
        // long dependency chain per voice. Missing voices in the last group have zero amplitude.
        for (group, loads) in self.voices.chunks_mut(4).zip(cores.chunks(4)) {
            let mut v = [[0.0f64; 4]; 9]; // rc rs pc ps a0 da bright pl pr
            for (k, (vc, &load_i)) in group.iter_mut().zip(loads).enumerate() {
                let li = load_i.clamp(0.0, 1.0);
                let tgt = norm * li.powf(1.6);
                // sin φ + 0.45·b·sin 2φ = sin φ (1 + 0.9·b·cos φ)
                let col = [vc.rot.0, vc.rot.1, vc.ph.0, vc.ph.1, vc.amp, (tgt - vc.amp) / nf, 0.9 * li, vc.pan.0, vc.pan.1];
                for (row, x) in v.iter_mut().zip(col) {
                    row[k] = x;
                }
                vc.amp = tgt;
                vc.bright = li;
            }
            let [rc, rs, mut pc, mut ps, a0, da, br, pl, pr] = v;
            let [vl, vr] = &mut self.vbuf;
            for i in 0..n {
                let t = (i + 1) as f64;
                let (mut sl, mut sr) = (0.0, 0.0);
                for k in 0..4 {
                    (pc[k], ps[k]) = (pc[k] * rc[k] - ps[k] * rs[k], ps[k] * rc[k] + pc[k] * rs[k]);
                    let x = ps[k] * (1.0 + br[k] * pc[k]) * (a0[k] + da[k] * t);
                    sl += x * pl[k];
                    sr += x * pr[k];
                }
                vl[i] += sl;
                vr[i] += sr;
            }
            for (k, vc) in group.iter_mut().enumerate() {
                let m = (pc[k] * pc[k] + ps[k] * ps[k]).sqrt(); // keep the phasor on the unit circle
                vc.ph = (pc[k] / m, ps[k] / m);
            }
        }
        let mut ss = 0.0;
        for i in 0..n {
            let (a, b) = (self.vbuf[0][i], self.vbuf[1][i]);
            l[i] += a;
            r[i] += b;
            ss += a * a + b * b;
        }
        self.lv_cores = rms_of(ss, n);
    }

    pub fn channels(&self, bed: Bed, out: &mut Vec<Channel>) {
        let f = self.f_blade;
        let amax = self.voices.iter().fold(0.0f64, |m, v| m.max(v.amp)).max(1e-9);
        let mut tones: Vec<_> = self.voices.iter().map(|v| (v.freq, v.freq, v.amp / amax)).collect();
        tones.extend(self.voices.iter().map(|v| (2.0 * v.freq, 2.0 * v.freq, 0.45 * v.bright * v.amp / amax)));
        const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let spark: String = self.voices.iter().map(|v| SPARK[((v.bright * 8.0) as usize).min(7)]).collect();
        out.push(match bed {
            Bed::Water => self.water.channel(),
            Bed::Fan => self.fan.channel(),
        });
        out.push(ch(Ch::Blade, Group::Cpu, "cpu blade tone", self.lv_blade,
            vec![(f, f, 1.0), (2.0 * f, 2.0 * f, 0.35), (3.0 * f, 3.0 * f, 0.12)], format!("{} + harmonics", hz(f))));
        out.push(ch(Ch::Cores, Group::Cpu, "cpu core voices", self.lv_cores, tones, format!("cores {spark}")));
    }
}

// --------------------------------------------------------------------------- crackle

// Geiger clicks (SPEC §4.3, ctxt-mode "geiger"): speaker ring Hz, level dB, pan range.
const GEIGER_F: (f64, f64) = (750.0, 850.0);
const GEIGER_DB: f64 = -33.0; // ~3 dB under the knocks in RMS at the same density
const GEIGER_PAN: (f64, f64) = (0.4, 0.6); // one device, not knocks all around

/// Wooden knocks or Geiger clicks (`ctxt-mode`); density follows context switches/s on a log scale.
pub struct Crackle {
    sr: f64,
    rng: Rng,
    clicks: Vec<Vec<f64>>,
    geiger: Vec<Vec<f64>>,
    mode: CtxtMode, // for the TUI
    shots: OneShots,
    level: f64,
    ctxt: f64,
    density: f64,
}

impl Crackle {
    pub fn new(sr: f64, mut rng: Rng) -> Self {
        let clicks = (0..10).map(|_| make_knock(sr, 480.0 * (880.0f64 / 480.0).powf(rng.uniform()), 40.0, 9.0)).collect();
        let geiger = (0..10)
            .map(|_| {
                let f = rng.range(GEIGER_F.0, GEIGER_F.1);
                make_geiger(sr, f, &mut rng)
            })
            .collect();
        Crackle { sr, rng, clicks, geiger, mode: CtxtMode::Wood, shots: OneShots::new(), level: 0.0, ctxt: 0.0, density: 0.0 }
    }

    pub fn render(&mut self, ctxt_rate: f64, mix: &Mix, l: &mut [f64], r: &mut [f64]) {
        let n = l.len();
        let (lo, hi) = mix.ranges.ctxt;
        let x = logmap(ctxt_rate, lo, hi);
        let density = 0.3 * 200f64.powf(x); // 0.3/s at the low end ... 60/s at the high end
        self.ctxt = ctxt_rate;
        self.density = density;
        self.mode = mix.ctxt_mode;
        let geiger = self.mode == CtxtMode::Geiger;
        for _ in 0..self.rng.poisson(density * n as f64 / self.sr) {
            let bank = if geiger { &self.geiger } else { &self.clicks };
            let c = &bank[self.rng.below(bank.len())];
            let (g, p) = if geiger {
                (db(GEIGER_DB) * self.rng.range(0.85, 1.0), self.rng.range(GEIGER_PAN.0, GEIGER_PAN.1))
            } else {
                (db(-35.0) * self.rng.range(0.4, 1.0), self.rng.range(0.15, 0.85))
            };
            let g = g * mix.g(Ch::Crackle);
            let off = self.rng.below(n);
            if g > 0.0 {
                self.shots.add(c, g, p, off);
            }
        }
        self.level = self.shots.take(l, r);
    }

    pub fn channels(&self, out: &mut Vec<Channel>) {
        let (label, bands) = match self.mode {
            CtxtMode::Wood => ("ctxt crackle", vec![(480.0, 880.0, 1.0), (1325.0, 2430.0, 0.18)]),
            CtxtMode::Geiger => ("ctxt geiger", vec![(GEIGER_F.0, GEIGER_F.1, 1.0), (3.0 * GEIGER_F.0, 3.0 * GEIGER_F.1, 0.3)]),
        };
        out.push(ch(Ch::Crackle, Group::Ctxt, label, self.level, bands,
            format!("{:7.1}k ctxt/s → {:4.1} clicks/s", self.ctxt / 1e3, self.density)));
    }
}

// --------------------------------------------------------------------------- network

struct Hiss {
    smooth: Smooth,
    bp: Bandpass,
    pan: (f64, f64),
    g: f64,
    level: f64,
    modem: Modem,
    gm: f64, // the modem's gain (net-mode "modem"); g is the hiss's
}

// Modem constants (SPEC §4.4, net-mode "modem"): per direction mark / space Hz (FSK), QAM
// carrier Hz and band-pass Hz. rx is V.21's answer channel; tx sits higher, clear of the rx band.
const MODEM_RX: (f64, f64, f64, (f64, f64)) = (1650.0, 1850.0, 1750.0, (1300.0, 2300.0));
const MODEM_TX: (f64, f64, f64, (f64, f64)) = (2950.0, 3350.0, 3150.0, (2550.0, 3800.0));
const MODEM_BAUD: (f64, f64) = (150.0, 600.0); // FSK bits/s, explerp with level
const MODEM_QAM_BAUD: f64 = 600.0; // 16-QAM symbols/s
const MODEM_DB: (f64, f64) = (-41.0, -18.0); // 3 dB over the hiss curve: the raw signal is 4-5 dB quieter

fn rot(f: f64, sr: f64) -> (f64, f64) {
    let w = 2.0 * PI * f / sr;
    (w.cos(), w.sin())
}

fn turn(p: (f64, f64), r: (f64, f64)) -> (f64, f64) {
    (p.0 * r.0 - p.1 * r.1, p.1 * r.0 + p.0 * r.1)
}

/// Adds `x` with a gain ramp g0 -> g1 into (l, r) at pan gains `pan`; returns the sum of squares.
fn add_panned(x: &[f64], g0: f64, g1: f64, (pl, pr): (f64, f64), l: &mut [f64], r: &mut [f64]) -> f64 {
    let dg = (g1 - g0) / x.len() as f64;
    let mut ss = 0.0;
    for (i, &v) in x.iter().enumerate() {
        let y = v * (g0 + dg * i as f64);
        l[i] += y * pl;
        r[i] += y * pr;
        ss += y * y;
    }
    ss
}

fn unit(p: (f64, f64)) -> (f64, f64) {
    let m = (p.0 * p.0 + p.1 * p.1).sqrt();
    (p.0 / m, p.1 / m)
}

/// Dial-up modem voice for one direction (net-mode "modem"). Bursts of async serial frames
/// (start bit, 8 random data bits, stop bit) as continuous-phase FSK, mark below space like
/// V.21; frames are on with probability lerp(0.2, 0.97, level) and the baud rate rises with level.
/// From level 0.4 up, a 16-QAM "scrambled data" carrier fades in under the warble, like the end
/// of a handshake. Gated with a 3 ms envelope (no clicks) and band-passed around the channel.
struct Modem {
    sr: f64,
    mark: f64,
    space: f64,
    band: (f64, f64),
    rot_mark: (f64, f64),
    rot_space: (f64, f64),
    rot_carrier: (f64, f64),
    bp: Bandpass,
    until: usize, // samples left of the current bit
    pos: u8,      // bit within the 10-bit frame
    bit: bool,    // true = mark
    on: bool,     // the current frame plays
    sym_until: usize,
    sym: (f64, f64), // 16-QAM point (I, Q)
    ph: (f64, f64),  // FSK phasor
    cph: (f64, f64), // QAM carrier phasor
    env: f64,
    a: f64, // envelope pole
    // for the TUI
    baud: f64,
    q: f64,
}

impl Modem {
    fn new(sr: f64, (mark, space, carrier, band): (f64, f64, f64, (f64, f64))) -> Self {
        Modem {
            sr,
            mark,
            space,
            band,
            rot_mark: rot(mark, sr),
            rot_space: rot(space, sr),
            rot_carrier: rot(carrier, sr),
            bp: Bandpass::new(band.0, band.1, sr),
            until: 0,
            pos: 9,
            bit: true,
            on: false,
            sym_until: 0,
            sym: (0.0, 0.0),
            ph: (1.0, 0.0),
            cph: (1.0, 0.0),
            env: 0.0,
            a: 1.0 - (-1.0 / (0.003 * sr)).exp(),
            baud: MODEM_BAUD.0,
            q: 0.0,
        }
    }

    /// One block into `out`: unit RMS while a frame plays (before the band-pass), then band-passed.
    fn render(&mut self, rng: &mut Rng, lvl: f64, out: &mut [f64]) {
        self.baud = explerp(MODEM_BAUD.0, MODEM_BAUD.1, lvl);
        let period = ((self.sr / self.baud).round_ties_even() as usize).max(1);
        let qp = ((self.sr / MODEM_QAM_BAUD).round_ties_even() as usize).max(1);
        let p_on = lerp(0.2, 0.97, lvl);
        let q = 0.5 * ((lvl - 0.4) / 0.6).clamp(0.0, 1.0); // QAM's share of the power
        self.q = q;
        let (af, aq) = ((2.0 * (1.0 - q)).sqrt(), (q / 5.0).sqrt()); // 16-QAM: mean |point|² = 10
        let (mut ph, mut cph, mut env) = (self.ph, self.cph, self.env);
        for x in out.iter_mut() {
            if self.until == 0 {
                self.pos = (self.pos + 1) % 10;
                if self.pos == 0 {
                    self.on = rng.uniform() < p_on;
                }
                self.bit = match self.pos {
                    0 => false, // start bit = space
                    9 => true,  // stop bit = mark
                    _ => rng.uniform() < 0.5,
                };
                self.until = period;
            }
            self.until -= 1;
            ph = turn(ph, if self.bit { self.rot_mark } else { self.rot_space });
            let mut s = af * ph.1;
            if q > 0.0 {
                if self.sym_until == 0 {
                    let lv = |r: &mut Rng| (2 * r.below(4)) as f64 - 3.0;
                    self.sym = (lv(rng), lv(rng));
                    self.sym_until = qp;
                }
                self.sym_until -= 1;
                cph = turn(cph, self.rot_carrier);
                s += aq * (self.sym.0 * cph.0 - self.sym.1 * cph.1);
            }
            env += ((if self.on { 1.0 } else { 0.0 }) - env) * self.a;
            *x = self.bp.tick(s * env);
        }
        (self.ph, self.cph, self.env) = (unit(ph), unit(cph), env);
    }
}

#[derive(Default)]
struct Counters {
    conns: u64,
    retrans: u64,
    glitches: u64,
}

pub struct Net {
    sr: f64,
    rng: Rng,
    rx: Hiss,
    tx: Hiss,
    mono: Vec<f64>,
    mode: NetMode, // for the TUI
    ticks: Vec<Vec<f64>>,
    ping: Vec<f64>,
    sweep_up: Vec<f64>,
    sweep_down: Vec<f64>,
    // one buffer per event kind, so the TUI can meter each one separately
    sh_ticks: OneShots,
    sh_ping: OneShots,
    sh_glitch: OneShots,
    sh_sweep: OneShots,
    lv: [f64; 4],
    duck: f64,
    glitch_cool: f64,
    // for the TUI
    last: Metrics,
    tick_rate: f64,
    count: Counters,
    link: Option<(LinkEvent, String)>,
}

impl Net {
    pub fn new(sr: f64, rng: Rng) -> Self {
        let hiss = |f1, f2, p, m| Hiss {
            smooth: Smooth::new(0.03, 0.35, 0.0),
            bp: Bandpass::new(f1, f2, sr),
            pan: pan_gains(p),
            g: 0.0,
            level: 0.0,
            modem: Modem::new(sr, m),
            gm: 0.0,
        };
        let ticks = [4600.0, 5200.0, 5900.0, 6600.0].iter().map(|&f| make_blip(sr, f, 4.0, 0.7, f)).collect();
        let dry = make_blip(sr, 1500.0, 260.0, 40.0, 1320.0);
        let d = (0.095 * sr) as usize;
        let ping = (0..dry.len()).map(|i| (dry[i] + if i >= d { 0.3 * dry[i - d] } else { 0.0 }) * db(-30.0)).collect();
        Net {
            sr,
            rng,
            rx: hiss(1100.0, 2900.0, 0.25, MODEM_RX),
            tx: hiss(2600.0, 6200.0, 0.75, MODEM_TX),
            mono: Vec::new(),
            mode: NetMode::Hiss,
            ticks,
            ping,
            sweep_up: make_sweep(sr, true),
            sweep_down: make_sweep(sr, false),
            sh_ticks: OneShots::new(),
            sh_ping: OneShots::new(),
            sh_glitch: OneShots::new(),
            sh_sweep: OneShots::new(),
            lv: [0.0; 4],
            duck: 0.0,
            glitch_cool: 0.0,
            last: Metrics::default(),
            tick_rate: 0.0,
            count: Counters::default(),
            link: None,
        }
    }

    /// One direction's traffic, added into (l, r): the bit-crushed, packet-gated data hiss or the
    /// modem, as `net-mode` picks; the other one ramps out over one block and then stops.
    #[allow(clippy::too_many_arguments)]
    fn hiss(rng: &mut Rng, h: &mut Hiss, mode: NetMode, mono: &mut [f64], lvl: f64, duck: f64, gain: f64, l: &mut [f64], r: &mut [f64]) {
        let n = mono.len();
        let fade = if lvl < 0.02 { 0.0 } else { (lvl / 0.08).min(1.0) * duck * gain };
        let g = if mode == NetMode::Hiss { db(lerp(-44.0, -21.0, lvl)) * fade } else { 0.0 };
        let gm = if mode == NetMode::Modem { db(lerp(MODEM_DB.0, MODEM_DB.1, lvl)) * fade } else { 0.0 };
        let (g0, gm0) = (h.g, h.gm);
        (h.g, h.gm) = (g, gm);
        let mut ss = 0.0;
        if gm > 0.0 || gm0 > 0.0 {
            h.modem.render(rng, lvl, mono);
            ss += add_panned(mono, gm0, gm, h.pan, l, r);
        }
        if g > 0.0 || g0 > 0.0 {
            let hold = (lerp(10.0, 3.0, lvl).round_ties_even() as usize).max(1); // sample-and-hold: grainier at low levels
            let p_on = lerp(0.2, 0.97, lvl);
            let (mut held, mut until_hold) = (0.0, 0);
            for chunk in mono.chunks_mut(160) {
                let gate = if rng.uniform() < p_on { 1.0 } else { 0.0 }; // random gating = packetised chatter
                for x in chunk {
                    if until_hold == 0 {
                        held = (rng.normal() * 2.5).round_ties_even() / 2.5; // coarse quantisation = "digital"
                        until_hold = hold;
                    }
                    until_hold -= 1;
                    *x = h.bp.tick(held * gate) * 3.0;
                }
            }
            ss += add_panned(mono, g0, g, h.pan, l, r);
        }
        // both play only in the block of a net-mode switch, uncorrelated: their powers add
        h.level = (ss / (2 * n) as f64).sqrt(); // pan is equal-power: L² + R² = x²
    }

    fn glitch(&mut self, intensity: f64) -> Vec<f64> {
        let sr = self.sr;
        let mut out = Vec::new();
        for _ in 0..(3.0 + 3.0 * intensity) as usize {
            let m = (sr * self.rng.range(0.018, 0.035)) as usize;
            let f = self.rng.range(70.0, 140.0);
            let mut crush = 0.0;
            for i in 0..m {
                if i % 12 == 0 {
                    crush = self.rng.normal();
                }
                let s = (2.0 * PI * f * i as f64 / sr).sin();
                let buzz = if s > 0.0 { 1.0 } else if s < 0.0 { -1.0 } else { 0.0 };
                let hann = if m > 1 { 0.5 - 0.5 * (2.0 * PI * i as f64 / (m - 1) as f64).cos() } else { 1.0 };
                out.push(0.6 * buzz * crush * hann);
            }
            let gap = (sr * self.rng.range(0.01, 0.03)) as usize;
            out.resize(out.len() + gap, 0.0);
        }
        let g = db(-31.0 + 7.0 * intensity);
        out.iter_mut().for_each(|x| *x *= g);
        out
    }

    pub fn render(&mut self, m: &Metrics, mix: &Mix, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let dt = n as f64 / sr;
        let rg = &mix.ranges;
        let lr = self.rx.smooth.step(logmap(m.rx_bps, rg.net_bytes.0, rg.net_bytes.1), dt);
        let lt = self.tx.smooth.step(logmap(m.tx_bps, rg.net_bytes.0, rg.net_bytes.1), dt);
        self.duck = (self.duck - dt).max(0.0);
        let duck = if self.duck > 0.0 { 0.15 } else { 1.0 };
        fit(&mut self.mono, n);
        self.mode = mix.net_mode;
        Self::hiss(&mut self.rng, &mut self.rx, self.mode, &mut self.mono, lr, duck, mix.g(Ch::Rx), l, r);
        Self::hiss(&mut self.rng, &mut self.tx, self.mode, &mut self.mono, lt, duck, mix.g(Ch::Tx), l, r);

        // packet ticks
        let pps = m.rx_pps + m.tx_pps;
        let dens = 40.0 * logmap(pps, rg.net_packets.0, rg.net_packets.1).powf(1.5);
        self.tick_rate = dens;
        let rx_share = if pps > 0.0 { m.rx_pps / pps } else { 0.5 };
        for _ in 0..self.rng.poisson(dens * dt) {
            let t = &self.ticks[self.rng.below(self.ticks.len())];
            let g = db(-35.0) * self.rng.range(0.5, 1.0) * mix.g(Ch::Ticks);
            let p = if self.rng.uniform() < rx_share { 0.25 } else { 0.75 };
            let off = self.rng.below(n);
            if g > 0.0 {
                self.sh_ticks.add(t, g, p, off);
            }
        }

        // new TCP connections
        self.count.conns += m.conns;
        self.count.retrans += m.retrans;
        for _ in 0..m.conns.min(4) {
            let g = self.rng.range(0.6, 1.0) * mix.g(Ch::Ping);
            let p = self.rng.range(0.35, 0.65);
            let off = self.rng.below(n);
            if g > 0.0 {
                self.sh_ping.add(&self.ping, g, p, off);
            }
        }

        // retransmits
        self.glitch_cool = (self.glitch_cool - dt).max(0.0);
        if m.retrans > 0 && self.glitch_cool == 0.0 {
            let g = self.glitch(logmap(m.retrans as f64, rg.retrans.0, rg.retrans.1));
            let p = self.rng.range(0.4, 0.6);
            let off = self.rng.below(n);
            let gain = mix.g(Ch::Glitch);
            if gain > 0.0 {
                // the hiss only drops back for a glitch you can hear
                self.sh_glitch.add(&g, gain, p, off);
                self.duck = g.len() as f64 / sr;
            }
            self.glitch_cool = 0.45;
            self.count.glitches += 1;
        }

        // link state
        if let Some(ev) = m.link_event {
            self.link = Some((ev, m.link_iface.clone().unwrap_or_default()));
            let s = if ev == LinkEvent::Up { &self.sweep_up } else { &self.sweep_down };
            let gain = mix.g(Ch::Sweep);
            if gain > 0.0 {
                self.sh_sweep.add(s, gain, 0.5, 0);
            }
        }

        self.lv = [self.sh_ticks.take(l, r), self.sh_ping.take(l, r), self.sh_glitch.take(l, r), self.sh_sweep.take(l, r)];
        self.last.clone_from(m);
    }

    pub fn channels(&self, out: &mut Vec<Channel>) {
        let m = &self.last;
        let rate = |b: f64| if b >= 1e6 { format!("{:6.1} MB/s", b / 1e6) } else { format!("{:6.1} kB/s", b / 1e3) };
        let pps = m.rx_pps + m.tx_pps;
        let link = match &self.link {
            Some((ev, iface)) => format!("last: {iface} {}", ev.as_str()),
            None => "no link changes yet".into(),
        };
        let c = &self.count;
        if self.mode == NetMode::Modem {
            let row = |id, label, h: &Hiss, bps| {
                let md = &h.modem;
                let bands = vec![(md.mark, md.mark, 1.0), (md.space, md.space, 1.0), (md.band.0, md.band.1, md.q)];
                ch(id, Group::Net, label, h.level, bands, format!("{} {}  {:3.0} baud", id.name(), rate(bps), md.baud))
            };
            out.extend([row(Ch::Rx, "net rx modem L", &self.rx, m.rx_bps), row(Ch::Tx, "net tx modem R", &self.tx, m.tx_bps)]);
        } else {
            out.extend([
                ch(Ch::Rx, Group::Net, "net rx hiss  L", self.rx.level, vec![(1100.0, 2900.0, 1.0)], format!("rx {}", rate(m.rx_bps))),
                ch(Ch::Tx, Group::Net, "net tx hiss  R", self.tx.level, vec![(2600.0, 6200.0, 1.0)], format!("tx {}", rate(m.tx_bps))),
            ]);
        }
        out.extend([
            ch(Ch::Ticks, Group::Evt, "packet ticks", self.lv[0], vec![(4600.0, 6600.0, 1.0)],
                format!("{pps:7.0} pkt/s → {:4.1} ticks/s", self.tick_rate)),
            ch(Ch::Ping, Group::Evt, "new-conn ping", self.lv[1], vec![(1320.0, 1500.0, 1.0)], format!("{} connections so far", c.conns)),
            ch(Ch::Glitch, Group::Evt, "retrans glitch", self.lv[2], vec![(70.0, 4000.0, 1.0)],
                format!("{} retransmits, {} bursts", c.retrans, c.glitches)),
            ch(Ch::Sweep, Group::Evt, "link sweep", self.lv[3], vec![(70.0, 620.0 * 3.0, 1.0)], link),
        ]);
    }
}

/// 0.55 s harmonic sweep: power-up swells 90 -> 620 Hz, power-down decays 620 -> 70 Hz.
fn make_sweep(sr: f64, up: bool) -> Vec<f64> {
    let m = (0.55 * sr) as usize;
    let tl = (m - 1) as f64 / sr;
    let (f0, f1) = if up { (90.0, 620.0) } else { (620.0, 70.0) };
    let mut ph = 0.0;
    (0..m)
        .map(|i| {
            let t = i as f64 / sr;
            ph += 2.0 * PI * f0 * (f1 / f0).powf(t / tl) / sr;
            let s = ph.sin() + 0.3 * (2.0 * ph).sin() + 0.15 * (3.0 * ph).sin();
            let env = if up { (t / tl).sqrt() } else { (-t / 0.2).exp() } * ((tl - t) / 0.02).min(1.0);
            s * env * db(-24.0)
        })
        .collect()
}
