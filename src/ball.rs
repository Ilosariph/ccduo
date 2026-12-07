//! Secondary-trackball "ball mode" (scroll ↔ move) for CharaChorder CCOS devices.
//!
//! CCOS has no host command to switch layers, but keymap slots can be rewritten live over the
//! device's serial port (`VAR B4 <layer> <slot> <action>`; RAM only, never committed with
//! `VAR B0`, so a replug restores the flashed config). ccduo rewrites the ball-direction slots
//! of one layer to scroll or move actions.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Scroll,
    Move,
}

impl Mode {
    pub fn toggled(self) -> Mode {
        match self {
            Mode::Scroll => Mode::Move,
            Mode::Move => Mode::Scroll,
        }
    }
}

/// `[ball_mode]` config section.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Manage the secondary trackball's mode over its serial port.
    pub enabled: bool,
    /// Mode set on start / when the trackball (re)connects.
    pub default: Mode,
    /// Hold `toggle_button` on the secondary this long to toggle (0 = off). Shorter = click.
    pub toggle_hold_ms: u32,
    /// "left", "right" or "middle" (what the device reports, not where the button sits).
    pub toggle_button: String,
    /// Serial port; empty = find the CDC ACM port of the secondary mouse's USB device.
    pub port: String,
    /// Keymap whose ball slots get rewritten.
    pub layer: String,
    /// Ball-direction slot indices in that keymap.
    pub slots: Vec<u32>,
    /// Extra (slot, action) writes while enabled, e.g. `[[2, 564]]` to make a button that
    /// only has a device-internal function send middle click so ccduo can see it.
    pub remap: Vec<(u32, u32)>,
    /// Actions per slot for moving / scrolling (CCB S2: 565–568 move, 569–572 scroll).
    pub move_actions: Vec<u32>,
    pub scroll_actions: Vec<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            enabled: false,
            default: Mode::Scroll,
            toggle_hold_ms: 400,
            toggle_button: "middle".into(),
            port: String::new(),
            layer: "A1".into(),
            slots: vec![3, 4, 5, 6],
            remap: vec![],
            move_actions: vec![565, 566, 568, 567],
            scroll_actions: vec![569, 570, 572, 571],
        }
    }
}

/// Find the serial (tty) port on the same USB device as an evdev node.
pub fn find_port(event: &Path) -> Option<PathBuf> {
    let name = event.file_name()?.to_str()?.to_string();
    let ev = std::fs::canonicalize(format!("/sys/class/input/{name}")).ok()?;
    // .../<usbdev>/<usbdev>:<cfg>.<intf>/... → the USB device dir is the parent of the interface.
    let fname = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_string);
    let intf = ev.ancestors().find(|a| {
        let (Some(n), Some(parent)) = (fname(a), a.parent().and_then(fname)) else { return false };
        n.split_once(':').is_some_and(|(dev, _)| dev == parent)
    })?;
    let usb = intf.parent()?;
    for e in std::fs::read_dir("/sys/class/tty").ok()?.flatten() {
        let tty = e.file_name().into_string().ok()?;
        if !tty.starts_with("ttyACM") {
            continue;
        }
        if let Ok(dev) = std::fs::canonicalize(e.path().join("device"))
            && dev.starts_with(usb)
        {
            return Some(PathBuf::from("/dev").join(tty));
        }
    }
    None
}

pub struct Job {
    pub port: PathBuf,
    pub layer: String,
    pub writes: Vec<(u32, u32)>,
    /// Device (re)connected: its RAM keymap is the flashed one again, re-read originals.
    pub fresh: bool,
}

type Originals = Arc<Mutex<HashMap<(PathBuf, String, u32), u32>>>;

/// Background writer: serial I/O never blocks the event loop; only the newest job matters.
/// Remembers each slot's value before ccduo first touched it, to restore on exit.
pub struct Writer {
    tx: mpsc::Sender<Job>,
    originals: Originals,
}

impl Writer {
    pub fn new() -> Writer {
        let (tx, rx) = mpsc::channel::<Job>();
        let originals = Originals::default();
        let orig = originals.clone();
        std::thread::spawn(move || {
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job.fresh |= newer.fresh;
                    job = Job { fresh: job.fresh, ..newer };
                }
                if let Err(e) = apply(&job, &orig) {
                    log::warn!("ball mode: {}: {e:#}", job.port.display());
                }
            }
        });
        Writer { tx, originals }
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(job);
    }

    /// Put back every slot ccduo changed (synchronous; used on exit).
    pub fn restore(&self) {
        let map = std::mem::take(&mut *self.originals.lock().unwrap());
        let mut by_port: HashMap<(PathBuf, String), Vec<(u32, u32)>> = HashMap::new();
        for ((port, layer, slot), v) in map {
            by_port.entry((port, layer)).or_default().push((slot, v));
        }
        for ((port, layer), mut writes) in by_port {
            writes.sort();
            let r = Port::open(&port).and_then(|mut p| {
                for (slot, v) in &writes {
                    p.set(&layer, *slot, *v)?;
                }
                Ok(())
            });
            match r {
                Ok(()) => log::info!("ball mode: restored {writes:?} on {}", port.display()),
                Err(e) => log::warn!("ball mode: restore {}: {e:#}", port.display()),
            }
        }
    }
}

fn apply(job: &Job, originals: &Originals) -> anyhow::Result<()> {
    let mut p = Port::open(&job.port)?;
    {
        let mut o = originals.lock().unwrap();
        if job.fresh {
            o.retain(|(port, _, _), _| port != &job.port);
        }
        for (slot, _) in &job.writes {
            let key = (job.port.clone(), job.layer.clone(), *slot);
            if let std::collections::hash_map::Entry::Vacant(e) = o.entry(key) {
                e.insert(p.get(&job.layer, *slot)?);
            }
        }
    }
    for (slot, action) in &job.writes {
        p.set(&job.layer, *slot, *action)?;
    }
    log::info!("ball mode: wrote {:?} to {} {}", job.writes, job.port.display(), job.layer);
    Ok(())
}

struct Port(std::fs::File);

impl Port {
    fn open(path: &Path) -> anyhow::Result<Port> {
        use anyhow::Context;
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc_flags())
            .open(path)
            .context("open")?;
        set_raw(&f)?;
        Ok(Port(f))
    }

    /// Send a command, return the reply line; success replies echo it and end in " 0".
    fn cmd(&mut self, cmd: &str) -> anyhow::Result<String> {
        use std::io::{Read, Write};
        self.0.write_all(format!("{cmd}\r\n").as_bytes())?;
        let mut buf = Vec::new();
        let t = Instant::now();
        while !buf.ends_with(b"\n") && t.elapsed() < Duration::from_millis(500) {
            let mut b = [0u8; 256];
            match self.0.read(&mut b) {
                Ok(n) => buf.extend_from_slice(&b[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(e) => return Err(e.into()),
            }
        }
        let reply = String::from_utf8_lossy(&buf).trim().to_string();
        if !reply.starts_with(cmd) || !reply.ends_with(" 0") {
            anyhow::bail!("'{cmd}' → '{reply}'");
        }
        Ok(reply)
    }

    fn get(&mut self, layer: &str, slot: u32) -> anyhow::Result<u32> {
        let cmd = format!("VAR B3 {layer} {slot}");
        let r = self.cmd(&cmd)?;
        // "VAR B3 A1 3 565 0"
        r.split_whitespace()
            .nth(4)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("'{cmd}' → '{r}'"))
    }

    fn set(&mut self, layer: &str, slot: u32, action: u32) -> anyhow::Result<()> {
        self.cmd(&format!("VAR B4 {layer} {slot} {action}")).map(|_| ())
    }
}

fn libc_flags() -> i32 {
    (rustix::fs::OFlags::NOCTTY | rustix::fs::OFlags::NONBLOCK).bits() as i32
}

/// Raw 115200 8N1.
fn set_raw(f: &std::fs::File) -> anyhow::Result<()> {
    use std::os::fd::AsFd;
    let mut t = rustix::termios::tcgetattr(f.as_fd())?;
    t.make_raw();
    t.set_speed(115200)?;
    t.control_modes |= rustix::termios::ControlModes::CLOCAL | rustix::termios::ControlModes::CREAD;
    rustix::termios::tcsetattr(f.as_fd(), rustix::termios::OptionalActions::Now, &t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_toggle_and_parse() {
        assert_eq!(Mode::Scroll.toggled(), Mode::Move);
        let c: Config = toml::from_str("enabled = true\ndefault = \"move\"").unwrap();
        assert!(c.enabled);
        assert_eq!(c.default, Mode::Move);
        assert_eq!(c.slots.len(), c.scroll_actions.len());
    }

    /// Live check against a real device: `CCDUO_BALL_EVENT=/dev/input/eventN cargo test -- --ignored`.
    /// Writes the move actions (no-op on a default keymap).
    #[test]
    #[ignore]
    fn live_noop_write() {
        let ev = PathBuf::from(std::env::var("CCDUO_BALL_EVENT").unwrap());
        let port = find_port(&ev).expect("serial port");
        let c = Config::default();
        let mut p = Port::open(&port).unwrap();
        for (slot, action) in c.slots.into_iter().zip(c.move_actions) {
            assert_eq!(p.get(&c.layer, slot).unwrap(), action);
            p.set(&c.layer, slot, action).unwrap();
        }
    }
}
