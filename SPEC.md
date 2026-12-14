# ambient-cpu — specification

Ambient sonification of Linux system activity. You hear CPU and network load as a continuous
soundscape instead of watching graphs. Most of the time you stop noticing it; you notice when it
changes.

Status: the Rust implementation (`Cargo.toml`, `src/`) is the main one; see §7. The Python
prototype (`prototype/ambient-cpu.py`) is kept at parity in sound (same mappings, constants, CLI,
config file and TUI) for A/B comparison; ALSA output, netlink, the tray and the systemd unit are Rust only.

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
   The CPU's water bed (`cpu-mode = "water"`, the default) is the exception: a natural noise
   under the technical core tones, chosen over the fan because it is easier to listen to for hours.
3. **Separate frequency bands per layer** so layers don't mask each other:
   - CPU: low to mid range.
   - Context-switch crackle: low-mid range (pitched knocks, below the network hiss), sparse.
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

Metrics are sampled once per control block (~23 Hz by default), from procfs and, in the Rust
implementation, netlink. The exceptions are `/proc/stat`, the most expensive read, which is read
every 4th block (~6 Hz), with its rates (CPU,
per-core, ctxt) repeated for the blocks in between, and link events (see the table). CPU is smoothed with τ ≥ 0.6 s, so this is
inaudible; the network counters stay at block rate for their 30 ms attack. Rates are
computed as counter deltas divided by the real elapsed monotonic time. A counter that goes
backwards (reset, or interface re-created) produces a delta of 0.

| Metric | Source | Notes |
|---|---|---|
| Total CPU load | `/proc/stat` `cpu` line | busy = sum(user..steal) − (idle + iowait); load = Δbusy / Δtotal |
| Per-core load | `/proc/stat` `cpuN` lines | If the core count changes (hotplug), the per-core reading is skipped for that sample |
| Context switches/s | `/proc/stat` `ctxt` | System-wide health signal |
| Main interface | `/proc/net/route` | Default route (destination `00000000`, RTF_UP flag, lowest metric). Falls back to the first interface with `/sys/class/net/X/device`. Re-checked every 5 s unless `--iface` is given |
| rx/tx bytes and packets | Netlink `RTM_GETSTATS` (`IFLA_STATS_LINK_64`, by ifindex); `/proc/net/dev` in the prototype and with `--no-netlink` | Main interface only. One binary request/reply per block, no text parsing |
| New TCP connections | `/proc/net/snmp` `Tcp: ActiveOpens + PassiveOpens` | **System-wide** (whole network namespace), not per interface |
| TCP retransmits | `/proc/net/snmp` `Tcp: RetransSegs` | System-wide |
| Link state | Netlink `RTMGRP_LINK` notifications (up = `IFF_UP` and `IFF_LOWER_UP`), collected every 4th block (≤ ~170 ms late); an `RTM_GETLINK` dump at start, on resume and when the socket overflows (`ENOBUFS`). Prototype and `--no-netlink`: `/sys/class/net/<if>/carrier` scanned every 0.25 s | **All interfaces except `lo`**, virtual ones included (VPN, Docker `veth*`/`docker0`/`br-*`, bridges). Admin-down, no carrier or (sysfs) a read error = down; an interface appearing while up = up, vanishing while up = down. Each transition is one event; several at once go out one per poll |

**Known caveats**
- **Network namespaces:** `/proc/net/*` and netlink only show the namespace of the reading
  process. Run it on the host, not inside a container or devcontainer.
- **Counting traffic twice:** when monitoring several interfaces in the future, traffic shows up
  on the VPN interface and the physical NIC, and also on Docker bridges and `veth` interfaces.
  Don't sum all interfaces naively (see §8).
- Interface `speed` is often `-1` (Wi-Fi, virtual interfaces) and is not used for normalization.

## 4. Sound mappings

Notation: `L` = smoothed CPU load, 0–1. `explerp(a, b, t)` = exponential interpolation.
Levels are in dBFS before the master gain and before each channel's config gain (§5,
"Configuration"), which defaults to 0 dB. The `logmap` ranges below are the defaults of the
`[range]` config table.

### 4.1 CPU — noise bed (`cpu-mode`)

The CPU layer is a noise bed for total load with the blade tone and per-core voices (§4.2) on
top. `cpu-mode` picks the bed; the other one is silent and skips its noise and filters. Both are
kept low (below the crackle and the network hiss, §2) and level-matched, so switching (also
live, on reload) changes the character, not the loudness.

- **Water** (`water`, default): a trickle at idle that deepens into a rushing torrent at full load.
  - Source: independent white noise per channel (wide stereo image) mixed with brown noise
    (leaky integrator, pole 0.995). White weight goes from 0.35 to 0.15 and brown weight from
    0.6 to 1.0 as `L` rises, so it is mostly brown throughout.
  - High-pass (2nd-order Butterworth) cutoff: `explerp(420 Hz → 30 Hz, L)`, so the band opens downward.
  - Low-pass (1st-order) cutoff: `explerp(1.1 kHz → 2 kHz, L)`.
  - RMS-normalized, then gain `lerp(−42 → −18 dB, L)`.
  - "Flow": a random, slowly smoothed swell (±25%, τ = 0.3 s) so it flows instead of hissing
    statically.
  - Measured (`--simulate`, solo): at idle ~50% of the energy is above 600 Hz (25% above
    1.1 kHz); at full load ~94% is below 600 Hz, 98% below 1.1 kHz.
- **Fan** (`fan`): mostly-correlated stereo noise (sounds like a single source) through a
  2nd-order low-pass at `explerp(140 Hz → 1.3 kHz, L)`. Gain `lerp(−45 → −21 dB, L)`.
  Measured: at full load 25% of the energy is above 1.1 kHz (where the hiss sits).
- History: the fan used to be 3 dB louder with its low-pass up to 2.6 kHz (57% above 1.1 kHz at
  full load) and covered the other channels; the water was the separate `stream` mode, without
  the core tones, at `lerp(−40 → −15 dB)` and up to 4.2 kHz. Old `cpu-mode` values
  `machine` / `stream` are rejected with a hint.

### 4.2 CPU — blade tone and per-core voices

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

- `x = logmap(ctxt/s, ctxt_lo, ctxt_hi)`, defaults 3e3 and 5e5 (`[range] ctxt`, or `--ctxt-lo` /
  `--ctxt-hi`). **Tune per machine.**
- Ticks are Poisson-distributed with density `0.3 × 200^x` per second (0.3 to 60/s).
- Tick sound: one of 10 precomputed 40 ms wood-block knocks, each a damped sine at a random
  `f` in 480–880 Hz (log-uniform; 9 ms decay) plus an inharmonic partial at 2.76·f (weight
  0.18, 3.6 ms decay), 0.5 ms attack, peak-normalized. Level −35 dB × random 0.4–1, random
  pan 0.15–0.85.
- Why pitched and low: the earlier band-passed noise clicks (700 Hz–4.2 kHz) shared both band and
  texture with the rx/tx data hiss and vanished under it. Now ~98% of the crackle's energy is
  below 1.1 kHz, under the hiss bands, and its spectral overlap with the rx hiss fell from 0.88 to
  0.21 (tx: 0.81 to 0.05; cosine of the average magnitude spectra, `--simulate` scenario). Its
  energy is ~4 dB above the old clicks'.
- **`ctxt-mode`** picks the tick sound: `"geiger"` (default, below) or `"wood"` (the knocks above).
  Switching it (also live, on reload) changes the sound of new ticks; ones already playing finish.
  Same density mapping: Poisson ticks are what a Geiger counter's are.
- **Geiger click** (`"geiger"`): one of 10 precomputed 30 ms clicks, modelled on a recorded
  counter (BBC sound effect, EC45 tube): a fast strike, a resonant body and echoes ~8 ms apart, as
  if in a tube. The recording rings at ~2 kHz with a broadband edge; this is about an octave lower
  and softer. Per click, at a random `f` in 750–850 Hz:
  - strike: `sin(2πft)·e^(−t/1.2 ms) + 0.8·sin(6πft)·e^(−t/0.6 ms)` (fundamental and 3rd
    harmonic, the hollow sound of a closed pipe), plus 0.3 × a snap (white noise, τ 0.1 ms,
    one-pole low-pass at 3 kHz);
  - body: `0.16·sin(2πft)·e^(−t/12 ms)`;
  - echoes of strike + snap, one-pole low-passed at 2.5 kHz: 3.5 ms ×0.3, 11.5 ms ×0.22,
    19.5 ms ×0.12;
  - peak-normalized. The decay follows the recording's (−6, −12, −18, −24, −23 (echo), −30,
    −36 dB at 0, 1, 3, 6, 11, 14, 22 ms; recording −9, −10, −20, −27, −20, −23, −34). Spectral
    centroid ~930 Hz (recording 2.1 kHz), 88% of the energy below 1.3 kHz, 0.5% above 4 kHz
    (recording 8% / 1%).
  - Level −33 dB × random 0.85–1 (a counter's clicks are all alike), pan 0.4–0.6 (one device):
    ~3 dB under the knocks (solo, full load: −56.6 vs −53.4 dBFS RMS).
  - Spectral overlap (as above) with the modem 0.12 rx / 0.15 tx, with the hiss 0.46 / 0.29
    (knocks: 0.11 / 0.01 and 0.27 / 0.07): it is meant for `net-mode = "modem"`.
  - History: the first version was a 6 ms click, a white-noise snap (τ 0.12 ms) over a ring at
    1.0–1.1 kHz (τ 0.8 ms), at −28 dB; 18% of its energy was above 4 kHz, which made it thin and
    high.

### 4.4 Network (main interface)

| Signal | Mapping | Sound |
|---|---|---|
| rx bytes/s | `logmap(2e3, 6e7)` (`[range] net-bytes`), smoothing attack 30 ms / release 350 ms | `net-mode = "hiss"` (`"modem"`, the default: see below). Data hiss: sample-and-hold (factor 10 → 3 as level rises), quantized, gated in 160-sample chunks (on-probability 0.2 → 0.97), band-pass 1.1–2.9 kHz, pan 0.25 (left). Gain `lerp(−44 → −21 dB)`; silent below level 0.02, fades in up to 0.08 |
| tx bytes/s | same | Same, with band-pass 2.6–6.2 kHz and pan 0.75 (right) |
| packets/s (rx + tx) | `logmap(20, 5e4)^1.5 × 40` ticks/s (`[range] net-packets`) | 4 ms sine blips at 4.6–6.6 kHz, −35 dB, panned by rx/tx share |
| New TCP connections | Per new connection, max 4 per block | Sonar ping: glide 1500 → 1320 Hz, 260 ms, 40 ms decay, echo at 95 ms (×0.3), −30 dB |
| TCP retransmits | Any delta > 0; cooldown 0.45 s; intensity `logmap(Δ, 1, 300)` (`[range] retrans`) | Glitch: 3–6 stutters of square-wave buzz (70–140 Hz) × crushed noise, 18–35 ms each with gaps between; level −31 + 7·intensity dB. The data hiss (or modem) is ducked to 15% for the glitch's duration (not when the glitch channel is muted) |
| Link up / down | link state transition on any interface (not only the main one, §3) | 0.55 s harmonic sweep: 90 → 620 Hz swelling up on link up, 620 → 70 Hz decaying on link down, −24 dB |

**Modem** (`net-mode = "modem"`, the default): rx and tx as a dial-up modem instead of the hiss, from the
handshake recording that inspired it (V.21 FSK, then the scrambled-data roar). Same level `x`
(the smoothed `logmap` above), pans (rx 0.25, tx 0.75), threshold and fade-in, and ducking.
Switching `net-mode` (also live, on reload) ramps one out and the other in over one block; the
silent one isn't computed. Per direction:

- **FSK bursts:** async serial frames of 10 bits (start bit = space, 8 random data bits, stop
  bit = mark) as continuous-phase FSK, mark below space as in V.21. rx: mark 1650 Hz / space
  1850 Hz (V.21's answer channel). tx: 2950 / 3350 Hz, clear of the rx band. Baud rate
  `explerp(150 → 600, x)`; each frame plays with probability `lerp(0.2 → 0.97, x)`, else it is a
  silent gap. Gate envelope: one pole, τ = 3 ms (no clicks).
- **Data roar:** from `x` = 0.4 up, a 16-QAM signal (random points, I/Q ∈ {±1, ±3}, 600
  symbols/s) on a carrier at the band centre (rx 1750 Hz, tx 3150 Hz) takes over a share
  `q = 0.5 × clamp((x − 0.4) / 0.6, 0, 1)` of the power; FSK and QAM are each scaled to unit RMS
  and mixed as `√(1−q)·fsk + √q·qam`, under the same gate.
- Band-pass (2nd-order Butterworth, fixed): rx 1.3–2.3 kHz, tx 2.55–3.8 kHz.
- Gain `lerp(−41 → −18 dB, x)`: 3 dB over the hiss curve, because the raw signal is 4–5 dB
  quieter than the hiss's. Measured (`--simulate`, `--solo net`): 1–3 dB below the hiss in RMS,
  because tones in this band stand out more than noise (download −23 vs −21.8 dBFS, upload
  −29 vs −26.4); ~90% of the rx energy is in 1.1–2.4 kHz and ~90% of the tx energy in 2.4–4 kHz
  (the hiss: 59% / 47%, with 40% of the upload above 4 kHz). Same CPU cost as the hiss in Rust;
  cheaper in the prototype (its band-pass is designed once, not every block).

### 4.5 Master

Sum of layers × `--volume` (dB, ramped over one block when a reload changes it), then `tanh`
soft limiter, then s16le stereo.
Measured levels in the demo scenario (seconds 2–8 idle, 25–35 full load; RMS over both
channels, mean of 4 Rust renders): with the defaults (water, modem, geiger) about −33.7 dBFS
at idle and −19 dBFS at full load; with the fan bed −34 / −21.7. With `net-mode = "hiss"` and
`ctxt-mode = "wood"` (the defaults before the modem): −32 / −19.4; the modem's browsing bursts
sit 1–3 dB under the hiss's, hence the quieter idle.
(Earlier figures, −32 / −21.5 for the water bed and −33 / −22 for the fan, don't reproduce at
full load with this method: the water bed measures ~2 dB louder. Before the bed rework, the same
windows gave −32 / −20 for the old `machine` mode.)

## 5. Architecture

```
LiveSource / SimSource ──poll()──► metrics dict ──► Engine.render(n, m)
                                                    ├─ Cpu (Water | Fan bed, blade, cores)
                                                    ├─ Crackle
                                                    └─ Net
                                                    → tanh → s16le bytes → ALSA / player stdin / WAV
```

- **Control rate:** one metrics poll and parameter update per block (default 2048 samples at
  48 kHz, about 43 ms). Gains are ramped linearly across each block to avoid zipper noise.
  Filters keep their state across blocks while their coefficients move (`StateFilter`).
- **Events** (`OneShots`): an accumulating buffer, so sounds can cross block boundaries.
- **Output:** `--out auto` (Rust) first writes natively to the ALSA device `--device` (default
  `default`, which PipeWire and PulseAudio desktops route to their server). The buffer is
  max(200 ms, 4.4 blocks): ALSA splits it into four periods, so a period holds at least one block
  and there is about one wakeup per block. Blocking writes pace the loop; underruns and suspend
  are recovered. If ALSA can't be opened, it falls back to piping raw PCM to `pacat` (works with
  PipeWire via pipewire-pulse), then `aplay`, then `pw-cat --raw`, which is all the prototype does.
  Also `--out stdout`, or `--render file.wav`. The player pipe buffer is shrunk to 16 KB
  (`F_SETPIPE_SZ`), and the loop paces itself to at most ~200 ms ahead of real time.
- **Metrics dict contract:** `cpu, cores, ctxt, rx_bps, tx_bps, rx_pps, tx_pps, conns, retrans,
  link_event ('up'|'down'|None), link_iface (interface of the link event, or None), iface`. Event fields are deltas since the previous poll.
- **Tray and pause** (Rust): a StatusNotifierItem tray icon (D-Bus, via `ksni`) shows the
  radiation trefoil ☢ (U+2622), drawn from geometry so it needs no font: black on yellow while
  playing, grey while paused. The menu has Pause/Resume, Reload config (same as `SIGHUP`, see
  "Configuration") and Exit, and left-click opens it too.
  `SIGUSR1` also toggles pause. Pause fades the output out over one block, plays that out and
  closes the stream (ALSA drained, player stdin closed), so the sound card can suspend. Metric
  polling stops; the process idles at ~2 wakeups/s and no measurable CPU. Resume re-baselines
  every counter, so the pause doesn't come out as one burst of pings or glitches, reopens the
  output and fades in over one block. Exit, Ctrl-C and SIGTERM fade out the same way and exit 0. Without a session
  bus it says so and plays on without the icon; without a tray host yet (a login service can
  start before the panel) it says so once and shows the icon when one appears
  (`assume_sni_available`). `--no-tray` disables it; building with
  `--no-default-features` leaves it out entirely.
- **TUI** (`--tui`): live per-channel meters drawn on stderr (ANSI, alternate screen, no
  extra dependency). One row per audible channel: the CPU bed (water or fan, whichever
  `cpu-mode` picked), blade tone, core voices; ctxt crackle; rx, tx (hiss, or modem with its
  baud rate), packet ticks, connection ping, retransmit
  glitch, link sweep. Each row shows the channel's measured block RMS (dBFS, scale −60…−12,
  30 dB/s release so short events stay visible), a strip marking where the channel sits in the
  spectrum (log 20 Hz–20 kHz, shaded by level, dotted where it is silent), and the metric
  driving it. A muted channel's row is grey, with `off` and "muted" (its meter still falls
  through an event tail that was already playing). Levels are measured on the rendered audio, not derived from metrics, and each
  network event kind has its own `OneShots` buffer for this. Sync: every block's snapshot is
  queued with the time it reaches the speaker (`t0 + samples_written / sr + lag`), and the
  newest due snapshot is drawn. `lag` defaults to 60 ms for ALSA or a player and 0 for `--out stdout`.
  In the prototype it costs about 0.2 ms per block (~0.5% of a core). It cannot be combined with
  `--render`.
- **Rust implementation:** same structure, with `Metrics` (a struct) in place of the dict, and `link_event` as
  `Option<LinkEvent>`. The procfs files stay open and are re-read with `pread` at offset 0,
  reopened on error. `--debug` additionally prints poll / render / write time per block
  (Rust: poll split into `/proc/stat`, route, links, interface counters and `/proc/net/snmp`).
- **Simulation:** `--simulate` runs a scripted 60 s scenario (idle and browsing → CPU ramp and
  download → full load with retransmits → single pinned core and upload → connection storm →
  link down and up). Use it for tuning without loading the machine, and for regression renders.

### Configuration

Settings come from the defaults, then the config file, then the command line: an option given on
the command line always wins, also after a reload. The file is
`$XDG_CONFIG_HOME/ambient-cpu/config.toml` (else `~/.config/ambient-cpu/config.toml`), read if
present; `--config FILE` names another one, which must exist, and `--no-config` skips it.
`config.example.toml` lists every key. Both implementations read the same file; the Rust-only
keys (`netlink`, `tray`, `device`, `out = "alsa"`) are accepted and ignored by the prototype
(`alsa` falls back to `auto`).

| Key | Type | CLI | Applies |
|---|---|---|---|
| `cpu-mode` | `"water"` \| `"fan"` (the CPU noise bed, §4.1) | `--cpu-mode` | at once |
| `net-mode` | `"hiss"` \| `"modem"` (the rx / tx sound, §4.4) | `--net-mode` | at once |
| `ctxt-mode` | `"wood"` \| `"geiger"` (the crackle's tick sound, §4.3) | `--ctxt-mode` | at once |
| `iface` | string | `--iface` | restart |
| `net`, `ctxt` | bool | `--no-net`, `--no-ctxt` | restart |
| `netlink`, `tray` | bool (Rust only) | `--no-netlink`, `--no-tray` | restart |
| `rate`, `block` | integer (≥ 8000, > 0) | `--rate`, `--block` | restart |
| `out` | `"auto"`, `"alsa"`, `"pacat"`, `"aplay"`, `"pw-cat"`, `"stdout"` | `--out` | restart |
| `device` | string (Rust only) | `--device` | restart |
| `volume` | number, dB | `--volume` | at once |
| `tui-lag` | number ≥ 0, ms | `--tui-lag` | at once |
| `mute`, `solo` | array of channel or group names | `--mute`, `--solo` (comma-separated; `''` clears) | at once |
| `[gain]` *channel* | number, dB offset | `--gain CH=DB` (repeatable) | at once |
| `[range]` `ctxt`, `net-bytes`, `net-packets`, `retrans` | `[lo, hi]`, 0 < lo < hi | `--ctxt-lo`, `--ctxt-hi` | at once |

- **Channels** (one per TUI row): `water`, `fan`, `blade`, `cores`, `crackle`, `rx`, `tx`,
  `ticks`, `ping`, `glitch`, `sweep`. `mute` and `solo` also take the groups `cpu` (water, fan,
  blade, cores), `net` (rx, tx) and `events` (ticks, ping, glitch, sweep). With `solo`
  non-empty only the channels listed play; `mute` applies on top. The bed `cpu-mode` didn't
  pick, and channels of a layer that is off, are valid names and stay silent (`--solo fan` with
  the water bed plays nothing: add `--cpu-mode fan`).
- **Gains:** each channel's linear gain, `10^(dB/20)` or 0 when muted, multiplies its target
  gain inside the layer: continuous channels (water, fan, blade, cores, rx, tx) ramp to it over
  one block like any gain change, so a mute or reload is click-free. Event channels scale each new
  one-shot; a muted event channel schedules none, and one already playing finishes. A muted glitch
  doesn't duck the hiss. Muted layers are still computed (state stays continuous, CPU cost
  unchanged), except a silent CPU bed, which skips its noise and filters (that is what makes
  `cpu-mode` live); `--no-net` / `--no-ctxt` remove a layer entirely.
- **Reload:** `SIGHUP` (`systemctl --user reload ambient-cpu`) or Reload config in the tray menu
  re-reads the file, re-applies the command line and validates the result. `cpu-mode`,
  `net-mode`, `ctxt-mode`, mute, solo, gains, ranges, volume and `tui-lag` take effect from the next block (also while paused); changed
  restart-only keys are named in a log line and keep their running values. A reload that fails
  logs the error and changes nothing.
- **Validation:** unknown tables and keys, wrong types, unknown channel names, non-finite numbers,
  empty `iface`, ranges without 0 < lo < hi, `rate` < 8000 and `block` = 0 are errors. The first
  one is reported as `FILE:LINE: key: message`, and at startup ambient-cpu exits with status 2.
  Command-line-only options (`simulate`, `render`, ...) and the `no-*` / `ctxt-lo` spellings are
  rejected with a hint to the config-file form.
- **Format** (Rust parses it by hand, without crates): a TOML subset. Top-level `key = value`
  lines, `[gain]` and `[range]` tables, bare keys, `#` comments, basic and literal single-line
  strings, integers, floats (`6e7`, `1_000`), booleans and arrays (which may span lines). Inline
  tables, dotted and quoted keys, multi-line strings, dates and arrays of tables are errors. The
  prototype uses Python's `tomllib` (full TOML) with the same schema checks and messages.
- At startup, the file in use, the three modes and any non-default mix (`volume -3 dB; solo fan;
  gain tx -6 dB`) are logged.

### CLI

```
--config FILE  --no-config
--cpu-mode water|fan        --net-mode hiss|modem   --ctxt-mode wood|geiger
--iface IF   --no-net   --no-ctxt
--mute LIST  --solo LIST    --gain CH=DB
--ctxt-lo N  --ctxt-hi N    --volume dB  --rate Hz  --block N
--out auto|alsa|pacat|aplay|pw-cat|stdout   --device NAME     (alsa and --device: Rust only)
--simulate  --render WAV  --duration S  --debug
--tui  --tui-lag MS
--no-tray  --no-netlink                                        (Rust only)
```

## 6. Performance budget

| | Target | Prototype | Rust |
|---|---|---|---|
| CPU, % of one core | < 0.5% | ~2.5–3% on a fast desktop; 7.6–13.8% on the laptop below | ~0.9% on the laptop below; ~1.4% on a desktop, PipeWire's ALSA plugin thread included |
| RSS | < 10 MB | ~100 MB (mostly numpy/scipy) | ~5 MB (~3.5 MB without the tray) |
| Wakeups | ≤ 25/s | ~23/s (control blocks) | ~23/s; ~2/s while paused |
| Metric reads per block | | `/proc/net/dev`, `/proc/net/snmp`, `/proc/stat` every 4th, route every 5 s; carrier files every 0.25 s | `/proc/net/snmp`, `/proc/stat` every 4th, kept open (`pread`); netlink stats request; link events every 4th |

The CPU target is not met in absolute terms, but what is left is mostly per-wakeup cost, not work:
a process that runs ~1% of the time does so on a cold cache at low clock, so rendering takes
~70–80 µs per block in batch (`--render`) and 2–3× that in realtime, and every syscall costs
several µs. That is why halving poll time shows less in the total CPU % than in the per-block
figures, and why the number of syscalls per block matters more than their individual cost.

**Desktop** (6 cores, PipeWire, ALSA `default`, Wi-Fi, machine mode; `--debug` per-thread
breakdown): ~1.4% of a core, of which the main thread ~1.15% and PipeWire's ALSA plugin thread
~0.2%. Per block: metric reads ~125 µs (`/proc/net/snmp` ~55, netlink interface counters ~33,
`/proc/stat` ~30 amortised, links ~2), render ~260 µs, ALSA write ~65 µs. Before netlink and the
single-`pread` reads (§7) it was ~1.5%, with metric reads ~215 µs. Measured with the old
`machine` mode, which is today's fan bed; the water bed does about as much work per sample (two
noise samples, a 2nd- and a 1st-order filter per channel, vs. two 2nd-order filters), and the
silent bed is skipped, so the numbers should carry over. Not re-measured.

**Side-by-side** on one machine (Ryzen 5 4500U laptop, `schedutil`, in a devcontainer; `--out
stdout`, 20–40 s after warm-up), % of one core, measured before ALSA output and netlink, and
with the old CPU modes (§4.1): `stream` was the water bed alone, `machine` the fan bed with the
core tones, which is what both `cpu-mode`s now cost:

| | Python | Rust |
|---|---|---|
| `--simulate`, stream | 9.3% | 0.80% |
| `--simulate`, machine (8 cores) | 13.8% | 0.80% |
| live, stream | 7.6% | 0.77% |
| live, machine (6 cores) | 10.3% | 0.65–0.82% |

Power: an open audio stream keeps the PipeWire graph and the sound card's codec awake, which
matters on laptops (see open questions).

## 7. Rust implementation

`Cargo.toml`, `src/`. The only crate dependency is `ksni` for the tray icon, a
pure-Rust D-Bus stack needing no system libraries, behind the default `tray` feature: about 2.4 MB
binary and +1.3 MB RSS. `cargo build --release --no-default-features` gives a dependency-free
~550 KB binary without the tray. `--target x86_64-unknown-linux-musl` gives a static binary. `make` builds
`dist/ambient-cpu` in Docker (`Dockerfile`: Rust on Debian bookworm, so hosts need glibc ≥ 2.35;
BuildKit cache mounts for the registry and `target/`; a `scratch` stage exports only the binary),
so building needs no host toolchain. `make test` runs `cargo test` there; `make native` builds with
a local toolchain; `make install` installs the binary and the systemd user unit. Same CLI as the
prototype (§5), plus native ALSA output, netlink and the tray. `cargo test` checks the filter
designs against `scipy.signal.butter` and the approximations below.

**Done**
- Every layer, source, the TUI, `--render`, `--debug`, and output through the same players
  (`pacat` → `aplay` → `pw-cat`, 16 KB pipe) or stdout, with the same pacing.
- Native ALSA output (§5), preferred by `--out auto`. libasound is loaded at runtime with
  `dlopen`, so building needs no headers or crates, and a machine without it falls back to the
  players. The static musl binary can't `dlopen`, so it always uses the players. ALSA was chosen
  over `pipewire-rs` (needs libpipewire headers and clang to build) and `cpal` (needs libasound
  headers and pkg-config, and uses ALSA underneath anyway). Measured with the `null` device against
  a `cat` stand-in player: about 0.1–0.17 points of a core less. On a desktop the saving is one
  process, one pipe copy and its wakeups; PipeWire's ALSA plugin thread then does in-process what
  `pacat` did, at ~0.2% of a core (§6).
- Butterworth filters designed as in scipy (bilinear transform with prewarping). The order-2
  band-pass runs as two biquad sections, each normalised to unity gain at the band centre; all
  filters are transposed direct form II, like `lfilter`, and keep their state while coefficients move.
- Netlink instead of `/proc/net/dev` and the carrier scan (`--no-netlink` restores them; also the
  automatic fallback when the socket can't be opened). In the devcontainer, poll time per block
  dropped from ~125–150 µs to ~100 µs, and the whole process went from 0.93–0.97% to 0.87–0.90% of a
  core (three interleaved 30 s pairs, ALSA `null`). Hot, a `RTM_GETSTATS` round trip is ~1.6 µs
  against ~3.1 µs for reading `/proc/net/dev`; idle link-event checks are ~0.3 µs. What matters at
  this duty cycle is the number of syscalls per cold wakeup, which is why link events are collected
  every 4th block rather than every block. Procfs files are read with one `pread` (a short read
  means EOF) instead of two, which helps both paths.
- Config file and reload (§5, "Configuration") in `src/config.rs`: settings struct, schema checks
  and a ~250-line TOML-subset parser with unit tests, so the build stays dependency-free.
- `systemd/ambient-cpu.service`: a user unit tied to `graphical-session.target`
  (`Restart=on-failure` after 5 s, `ExecReload` sends `SIGHUP`), installed by `make install` into `~/.local/bin` and
  `~/.config/systemd/user`. A login service can start before the panel, hence the tray's
  wait-for-host behaviour (§5).
- A/B against the prototype over repeated `--simulate` renders: per-segment RMS within the
  run-to-run spread (CPU layers alone within ~0.5 dB), same <600 Hz energy split (§4.1), rx/tx
  hiss band levels within 0.1 dB. Both are unseeded, so compare statistics, not samples.

**Deliberate numerical differences from the prototype** (inaudible, for CPU cost)
- Noise: splitmix64 RNG; normals are an Irwin–Hall sum of four 16-bit uniforms scaled to unit
  variance (bounded at ±3.46σ) instead of exact Gaussians.
- Soft limiter: 7/6 Padé approximant of `tanh` for |x| < 4 (< 0.5 LSB of 16-bit output from the
  exact value), libm `tanh` above.
- Oscillators (blade tone, core voices) are rotating phasors with harmonics from the double/triple
  angle formulas, renormalised every block; core voices run four at a time.

**Not done yet**
- Metric collection on its own thread, with a lock-free hand-off to the audio callback, so audio
  keeps running when procfs reads stall under heavy load. Today one loop does both, as in the
  prototype. Low priority: at ~125 µs of reads per 43 ms block, stalls are not a problem in
  practice, and a second thread would add its own wakeups.

## 8. Roadmap

1. **Tune by ear** on real machines: crackle range, level balance between layers, network ranges.
2. **Multiple interfaces with spatial placement:** one `Net` instance per interface, each with
   its own pan position (later possibly HRTF/binaural for front/back). Requires an interface
   selection policy to avoid counting traffic twice: physical NICs by default, VPN/tunnel
   interfaces as separate voices, ignore `lo`, `veth*`, `br-*`, `docker0` unless asked.
3. **PSI** (`/proc/pressure/{cpu,io,memory}`) as stall indicators, possibly replacing or
   complementing raw load.
4. **Memory layer:** a slow "heaviness" (low drone, or overall muffling) driven by
   `MemAvailable` or memory PSI; swap-in/out (`/proc/vmstat` `pswpin/pswpout`) as discrete drips.
5. ~~Config file (TOML) for ranges, gains and layer enable flags; hot reload.~~ Done (§5,
   "Configuration"). Still open: applying restart-only keys (`iface`, `net`, ...) on reload
   by rebuilding the engine or source.
6. Metrics thread (§7, low priority).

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
