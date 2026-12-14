//! DSP building blocks: helpers, RNG, smoothers, Butterworth biquads, RMS normaliser,
//! one-shot event buffer and precomputed event sounds. All per-sample work is plain
//! scalar loops over f64; nothing here allocates per block.

use std::f64::consts::{PI, SQRT_2};

pub fn db(x: f64) -> f64 {
    10f64.powf(x / 20.0)
}

pub fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// Exponential interpolation, right for frequencies.
pub fn explerp(a: f64, b: f64, t: f64) -> f64 {
    a * (b / a).powf(t)
}

/// Map x on a log scale from [lo, hi] to [0, 1].
pub fn logmap(x: f64, lo: f64, hi: f64) -> f64 {
    if x <= lo {
        return 0.0;
    }
    ((x / lo).ln() / (hi / lo).ln()).min(1.0)
}

pub fn hz(f: f64) -> String {
    if f >= 1000.0 {
        format!("{:.1} kHz", f / 1e3)
    } else {
        format!("{:.0} Hz", f)
    }
}

/// tanh via its 7/6 Padé approximant: < 0.5 LSB of 16-bit output from the exact value for
/// |x| < 4, about 3x cheaper than libm. Beyond that (hard overdrive) fall back to libm.
#[inline(always)]
pub fn fast_tanh(x: f64) -> f64 {
    if x.abs() >= 4.0 {
        return x.tanh();
    }
    let x2 = x * x;
    x * (135135.0 + x2 * (17325.0 + x2 * (378.0 + x2))) / (135135.0 + x2 * (62370.0 + x2 * (3150.0 + 28.0 * x2)))
}

/// Equal-power pan gains (left, right), p in [0, 1] (0 = left).
pub fn pan_gains(p: f64) -> (f64, f64) {
    ((p * PI / 2.0).cos(), (p * PI / 2.0).sin())
}

// --------------------------------------------------------------------------- RNG

/// splitmix64. Cheap, good enough for audio noise and event jitter.
pub struct Rng {
    s: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng { s: seed }
    }

    pub fn from_entropy() -> Self {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let local = 0u8;
        Rng::new(t ^ ((std::process::id() as u64) << 32) ^ (&local as *const u8 as u64))
    }

    /// An independent generator seeded from this one.
    pub fn fork(&mut self) -> Rng {
        Rng::new(self.next_u64())
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.s = self.s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    #[inline]
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    #[inline]
    pub fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.uniform()
    }

    /// Uniform integer in [0, n).
    #[inline]
    pub fn below(&mut self, n: usize) -> usize {
        (((self.next_u64() >> 32) * n as u64) >> 32) as usize
    }

    /// Approximately standard normal: Irwin-Hall sum of four 16-bit uniforms, scaled to unit
    /// variance (bounded at ±3.46σ). One RNG step per sample, no log/sqrt/trig.
    #[inline]
    pub fn normal(&mut self) -> f64 {
        let x = self.next_u64();
        let s = (x & 0xFFFF) + ((x >> 16) & 0xFFFF) + ((x >> 32) & 0xFFFF) + (x >> 48);
        ((s as u32 as f64 + 2.0) * (1.0 / 65536.0) - 2.0) * 1.732_050_807_568_877_2 // u32: cheap int->float
    }

    pub fn poisson(&mut self, lam: f64) -> u64 {
        if !(lam > 0.0) {
            return 0;
        }
        if lam > 30.0 {
            return (lam + lam.sqrt() * self.normal()).round().max(0.0) as u64;
        }
        let l = (-lam).exp();
        let (mut k, mut p) = (0u64, 1.0);
        loop {
            p *= self.uniform();
            if p <= l {
                return k;
            }
            k += 1;
        }
    }
}

// --------------------------------------------------------------------------- smoothing

/// One-pole smoother with separate attack/release time constants (seconds).
pub struct Smooth {
    a: f64,
    r: f64,
    pub v: f64,
}

impl Smooth {
    pub fn new(attack: f64, release: f64, value: f64) -> Self {
        Smooth { a: attack, r: release, v: value }
    }

    pub fn step(&mut self, x: f64, dt: f64) -> f64 {
        let tau = if x > self.v { self.a } else { self.r };
        self.v += (x - self.v) * (1.0 - (-dt / tau).exp());
        self.v
    }
}

/// Running RMS normaliser, so filter sweeps change timbre but not loudness.
/// Loudness is then set explicitly by each layer's gain curve.
pub struct Norm {
    rms: Smooth,
}

impl Norm {
    pub fn new() -> Self {
        Norm { rms: Smooth::new(0.4, 0.4, 0.1) }
    }

    /// Feed a block's sum of squares over `count` samples; returns the gain to apply.
    pub fn gain(&mut self, sumsq: f64, count: usize, dt: f64) -> f64 {
        let r = self.rms.step((sumsq / count.max(1) as f64).sqrt() + 1e-9, dt);
        1.0 / r.max(1e-6)
    }
}

// --------------------------------------------------------------------------- filters

/// Biquad coefficients (a0 normalised to 1). First-order filters set b2 = a2 = 0.
#[derive(Clone, Copy, Default, Debug)]
pub struct Coefs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

fn clamp_fc(fc: f64, sr: f64) -> f64 {
    fc.max(10.0).min(sr / 2.0 * 0.95)
}

// Butterworth designs via the bilinear transform with prewarping, as scipy.signal.butter.
impl Coefs {
    pub fn lp1(fc: f64, sr: f64) -> Coefs {
        let k = (PI * clamp_fc(fc, sr) / sr).tan();
        let b = k / (1.0 + k);
        Coefs { b0: b, b1: b, b2: 0.0, a1: (k - 1.0) / (k + 1.0), a2: 0.0 }
    }

    pub fn lp2(fc: f64, sr: f64) -> Coefs {
        let k = (PI * clamp_fc(fc, sr) / sr).tan();
        let n = 1.0 / (1.0 + SQRT_2 * k + k * k);
        let b0 = k * k * n;
        Coefs { b0, b1: 2.0 * b0, b2: b0, a1: 2.0 * (k * k - 1.0) * n, a2: (1.0 - SQRT_2 * k + k * k) * n }
    }

    pub fn hp2(fc: f64, sr: f64) -> Coefs {
        let k = (PI * clamp_fc(fc, sr) / sr).tan();
        let n = 1.0 / (1.0 + SQRT_2 * k + k * k);
        Coefs { b0: n, b1: -2.0 * n, b2: n, a1: 2.0 * (k * k - 1.0) * n, a2: (1.0 - SQRT_2 * k + k * k) * n }
    }

    /// Order-2 Butterworth band-pass (4 poles), as two second-order sections, each normalised
    /// to unity gain at the band centre (where the full Butterworth band-pass has unity gain).
    pub fn bandpass(f1: f64, f2: f64, sr: f64) -> [Coefs; 2] {
        let w1 = (PI * f1.max(10.0) / sr).tan();
        let w2 = (PI * f2.min(sr / 2.0 * 0.95) / sr).tan();
        let (w0, bw) = ((w1 * w2).sqrt(), w2 - w1);
        // low-pass prototype pole (the other is its conjugate), mapped s -> (s² + w0²) / (s·bw)
        let pb = Cx::new(-1.0 / SQRT_2, 1.0 / SQRT_2).scale(bw);
        let disc = pb.mul(pb).sub(Cx::new(4.0 * w0 * w0, 0.0)).sqrt();
        let wc = 2.0 * w0.atan(); // digital centre frequency (rad/sample)
        let section = |s: Cx| {
            let z = Cx::new(1.0 + s.re, s.im).div(Cx::new(1.0 - s.re, -s.im)); // bilinear
            let (a1, a2) = (-2.0 * z.re, z.re * z.re + z.im * z.im);
            // |H(e^{jwc})| with numerator 1 - z^-2
            let e1 = Cx::new(wc.cos(), -wc.sin());
            let e2 = e1.mul(e1);
            let num = Cx::new(1.0 - e2.re, -e2.im);
            let den = Cx::new(1.0 + a1 * e1.re + a2 * e2.re, a1 * e1.im + a2 * e2.im);
            let g = den.abs() / num.abs();
            Coefs { b0: g, b1: 0.0, b2: -g, a1, a2 }
        };
        [section(pb.add(disc).scale(0.5)), section(pb.sub(disc).scale(0.5))]
    }
}

/// Transposed direct form II, like scipy's lfilter. Coefficients may change between blocks
/// while the state is kept.
#[derive(Clone, Copy, Default)]
pub struct Biquad {
    pub c: Coefs,
    z1: f64,
    z2: f64,
}

impl Biquad {
    pub fn new(c: Coefs) -> Self {
        Biquad { c, z1: 0.0, z2: 0.0 }
    }

    #[inline(always)]
    pub fn tick(&mut self, x: f64) -> f64 {
        let c = &self.c;
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

#[derive(Clone, Copy, Default)]
pub struct Bandpass {
    s: [Biquad; 2],
}

impl Bandpass {
    pub fn new(f1: f64, f2: f64, sr: f64) -> Self {
        let c = Coefs::bandpass(f1, f2, sr);
        Bandpass { s: [Biquad::new(c[0]), Biquad::new(c[1])] }
    }

    #[inline(always)]
    pub fn tick(&mut self, x: f64) -> f64 {
        let y = self.s[0].tick(x);
        self.s[1].tick(y)
    }
}

#[derive(Clone, Copy, Debug)]
struct Cx {
    re: f64,
    im: f64,
}

impl Cx {
    fn new(re: f64, im: f64) -> Cx {
        Cx { re, im }
    }
    fn add(self, o: Cx) -> Cx {
        Cx::new(self.re + o.re, self.im + o.im)
    }
    fn sub(self, o: Cx) -> Cx {
        Cx::new(self.re - o.re, self.im - o.im)
    }
    fn scale(self, k: f64) -> Cx {
        Cx::new(self.re * k, self.im * k)
    }
    fn mul(self, o: Cx) -> Cx {
        Cx::new(self.re * o.re - self.im * o.im, self.re * o.im + self.im * o.re)
    }
    fn div(self, o: Cx) -> Cx {
        let d = o.re * o.re + o.im * o.im;
        Cx::new((self.re * o.re + self.im * o.im) / d, (self.im * o.re - self.re * o.im) / d)
    }
    fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }
    fn sqrt(self) -> Cx {
        let r = self.abs();
        let re = ((r + self.re) / 2.0).sqrt();
        let im = ((r - self.re) / 2.0).sqrt();
        Cx::new(re, if self.im < 0.0 { -im } else { im })
    }
}

// --------------------------------------------------------------------------- one-shots

/// Accumulates short event sounds that may straddle block boundaries (stereo ring buffer).
/// Invariant: every frame outside [head, head + len) is zero.
pub struct OneShots {
    buf: Vec<[f64; 2]>,
    head: usize,
    len: usize,
}

impl OneShots {
    pub fn new() -> Self {
        OneShots { buf: vec![[0.0; 2]; 1 << 12], head: 0, len: 0 }
    }

    fn reserve(&mut self, frames: usize) {
        if frames <= self.buf.len() {
            return;
        }
        let mut nb = vec![[0.0; 2]; frames.next_power_of_two()];
        let mask = self.buf.len() - 1;
        for (i, f) in nb.iter_mut().enumerate().take(self.len) {
            *f = self.buf[(self.head + i) & mask];
        }
        self.buf = nb;
        self.head = 0;
    }

    /// Mix `wav * gain`, panned to p, starting `offset` frames into the next block.
    pub fn add(&mut self, wav: &[f64], gain: f64, p: f64, offset: usize) {
        let end = offset + wav.len();
        self.reserve(end);
        let (gl, gr) = pan_gains(p);
        let mask = self.buf.len() - 1;
        for (i, &x) in wav.iter().enumerate() {
            let f = &mut self.buf[(self.head + offset + i) & mask];
            f[0] += x * gain * gl;
            f[1] += x * gain * gr;
        }
        self.len = self.len.max(end);
    }

    /// Add the next n frames into (l, r); returns their RMS.
    pub fn take(&mut self, l: &mut [f64], r: &mut [f64]) -> f64 {
        let n = l.len();
        if self.len == 0 {
            return 0.0;
        }
        let mask = self.buf.len() - 1;
        let mut ss = 0.0;
        for i in 0..n.min(self.len) {
            let f = &mut self.buf[(self.head + i) & mask];
            l[i] += f[0];
            r[i] += f[1];
            ss += f[0] * f[0] + f[1] * f[1];
            *f = [0.0; 2];
        }
        self.head = (self.head + n) & mask;
        self.len = self.len.saturating_sub(n);
        (ss / (2 * n) as f64).sqrt()
    }
}

// --------------------------------------------------------------------------- precomputed sounds

/// Wood-block knock: a damped sine at f plus a faster-decaying inharmonic partial at 2.76 f
/// (weight 0.18), 0.5 ms attack. Pitched and short, so it stands out from band-passed noise.
pub fn make_knock(sr: f64, f: f64, length_ms: f64, decay_ms: f64) -> Vec<f64> {
    let n = (sr * length_ms / 1000.0) as usize;
    let tau = decay_ms / 1000.0;
    let mut w: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / sr;
            let body = (2.0 * PI * f * t).sin() * (-t / tau).exp();
            let partial = 0.18 * (2.0 * PI * 2.76 * f * t).sin() * (-t / (0.4 * tau)).exp();
            (body + partial) * (t / 0.0005).min(1.0)
        })
        .collect();
    let peak = w.iter().fold(0.0f64, |m, x| m.max(x.abs())).max(1e-12);
    w.iter_mut().for_each(|x| *x /= peak);
    w
}

/// Geiger-counter click, 30 ms, peak-normalized, shaped after a recorded counter but lower and
/// softer: a hollow strike (f and its 3rd harmonic, like a closed pipe; τ 1.2 / 0.6 ms) with a
/// soft snap (noise, τ 0.1 ms, one-pole low-pass at 3 kHz), a body ringing on at f (τ 12 ms),
/// and the tube's echoes of strike + snap (low-passed at 2.5 kHz) at 3.5, 11.5 and 19.5 ms.
pub fn make_geiger(sr: f64, f: f64, rng: &mut Rng) -> Vec<f64> {
    let n = (sr * 0.03) as usize;
    let lp = |fc: f64| 1.0 - (-2.0 * PI * fc / sr).exp();
    let (a_snap, a_echo) = (lp(3000.0), lp(2500.0));
    let (mut snap, mut wet) = (0.0, 0.0);
    let mut dry = vec![0.0; n]; // strike + snap
    let mut echo = vec![0.0; n]; // its low-passed copy, for the echoes
    let mut w = vec![0.0; n];
    for i in 0..n {
        let t = i as f64 / sr;
        let ph = 2.0 * PI * f * t;
        snap += (rng.normal() * (-t / 0.0001).exp() - snap) * a_snap;
        dry[i] = ph.sin() * (-t / 0.0012).exp() + 0.8 * (3.0 * ph).sin() * (-t / 0.0006).exp() + 0.3 * snap;
        wet += (dry[i] - wet) * a_echo;
        echo[i] = wet;
        w[i] = dry[i] + 0.16 * ph.sin() * (-t / 0.012).exp();
    }
    for (d, g) in [(0.0035, 0.3), (0.0115, 0.22), (0.0195, 0.12)] {
        let k = (d * sr) as usize;
        for i in k..n {
            w[i] += g * echo[i - k];
        }
    }
    let peak = w.iter().fold(0.0f64, |m, x| m.max(x.abs())).max(1e-12);
    w.iter_mut().for_each(|x| *x /= peak);
    w
}

/// Exponential glide f -> f_end over the whole length, 2 ms attack, exponential decay.
pub fn make_blip(sr: f64, f: f64, length_ms: f64, decay_ms: f64, f_end: f64) -> Vec<f64> {
    let n = (sr * length_ms / 1000.0) as usize;
    let t_last = (n.max(2) - 1) as f64 / sr;
    let mut ph = 0.0;
    (0..n)
        .map(|i| {
            let t = i as f64 / sr;
            ph += 2.0 * PI * f * (f_end / f).powf(t / t_last) / sr;
            let env = (-t / (decay_ms / 1000.0)).exp() * (t / 0.002).min(1.0);
            ph.sin() * env
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    // Reference coefficients from scipy.signal.butter (see SPEC §7).
    #[test]
    fn butterworth_matches_scipy() {
        let c = Coefs::hp2(650.0, 48000.0);
        close(c.b0, 0.9416085878719884);
        close(c.a1, -1.8798047074987927);
        close(c.a2, 0.8866296439891614);
        let c = Coefs::lp1(1900.0, 48000.0);
        close(c.b0, 0.11111088213277936);
        close(c.a1, -0.7777782357344413);
        let c = Coefs::lp2(200.0, 48000.0);
        close(c.b0, 0.00016822370859146955);
        close(c.a1, -1.9629800893893397);
    }

    #[test]
    fn bandpass_matches_scipy_response() {
        // |H| of butter(2, (1100, 2900), 'bandpass', fs=48000) at a few frequencies
        let sr = 48000.0;
        let c = Coefs::bandpass(1100.0, 2900.0, sr);
        let mag = |f: f64| {
            let w = 2.0 * PI * f / sr;
            let e1 = Cx::new(w.cos(), -w.sin());
            let e2 = e1.mul(e1);
            c.iter().fold(1.0, |acc, s| {
                let num = Cx::new(s.b0 + s.b2 * e2.re, s.b2 * e2.im);
                let den = Cx::new(1.0 + s.a1 * e1.re + s.a2 * e2.re, s.a1 * e1.im + s.a2 * e2.im);
                acc * num.abs() / den.abs()
            })
        };
        for (f, want) in [(500.0, 0.09400958043066493), (1100.0, 0.7071067811865476),
                          (1800.0, 0.9999999932348084), (2900.0, 0.7071067811865476),
                          (8000.0, 0.04697460011148857)] {
            assert!((mag(f) - want).abs() < 1e-6, "f={f}: {} != {want}", mag(f));
        }
    }

    #[test]
    fn fast_tanh_within_half_lsb() {
        for i in 0..=100_000 {
            let x = -6.0 + 12.0 * i as f64 / 100_000.0;
            assert!((fast_tanh(x) - x.tanh()).abs() < 0.5 / 32768.0, "x={x}");
        }
    }

    #[test]
    fn normal_has_unit_variance() {
        let mut r = Rng::new(1);
        let n = 200_000;
        let (mut s, mut ss) = (0.0, 0.0);
        for _ in 0..n {
            let x = r.normal();
            s += x;
            ss += x * x;
        }
        assert!((s / n as f64).abs() < 0.01);
        assert!((ss / n as f64 - 1.0).abs() < 0.01);
    }
}
