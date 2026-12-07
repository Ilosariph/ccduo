//! Port of upstream `process_merged_gestures`: coordinated two-mouse motion → actions.
//!
//! Pure state machine: feed per-device relative deltas with a timestamp, get emitted
//! outputs plus whether pointer motion should be frozen this packet.

use crate::config::{Action, Combo, Dir, Gesture, GestureMap, Profile};

const SYNC_S: f64 = 0.078;
const MIN_DY: i32 = 2;
const MIN_DX: i32 = 2;
pub const WHEEL_CHUNK: f64 = 24.0;
const WHEEL_MAX_BURST: u32 = 12;
const ACCUM_GAIN: f64 = 0.52;
const ACCUM_DECAY: f64 = 0.68;
const ACCUM_CAP: f64 = 520.0;
const VOLUME_CHUNK: f64 = 38.0;
const VOLUME_MAX_BURST: u32 = 10;
const TAB_CHUNK: f64 = 100.0;
const TAB_MAX_BURST: u32 = 3;
const TOGGLE_COOLDOWN_S: f64 = 0.65;

/// Discrete output of the gesture engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Emit {
    /// Vertical wheel, upstream units (WHEEL_DELTA = 120 per detent); >0 = up/north.
    Wheel(i32),
    /// Horizontal wheel; >0 = right/east.
    HWheel(i32),
    /// Ctrl+wheel; >0 = zoom in.
    Zoom(i32),
    VolumeUp,
    VolumeDown,
    TabRight,
    TabLeft,
    ChangeApp,
    ShowDesktop,
    SplitMerge,
    WarpFirst,
    WarpSecond,
    /// Wheel with modifiers held: (v120, horizontal, modifier bits).
    ModWheel(i32, bool, u8),
    /// Key combo tap.
    Keys(Combo),
}

#[derive(Default, Debug, Clone)]
struct Chan {
    pri: i32,
    sec: i32,
    pri_t: f64,
    sec_t: f64,
}

impl Chan {
    fn stale_reset(&mut self, now: f64) {
        let stale = SYNC_S * 2.5;
        if now - self.pri_t > stale {
            self.pri = 0;
        }
        if now - self.sec_t > stale {
            self.sec = 0;
        }
    }
    fn set(&mut self, is_sec: bool, v: i32, now: f64) {
        if is_sec {
            self.sec = v;
            self.sec_t = now;
        } else {
            self.pri = v;
            self.pri_t = now;
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct GestureEngine {
    v: Chan, // dy per device (upstream dual_vertical_scroll)
    h: Chan, // dx per device (upstream dual_horizontal_same / zoom channels share values)
    acc_v: f64,
    acc_h: f64,
    acc_zi: f64,
    acc_zo: f64,
    acc_vol: f64,
    acc_tab_r: f64,
    acc_tab_l: f64,
    acc_app: f64,
    acc_desktop: f64,
    /// Per gesture row, for `Action::Keys`.
    acc_keys: [f64; 16],
    /// Modifiers of the scroll currently fed into acc_v / acc_h.
    v_mods: u8,
    h_mods: u8,
    split_cooldown_until: f64,
    warp_cooldown_until: f64,
    suppress_until: f64,
}

#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub emits: Vec<Emit>,
    /// Caller should freeze pointer motion (gesture fed or injected).
    pub lock: bool,
}

impl GestureEngine {
    /// Upstream `arm_profile_change_gesture_suppress`.
    pub fn profile_changed(&mut self, now: f64, cooldown_ms: i32) {
        let keep = (self.split_cooldown_until, self.warp_cooldown_until);
        *self = GestureEngine::default();
        (self.split_cooldown_until, self.warp_cooldown_until) = keep;
        self.suppress_until = if cooldown_ms > 0 { now + cooldown_ms as f64 / 1000.0 } else { 0.0 };
    }

    pub fn process(&mut self, now: f64, is_sec: bool, dx: i32, dy: i32, p: &Profile) -> Outcome {
        let g: &GestureMap = &p.gestures;
        let act = |gest: Gesture| g[gest.index()];
        let gestures_ok = now >= self.suppress_until;

        self.v.stale_reset(now);
        self.v.set(is_sec, dy, now);
        let (pdy, sdy) = (self.v.pri, self.v.sec);
        let v_time = now - self.v.pri_t <= SYNC_S && now - self.v.sec_t <= SYNC_S;
        let v_ok = pdy != 0 && sdy != 0 && pdy.abs() >= MIN_DY && sdy.abs() >= MIN_DY;

        let aim = p.gesture_aim_pct as f64;
        let ax = (dx.abs() as f64).max(1.0);
        let ay = (dy.abs() as f64).max(1.0);
        let vertical_dom = dy.abs() as f64 * 100.0 >= ax * aim;
        let horizontal_dom = dx.abs() as f64 * 100.0 > ay * aim;
        let aim_v = |dy: i32, dx_cross: i32| {
            dy.abs() as f64 * 100.0 >= (dx_cross.abs() as f64).max(1.0) * aim
        };
        let aim_h = |dx: i32, dy_cross: i32| {
            dx.abs() as f64 * 100.0 > (dy_cross.abs() as f64).max(1.0) * aim
        };

        self.h.stale_reset(now);
        self.h.set(is_sec, dx, now);
        let (pdx, sdx) = (self.h.pri, self.h.sec);
        let h_time = now - self.h.pri_t <= SYNC_S && now - self.h.sec_t <= SYNC_S;
        let h_ok = pdx != 0 && sdx != 0 && pdx.abs() >= MIN_DX && sdx.abs() >= MIN_DX;
        let zi_synced = pdx > 0 && sdx < 0 && h_time && pdx.abs() >= MIN_DX && sdx.abs() >= MIN_DX;
        let zo_synced = pdx < 0 && sdx > 0 && h_time && pdx.abs() >= MIN_DX && sdx.abs() >= MIN_DX;
        let mag_h = pdx.abs().min(sdx.abs()) as f64;
        let mag_v = pdy.abs().min(sdy.abs()) as f64;

        let gain = |pct: i32| pct as f64 / 100.0 * ACCUM_GAIN;
        let gain_v = gain(p.scroll_pct);
        let gain_h = gain(p.scroll_horizontal_pct);
        let gain_z = gain(p.zoom_pct);
        let gain_tab = gain(p.tab_pct);
        let gain_app = gain(p.change_app_pct);

        #[derive(Default)]
        struct Used {
            v: bool,
            h: bool,
            zi: bool,
            zo: bool,
            vol: bool,
            tab_r: bool,
            tab_l: bool,
            app: bool,
            desktop: bool,
            keys: [bool; 16],
        }
        let mut used = Used::default();
        let mut emits = Vec::new();

        let mut apply = |s: &mut Self, gest: Gesture, mag: f64, emits: &mut Vec<Emit>| {
            let action = act(gest);
            if !gestures_ok || action == Action::None || mag <= 0.0 {
                return;
            }
            if let Some((dir, m)) = action.scroll() {
                let (acc, mods, gain, sign) = match dir {
                    Dir::North => (&mut s.acc_v, &mut s.v_mods, gain_v, -1.0),
                    Dir::South => (&mut s.acc_v, &mut s.v_mods, gain_v, 1.0),
                    Dir::West => (&mut s.acc_h, &mut s.h_mods, gain_h, -1.0),
                    Dir::East => (&mut s.acc_h, &mut s.h_mods, gain_h, 1.0),
                };
                if *mods != m {
                    *acc = 0.0;
                    *mods = m;
                }
                *acc += sign * mag * gain;
                match dir {
                    Dir::North | Dir::South => used.v = true,
                    Dir::West | Dir::East => used.h = true,
                }
                return;
            }
            match action {
                Action::None
                | Action::ScrollNorth
                | Action::ScrollSouth
                | Action::ScrollWest
                | Action::ScrollEast
                | Action::ModScroll(..) => {}
                Action::Keys(_) => {
                    let i = gest.index();
                    s.acc_keys[i] = (s.acc_keys[i] + mag * gain_tab).clamp(0.0, ACCUM_CAP);
                    used.keys[i] = true;
                }
                Action::ZoomIn => {
                    s.acc_zi = (s.acc_zi + mag * gain_z).clamp(0.0, ACCUM_CAP);
                    used.zi = true;
                }
                Action::ZoomOut => {
                    s.acc_zo = (s.acc_zo + mag * gain_z).clamp(0.0, ACCUM_CAP);
                    used.zo = true;
                }
                Action::VolumeUp => {
                    s.acc_vol += mag * gain_v;
                    used.vol = true;
                }
                Action::VolumeDown => {
                    s.acc_vol -= mag * gain_v;
                    used.vol = true;
                }
                Action::TabRight => {
                    s.acc_tab_r += mag * gain_tab;
                    used.tab_r = true;
                }
                Action::TabLeft => {
                    s.acc_tab_l += mag * gain_tab;
                    used.tab_l = true;
                }
                Action::ChangeApp => {
                    s.acc_app += mag * gain_app;
                    used.app = true;
                }
                Action::ShowDesktop => {
                    s.acc_desktop += mag * gain_app;
                    used.desktop = true;
                }
                Action::SplitMerge => {
                    if mag < MIN_DY as f64 || now < s.split_cooldown_until {
                        return;
                    }
                    s.split_cooldown_until = now + TOGGLE_COOLDOWN_S;
                    emits.push(Emit::SplitMerge);
                }
                Action::WarpFirst | Action::WarpSecond => {
                    if mag < MIN_DX as f64 || now < s.warp_cooldown_until {
                        return;
                    }
                    s.warp_cooldown_until = now + TOGGLE_COOLDOWN_S;
                    emits.push(if action == Action::WarpFirst {
                        Emit::WarpFirst
                    } else {
                        Emit::WarpSecond
                    });
                }
            }
        };

        if vertical_dom && v_time && v_ok {
            if pdy < 0 && sdy < 0 {
                apply(self, Gesture::NorthNorth, mag_v, &mut emits);
            }
            if pdy > 0 && sdy > 0 {
                apply(self, Gesture::SouthSouth, mag_v, &mut emits);
            }
            if sdy < 0 && pdy > 0 && aim_v(sdy, sdx) && aim_v(pdy, pdx) {
                apply(self, Gesture::NorthSouth, mag_v, &mut emits);
            }
            if sdy > 0 && pdy < 0 && aim_v(sdy, sdx) && aim_v(pdy, pdx) {
                apply(self, Gesture::SouthNorth, mag_v, &mut emits);
            }
        }

        if horizontal_dom {
            if h_time && h_ok && pdx < 0 && sdx < 0 {
                apply(self, Gesture::WestWest, mag_h, &mut emits);
            }
            if h_time && h_ok && pdx > 0 && sdx > 0 {
                apply(self, Gesture::EastEast, mag_h, &mut emits);
            }
            if zi_synced {
                apply(self, Gesture::WestEast, mag_h, &mut emits);
            }
            if zo_synced {
                apply(self, Gesture::EastWest, mag_h, &mut emits);
            }
        }

        // Orthogonal pairs: secondary vertical + primary horizontal.
        let sne_time = now - self.v.sec_t <= SYNC_S && now - self.h.pri_t <= SYNC_S;
        if sne_time
            && sdy.abs() >= MIN_DY
            && pdx.abs() >= MIN_DX
            && aim_v(sdy, sdx)
            && aim_h(pdx, pdy)
        {
            let mag = sdy.abs().min(pdx.abs()) as f64;
            let gest = match (sdy < 0, pdx > 0) {
                (true, true) => Gesture::NorthEast,
                (true, false) => Gesture::NorthWest,
                (false, true) => Gesture::SouthEast,
                (false, false) => Gesture::SouthWest,
            };
            apply(self, gest, mag, &mut emits);
        }
        // Secondary horizontal + primary vertical.
        let epn_time = now - self.h.sec_t <= SYNC_S && now - self.v.pri_t <= SYNC_S;
        if epn_time
            && sdx.abs() >= MIN_DX
            && pdy.abs() >= MIN_DY
            && aim_h(sdx, sdy)
            && aim_v(pdy, pdx)
        {
            let mag = sdx.abs().min(pdy.abs()) as f64;
            let gest = match (sdx > 0, pdy < 0) {
                (true, true) => Gesture::EastNorth,
                (true, false) => Gesture::EastSouth,
                (false, true) => Gesture::WestNorth,
                (false, false) => Gesture::WestSouth,
            };
            apply(self, gest, mag, &mut emits);
        }

        // Decay accumulators on dominant-axis packets that did not feed them.
        let dom = vertical_dom || horizontal_dom;
        let decay = |acc: &mut f64, u: bool| {
            if dom && !u {
                *acc *= ACCUM_DECAY;
            }
        };
        decay(&mut self.acc_v, used.v);
        decay(&mut self.acc_h, used.h);
        decay(&mut self.acc_zi, used.zi);
        decay(&mut self.acc_zo, used.zo);
        decay(&mut self.acc_vol, used.vol);
        decay(&mut self.acc_tab_r, used.tab_r);
        decay(&mut self.acc_tab_l, used.tab_l);
        decay(&mut self.acc_app, used.app);
        decay(&mut self.acc_desktop, used.desktop);
        for (acc, u) in self.acc_keys.iter_mut().zip(used.keys) {
            decay(acc, u);
        }

        self.acc_v = self.acc_v.clamp(-ACCUM_CAP, ACCUM_CAP);
        self.acc_h = self.acc_h.clamp(-ACCUM_CAP, ACCUM_CAP);
        self.acc_vol = self.acc_vol.clamp(-ACCUM_CAP, ACCUM_CAP);
        self.acc_tab_r = self.acc_tab_r.clamp(0.0, ACCUM_CAP);
        self.acc_tab_l = self.acc_tab_l.clamp(0.0, ACCUM_CAP);
        self.acc_app = self.acc_app.clamp(0.0, ACCUM_CAP);
        self.acc_desktop = self.acc_desktop.clamp(0.0, ACCUM_CAP);

        let feeding = used.v
            || used.h
            || used.zi
            || used.zo
            || used.vol
            || used.tab_r
            || used.tab_l
            || used.app
            || used.desktop
            || used.keys.iter().any(|u| *u);

        // Zoom injecting this pass → drop plain vertical scroll.
        if self.acc_zi >= WHEEL_CHUNK || self.acc_zo >= WHEEL_CHUNK {
            self.acc_v = 0.0;
        }

        let mut injected = false;
        let chunk = WHEEL_CHUNK as i32;

        let mut burst = 0;
        while burst < WHEEL_MAX_BURST && self.acc_h.abs() >= WHEEL_CHUNK {
            if self.acc_h < 0.0 {
                emits.push(wheel(-chunk, true, self.h_mods));
                self.acc_h += WHEEL_CHUNK;
            } else {
                emits.push(wheel(chunk, true, self.h_mods));
                self.acc_h -= WHEEL_CHUNK;
            }
            burst += 1;
            injected = true;
        }

        for (acc, e) in [
            (&mut self.acc_tab_r, Emit::TabRight),
            (&mut self.acc_tab_l, Emit::TabLeft),
            (&mut self.acc_app, Emit::ChangeApp),
            (&mut self.acc_desktop, Emit::ShowDesktop),
        ] {
            let mut burst = 0;
            while burst < TAB_MAX_BURST && *acc >= TAB_CHUNK {
                emits.push(e);
                *acc -= TAB_CHUNK;
                burst += 1;
                injected = true;
            }
        }

        for (acc, sign) in [(&mut self.acc_zi, 1), (&mut self.acc_zo, -1)] {
            let mut burst = 0;
            while burst < WHEEL_MAX_BURST && *acc >= WHEEL_CHUNK {
                emits.push(Emit::Zoom(sign * chunk));
                *acc -= WHEEL_CHUNK;
                burst += 1;
                injected = true;
            }
        }

        for (i, acc) in self.acc_keys.iter_mut().enumerate() {
            let Action::Keys(c) = g[i] else {
                *acc = 0.0;
                continue;
            };
            let mut burst = 0;
            while burst < TAB_MAX_BURST && *acc >= TAB_CHUNK {
                emits.push(Emit::Keys(c));
                *acc -= TAB_CHUNK;
                burst += 1;
                injected = true;
            }
        }

        let mut burst = 0;
        while burst < VOLUME_MAX_BURST && self.acc_vol.abs() >= VOLUME_CHUNK {
            if self.acc_vol > 0.0 {
                emits.push(Emit::VolumeUp);
                self.acc_vol -= VOLUME_CHUNK;
            } else {
                emits.push(Emit::VolumeDown);
                self.acc_vol += VOLUME_CHUNK;
            }
            burst += 1;
            injected = true;
        }

        let mut burst = 0;
        while burst < WHEEL_MAX_BURST && self.acc_v.abs() >= WHEEL_CHUNK {
            if self.acc_v < 0.0 {
                emits.push(wheel(chunk, false, self.v_mods)); // north → wheel up
                self.acc_v += WHEEL_CHUNK;
            } else {
                emits.push(wheel(-chunk, false, self.v_mods));
                self.acc_v -= WHEEL_CHUNK;
            }
            burst += 1;
            injected = true;
        }

        Outcome { emits, lock: injected || feeding }
    }
}

fn wheel(v: i32, horizontal: bool, mods: u8) -> Emit {
    match (mods, horizontal) {
        (0, false) => Emit::Wheel(v),
        (0, true) => Emit::HWheel(v),
        (m, h) => Emit::ModWheel(v, h, m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(p: &Profile, seq: &[(bool, i32, i32)]) -> Vec<Emit> {
        run_n(p, seq, 10)
    }

    fn run_n(p: &Profile, seq: &[(bool, i32, i32)], n: usize) -> Vec<Emit> {
        let mut e = GestureEngine::default();
        let mut t = 1.0;
        let mut out = vec![];
        for _ in 0..n {
            for &(sec, dx, dy) in seq {
                t += 0.004;
                out.extend(e.process(t, sec, dx, dy, p).emits);
            }
        }
        out
    }

    fn merged() -> Profile {
        Profile::default_for_slot(0)
    }

    #[test]
    fn both_north_scrolls_up() {
        let out = run(&merged(), &[(false, 0, -10), (true, 0, -10)]);
        assert!(out.iter().any(|e| matches!(e, Emit::Wheel(v) if *v > 0)), "{out:?}");
        assert!(!out.iter().any(|e| matches!(e, Emit::Wheel(v) if *v < 0)));
    }

    #[test]
    fn both_south_scrolls_down() {
        let out = run(&merged(), &[(false, 0, 10), (true, 0, 10)]);
        assert!(out.iter().any(|e| matches!(e, Emit::Wheel(v) if *v < 0)), "{out:?}");
    }

    #[test]
    fn single_mouse_does_nothing() {
        let out = run(&merged(), &[(false, 0, -10), (false, 5, -10)]);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn pull_zooms_in_pinch_zooms_out() {
        // pull: secondary west, primary east
        let out = run(&merged(), &[(false, 10, 0), (true, -10, 0)]);
        assert!(out.iter().any(|e| matches!(e, Emit::Zoom(v) if *v > 0)), "{out:?}");
        let out = run(&merged(), &[(false, -10, 0), (true, 10, 0)]);
        assert!(out.iter().any(|e| matches!(e, Emit::Zoom(v) if *v < 0)), "{out:?}");
    }

    #[test]
    fn shear_toggles_split_once_with_cooldown() {
        // secondary north, primary south
        let out = run(&merged(), &[(false, 0, 10), (true, 0, -10)]);
        assert_eq!(out.iter().filter(|e| **e == Emit::SplitMerge).count(), 1, "{out:?}");
    }

    #[test]
    fn east_north_volume_up() {
        // secondary east, primary north
        let out = run(&merged(), &[(true, 10, 0), (false, 0, -10)]);
        assert!(out.contains(&Emit::VolumeUp), "{out:?}");
    }

    #[test]
    fn north_east_tab_right() {
        // secondary north, primary east
        let out = run_n(&merged(), &[(true, 0, -10), (false, 10, 0)], 30);
        assert!(out.contains(&Emit::TabRight), "{out:?}");
    }

    #[test]
    fn split_profile_east_east_warps_first() {
        let out = run(&Profile::default_for_slot(1), &[(false, 10, 0), (true, 10, 0)]);
        assert_eq!(out, vec![Emit::WarpFirst]);
    }

    #[test]
    fn suppressed_after_profile_change() {
        let p = merged();
        let mut e = GestureEngine::default();
        e.profile_changed(1.0, 1000);
        let mut out = vec![];
        let mut t = 1.0;
        for _ in 0..20 {
            t += 0.004;
            out.extend(e.process(t, false, 0, -10, &p).emits);
            out.extend(e.process(t, true, 0, -10, &p).emits);
        }
        assert!(out.is_empty());
    }

    #[test]
    fn diagonal_does_not_scroll_with_tight_aim() {
        let out = run(&Profile::default_for_slot(1), &[(false, 9, -10), (true, 9, -10)]);
        assert!(out.is_empty(), "{out:?}");
    }
}
