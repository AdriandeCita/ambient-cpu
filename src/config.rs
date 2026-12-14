//! Settings: defaults, then the config file, then the command line (SPEC §5, "Config file").
//!
//! The file is a subset of TOML, parsed here by hand to keep the build dependency-free: top-level
//! `key = value` lines and `[table]` sections; bare keys; values are basic ("...") or literal
//! ('...') single-line strings, integers, floats, booleans and arrays (which may span lines);
//! `#` comments. Anything else (inline tables, dotted or quoted keys, multi-line strings, dates,
//! arrays of tables) is rejected. The first error, in the syntax or against the schema below, is
//! reported with its line and nothing is applied.

use std::path::{Path, PathBuf};

use crate::layers::{Bed, Ch, CtxtMode, Mix, NetMode, Ranges, NCH};

// --------------------------------------------------------------------------- settings

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub bed: Bed, // cpu-mode
    pub net_mode: NetMode,
    pub ctxt_mode: CtxtMode,
    pub iface: Option<String>,
    pub net: bool,
    pub ctxt: bool,
    pub netlink: bool,
    pub tray: bool,
    pub volume: f64,
    pub rate: u32,
    pub block: usize,
    pub out: String,
    pub device: String,
    pub tui_lag: Option<f64>, // ms
    pub mute: Vec<String>,    // channel or group names, as written
    pub solo: Vec<String>,
    pub gain: [f64; NCH], // dB offsets per `Ch`
    pub ranges: Ranges,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            bed: Bed::Water,
            net_mode: NetMode::Modem,
            ctxt_mode: CtxtMode::Geiger,
            iface: None,
            net: true,
            ctxt: true,
            netlink: true,
            tray: true,
            volume: 0.0,
            rate: 48000,
            block: 2048,
            out: "auto".into(),
            device: "default".into(),
            tui_lag: None,
            mute: Vec::new(),
            solo: Vec::new(),
            gain: [0.0; NCH],
            ranges: Ranges::default(),
        }
    }
}

/// `cpu-mode` value, for the config file and `--cpu-mode`.
pub fn cpu_mode(v: &str) -> Result<Bed, String> {
    match v {
        "water" => Ok(Bed::Water),
        "fan" => Ok(Bed::Fan),
        "stream" | "machine" => Err(format!(
            "expected \"water\" or \"fan\", got \"{v}\" (the core tones now always play; \"stream\" became \"water\", \"machine\" became \"fan\")"
        )),
        _ => Err(format!("expected \"water\" or \"fan\", got \"{v}\"")),
    }
}

/// `net-mode` value, for the config file and `--net-mode`.
pub fn net_mode(v: &str) -> Result<NetMode, String> {
    match v {
        "hiss" => Ok(NetMode::Hiss),
        "modem" => Ok(NetMode::Modem),
        _ => Err(format!("expected \"hiss\" or \"modem\", got \"{v}\"")),
    }
}

/// `ctxt-mode` value, for the config file and `--ctxt-mode`.
pub fn ctxt_mode(v: &str) -> Result<CtxtMode, String> {
    match v {
        "wood" => Ok(CtxtMode::Wood),
        "geiger" => Ok(CtxtMode::Geiger),
        _ => Err(format!("expected \"wood\" or \"geiger\", got \"{v}\"")),
    }
}

pub const OUTS: [&str; 6] = ["auto", "alsa", "pacat", "aplay", "pw-cat", "stdout"];

/// Command-line options that have no place in the config file.
const CLI_ONLY: [&str; 9] = ["config", "no-config", "simulate", "render", "duration", "debug", "tui", "help", "h"];

impl Settings {
    /// Channel gains (mute, solo and dB offsets), cpu-mode, net-mode, ctxt-mode, ranges and volume, as the engine uses them.
    pub fn mix(&self) -> Mix {
        let names = |v: &[String]| -> Vec<Ch> { v.iter().flat_map(|s| Ch::expand(s).unwrap_or_default()).collect() };
        let (muted, solo) = (names(&self.mute), names(&self.solo));
        let mut gain = [0.0; NCH];
        for c in Ch::ALL {
            let on = !muted.contains(&c) && (solo.is_empty() || solo.contains(&c));
            gain[c as usize] = if on { 10f64.powf(self.gain[c as usize] / 20.0) } else { 0.0 };
        }
        Mix { gain, volume_db: self.volume, ranges: self.ranges, bed: self.bed, net_mode: self.net_mode, ctxt_mode: self.ctxt_mode }
    }

    /// Checks across keys, once the file and the command line are both applied.
    pub fn validate(&self) -> Result<(), String> {
        if self.rate < 8000 {
            return Err("rate must be >= 8000".into());
        }
        if self.block == 0 {
            return Err("block must be > 0".into());
        }
        let r = &self.ranges;
        for (name, (lo, hi)) in [("ctxt", r.ctxt), ("net-bytes", r.net_bytes), ("net-packets", r.net_packets), ("retrans", r.retrans)] {
            if !(lo > 0.0 && hi > lo && hi.is_finite()) {
                return Err(format!("range {name}: need 0 < lo < hi, got [{lo}, {hi}]"));
            }
        }
        Ok(())
    }

    /// Settings that only take effect at start (the rest is the `Mix` plus `tui_lag`).
    pub fn restart_only_changes(&self, new: &Settings) -> Vec<&'static str> {
        let mut v = Vec::new();
        let mut chk = |name, changed: bool| {
            if changed {
                v.push(name)
            }
        };
        chk("iface", self.iface != new.iface);
        chk("net", self.net != new.net);
        chk("ctxt", self.ctxt != new.ctxt);
        chk("netlink", self.netlink != new.netlink);
        chk("tray", self.tray != new.tray);
        chk("rate", self.rate != new.rate);
        chk("block", self.block != new.block);
        chk("out", self.out != new.out);
        chk("device", self.device != new.device);
        v
    }

    /// Take over what a reload can change while running; the rest stays as started.
    pub fn take_live(&mut self, new: Settings) {
        self.bed = new.bed;
        self.net_mode = new.net_mode;
        self.ctxt_mode = new.ctxt_mode;
        self.volume = new.volume;
        self.tui_lag = new.tui_lag;
        self.mute = new.mute;
        self.solo = new.solo;
        self.gain = new.gain;
        self.ranges = new.ranges;
    }

    /// "cpu-mode water; net-mode hiss; ctxt-mode wood", for the log.
    pub fn modes(&self) -> String {
        format!("cpu-mode {}; net-mode {}; ctxt-mode {}", self.bed.name(), self.net_mode.name(), self.ctxt_mode.name())
    }

    /// Short summary of what is not at its default sound, for the log ("solo fan; gain tx -6 dB").
    pub fn mix_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.volume != 0.0 {
            parts.push(format!("volume {:+} dB", self.volume));
        }
        if !self.solo.is_empty() {
            parts.push(format!("solo {}", self.solo.join(",")));
        }
        if !self.mute.is_empty() {
            parts.push(format!("mute {}", self.mute.join(",")));
        }
        let gains: Vec<String> =
            Ch::ALL.iter().filter(|c| self.gain[**c as usize] != 0.0).map(|c| format!("{} {:+} dB", c.name(), self.gain[*c as usize])).collect();
        if !gains.is_empty() {
            parts.push(format!("gain {}", gains.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

/// Parse a comma-separated channel list (`--mute`, `--solo`); empty clears it.
pub fn channel_list(v: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    for n in &names {
        check_channel(n, true)?;
    }
    Ok(names)
}

/// `CH=DB` for `--gain`.
pub fn gain_arg(v: &str, s: &mut Settings) -> Result<(), String> {
    let (ch, val) = v.split_once('=').ok_or_else(|| format!("expected CHANNEL=DB, got '{v}'"))?;
    let c = check_channel(ch.trim(), false)?;
    let db: f64 = val.trim().parse().map_err(|_| format!("invalid dB value '{}'", val.trim()))?;
    if !db.is_finite() {
        return Err(format!("invalid dB value '{}'", val.trim()));
    }
    s.gain[c.unwrap() as usize] = db;
    Ok(())
}

fn check_channel(name: &str, groups: bool) -> Result<Option<Ch>, String> {
    if let Some(c) = Ch::from_name(name) {
        return Ok(Some(c));
    }
    if groups && Ch::expand(name).is_some() {
        return Ok(None);
    }
    let all: Vec<&str> = Ch::ALL.iter().map(|c| c.name()).collect();
    let g = if groups { "; groups: cpu, net, events" } else { "" };
    Err(format!("unknown channel '{name}' (channels: {}{g})", all.join(", ")))
}

// --------------------------------------------------------------------------- file location

/// `$XDG_CONFIG_HOME/ambient-cpu/config.toml`, else `~/.config/ambient-cpu/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("ambient-cpu").join("config.toml"))
}

/// Read `path` into `s`. A missing file is an error only if `required` (given with --config).
/// Returns whether a file was read.
pub fn load_file(path: &Path, required: bool, s: &mut Settings) -> Result<bool, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    apply_text(&text, s).map_err(|e| format!("{}:{e}", path.display()))?;
    Ok(true)
}

/// Apply a config text to `s`; errors are "LINE: message".
pub fn apply_text(text: &str, s: &mut Settings) -> Result<(), String> {
    let mut table = String::new();
    for item in parse(text).map_err(|(line, msg)| format!("{line}: {msg}"))? {
        match item {
            Item::Table(name, line) => {
                if name != "gain" && name != "range" {
                    return Err(format!("{line}: unknown table [{name}] (tables: [gain], [range])"));
                }
                table = name;
            }
            Item::Key(key, value, line) => {
                let at = if table.is_empty() { key.clone() } else { format!("[{table}] {key}") };
                apply_key(s, &table, &key, &value).map_err(|msg| format!("{line}: {at}: {msg}"))?;
            }
        }
    }
    Ok(())
}

fn apply_key(s: &mut Settings, table: &str, key: &str, v: &Value) -> Result<(), String> {
    match table {
        "gain" => {
            let c = check_channel(key, false).map_err(|e| e.replace("unknown channel", "not a channel"))?;
            s.gain[c.unwrap() as usize] = v.finite()?;
            return Ok(());
        }
        "range" => {
            let r = match key {
                "ctxt" => &mut s.ranges.ctxt,
                "net-bytes" => &mut s.ranges.net_bytes,
                "net-packets" => &mut s.ranges.net_packets,
                "retrans" => &mut s.ranges.retrans,
                _ => return Err("unknown range (ranges: ctxt, net-bytes, net-packets, retrans)".into()),
            };
            let Value::Array(a) = v else { return Err(format!("expected [lo, hi], got {}", v.kind())) };
            if a.len() != 2 {
                return Err(format!("expected [lo, hi], got {} values", a.len()));
            }
            let (lo, hi) = (a[0].finite()?, a[1].finite()?);
            if !(lo > 0.0 && hi > lo) {
                return Err(format!("need 0 < lo < hi, got [{lo}, {hi}]"));
            }
            *r = (lo, hi);
            return Ok(());
        }
        _ => {}
    }
    match key {
        "cpu-mode" => {
            s.bed = cpu_mode(v.str()?)?
        }
        "net-mode" => s.net_mode = net_mode(v.str()?)?,
        "ctxt-mode" => s.ctxt_mode = ctxt_mode(v.str()?)?,
        "iface" => {
            let i = v.str()?;
            if i.is_empty() {
                return Err("must not be empty".into());
            }
            s.iface = Some(i.to_string());
        }
        "net" => s.net = v.bool()?,
        "ctxt" => s.ctxt = v.bool()?,
        "netlink" => s.netlink = v.bool()?,
        "tray" => s.tray = v.bool()?,
        "volume" => s.volume = v.finite()?,
        "rate" => s.rate = u32::try_from(v.int()?).map_err(|_| "out of range")?,
        "block" => s.block = usize::try_from(v.int()?).map_err(|_| "out of range")?,
        "out" => {
            let o = v.str()?;
            if !OUTS.contains(&o) {
                return Err(format!("expected one of {}, got \"{o}\"", OUTS.join(", ")));
            }
            s.out = o.to_string();
        }
        "device" => s.device = v.str()?.to_string(),
        "tui-lag" => {
            let x = v.finite()?;
            if x < 0.0 {
                return Err("must be >= 0".into());
            }
            s.tui_lag = Some(x);
        }
        "mute" | "solo" => {
            let Value::Array(a) = v else { return Err(format!("expected an array of channel names, got {}", v.kind())) };
            let mut names = Vec::new();
            for x in a {
                let n = x.str()?;
                check_channel(n, true)?;
                names.push(n.to_string());
            }
            if key == "mute" { s.mute = names } else { s.solo = names }
        }
        "ctxt-lo" | "ctxt-hi" | "no-net" | "no-ctxt" | "no-netlink" | "no-tray" => {
            let hint = match key {
                "ctxt-lo" | "ctxt-hi" => "use [range] ctxt = [lo, hi]",
                _ => "use net / ctxt / netlink / tray = false",
            };
            return Err(format!("not a config key; {hint}"));
        }
        k if CLI_ONLY.contains(&k) => return Err("command-line only, not a config key".into()),
        _ => return Err("unknown key".into()),
    }
    Ok(())
}

// --------------------------------------------------------------------------- TOML subset

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Array(Vec<Value>),
}

impl Value {
    fn kind(&self) -> &'static str {
        match self {
            Value::Str(_) => "a string",
            Value::Int(_) => "an integer",
            Value::Float(_) => "a float",
            Value::Bool(_) => "a boolean",
            Value::Array(_) => "an array",
        }
    }

    fn str(&self) -> Result<&str, String> {
        if let Value::Str(s) = self { Ok(s) } else { Err(format!("expected a string, got {}", self.kind())) }
    }

    fn bool(&self) -> Result<bool, String> {
        if let Value::Bool(b) = self { Ok(*b) } else { Err(format!("expected true or false, got {}", self.kind())) }
    }

    fn int(&self) -> Result<i64, String> {
        if let Value::Int(i) = self { Ok(*i) } else { Err(format!("expected an integer, got {}", self.kind())) }
    }

    fn finite(&self) -> Result<f64, String> {
        let x = match self {
            Value::Int(i) => *i as f64,
            Value::Float(f) => *f,
            _ => return Err(format!("expected a number, got {}", self.kind())),
        };
        if x.is_finite() { Ok(x) } else { Err("must be a finite number".into()) }
    }
}

#[derive(Debug, PartialEq)]
pub enum Item {
    Table(String, usize),
    Key(String, Value, usize),
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    line: usize,
}

type PResult<T> = Result<T, (usize, String)>;

fn is_bare(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn at(&self, lit: &str) -> bool {
        self.s[self.i..].starts_with(lit.as_bytes())
    }

    fn err<T>(&self, msg: impl Into<String>) -> PResult<T> {
        Err((self.line, msg.into()))
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while !matches!(self.peek(), None | Some(b'\n')) {
                self.i += 1;
            }
        }
    }

    /// Whitespace, comments and newlines (between items, and inside arrays).
    fn skip_blank(&mut self) {
        loop {
            self.skip_ws();
            self.skip_comment();
            match self.peek() {
                Some(b'\n') => {
                    self.i += 1;
                    self.line += 1;
                }
                Some(b'\r') if self.s.get(self.i + 1) == Some(&b'\n') => self.i += 1,
                _ => return,
            }
        }
    }

    /// After a key/value or table header: only whitespace and a comment until the newline.
    fn end_of_line(&mut self) -> PResult<()> {
        self.skip_ws();
        self.skip_comment();
        match self.peek() {
            None | Some(b'\n') => Ok(()),
            Some(b'\r') if self.s.get(self.i + 1) == Some(&b'\n') => Ok(()),
            Some(c) => self.err(format!("unexpected '{}' after the value (one key = value per line)", c as char)),
        }
    }

    fn bare_key(&mut self, what: &str) -> PResult<String> {
        let start = self.i;
        while self.peek().is_some_and(is_bare) {
            self.i += 1;
        }
        if self.i == start {
            return match self.peek() {
                Some(b'"' | b'\'') => self.err(format!("quoted {what}s are not supported")),
                Some(c) => self.err(format!("expected a {what}, got '{}'", c as char)),
                None => self.err(format!("expected a {what}")),
            };
        }
        let k = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
        self.skip_ws();
        if self.peek() == Some(b'.') {
            return self.err(format!("dotted {what}s are not supported"));
        }
        Ok(k)
    }

    fn value(&mut self) -> PResult<Value> {
        match self.peek() {
            None | Some(b'\n' | b'\r' | b'#') => self.err("missing value"),
            Some(b'"') => {
                if self.at("\"\"\"") {
                    return self.err("multi-line strings are not supported");
                }
                self.i += 1;
                let mut out = Vec::new();
                loop {
                    match self.peek() {
                        None | Some(b'\n') => return self.err("unterminated string"),
                        Some(b'"') => {
                            self.i += 1;
                            break;
                        }
                        Some(b'\\') => {
                            self.i += 1;
                            let c = self.peek().map(|c| c as char);
                            self.i += 1;
                            let ch = match c {
                                Some('"') => '"',
                                Some('\\') => '\\',
                                Some('n') => '\n',
                                Some('t') => '\t',
                                Some('r') => '\r',
                                Some('b') => '\u{8}',
                                Some('f') => '\u{c}',
                                Some(u @ ('u' | 'U')) => {
                                    let len = if u == 'u' { 4 } else { 8 };
                                    let hex = self.s.get(self.i..self.i + len).and_then(|h| std::str::from_utf8(h).ok());
                                    let ch = hex.and_then(|h| u32::from_str_radix(h, 16).ok()).and_then(char::from_u32);
                                    let Some(ch) = ch else { return self.err("invalid \\u escape") };
                                    self.i += len;
                                    ch
                                }
                                _ => return self.err("invalid escape in string"),
                            };
                            let mut b = [0; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                        }
                        Some(c) => {
                            out.push(c);
                            self.i += 1;
                        }
                    }
                }
                String::from_utf8(out).map(Value::Str).or_else(|_| self.err("string is not valid UTF-8"))
            }
            Some(b'\'') => {
                if self.at("'''") {
                    return self.err("multi-line strings are not supported");
                }
                self.i += 1;
                let start = self.i;
                while !matches!(self.peek(), None | Some(b'\n' | b'\'')) {
                    self.i += 1;
                }
                if self.peek() != Some(b'\'') {
                    return self.err("unterminated string");
                }
                let v = String::from_utf8(self.s[start..self.i].to_vec());
                self.i += 1;
                v.map(Value::Str).or_else(|_| self.err("string is not valid UTF-8"))
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_blank();
                    if self.peek() == Some(b']') {
                        self.i += 1;
                        return Ok(Value::Array(items));
                    }
                    if self.peek().is_none() {
                        return self.err("unterminated array");
                    }
                    items.push(self.value()?);
                    self.skip_blank();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {}
                        None => return self.err("unterminated array"),
                        Some(c) => return self.err(format!("expected ',' or ']' in array, got '{}'", c as char)),
                    }
                }
            }
            Some(b'{') => self.err("inline tables are not supported"),
            Some(_) => {
                let start = self.i;
                while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.' | b'_' | b':')) {
                    self.i += 1;
                }
                let word = std::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
                match word {
                    "true" => return Ok(Value::Bool(true)),
                    "false" => return Ok(Value::Bool(false)),
                    "" => return self.err(format!("invalid value starting with '{}'", self.s[start] as char)),
                    _ => {}
                }
                number(word).ok_or(()).or_else(|_| self.err(format!("invalid value '{word}' (strings need quotes)")))
            }
        }
    }
}

/// A TOML integer or float: optional sign, `_` only between digits, no leading zeros;
/// `inf` / `nan` are accepted here and rejected by the schema.
fn number(w: &str) -> Option<Value> {
    let body = w.strip_prefix(['+', '-']).unwrap_or(w);
    if matches!(body, "inf" | "nan") {
        return w.replace("inf", "Infinity").replace("nan", "NaN").parse().ok().map(Value::Float);
    }
    let b = body.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() || !b[b.len() - 1].is_ascii_digit() {
        return None;
    }
    for (k, &c) in b.iter().enumerate() {
        let ok = c.is_ascii_digit()
            || (c == b'_' && b[k - 1].is_ascii_digit() && b[k + 1].is_ascii_digit())
            || (c == b'.' && b[k - 1].is_ascii_digit() && b[k + 1].is_ascii_digit())
            || (matches!(c, b'e' | b'E') && b[k - 1].is_ascii_digit())
            || (matches!(c, b'+' | b'-') && matches!(b[k - 1], b'e' | b'E'));
        if !ok {
            return None;
        }
    }
    let int_part: &[u8] = b.split(|c| matches!(c, b'.' | b'e' | b'E')).next().unwrap_or(b);
    if int_part.len() > 1 && int_part[0] == b'0' {
        return None; // leading zeros
    }
    let clean = w.replace('_', "");
    if body.contains(['.', 'e', 'E']) {
        clean.parse().ok().map(Value::Float)
    } else {
        clean.parse().ok().map(Value::Int)
    }
}

/// Parse the TOML subset; stops at the first error, (line, message).
pub fn parse(text: &str) -> PResult<Vec<Item>> {
    let mut p = Parser { s: text.as_bytes(), i: 0, line: 1 };
    let mut items = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new(); // (table, key)
    let mut tables: Vec<String> = Vec::new();
    let mut table = String::new();
    loop {
        p.skip_blank();
        let Some(c) = p.peek() else { break };
        let line = p.line;
        if c == b'[' {
            if p.at("[[") {
                return p.err("arrays of tables are not supported");
            }
            p.i += 1;
            p.skip_ws();
            let name = p.bare_key("table name")?;
            if p.peek() != Some(b']') {
                return p.err("expected ']' after the table name");
            }
            p.i += 1;
            p.end_of_line()?;
            if tables.contains(&name) {
                return p.err(format!("table [{name}] defined twice"));
            }
            tables.push(name.clone());
            table = name.clone();
            items.push(Item::Table(name, line));
        } else {
            let key = p.bare_key("key")?;
            if p.peek() != Some(b'=') {
                return p.err(format!("expected '=' after '{key}'"));
            }
            p.i += 1;
            p.skip_ws();
            let v = p.value()?;
            p.end_of_line()?;
            if seen.iter().any(|(t, k)| *t == table && *k == key) {
                return Err((line, format!("'{key}' defined twice")));
            }
            seen.push((table.clone(), key.clone()));
            items.push(Item::Key(key, v, line));
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(text: &str) -> String {
        apply_text(text, &mut Settings::default()).unwrap_err()
    }

    #[test]
    fn parses_the_subset() {
        let text = "# comment\nvolume = -6.5 # trailing\nrate = 44_100\ncpu-mode = \"fan\"\nnet-mode = \"hiss\"\nctxt-mode = \"wood\"\niface = 'wl\\an0'\n\
                    net = false\nmute = [\n  \"glitch\", # one\n  \"events\",\n]\n\n[gain]\nfan = -3\ntx = 2.5e0\n\
                    [range]\nctxt = [1e3, 2e5]\n";
        let mut s = Settings::default();
        apply_text(text, &mut s).unwrap();
        assert_eq!(s.volume, -6.5);
        assert_eq!(s.rate, 44100);
        assert!(s.bed == Bed::Fan && s.net_mode == NetMode::Hiss && s.ctxt_mode == CtxtMode::Wood && !s.net);
        assert_eq!(s.iface.as_deref(), Some("wl\\an0"));
        assert_eq!(s.mute, ["glitch", "events"]);
        assert_eq!(s.gain[Ch::Fan as usize], -3.0);
        assert_eq!(s.gain[Ch::Tx as usize], 2.5);
        assert_eq!(s.ranges.ctxt, (1e3, 2e5));
        assert_eq!(parse("a = \"x\\u00e9\\\"\"").unwrap(), vec![Item::Key("a".into(), Value::Str("xé\"".into()), 1)]);
        assert_eq!(parse("a = []\r\nb = -0.5\r\n").unwrap().len(), 2);
    }

    #[test]
    fn first_error_with_line() {
        assert_eq!(err("volume = 1\nvolume = 2\n"), "2: 'volume' defined twice");
        assert_eq!(err("\n\nrate = 4.8e4\n"), "3: rate: expected an integer, got a float");
        assert_eq!(err("volum = 1"), "1: volum: unknown key");
        assert_eq!(err("mute = [\"fan\", \"fans\"]"),
            "1: mute: unknown channel 'fans' (channels: water, fan, blade, cores, crackle, rx, tx, ticks, ping, glitch, sweep; groups: cpu, net, events)");
        assert_eq!(err("[gain]\ncpu = 1"), "2: [gain] cpu: not a channel 'cpu' (channels: water, fan, blade, cores, crackle, rx, tx, ticks, ping, glitch, sweep)");
        assert_eq!(err("[range]\nctxt = [5, 1]"), "2: [range] ctxt: need 0 < lo < hi, got [5, 1]");
        assert_eq!(err("[ranges]"), "1: unknown table [ranges] (tables: [gain], [range])");
        assert_eq!(err("cpu-mode = machine"), "1: invalid value 'machine' (strings need quotes)");
        assert_eq!(err("cpu-mode = \"stream\""), "1: cpu-mode: expected \"water\" or \"fan\", got \"stream\" (the core tones now always play; \"stream\" became \"water\", \"machine\" became \"fan\")");
        assert_eq!(err("net-mode = \"dialup\""), "1: net-mode: expected \"hiss\" or \"modem\", got \"dialup\"");
        assert_eq!(err("ctxt-mode = \"geiger counter\""), "1: ctxt-mode: expected \"wood\" or \"geiger\", got \"geiger counter\"");
        assert_eq!(err("a = 1 b = 2"), "1: unexpected 'b' after the value (one key = value per line)");
        assert_eq!(err("x = {a = 1}"), "1: inline tables are not supported");
        assert_eq!(err("a.b = 1"), "1: dotted keys are not supported");
        assert_eq!(err("mute = [\"a\",\n"), "2: unterminated array");
        assert_eq!(err("s = \"abc\n"), "1: unterminated string");
        assert_eq!(err("[[x]]"), "1: arrays of tables are not supported");
        assert_eq!(err("[gain]\n[gain]"), "2: table [gain] defined twice");
        assert_eq!(err("volume = inf"), "1: volume: must be a finite number");
        assert_eq!(err("simulate = true"), "1: simulate: command-line only, not a config key");
        assert_eq!(err("no-net = true"), "1: no-net: not a config key; use net / ctxt / netlink / tray = false");
        assert_eq!(err("v = 01"), "1: invalid value '01' (strings need quotes)");
        assert_eq!(err("v = 1__0"), "1: invalid value '1__0' (strings need quotes)");
        assert_eq!(err("v = 1979-05-27"), "1: invalid value '1979-05-27' (strings need quotes)");
        assert_eq!(err("out = \"oss\""), "1: out: expected one of auto, alsa, pacat, aplay, pw-cat, stdout, got \"oss\"");
        // the first error wins, even when a later line has one too
        assert_eq!(err("volume = true\n[nope]\n"), "1: volume: expected a number, got a boolean");
    }

    #[test]
    fn numbers() {
        assert_eq!(number("1_000"), Some(Value::Int(1000)));
        assert_eq!(number("-3"), Some(Value::Int(-3)));
        assert_eq!(number("+0.25"), Some(Value::Float(0.25)));
        assert_eq!(number("6e7"), Some(Value::Float(6e7)));
        assert_eq!(number("5E-1"), Some(Value::Float(0.5)));
        for bad in ["1.", ".5", "1e", "_1", "1_", "00", "0x10", "1.2.3", "--1", "e5"] {
            assert_eq!(number(bad), None, "{bad}");
        }
    }

    #[test]
    fn mix_from_mute_solo_gain() {
        let mut s = Settings::default();
        apply_text("cpu-mode = \"fan\"\nsolo = [\"net\", \"fan\"]\nmute = [\"tx\"]\n[gain]\nfan = -6\n", &mut s).unwrap();
        let m = s.mix();
        assert_eq!(m.g(Ch::Water), 0.0);
        assert_eq!(m.g(Ch::Rx), 1.0);
        assert_eq!(m.g(Ch::Tx), 0.0);
        assert!((m.g(Ch::Fan) - 0.501).abs() < 1e-3);
        assert_eq!(m.g(Ch::Blade), 0.0);
        assert_eq!(Settings::default().mix(), Mix::default());
        let m = Settings::default().mix(); // default cpu-mode water: the fan is silent
        assert_eq!((m.g(Ch::Water), m.g(Ch::Fan)), (1.0, 0.0));
    }
}
