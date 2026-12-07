//! Config file (TOML) with upstream CC-Duo defaults.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const MIN_PCT: i32 = 1;
pub const MAX_PCT: i32 = 500;
pub const MAX_GESTURE_AIM_PCT: i32 = 250_000;
pub const MAX_PROFILE_COOLDOWN_MS: i32 = 10_000;

/// Gesture action (one per gesture row), names mirror upstream combo items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    #[default]
    None,
    ScrollNorth,
    ScrollSouth,
    ScrollWest,
    ScrollEast,
    ZoomIn,
    ZoomOut,
    VolumeUp,
    VolumeDown,
    TabRight,
    TabLeft,
    ChangeApp,
    SplitMerge,
    WarpFirst,
    WarpSecond,
    ShowDesktop,
}

/// Gesture rows. Name = secondary direction, then primary direction (upstream labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Gesture {
    NorthSouth, // upstream "shear"
    SouthNorth, // "reverse shear"
    EastWest,   // "pinch" (zoom out default)
    WestEast,   // "pull" (zoom in default)
    NorthNorth,
    SouthSouth,
    WestWest,
    EastEast,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
    EastNorth,
    EastSouth,
    WestNorth,
    WestSouth,
}

impl Gesture {
    pub const ALL: [Gesture; 16] = [
        Gesture::NorthSouth,
        Gesture::SouthNorth,
        Gesture::EastWest,
        Gesture::WestEast,
        Gesture::NorthNorth,
        Gesture::SouthSouth,
        Gesture::WestWest,
        Gesture::EastEast,
        Gesture::NorthEast,
        Gesture::NorthWest,
        Gesture::SouthEast,
        Gesture::SouthWest,
        Gesture::EastNorth,
        Gesture::EastSouth,
        Gesture::WestNorth,
        Gesture::WestSouth,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Gesture::NorthSouth => "north-south",
            Gesture::SouthNorth => "south-north",
            Gesture::EastWest => "east-west",
            Gesture::WestEast => "west-east",
            Gesture::NorthNorth => "north-north",
            Gesture::SouthSouth => "south-south",
            Gesture::WestWest => "west-west",
            Gesture::EastEast => "east-east",
            Gesture::NorthEast => "north-east",
            Gesture::NorthWest => "north-west",
            Gesture::SouthEast => "south-east",
            Gesture::SouthWest => "south-west",
            Gesture::EastNorth => "east-north",
            Gesture::EastSouth => "east-south",
            Gesture::WestNorth => "west-north",
            Gesture::WestSouth => "west-south",
        }
    }

    pub fn from_name(s: &str) -> Option<Gesture> {
        Gesture::ALL.into_iter().find(|g| g.name() == s)
    }

    pub fn index(self) -> usize {
        Gesture::ALL.iter().position(|g| *g == self).unwrap()
    }
}

pub type GestureMap = [Action; 16];

/// Effective per-profile settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub move_primary_pct: i32,
    pub move_secondary_pct: i32,
    pub scroll_pct: i32,
    pub scroll_horizontal_pct: i32,
    pub zoom_pct: i32,
    pub tab_pct: i32,
    pub change_app_pct: i32,
    pub gesture_aim_pct: i32,
    pub profile_gesture_cooldown_ms: i32,
    pub ring_animations: bool,
    pub gestures: GestureMap,
}

pub const PROFILE_NAMES: [&str; 4] = ["merged", "split", "merged-shift", "split-shift"];

pub fn profile_idx(split: bool, shift: bool) -> usize {
    (split as usize) + if shift { 2 } else { 0 }
}

fn gmap(pairs: &[(Gesture, Action)]) -> GestureMap {
    let mut m = [Action::None; 16];
    for (g, a) in pairs {
        m[g.index()] = *a;
    }
    m
}

impl Profile {
    /// Upstream defaults per slot (0 merged, 1 split, 2 merged shift, 3 split shift).
    pub fn default_for_slot(slot: usize) -> Profile {
        use Action::*;
        use Gesture::*;
        let gestures = match slot {
            0 | 2 => gmap(&[
                (NorthSouth, SplitMerge),
                (SouthNorth, ChangeApp),
                (NorthNorth, ScrollNorth),
                (SouthSouth, ScrollSouth),
                (WestWest, ScrollWest),
                (EastEast, ScrollEast),
                (WestEast, ZoomIn),
                (EastWest, ZoomOut),
                (EastNorth, VolumeUp),
                (EastSouth, VolumeDown),
                (WestNorth, ChangeApp),
                (WestSouth, ShowDesktop),
                (SouthEast, WarpFirst),
                (SouthWest, WarpSecond),
                (NorthWest, TabLeft),
                (NorthEast, TabRight),
            ]),
            1 => gmap(&[(NorthSouth, SplitMerge), (EastEast, WarpFirst), (WestWest, WarpSecond)]),
            _ => [Action::None; 16],
        };
        Profile {
            move_primary_pct: 100,
            move_secondary_pct: if slot == 0 || slot == 2 { 50 } else { 100 },
            scroll_pct: 300,
            scroll_horizontal_pct: 300,
            zoom_pct: 300,
            tab_pct: 40,
            change_app_pct: 50,
            gesture_aim_pct: if slot == 1 { 600 } else { 150 },
            profile_gesture_cooldown_ms: 5,
            ring_animations: true,
            gestures,
        }
    }

    fn apply(&mut self, o: &ProfileOverride) -> Result<()> {
        let pct = |v: Option<i32>, cur: i32| v.map(|v| v.clamp(MIN_PCT, MAX_PCT)).unwrap_or(cur);
        self.move_primary_pct = pct(o.move_primary_pct, self.move_primary_pct);
        self.move_secondary_pct = pct(o.move_secondary_pct, self.move_secondary_pct);
        self.scroll_pct = pct(o.scroll_pct, self.scroll_pct);
        self.scroll_horizontal_pct = pct(o.scroll_horizontal_pct, self.scroll_horizontal_pct);
        self.zoom_pct = pct(o.zoom_pct, self.zoom_pct);
        self.tab_pct = pct(o.tab_pct, self.tab_pct);
        self.change_app_pct = pct(o.change_app_pct, self.change_app_pct);
        if let Some(v) = o.gesture_aim_pct {
            self.gesture_aim_pct = v.clamp(MIN_PCT, MAX_GESTURE_AIM_PCT);
        }
        if let Some(v) = o.profile_gesture_cooldown_ms {
            self.profile_gesture_cooldown_ms = v.clamp(0, MAX_PROFILE_COOLDOWN_MS);
        }
        if let Some(v) = o.ring_animations {
            self.ring_animations = v;
        }
        for (name, act) in &o.gestures {
            let g = Gesture::from_name(name)
                .with_context(|| format!("unknown gesture row '{name}'"))?;
            self.gestures[g.index()] = *act;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileOverride {
    pub move_primary_pct: Option<i32>,
    pub move_secondary_pct: Option<i32>,
    pub scroll_pct: Option<i32>,
    pub scroll_horizontal_pct: Option<i32>,
    pub zoom_pct: Option<i32>,
    pub tab_pct: Option<i32>,
    pub change_app_pct: Option<i32>,
    pub gesture_aim_pct: Option<i32>,
    pub profile_gesture_cooldown_ms: Option<i32>,
    pub ring_animations: Option<bool>,
    #[serde(default)]
    pub gestures: BTreeMap<String, Action>,
}

/// One or more device matchers: `/dev/input/...` path (by-id links OK) or name substring.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Matcher {
    #[default]
    Unset,
    One(String),
    Many(Vec<String>),
}

impl Matcher {
    pub fn patterns(&self) -> Vec<String> {
        match self {
            Matcher::Unset => vec![],
            Matcher::One(s) => vec![s.clone()],
            Matcher::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Devices {
    pub primary: Matcher,
    pub secondary: Matcher,
    /// Also grab every other mouse so it moves the cursor through ccduo (raw deltas). false =
    /// leave them to the compositor (keeps its/kernel acceleration) and only follow their
    /// motion; exact only with a flat compositor accel profile at speed 0.
    pub grab_other_mice: bool,
    /// Secondary mouse buttons click at the 2nd cursor in split mode (upstream: at the primary).
    pub secondary_buttons_at_ghost: bool,
    /// 2nd-cursor click: hold the press back up to this long (ms) so a plain click is sent as
    /// one batch (warp, press, release, warp back) and the real cursor never visibly jumps.
    /// Held longer or moved → normal drag. 0 = press immediately.
    pub ghost_click_hold_ms: u32,
    /// Listen (without grabbing) for F15–F24 on all keyboards, upstream CCOS hotkeys.
    pub fkey_hotkeys: bool,
}

impl Default for Devices {
    fn default() -> Self {
        Devices {
            primary: Matcher::Unset,
            secondary: Matcher::Unset,
            grab_other_mice: true,
            secondary_buttons_at_ghost: true,
            ghost_click_hold_ms: 250,
            fkey_hotkeys: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ghost {
    /// XCursor theme; empty = niri's `cursor` config, else $XCURSOR_THEME, else "default".
    pub theme: String,
    /// Cursor size in logical px; 0 = niri's `cursor` config, else $XCURSOR_SIZE, else 24.
    pub size: u32,
    /// Cursor image name in theme.
    pub icon: String,
    /// Mirror horizontally (upstream style).
    pub mirror: bool,
    /// Opacity 0..=255 (upstream 200).
    pub alpha: u8,
    /// Optional tint "#rrggbb" multiplied into the image; empty = none.
    pub tint: String,
}

impl Default for Ghost {
    fn default() -> Self {
        Ghost {
            theme: String::new(),
            size: 0,
            icon: "default".into(),
            mirror: true,
            alpha: 200,
            tint: String::new(),
        }
    }
}

/// What change-app / show-desktop do (upstream Win+Tab / Win+D have no Linux equivalent).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Output {
    /// Raw niri IPC action, JSON, e.g. `{"ToggleOverview":{}}`.
    Niri(String),
    /// Key combo, e.g. "super+tab".
    Keys(String),
    /// Shell command (sh -c).
    Command(String),
    None,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Actions {
    pub change_app: Output,
    pub show_desktop: Output,
    /// Scroll distance in wheel "detents" per upstream WHEEL_DELTA (120).
    pub scroll_scale: f64,
}

impl Default for Actions {
    fn default() -> Self {
        Actions {
            change_app: Output::Niri(r#"{"ToggleOverview":{}}"#.into()),
            show_desktop: Output::None,
            scroll_scale: 1.0,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    pub devices: Devices,
    pub ghost: Ghost,
    pub accel: crate::accel::Params,
    pub actions: Actions,
    pub profiles: BTreeMap<String, ProfileOverride>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub devices: Devices,
    pub ghost: Ghost,
    pub accel: crate::accel::Params,
    pub actions: Actions,
    pub profiles: [Profile; 4],
}

impl Default for Config {
    fn default() -> Self {
        Config::from_file(ConfigFile::default()).unwrap()
    }
}

impl Config {
    pub fn from_file(f: ConfigFile) -> Result<Config> {
        let mut profiles = std::array::from_fn(Profile::default_for_slot);
        for (name, o) in &f.profiles {
            let idx = PROFILE_NAMES.iter().position(|n| n == name).with_context(|| {
                format!("unknown profile '{name}' (expected {PROFILE_NAMES:?})")
            })?;
            profiles[idx].apply(o)?;
        }
        Ok(Config { devices: f.devices, ghost: f.ghost, accel: f.accel, actions: f.actions, profiles })
    }

    pub fn load(path: &Path) -> Result<Config> {
        if !path.exists() {
            log::warn!("config {} missing, using defaults", path.display());
            return Ok(Config::default());
        }
        let s = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        let f: ConfigFile =
            toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
        Config::from_file(f)
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ccduo").join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream() {
        let c = Config::default();
        assert_eq!(c.profiles[0].move_secondary_pct, 50);
        assert_eq!(c.profiles[1].move_secondary_pct, 100);
        assert_eq!(c.profiles[1].gesture_aim_pct, 600);
        assert_eq!(c.profiles[0].gestures[Gesture::NorthSouth.index()], Action::SplitMerge);
        assert_eq!(c.profiles[1].gestures[Gesture::EastEast.index()], Action::WarpFirst);
        assert_eq!(c.profiles[1].gestures[Gesture::NorthSouth.index()], Action::SplitMerge);
        assert!(c.profiles[3].gestures.iter().all(|a| *a == Action::None));
    }

    #[test]
    fn overrides() {
        let f: ConfigFile = toml::from_str(
            r#"
            [devices]
            primary = "Razer"
            secondary = ["/dev/input/by-id/x", "CharaChorder"]
            [profiles.split]
            move_primary_pct = 900
            [profiles.split.gestures]
            north-north = "scroll-north"
            "#,
        )
        .unwrap();
        let c = Config::from_file(f).unwrap();
        assert_eq!(c.profiles[1].move_primary_pct, MAX_PCT);
        assert_eq!(c.profiles[1].gestures[Gesture::NorthNorth.index()], Action::ScrollNorth);
        assert_eq!(c.devices.secondary.patterns().len(), 2);
    }

    #[test]
    fn example_config_equals_defaults() {
        let f: ConfigFile = toml::from_str(include_str!("../config.example.toml")).unwrap();
        let c = Config::from_file(f).unwrap();
        assert_eq!(c.profiles, Config::default().profiles);
        assert_eq!(c.actions.change_app, Actions::default().change_app);
        assert_eq!(c.actions.show_desktop, Output::None);
    }
}
