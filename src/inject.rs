//! Key / wheel injection through one uinput device, plus niri IPC and shell actions.

use crate::config::{mods, Combo, Output};
use crate::devices::OWN_DEVICE_NAME;
use anyhow::{bail, Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode};
use std::io::{BufRead, BufReader, Write};

pub struct Injector {
    dev: VirtualDevice,
    wheel_rem: i32,
    hwheel_rem: i32,
}

fn key(code: KeyCode, v: i32) -> InputEvent {
    InputEvent::new(EventType::KEY.0, code.0, v)
}
fn rel(code: RelativeAxisCode, v: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE.0, code.0, v)
}

/// Parse "ctrl+shift+tab" / "super+d" / "KEY_F13".
pub fn parse_combo(s: &str) -> Result<Vec<KeyCode>> {
    s.split('+')
        .map(|p| {
            let p = p.trim();
            let k = match p.to_lowercase().as_str() {
                "ctrl" | "control" => KeyCode::KEY_LEFTCTRL,
                "shift" => KeyCode::KEY_LEFTSHIFT,
                "alt" => KeyCode::KEY_LEFTALT,
                "super" | "meta" | "win" | "mod" => KeyCode::KEY_LEFTMETA,
                "altgr" => KeyCode::KEY_RIGHTALT,
                _ => {
                    let up = p.to_uppercase();
                    let name = if up.starts_with("KEY_") { up } else { format!("KEY_{up}") };
                    name.parse::<KeyCode>()
                        .map_err(|_| anyhow::anyhow!("unknown key '{p}' in combo '{s}'"))?
                }
            };
            Ok(k)
        })
        .collect()
}

impl Injector {
    pub fn new() -> Result<Injector> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for c in 1..=248u16 {
            keys.insert(KeyCode::new(c));
        }
        for c in 0x110..0x118u16 {
            keys.insert(KeyCode::new(c));
        }
        let mut rels = AttributeSet::<RelativeAxisCode>::new();
        for r in [
            RelativeAxisCode::REL_X,
            RelativeAxisCode::REL_Y,
            RelativeAxisCode::REL_WHEEL,
            RelativeAxisCode::REL_HWHEEL,
            RelativeAxisCode::REL_WHEEL_HI_RES,
            RelativeAxisCode::REL_HWHEEL_HI_RES,
        ] {
            rels.insert(r);
        }
        let dev = VirtualDevice::builder()
            .context("opening /dev/uinput")?
            .name(OWN_DEVICE_NAME)
            .with_keys(&keys)?
            .with_relative_axes(&rels)?
            .build()
            .context("creating uinput device")?;
        Ok(Injector { dev, wheel_rem: 0, hwheel_rem: 0 })
    }

    fn emit(&mut self, evs: &[InputEvent]) {
        if let Err(e) = self.dev.emit(evs) {
            log::warn!("uinput emit: {e}");
        }
    }

    /// Wheel in 1/120 detent units; positive = up / right.
    pub fn wheel(&mut self, horizontal: bool, v120: i32) {
        if v120 == 0 {
            return;
        }
        let (hi, lo, rem) = if horizontal {
            (RelativeAxisCode::REL_HWHEEL_HI_RES, RelativeAxisCode::REL_HWHEEL, &mut self.hwheel_rem)
        } else {
            (RelativeAxisCode::REL_WHEEL_HI_RES, RelativeAxisCode::REL_WHEEL, &mut self.wheel_rem)
        };
        *rem += v120;
        let detents = *rem / 120;
        *rem -= detents * 120;
        let mut evs = vec![rel(hi, v120)];
        if detents != 0 {
            evs.push(rel(lo, detents));
        }
        self.emit(&evs);
    }

    /// Raw passthrough of a physical wheel frame.
    pub fn wheel_raw(&mut self, lo: i32, hi: Option<i32>, horizontal: bool) {
        let (hic, loc) = if horizontal {
            (RelativeAxisCode::REL_HWHEEL_HI_RES, RelativeAxisCode::REL_HWHEEL)
        } else {
            (RelativeAxisCode::REL_WHEEL_HI_RES, RelativeAxisCode::REL_WHEEL)
        };
        let hi = hi.unwrap_or(lo * 120);
        if hi == 0 && lo == 0 {
            return;
        }
        let mut evs = vec![rel(hic, hi)];
        if lo != 0 {
            evs.push(rel(loc, lo));
        }
        self.emit(&evs);
    }

    pub fn combo(&mut self, keys: &[KeyCode]) {
        for k in keys {
            self.emit(&[key(*k, 1)]);
        }
        for k in keys.iter().rev() {
            self.emit(&[key(*k, 0)]);
        }
    }

    fn mod_keys(m: u8) -> Vec<KeyCode> {
        [
            (mods::CTRL, KeyCode::KEY_LEFTCTRL),
            (mods::SHIFT, KeyCode::KEY_LEFTSHIFT),
            (mods::ALT, KeyCode::KEY_LEFTALT),
            (mods::SUPER, KeyCode::KEY_LEFTMETA),
            (mods::ALTGR, KeyCode::KEY_RIGHTALT),
        ]
        .into_iter()
        .filter(|(b, _)| m & b != 0)
        .map(|(_, k)| k)
        .collect()
    }

    /// Tap a combo (modifiers held around the key).
    pub fn keys(&mut self, c: Combo) {
        let mut k = Self::mod_keys(c.mods);
        if c.key != 0 {
            k.push(KeyCode::new(c.key));
        }
        self.combo(&k);
    }

    /// Wheel with modifiers held.
    pub fn mod_wheel(&mut self, m: u8, horizontal: bool, v120: i32) {
        let k = Self::mod_keys(m);
        for c in &k {
            self.emit(&[key(*c, 1)]);
        }
        self.wheel(horizontal, v120);
        for c in k.iter().rev() {
            self.emit(&[key(*c, 0)]);
        }
    }

    pub fn zoom(&mut self, v120: i32) {
        self.emit(&[key(KeyCode::KEY_LEFTCTRL, 1)]);
        self.wheel(false, v120);
        self.emit(&[key(KeyCode::KEY_LEFTCTRL, 0)]);
    }

    pub fn tap(&mut self, k: KeyCode) {
        self.combo(&[k]);
    }

    pub fn run_output(&mut self, o: &Output) {
        match o {
            Output::None => {}
            Output::Keys(s) => match parse_combo(s) {
                Ok(k) => self.combo(&k),
                Err(e) => log::warn!("{e}"),
            },
            Output::Command(c) => spawn_command(c),
            Output::Niri(json) => niri_action(json.clone()),
        }
    }
}

pub fn spawn_command(c: &str) {
    match std::process::Command::new("sh").arg("-c").arg(c).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => log::warn!("spawning '{c}': {e}"),
    }
}

/// Fire-and-forget niri IPC action (`{"Action": <json>}`).
pub fn niri_action(json: String) {
    std::thread::spawn(move || {
        if let Err(e) = niri_request(&json) {
            log::warn!("niri action {json}: {e:#}");
        }
    });
}

fn niri_request(action_json: &str) -> Result<()> {
    let sock = std::env::var("NIRI_SOCKET").context("NIRI_SOCKET not set")?;
    let action: serde_json::Value = serde_json::from_str(action_json).context("invalid JSON")?;
    let req = serde_json::json!({ "Action": action });
    let mut s = std::os::unix::net::UnixStream::connect(&sock)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    writeln!(s, "{req}")?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    if line.contains("\"Err\"") {
        bail!("niri replied {}", line.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        assert_eq!(
            parse_combo("ctrl+shift+tab").unwrap(),
            vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_TAB]
        );
        assert_eq!(parse_combo("super+d").unwrap(), vec![KeyCode::KEY_LEFTMETA, KeyCode::KEY_D]);
        assert!(parse_combo("ctrl+nope").is_err());
    }
}
