//! Live per-channel meters on the terminal (stderr), in step with what is heard.
//!
//! Every rendered block leaves a snapshot of its channel levels, queued with the time its
//! audio reaches the speaker; draw() shows the newest snapshot that is due. Each row has
//! the channel's block RMS as a bar and a strip that marks where it sits in the spectrum
//! (log 20 Hz - 20 kHz) and how loud it is there.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Write;

use crate::layers::{Channel, Group};
use crate::sys;

const F_LO: f64 = 20.0;
const F_HI: f64 = 20000.0;
const NCOL: usize = 36;
const BAR: usize = 16;
const DB_LO: f64 = -60.0;
const DB_HI: f64 = -12.0;
const FALL: f64 = 30.0; // dB/s meter release, so short events stay visible for a moment
const SHADE: [char; 4] = ['░', '▒', '▓', '█'];
const EIGHTHS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

fn color(g: Group) -> u8 {
    match g {
        Group::Cpu => 214,
        Group::Ctxt => 177,
        Group::Net => 45,
        Group::Evt => 159,
    }
}

struct Snapshot {
    at: f64,
    rows: Vec<Channel>,
    out_rms: f64,
    out_peak: f64,
}

pub struct Tui {
    title: String,
    queue: VecDeque<Snapshot>,
    disp: HashMap<&'static str, f64>,
    t_draw: f64,
    frame: String,
}

fn col(freq: f64) -> f64 {
    (freq / F_LO).ln() / (F_HI / F_LO).ln() * NCOL as f64
}

fn bar(x: f64, width: usize) -> String {
    let cells = x.clamp(0.0, 1.0) * width as f64;
    let full = cells as usize;
    let mut s: String = "█".repeat(full);
    if full < width {
        s.push(EIGHTHS[((cells - full as f64) * 8.0) as usize]);
    }
    let len = s.chars().count();
    s.extend(std::iter::repeat_n(' ', width.saturating_sub(len)));
    s
}

fn strip(bands: &[(f64, f64, f64)], x: f64, color: u8) -> String {
    let mut w = [0.0f64; NCOL];
    let c = |f: f64| (col(f.max(F_LO)) as isize).clamp(0, NCOL as isize - 1) as usize;
    for &(lo, hi, wt) in bands {
        for slot in &mut w[c(lo)..=c(hi).max(c(lo))] {
            *slot = slot.max(wt);
        }
    }
    let grid: Vec<usize> = [100.0, 1000.0, 10000.0].iter().map(|&f| col(f) as usize).collect();
    let mut out = String::new();
    for (i, &wt) in w.iter().enumerate() {
        let v = x * wt;
        if v > 0.02 {
            let _ = write!(out, "\x1b[38;5;{color}m{}", SHADE[((v * 4.0) as usize).min(3)]);
        } else if wt > 0.0 {
            out.push_str("\x1b[38;5;240m·"); // where the channel would sound, silent now
        } else if grid.contains(&i) {
            out.push_str("\x1b[38;5;236m┊");
        } else {
            out.push(' ');
        }
    }
    out.push_str("\x1b[0m");
    out
}

impl Tui {
    pub fn new(title: String, now: f64) -> Self {
        eprint!("\x1b[?1049h\x1b[?25l\x1b[2J"); // alternate screen, hide cursor
        Tui { title, queue: VecDeque::new(), disp: HashMap::new(), t_draw: now, frame: String::new() }
    }

    pub fn close(&self) {
        eprint!("\x1b[?25h\x1b[?1049l");
    }

    /// Replace the meters with a paused notice; queued snapshots are dropped.
    pub fn show_paused(&mut self) {
        self.queue.clear();
        eprint!("\x1b[H\x1b[1mambient-cpu\x1b[0m  {}\x1b[K\n\n  ⏸  paused (tray menu or SIGUSR1 resumes, Ctrl-C quits)\x1b[K\x1b[J", self.title);
    }

    pub fn push(&mut self, play_at: f64, rows: Vec<Channel>, out_rms: f64, out_peak: f64) {
        self.queue.push_back(Snapshot { at: play_at, rows, out_rms, out_peak });
    }

    pub fn draw(&mut self, now: f64, self_pct: f64) {
        let mut due = None;
        while self.queue.front().is_some_and(|s| s.at <= now) {
            due = self.queue.pop_front();
        }
        let Some(snap) = due else { return };
        let dt = now - self.t_draw;
        self.t_draw = now;
        let cols = sys::term_columns();
        let f = &mut self.frame;
        f.clear();
        f.push_str("\x1b[H");
        let out_db = 20.0 * snap.out_rms.max(1e-9).log10();
        let _ = writeln!(f, "\x1b[1mambient-cpu\x1b[0m  {}   self {self_pct:4.1}% CPU\x1b[K", self.title);
        let _ = write!(f, "{:<16} {out_db:4.0} \x1b[1m{}\x1b[0m  dBFS RMS (−60…0), peak {:5.1} dBFS\x1b[K\n\x1b[K\n",
            "master out", bar((out_db + 60.0) / 60.0, BAR), 20.0 * snap.out_peak.max(1e-9).log10());
        let mut axis = [' '; NCOL];
        for (fr, lab) in [(20.0, "20"), (100.0, "100"), (1000.0, "1k"), (10000.0, "10k")] {
            for (k, ch) in lab.chars().enumerate() {
                if let Some(slot) = axis.get_mut(col(fr) as usize + k) {
                    *slot = ch;
                }
            }
        }
        let axis: String = axis.iter().collect();
        let _ = writeln!(f, "{:<16} {:>4} {:<BAR$} │{axis}│ driven by\x1b[K", "channel", "dB", "level");
        for row in &snap.rows {
            let d = 20.0 * row.level.max(1e-9).log10();
            let prev = self.disp.get(row.label).copied().unwrap_or(-120.0);
            let d = d.max(prev - FALL * dt);
            self.disp.insert(row.label, d);
            let x = (d - DB_LO) / (DB_HI - DB_LO);
            let c = if row.muted { 240 } else { color(row.group) }; // muted: grey row, tail still fades
            let num = if d > DB_LO { format!("{d:4.0}") } else if row.muted { " off".into() } else { "   ·".into() };
            let room = cols.saturating_sub(16 + 1 + 4 + 1 + BAR + 2 + NCOL + 2);
            let info = if row.muted { format!("muted · {}", row.info) } else { row.info.clone() };
            let mut info: String = info.chars().take(room).collect();
            if row.muted {
                info = format!("\x1b[38;5;240m{info}\x1b[0m");
            }
            let _ = writeln!(f, "\x1b[38;5;{c}m{:<16}\x1b[0m {num} \x1b[38;5;{c}m{}\x1b[0m │{}│ {info}\x1b[K",
                row.label, bar(x, BAR), strip(&row.bands, x, c));
        }
        f.push_str("\x1b[K\n\x1b[38;5;244mlevel = block RMS in dBFS (−60…−12) · strip = where each channel sits \
                    in the spectrum, 20 Hz–20 kHz log · Ctrl-C quits\x1b[0m\x1b[K\x1b[J");
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(f.as_bytes());
        let _ = e.flush();
    }
}
