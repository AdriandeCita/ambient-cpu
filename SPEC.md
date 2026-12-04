# sysdrone — specification

Ambient sonification of Linux system activity. You hear CPU and network load as a continuous
soundscape instead of watching graphs. Most of the time you stop noticing it; you notice when it
changes.

Status: Python prototype (`prototype/sysdrone.py`) working. A Rust port is planned once the sound design is settled.

---

## 1. Goals and non-goals

**Goals**
- Peripheral monitoring: give awareness of system state without visual attention or interruptions.
- Ambient, not alarming. Comfortable for hours of listening. No harsh white noise, no constant beeping.
- Changes must be audible: idle vs. busy, one hot core vs. all cores, download vs. upload,
  unhealthy network (retransmits, link loss).
- Very low overhead: the monitor must not noticeably load the system it monitors.
- Linux only, single host, runs as a user process.

**Non-goals (for now)**
- Threshold alerting (tools like `sysm` already cover that).
- Per-process attribution, packet capture, eBPF.
- Remote or multi-host monitoring.
- Memory, disk and GPU layers (see roadmap).

## 2. Design principles

1. **Two kinds of signal.** Continuous *states* (load, throughput) map to continuous textures.
   Discrete *events* (new connection, retransmit, link change) map to short one-shot sounds.
   This follows the approach of Peep (Gilfix & Couch, LISA 2000).
2. **Technical, not natural, character.** The sound should feel like being inside the machine.
   The "stream" CPU mode is the exception, kept as an alternative option.
3. **Separate frequency bands per layer** so layers don't mask each other:
   - CPU: low to mid range.
   - Context-switch crackle: mid range, sparse.
   - Network: upper-mid to high range.
4. **Log scales** for unbounded quantities (bytes/s, packets/s, context switches/s). This matches
   loudness perception and spans many orders of magnitude.
5. **Smoothing.** Slow for CPU, so normal jitter doesn't produce noise; fast attack and short
   release for the network, so bursts stay audible.
6. **No auto-ranging.** A fixed mapping range keeps absolute meaning: a quiet link must not sound
   as busy as a saturated one.
7. **Loudness is set explicitly.** Filtered signals are normalized to a running RMS, then each
   layer's gain curve sets its level. Filter sweeps change the timbre, not the loudness.

## 3. Metric sources

All are procfs or sysfs reads, sampled once per control block (~23 Hz by default). Rates are
computed as counter deltas divided by the real elapsed `monotonic()` time. A counter that goes
backwards (reset, or interface re-created) produces a delta of 0.

| Metric | Source | Notes |
|---|---|---|
| Total CPU load | `/proc/stat` `cpu` line | busy = sum(user..steal) − (idle + iowait); load = Δbusy / Δtotal |
| Per-core load | `/proc/stat` `cpuN` lines | If the core count changes (hotplug), the per-core reading is skipped for that sample |
| Context switches/s | `/proc/stat` `ctxt` | System-wide health signal |
| Main interface | `/proc/net/route` | Default route (destination `00000000`, RTF_UP flag, lowest metric). Falls back to the first interface with `/sys/class/net/X/device`. Re-checked every 5 s unless `--iface` is given |
| rx/tx bytes and packets | `/proc/net/dev` | Main interface only |
| New TCP connections | `/proc/net/snmp` `Tcp: ActiveOpens + PassiveOpens` | **System-wide** (whole network namespace), not per interface |
| TCP retransmits | `/proc/net/snmp` `Tcp: RetransSegs` | System-wide |
| Link state | `/sys/class/net/<if>/carrier` | **All interfaces except `lo`**, virtual ones included (VPN, Docker `veth*`/`docker0`/`br-*`, bridges). Scanned every 0.25 s. Read error or admin-down = down; an interface appearing with carrier up = up, vanishing while up = down. Each transition is one event; several in the same scan go out one per poll |

**Known caveats**
- **Network namespaces:** `/proc/net/*` only shows the namespace of the reading process. Run it
  on the host, not inside a container or devcontainer.
- **Counting traffic twice:** when monitoring several interfaces in the future, traffic shows up
  on the VPN interface and the physical NIC, and also on Docker bridges and `veth` interfaces.
  Don't sum all interfaces naively (see §8).
- Interface `speed` is often `-1` (Wi-Fi, virtual interfaces) and is not used for normalization.

## 4. Sound mappings

Notation: `L` = smoothed CPU load, 0–1. `explerp(a, b, t)` = exponential interpolation.
Levels are in dBFS before the master gain.

### 4.1 CPU — mode `stream` (default)

A trickling stream at idle that turns into a roaring waterfall at full load.

- Source: independent white noise per channel (wide stereo image) mixed with brown noise
  (leaky integrator, pole 0.995). White weight goes from 0.6 to 0.25 and brown weight from 0.2 to 1.0 as `L` rises.
- High-pass (2nd-order Butterworth) cutoff: `explerp(650 Hz → 28 Hz, L)`, so the band opens downward.
- Low-pass (1st-order) cutoff: `explerp(1.9 kHz → 4.2 kHz, L)`.
- RMS-normalized, then gain `lerp(−40 → −15 dB, L)`.
- "Flow": a random, slowly smoothed swell (±20%, τ = 0.3 s) so the sound doesn't hiss statically.
- Measured result: at idle ~97% of the energy is above 600 Hz; at full load ~90% is below 600 Hz.

### 4.2 CPU — mode `machine`

A machine room.

- **Fan:** mostly-correlated stereo noise (sounds like a single source) through a 2nd-order
  low-pass at `explerp(200 Hz → 2.6 kHz, L)`. Gain `lerp(−42 → −18 dB, L)`.
- **Blade tone:** a sine plus harmonics 2 and 3 (weights 1, 0.35, 0.12). Frequency
  `lerp(36 → 125 Hz, L)`, gain `lerp(−50 → −30 dB, L)`.
- **Per-core voices:** core *i* plays at `55 Hz × H[i mod 12]`, where
  `H = [2,3,4,5,6,8,10,12,15,16,20,24]` (the harmonic series, so any combination is consonant).
  Cores beyond 12 reuse the series, detuned by +0.4% per wrap (chorus effect).
  - Amplitude: `−30 dB × load_i^1.6 / sqrt(max(1, n/4))`.
  - 2nd-harmonic brightness proportional to `load_i`.
  - Panned evenly from 0.15 to 0.85.
  - Per-core load is smoothed with τ = 0.6 s.
  - Effect: one busy core sounds like one tone; an all-core load sounds like a full chord.

### 4.3 Context-switch crackle (both modes)

- `x = logmap(ctxt/s, ctxt_lo, ctxt_hi)`, defaults 3e3 and 5e5. **Tune per machine.**
- Ticks are Poisson-distributed with density `0.3 × 200^x` per second (0.3 to 60/s).
- Tick sound: one of 10 precomputed 7 ms noise clicks, band-passed 700 Hz–4.2 kHz with a 1.1 ms
  decay. Level −29 dB × random 0.4–1, random pan 0.15–0.85.

### 4.4 Network (main interface)

| Signal | Mapping | Sound |
|---|---|---|
| rx bytes/s | `logmap(2e3, 6e7)`, smoothing attack 30 ms / release 350 ms | Data hiss: sample-and-hold (factor 10 → 3 as level rises), quantized, gated in 160-sample chunks (on-probability 0.2 → 0.97), band-pass 1.1–2.9 kHz, pan 0.25 (left). Gain `lerp(−44 → −21 dB)`; silent below level 0.02, fades in up to 0.08 |
| tx bytes/s | same | Same, with band-pass 2.6–6.2 kHz and pan 0.75 (right) |
| packets/s (rx + tx) | `logmap(20, 5e4)^1.5 × 40` ticks/s | 4 ms sine blips at 4.6–6.6 kHz, −35 dB, panned by rx/tx share |
| New TCP connections | Per new connection, max 4 per block | Sonar ping: glide 1500 → 1320 Hz, 260 ms, 40 ms decay, echo at 95 ms (×0.3), −30 dB |
| TCP retransmits | Any delta > 0; cooldown 0.45 s; intensity `logmap(Δ, 1, 300)` | Glitch: 3–6 stutters of square-wave buzz (70–140 Hz) × crushed noise, 18–35 ms each with gaps between; level −31 + 7·intensity dB. The data hiss is ducked to 15% for the glitch's duration |
| Link up / down | carrier transition on any interface (not only the main one) | 0.55 s harmonic sweep: 90 → 620 Hz swelling up on link up, 620 → 70 Hz decaying on link down, −24 dB |

### 4.5 Master

Sum of layers × `--volume` (dB), then `tanh` soft limiter, then s16le stereo.
Measured levels in the demo scenario: about −33 dBFS RMS at idle, about −16 dBFS at full load.

## 5. Architecture (prototype)

```
LiveSource / SimSource ──poll()──► metrics dict ──► Engine.render(n, m)
                                                    ├─ StreamCpu | MachineCpu
                                                    ├─ Crackle
                                                    └─ Net
                                                    → tanh → s16le bytes → player stdin / WAV
```

- **Control rate:** one metrics poll and parameter update per block (default 2048 samples at
  48 kHz, about 43 ms). Gains are ramped linearly across each block to avoid zipper noise.
  Filters keep their state across blocks while their coefficients move (`StateFilter`).
- **Events** (`OneShots`): an accumulating buffer, so sounds can cross block boundaries.
- **Output:** pipes raw PCM to `pacat` (works with PipeWire via pipewire-pulse), then `aplay`,
  then `pw-cat --raw`; or `--out stdout`; or `--render file.wav`. The pipe buffer is shrunk to
  16 KB (`F_SETPIPE_SZ`), and the loop paces itself to at most ~200 ms ahead of real time.
- **Metrics dict contract:** `cpu, cores, ctxt, rx_bps, tx_bps, rx_pps, tx_pps, conns, retrans,
  link_event ('up'|'down'|None), link_iface (interface of the link event, or None), iface`. Event fields are deltas since the previous poll.
- **TUI** (`--tui`): live per-channel meters drawn on stderr (ANSI, alternate screen, no
  extra dependency). One row per audible channel: stream CPU, or fan / blade tone / core voices
  in machine mode; ctxt crackle; rx hiss, tx hiss, packet ticks, connection ping, retransmit
  glitch, link sweep. Each row shows the channel's measured block RMS (dBFS, scale −60…−12,
  30 dB/s release so short events stay visible), a strip marking where the channel sits in the
  spectrum (log 20 Hz–20 kHz, shaded by level, dotted where it is silent), and the metric
  driving it. Levels are measured on the rendered audio, not derived from metrics, and each
  network event kind has its own `OneShots` buffer for this. Sync: every block's snapshot is
  queued with the time it reaches the speaker (`t0 + samples_written / sr + lag`), and the
  newest due snapshot is drawn. `lag` defaults to 60 ms for a player and 0 for `--out stdout`.
  It costs about 0.2 ms per block (~0.5% of a core). It cannot be combined with `--render`.
- **Simulation:** `--simulate` runs a scripted 60 s scenario (idle and browsing → CPU ramp and
  download → full load with retransmits → single pinned core and upload → connection storm →
  link down and up). Use it for tuning without loading the machine, and for regression renders.

### CLI

```
--cpu-mode stream|machine   --iface IF   --no-net   --no-ctxt
--ctxt-lo N  --ctxt-hi N    --volume dB  --rate Hz  --block N
--out auto|pacat|aplay|pw-cat|stdout
--simulate  --render WAV  --duration S  --debug
--tui  --tui-lag MS
```

## 6. Performance budget

| | Prototype (measured) | Target (Rust) |
|---|---|---|
| CPU | ~2.5–3% of one core | < 0.5% of one core |
| RSS | ~100 MB (mostly numpy/scipy) | < 10 MB |
| Wakeups | ~23/s (control blocks) | ≤ 25/s |
| Metric reads | 3–5 procfs files per block, plus one carrier file per interface every 0.25 s | Same, or netlink for interfaces |

Power: an open audio stream keeps the PipeWire graph and the sound card's codec awake, which
matters on laptops (see open questions).

## 7. Rust port notes

- Audio output: `pipewire-rs` (native) or `cpal`; use large periods, since latency is irrelevant.
- DSP: hand-written biquads and one-pole filters with coefficient interpolation, a xorshift noise
  source, and per-sample oscillators. All trivially cheap.
- Keep the control-rate/audio-rate split and the metrics dict contract (as a struct).
- Metric collection on a normal-priority thread; audio callback lock-free (atomics or a
  triple buffer for parameters). The audio callback must keep running under heavy load,
  because that's exactly when the sound matters.
- Ship as a single static binary plus a `systemd --user` unit.
- Port `SimSource` too, and keep rendering to WAV for A/B comparison against the Python version.

## 8. Roadmap

1. **Tune by ear** on real machines: crackle range, level balance between layers, network ranges.
2. **Multiple interfaces with spatial placement:** one `Net` instance per interface, each with
   its own pan position (later possibly HRTF/binaural for front/back). Requires an interface
   selection policy to avoid counting traffic twice: physical NICs by default, VPN/tunnel
   interfaces as separate voices, ignore `lo`, `veth*`, `br-*`, `docker0` unless asked.
3. **Netlink** (`RTM_GETLINK` 64-bit stats, `RTMGRP_LINK` subscription) instead of polling
   procfs/sysfs: push-based link events and no text parsing.
4. **PSI** (`/proc/pressure/{cpu,io,memory}`) as stall indicators, possibly replacing or
   complementing raw load.
5. **Memory layer:** a slow "heaviness" (low drone, or overall muffling) driven by
   `MemAvailable` or memory PSI; swap-in/out (`/proc/vmstat` `pswpin/pswpout`) as discrete drips.
6. Config file (TOML) for ranges, gains and layer enable flags; hot reload.
7. Rust port (§7).

## 9. Open questions

- **Silence when healthy, or a constant bed?** A constant bed means silence tells you the monitor
  died. Silence when healthy saves power, since the stream can close and the sound card can
  suspend. Possibly make it configurable.
- Duck automatically when other audio (music, calls) is playing?
- Should context-switch density be normalized by core count?
- Interrupts/s (`/proc/stat` `intr`) as a separate texture, or merged into the crackle?
- Count per-interface TCP events instead of system-wide ones? This would need netlink
  `sock_diag` or eBPF, which goes against the lightweight goal.

## 10. Prior art

- **Peep, the Network Auralizer** — Gilfix & Couch, USENIX LISA 2000. A sonic "ecology" of natural sounds; states vs. events.
- **sysm** (github.com/h2337/sysm) — plays configured sounds on threshold events.
- **AudioCues / MultiSense** (Bermbach et al., 2017) — peripheral monitoring through ambient music and lighting.
- **log-sonification-playground** (github.com/gurghet/log-sonification-playground) — p5.js log and metrics soundscapes.
- Müller-Tomfelde, "Sound effects for a silent computer system", DAFx 2002.
- Real-time supercomputer sonification, arXiv 2605.21874 (2026).
