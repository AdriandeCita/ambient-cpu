//! System tray icon (StatusNotifierItem over D-Bus, via ksni): Pause/Resume, Reload config and Exit.
//!
//! The icon is the radiation trefoil, U+2622 ☢, drawn from its geometry rather than from a font,
//! so it doesn't depend on which fonts are installed: black on a yellow disc while playing, grey
//! while paused. The menu only flips the shared run-control flags in `sys`; the main loop does
//! the work.

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, ToolTip, Tray};

use crate::sys;
use std::sync::atomic::{AtomicBool, Ordering};

static HOST_MISSING_SAID: AtomicBool = AtomicBool::new(false);

const SIZES: [i32; 5] = [16, 22, 24, 32, 48];

struct AppTray {
    playing: Vec<Icon>,
    paused: Vec<Icon>,
}

impl Tray for AppTray {
    const MENU_ON_ACTIVATE: bool = true; // left click opens the menu too

    fn id(&self) -> String {
        "ambient-cpu".into()
    }

    fn title(&self) -> String {
        "ambient-cpu".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        if sys::paused() { self.paused.clone() } else { self.playing.clone() }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "ambient-cpu".into(),
            description: if sys::paused() { "paused" } else { "playing" }.into(),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: if sys::paused() { "Resume" } else { "Pause" }.into(),
                activate: Box::new(|_| sys::toggle_pause()),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Reload config".into(),
                activate: Box::new(|_| sys::request_reload()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Exit".into(),
                activate: Box::new(|_| sys::request_stop()),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        // No tray host yet (started before the panel, e.g. as a login service), or the panel
        // restarted: keep playing, and show the icon once a host appears.
        if !HOST_MISSING_SAID.swap(true, Ordering::Relaxed) {
            eprintln!("ambient-cpu: no tray host yet; the icon appears when one starts (SIGUSR1 pauses)");
        }
        true
    }
}

pub struct TrayIcon(Handle<AppTray>);

impl TrayIcon {
    /// Show the icon. Without a session bus or a tray host, says why and returns None.
    pub fn spawn() -> Option<TrayIcon> {
        let tray = AppTray {
            playing: SIZES.iter().map(|&s| trefoil(s, false)).collect(),
            paused: SIZES.iter().map(|&s| trefoil(s, true)).collect(),
        };
        match tray.assume_sni_available(true).spawn() {
            Ok(h) => Some(TrayIcon(h)),
            Err(e) => {
                eprintln!("ambient-cpu: no tray icon ({e}); use Ctrl-C to quit, SIGUSR1 to pause");
                None
            }
        }
    }

    /// Re-read the state (icon, tooltip, menu label) after pause/resume.
    pub fn refresh(&self) {
        self.0.update(|_| {});
    }

    pub fn shutdown(self) {
        self.0.shutdown().wait();
    }
}

/// The radiation trefoil: a centre disc of radius r and three 60° blades from 1.5 r to 5 r,
/// centred at 30°, 150° and 270° (as in ☢), on a disc. ARGB32, network byte order, 4×4
/// supersampled.
fn trefoil(size: i32, paused: bool) -> Icon {
    let (bg, fg): ([f64; 3], [f64; 3]) = if paused {
        ([0.62, 0.62, 0.62], [0.25, 0.25, 0.25])
    } else {
        ([1.0, 0.82, 0.12], [0.08, 0.08, 0.08])
    };
    let r = 0.17; // centre disc radius; disc of the whole icon has radius 1
    let (r_in, r_out) = (1.5 * r, 5.0 * r);
    let n = size as usize;
    let mut data = Vec::with_capacity(n * n * 4);
    const SS: usize = 4;
    for py in 0..n {
        for px in 0..n {
            let (mut cover, mut ink) = (0.0, 0.0);
            for sy in 0..SS {
                for sx in 0..SS {
                    // unit coordinates, y up, disc radius 1 (a half-pixel margin keeps the edge soft)
                    let h = n as f64 / 2.0;
                    let x = ((px as f64 + (sx as f64 + 0.5) / SS as f64) - h) / (h - 0.5);
                    let y = (h - (py as f64 + (sy as f64 + 0.5) / SS as f64)) / (h - 0.5);
                    let d = x.hypot(y);
                    if d > 1.0 {
                        continue;
                    }
                    cover += 1.0;
                    let ang = y.atan2(x).to_degrees().rem_euclid(360.0);
                    let in_blade = [30.0, 150.0, 270.0].iter().any(|c: &f64| {
                        let diff = (ang - c + 180.0).rem_euclid(360.0) - 180.0;
                        diff.abs() <= 30.0
                    });
                    if d <= r || (d >= r_in && d <= r_out && in_blade) {
                        ink += 1.0;
                    }
                }
            }
            let total = (SS * SS) as f64;
            let a = cover / total;
            let k = if cover > 0.0 { ink / cover } else { 0.0 };
            let px_rgb: Vec<u8> = (0..3).map(|i| ((bg[i] * (1.0 - k) + fg[i] * k) * 255.0).round() as u8).collect();
            data.extend_from_slice(&[(a * 255.0).round() as u8, px_rgb[0], px_rgb[1], px_rgb[2]]);
        }
    }
    Icon { width: size, height: size, data }
}

#[cfg(test)]
mod tests {
    /// Render the icon as text, to eyeball the shape: `cargo test icon -- --nocapture`
    #[test]
    fn icon_shape() {
        let icon = super::trefoil(24, false);
        let mut art = String::new();
        for y in 0..24 {
            for x in 0..24 {
                let p = &icon.data[(y * 24 + x) * 4..][..4];
                art.push(if p[0] < 128 { ' ' } else if p[1] < 128 { '#' } else { '.' });
            }
            art.push('\n');
        }
        println!("{art}");
        let ink = art.chars().filter(|&c| c == '#').count();
        assert!(ink > 60 && ink < 250, "{ink}");
    }
}
