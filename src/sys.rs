//! The handful of libc calls we need, declared directly (std already links libc).

use std::os::raw::{c_int, c_long, c_ulong};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

#[repr(C)]
struct Timespec {
    tv_sec: c_long,
    tv_nsec: c_long,
}

#[repr(C)]
struct Winsize {
    row: u16,
    col: u16,
    xpixel: u16,
    ypixel: u16,
}

extern "C" {
    fn clock_gettime(clk: c_int, ts: *mut Timespec) -> c_int;
    fn isatty(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
}

const CLOCK_PROCESS_CPUTIME_ID: c_int = 2;
const CLOCK_THREAD_CPUTIME_ID: c_int = 3;
const TIOCGWINSZ: c_ulong = 0x5413;
const F_SETPIPE_SZ: c_int = 1031;
const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;
const SIGUSR1: c_int = 10;

/// CPU time used by this process, seconds.
pub fn process_time() -> f64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
}

/// CPU time used by the calling thread, seconds.
pub fn thread_time() -> f64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
}

/// Per-thread CPU use of this process (for --debug), from /proc/self/task/*/schedstat (ns).
/// Audio plugins (e.g. PipeWire's ALSA plugin) run their own threads inside the process.
pub struct ThreadCpu {
    prev: std::collections::HashMap<String, u64>, // "tid name" -> ns on CPU
    t: std::time::Instant,
}

impl ThreadCpu {
    pub fn new() -> Self {
        let mut s = ThreadCpu { prev: Default::default(), t: std::time::Instant::now() };
        s.prev = Self::read();
        s
    }

    fn read() -> std::collections::HashMap<String, u64> {
        let me = std::process::id().to_string();
        let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return Default::default() };
        dir.filter_map(|e| {
            let tid = e.ok()?.file_name().into_string().ok()?;
            let ns = std::fs::read_to_string(format!("/proc/self/task/{tid}/schedstat")).ok()?;
            let ns: u64 = ns.split_whitespace().next()?.parse().ok()?;
            let name = if tid == me { "main".to_string() } else {
                std::fs::read_to_string(format!("/proc/self/task/{tid}/comm")).ok()?.trim().to_string()
            };
            Some((format!("{tid} {name}"), ns))
        })
        .collect()
    }

    /// % of one core per thread name since the last call, busiest first.
    pub fn sample(&mut self) -> Vec<(String, f64)> {
        let cur = Self::read();
        let dt = self.t.elapsed().as_secs_f64().max(1e-3);
        self.t = std::time::Instant::now();
        let mut by_name: Vec<(String, f64)> = Vec::new();
        for (key, ns) in &cur {
            let d = ns.saturating_sub(self.prev.get(key).copied().unwrap_or(*ns)) as f64 * 1e-9 / dt * 100.0;
            let name = key.split_once(' ').map_or(key.as_str(), |(_, n)| n);
            match by_name.iter_mut().find(|(n, _)| n == name) {
                Some(e) => e.1 += d,
                None => by_name.push((name.to_string(), d)),
            }
        }
        self.prev = cur;
        by_name.sort_by(|a, b| b.1.total_cmp(&a.1));
        by_name
    }
}

pub fn stderr_is_tty() -> bool {
    unsafe { isatty(2) == 1 }
}

pub fn term_columns() -> usize {
    let mut ws = Winsize { row: 0, col: 0, xpixel: 0, ypixel: 0 };
    let ok = unsafe { ioctl(2, TIOCGWINSZ, &mut ws as *mut Winsize) } == 0;
    if ok && ws.col > 0 { ws.col as usize } else { 100 }
}

/// Shrink a pipe's buffer: tighter coupling between metrics and what you hear.
pub fn set_pipe_size(fd: c_int, bytes: c_int) {
    unsafe { fcntl(fd, F_SETPIPE_SZ, bytes) };
}

// --------------------------------------------------------------------------- run control
// Shared by signal handlers, the tray thread and the main loop. Signal handlers only touch
// atomics; the main loop polls them at least every block, or every 0.5 s while paused.

static STOP: AtomicBool = AtomicBool::new(false);
static PAUSED: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
static MAIN: OnceLock<std::thread::Thread> = OnceLock::new();

extern "C" fn on_stop(_: c_int) {
    STOP.store(true, Ordering::Relaxed);
}

extern "C" fn on_toggle(_: c_int) {
    PAUSED.fetch_xor(true, Ordering::Relaxed);
}

extern "C" fn on_reload(_: c_int) {
    RELOAD.store(true, Ordering::Relaxed);
}

/// Ctrl-C / SIGTERM stop (the main loop fades out, restores the terminal and finishes files);
/// SIGUSR1 toggles pause; SIGHUP reloads the config file.
pub fn install_signal_handlers() {
    let _ = MAIN.set(std::thread::current());
    unsafe {
        signal(SIGINT, on_stop as extern "C" fn(c_int) as usize);
        signal(SIGTERM, on_stop as extern "C" fn(c_int) as usize);
        signal(SIGUSR1, on_toggle as extern "C" fn(c_int) as usize);
        signal(SIGHUP, on_reload as extern "C" fn(c_int) as usize);
    }
}

#[cfg_attr(not(feature = "tray"), allow(dead_code))] // used by the tray
fn wake_main() {
    if let Some(t) = MAIN.get() {
        t.unpark();
    }
}

pub fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}

#[cfg_attr(not(feature = "tray"), allow(dead_code))] // used by the tray
pub fn request_stop() {
    STOP.store(true, Ordering::Relaxed);
    wake_main();
}

pub fn paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

#[cfg_attr(not(feature = "tray"), allow(dead_code))] // used by the tray
pub fn toggle_pause() {
    PAUSED.fetch_xor(true, Ordering::Relaxed);
    wake_main();
}

/// True once per reload request (SIGHUP or the tray), then cleared.
pub fn take_reload() -> bool {
    RELOAD.swap(false, Ordering::Relaxed)
}

#[cfg_attr(not(feature = "tray"), allow(dead_code))] // used by the tray
pub fn request_reload() {
    RELOAD.store(true, Ordering::Relaxed);
    wake_main();
}
