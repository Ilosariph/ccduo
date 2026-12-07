//! evdev discovery, matching and per-device event batching.

use crate::config::{Devices, Matcher};
use crate::core::Role;
use evdev::{Device, EventSummary, KeyCode, RelativeAxisCode};
use std::path::{Path, PathBuf};

pub const OWN_DEVICE_NAME: &str = "ccduo virtual input";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Mouse(Role),
    /// Other mouse, not grabbed: the compositor moves the cursor, ccduo only follows it.
    Follow,
    /// F15–F24 listener, not grabbed.
    Hotkeys,
}

pub struct DevInfo {
    pub path: PathBuf,
    pub name: String,
    pub is_mouse: bool,
    pub has_fkeys: bool,
}

pub fn info(path: &Path, dev: &Device) -> DevInfo {
    let rel = dev.supported_relative_axes();
    let is_mouse = rel.is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    let has_fkeys = dev.supported_keys().is_some_and(|k| {
        k.contains(KeyCode::KEY_F15) && k.contains(KeyCode::KEY_A)
    });
    DevInfo {
        path: path.to_path_buf(),
        name: dev.name().unwrap_or("?").to_string(),
        is_mouse,
        has_fkeys,
    }
}

/// All `/dev/input/eventN` nodes, sorted.
pub fn event_nodes() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/dev/input")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("event"))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.trim_start_matches("event").parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    v
}

/// `/dev/input/by-id` + `by-path` symlinks pointing at `path`.
pub fn aliases(path: &Path) -> Vec<PathBuf> {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = vec![];
    for dir in ["/dev/input/by-id", "/dev/input/by-path"] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if std::fs::canonicalize(e.path()).ok().as_deref() == Some(canon.as_path()) {
                    out.push(e.path());
                }
            }
        }
    }
    out.sort();
    out
}

fn matches(m: &Matcher, i: &DevInfo) -> bool {
    m.patterns().iter().any(|pat| {
        if pat.starts_with('/') {
            let a = std::fs::canonicalize(pat).ok();
            let b = std::fs::canonicalize(&i.path).ok();
            a.is_some() && a == b
        } else {
            i.name.to_lowercase().contains(&pat.to_lowercase())
        }
    })
}

/// Decide what to do with a device. Secondary match wins over primary.
pub fn classify(cfg: &Devices, i: &DevInfo) -> Option<Kind> {
    if i.name == OWN_DEVICE_NAME {
        return None;
    }
    if i.is_mouse {
        if matches(&cfg.secondary, i) {
            return Some(Kind::Mouse(Role::Secondary));
        }
        if matches(&cfg.primary, i) || cfg.grab_other_mice {
            return Some(Kind::Mouse(Role::Primary));
        }
        return Some(Kind::Follow);
    }
    if cfg.fkey_hotkeys && i.has_fkeys {
        return Some(Kind::Hotkeys);
    }
    None
}

/// Accumulated SYN_REPORT batch of a mouse.
#[derive(Default, Debug)]
pub struct Batch {
    pub dx: i32,
    pub dy: i32,
    pub wheel: i32,
    pub wheel_hi: Option<i32>,
    pub hwheel: i32,
    pub hwheel_hi: Option<i32>,
    pub buttons: Vec<(u32, bool)>,
    /// Kernel timestamp of the SYN_REPORT (s since epoch).
    pub time: f64,
}

pub enum Ev {
    /// Completed mouse frame.
    Frame(Batch),
    /// Key (code, value) for hotkey devices; value 0 up, 1 down, 2 repeat.
    Key(u16, i32),
}

/// Drain available events; returns Err on device loss.
pub fn read(dev: &mut Device, kind: Kind, batch: &mut Batch) -> std::io::Result<Vec<Ev>> {
    let mut out = vec![];
    let events = match dev.fetch_events() {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(out),
        Err(e) => return Err(e),
    };
    for ev in events {
        match (kind, ev.destructure()) {
            (Kind::Hotkeys, EventSummary::Key(_, code, v)) => out.push(Ev::Key(code.0, v)),
            (Kind::Mouse(_) | Kind::Follow, EventSummary::RelativeAxis(_, code, v)) => match code {
                RelativeAxisCode::REL_X => batch.dx += v,
                RelativeAxisCode::REL_Y => batch.dy += v,
                RelativeAxisCode::REL_WHEEL => batch.wheel += v,
                RelativeAxisCode::REL_HWHEEL => batch.hwheel += v,
                RelativeAxisCode::REL_WHEEL_HI_RES => {
                    *batch.wheel_hi.get_or_insert(0) += v
                }
                RelativeAxisCode::REL_HWHEEL_HI_RES => {
                    *batch.hwheel_hi.get_or_insert(0) += v
                }
                _ => {}
            },
            (Kind::Mouse(_), EventSummary::Key(_, code, v)) if v != 2 => {
                // Only mouse buttons (BTN_MOUSE range 0x110..0x118).
                if (0x110..0x118).contains(&code.0) {
                    batch.buttons.push((code.0 as u32, v != 0));
                }
            }
            (Kind::Mouse(_) | Kind::Follow, EventSummary::Synchronization(_, code, _))
                if code == evdev::SynchronizationCode::SYN_REPORT =>
            {
                batch.time = ev
                    .timestamp()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                out.push(Ev::Frame(std::mem::take(batch)));
            }
            _ => {}
        }
    }
    Ok(out)
}

pub fn list() {
    let nodes = event_nodes();
    if nodes.is_empty() {
        println!("no /dev/input/event* nodes found");
    }
    let mut denied = 0;
    for p in nodes {
        match Device::open(&p) {
            Ok(d) => {
                let i = info(&p, &d);
                if !(i.is_mouse || i.has_fkeys) {
                    continue;
                }
                let kind = match (i.is_mouse, i.has_fkeys) {
                    (true, true) => "mouse+keys",
                    (true, false) => "mouse",
                    _ => "keyboard (F15-F24)",
                };
                println!("{}  [{}]  \"{}\"", p.display(), kind, i.name);
                for a in aliases(&p) {
                    println!("    {}", a.display());
                }
            }
            Err(_) => denied += 1,
        }
    }
    if denied > 0 {
        println!(
            "\n{denied} device(s) not readable — add yourself to the 'input' group \
             (NixOS module: programs.ccduo.enable) and re-login."
        );
    }
}
