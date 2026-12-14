# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

ambient-cpu turns Linux CPU and network activity into an ambient soundscape. The project has three main parts:
- `prototype/ambient-cpu.py` is a working Python prototype in a single file (dependencies in `prototype/requirements.txt`).
- The Rust implementation at the repository root (`Cargo.toml`, `src/`) is the main one. It is at feature parity with the prototype, plus native ALSA output, netlink for interface counters and link events (`--no-netlink` falls back to procfs/sysfs like the prototype), a tray icon and pause (SPEC §3, §5, §7). Its only crate dependency is `ksni` (tray, default feature `tray`); `--no-default-features` builds without any.
- `SPEC.md` is the design document. It covers sound mappings, metric sources, the architecture, the performance budget, the Rust implementation (§7), the roadmap and open questions.

**SPEC.md is the source of truth.** It records the exact constants the code uses, such as frequencies, dB levels, smoothing time constants and logmap ranges. Whenever you change a mapping or constant in `src/` or `prototype/ambient-cpu.py`, update the matching section of SPEC.md (§4 for sound, §3 for metrics, §5 for the CLI and config file) and the other implementation. The reverse also applies. A new setting goes into both config loaders (`src/config.rs`, the config section of the prototype, with identical error messages), the CLI of both, `config.example.toml`, and the SPEC §5 key table.

## Running

`make` builds `dist/ambient-cpu` in Docker (see `Makefile`, `Dockerfile`; no Docker in this devcontainer, so use cargo here). `make install` installs it with the systemd user unit `systemd/ambient-cpu.service`; there is no systemd here, so test it with `PREFIX=`/`UNITDIR=` pointing at the scratchpad.

```sh
cargo build --release && cargo test --release                       # tests: filter designs vs scipy, RNG/tanh approximations
target/release/ambient-cpu --simulate --render demo.wav --duration 60   # scripted 60 s scenario to WAV (no audio device needed)
target/release/ambient-cpu --simulate --out stdout > /dev/null           # exercise the realtime loop without a player
target/release/ambient-cpu --debug                                       # live: metrics, own CPU%, poll/render/write µs per block
target/release/ambient-cpu --simulate --out stdout --tui > /dev/null     # per-channel meters TUI, no player needed
target/release/ambient-cpu --no-config --simulate --solo fan --render fan.wav   # one channel alone (names: SPEC §5)
```

The Python prototype takes the same flags (`python3 prototype/ambient-cpu.py ...`) and requires `numpy` and `scipy`. The devcontainer installs them as Debian packages; elsewhere use `pip install -r prototype/requirements.txt`.

To check a change to the sound, render the `--simulate` scenario to WAV, because it is deterministic in structure though not seeded. Then compare levels and spectra before and after. SPEC.md gives reference measurements to check against:
- §4.1 (CPU noise bed, `--cpu-mode water` (default) or `fan`; render one alone with `--solo water` or `--cpu-mode fan --solo fan`): water has ~50% of its energy above 600 Hz at idle and ~94% below 600 Hz at full load; the fan has 25% above 1.1 kHz at full load.
- §4.5: about −33.7 dBFS RMS at idle and −19 dBFS at full load with the defaults (water, modem, geiger; −34 / −21.7 with the fan), seconds 2–8 and 25–35 of the scenario.
- §6: the budget table (prototype ~2.5–3% of a core, Rust ~1.4% on a desktop), the desktop per-block breakdown, and a Python/Rust side-by-side table. Absolute CPU % depends heavily on the machine, so compare both implementations on the same machine.

To compare the two implementations, render both several times and comparing per-segment statistics. Neither is seeded, so samples never match.

Live mode reads `/proc/net/*`, which only shows the reading process's network namespace. Inside this devcontainer, network metrics describe the container, not the host. Live playback needs an ALSA device (Rust) or `pacat`/`aplay`/`pw-cat`. There's no sound card or player here, so use `--render`, `--out stdout`, or ALSA's built-in devices: `--out alsa --device null` exercises the native path, and `--device "file:FILE=out.raw,FORMAT=raw"` captures what it plays. There is no D-Bus session bus either, so the tray can't be shown here: the program reports that and plays on, and `kill -USR1 <pid>` exercises pause/resume.

## Architecture

The Rust implementation mirrors this structure module by module (`source.rs`, `layers.rs`, `engine.rs`, `tui.rs`, `dsp.rs`, `config.rs`), with a `Metrics` struct in place of the dict.

- **Settings:** defaults, then `~/.config/ambient-cpu/config.toml` (`--config`, `--no-config`), then the command line, which always wins. Rust parses a TOML subset by hand (keep it crate-free); the prototype uses `tomllib`. SIGHUP (and the tray's Reload config) re-reads the file. Only the `Mix` (per-channel gains incl. mute/solo, `cpu-mode`, `[range]` logmap ranges, volume) and `tui-lag` apply live; layer/source/output settings need a restart. Layers take `&Mix` in `render` and fold the channel gain into their ramped target gains, so don't apply channel gains outside the layers.

Control-rate/audio-rate split: each block of 2048 samples by default (about 43 ms at 48 kHz) does the following:
1. It polls a source for a **metrics dict**.
2. `Engine.render(n, m)` sums the layers.
3. The sum passes through a `tanh` soft limiter.
4. The result is written as s16le stereo bytes.

- **Sources**: `LiveSource` (counter deltas from procfs, plus netlink in Rust, over the monotonic time that actually elapsed) and `SimSource` (a scripted scenario). Both must produce the same dict keys: `cpu, cores, ctxt, rx_bps, tx_bps, rx_pps, tx_pps, conns, retrans, link_event, link_iface, iface`. Event fields (`conns`, `retrans`, `link_event`) are deltas since the previous poll. Both implementations keep this contract, so don't change it casually.
- **Layers**:
  - `Cpu`: a noise bed (`Water` or `Fan`, picked by `cpu-mode`, which is part of the `Mix` so a reload switches it; the silent bed skips rendering) plus the blade tone and per-core voices. `Engine` smooths its load and per-core inputs, so the layers never see raw metrics.
  - `Crackle`, driven by context switches (wooden knocks or Geiger clicks, picked by `ctxt-mode`, also in the `Mix`).
  - `Net`, which handles continuous rx/tx (data hiss or dial-up `Modem`, picked by `net-mode`, part of the `Mix` like `cpu-mode`) plus discrete events.
- **Continuous states vs. discrete events**: states use smoothed parameters with per-block linear gain `ramp()`s, which avoid zipper noise. Events go into a `OneShots` buffer, so sounds can cross block boundaries.
- **Loudness model**: filtered noise passes through `Norm` (running-RMS normalization), and then each layer's explicit dB gain curve sets its level. Filter sweeps should change timbre, not loudness. `StateFilter` recomputes Butterworth coefficients every block but keeps the filter state (`zi`).
- **Frequency bands per layer** are kept separate on purpose so layers don't mask each other: CPU sits low to mid, crackle low-mid (pitched knocks at 480–880 Hz, below the hiss), and network upper-mid to high. Unbounded quantities use `logmap` with **fixed** ranges and no auto-ranging (SPEC §2).

## Constraints from the spec

- The monitor must stay light on the machine it monitors. Avoid per-sample Python loops and use vectorized numpy per block.
- Sound must be ambient and comfortable for hours: no harsh noise and no alert beeps. Threshold alerting, per-process attribution, eBPF and multi-host monitoring are explicit non-goals.
