# sysdrone

Hear your Linux machine instead of watching graphs. sysdrone turns CPU and network activity into
a quiet ambient soundscape. Most of the time you stop noticing it, and you notice when it changes:
a busy build, a single pinned core, a big download, a flaky connection, a dropped link.

It is a single-file Python prototype ([`prototype/sysdrone.py`](prototype/sysdrone.py)). The design, with every constant and mapping,
is in [SPEC.md](SPEC.md).

## What you hear

| Channel | Driven by | Sound |
|---|---|---|
| **CPU**, `stream` mode (default) | total CPU load | a light trickle at idle that widens into a low, roaring waterfall at 100% |
| **CPU**, `machine` mode | total load, plus per-core load | fan noise and a blade tone that spin up with load, plus one soft tone per core. Together the core tones form a chord, so one busy core sounds like a single note and all cores busy sound like a full chord |
| **Crackle** | context switches/s | sparse relay-like clicks that get denser as the system churns |
| **rx / tx hiss** | bytes/s received / sent | grainy "data" hiss: download on the left, upload on the right, upload a little higher in pitch |
| **Packet ticks** | packets/s | tiny high ticks |
| **Ping** | new TCP connections | a soft sonar ping |
| **Glitch** | TCP retransmits | a short stutter, while the data hiss drops back |
| **Sweep** | link up / down on any interface (Wi-Fi, Ethernet, VPN, Docker...) | a rising or falling sweep |

Each layer sits in its own frequency band (CPU low, crackle mid, network high) so they don't mask
each other. Nothing beeps or alarms, so it is meant to run for hours.

## Requirements

- Linux (metrics come from `/proc` and `/sys`)
- Python 3 with `numpy` and `scipy`
- For live sound, one of these players: `pacat` (PulseAudio, or PipeWire through pipewire-pulse),
  `aplay` (ALSA) or `pw-cat` (PipeWire). You don't need one to render to a WAV file or to watch the TUI.

## Install

```sh
git clone https://github.com/AdriandeCita/ambient-cpu.git && cd ambient-cpu
python3 -m venv .venv && . .venv/bin/activate
pip install -r prototype/requirements.txt
```

On Debian or Ubuntu you can install `python3-numpy python3-scipy` from the system packages
instead. Players come from `pulseaudio-utils` (`pacat`), `alsa-utils` (`aplay`) or `pipewire-bin`
(`pw-cat`).

## Quick start

**1. Hear a demo without touching your machine.** `--simulate` plays a scripted 60-second
scenario: idle browsing, CPU ramping to 100% while a download runs, retransmits, one pinned core
with an upload, a burst of new connections, then the link going down and up again.

```sh
python3 prototype/sysdrone.py --simulate --tui
```

With no audio device, render the scenario to a file and play it elsewhere:

```sh
python3 prototype/sysdrone.py --simulate --render demo.wav --duration 60
```

**2. Listen to your own machine.**

```sh
python3 prototype/sysdrone.py                    # stream mode, default network interface
python3 prototype/sysdrone.py --cpu-mode machine # machine room, one tone per core
```

Press Ctrl-C to stop. To check that it reacts, run something heavy, e.g. `stress -c 4`, a
compile, or a large download.

## The TUI: see what you are hearing

`--tui` draws one live meter row per sound channel, timed to match the audio:

```sh
python3 prototype/sysdrone.py --tui
python3 prototype/sysdrone.py --simulate --out stdout --tui > /dev/null   # meters only, no sound
```

```
channel            dB level            │20      100         1k          10k │ driven by
cpu fan           -37 ███████▌         │▒▒▒▒▒▒▒▒▒▒▒▒▒▒▒     ┊           ┊   │ load  22%  lowpass 354 Hz
cpu blade tone    -48 ████             │     ▒  ░  ░        ┊           ┊   │ 56 Hz + harmonics
cpu core voices   -50 ███▏             │        ░ ░ ░░░ ░░░·░░          ┊   │ cores ▂▂▂▂▂▂▂▂
ctxt crackle      -59 ▍                │        ┊         ░░░░░░░░░░    ┊   │    84.8k ctxt/s →  9.6 clicks/s
net rx hiss  L    -53 ██▏              │        ┊           ░░░░░░      ┊   │ rx    0.7 kB/s
net tx hiss  R      ·                  │        ┊           ┊    ·····  ┊   │ tx    1.0 kB/s
new-conn ping       ·                  │        ┊           ┊··         ┊   │ 19 connections so far
```

How to read it:

- **dB / level**: how loud the channel actually is right now, measured from the audio itself.
  Short events (pings, glitches, clicks) fade out slowly on the meter so you can catch them.
- **Strip** (20 Hz–20 kHz, log scale): where the channel sits in pitch, shaded by loudness. Dots
  mark where a silent channel would sound. In `stream` mode, watch the CPU band open downward as
  load rises.
- **Driven by**: the metric behind the sound.
- The header shows the total output level, the peak, and sysdrone's own CPU use.

If the meters run slightly ahead of or behind the sound, adjust the assumed speaker delay with
`--tui-lag MS`. The default is 60 for a player and 0 for `--out stdout`. Bluetooth headphones
typically need 150–250.

## Options

| Option | Default | Meaning |
|---|---|---|
| `--cpu-mode stream\|machine` | `stream` | CPU sound: water, or machine room with per-core tones |
| `--iface IF` | default-route interface | network interface to listen to (otherwise re-detected every 5 s) |
| `--no-net`, `--no-ctxt` | | turn off the network layer / the crackle |
| `--ctxt-lo N`, `--ctxt-hi N` | `3000`, `500000` | context switches/s that map to the sparsest / densest crackle |
| `--volume dB` | `0` | master gain, e.g. `--volume -6` |
| `--out auto\|pacat\|aplay\|pw-cat\|stdout` | `auto` | player to use; `stdout` writes raw s16le stereo PCM |
| `--rate Hz`, `--block N` | `48000`, `2048` | sample rate; samples per control step (~43 ms) |
| `--simulate` | | use the scripted scenario instead of real metrics |
| `--render WAV`, `--duration S` | `60` | render to a WAV file instead of playing |
| `--tui`, `--tui-lag MS` | | live channel meters (see above) |
| `--debug` | | print metrics and sysdrone's own CPU use to stderr once a second |

Piping the raw stream to a player of your choice:

```sh
python3 prototype/sysdrone.py --out stdout | pacat --format=s16le --rate=48000 --channels=2
```

## Tuning for your machine

- **Crackle too busy or too quiet?** Context-switch rates vary a lot between machines. Run with
  `--debug` and note `ctxt` at idle and under load, then set `--ctxt-lo` near your idle value and
  `--ctxt-hi` near your busiest value.
- **Wrong network interface?** The startup message prints the interface in use. Pick another
  with `--iface wlan0`, for example.
- **Too loud or quiet overall?** Use `--volume`, or your system mixer, where the stream shows up
  as "sysdrone".

## Caveats

- **Containers:** `/proc/net/*` only shows the network namespace sysdrone runs in. Inside a
  container or devcontainer you hear the container's traffic, not the host's. Run it on the host.
- **New connections and retransmits** are counted system-wide, not per interface.
- **Link sweeps** fire for every interface except `lo`, so starting or stopping a Docker
  container (its `veth` interface) or connecting a VPN is audible too. Traffic hiss and ticks
  still follow only the main interface.
- **Power:** an open audio stream keeps the sound card awake, which costs some battery on laptops.
- **Overhead:** about 2.5–3% of one core on a typical desktop (more on slow machines). The TUI
  adds about 0.5%.

## Troubleshooting

| Symptom | Fix |
|---|---|
| `no player found` | install `pulseaudio-utils`, `alsa-utils` or `pipewire-bin`, or use `--render` / `--out stdout` |
| `--tui draws on stderr, which is not a terminal` | don't redirect stderr when using `--tui` |
| Network layer silent | check the interface name in the startup message, or whether you're inside a container |
| Crackle constant / absent | tune `--ctxt-lo` / `--ctxt-hi` (see above) |

## Project

- `prototype/sysdrone.py`: the Python prototype. It has metric sources, sound layers, the engine, the TUI and the CLI.
- `prototype/requirements.txt`: its Python dependencies.
- `SPEC.md`: the design document and source of truth for every mapping and constant, plus the
  roadmap and the planned Rust port.

Not goals: threshold alerting, per-process attribution, eBPF, multi-host monitoring.

## License

MIT. See [LICENSE](LICENSE).
