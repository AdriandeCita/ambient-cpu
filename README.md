# ambient-cpu

Hear your Linux machine instead of watching graphs. ambient-cpu turns CPU and network activity into
a quiet ambient soundscape. Most of the time you stop noticing it, and you notice when it changes:
a busy build, a single pinned core, a big download, a flaky connection, a dropped link.

A single Rust binary with a tray icon, using about 1.5% of one core. The design, with every
constant and mapping, is in [SPEC.md](SPEC.md).

## What you hear

| Channel | Driven by | Sound |
|---|---|---|
| **CPU** | total load, plus per-core load | a blade tone that spins up with load, plus one soft tone per core. Together the core tones form a chord, so one busy core sounds like a single note and all cores busy sound like a full chord |
| **CPU bed** (`--cpu-mode`) | total CPU load | under the tones, either **water** (default): a light trickle at idle that deepens into a low, rushing torrent at 100%; or a **fan** whose whoosh spins up with load |
| **Crackle** (`--ctxt-mode`) | context switches/s | sparse clicks that get denser as the system churns: a **Geiger** counter's hollow, tube-like clicks (default), or wooden **knocks**, which suit the hiss better |
| **rx / tx** (`--net-mode`) | bytes/s received / sent | download on the left, upload on the right and higher in pitch. Either a dial-up **modem** (default): warbling two-tone bursts that get faster and denser with traffic, with the modem's "shhh" data roar coming in under heavy traffic; or grainy "data" **hiss** |
| **Packet ticks** | packets/s | tiny high ticks |
| **Ping** | new TCP connections | a soft sonar ping |
| **Glitch** | TCP retransmits | a short stutter, while rx / tx drop back |
| **Sweep** | link up / down on any interface (Wi-Fi, Ethernet, VPN, Docker...) | a rising or falling sweep |

Each layer sits in its own frequency band (CPU low, crackle low-mid, network high) so they don't mask
each other. Nothing beeps or alarms, so it is meant to run for hours.

## Build

```sh
git clone https://github.com/AdriandeCita/ambient-cpu.git && cd ambient-cpu
make                       # builds dist/ambient-cpu in Docker (or podman: make DOCKER=podman)
```

No Rust toolchain needed. With one, `make native` builds the same without Docker. `make test` runs
the tests; `make CARGO_FLAGS=--no-default-features` leaves out the tray icon.

Runs on Linux with glibc 2.35 or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+). Sound goes through
`libasound` (ALSA), present on practically every desktop and routed to PipeWire or PulseAudio
there. Without it, ambient-cpu falls back to a player program: `pacat` (`pulseaudio-utils`),
`aplay` (`alsa-utils`) or `pw-cat` (`pipewire-bin`). Rendering to WAV and the TUI need neither.

## Quick start

**1. Hear a demo without touching your machine.** `--simulate` plays a scripted 60-second
scenario: idle browsing, CPU ramping to 100% while a download runs, retransmits, one pinned core
with an upload, a burst of new connections, then the link going down and up again.

```sh
dist/ambient-cpu --simulate --tui
```

With no audio device, render the scenario to a file and play it elsewhere:

```sh
dist/ambient-cpu --simulate --render demo.wav --duration 60
```

**2. Listen to your own machine.**

```sh
dist/ambient-cpu                    # water bed + one tone per core; default network interface
dist/ambient-cpu --cpu-mode fan     # a fan under the core tones instead of water
```

A ☢ icon appears in the system tray, with **Pause/Resume**, **Reload config** and **Exit** in its menu. Pausing fades
out and releases the sound card. `pkill -USR1 ambient-cpu` toggles pause too, e.g. from a hotkey.
The tray needs a StatusNotifierItem host: KDE, XFCE, waybar and most panels have one; on GNOME,
install the AppIndicator extension. Without a session bus, ambient-cpu says so and plays on; if
the panel starts after it, the icon appears once the panel is up.

Press Ctrl-C (or use Exit) to stop. To check that it reacts, run something heavy, e.g. `stress -c 4`, a
compile, or a large download.

## Run at login

`make install` copies the binary to `~/.local/bin` and a systemd user unit to
`~/.config/systemd/user` (`PREFIX=` or `BINDIR=` to install elsewhere; the unit follows). It builds
first if there is no `dist/ambient-cpu` yet; after changes, `make && make install` updates and
restarts it.

```sh
make install
systemctl --user enable --now ambient-cpu     # now, and at every graphical login
systemctl --user kill -s USR1 ambient-cpu     # pause / resume, besides the tray menu
systemctl --user reload ambient-cpu           # re-read the config file
journalctl --user -u ambient-cpu              # its messages
make uninstall                                # stop, disable, remove
```

Settings go in the config file (see below). Options can also go on the `ExecStart=` line
(`systemctl --user edit --full ambient-cpu`), where they override the file. Exit in the tray
stops it until the next login; if it fails, e.g. because the sound server isn't up yet, systemd
restarts it after 5 s. It is tied to `graphical-session.target`, which GNOME, KDE and most
systemd-managed sessions activate; for a window manager that doesn't, use
`systemctl --user add-wants default.target ambient-cpu.service` instead of `enable`.

## The TUI: see what you are hearing

`--tui` draws one live meter row per sound channel, timed to match the audio:

```sh
dist/ambient-cpu --tui
dist/ambient-cpu --simulate --out stdout --tui > /dev/null   # meters only, no sound
```

```
channel            dB level            │20      100         1k          10k │ driven by
cpu water         -42 ██████▏          │        ┊      ▒▒▒▒▒▒▒          ┊   │ load   5%  band 366 Hz – 1.1 kHz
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
  mark where a silent channel would sound. Watch the water band open downward as load rises.
- **Driven by**: the metric behind the sound.
- The header shows the total output level, the peak, and ambient-cpu's own CPU use.

If the meters run slightly ahead of or behind the sound, adjust the assumed speaker delay with
`--tui-lag MS`. The default is 60 for ALSA or a player and 0 for `--out stdout`. Bluetooth headphones
typically need 150–250.

## Config file

Settings live in `~/.config/ambient-cpu/config.toml` (or `$XDG_CONFIG_HOME/ambient-cpu/`, or
`--config FILE`). Start from [config.example.toml](config.example.toml), which lists every key with
its default:

```toml
volume = -6
mute = ["glitch"]          # or solo = ["water", "blade"] to hear only those

[gain]                     # dB offsets per channel
ticks = -3

[range]                    # what counts as idle / busy, [lo, hi]
ctxt = [8000, 400000]
```

Options on the command line override the file. To re-read it while running, send `SIGHUP`
(`systemctl --user reload ambient-cpu`, `pkill -HUP ambient-cpu`) or pick **Reload config** in the
tray menu. CPU mode, network mode, mute, solo, gains, ranges and volume change at once, without a click, so
you can flip `cpu-mode` between `"water"` and `"fan"` (or `net-mode` between `"hiss"` and `"modem"`, `ctxt-mode` between `"wood"` and `"geiger"`) to compare; the other keys (interface,
rate, output, ...) need a restart, and the log says so. A mistake in the file
is reported with its line number: at start, ambient-cpu exits; on a reload, it keeps the settings
it has. The format is a subset of TOML (no inline tables or dotted keys; SPEC §5 has the details).

## Hearing one channel at a time

Some channels are hard to tell apart in the mix. Each TUI row is a channel with a short name:
`water`, `fan`, `blade`, `cores`, `crackle`, `rx`, `tx`, `ticks`, `ping`, `glitch`, `sweep`, plus
the groups `cpu`, `net` and `events`.

```sh
dist/ambient-cpu --simulate --tui --solo water                # only the water bed
dist/ambient-cpu --simulate --tui --cpu-mode fan --solo fan   # only the fan (pick it as the bed first)
dist/ambient-cpu --simulate --tui --solo net,ping             # rx and tx, plus pings
dist/ambient-cpu --simulate --tui --net-mode hiss --ctxt-mode wood   # the earlier set: data hiss, wooden knocks
dist/ambient-cpu --simulate --tui --mute events               # everything but the event sounds
dist/ambient-cpu --simulate --render blade.wav --solo blade   # one channel to a file
dist/ambient-cpu --gain ticks=-6                              # one channel quieter
```

Muted rows in the TUI turn grey and say `off`. In a running instance, edit `solo`/`mute` in the
config file and reload to switch channels while you listen.

## Options

| Option | Default | Meaning |
|---|---|---|
| `--config FILE`, `--no-config` | `~/.config/ambient-cpu/config.toml` | config file to read (if present), or none |
| `--mute LIST`, `--solo LIST` | | silence these channels, or play only these (comma-separated names or groups, see above) |
| `--gain CH=DB` | | level offset for one channel, e.g. `--gain water=-3`; repeatable |
| `--cpu-mode water\|fan` | `water` | noise bed under the CPU tones; a reload can switch it while running |
| `--net-mode modem\|hiss` | `modem` | rx/tx sound: data hiss or dial-up modem; a reload can switch it while running |
| `--ctxt-mode geiger\|wood` | `geiger` | crackle sound: wooden knocks or Geiger clicks; a reload can switch it while running |
| `--iface IF` | default-route interface | network interface to listen to (otherwise re-detected every 5 s) |
| `--no-net`, `--no-ctxt` | | turn off the network layer / the crackle |
| `--no-netlink` | | read interface counters and link state from procfs/sysfs instead of netlink |
| `--ctxt-lo N`, `--ctxt-hi N` | `3000`, `500000` | context switches/s that map to the sparsest / densest crackle |
| `--volume dB` | `0` | master gain, e.g. `--volume -6` |
| `--out auto\|alsa\|pacat\|aplay\|pw-cat\|stdout` | `auto` | native ALSA, a player program, or raw s16le stereo PCM on stdout; `auto` tries ALSA, then the players |
| `--device NAME` | `default` | ALSA device, e.g. `pipewire`, `pulse`, `hw:1` |
| `--rate Hz`, `--block N` | `48000`, `2048` | sample rate; samples per control step (~43 ms) |
| `--simulate` | | use the scripted scenario instead of real metrics |
| `--render WAV`, `--duration S` | `60` | render to a WAV file instead of playing |
| `--tui`, `--tui-lag MS` | | live channel meters (see above) |
| `--no-tray` | | no tray icon (building with `--no-default-features` leaves it out entirely) |
| `--debug` | | print metrics and ambient-cpu's own CPU use to stderr once a second |

Piping the raw stream to a player of your choice:

```sh
dist/ambient-cpu --out stdout | pacat --format=s16le --rate=48000 --channels=2
```

## Tuning for your machine

- **Crackle too busy or too quiet?** Context-switch rates vary a lot between machines. Run with
  `--debug` and note `ctxt` at idle and under load, then set `[range] ctxt = [lo, hi]` in the config
  file (or `--ctxt-lo` / `--ctxt-hi`) with `lo` near your idle value and `hi` near your busiest value.
  The network ranges (`net-bytes`, `net-packets`) are tunable the same way.
- **One layer too loud?** `[gain]` in the config file, e.g. `water = -4`.
- **Wrong network interface?** The startup message prints the interface in use. Pick another
  with `--iface wlan0`, for example.
- **Too loud or quiet overall?** Use `--volume`, or your system mixer, where the stream shows up
  as "ambient-cpu".

## Caveats

- **Containers:** network metrics come from the network namespace ambient-cpu runs in. Inside a
  container or devcontainer you hear the container's traffic, not the host's. Run it on the host.
- **New connections and retransmits** are counted system-wide, not per interface.
- **Link sweeps** fire for every interface except `lo`, so starting or stopping a Docker
  container (its `veth` interface) or connecting a VPN is audible too. Traffic hiss and ticks
  still follow only the main interface.
- **Power:** an open audio stream keeps the sound card awake, which costs some battery on laptops.
- **Overhead:** about 1.5% of one core on a desktop, the sound server's share included, and ~5 MB
  of memory (SPEC §6).

## Troubleshooting

| Symptom | Fix |
|---|---|
| `cannot open ALSA device 'default'` | no sound card or sound server reachable; try `--device pipewire` or `--device pulse` |
| `no player found` | ALSA failed and no player program exists: install `pulseaudio-utils`, `alsa-utils` or `pipewire-bin`, or use `--render` / `--out stdout` |
| `--tui draws on stderr, which is not a terminal` | don't redirect stderr when using `--tui` |
| `error: .../config.toml:LINE: ...` | fix that line of the config file (`--no-config` starts without it) |
| Network layer silent | check the interface name in the startup message, or whether you're inside a container |
| Crackle constant / absent | tune `--ctxt-lo` / `--ctxt-hi` (see above) |

## Project

- `src/`, `Cargo.toml`: the implementation.
- `Makefile`, `Dockerfile`: the Docker build; `systemd/ambient-cpu.service`: the user unit;
  `config.example.toml`: every config key with its default.
- `SPEC.md`: the design document and source of truth for every mapping and constant, plus
  performance measurements and the roadmap.
- `prototype/ambient-cpu.py`: the original single-file Python prototype, kept as a reference:
  `python3 prototype/ambient-cpu.py`, needs `numpy` and `scipy` (`prototype/requirements.txt`).
  Same sound, options and config file, without ALSA, the tray or netlink (it reads procfs/sysfs and plays
  through a player program).

Not goals: threshold alerting, per-process attribution, eBPF, multi-host monitoring.

## License

MIT. See [LICENSE](LICENSE).
