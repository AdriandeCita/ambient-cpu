//! Sums the layers, applies master gain and the tanh soft limiter, and emits s16le stereo.

use crate::dsp::{db, fast_tanh, Rng, Smooth};
use crate::layers::{Channel, Cpu, Crackle, Mix, Net};
use crate::source::Metrics;

/// Which layers exist; fixed for the life of the engine. (The CPU layer always does; its
/// noise bed, `cpu-mode`, is part of the `Mix`.)
pub struct Config {
    pub ctxt: bool,
    pub net: bool,
}

pub struct Engine {
    sr: f64,
    cpu: Cpu,
    crackle: Option<Crackle>,
    net: Option<Net>,
    load: Smooth,
    cores: Option<Vec<f64>>,
    mix: Mix,
    master: f64,
    master_to: f64,
    fade: f64,
    fade_to: f64,
    pub out_rms: f64,
    pub out_peak: f64,
    l: Vec<f64>,
    r: Vec<f64>,
    bytes: Vec<u8>,
}

impl Engine {
    pub fn new(sr: f64, cfg: &Config, mix: Mix, ncores: usize, rng: &mut Rng) -> Self {
        let master = db(mix.volume_db);
        Engine {
            sr,
            cpu: Cpu::new(sr, ncores, rng.fork()),
            crackle: cfg.ctxt.then(|| Crackle::new(sr, rng.fork())),
            net: cfg.net.then(|| Net::new(sr, rng.fork())),
            load: Smooth::new(0.8, 1.6, 0.0),
            cores: None,
            mix,
            master,
            master_to: master,
            fade: 1.0,
            fade_to: 1.0,
            out_rms: 0.0,
            out_peak: 0.0,
            l: Vec::new(),
            r: Vec::new(),
            bytes: Vec::new(),
        }
    }

    pub fn channels(&self) -> Vec<Channel> {
        let mut rows = Vec::with_capacity(12);
        self.cpu.channels(self.mix.bed, &mut rows);
        if let Some(c) = &self.crackle {
            c.channels(&mut rows);
        }
        if let Some(c) = &self.net {
            c.channels(&mut rows);
        }
        for row in &mut rows {
            row.muted = self.mix.g(row.id) == 0.0;
        }
        rows
    }

    /// New channel gains, cpu-mode, net-mode, ctxt-mode, ranges and volume (config reload). Gains ramp over the next block.
    pub fn set_mix(&mut self, mix: Mix) {
        self.master_to = db(mix.volume_db);
        self.mix = mix;
    }

    /// The last rendered block as interleaved s16le stereo bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Ramp the output to `target` (0 = silent, 1 = full) over the next block, for clean
    /// pause / resume / exit.
    pub fn fade_to(&mut self, target: f64) {
        self.fade_to = target;
    }

    /// Jump the output gain, e.g. to 0 before fading in.
    pub fn set_fade(&mut self, gain: f64) {
        self.fade = gain;
        self.fade_to = gain;
    }

    /// Render n frames into `bytes()`.
    pub fn render(&mut self, n: usize, m: &Metrics) {
        let dt = n as f64 / self.sr;
        let load = self.load.step(m.cpu, dt);
        if let Some(mc) = &m.cores {
            let c = self.cores.get_or_insert_with(Vec::new);
            if c.len() != mc.len() {
                *c = vec![0.0; mc.len()];
            }
            let k = 1.0 - (-dt / 0.6).exp();
            c.iter_mut().zip(mc).for_each(|(s, x)| *s += (x - *s) * k);
        }
        self.l.clear();
        self.l.resize(n, 0.0);
        self.r.clear();
        self.r.resize(n, 0.0);
        let (l, r) = (&mut self.l[..], &mut self.r[..]);
        let mix = &self.mix;
        self.cpu.render(load, self.cores.as_deref(), mix, l, r);
        if let Some(c) = &mut self.crackle {
            c.render(m.ctxt, mix, l, r);
        }
        if let Some(c) = &mut self.net {
            c.render(m, mix, l, r);
        }
        self.bytes.resize(4 * n, 0);
        let (mut ss, mut peak) = (0.0, 0.0f64);
        let (f0, df) = (self.fade, (self.fade_to - self.fade) / n as f64);
        let (m0, dm) = (self.master, (self.master_to - self.master) / n as f64);
        for (i, ((frame, &a), &b)) in self.bytes.as_chunks_mut::<4>().0.iter_mut().zip(l.iter()).zip(r.iter()).enumerate() {
            let g = (m0 + dm * i as f64) * (f0 + df * i as f64);
            let (ya, yb) = (fast_tanh(a * g), fast_tanh(b * g)); // soft limiter
            ss += ya * ya + yb * yb;
            peak = peak.max(ya.abs()).max(yb.abs());
            frame[..2].copy_from_slice(&((ya * 32767.0) as i16).to_le_bytes());
            frame[2..].copy_from_slice(&((yb * 32767.0) as i16).to_le_bytes());
        }
        self.fade = self.fade_to;
        self.master = self.master_to;
        self.out_rms = (ss / (2 * n) as f64).sqrt();
        self.out_peak = peak;
    }
}
