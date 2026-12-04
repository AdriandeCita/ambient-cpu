//! Sound layers (SPEC §4). Each `render` *adds* one block into the stereo buffers (l, r)
//! and records the layer's own block RMS for the TUI.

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

/// One TUI row: what a channel sounds like right now and what drives it.
pub struct Channel {
    pub group: Group,
    pub label: &'static str,
    pub level: f64,
    pub bands: Vec<(f64, f64, f64)>, // (f_lo, f_hi, weight)
    pub info: String,
}

fn ch(group: Group, label: &'static str, level: f64, bands: Vec<(f64, f64, f64)>, info: String) -> Channel {
    Channel { group, label, level, bands, info }
}

fn rms_of(sumsq: f64, n: usize) -> f64 {
    (sumsq / (2 * n).max(1) as f64).sqrt()
}

fn fit(v: &mut Vec<f64>, n: usize) {
    if v.len() != n {
        v.resize(n, 0.0);
    }
}

// --------------------------------------------------------------------------- CPU: stream

/// Light noise band at idle, widening into the lows and getting louder with load.
pub struct StreamCpu {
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

impl StreamCpu {
    pub fn new(sr: f64, rng: Rng) -> Self {
        StreamCpu {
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
            f_hp: 650.0,
            f_lp: 1900.0,
        }
    }

    pub fn render(&mut self, load: f64, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let dt = n as f64 / sr;
        // More brown body as load rises; light, airy noise near idle.
        let (cw, cb) = (lerp(0.6, 0.25, load), lerp(0.2, 1.0, load));
        self.load = load;
        self.f_hp = explerp(650.0, 28.0, load); // band opens downward
        self.f_lp = explerp(1900.0, 4200.0, load); // and a little upward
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
        // slow irregular swell, so it flows instead of hissing statically
        if self.rng.uniform() < 0.08 {
            self.flow_target = self.rng.range(-1.0, 1.0);
        }
        let m = self.flow.step(self.flow_target, dt);
        let g = db(lerp(-40.0, -15.0, load)) * (1.0 + 0.2 * m);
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

    pub fn channels(&self, out: &mut Vec<Channel>) {
        out.push(ch(Group::Cpu, "cpu stream", self.level, vec![(self.f_hp, self.f_lp, 1.0)],
            format!("load {:3.0}%  band {} – {}", self.load * 100.0, hz(self.f_hp), hz(self.f_lp))));
    }
}

// --------------------------------------------------------------------------- CPU: machine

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

/// Machine room: fan + blade tone for total load, one voice per core.
pub struct MachineCpu {
    sr: f64,
    rng: Rng,
    lp: [Biquad; 2],
    norm: Norm,
    fan_g: f64,
    blade_g: f64,
    blade_ph: (f64, f64),
    voices: Vec<Voice>,
    buf: [Vec<f64>; 2],
    vbuf: [Vec<f64>; 2],
    // for the TUI
    load: f64,
    f_fan: f64,
    f_blade: f64,
    lv_fan: f64,
    lv_blade: f64,
    lv_cores: f64,
}

impl MachineCpu {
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
        MachineCpu {
            sr,
            rng,
            lp: Default::default(),
            norm: Norm::new(),
            fan_g: 0.0,
            blade_g: 0.0,
            blade_ph: (1.0, 0.0),
            voices,
            buf: [Vec::new(), Vec::new()],
            vbuf: [Vec::new(), Vec::new()],
            load: 0.0,
            f_fan: 200.0,
            f_blade: 36.0,
            lv_fan: 0.0,
            lv_blade: 0.0,
            lv_cores: 0.0,
        }
    }

    pub fn render(&mut self, load: f64, cores: Option<&[f64]>, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let (dt, nf) = (n as f64 / sr, n as f64);

        // fan: mostly-correlated noise (sounds like one source), cutoff spins up with load
        self.load = load;
        self.f_fan = explerp(200.0, 2600.0, load);
        let c = Coefs::lp2(self.f_fan, sr);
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
        let g = db(lerp(-42.0, -18.0, load));
        let (g0, dg) = (self.fan_g * k, (g - self.fan_g) * k / nf);
        let mut ss = 0.0;
        for i in 0..n {
            let gi = g0 + dg * i as f64;
            let (a, b) = (self.buf[0][i] * gi, self.buf[1][i] * gi);
            l[i] += a;
            r[i] += b;
            ss += a * a + b * b;
        }
        self.fan_g = g;
        self.lv_fan = rms_of(ss, n);

        // blade-pass tone with a couple of harmonics (mono, both channels)
        let f = lerp(36.0, 125.0, load);
        self.f_blade = f;
        let w = 2.0 * PI * f / sr;
        let (rc, rs) = (w.cos(), w.sin());
        let (mut pc, mut ps) = self.blade_ph;
        let g = db(lerp(-50.0, -30.0, load));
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
        let norm = db(-30.0) / (self.voices.len() as f64 / 4.0).max(1.0).sqrt();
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

    pub fn channels(&self, out: &mut Vec<Channel>) {
        let f = self.f_blade;
        let amax = self.voices.iter().fold(0.0f64, |m, v| m.max(v.amp)).max(1e-9);
        let mut tones: Vec<_> = self.voices.iter().map(|v| (v.freq, v.freq, v.amp / amax)).collect();
        tones.extend(self.voices.iter().map(|v| (2.0 * v.freq, 2.0 * v.freq, 0.45 * v.bright * v.amp / amax)));
        const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let spark: String = self.voices.iter().map(|v| SPARK[((v.bright * 8.0) as usize).min(7)]).collect();
        out.push(ch(Group::Cpu, "cpu fan", self.lv_fan, vec![(20.0, self.f_fan, 1.0)],
            format!("load {:3.0}%  lowpass {}", self.load * 100.0, hz(self.f_fan))));
        out.push(ch(Group::Cpu, "cpu blade tone", self.lv_blade,
            vec![(f, f, 1.0), (2.0 * f, 2.0 * f, 0.35), (3.0 * f, 3.0 * f, 0.12)], format!("{} + harmonics", hz(f))));
        out.push(ch(Group::Cpu, "cpu core voices", self.lv_cores, tones, format!("cores {spark}")));
    }
}

pub enum Cpu {
    Stream(StreamCpu),
    Machine(MachineCpu),
}

// --------------------------------------------------------------------------- crackle

/// Relay-like ticks; density follows context switches/s on a log scale.
pub struct Crackle {
    sr: f64,
    lo: f64,
    hi: f64,
    rng: Rng,
    clicks: Vec<Vec<f64>>,
    shots: OneShots,
    level: f64,
    ctxt: f64,
    density: f64,
}

impl Crackle {
    pub fn new(sr: f64, lo: f64, hi: f64, mut rng: Rng) -> Self {
        let clicks = (0..10).map(|_| make_click(&mut rng, sr, 7.0, (700.0, 4200.0), 1.1)).collect();
        Crackle { sr, lo, hi, rng, clicks, shots: OneShots::new(), level: 0.0, ctxt: 0.0, density: 0.0 }
    }

    pub fn render(&mut self, ctxt_rate: f64, l: &mut [f64], r: &mut [f64]) {
        let n = l.len();
        let x = logmap(ctxt_rate, self.lo, self.hi);
        let density = 0.3 * 200f64.powf(x); // 0.3/s at the low end ... 60/s at the high end
        self.ctxt = ctxt_rate;
        self.density = density;
        for _ in 0..self.rng.poisson(density * n as f64 / self.sr) {
            let c = &self.clicks[self.rng.below(self.clicks.len())];
            let g = db(-29.0) * self.rng.range(0.4, 1.0);
            let p = self.rng.range(0.15, 0.85);
            let off = self.rng.below(n);
            self.shots.add(c, g, p, off);
        }
        self.level = self.shots.take(l, r);
    }

    pub fn channels(&self, out: &mut Vec<Channel>) {
        out.push(ch(Group::Ctxt, "ctxt crackle", self.level, vec![(700.0, 4200.0, 1.0)],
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
        let hiss = |f1, f2, p| Hiss { smooth: Smooth::new(0.03, 0.35, 0.0), bp: Bandpass::new(f1, f2, sr), pan: pan_gains(p), g: 0.0, level: 0.0 };
        let ticks = [4600.0, 5200.0, 5900.0, 6600.0].iter().map(|&f| make_blip(sr, f, 4.0, 0.7, f)).collect();
        let dry = make_blip(sr, 1500.0, 260.0, 40.0, 1320.0);
        let d = (0.095 * sr) as usize;
        let ping = (0..dry.len()).map(|i| (dry[i] + if i >= d { 0.3 * dry[i - d] } else { 0.0 }) * db(-30.0)).collect();
        Net {
            sr,
            rng,
            rx: hiss(1100.0, 2900.0, 0.25),
            tx: hiss(2600.0, 6200.0, 0.75),
            mono: Vec::new(),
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

    /// Bit-crushed, packet-gated data hiss for one direction, added into (l, r).
    fn hiss(rng: &mut Rng, h: &mut Hiss, mono: &mut [f64], lvl: f64, duck: f64, l: &mut [f64], r: &mut [f64]) {
        let n = mono.len();
        let g = if lvl < 0.02 { 0.0 } else { db(lerp(-44.0, -21.0, lvl)) * (lvl / 0.08).min(1.0) * duck };
        let g0 = h.g;
        h.g = g;
        h.level = 0.0;
        if g <= 0.0 && g0 <= 0.0 {
            return;
        }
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
        let (dg, (pl, pr)) = ((g - g0) / n as f64, h.pan);
        let mut ss = 0.0;
        for i in 0..n {
            let x = mono[i] * (g0 + dg * i as f64);
            l[i] += x * pl;
            r[i] += x * pr;
            ss += x * x;
        }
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

    pub fn render(&mut self, m: &Metrics, l: &mut [f64], r: &mut [f64]) {
        let (sr, n) = (self.sr, l.len());
        let dt = n as f64 / sr;
        let lr = self.rx.smooth.step(logmap(m.rx_bps, 2e3, 6e7), dt);
        let lt = self.tx.smooth.step(logmap(m.tx_bps, 2e3, 6e7), dt);
        self.duck = (self.duck - dt).max(0.0);
        let duck = if self.duck > 0.0 { 0.15 } else { 1.0 };
        fit(&mut self.mono, n);
        Self::hiss(&mut self.rng, &mut self.rx, &mut self.mono, lr, duck, l, r);
        Self::hiss(&mut self.rng, &mut self.tx, &mut self.mono, lt, duck, l, r);

        // packet ticks
        let pps = m.rx_pps + m.tx_pps;
        let dens = 40.0 * logmap(pps, 20.0, 5e4).powf(1.5);
        self.tick_rate = dens;
        let rx_share = if pps > 0.0 { m.rx_pps / pps } else { 0.5 };
        for _ in 0..self.rng.poisson(dens * dt) {
            let t = &self.ticks[self.rng.below(self.ticks.len())];
            let g = db(-35.0) * self.rng.range(0.5, 1.0);
            let p = if self.rng.uniform() < rx_share { 0.25 } else { 0.75 };
            let off = self.rng.below(n);
            self.sh_ticks.add(t, g, p, off);
        }

        // new TCP connections
        self.count.conns += m.conns;
        self.count.retrans += m.retrans;
        for _ in 0..m.conns.min(4) {
            let g = self.rng.range(0.6, 1.0);
            let p = self.rng.range(0.35, 0.65);
            let off = self.rng.below(n);
            self.sh_ping.add(&self.ping, g, p, off);
        }

        // retransmits
        self.glitch_cool = (self.glitch_cool - dt).max(0.0);
        if m.retrans > 0 && self.glitch_cool == 0.0 {
            let g = self.glitch(logmap(m.retrans as f64, 1.0, 300.0));
            let p = self.rng.range(0.4, 0.6);
            let off = self.rng.below(n);
            self.sh_glitch.add(&g, 1.0, p, off);
            self.duck = g.len() as f64 / sr;
            self.glitch_cool = 0.45;
            self.count.glitches += 1;
        }

        // link state
        if let Some(ev) = m.link_event {
            self.link = Some((ev, m.link_iface.clone().unwrap_or_default()));
            let s = if ev == LinkEvent::Up { &self.sweep_up } else { &self.sweep_down };
            self.sh_sweep.add(s, 1.0, 0.5, 0);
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
        out.extend([
            ch(Group::Net, "net rx hiss  L", self.rx.level, vec![(1100.0, 2900.0, 1.0)], format!("rx {}", rate(m.rx_bps))),
            ch(Group::Net, "net tx hiss  R", self.tx.level, vec![(2600.0, 6200.0, 1.0)], format!("tx {}", rate(m.tx_bps))),
            ch(Group::Evt, "packet ticks", self.lv[0], vec![(4600.0, 6600.0, 1.0)],
                format!("{pps:7.0} pkt/s → {:4.1} ticks/s", self.tick_rate)),
            ch(Group::Evt, "new-conn ping", self.lv[1], vec![(1320.0, 1500.0, 1.0)], format!("{} connections so far", c.conns)),
            ch(Group::Evt, "retrans glitch", self.lv[2], vec![(70.0, 4000.0, 1.0)],
                format!("{} retransmits, {} bursts", c.retrans, c.glitches)),
            ch(Group::Evt, "link sweep", self.lv[3], vec![(70.0, 620.0 * 3.0, 1.0)], link),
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
