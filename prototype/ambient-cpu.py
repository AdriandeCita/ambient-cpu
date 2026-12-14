#!/usr/bin/env python3
"""
ambient-cpu - ambient sonification of CPU and network activity (prototype).

Layers
  CPU       a blade tone spinning up with total load, plus one quiet voice per core
            tuned to a harmonic-series chord, over a noise bed (--cpu-mode):
    water   brown noise: a trickle at idle that deepens into a rushing torrent (default)
    fan     fan noise whose low-pass opens up with load
  Crackle    sparse Geiger-counter clicks driven by context switches/s (/proc/stat ctxt), or
             with --ctxt-mode wood wooden knocks
  Network    one "main" interface (default route, or --iface):
             rx/tx bytes/s -> dial-up modem warble (rx left, tx right): FSK bursts, a QAM data
                              roar under heavy traffic; or with --net-mode hiss bit-crushed data hiss
             packets/s     -> tiny high ticks
             new TCP conns -> sonar ping
             retransmits   -> glitch stutter
             link up/down  -> power sweep (any interface except lo, virtual ones included)

Live:     python3 prototype/ambient-cpu.py                      (plays through pacat / aplay / pw-cat)
          python3 prototype/ambient-cpu.py --cpu-mode fan --debug
          python3 prototype/ambient-cpu.py --tui                (live per-channel meters on the terminal)
Demo:     python3 prototype/ambient-cpu.py --simulate --render demo.wav --duration 60
          python3 prototype/ambient-cpu.py --simulate --tui     (watch the scenario while hearing it)
Config:   ~/.config/ambient-cpu/config.toml (or --config FILE), the same file as the Rust
          version's; command-line options override it, SIGHUP reloads it. One channel alone:
          python3 prototype/ambient-cpu.py --simulate --solo fan --render fan.wav

Requires numpy and scipy. Linux only (reads /proc and /sys).
"""
import argparse
import math
import os
import shutil
import signal
import subprocess
import sys
import time
import tomllib
import wave

import numpy as np
from scipy.signal import butter, lfilter

RNG = np.random.default_rng()


# --------------------------------------------------------------------------- helpers

def db(x):
    return 10.0 ** (x / 20.0)


def lerp(a, b, t):
    return a + (b - a) * t


def explerp(a, b, t):
    """Exponential interpolation, right for frequencies."""
    return a * (b / a) ** t


def logmap(x, lo, hi):
    """Map x on a log scale from [lo, hi] to [0, 1]."""
    if x <= lo:
        return 0.0
    return min(1.0, math.log(x / lo) / math.log(hi / lo))


def ramp(a, b, n):
    """Per-sample linear ramp; avoids zipper noise when gains change per block."""
    return np.linspace(a, b, n, endpoint=False)


def rms(x):
    return float(np.sqrt(np.mean(x * x))) if x.size else 0.0


def hz(f):
    return f"{f/1e3:.1f} kHz" if f >= 1000 else f"{f:.0f} Hz"


def pan(mono, p):
    """Equal-power pan, p in [0, 1] (0 = left)."""
    return np.vstack((mono * math.cos(p * math.pi / 2), mono * math.sin(p * math.pi / 2)))


class Smooth:
    """One-pole smoother with separate attack/release time constants (seconds)."""

    def __init__(self, attack, release=None, value=0.0):
        self.a, self.r, self.v = attack, (attack if release is None else release), value

    def step(self, x, dt):
        tau = self.a if x > self.v else self.r
        self.v += (x - self.v) * (1.0 - math.exp(-dt / tau))
        return self.v


class StateFilter:
    """Butterworth filter that keeps its state across blocks while its cutoff moves."""

    def __init__(self, order, btype):
        self.order, self.btype, self.zi = order, btype, None

    def process(self, x, fc, sr):  # x: (channels, n)
        nyq = sr / 2
        if isinstance(fc, tuple):
            w = (max(fc[0], 10) / nyq, min(fc[1], nyq * 0.95) / nyq)
        else:
            w = min(max(fc, 10), nyq * 0.95) / nyq
        b, a = butter(self.order, w, btype=self.btype)
        if self.zi is None or self.zi.shape[0] != x.shape[0]:
            self.zi = np.zeros((x.shape[0], max(len(a), len(b)) - 1))
        y, self.zi = lfilter(b, a, x, axis=1, zi=self.zi)
        return y


class Norm:
    """Running RMS normaliser, so filter sweeps change timbre but not loudness.
    Loudness is then set explicitly by each layer's gain curve."""

    def __init__(self, tau=0.4):
        self.rms = Smooth(tau, tau, 0.1)

    def __call__(self, x, dt):
        r = self.rms.step(float(np.sqrt(np.mean(x * x)) + 1e-9), dt)
        return x / max(r, 1e-6)


class OneShots:
    """Accumulates short event sounds that may straddle block boundaries."""

    def __init__(self):
        self.buf = np.zeros((2, 0))

    def add(self, wav, offset):
        end = offset + wav.shape[1]
        if end > self.buf.shape[1]:
            self.buf = np.pad(self.buf, ((0, 0), (0, end - self.buf.shape[1])))
        self.buf[:, offset:end] += wav

    def take(self, n):
        if self.buf.shape[1] < n:
            self.buf = np.pad(self.buf, ((0, 0), (0, n - self.buf.shape[1])))
        out, self.buf = self.buf[:, :n].copy(), self.buf[:, n:]
        return out


def make_knock(sr, f, length_ms, decay_ms):
    """Wood-block knock: damped sine at f plus a faster-decaying partial at 2.76 f (weight 0.18)."""
    t = np.arange(int(sr * length_ms / 1000)) / sr
    tau = decay_ms / 1000
    w = np.sin(2 * np.pi * f * t) * np.exp(-t / tau) + 0.18 * np.sin(2 * np.pi * 2.76 * f * t) * np.exp(-t / (0.4 * tau))
    w *= np.minimum(1, t / 0.0005)
    return w / np.max(np.abs(w))


def make_geiger(sr, f):
    """Geiger-counter click, 30 ms, peak-normalized, shaped after a recorded counter but lower and
    softer: a hollow strike (f and its 3rd harmonic, like a closed pipe; τ 1.2 / 0.6 ms) with a
    soft snap (noise, τ 0.1 ms, one-pole low-pass at 3 kHz), a body ringing on at f (τ 12 ms),
    and the tube's echoes of strike + snap (low-passed at 2.5 kHz) at 3.5, 11.5 and 19.5 ms."""
    t = np.arange(int(sr * 0.03)) / sr
    lp = lambda x, fc: lfilter([a := 1 - math.exp(-2 * math.pi * fc / sr)], [1, a - 1], x)
    ph = 2 * np.pi * f * t
    snap = lp(RNG.standard_normal(len(t)) * np.exp(-t / 0.0001), 3000)
    dry = np.sin(ph) * np.exp(-t / 0.0012) + 0.8 * np.sin(3 * ph) * np.exp(-t / 0.0006) + 0.3 * snap
    echo = lp(dry, 2500)
    w = dry + 0.16 * np.sin(ph) * np.exp(-t / 0.012)
    for d, g in ((0.0035, 0.3), (0.0115, 0.22), (0.0195, 0.12)):
        k = int(d * sr)
        w[k:] += g * echo[:len(t) - k]
    return w / np.max(np.abs(w))


def make_blip(sr, f, length_ms, decay_ms, f_end=None):
    n = int(sr * length_ms / 1000)
    t = np.arange(n) / sr
    f_end = f if f_end is None else f_end
    freq = f * (f_end / f) ** (t / t[-1])
    ph = 2 * np.pi * np.cumsum(freq) / sr
    env = np.exp(-t / (decay_ms / 1000)) * np.minimum(1, t / 0.002)
    return np.sin(ph) * env


# --------------------------------------------------------------------------- CPU layers

# Bed constants (SPEC §4.1): (idle, full load).
WATER_HP, WATER_LP, WATER_DB = (420, 30), (1100, 2000), (-42, -18)  # Hz 2nd-order HP, Hz 1st-order LP, dB
FAN_LP, FAN_DB = (140, 1300), (-45, -21)  # Hz 2nd-order LP, dB


class Water:
    """Brown-noise water: a trickle at idle that deepens into a rushing torrent with load."""

    def __init__(self, sr):
        self.sr = sr
        self.hp, self.lp = StateFilter(2, "highpass"), StateFilter(1, "lowpass")
        self.brown_zi = np.zeros((2, 1))
        self.norm = Norm()
        self.flow, self.flow_target = Smooth(0.3), 0.0
        self.g = 0.0
        self.level, self.load, self.f_hp, self.f_lp = 0.0, 0.0, WATER_HP[0], WATER_LP[0]  # for the TUI

    def render(self, n, load, mix):
        sr, dt = self.sr, n / self.sr
        self.load, self.f_hp, self.f_lp = load, explerp(*WATER_HP, load), explerp(*WATER_LP, load)
        # slow irregular swell, so it flows instead of hissing statically
        if RNG.random() < 0.08:
            self.flow_target = RNG.uniform(-1, 1)
        m = self.flow.step(self.flow_target, dt)
        g = db(lerp(*WATER_DB, load)) * (1 + 0.25 * m) * mix.g("water")
        if g == 0 and self.g == 0:  # not playing (other cpu-mode, or muted)
            self.level = 0.0
            return np.zeros((2, n))
        w = RNG.standard_normal((2, n))  # independent L/R = wide, enveloping
        brown, self.brown_zi = lfilter([0.1], [1, -0.995], w, axis=1, zi=self.brown_zi)
        # Mostly brown (the body of the water), a little white for the surface.
        x = w * lerp(0.35, 0.15, load) + brown * lerp(0.6, 1.0, load)
        x = self.hp.process(x, self.f_hp, sr)  # band opens downward
        x = self.lp.process(x, self.f_lp, sr)  # and a little upward
        out = self.norm(x, dt) * ramp(self.g, g, n)
        self.g = g
        self.level = rms(out)
        return out

    def channel(self):
        return ("water", "cpu", "cpu water", self.level, [(self.f_hp, self.f_lp, 1.0)],
                f"load {self.load * 100:3.0f}%  band {hz(self.f_hp)} – {hz(self.f_lp)}")


class Fan:
    """Mostly-correlated noise (sounds like one source) whose low-pass spins up with load."""

    def __init__(self, sr):
        self.sr = sr
        self.lp = StateFilter(2, "lowpass")
        self.norm = Norm()
        self.g = 0.0
        self.level, self.load, self.f_lp = 0.0, 0.0, FAN_LP[0]  # for the TUI

    def render(self, n, load, mix):
        dt = n / self.sr
        self.load, self.f_lp = load, explerp(*FAN_LP, load)
        g = db(lerp(*FAN_DB, load)) * mix.g("fan")
        if g == 0 and self.g == 0:
            self.level = 0.0
            return np.zeros((2, n))
        w = RNG.standard_normal((2, n))
        w = 0.75 * w[0:1] + 0.35 * w
        out = self.norm(self.lp.process(w, self.f_lp, self.sr), dt) * ramp(self.g, g, n)
        self.g = g
        self.level = rms(out)
        return out

    def channel(self):
        return ("fan", "cpu", "cpu fan", self.level, [(20, self.f_lp, 1.0)],
                f"load {self.load * 100:3.0f}%  lowpass {hz(self.f_lp)}")


class Cpu:
    """The CPU layer: a noise bed (water or fan) and a blade tone for total load, one voice per core."""

    HARM = [2, 3, 4, 5, 6, 8, 10, 12, 15, 16, 20, 24]  # harmonic series of 55 Hz: always consonant
    BASE = 55.0

    def __init__(self, sr, ncores):
        self.sr = sr
        self.water, self.fan = Water(sr), Fan(sr)
        self.blade_g = 0.0
        self.blade_ph = 0.0
        self.n = ncores
        idx = np.arange(ncores)
        self.freqs = np.array([self.BASE * self.HARM[i % len(self.HARM)] * (1 + 0.004 * (i // len(self.HARM)))
                               for i in idx])
        self.pans = 0.5 if ncores == 1 else 0.15 + 0.7 * idx / (ncores - 1)
        self.ph = RNG.uniform(0, 2 * np.pi, ncores)
        self.amp = np.zeros(ncores)
        self.f_blade = 36.0  # for the TUI
        self.lv_blade = self.lv_cores = 0.0
        self.cores_in = np.zeros(ncores)

    def render(self, n, load, cores, mix):
        sr = self.sr
        out = self.water.render(n, load, mix) + self.fan.render(n, load, mix)

        # blade-pass tone with a couple of harmonics
        f = self.f_blade = lerp(36, 125, load)
        ph = self.blade_ph + 2 * np.pi * f / sr * np.arange(1, n + 1)
        self.blade_ph = ph[-1] % (2 * np.pi)
        blade = np.sin(ph) + 0.35 * np.sin(2 * ph) + 0.12 * np.sin(3 * ph)
        g = db(lerp(-50, -30, load)) * mix.g("blade")
        blade = blade * ramp(self.blade_g, g, n)
        self.blade_g = g
        self.lv_blade = rms(blade)
        out += blade

        # per-core voices
        if cores is not None and len(cores) == self.n:
            tgt = db(-30) * np.clip(cores, 0, 1) ** 1.6 / math.sqrt(max(1, self.n / 4)) * mix.g("cores")
            t = np.arange(1, n + 1)
            ph = self.ph[:, None] + 2 * np.pi * self.freqs[:, None] / sr * t[None, :]
            self.ph = ph[:, -1] % (2 * np.pi)
            bright = np.clip(cores, 0, 1)[:, None]
            sig = np.sin(ph) + 0.45 * bright * np.sin(2 * ph)
            amp = self.amp[:, None] + (tgt - self.amp)[:, None] * (t[None, :] / n)
            self.amp = tgt
            sig *= amp
            p = np.atleast_1d(self.pans)[:, None] * (np.pi / 2)
            voices = np.vstack(((sig * np.cos(p)).sum(0), (sig * np.sin(p)).sum(0)))
            self.lv_cores, self.cores_in = rms(voices), bright[:, 0]
            out += voices
        return out

    def channels(self, bed):
        f, rel = self.f_blade, self.amp / max(float(self.amp.max()), 1e-9)
        tones = [(fc, fc, r) for fc, r in zip(self.freqs, rel)]
        tones += [(2 * fc, 2 * fc, 0.45 * c * r) for fc, r, c in zip(self.freqs, rel, self.cores_in)]
        spark = "".join("▁▂▃▄▅▆▇█"[min(7, int(c * 8))] for c in self.cores_in)
        return [(self.water if bed == "water" else self.fan).channel(),
                ("blade", "cpu", "cpu blade tone", self.lv_blade, [(f, f, 1.0), (2 * f, 2 * f, 0.35), (3 * f, 3 * f, 0.12)],
                 f"{hz(f)} + harmonics"),
                ("cores", "cpu", "cpu core voices", self.lv_cores, tones, f"cores {spark}")]


# Geiger clicks (SPEC §4.3, ctxt-mode "geiger"): speaker ring Hz, level dB, pan range.
GEIGER_F = (750, 850)
GEIGER_DB = -33  # ~3 dB under the knocks in RMS at the same density
GEIGER_PAN = (0.4, 0.6)  # one device, not knocks all around


class Crackle:
    """Wooden knocks or Geiger clicks (ctxt-mode); density follows context switches/s on a log scale."""

    def __init__(self, sr):
        self.sr = sr
        self.clicks = [make_knock(sr, 480 * (880 / 480) ** RNG.uniform(), 40, 9) for _ in range(10)]
        self.geiger = [make_geiger(sr, RNG.uniform(*GEIGER_F)) for _ in range(10)]
        self.mode = "wood"  # for the TUI
        self.shots = OneShots()
        self.level = self.ctxt = self.density = 0.0  # for the TUI

    def render(self, n, ctxt_rate, mix):
        x = logmap(ctxt_rate, *mix.ranges["ctxt"])
        density = 0.3 * 200 ** x  # 0.3/s at the low end ... 60/s at the high end
        self.ctxt, self.density, self.mode = ctxt_rate, density, mix.ctxt_mode
        geiger = self.mode == "geiger"
        for _ in range(RNG.poisson(density * n / self.sr)):
            bank = self.geiger if geiger else self.clicks
            c = bank[RNG.integers(len(bank))]
            if geiger:
                c, p = c * db(GEIGER_DB) * RNG.uniform(0.85, 1.0), RNG.uniform(*GEIGER_PAN)
            else:
                c, p = c * db(-35) * RNG.uniform(0.4, 1.0), RNG.uniform(0.15, 0.85)
            c, off = c * mix.g("crackle"), int(RNG.integers(n))
            if mix.g("crackle") > 0:
                self.shots.add(pan(c, p), off)
        out = self.shots.take(n)
        self.level = rms(out)
        return out

    def channels(self):
        label, bands = (("ctxt geiger", [(*GEIGER_F, 1.0), (3 * GEIGER_F[0], 3 * GEIGER_F[1], 0.3)]) if self.mode == "geiger"
                        else ("ctxt crackle", [(480, 880, 1.0), (1325, 2430, 0.18)]))
        return [("crackle", "ctxt", label, self.level, bands,
                 f"{self.ctxt / 1e3:7.1f}k ctxt/s → {self.density:4.1f} clicks/s")]


# --------------------------------------------------------------------------- network layer

# Modem constants (SPEC §4.4, net-mode "modem"): per direction mark / space Hz (FSK), QAM
# carrier Hz and band-pass Hz. rx is V.21's answer channel; tx sits higher, clear of the rx band.
MODEM = {"rx": (1650, 1850, 1750, (1300, 2300)), "tx": (2950, 3350, 3150, (2550, 3800))}
MODEM_BAUD = (150, 600)  # FSK bits/s, explerp with level
MODEM_QAM_BAUD = 600     # 16-QAM symbols/s
MODEM_DB = (-41, -18)    # 3 dB over the hiss curve: the raw signal is 4-5 dB quieter, so 1-3 dB under it


def segments(n, until, period, k):
    """Lengths of the k+1 runs in a block of n samples: what is left of the current symbol, then k
    new symbols of `period` samples, the last one cut at the block end. Returns (lengths, until)."""
    lens = np.full(k + 1, period)
    lens[0] = min(until, n)
    cut = int(lens.sum()) - n
    lens[-1] -= cut
    return lens, (until - n if k == 0 else cut)


class Modem:
    """Dial-up modem voice for one direction (net-mode "modem"). Bursts of async serial frames
    (start bit, 8 random data bits, stop bit) as continuous-phase FSK, mark below space like
    V.21; frames are on with probability lerp(0.2, 0.97, level) and the baud rate rises with level.
    From level 0.4 up, a 16-QAM "scrambled data" carrier fades in under the warble, like the end
    of a handshake. Gated with a 3 ms envelope (no clicks) and band-passed around the channel."""

    def __init__(self, sr, mark, space, carrier, band):
        self.sr, self.mark, self.space, self.carrier, self.band = sr, mark, space, carrier, band
        self.bp = butter(2, (band[0] / (sr / 2), band[1] / (sr / 2)), btype="bandpass")  # fixed band
        self.bp_zi = np.zeros(4)
        self.until, self.pos, self.bit, self.on = 0, 9, True, False  # bit: True = mark
        self.sym_until, self.sym = 0, 0j
        self.ph = self.cph = 0.0
        self.a = 1 - math.exp(-1 / (0.003 * sr))  # gate envelope, one pole
        self.zi = np.zeros(1)
        self.baud, self.q = MODEM_BAUD[0], 0.0  # for the TUI

    def render(self, n, lvl):
        sr = self.sr
        self.baud = explerp(*MODEM_BAUD, lvl)
        period = max(1, round(sr / self.baud))
        # FSK bits and frame gate
        k = max(0, -(-(n - self.until) // period))
        pos = (self.pos + 1 + np.arange(k)) % 10
        starts = pos == 0
        on = np.concatenate(([self.on], RNG.random(int(starts.sum())) < lerp(0.2, 0.97, lvl)))[np.cumsum(starts)]
        bits = RNG.random(k) < 0.5
        bits[pos == 0], bits[pos == 9] = False, True  # start bit = space, stop bit = mark
        lens, self.until = segments(n, self.until, period, k)
        bit = np.repeat(np.concatenate(([self.bit], bits)), lens)
        gate = np.repeat(np.concatenate(([self.on], on)), lens).astype(float)
        if k:
            self.pos, self.bit, self.on = int(pos[-1]), bool(bits[-1]), bool(on[-1])
        ph = self.ph + np.cumsum(np.where(bit, self.mark, self.space) * (2 * math.pi / sr))
        self.ph = float(ph[-1]) % (2 * math.pi)
        x = np.sin(ph)
        # 16-QAM data carrier
        self.q = q = 0.5 * min(1.0, max(0.0, (lvl - 0.4) / 0.6))  # QAM's share of the power
        if q > 0:
            qp = max(1, round(sr / MODEM_QAM_BAUD))
            kq = max(0, -(-(n - self.sym_until) // qp))
            syms = RNG.choice((-3, -1, 1, 3), kq) + 1j * RNG.choice((-3, -1, 1, 3), kq)
            lens, self.sym_until = segments(n, self.sym_until, qp, kq)
            sym = np.repeat(np.concatenate(([self.sym], syms)), lens)
            if kq:
                self.sym = syms[-1]
            cph = self.cph + np.arange(1, n + 1) * (2 * math.pi * self.carrier / sr)
            self.cph = float(cph[-1]) % (2 * math.pi)
            qam = (sym.real * np.cos(cph) - sym.imag * np.sin(cph)) / math.sqrt(5)  # unit RMS
            x = math.sqrt(2 * (1 - q)) * x + math.sqrt(q) * qam
        else:
            x = math.sqrt(2) * x  # unit RMS
        env, self.zi = lfilter([self.a], [1, self.a - 1], gate, zi=self.zi)
        y, self.bp_zi = lfilter(*self.bp, x * env, zi=self.bp_zi)
        return y


class Net:
    def __init__(self, sr):
        self.sr = sr
        self.rx, self.tx = Smooth(0.03, 0.35), Smooth(0.03, 0.35)
        self.bp_rx, self.bp_tx = StateFilter(2, "bandpass"), StateFilter(2, "bandpass")
        self.g_rx = self.g_tx = 0.0
        self.modem = {c: Modem(sr, *MODEM[c]) for c in ("rx", "tx")}
        self.gm = {"rx": 0.0, "tx": 0.0}
        self.style = "hiss"  # for the TUI
        # one buffer per event kind, so the TUI can meter each one separately
        self.shots = {k: OneShots() for k in ("ticks", "ping", "glitch", "sweep")}
        self.lv = dict.fromkeys(("rx", "tx", "ticks", "ping", "glitch", "sweep"), 0.0)  # for the TUI
        self.m, self.lr, self.lt, self.tick_rate = None, 0.0, 0.0, 0.0
        self.n_conns = self.n_retrans = self.n_glitch = 0
        self.link = None  # last link event, (state, iface), for the TUI
        self.ticks = [make_blip(sr, f, 4, 0.7) for f in (4600, 5200, 5900, 6600)]
        ping = make_blip(sr, 1500, 260, 40, f_end=1320)
        echo = np.zeros(len(ping))
        d = int(0.095 * sr)
        echo[d:] = ping[:-d] * 0.3
        self.ping = (ping + echo) * db(-30)
        self.duck = 0.0
        self.glitch_cool = 0.0

    def _hiss(self, n, lvl, bp, band):
        w = RNG.standard_normal(n)
        k = int(round(lerp(10, 3, lvl)))           # sample-and-hold: grainier at low levels
        w = np.repeat(w[::k], k)[:n]
        w = np.round(w * 2.5) / 2.5                 # coarse quantisation = "digital"
        chunk = 160                                 # random gating = packetised chatter
        gate = RNG.random(-(-n // chunk)) < lerp(0.2, 0.97, lvl)
        w *= np.repeat(gate, chunk)[:n]
        return bp.process(w[None, :], band, self.sr)[0] * 3.0

    def _glitch(self, intensity):
        sr = self.sr
        parts = []
        for _ in range(int(3 + 3 * intensity)):
            m = int(sr * RNG.uniform(0.018, 0.035))
            t = np.arange(m) / sr
            buzz = np.sign(np.sin(2 * np.pi * RNG.uniform(70, 140) * t))
            crush = np.repeat(RNG.standard_normal(m // 12 + 1), 12)[:m]
            parts += [0.6 * buzz * crush * np.hanning(m), np.zeros(int(sr * RNG.uniform(0.01, 0.03)))]
        return np.concatenate(parts) * db(-31 + 7 * intensity)

    def _sweep(self, up):
        sr = self.sr
        m = int(0.55 * sr)
        t = np.arange(m) / sr
        f0, f1 = (90, 620) if up else (620, 70)
        freq = f0 * (f1 / f0) ** (t / t[-1])
        ph = 2 * np.pi * np.cumsum(freq) / sr
        s = np.sin(ph) + 0.3 * np.sin(2 * ph) + 0.15 * np.sin(3 * ph)
        env = (t / t[-1]) ** 0.5 if up else np.exp(-t / 0.2)  # power-up swells, power-down decays
        env = env * np.minimum(1, (t[-1] - t) / 0.02)
        return s * env * db(-24)

    def render(self, n, m, mix):
        sr, dt = self.sr, n / self.sr
        rg = mix.ranges
        lr = self.rx.step(logmap(m["rx_bps"], *rg["net-bytes"]), dt)
        lt = self.tx.step(logmap(m["tx_bps"], *rg["net-bytes"]), dt)
        self.duck = max(0.0, self.duck - dt)
        duck = 0.15 if self.duck > 0 else 1.0

        self.m, self.lr, self.lt, self.style = m, lr, lt, mix.net_mode
        out = np.zeros((2, n))
        # net-mode picks the hiss or the modem; the other one ramps out over one block and stops
        for lvl, bp, band, p, attr in ((lr, self.bp_rx, (1100, 2900), 0.25, "g_rx"),
                                       (lt, self.bp_tx, (2600, 6200), 0.75, "g_tx")):
            c = attr[2:]
            fade = 0.0 if lvl < 0.02 else min(1.0, lvl / 0.08) * duck * mix.g(c)
            g = db(lerp(-44, -21, lvl)) * fade if mix.net_mode == "hiss" else 0.0
            gm = db(lerp(*MODEM_DB, lvl)) * fade if mix.net_mode == "modem" else 0.0
            g0, gm0 = getattr(self, attr), self.gm[c]
            x = np.zeros(n)
            if g > 0 or g0 > 0:
                x += self._hiss(n, lvl, bp, band) * ramp(g0, g, n)
            if gm > 0 or gm0 > 0:
                x += self.modem[c].render(n, lvl) * ramp(gm0, gm, n)
            x = pan(x, p)
            self.lv[c] = rms(x)
            out += x
            setattr(self, attr, g)
            self.gm[c] = gm

        # packet ticks
        pps = m["rx_pps"] + m["tx_pps"]
        dens = self.tick_rate = 40 * logmap(pps, *rg["net-packets"]) ** 1.5
        rx_share = m["rx_pps"] / pps if pps > 0 else 0.5
        for _ in range(RNG.poisson(dens * dt)):
            t = self.ticks[RNG.integers(len(self.ticks))] * db(-35) * RNG.uniform(0.5, 1) * mix.g("ticks")
            p, off = 0.25 if RNG.random() < rx_share else 0.75, int(RNG.integers(n))
            if mix.g("ticks") > 0:
                self.shots["ticks"].add(pan(t, p), off)

        # new TCP connections
        self.n_conns += int(m["conns"])
        self.n_retrans += int(m["retrans"])
        for _ in range(min(int(m["conns"]), 4)):
            g, p, off = RNG.uniform(0.6, 1) * mix.g("ping"), RNG.uniform(0.35, 0.65), int(RNG.integers(n))
            if g > 0:
                self.shots["ping"].add(pan(self.ping * g, p), off)

        # retransmits
        self.glitch_cool = max(0.0, self.glitch_cool - dt)
        if m["retrans"] > 0 and self.glitch_cool == 0:
            g = self._glitch(logmap(m["retrans"], *rg["retrans"]))
            p, off = RNG.uniform(0.4, 0.6), int(RNG.integers(n))
            if mix.g("glitch") > 0:  # the hiss only drops back for a glitch you can hear
                self.shots["glitch"].add(pan(g * mix.g("glitch"), p), off)
                self.duck = len(g) / sr
            self.glitch_cool = 0.45
            self.n_glitch += 1

        # link state
        if m.get("link_event"):
            self.link = (m["link_event"], m.get("link_iface"))
            if mix.g("sweep") > 0:
                self.shots["sweep"].add(pan(self._sweep(m["link_event"] == "up") * mix.g("sweep"), 0.5), 0)

        for k, s in self.shots.items():
            x = s.take(n)
            self.lv[k] = rms(x)
            out += x
        return out

    def channels(self):
        m, lv = self.m or {}, self.lv
        rate = lambda b: f"{b / 1e6:6.1f} MB/s" if b >= 1e6 else f"{b / 1e3:6.1f} kB/s"
        pps = m.get("rx_pps", 0) + m.get("tx_pps", 0)
        sw = 620 * 3
        if self.style == "modem":
            def row(c, side):
                md = self.modem[c]
                bands = [(md.mark, md.mark, 1.0), (md.space, md.space, 1.0), (*md.band, md.q)]
                return (c, "net", f"net {c} modem {side}", lv[c], bands,
                        f"{c} {rate(m.get(c + '_bps', 0))}  {md.baud:3.0f} baud")
            rows = [row("rx", "L"), row("tx", "R")]
        else:
            rows = [("rx", "net", "net rx hiss  L", lv["rx"], [(1100, 2900, 1.0)], f"rx {rate(m.get('rx_bps', 0))}"),
                    ("tx", "net", "net tx hiss  R", lv["tx"], [(2600, 6200, 1.0)], f"tx {rate(m.get('tx_bps', 0))}")]
        return rows + [
                ("ticks", "evt", "packet ticks", lv["ticks"], [(4600, 6600, 1.0)],
                 f"{pps:7.0f} pkt/s → {self.tick_rate:4.1f} ticks/s"),
                ("ping", "evt", "new-conn ping", lv["ping"], [(1320, 1500, 1.0)], f"{self.n_conns} connections so far"),
                ("glitch", "evt", "retrans glitch", lv["glitch"], [(70, 4000, 1.0)],
                 f"{self.n_retrans} retransmits, {self.n_glitch} bursts"),
                ("sweep", "evt", "link sweep", lv["sweep"], [(70, sw, 1.0)], f"last: {self.link[1]} {self.link[0]}" if self.link else "no link changes yet")]


# --------------------------------------------------------------------------- metric sources

def read_stat():
    total, cores, ctxt = None, [], 0
    with open("/proc/stat") as f:
        for line in f:
            if line.startswith("cpu"):
                p = line.split()
                v = list(map(int, p[1:9]))  # user nice system idle iowait irq softirq steal
                idle = v[3] + v[4]
                pair = (sum(v) - idle, sum(v))
                if p[0] == "cpu":
                    total = pair
                else:
                    cores.append(pair)
            elif line.startswith("ctxt"):
                ctxt = int(line.split()[1])
    return total, cores, ctxt


def default_iface():
    best = None
    try:
        with open("/proc/net/route") as f:
            next(f)
            for line in f:
                p = line.split()
                if p[1] == "00000000" and int(p[3], 16) & 1:
                    metric = int(p[6])
                    if best is None or metric < best[1]:
                        best = (p[0], metric)
    except OSError:
        pass
    if best:
        return best[0]
    for name in sorted(os.listdir("/sys/class/net")):  # IPv6-only or no default route
        if name != "lo" and os.path.exists(f"/sys/class/net/{name}/device"):
            return name
    return None


def read_netdev(iface):
    with open("/proc/net/dev") as f:
        for line in f:
            if ":" in line:
                name, data = line.split(":", 1)
                if name.strip() == iface:
                    v = data.split()
                    return int(v[0]), int(v[1]), int(v[8]), int(v[9])
    return None


def read_tcp():
    with open("/proc/net/snmp") as f:
        tcp = [l.split() for l in f if l.startswith("Tcp:")]
    d = dict(zip(tcp[0][1:], map(int, tcp[1][1:])))
    return d["ActiveOpens"] + d["PassiveOpens"], d["RetransSegs"]


def read_carrier(iface):
    try:
        with open(f"/sys/class/net/{iface}/carrier") as f:
            return f.read().strip() == "1"
    except OSError:
        return False if os.path.exists(f"/sys/class/net/{iface}") else None


def scan_links():
    """Carrier state of every interface except lo (physical, VPN, Docker veth/bridges...).
    An interface that is admin-down or missing counts as down."""
    try:
        names = os.listdir("/sys/class/net")
    except OSError:
        return {}
    return {n: bool(read_carrier(n)) for n in names if n != "lo"}


class LiveSource:
    LINK_SCAN = 0.25  # seconds between carrier scans of all interfaces
    STAT_EVERY = 4    # polls between /proc/stat reads (CPU is smoothed over >= 0.6 s; ~6 Hz is plenty)
    def __init__(self, iface=None, want_net=True):
        self.fixed_iface, self.want_net = iface, want_net
        self.iface = iface or (default_iface() if want_net else None)
        self.last_detect = time.monotonic()
        self.prev_stat = read_stat()
        self.prev_t = self.stat_t = time.monotonic()
        self.polls, self.cpu = 0, (0.0, None, 0.0)  # last cpu, cores, ctxt; repeated between reads
        self.prev_net = self._net_snapshot()
        self.links = scan_links() if want_net else {}
        self.last_link_scan = time.monotonic()
        self.link_queue = []  # (state, iface): at most one event per poll goes out

    def _net_snapshot(self):
        if not self.iface:
            return None
        dev = read_netdev(self.iface)
        try:
            tcp = read_tcp()
        except (OSError, KeyError, IndexError):
            tcp = (0, 0)
        return None if dev is None else dev + tcp

    def poll(self):
        now = time.monotonic()
        dt = max(now - self.prev_t, 1e-3)
        self.prev_t = now
        m = dict(cpu=0.0, cores=None, ctxt=0.0, rx_bps=0.0, tx_bps=0.0, rx_pps=0.0, tx_pps=0.0,
                 conns=0, retrans=0, link_event=None, link_iface=None, iface=self.iface)

        if self.polls % self.STAT_EVERY == 0:
            (b1, t1), cores1, c1 = read_stat()
            (b0, t0), cores0, c0 = self.prev_stat
            self.prev_stat = ((b1, t1), cores1, c1)
            stat_dt, self.stat_t = max(now - self.stat_t, 1e-3), now
            cpu = (b1 - b0) / (t1 - t0) if t1 > t0 else 0.0
            cores = None
            if len(cores1) == len(cores0):
                cores = np.array([(b - pb) / (t - pt) if t > pt else 0.0
                                  for (b, t), (pb, pt) in zip(cores1, cores0)])
            self.cpu = (cpu, cores, max(0, c1 - c0) / stat_dt)
        self.polls += 1
        m["cpu"], m["cores"], m["ctxt"] = self.cpu

        if not self.want_net:
            return m
        if not self.fixed_iface and now - self.last_detect > 5:
            self.last_detect = now
            new = default_iface()
            if new != self.iface:
                self.iface, self.prev_net = new, None
                m["iface"] = new

        # Link events on all interfaces. Appearing with carrier = up, vanishing while up = down.
        if now - self.last_link_scan >= self.LINK_SCAN:
            self.last_link_scan = now
            cur = scan_links()
            for name in sorted(cur.keys() | self.links.keys()):
                was, is_up = self.links.get(name, False), cur.get(name, False)
                if was != is_up:
                    self.link_queue.append(("up" if is_up else "down", name))
            self.links = cur
        if self.link_queue:
            m["link_event"], m["link_iface"] = self.link_queue.pop(0)

        if not self.iface:
            return m

        snap = self._net_snapshot()
        if snap and self.prev_net:
            d = [max(0, a - b) for a, b in zip(snap, self.prev_net)]  # counter reset -> 0
            m.update(rx_bps=d[0] / dt, rx_pps=d[1] / dt, tx_bps=d[2] / dt, tx_pps=d[3] / dt,
                     conns=d[4], retrans=d[5])
        self.prev_net = snap
        return m


class SimSource:
    """Scripted 60 s scenario for demos and tuning without loading the machine.
       0-8 idle + light browsing | 8-24 CPU ramps to 100%, download from 14 s
       24-32 full load, retransmits ~28 s | 32-42 one core pinned, upload
       ~46 s connection storm | 52-55 link down then up | rest idle"""

    def __init__(self, sr, ncores=8):
        self.sr, self.n, self.t = sr, ncores, 0.0
        self.burst = 0.0

    def poll(self, dt):
        t = self.t = self.t + dt
        n = self.n
        base = np.clip(0.05 + 0.03 * RNG.standard_normal(n), 0, 1)
        if 8 <= t < 24:
            cores = np.clip(base + (t - 8) / 16 * (0.95 + 0.05 * RNG.standard_normal(n)), 0, 1)
        elif 24 <= t < 32:
            cores = np.clip(0.97 + 0.03 * RNG.standard_normal(n), 0, 1)
        elif 32 <= t < 42:
            cores = base.copy()
            cores[2] = 1.0
        else:
            cores = base
        cpu = float(cores.mean())
        ctxt = 6e3 + cpu * 2.5e5 if not (32 <= t < 42) else 1.8e4
        ctxt *= math.exp(0.15 * RNG.standard_normal())

        rx = 1.5e3 * math.exp(0.5 * RNG.standard_normal())
        tx = 800 * math.exp(0.5 * RNG.standard_normal())
        if t < 8 or 46 < t < 52:  # browsing: random bursts
            if RNG.random() < 0.06:
                self.burst = 0.4
            if self.burst > 0:
                self.burst -= dt
                rx += 4e5 * math.exp(RNG.standard_normal())
                tx += 2e4 * math.exp(RNG.standard_normal())
        if 14 <= t < 26:
            rx += 3e7 * (0.8 + 0.2 * RNG.random())
            tx += 6e5
        if 34 <= t < 44:
            tx += 3e6 * (0.8 + 0.2 * RNG.random())
            rx += 8e4
        link_up = not (52 <= t < 55)
        if not link_up:
            rx = tx = 0.0
        conns = RNG.poisson(0.3 * dt)
        if 5 <= t < 6:
            conns += RNG.poisson(12 * dt)
        if 46 <= t < 47.5:
            conns += RNG.poisson(25 * dt)
        retrans = RNG.poisson(40 * dt / 0.1) if (28 <= t < 28.1 or 29.5 <= t < 29.6) else 0
        ev = None
        if t - dt < 52 <= t:
            ev = "down"
        if t - dt < 55 <= t:
            ev = "up"
        return dict(cpu=cpu, cores=cores, ctxt=ctxt, rx_bps=rx, tx_bps=tx, rx_pps=rx / 1200,
                    tx_pps=tx / 900, conns=conns, retrans=retrans, link_event=ev,
                    link_iface="sim0" if ev else None, iface="sim0")


# --------------------------------------------------------------------------- config

CHANNELS = ("water", "fan", "blade", "cores", "crackle", "rx", "tx", "ticks", "ping", "glitch", "sweep")
GROUPS = {"cpu": ("water", "fan", "blade", "cores"), "net": ("rx", "tx"), "events": ("ticks", "ping", "glitch", "sweep")}
RANGES = {"ctxt": (3e3, 5e5), "net-bytes": (2e3, 6e7), "net-packets": (20.0, 5e4), "retrans": (1.0, 300.0)}
OUTS = ("auto", "alsa", "pacat", "aplay", "pw-cat", "stdout")
CLI_ONLY = ("config", "no-config", "simulate", "render", "duration", "debug", "tui", "help", "h")
RESTART_ONLY = ("iface", "net", "ctxt", "netlink", "tray", "rate", "block", "out", "device")


def default_settings():
    """Every setting, keyed as in the config file (SPEC §5)."""
    return {"cpu-mode": "water", "net-mode": "modem", "ctxt-mode": "geiger", "iface": None, "net": True, "ctxt": True, "netlink": True, "tray": True,
            "volume": 0.0, "rate": 48000, "block": 2048, "out": "auto", "device": "default", "tui-lag": None,
            "mute": [], "solo": [], "gain": dict.fromkeys(CHANNELS, 0.0), "range": dict(RANGES)}


def default_config_path():
    base = os.environ.get("XDG_CONFIG_HOME") or (os.environ.get("HOME") and os.path.join(os.environ["HOME"], ".config"))
    return os.path.join(base, "ambient-cpu", "config.toml") if base else None


def kind(v):
    return {bool: "a boolean", int: "an integer", float: "a float", str: "a string", list: "an array",
            dict: "a table"}.get(type(v), "a date or time")


def cpu_mode(v):
    if v in ("water", "fan"):
        return v
    if v in ("stream", "machine"):
        raise ValueError(f"expected \"water\" or \"fan\", got \"{v}\" (the core tones now always play; "
                         "\"stream\" became \"water\", \"machine\" became \"fan\")")
    raise ValueError(f"expected \"water\" or \"fan\", got \"{v}\"")


def net_mode(v):
    if v in ("hiss", "modem"):
        return v
    raise ValueError(f"expected \"hiss\" or \"modem\", got \"{v}\"")


def ctxt_mode(v):
    if v in ("wood", "geiger"):
        return v
    raise ValueError(f"expected \"wood\" or \"geiger\", got \"{v}\"")


def check_channel(name, groups):
    if name in CHANNELS or (groups and name in GROUPS):
        return name
    g = "; groups: cpu, net, events" if groups else ""
    raise ValueError(f"unknown channel '{name}' (channels: {', '.join(CHANNELS)}{g})")


def finite(v):
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        raise ValueError(f"expected a number, got {kind(v)}")
    if not math.isfinite(v):
        raise ValueError("must be a finite number")
    return float(v)


def line_of(text, table, key=None):
    """Line number of `key = ...` in [table] ('' = top level), or of the [table] header."""
    cur = ""
    for i, line in enumerate(text.splitlines(), 1):
        t = line.strip()
        if t.startswith("[") and not t.startswith("[["):
            cur = t[1:].split("]")[0].strip()
            if key is None and cur == table:
                return i
        elif key is not None and cur == table and t.split("=")[0].strip() == key:
            return i
    return "?"


def apply_config(cfg, s, text=""):
    """Validate a parsed TOML document into settings s; raises ValueError("LINE: where: what")
    at the first problem, in file order."""
    for key, v in cfg.items():
        if isinstance(v, dict):
            if key not in ("gain", "range"):
                raise ValueError(f"{line_of(text, key)}: unknown table [{key}] (tables: [gain], [range])")
            for k, x in v.items():
                try:
                    if key == "gain":
                        if k not in CHANNELS:
                            raise ValueError(f"not a channel '{k}' (channels: {', '.join(CHANNELS)})")
                        s["gain"][k] = finite(x)
                    else:
                        if k not in RANGES:
                            raise ValueError("unknown range (ranges: ctxt, net-bytes, net-packets, retrans)")
                        if not isinstance(x, list):
                            raise ValueError(f"expected [lo, hi], got {kind(x)}")
                        if len(x) != 2:
                            raise ValueError(f"expected [lo, hi], got {len(x)} values")
                        lo, hi = finite(x[0]), finite(x[1])
                        if not 0 < lo < hi:
                            raise ValueError(f"need 0 < lo < hi, got [{lo:g}, {hi:g}]")
                        s["range"][k] = (lo, hi)
                except ValueError as e:
                    raise ValueError(f"{line_of(text, key, k)}: [{key}] {k}: {e}") from None
            continue
        try:
            if key in ("cpu-mode", "net-mode", "ctxt-mode"):
                if not isinstance(v, str):
                    raise ValueError(f"expected a string, got {kind(v)}")
                {"cpu-mode": cpu_mode, "net-mode": net_mode, "ctxt-mode": ctxt_mode}[key](v)
            elif key in ("iface", "device", "out"):
                if not isinstance(v, str):
                    raise ValueError(f"expected a string, got {kind(v)}")
                if key == "iface" and not v:
                    raise ValueError("must not be empty")
                if key == "out" and v not in OUTS:
                    raise ValueError(f"expected one of {', '.join(OUTS)}, got \"{v}\"")
            elif key in ("net", "ctxt", "netlink", "tray"):
                if not isinstance(v, bool):
                    raise ValueError(f"expected true or false, got {kind(v)}")
            elif key == "volume":
                v = finite(v)
            elif key in ("rate", "block"):
                if isinstance(v, bool) or not isinstance(v, int):
                    raise ValueError(f"expected an integer, got {kind(v)}")
            elif key == "tui-lag":
                v = finite(v)
                if v < 0:
                    raise ValueError("must be >= 0")
            elif key in ("mute", "solo"):
                if not isinstance(v, list):
                    raise ValueError(f"expected an array of channel names, got {kind(v)}")
                for x in v:
                    if not isinstance(x, str):
                        raise ValueError(f"expected a string, got {kind(x)}")
                    check_channel(x, True)
            elif key in ("ctxt-lo", "ctxt-hi"):
                raise ValueError("not a config key; use [range] ctxt = [lo, hi]")
            elif key in ("no-net", "no-ctxt", "no-netlink", "no-tray"):
                raise ValueError("not a config key; use net / ctxt / netlink / tray = false")
            elif key in CLI_ONLY:
                raise ValueError("command-line only, not a config key")
            else:
                raise ValueError("unknown key")
        except ValueError as e:
            raise ValueError(f"{line_of(text, '', key)}: {key}: {e}") from None
        s[key] = v


def apply_cli(args, s):
    """Command-line options override the file."""
    for key in ("cpu_mode", "net_mode", "ctxt_mode", "iface", "volume", "rate", "block", "out", "tui_lag"):
        if getattr(args, key) is not None:
            s[key.replace("_", "-")] = getattr(args, key)
    for key in ("net", "ctxt"):
        if getattr(args, "no_" + key):
            s[key] = False
    for key in ("mute", "solo"):
        if getattr(args, key) is not None:
            s[key] = getattr(args, key)
    for ch, val in args.gain or []:
        s["gain"][ch] = val
    lo, hi = s["range"]["ctxt"]
    s["range"]["ctxt"] = (args.ctxt_lo if args.ctxt_lo is not None else lo, args.ctxt_hi if args.ctxt_hi is not None else hi)


def validate(s):
    if s["rate"] < 8000:
        raise ValueError("rate must be >= 8000")
    if s["block"] <= 0:
        raise ValueError("block must be > 0")
    for name, (lo, hi) in s["range"].items():
        if not (0 < lo < hi and math.isfinite(hi)):
            raise ValueError(f"range {name}: need 0 < lo < hi, got [{lo:g}, {hi:g}]")


def load_settings(path, required, args):
    """Defaults, then the config file, then the command line. Returns (settings, file read);
    raises ValueError with the first problem."""
    s, read = default_settings(), False
    if path:
        try:
            with open(path, "rb") as f:
                text = f.read().decode()
            cfg = tomllib.loads(text)
            read = True
        except FileNotFoundError:
            if required:
                raise ValueError(f"{path}: no such file") from None
        except OSError as e:
            raise ValueError(f"{path}: {e.strerror}") from None
        except (tomllib.TOMLDecodeError, UnicodeDecodeError) as e:
            raise ValueError(f"{path}: {e}") from None
        if read:
            try:
                apply_config(cfg, s, text)
            except ValueError as e:
                raise ValueError(f"{path}:{e}") from None
    apply_cli(args, s)
    try:
        validate(s)
    except ValueError as e:
        raise ValueError(f"{path} (with the command line): {e}" if read else str(e)) from None
    return s, read


def modes(s):
    return f"cpu-mode {s['cpu-mode']}; net-mode {s['net-mode']}; ctxt-mode {s['ctxt-mode']}"


def mix_summary(s):
    parts = []
    if s["volume"] != 0:
        parts.append(f"volume {s['volume']:+g} dB")
    if s["solo"]:
        parts.append("solo " + ",".join(s["solo"]))
    if s["mute"]:
        parts.append("mute " + ",".join(s["mute"]))
    gains = [f"{c} {g:+g} dB" for c, g in s["gain"].items() if g != 0]
    if gains:
        parts.append("gain " + ", ".join(gains))
    return "; ".join(parts) or None


class Mix:
    """What a reload can change while running: per-channel linear gains (0 = muted), cpu-mode,
    net-mode, ctxt-mode, ranges, volume."""

    def __init__(self, s):
        expand = lambda names: {c for n in names for c in GROUPS.get(n, (n,))}
        muted, solo = expand(s["mute"]), expand(s["solo"])
        self.gain = {c: 0.0 if c in muted or (solo and c not in solo) else db(s["gain"][c]) for c in CHANNELS}
        self.ranges = dict(s["range"])
        self.volume_db = s["volume"]
        self.bed = s["cpu-mode"]
        self.net_mode = s["net-mode"]
        self.ctxt_mode = s["ctxt-mode"]

    def g(self, c):
        """Linear gain of a channel; 0 for the bed that cpu-mode didn't pick."""
        if c in ("water", "fan") and c != self.bed:
            return 0.0
        return self.gain[c]


# --------------------------------------------------------------------------- engine + output

class Engine:
    def __init__(self, sr, s, ncores):
        self.sr = sr
        self.cpu = Cpu(sr, ncores)
        self.crackle = Crackle(sr) if s["ctxt"] else None
        self.net = Net(sr) if s["net"] else None
        self.load = Smooth(0.8, 1.6)
        self.cores = None
        self.mix = Mix(s)
        self.master = self.master_to = db(self.mix.volume_db)
        self.out_rms = self.out_peak = 0.0

    def set_mix(self, mix):
        """New channel gains, cpu-mode, net-mode, ctxt-mode, ranges and volume (config reload); gains ramp over the next block."""
        self.mix, self.master_to = mix, db(mix.volume_db)

    def channels(self):
        """TUI rows: (group, label, rms, bands, info, muted)."""
        rows = self.cpu.channels(self.mix.bed)
        for layer in (self.crackle, self.net):
            if layer:
                rows += layer.channels()
        return [(group, label, level, bands, info, self.mix.g(ch) == 0) for ch, group, label, level, bands, info in rows]

    def render(self, n, m):
        dt = n / self.sr
        load = self.load.step(m["cpu"], dt)
        if m["cores"] is not None:
            if self.cores is None or len(self.cores) != len(m["cores"]):
                self.cores = np.zeros(len(m["cores"]))
            self.cores += (m["cores"] - self.cores) * (1 - math.exp(-dt / 0.6))
        out = self.cpu.render(n, load, self.cores, self.mix)
        if self.crackle:
            out += self.crackle.render(n, m["ctxt"], self.mix)
        if self.net:
            out += self.net.render(n, m, self.mix)
        out = np.tanh(out * ramp(self.master, self.master_to, n))  # soft limiter
        self.master = self.master_to
        self.out_rms, self.out_peak = rms(out), float(np.max(np.abs(out)))
        return (out.T * 32767).astype("<i2").tobytes()


class Tui:
    """Live per-channel meters on the terminal (stderr), in step with what is heard.

    Every rendered block leaves a snapshot of its channel levels, queued with the time its
    audio reaches the speaker; draw() shows the newest snapshot that is due. Each row has
    the channel's block RMS as a bar and a strip that marks where it sits in the spectrum
    (log 20 Hz - 20 kHz) and how loud it is there."""

    F_LO, F_HI, NCOL, BAR = 20.0, 20000.0, 36, 16
    DB_LO, DB_HI = -60.0, -12.0
    FALL = 30.0  # dB/s meter release, so short events stay visible for a moment
    COLOR = {"cpu": 214, "ctxt": 177, "net": 45, "evt": 159}
    SHADE = "░▒▓█"
    EIGHTHS = " ▏▎▍▌▋▊▉█"

    def __init__(self, f, title):
        self.f, self.title = f, title
        self.queue, self.shown, self.disp = [], None, {}
        self.t_draw = time.monotonic()
        self.f.write("\x1b[?1049h\x1b[?25l\x1b[2J")  # alternate screen, hide cursor
        self.f.flush()

    def close(self):
        self.f.write("\x1b[?25h\x1b[?1049l")
        self.f.flush()

    def push(self, play_at, eng):
        self.queue.append((play_at, eng.channels(), eng.out_rms, eng.out_peak))

    def col(self, freq):
        return math.log(freq / self.F_LO) / math.log(self.F_HI / self.F_LO) * self.NCOL

    def bar(self, x, width):
        cells = max(0.0, min(1.0, x)) * width
        full = int(cells)
        part = self.EIGHTHS[int((cells - full) * 8)] if full < width else ""
        return ("█" * full + part).ljust(width)

    def strip(self, bands, x, color):
        w = [0.0] * self.NCOL
        for lo, hi, wt in bands:
            c0 = max(0, min(self.NCOL - 1, int(self.col(max(lo, self.F_LO)))))
            c1 = max(0, min(self.NCOL - 1, int(self.col(max(hi, self.F_LO)))))
            for c in range(c0, c1 + 1):
                w[c] = max(w[c], wt)
        grid = {int(self.col(f)) for f in (100, 1000, 10000)}
        out = []
        for c, wt in enumerate(w):
            v = x * wt
            if v > 0.02:
                out.append(f"\x1b[38;5;{color}m{self.SHADE[min(3, int(v * 4))]}")
            elif wt > 0:
                out.append("\x1b[38;5;240m·")  # where the channel would sound, silent now
            else:
                out.append("\x1b[38;5;236m┊" if c in grid else " ")
        return "".join(out) + "\x1b[0m"

    def draw(self, now, self_pct):
        due = [q for q in self.queue if q[0] <= now]
        if not due:
            return
        self.queue = self.queue[len(due):]
        _, rows, out_rms, out_peak = due[-1]
        dt, self.t_draw = now - self.t_draw, now
        cols = shutil.get_terminal_size((100, 24)).columns
        lines = []
        out_db = 20 * math.log10(max(out_rms, 1e-9))
        lines.append(f"\x1b[1mambient-cpu\x1b[0m  {self.title}   self {self_pct:4.1f}% CPU")
        lines.append(f"{'master out':<16} {out_db:4.0f} \x1b[1m{self.bar((out_db + 60) / 60, self.BAR)}\x1b[0m"
                     f"  dBFS RMS (−60…0), peak {20 * math.log10(max(out_peak, 1e-9)):5.1f} dBFS")
        lines.append("")
        axis = [" "] * self.NCOL
        for f, lab in ((20, "20"), (100, "100"), (1000, "1k"), (10000, "10k")):
            c = int(self.col(f))
            axis[c:c + len(lab)] = lab
        lines.append(f"{'channel':<16} {'dB':>4} {'level':<{self.BAR}} │{''.join(axis)[:self.NCOL]}│ "
                     f"driven by")
        for group, label, level, bands, info, muted in rows:
            d = 20 * math.log10(max(level, 1e-9))
            d = self.disp[label] = max(d, self.disp.get(label, -120.0) - self.FALL * dt)
            x = (d - self.DB_LO) / (self.DB_HI - self.DB_LO)
            color = 240 if muted else self.COLOR[group]  # muted: grey row, tail still fades
            num = f"{d:4.0f}" if d > self.DB_LO else (" off" if muted else "   ·")
            room = max(0, cols - (16 + 1 + 4 + 1 + self.BAR + 2 + self.NCOL + 2))
            info = f"\x1b[38;5;240m{('muted · ' + info)[:room]}\x1b[0m" if muted else info[:room]
            lines.append(f"\x1b[38;5;{color}m{label:<16}\x1b[0m {num} "
                         f"\x1b[38;5;{color}m{self.bar(x, self.BAR)}\x1b[0m │"
                         f"{self.strip(bands, x, color)}│ {info}")
        lines.append("")
        lines.append("\x1b[38;5;244mlevel = block RMS in dBFS (−60…−12) · strip = where each channel sits "
                     "in the spectrum, 20 Hz–20 kHz log · Ctrl-C quits\x1b[0m")
        self.f.write("\x1b[H" + "\x1b[K\n".join(lines) + "\x1b[K\x1b[J")
        self.f.flush()


def open_player(sr, kind):
    cmds = {
        "pacat": ["pacat", "--format=s16le", f"--rate={sr}", "--channels=2", "--latency-msec=150",
                  "--client-name=ambient-cpu", "--stream-name=ambient-cpu"],
        "aplay": ["aplay", "-q", "-t", "raw", "-f", "S16_LE", "-r", str(sr), "-c", "2", "--buffer-time=200000"],
        "pw-cat": ["pw-cat", "--playback", "--raw", "--format", "s16", "--rate", str(sr),
                   "--channels", "2", "--latency", "150ms", "-"],
    }
    order = list(cmds) if kind == "auto" else [kind]
    for k in order:
        if shutil.which(cmds[k][0]):
            p = subprocess.Popen(cmds[k], stdin=subprocess.PIPE)
            try:  # small pipe = tighter coupling between metrics and what you hear
                import fcntl
                fcntl.fcntl(p.stdin.fileno(), 1031, 16384)  # F_SETPIPE_SZ
            except (OSError, ImportError):
                pass
            print(f"ambient-cpu: playing via {k}", file=sys.stderr)
            return p
    sys.exit("ambient-cpu: no player found (need pacat, aplay or pw-cat), or use --render")


def channel_list(v):
    names = [x.strip() for x in v.split(",") if x.strip()]
    try:
        return [check_channel(x, True) for x in names]
    except ValueError as e:
        raise argparse.ArgumentTypeError(str(e)) from None


def cpu_mode_arg(v):
    try:
        return cpu_mode(v)
    except ValueError as e:
        raise argparse.ArgumentTypeError(str(e)) from None


def net_mode_arg(v):
    try:
        return net_mode(v)
    except ValueError as e:
        raise argparse.ArgumentTypeError(str(e)) from None


def ctxt_mode_arg(v):
    try:
        return ctxt_mode(v)
    except ValueError as e:
        raise argparse.ArgumentTypeError(str(e)) from None


def gain_arg(v):
    ch, eq, val = v.partition("=")
    if not eq:
        raise argparse.ArgumentTypeError(f"expected CHANNEL=DB, got '{v}'")
    try:
        if ch.strip() not in CHANNELS:
            raise ValueError(f"unknown channel '{ch.strip()}' (channels: {', '.join(CHANNELS)})")
        g = float(val)
        if not math.isfinite(g):
            raise ValueError(f"invalid dB value '{val.strip()}'")
    except ValueError as e:
        msg = str(e) if "channel" in str(e) else f"invalid dB value '{val.strip()}'"
        raise argparse.ArgumentTypeError(msg) from None
    return ch.strip(), g


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    # Settings default to None here: a value given on the command line overrides the config file.
    ap.add_argument("--config", metavar="FILE",
                    help="config file (default: ~/.config/ambient-cpu/config.toml, if present); SIGHUP reloads it")
    ap.add_argument("--no-config", action="store_true", help="ignore the config file")
    ap.add_argument("--cpu-mode", type=cpu_mode_arg, metavar="water|fan",
                    help="noise under the CPU blade and core tones: water (default) or fan")
    ap.add_argument("--net-mode", type=net_mode_arg, metavar="modem|hiss",
                    help="rx/tx sound: dial-up modem warble (default) or bit-crushed data hiss")
    ap.add_argument("--ctxt-mode", type=ctxt_mode_arg, metavar="geiger|wood",
                    help="context-switch crackle: Geiger-counter clicks (default) or wooden knocks")
    ap.add_argument("--iface", help="network interface (default: the default-route one, re-checked every 5 s)")
    ap.add_argument("--no-net", action="store_true")
    ap.add_argument("--no-ctxt", action="store_true")
    ap.add_argument("--mute", type=channel_list, metavar="LIST",
                    help="silence these channels (comma-separated): " + " ".join(CHANNELS) + ", or cpu, net, events")
    ap.add_argument("--solo", type=channel_list, metavar="LIST", help="play only these channels (same names)")
    ap.add_argument("--gain", type=gain_arg, action="append", metavar="CH=DB",
                    help="level offset in dB for one channel (repeatable)")
    ap.add_argument("--ctxt-lo", type=float, help="ctxt/s that maps to the sparsest crackle (3000)")
    ap.add_argument("--ctxt-hi", type=float, help="ctxt/s that maps to the densest crackle (500000)")
    ap.add_argument("--volume", type=float, help="master gain in dB (0)")
    ap.add_argument("--rate", type=int, help="sample rate (48000)")
    ap.add_argument("--block", type=int, help="samples per control step (2048, ~43 ms at 48k)")
    ap.add_argument("--out", choices=["auto", "pacat", "aplay", "pw-cat", "stdout"])
    ap.add_argument("--simulate", action="store_true", help="use the scripted demo scenario instead of /proc")
    ap.add_argument("--render", metavar="WAV", help="render to a WAV file instead of playing")
    ap.add_argument("--duration", type=float, default=60.0, help="seconds, for --render")
    ap.add_argument("--debug", action="store_true", help="print metrics once a second to stderr")
    ap.add_argument("--tui", action="store_true", help="show live per-channel meters on the terminal (stderr)")
    ap.add_argument("--tui-lag", type=float, metavar="MS",
                    help="extra output latency to sync the meters to the speakers "
                         "(default: 60 for a player, 0 for --out stdout)")
    args = ap.parse_args()
    if args.volume is not None and not math.isfinite(args.volume):
        ap.error("--volume must be a finite number")
    if args.config and args.no_config:
        ap.error("--config and --no-config exclude each other")
    if args.tui and args.render:
        ap.error("--tui needs realtime output; it cannot be used with --render")
    if args.tui and not sys.stderr.isatty():
        ap.error("--tui draws on stderr, which is not a terminal")

    conf_path = None if args.no_config else (args.config or default_config_path())
    try:
        cfg, read = load_settings(conf_path, args.config is not None, args)
    except ValueError as e:
        print(f"ambient-cpu: error: {e}", file=sys.stderr)
        sys.exit(2)
    if read:
        print(f"ambient-cpu: config {conf_path}", file=sys.stderr)
    mix = f"; mix: {mix_summary(cfg)}" if mix_summary(cfg) else ""
    print(f"ambient-cpu: {modes(cfg)}{mix}", file=sys.stderr)
    if cfg["out"] == "alsa":  # a config file shared with the Rust version
        print("ambient-cpu: out = \"alsa\" is Rust only; using auto", file=sys.stderr)
        cfg["out"] = "auto"

    reload_req = []
    signal.signal(signal.SIGHUP, lambda *_: reload_req.append(1))

    def tui_lag():
        return (cfg["tui-lag"] if cfg["tui-lag"] is not None else (0 if cfg["out"] == "stdout" else 60)) / 1000

    def reload():
        """SIGHUP: mix, volume and tui-lag apply now; a bad file keeps the running settings."""
        reload_req.clear()
        try:
            new, read = load_settings(conf_path, args.config is not None, args)
        except ValueError as e:
            print(f"ambient-cpu: config not reloaded: {e}", file=sys.stderr)
            return
        if new["out"] == "alsa":
            new["out"] = "auto"
        later = [k for k in RESTART_ONLY if new[k] != cfg[k]]
        for k in ("cpu-mode", "net-mode", "ctxt-mode", "volume", "tui-lag", "mute", "solo", "gain", "range"):
            cfg[k] = new[k]
        eng.set_mix(Mix(cfg))
        what = conf_path if read else "no config file, defaults"
        print(f"ambient-cpu: reloaded config ({what}): {modes(cfg)}; "
              f"{mix_summary(cfg) or 'all channels on'}", file=sys.stderr)
        if later:
            print(f"ambient-cpu: changed {', '.join(later)} (apply after a restart)", file=sys.stderr)

    sr, n = cfg["rate"], cfg["block"]
    if args.simulate:
        src = SimSource(sr)
        ncores = src.n
    else:
        src = LiveSource(cfg["iface"], cfg["net"])
        ncores = len(read_stat()[1])
        if cfg["net"]:
            print(f"ambient-cpu: network interface = {src.iface}", file=sys.stderr)
    eng = Engine(sr, cfg, ncores)
    poll = (lambda: src.poll(n / sr)) if args.simulate else src.poll

    if args.render:
        with wave.open(args.render, "wb") as w:
            w.setnchannels(2), w.setsampwidth(2), w.setframerate(sr)
            for _ in range(int(args.duration * sr / n)):
                w.writeframes(eng.render(n, poll()))
        return

    sink = sys.stdout.buffer if cfg["out"] == "stdout" else None
    player = None if sink else open_player(sr, cfg["out"])
    sink = sink or player.stdin
    lag = tui_lag()
    tui = None
    if args.tui:
        src_name = "simulation" if args.simulate else f"iface {getattr(src, 'iface', None)}"
        tui = Tui(sys.stderr, f"{src_name} · {sr} Hz, block {n}")
    last_dbg, last_cpu, self_pct = time.monotonic(), time.process_time(), 0.0
    t0, written = time.monotonic(), 0
    try:
        while True:
            if reload_req:
                reload()
                lag = tui_lag()
            m = poll()
            data = eng.render(n, m)
            if tui:  # this block starts sounding once everything written before it has played
                tui.push(t0 + written / sr + lag, eng)
            sink.write(data)
            written += n
            # Pace to real time in case the sink doesn't push back (stdout, big player buffers):
            # never run more than ~200 ms ahead of what is actually being heard.
            ahead = written / sr - (time.monotonic() - t0)
            if ahead < 0:  # fell behind (stall/underrun): playback resumes from here
                t0 -= ahead
            if ahead > 0.2:
                time.sleep(ahead - 0.2)
            tick = time.monotonic() - last_dbg >= 1
            if tick:
                now, cpu_now = time.monotonic(), time.process_time()
                self_pct = (cpu_now - last_cpu) / (now - last_dbg) * 100
                last_dbg, last_cpu = now, cpu_now
            if tui:
                tui.draw(time.monotonic(), self_pct)
            elif args.debug and tick:
                print(f"[self {self_pct:4.1f}%]  cpu {m['cpu']*100:5.1f}%  ctxt {m['ctxt']:8.0f}/s  "
                      f"rx {m['rx_bps']/1e3:9.1f} kB/s  tx {m['tx_bps']/1e3:9.1f} kB/s  "
                      f"conns {m['conns']}  retrans {m['retrans']}  [{m['iface']}]", file=sys.stderr)
    except (KeyboardInterrupt, BrokenPipeError):
        pass
    finally:
        if tui:
            tui.close()
        if player:
            try:
                player.stdin.close()
            except BrokenPipeError:
                pass
            player.terminate()


if __name__ == "__main__":
    main()
