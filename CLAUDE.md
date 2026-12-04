# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

sysdrone turns Linux CPU and network activity into an ambient soundscape. The project has two main parts:
- `prototype/sysdrone.py` is a working Python prototype in a single file (dependencies in `prototype/requirements.txt`).
- `SPEC.md` is the design document. It covers sound mappings, metric sources, the architecture, the performance budget, the planned Rust port, the roadmap and open questions.

**SPEC.md is the source of truth.** It records the exact constants the code uses, such as frequencies, dB levels, smoothing time constants and logmap ranges. Whenever you change a mapping or constant in `prototype/sysdrone.py`, update the matching section of SPEC.md (§4 for sound, §3 for metrics, §5 for the CLI). The reverse also applies.

## Running

Requires `numpy` and `scipy`. The devcontainer installs them as Debian packages; elsewhere use `pip install -r prototype/requirements.txt`.

```sh
python3 prototype/sysdrone.py --simulate --render demo.wav --duration 60   # scripted 60 s scenario to WAV (no audio device needed)
python3 prototype/sysdrone.py --simulate --out stdout > /dev/null           # exercise the realtime loop without a player
python3 prototype/sysdrone.py --cpu-mode machine --debug                    # live, prints metrics + own CPU% once a second
python3 prototype/sysdrone.py --simulate --out stdout --tui > /dev/null     # per-channel meters TUI, no player needed
```

There are no tests, linter config or build step. To check a change, render the `--simulate` scenario to WAV, because it is deterministic in structure though not seeded. Then compare levels and spectra before and after. SPEC.md gives reference measurements to check against:
- §4.1: about 97% of the energy is above 600 Hz at idle, and about 90% is below 600 Hz at full load.
- §4.5: about −33 dBFS RMS at idle and about −16 dBFS at full load.
- §6: CPU use of about 2.5–3% of one core.

Live mode reads `/proc/net/*`, which only shows the reading process's network namespace. Inside this devcontainer, network metrics describe the container, not the host. Live mode also needs `pacat`, `aplay` or `pw-cat` to play audio. None of them are installed here, so use `--render` or `--out stdout`.

## Architecture

Control-rate/audio-rate split: each block of 2048 samples by default (about 43 ms at 48 kHz) does the following:
1. It polls a source for a **metrics dict**.
2. `Engine.render(n, m)` sums the layers.
3. The sum passes through a `tanh` soft limiter.
4. The result is written as s16le stereo bytes.

- **Sources**: `LiveSource` (procfs/sysfs counter deltas over the `monotonic()` time that actually elapsed) and `SimSource` (a scripted scenario). Both must produce the same dict keys: `cpu, cores, ctxt, rx_bps, tx_bps, rx_pps, tx_pps, conns, retrans, link_event, link_iface, iface`. Event fields (`conns`, `retrans`, `link_event`) are deltas since the previous poll. The planned Rust port keeps this contract, so don't change it casually.
- **Layers**:
  - `StreamCpu` or `MachineCpu`, chosen with `--cpu-mode`. `Engine` smooths their load and per-core inputs, so the layers never see raw metrics.
  - `Crackle`, driven by context switches.
  - `Net`, which handles continuous hiss plus discrete events.
- **Continuous states vs. discrete events**: states use smoothed parameters with per-block linear gain `ramp()`s, which avoid zipper noise. Events go into a `OneShots` buffer, so sounds can cross block boundaries.
- **Loudness model**: filtered noise passes through `Norm` (running-RMS normalization), and then each layer's explicit dB gain curve sets its level. Filter sweeps should change timbre, not loudness. `StateFilter` recomputes Butterworth coefficients every block but keeps the filter state (`zi`).
- **Frequency bands per layer** are kept separate on purpose so layers don't mask each other: CPU sits low to mid, crackle mid, and network upper-mid to high. Unbounded quantities use `logmap` with **fixed** ranges and no auto-ranging (SPEC §2).

## Constraints from the spec

- The monitor must stay light on the machine it monitors. Avoid per-sample Python loops and use vectorized numpy per block.
- Sound must be ambient and comfortable for hours: no harsh noise and no alert beeps. Threshold alerting, per-process attribution, eBPF and multi-host monitoring are explicit non-goals.
