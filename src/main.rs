//! ambient-cpu - ambient sonification of CPU and network activity (Rust port of
//! prototype/ambient-cpu.py; SPEC.md is the source of truth for every mapping and constant).

mod alsa;
mod config;
mod dsp;
mod engine;
mod layers;
mod netlink;
mod source;
mod sys;
#[cfg(feature = "tray")]
mod tray;
mod tui;

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use std::path::PathBuf;

use config::Settings;
use dsp::Rng;
use engine::{Config, Engine};
use source::{LiveSource, Metrics, SimSource};

const USAGE: &str = "\
ambient-cpu - ambient sonification of CPU and network activity

usage: ambient-cpu [options]

  --config FILE               config file (default ~/.config/ambient-cpu/config.toml, if present);
                              options given here override it; SIGHUP or the tray reloads it
  --no-config                 ignore the config file
  --cpu-mode water|fan        noise under the CPU blade and core tones: water (default) or fan
  --net-mode modem|hiss       rx/tx sound: dial-up modem warble (default) or bit-crushed data hiss
  --ctxt-mode geiger|wood     context-switch crackle: Geiger-counter clicks (default) or wooden knocks
  --iface IF                  network interface (default: default-route one, re-checked every 5 s)
  --no-net, --no-ctxt         turn off the network layer / the context-switch crackle
  --no-netlink                read interfaces from /proc/net/dev and /sys carrier files, not netlink
  --no-tray                   no system tray icon (Pause/Resume, Reload config, Exit); SIGUSR1
                              also toggles pause
  --mute LIST, --solo LIST    silence these channels / play only these (comma-separated):
                              water fan blade cores crackle rx tx ticks ping glitch sweep,
                              or the groups cpu, net, events
  --gain CH=DB                level offset in dB for one channel (repeatable)
  --ctxt-lo N, --ctxt-hi N    ctxt/s mapped to the sparsest / densest crackle (3000, 500000)
  --volume dB                 master gain in dB (0)
  --rate Hz, --block N        sample rate (48000), samples per control step (2048)
  --out auto|alsa|pacat|aplay|pw-cat|stdout
                              output: native ALSA, a player program, or raw s16le stereo PCM
                              on stdout (auto: ALSA, then pacat, aplay, pw-cat)
  --device NAME               ALSA device for --out alsa/auto (default)
  --simulate                  use the scripted demo scenario instead of /proc
  --render WAV                render to a WAV file instead of playing
  --duration S                seconds, for --render (60)
  --debug                     print metrics and own CPU use to stderr once a second
  --tui                       live per-channel meters on the terminal (stderr)
  --tui-lag MS                output latency to sync the meters (60 for a player, 0 for stdout)
  -h, --help                  show this help
";

/// Command-line options that are not settings (no config-file equivalent).
struct Cli {
    config: Option<PathBuf>,
    no_config: bool,
    simulate: bool,
    render: Option<String>,
    duration: f64,
    debug: bool,
    tui: bool,
}

fn die(msg: &str) -> ! {
    eprintln!("ambient-cpu: error: {msg}\n\n{USAGE}");
    std::process::exit(2);
}

/// Apply the command line on top of `s` (defaults + config file), so it always wins; returns
/// the command-line-only options. Exits on a bad argument. Pure in argv, so a config reload
/// can run it again.
fn parse_cli(s: &mut Settings) -> Cli {
    let mut a = Cli { config: None, no_config: false, simulate: false, render: None, duration: 60.0, debug: false, tui: false };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut val = |name: &str| inline.clone().or_else(|| it.next()).unwrap_or_else(|| die(&format!("{name} needs a value")));
        fn num<T: std::str::FromStr>(name: &str, v: String) -> T {
            v.parse().unwrap_or_else(|_| die(&format!("{name}: invalid value '{v}'")))
        }
        match flag.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--config" => a.config = Some(PathBuf::from(val("--config"))),
            "--no-config" => a.no_config = true,
            "--cpu-mode" => match config::cpu_mode(&val("--cpu-mode")) {
                Ok(b) => s.bed = b,
                Err(e) => die(&format!("--cpu-mode: {e}")),
            },
            "--net-mode" => match config::net_mode(&val("--net-mode")) {
                Ok(m) => s.net_mode = m,
                Err(e) => die(&format!("--net-mode: {e}")),
            },
            "--ctxt-mode" => match config::ctxt_mode(&val("--ctxt-mode")) {
                Ok(m) => s.ctxt_mode = m,
                Err(e) => die(&format!("--ctxt-mode: {e}")),
            },
            "--iface" => s.iface = Some(val("--iface")),
            "--no-net" => s.net = false,
            "--no-tray" => s.tray = false,
            "--no-netlink" => s.netlink = false,
            "--no-ctxt" => s.ctxt = false,
            "--mute" => s.mute = config::channel_list(&val("--mute")).unwrap_or_else(|e| die(&format!("--mute: {e}"))),
            "--solo" => s.solo = config::channel_list(&val("--solo")).unwrap_or_else(|e| die(&format!("--solo: {e}"))),
            "--gain" => config::gain_arg(&val("--gain"), s).unwrap_or_else(|e| die(&format!("--gain: {e}"))),
            "--ctxt-lo" => s.ranges.ctxt.0 = num("--ctxt-lo", val("--ctxt-lo")),
            "--ctxt-hi" => s.ranges.ctxt.1 = num("--ctxt-hi", val("--ctxt-hi")),
            "--volume" => s.volume = num("--volume", val("--volume")),
            "--rate" => s.rate = num("--rate", val("--rate")),
            "--block" => s.block = num("--block", val("--block")),
            "--out" => {
                s.out = val("--out");
                if !config::OUTS.contains(&s.out.as_str()) {
                    die(&format!("--out: invalid choice '{}'", s.out));
                }
            }
            "--device" => s.device = val("--device"),
            "--simulate" => a.simulate = true,
            "--render" => a.render = Some(val("--render")),
            "--duration" => a.duration = num("--duration", val("--duration")),
            "--debug" => a.debug = true,
            "--tui" => a.tui = true,
            "--tui-lag" => s.tui_lag = Some(num("--tui-lag", val("--tui-lag"))),
            _ => die(&format!("unrecognized argument '{arg}'")),
        }
    }
    if !s.volume.is_finite() {
        die("--volume must be a finite number");
    }
    a
}

/// Where the config file is, and whether it must exist.
struct ConfigFile {
    path: Option<PathBuf>,
    required: bool,
}

impl ConfigFile {
    /// Defaults, then the file, then the command line. Returns the settings and whether a
    /// file was read.
    fn load(&self) -> Result<(Settings, bool), String> {
        let mut s = Settings::default();
        let read = match &self.path {
            Some(p) => config::load_file(p, self.required, &mut s)?,
            None => false,
        };
        parse_cli(&mut s);
        s.validate().map_err(|e| match (&self.path, read) {
            (Some(p), true) => format!("{} (with the command line): {e}", p.display()),
            _ => e,
        })?;
        Ok((s, read))
    }

    /// Re-read the file (SIGHUP, tray). Mix, volume and tui-lag apply now; a bad file is
    /// reported and the running settings stay.
    fn reload(&self, running: &mut Settings, eng: &mut Engine) {
        match self.load() {
            Err(e) => eprintln!("ambient-cpu: config not reloaded: {e}"),
            Ok((new, read)) => {
                let later = running.restart_only_changes(&new);
                running.take_live(new);
                eng.set_mix(running.mix());
                let what = match (&self.path, read) {
                    (Some(p), true) => p.display().to_string(),
                    _ => "no config file, defaults".into(),
                };
                let mix = running.mix_summary().unwrap_or_else(|| "all channels on".into());
                eprintln!("ambient-cpu: reloaded config ({what}): {}; {mix}", running.modes());
                if !later.is_empty() {
                    eprintln!("ambient-cpu: changed {} (apply after a restart)", later.join(", "));
                }
            }
        }
    }
}

fn tui_lag(s: &Settings) -> f64 {
    s.tui_lag.unwrap_or(if s.out == "stdout" { 0.0 } else { 60.0 }) / 1000.0
}

enum Src {
    Live(LiveSource),
    Sim(SimSource),
}

impl Src {
    fn reset(&mut self) {
        if let Src::Live(s) = self {
            s.reset();
        }
    }

    fn poll(&mut self, dt: f64, m: &mut Metrics) {
        match self {
            Src::Live(s) => s.poll(m),
            Src::Sim(s) => s.poll(dt, m),
        }
    }
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

/// Where the PCM goes.
enum Output {
    Alsa(alsa::Alsa),
    Player(Option<ChildStdin>, Child),
    Stdout(io::StdoutLock<'static>),
}

impl Output {
    fn write(&mut self, b: &[u8]) -> io::Result<()> {
        match self {
            Output::Alsa(a) => a.write_all(b),
            Output::Player(stdin, _) => stdin.as_mut().map_or(Ok(()), |s| s.write_all(b)),
            Output::Stdout(o) => o.write_all(b).and_then(|_| o.flush()),
        }
    }

    /// Let what is buffered (a fade-out) play out, then close.
    fn finish(mut self) {
        match &mut self {
            Output::Alsa(a) => a.drain(),
            Output::Player(stdin, child) => {
                drop(stdin.take()); // EOF: the player plays out its buffer and exits
                for _ in 0..20 {
                    if !matches!(child.try_wait(), Ok(None)) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                // still running: Drop kills it
            }
            Output::Stdout(_) => {}
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Output::Player(_, child) = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Native ALSA (preferred), a player's stdin, or stdout.
fn open_output(args: &Settings, sr: u32, block: usize) -> Output {
    if args.out == "stdout" {
        return Output::Stdout(io::stdout().lock());
    }
    if args.out == "auto" || args.out == "alsa" {
        // >= 4 blocks of buffer: ALSA uses four periods, so about one wakeup per block
        let latency_us = (200_000.0f64).max(4.4 * block as f64 / sr as f64 * 1e6) as u32;
        match alsa::Alsa::open(&args.device, sr, latency_us) {
            Ok(a) => {
                eprintln!("ambient-cpu: playing via ALSA device '{}'", args.device);
                return Output::Alsa(a);
            }
            Err(e) if args.out == "alsa" => {
                eprintln!("ambient-cpu: {e}");
                std::process::exit(1);
            }
            Err(e) => eprintln!("ambient-cpu: {e}; trying a player program"),
        }
    }
    let mut child = open_player(sr, &args.out);
    let stdin = child.stdin.take().expect("player stdin");
    Output::Player(Some(stdin), child)
}

fn open_player(sr: u32, kind: &str) -> Child {
    let cmds: [(&str, Vec<String>); 3] = [
        ("pacat", vec!["--format=s16le".into(), format!("--rate={sr}"), "--channels=2".into(), "--latency-msec=150".into(),
                       "--client-name=ambient-cpu".into(), "--stream-name=ambient-cpu".into()]),
        ("aplay", ["-q", "-t", "raw", "-f", "S16_LE", "-r", &sr.to_string(), "-c", "2", "--buffer-time=200000"]
                      .iter().map(|s| s.to_string()).collect()),
        ("pw-cat", ["--playback", "--raw", "--format", "s16", "--rate", &sr.to_string(), "--channels", "2", "--latency", "150ms", "-"]
                       .iter().map(|s| s.to_string()).collect()),
    ];
    for (name, args) in cmds.iter().filter(|(n, _)| kind == "auto" || kind == *n) {
        if !which(name) {
            continue;
        }
        match Command::new(name).args(args).stdin(Stdio::piped()).spawn() {
            Ok(child) => {
                if let Some(stdin) = &child.stdin {
                    sys::set_pipe_size(stdin.as_raw_fd(), 16384);
                }
                eprintln!("ambient-cpu: playing via {name}");
                return child;
            }
            Err(e) => eprintln!("ambient-cpu: could not start {name}: {e}"),
        }
    }
    eprintln!("ambient-cpu: no player found (need pacat, aplay or pw-cat), or use --render");
    std::process::exit(1);
}

fn render_wav(path: &str, sr: u32, blocks: usize, n: usize, eng: &mut Engine, src: &mut Src) -> io::Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    let header = |data: u32| {
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + data).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&2u16.to_le_bytes()); // channels
        h.extend_from_slice(&sr.to_le_bytes());
        h.extend_from_slice(&(sr * 4).to_le_bytes());
        h.extend_from_slice(&4u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data.to_le_bytes());
        h
    };
    w.write_all(&header(0))?;
    let mut m = Metrics::default();
    let mut data = 0u32;
    for _ in 0..blocks {
        if sys::stopped() {
            break;
        }
        src.poll(n as f64 / sr as f64, &mut m);
        eng.render(n, &m);
        w.write_all(eng.bytes())?;
        data += eng.bytes().len() as u32;
    }
    w.seek(SeekFrom::Start(0))?;
    w.write_all(&header(data))?;
    w.flush()
}

fn main() {
    // the command line alone first: it can be wrong, and it says where the config file is
    let cli = parse_cli(&mut Settings::default());
    if cli.no_config && cli.config.is_some() {
        die("--config and --no-config exclude each other");
    }
    let conf = ConfigFile {
        path: if cli.no_config { None } else { cli.config.clone().or_else(config::default_path) },
        required: cli.config.is_some(),
    };
    let (mut cfg, read) = conf.load().unwrap_or_else(|e| {
        eprintln!("ambient-cpu: error: {e}");
        std::process::exit(2);
    });
    if read {
        eprintln!("ambient-cpu: config {}", conf.path.as_ref().unwrap().display());
    }
    match cfg.mix_summary() {
        Some(mix) => eprintln!("ambient-cpu: {}; mix: {mix}", cfg.modes()),
        None => eprintln!("ambient-cpu: {}", cfg.modes()),
    }
    if cli.tui && cli.render.is_some() {
        die("--tui needs realtime output; it cannot be used with --render");
    }
    if cli.tui && !sys::stderr_is_tty() {
        die("--tui draws on stderr, which is not a terminal");
    }
    sys::install_signal_handlers();
    let (sr, n) = (cfg.rate, cfg.block);
    let mut rng = Rng::from_entropy();

    let mut src = if cli.simulate {
        Src::Sim(SimSource::new(rng.fork()))
    } else {
        let s = LiveSource::new(cfg.iface.clone(), cfg.net, cfg.netlink, cli.debug);
        if cfg.net {
            let via = if s.uses_netlink() { "netlink" } else { "procfs" };
            eprintln!("ambient-cpu: network interface = {} (via {via})", s.iface.as_deref().unwrap_or("None"));
        }
        Src::Live(s)
    };
    let ncores = match &src {
        Src::Sim(s) => s.n,
        Src::Live(s) => s.ncores(),
    };
    let layers = Config { ctxt: cfg.ctxt, net: cfg.net };
    let mut eng = Engine::new(sr as f64, &layers, cfg.mix(), ncores, &mut rng);

    if let Some(path) = &cli.render {
        let blocks = (cli.duration * sr as f64 / n as f64) as usize;
        if let Err(e) = render_wav(path, sr, blocks, n, &mut eng, &mut src) {
            eprintln!("ambient-cpu: {path}: {e}");
            std::process::exit(1);
        }
        return;
    }

    let mut out = Some(open_output(&cfg, sr, n));
    #[cfg(feature = "tray")]
    let tray = if cfg.tray { tray::TrayIcon::spawn() } else { None };
    let refresh_tray = || {
        #[cfg(feature = "tray")]
        if let Some(t) = &tray {
            t.refresh();
        }
    };
    let mut lag = tui_lag(&cfg);
    let start = Instant::now();
    let secs = |t: Instant| t.duration_since(start).as_secs_f64();
    let mut tui = cli.tui.then(|| {
        let src_name = match &src {
            Src::Sim(_) => "simulation".to_string(),
            Src::Live(s) => format!("iface {}", s.iface.as_deref().unwrap_or("None")),
        };
        tui::Tui::new(format!("{src_name} · {sr} Hz, block {n}"), 0.0)
    });

    let (mut last_dbg, mut last_cpu, mut self_pct) = (0.0, sys::process_time(), 0.0);
    let (mut t0, mut written) = (0.0f64, 0u64);
    let mut m = Metrics::default();
    let block_dt = n as f64 / sr as f64;
    let mut prof = [0.0f64; 3]; // main-thread seconds in poll / render / write since the last debug line
    let mut threads = cli.debug.then(sys::ThreadCpu::new);
    let mut blocks = 0u32;
    loop {
        if sys::take_reload() {
            conf.reload(&mut cfg, &mut eng);
            lag = tui_lag(&cfg);
        }
        if sys::stopped() || sys::paused() {
            // Fade out over one more block and let it play out, then close the output, so the
            // sound card can suspend while paused.
            if let Some(mut o) = out.take() {
                eng.fade_to(0.0);
                src.poll(block_dt, &mut m);
                eng.render(n, &m);
                let _ = o.write(eng.bytes());
                o.finish();
            }
            if sys::stopped() {
                break;
            }
            refresh_tray();
            if let Some(t) = &mut tui {
                t.show_paused();
            }
            eprintln!("ambient-cpu: paused");
            while sys::paused() && !sys::stopped() {
                std::thread::park_timeout(Duration::from_millis(500)); // woken by the tray at once
                if sys::take_reload() {
                    conf.reload(&mut cfg, &mut eng);
                    lag = tui_lag(&cfg);
                }
            }
            if sys::stopped() {
                break;
            }
            // Resume: fresh counters (the pause must not sound like one burst), reopen, fade in.
            src.reset();
            out = Some(open_output(&cfg, sr, n));
            eng.set_fade(0.0);
            eng.fade_to(1.0);
            (t0, written) = (secs(Instant::now()), 0);
            refresh_tray();
            continue;
        }
        let clock = || if cli.debug { sys::thread_time() } else { 0.0 };
        let ta = clock();
        src.poll(block_dt, &mut m);
        let tb = clock();
        eng.render(n, &m);
        let tc = clock();
        if let Some(t) = &mut tui {
            // this block starts sounding once everything written before it has played
            t.push(t0 + written as f64 / sr as f64 + lag, eng.channels(), eng.out_rms, eng.out_peak);
        }
        if out.as_mut().is_some_and(|o| o.write(eng.bytes()).is_err()) {
            out = None; // player gone, stdout closed, or audio device error
            break;
        }
        let td = clock();
        for (p, d) in prof.iter_mut().zip([tb - ta, tc - tb, td - tc]) {
            *p += d;
        }
        blocks += 1;
        written += n as u64;
        // Pace to real time in case the sink doesn't push back (stdout, big player buffers):
        // never run more than ~200 ms ahead of what is actually being heard.
        let ahead = written as f64 / sr as f64 - (secs(Instant::now()) - t0);
        if ahead < 0.0 {
            t0 -= ahead; // fell behind (stall/underrun): playback resumes from here
        }
        if ahead > 0.2 {
            std::thread::sleep(Duration::from_secs_f64(ahead - 0.2));
        }
        let now = secs(Instant::now());
        let tick = now - last_dbg >= 1.0;
        if tick {
            let cpu_now = sys::process_time();
            self_pct = (cpu_now - last_cpu) / (now - last_dbg) * 100.0;
            last_dbg = now;
            last_cpu = cpu_now;
        }
        let reset = tick;
        if let Some(t) = &mut tui {
            t.draw(now, self_pct);
        } else if cli.debug && tick {
            let us = |t: f64| t / blocks.max(1) as f64 * 1e6;
            let sources = match &mut src {
                Src::Live(s) => s.take_profile().map(|p| {
                    let names = ["stat", "route", "links", "counters", "snmp"];
                    let parts: Vec<String> = names.iter().zip(p).map(|(n, t)| format!("{n} {:.0}", us(t))).collect();
                    format!(" ({})", parts.join(", "))
                }),
                Src::Sim(_) => None,
            }
            .unwrap_or_default();
            let per_thread: Vec<String> = threads.as_mut().map_or(Vec::new(), |t| t.sample())
                .into_iter().filter(|(_, p)| *p >= 0.01).map(|(n, p)| format!("{n} {p:.2}%")).collect();
            eprintln!(
                "[self {self_pct:4.2}% = {}; main thread per block: poll {:4.0} µs{}, render {:4.0} µs, write {:3.0} µs]  \
                 cpu {:5.1}%  ctxt {:8.0}/s  rx {:9.1} kB/s  tx {:9.1} kB/s  conns {}  retrans {}  [{}]",
                per_thread.join(", "), us(prof[0]), sources, us(prof[1]), us(prof[2]),
                m.cpu * 100.0, m.ctxt, m.rx_bps / 1e3, m.tx_bps / 1e3, m.conns, m.retrans, m.iface.as_deref().unwrap_or("None")
            );
        }
        if reset {
            prof = [0.0; 3];
            blocks = 0;
        }
    }
    if let Some(t) = &tui {
        t.close();
    }
    drop(out); // only left after an error: close without waiting
    #[cfg(feature = "tray")]
    if let Some(t) = tray {
        t.shutdown();
    }
}
