#!/usr/bin/env python3
"""
ambient-cpu - ambient sonification of CPU and network activity (prototype).

Layers
  CPU, two modes (--cpu-mode):
    stream   noise band that widens down into the lows and gets louder with
             load: a trickling stream at idle, a roaring waterfall at 100%.
    machine  machine room: fan noise + blade tone spinning up with total load,
             plus one quiet voice per core tuned to a harmonic-series chord.
  Crackle    sparse relay-like clicks driven by context switches/s (/proc/stat ctxt).
  Network    one "main" interface (default route, or --iface):
             rx/tx bytes/s -> bit-crushed data hiss (rx left, tx right)
             packets/s     -> tiny high ticks
             new TCP conns -> sonar ping
             retransmits   -> glitch stutter
             link up/down  -> power sweep (any interface except lo, virtual ones included)

Live:     python3 prototype/ambient-cpu.py                      (plays through pacat / aplay / pw-cat)
          python3 prototype/ambient-cpu.py --cpu-mode stream --debug
          python3 prototype/ambient-cpu.py --tui                (live per-channel meters on the terminal)
Demo:     python3 prototype/ambient-cpu.py --simulate --render demo.wav --duration 60
          python3 prototype/ambient-cpu.py --simulate --tui     (watch the scenario while hearing it)

Requires numpy and scipy. Linux only (reads /proc and /sys).
"""
import argparse
import math
import os
import shutil
import subprocess
import sys
import time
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


def make_click(sr, length_ms, band, decay_ms):
    n = int(sr * length_ms / 1000)
    w = RNG.standard_normal(n)
    b, a = butter(2, (band[0] / (sr / 2), band[1] / (sr / 2)), "bandpass")
    w = lfilter(b, a, w) * np.exp(-np.arange(n) / (sr * decay_ms / 1000))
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

class StreamCpu:
    """Light noise band at idle, widening into the lows and getting louder with load."""

    def __init__(self, sr):
        self.sr = sr
        self.hp, self.lp = StateFilter(2, "highpass"), StateFilter(1, "lowpass")
        self.brown_zi = np.zeros((2, 1))
        self.norm = Norm()
        self.flow, self.flow_target = Smooth(0.3), 0.0
        self.g = 0.0
        self.level, self.load, self.f_hp, self.f_lp = 0.0, 0.0, 650.0, 1900.0  # for the TUI

    def render(self, n, load, cores):
        sr, dt = self.sr, n / self.sr
        w = RNG.standard_normal((2, n))  # independent L/R = wide, enveloping
        brown, self.brown_zi = lfilter([0.1], [1, -0.995], w, axis=1, zi=self.brown_zi)
        # More brown body as load rises; light, airy noise near idle.
        x = w * lerp(0.6, 0.25, load) + brown * lerp(0.2, 1.0, load)
        self.load, self.f_hp, self.f_lp = load, explerp(650, 28, load), explerp(1900, 4200, load)
        x = self.hp.process(x, self.f_hp, sr)  # band opens downward
        x = self.lp.process(x, self.f_lp, sr)  # and a little upward
        x = self.norm(x, dt)
        # slow irregular swell, so it flows instead of hissing statically
        if RNG.random() < 0.08:
            self.flow_target = RNG.uniform(-1, 1)
        m = self.flow.step(self.flow_target, dt)
        g = db(lerp(-40, -15, load)) * (1 + 0.2 * m)
        out = x * ramp(self.g, g, n)
        self.g = g
        self.level = rms(out)
        return out

    def channels(self):
        """TUI rows: (group, label, rms, [(f_lo, f_hi, weight)], info)."""
        return [("cpu", "cpu stream", self.level, [(self.f_hp, self.f_lp, 1.0)],
                 f"load {self.load * 100:3.0f}%  band {hz(self.f_hp)} – {hz(self.f_lp)}")]


class MachineCpu:
    """Machine room: fan + blade tone for total load, one voice per core."""

    HARM = [2, 3, 4, 5, 6, 8, 10, 12, 15, 16, 20, 24]  # harmonic series of 55 Hz: always consonant
    BASE = 55.0

    def __init__(self, sr, ncores):
        self.sr = sr
        self.lp = StateFilter(2, "lowpass")
        self.norm = Norm()
        self.fan_g = self.blade_g = 0.0
        self.blade_ph = 0.0
        self.n = ncores
        idx = np.arange(ncores)
        self.freqs = np.array([self.BASE * self.HARM[i % len(self.HARM)] * (1 + 0.004 * (i // len(self.HARM)))
                               for i in idx])
        self.pans = 0.5 if ncores == 1 else 0.15 + 0.7 * idx / (ncores - 1)
        self.ph = RNG.uniform(0, 2 * np.pi, ncores)
        self.amp = np.zeros(ncores)
        self.load, self.f_fan, self.f_blade = 0.0, 200.0, 36.0  # for the TUI
        self.lv_fan = self.lv_blade = self.lv_cores = 0.0
        self.cores_in = np.zeros(ncores)

    def render(self, n, load, cores):
        sr, dt = self.sr, n / self.sr
        # fan: mostly-correlated noise (sounds like one source), cutoff spins up with load
        w = RNG.standard_normal((2, n))
        w = 0.75 * w[0:1] + 0.35 * w
        self.load, self.f_fan = load, explerp(200, 2600, load)
        fan = self.norm(self.lp.process(w, self.f_fan, sr), dt)
        g = db(lerp(-42, -18, load))
        out = fan * ramp(self.fan_g, g, n)
        self.fan_g = g
        self.lv_fan = rms(out)

        # blade-pass tone with a couple of harmonics
        f = self.f_blade = lerp(36, 125, load)
        ph = self.blade_ph + 2 * np.pi * f / sr * np.arange(1, n + 1)
        self.blade_ph = ph[-1] % (2 * np.pi)
        blade = np.sin(ph) + 0.35 * np.sin(2 * ph) + 0.12 * np.sin(3 * ph)
        g = db(lerp(-50, -30, load))
        blade = blade * ramp(self.blade_g, g, n)
        self.blade_g = g
        self.lv_blade = rms(blade)
        out += blade

        # per-core voices
        if cores is not None and len(cores) == self.n:
            tgt = db(-30) * np.clip(cores, 0, 1) ** 1.6 / math.sqrt(max(1, self.n / 4))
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

    def channels(self):
        f, rel = self.f_blade, self.amp / max(float(self.amp.max()), 1e-9)
        tones = [(fc, fc, r) for fc, r in zip(self.freqs, rel)]
        tones += [(2 * fc, 2 * fc, 0.45 * c * r) for fc, r, c in zip(self.freqs, rel, self.cores_in)]
        spark = "".join("▁▂▃▄▅▆▇█"[min(7, int(c * 8))] for c in self.cores_in)
        return [("cpu", "cpu fan", self.lv_fan, [(20, self.f_fan, 1.0)],
                 f"load {self.load * 100:3.0f}%  lowpass {hz(self.f_fan)}"),
                ("cpu", "cpu blade tone", self.lv_blade, [(f, f, 1.0), (2 * f, 2 * f, 0.35), (3 * f, 3 * f, 0.12)],
                 f"{hz(f)} + harmonics"),
                ("cpu", "cpu core voices", self.lv_cores, tones, f"cores {spark}")]


class Crackle:
    """Relay-like ticks; density follows context switches/s on a log scale."""

    def __init__(self, sr, lo, hi):
        self.sr, self.lo, self.hi = sr, lo, hi
        self.clicks = [make_click(sr, 7, (700, 4200), 1.1) for _ in range(10)]
        self.shots = OneShots()
        self.level = self.ctxt = self.density = 0.0  # for the TUI

    def render(self, n, ctxt_rate):
        x = logmap(ctxt_rate, self.lo, self.hi)
        density = 0.3 * 200 ** x  # 0.3/s at the low end ... 60/s at the high end
        self.ctxt, self.density = ctxt_rate, density
        for _ in range(RNG.poisson(density * n / self.sr)):
            c = self.clicks[RNG.integers(len(self.clicks))] * db(-29) * RNG.uniform(0.4, 1.0)
            self.shots.add(pan(c, RNG.uniform(0.15, 0.85)), int(RNG.integers(n)))
        out = self.shots.take(n)
        self.level = rms(out)
        return out

    def channels(self):
        return [("ctxt", "ctxt crackle", self.level, [(700, 4200, 1.0)],
                 f"{self.ctxt / 1e3:7.1f}k ctxt/s → {self.density:4.1f} clicks/s")]


# --------------------------------------------------------------------------- network layer

class Net:
    def __init__(self, sr):
        self.sr = sr
        self.rx, self.tx = Smooth(0.03, 0.35), Smooth(0.03, 0.35)
        self.bp_rx, self.bp_tx = StateFilter(2, "bandpass"), StateFilter(2, "bandpass")
        self.g_rx = self.g_tx = 0.0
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

    def render(self, n, m):
        sr, dt = self.sr, n / self.sr
        lr = self.rx.step(logmap(m["rx_bps"], 2e3, 6e7), dt)
        lt = self.tx.step(logmap(m["tx_bps"], 2e3, 6e7), dt)
        self.duck = max(0.0, self.duck - dt)
        duck = 0.15 if self.duck > 0 else 1.0

        self.m, self.lr, self.lt = m, lr, lt
        out = np.zeros((2, n))
        for lvl, bp, band, p, attr in ((lr, self.bp_rx, (1100, 2900), 0.25, "g_rx"),
                                       (lt, self.bp_tx, (2600, 6200), 0.75, "g_tx")):
            g = 0.0 if lvl < 0.02 else db(lerp(-44, -21, lvl)) * min(1.0, lvl / 0.08) * duck
            g0 = getattr(self, attr)
            self.lv[attr[2:]] = 0.0
            if g > 0 or g0 > 0:
                hiss = pan(self._hiss(n, lvl, bp, band) * ramp(g0, g, n), p)
                self.lv[attr[2:]] = rms(hiss)
                out += hiss
            setattr(self, attr, g)

        # packet ticks
        pps = m["rx_pps"] + m["tx_pps"]
        dens = self.tick_rate = 40 * logmap(pps, 20, 5e4) ** 1.5
        rx_share = m["rx_pps"] / pps if pps > 0 else 0.5
        for _ in range(RNG.poisson(dens * dt)):
            t = self.ticks[RNG.integers(len(self.ticks))] * db(-35) * RNG.uniform(0.5, 1)
            self.shots["ticks"].add(pan(t, 0.25 if RNG.random() < rx_share else 0.75), int(RNG.integers(n)))

        # new TCP connections
        self.n_conns += int(m["conns"])
        self.n_retrans += int(m["retrans"])
        for _ in range(min(int(m["conns"]), 4)):
            self.shots["ping"].add(pan(self.ping * RNG.uniform(0.6, 1), RNG.uniform(0.35, 0.65)),
                           int(RNG.integers(n)))

        # retransmits
        self.glitch_cool = max(0.0, self.glitch_cool - dt)
        if m["retrans"] > 0 and self.glitch_cool == 0:
            g = self._glitch(logmap(m["retrans"], 1, 300))
            self.shots["glitch"].add(pan(g, RNG.uniform(0.4, 0.6)), int(RNG.integers(n)))
            self.duck, self.glitch_cool = len(g) / sr, 0.45
            self.n_glitch += 1

        # link state
        if m.get("link_event"):
            self.link = (m["link_event"], m.get("link_iface"))
            self.shots["sweep"].add(pan(self._sweep(m["link_event"] == "up"), 0.5), 0)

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
        return [("net", "net rx hiss  L", lv["rx"], [(1100, 2900, 1.0)], f"rx {rate(m.get('rx_bps', 0))}"),
                ("net", "net tx hiss  R", lv["tx"], [(2600, 6200, 1.0)], f"tx {rate(m.get('tx_bps', 0))}"),
                ("evt", "packet ticks", lv["ticks"], [(4600, 6600, 1.0)],
                 f"{pps:7.0f} pkt/s → {self.tick_rate:4.1f} ticks/s"),
                ("evt", "new-conn ping", lv["ping"], [(1320, 1500, 1.0)], f"{self.n_conns} connections so far"),
                ("evt", "retrans glitch", lv["glitch"], [(70, 4000, 1.0)],
                 f"{self.n_retrans} retransmits, {self.n_glitch} bursts"),
                ("evt", "link sweep", lv["sweep"], [(70, sw, 1.0)], f"last: {self.link[1]} {self.link[0]}" if self.link else "no link changes yet")]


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


# --------------------------------------------------------------------------- engine + output

class Engine:
    def __init__(self, sr, args, ncores):
        self.sr = sr
        self.cpu = (MachineCpu(sr, ncores) if args.cpu_mode == "machine" else StreamCpu(sr))
        self.crackle = None if args.no_ctxt else Crackle(sr, args.ctxt_lo, args.ctxt_hi)
        self.net = None if args.no_net else Net(sr)
        self.load = Smooth(0.8, 1.6)
        self.cores = None
        self.master = db(args.volume)
        self.out_rms = self.out_peak = 0.0

    def channels(self):
        rows = self.cpu.channels()
        for layer in (self.crackle, self.net):
            if layer:
                rows += layer.channels()
        return rows

    def render(self, n, m):
        dt = n / self.sr
        load = self.load.step(m["cpu"], dt)
        if m["cores"] is not None:
            if self.cores is None or len(self.cores) != len(m["cores"]):
                self.cores = np.zeros(len(m["cores"]))
            self.cores += (m["cores"] - self.cores) * (1 - math.exp(-dt / 0.6))
        out = self.cpu.render(n, load, self.cores)
        if self.crackle:
            out += self.crackle.render(n, m["ctxt"])
        if self.net:
            out += self.net.render(n, m)
        out = np.tanh(out * self.master)  # soft limiter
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
        for group, label, level, bands, info in rows:
            d = 20 * math.log10(max(level, 1e-9))
            d = self.disp[label] = max(d, self.disp.get(label, -120.0) - self.FALL * dt)
            x = (d - self.DB_LO) / (self.DB_HI - self.DB_LO)
            color = self.COLOR[group]
            num = f"{d:4.0f}" if d > self.DB_LO else "   ·"
            room = max(0, cols - (16 + 1 + 4 + 1 + self.BAR + 2 + self.NCOL + 2))
            lines.append(f"\x1b[38;5;{color}m{label:<16}\x1b[0m {num} "
                         f"\x1b[38;5;{color}m{self.bar(x, self.BAR)}\x1b[0m │"
                         f"{self.strip(bands, x, color)}│ {info[:room]}")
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


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cpu-mode", choices=["machine", "stream"], default="machine")
    ap.add_argument("--iface", help="network interface (default: the default-route one, re-checked every 5 s)")
    ap.add_argument("--no-net", action="store_true")
    ap.add_argument("--no-ctxt", action="store_true")
    ap.add_argument("--ctxt-lo", type=float, default=3e3, help="ctxt/s that maps to the sparsest crackle")
    ap.add_argument("--ctxt-hi", type=float, default=5e5, help="ctxt/s that maps to the densest crackle")
    ap.add_argument("--volume", type=float, default=0.0, help="master gain in dB")
    ap.add_argument("--rate", type=int, default=48000)
    ap.add_argument("--block", type=int, default=2048, help="samples per control step (~43 ms at 48k)")
    ap.add_argument("--out", choices=["auto", "pacat", "aplay", "pw-cat", "stdout"], default="auto")
    ap.add_argument("--simulate", action="store_true", help="use the scripted demo scenario instead of /proc")
    ap.add_argument("--render", metavar="WAV", help="render to a WAV file instead of playing")
    ap.add_argument("--duration", type=float, default=60.0, help="seconds, for --render")
    ap.add_argument("--debug", action="store_true", help="print metrics once a second to stderr")
    ap.add_argument("--tui", action="store_true", help="show live per-channel meters on the terminal (stderr)")
    ap.add_argument("--tui-lag", type=float, metavar="MS",
                    help="extra output latency to sync the meters to the speakers "
                         "(default: 60 for a player, 0 for --out stdout)")
    args = ap.parse_args()
    if args.tui and args.render:
        ap.error("--tui needs realtime output; it cannot be used with --render")
    if args.tui and not sys.stderr.isatty():
        ap.error("--tui draws on stderr, which is not a terminal")

    sr, n = args.rate, args.block
    if args.simulate:
        src = SimSource(sr)
        ncores = src.n
    else:
        src = LiveSource(args.iface, not args.no_net)
        ncores = len(read_stat()[1])
        if not args.no_net:
            print(f"ambient-cpu: network interface = {src.iface}", file=sys.stderr)
    eng = Engine(sr, args, ncores)
    poll = (lambda: src.poll(n / sr)) if args.simulate else src.poll

    if args.render:
        with wave.open(args.render, "wb") as w:
            w.setnchannels(2), w.setsampwidth(2), w.setframerate(sr)
            for _ in range(int(args.duration * sr / n)):
                w.writeframes(eng.render(n, poll()))
        return

    sink = sys.stdout.buffer if args.out == "stdout" else None
    player = None if sink else open_player(sr, args.out)
    sink = sink or player.stdin
    lag = (args.tui_lag if args.tui_lag is not None else (0 if args.out == "stdout" else 60)) / 1000
    tui = None
    if args.tui:
        src_name = "simulation" if args.simulate else f"iface {getattr(src, 'iface', None)}"
        tui = Tui(sys.stderr, f"cpu-mode {args.cpu_mode} · {src_name} · {sr} Hz, block {n}")
    last_dbg, last_cpu, self_pct = time.monotonic(), time.process_time(), 0.0
    t0, written = time.monotonic(), 0
    try:
        while True:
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
