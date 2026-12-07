//! Mode/pointer state machine (split/merge, pins, warps, 2nd-cursor clicks).
//! Pure: produces `Cmd`s that the Wayland/uinput side executes.

use crate::config::{profile_idx, Config, Profile, MAX_PCT, MIN_PCT};
use crate::gestures::{Emit, GestureEngine};

const MOVE_LOCK_S: f64 = 0.10;
/// 2nd-cursor movement (px) that turns a held-back click into a drag.
const CLICK_SLOP: f64 = 4.0;

/// 2nd-cursor press held back until release (→ atomic click) or hold/move (→ drag).
#[derive(Debug, Clone, Copy)]
struct PendingClick {
    code: u32,
    at: (f64, f64),
    deadline: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Primary,
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Btn {
    Left,
    Right,
    Middle,
}

impl Btn {
    pub fn code(self) -> u32 {
        match self {
            Btn::Left => 0x110,
            Btn::Right => 0x111,
            Btn::Middle => 0x112,
        }
    }
    pub fn parse(s: &str) -> Option<Btn> {
        match s {
            "left" => Some(Btn::Left),
            "right" => Some(Btn::Right),
            "middle" => Some(Btn::Middle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Move the real cursor (layout logical coords).
    MoveTo(f64, f64),
    /// Linux button code, pressed.
    Button(u32, bool),
    /// Gesture output to inject.
    Emit(Emit),
    /// 2nd cursor position (None = hidden).
    Ghost(Option<(f64, f64)>),
    /// Ring shockwave at point (split/merge/pin/warp FX).
    Ring(f64, f64),
}

/// Rectangles (x, y, w, h) of outputs in logical layout coords.
pub type Layout = Vec<(f64, f64, f64, f64)>;

pub struct Core {
    pub split: bool,
    pub shift: bool,
    pub p_pri: (f64, f64),
    pub p_sec: (f64, f64),
    pin_pri: Option<(f64, f64)>, // "4th cursor"
    pin_sec: Option<(f64, f64)>, // "3rd cursor"
    pub has_secondary: bool,
    engine: GestureEngine,
    lock_until: f64,
    lock_anchor: Option<((f64, f64), (f64, f64))>,
    /// 2nd-cursor click/drag: buttons held + primary pos to restore (None in merged).
    drag_held: Vec<u32>,
    drag_restore: Option<(f64, f64)>,
    drag_active: bool,
    pending: Option<PendingClick>,
    pub layout: Layout,
    cfg: Config,
    buttons_at_ghost: bool,
    out: Vec<Cmd>,
}

fn scale(d: i32, pct: i32) -> f64 {
    if d == 0 {
        return 0.0;
    }
    let p = pct.clamp(MIN_PCT, MAX_PCT) as f64;
    // Keep sub-pixel precision; upstream rounds with min step 1, we keep fractions.
    d as f64 * p / 100.0
}

impl Core {
    pub fn new(cfg: Config) -> Core {
        let buttons_at_ghost = cfg.devices.secondary_buttons_at_ghost;
        Core {
            split: false,
            shift: false,
            p_pri: (0.0, 0.0),
            p_sec: (0.0, 0.0),
            pin_pri: None,
            pin_sec: None,
            has_secondary: false,
            engine: GestureEngine::default(),
            lock_until: 0.0,
            lock_anchor: None,
            drag_held: vec![],
            drag_restore: None,
            drag_active: false,
            pending: None,
            layout: vec![],
            cfg,
            buttons_at_ghost,
            out: vec![],
        }
    }

    pub fn set_config(&mut self, cfg: Config) {
        self.buttons_at_ghost = cfg.devices.secondary_buttons_at_ghost;
        self.cfg = cfg;
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn profile_idx(&self) -> usize {
        profile_idx(self.split, self.shift)
    }

    pub fn profile(&self) -> &Profile {
        &self.cfg.profiles[self.profile_idx()]
    }

    pub fn take(&mut self) -> Vec<Cmd> {
        std::mem::take(&mut self.out)
    }

    pub fn ring_enabled(&self) -> bool {
        self.profile().ring_animations
    }

    fn ring(&mut self, p: (f64, f64)) {
        if self.ring_enabled() {
            self.out.push(Cmd::Ring(p.0, p.1));
        }
    }

    /// Clamp into the output containing `p`, else into the output containing `prev`.
    pub fn clamp(&self, prev: (f64, f64), p: (f64, f64)) -> (f64, f64) {
        if self.layout.is_empty() {
            return p;
        }
        let inside = |r: &(f64, f64, f64, f64), q: (f64, f64)| {
            q.0 >= r.0 && q.0 < r.0 + r.2 && q.1 >= r.1 && q.1 < r.1 + r.3
        };
        if self.layout.iter().any(|r| inside(r, p)) {
            return p;
        }
        let r = self
            .layout
            .iter()
            .find(|r| inside(r, prev))
            .unwrap_or(&self.layout[0]);
        (p.0.clamp(r.0, r.0 + r.2 - 0.001), p.1.clamp(r.1, r.1 + r.3 - 0.001))
    }

    pub fn center(&self) -> (f64, f64) {
        self.layout
            .first()
            .map(|r| (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0))
            .unwrap_or((0.0, 0.0))
    }

    fn move_pri(&mut self, p: (f64, f64)) {
        self.p_pri = p;
        self.out.push(Cmd::MoveTo(p.0, p.1));
    }

    fn sync_ghost(&mut self) {
        let g = if self.split && self.has_secondary { Some(self.p_sec) } else { None };
        self.out.push(Cmd::Ghost(g));
    }

    fn lock_active(&self, now: f64) -> bool {
        now < self.lock_until
    }

    // --- mode changes -------------------------------------------------------

    fn profile_switched(&mut self, now: f64) {
        let ms = self.profile().profile_gesture_cooldown_ms;
        self.engine.profile_changed(now, ms);
    }

    pub fn set_split(&mut self, now: f64, split: bool) {
        if split == self.split {
            return;
        }
        self.split = split;
        log::info!("{}", if split { "split" } else { "merged" });
        self.profile_switched(now);
        if split {
            self.p_sec = self.p_pri;
        }
        self.ring(self.p_pri);
        self.sync_ghost();
    }

    pub fn set_shift(&mut self, now: f64, shift: bool) {
        if shift == self.shift {
            return;
        }
        self.shift = shift;
        self.profile_switched(now);
    }

    pub fn warp_first(&mut self, now: f64) {
        if self.split {
            let p = self.p_pri;
            self.move_pri(p);
            self.p_sec = p;
            self.set_split(now, false);
        } else if let Some(p) = self.pin_pri {
            self.move_pri(p);
            self.ring(p);
        }
    }

    pub fn warp_second(&mut self, now: f64) {
        if self.split {
            let p = self.p_sec;
            self.move_pri(p);
            self.set_split(now, false);
        } else if let Some(p) = self.pin_sec {
            self.move_pri(p);
            self.ring(p);
        }
    }

    /// Move the real cursor (primary) to an absolute layout point.
    pub fn move_to(&mut self, p: (f64, f64)) {
        let p = self.clamp(self.p_pri, p);
        self.move_pri(p);
    }

    pub fn pin_first(&mut self) {
        self.pin_pri = Some(self.p_pri);
        self.ring(self.p_pri);
    }

    pub fn pin_second(&mut self) {
        let p = if self.split { self.p_sec } else { self.p_pri };
        self.pin_sec = Some(p);
        self.ring(p);
    }

    // --- 2nd-cursor button (upstream "2nd left/right/middle click") ----------

    pub fn second_button(&mut self, now: f64, code: u32, pressed: bool) {
        let at_ghost = self.split && self.has_secondary;
        if pressed {
            if self.drag_held.contains(&code) || self.pending.is_some_and(|p| p.code == code) {
                return;
            }
            // Second button while one is held back → it's a chord/drag after all.
            self.commit_pending();
            if self.drag_held.is_empty() {
                let hold = self.cfg.devices.ghost_click_hold_ms;
                if at_ghost && hold > 0 {
                    self.pending = Some(PendingClick {
                        code,
                        at: self.p_sec,
                        deadline: now + hold as f64 / 1000.0,
                    });
                    return;
                }
                self.drag_active = true;
                if at_ghost {
                    self.drag_restore = Some(self.p_pri);
                    let s = self.p_sec;
                    self.move_pri(s);
                } else {
                    self.drag_restore = None;
                }
            }
            self.drag_held.push(code);
            self.out.push(Cmd::Button(code, true));
        } else {
            if let Some(p) = self.pending.filter(|p| p.code == code) {
                // Quick click: whole round trip in one batch.
                self.pending = None;
                let restore = self.p_pri;
                self.out.push(Cmd::MoveTo(p.at.0, p.at.1));
                self.out.push(Cmd::Button(code, true));
                self.out.push(Cmd::Button(code, false));
                self.move_pri(restore);
                return;
            }
            let Some(i) = self.drag_held.iter().position(|c| *c == code) else {
                return;
            };
            self.drag_held.remove(i);
            self.out.push(Cmd::Button(code, false));
            if self.drag_held.is_empty() {
                self.drag_active = false;
                if let Some(r) = self.drag_restore.take() {
                    self.move_pri(r);
                }
                self.sync_ghost();
            }
        }
    }

    /// Turn a held-back 2nd-cursor press into a real press at its press point (→ drag;
    /// further 2nd-cursor motion moves the real cursor along).
    fn commit_pending(&mut self) {
        let Some(p) = self.pending.take() else { return };
        self.drag_active = true;
        self.drag_restore = Some(self.p_pri);
        self.move_pri(p.at);
        self.drag_held.push(p.code);
        self.out.push(Cmd::Button(p.code, true));
    }

    /// Deadline (core time, s) at which `tick` must run, if a click is held back.
    pub fn pending_deadline(&self) -> Option<f64> {
        self.pending.map(|p| p.deadline)
    }

    pub fn tick(&mut self, now: f64) {
        if self.pending.is_some_and(|p| now >= p.deadline) {
            self.commit_pending();
        }
    }

    pub fn release_all(&mut self) {
        self.pending = None;
        for c in std::mem::take(&mut self.drag_held) {
            self.out.push(Cmd::Button(c, false));
        }
        self.drag_active = false;
        self.drag_restore = None;
    }

    // --- device input ---------------------------------------------------------

    pub fn on_button(&mut self, now: f64, role: Role, code: u32, pressed: bool) {
        if role == Role::Secondary && self.split && self.buttons_at_ghost && self.has_secondary {
            self.second_button(now, code, pressed);
            return;
        }
        let pend = self.pending.is_some_and(|p| p.code == code);
        if (self.drag_held.contains(&code) || pend) && !pressed {
            // Released through the other device: finish the ghost drag cleanly.
            self.second_button(now, code, false);
            return;
        }
        self.out.push(Cmd::Button(code, pressed));
    }

    /// An un-grabbed mouse moved the real cursor by (dx, dy) itself (flat accel assumed).
    pub fn on_follow(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let d = (dx as f64, dy as f64);
        if let Some(r) = self.drag_restore {
            // Ghost drag owns the real cursor; move where it returns to instead.
            self.drag_restore = Some(self.clamp(r, (r.0 + d.0, r.1 + d.1)));
            return;
        }
        self.p_pri = self.clamp(self.p_pri, (self.p_pri.0 + d.0, self.p_pri.1 + d.1));
    }

    #[cfg(test)]
    pub fn on_motion(&mut self, now: f64, role: Role, dx: i32, dy: i32) {
        self.on_motion_gain(now, role, dx, dy, (1.0, 1.0));
    }

    /// `gain`: pointer acceleration multipliers (x, y); gestures still see raw counts.
    pub fn on_motion_gain(&mut self, now: f64, role: Role, dx: i32, dy: i32, gain: (f64, f64)) {
        if dx == 0 && dy == 0 {
            return;
        }
        let is_sec = role == Role::Secondary;
        if self.has_secondary {
            let profile = self.cfg.profiles[self.profile_idx()].clone();
            let o = self.engine.process(now, is_sec, dx, dy, &profile);
            for e in o.emits {
                match e {
                    Emit::SplitMerge => self.set_split(now, !self.split),
                    Emit::WarpFirst => self.warp_first(now),
                    Emit::WarpSecond => self.warp_second(now),
                    other => self.out.push(Cmd::Emit(other)),
                }
            }
            if o.lock {
                if !self.lock_active(now) {
                    self.lock_anchor = Some((self.p_pri, self.p_sec));
                }
                self.lock_until = self.lock_until.max(now + MOVE_LOCK_S);
            }
            if self.lock_active(now) {
                if let Some((a_pri, a_sec)) = self.lock_anchor {
                    if a_pri != self.p_pri {
                        self.move_pri(a_pri);
                    }
                    if self.split && a_sec != self.p_sec {
                        self.p_sec = a_sec;
                        self.sync_ghost();
                    }
                }
                return;
            }
        }

        let p = self.profile();
        let pct = if is_sec { p.move_secondary_pct } else { p.move_primary_pct };
        let (fx, fy) = (scale(dx, pct) * gain.0, scale(dy, pct) * gain.1);

        if self.split && self.has_secondary {
            if is_sec {
                let n = self.clamp(self.p_sec, (self.p_sec.0 + fx, self.p_sec.1 + fy));
                self.p_sec = n;
                if self.pending.is_some_and(|p| (n.0 - p.at.0).hypot(n.1 - p.at.1) > CLICK_SLOP) {
                    self.commit_pending();
                }
                if self.drag_active && self.drag_restore.is_some() {
                    self.move_pri(n);
                }
                self.sync_ghost();
            } else {
                if self.drag_active && self.drag_restore.is_some() {
                    return;
                }
                let n = self.clamp(self.p_pri, (self.p_pri.0 + fx, self.p_pri.1 + fy));
                self.move_pri(n);
            }
            return;
        }
        let n = self.clamp(self.p_pri, (self.p_pri.0 + fx, self.p_pri.1 + fy));
        self.move_pri(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core() -> Core {
        let mut c = Core::new(Config::default());
        c.layout = vec![(0.0, 0.0, 1000.0, 1000.0), (1000.0, 0.0, 500.0, 500.0)];
        c.p_pri = (100.0, 100.0);
        c.has_secondary = true;
        c
    }

    #[test]
    fn merged_secondary_half_speed() {
        let mut c = core();
        c.on_motion(1.0, Role::Secondary, 10, 0);
        assert_eq!(c.p_pri, (105.0, 100.0));
    }

    #[test]
    fn clamp_into_gap_stays_on_prev_output() {
        let c = core();
        assert_eq!(c.clamp((1200.0, 100.0), (1200.0, 700.0)).0, 1200.0);
        assert!(c.clamp((1200.0, 100.0), (1200.0, 700.0)).1 < 500.0);
    }

    #[test]
    fn split_moves_independently_and_ghost_drag_restores() {
        let mut c = core();
        c.set_split(1.0, true);
        c.on_motion(2.0, Role::Secondary, 50, 0);
        assert_eq!(c.p_pri, (100.0, 100.0));
        assert_eq!(c.p_sec, (150.0, 100.0));
        c.take();
        c.on_button(2.0, Role::Secondary, 0x110, true);
        // Held back: nothing yet.
        assert!(c.take().is_empty());
        assert_eq!(c.p_pri, (100.0, 100.0));
        // Moving past the slop starts the drag at the press point.
        c.on_motion(2.1, Role::Secondary, 20, 0);
        assert_eq!(c.p_pri, c.p_sec);
        let cmds = c.take();
        assert_eq!(cmds[0], Cmd::MoveTo(150.0, 100.0));
        assert_eq!(cmds[1], Cmd::Button(0x110, true));
        c.on_button(2.2, Role::Secondary, 0x110, false);
        assert_eq!(c.p_pri, (100.0, 100.0));
        assert!(c.take().contains(&Cmd::Button(0x110, false)));
    }

    #[test]
    fn quick_ghost_click_is_one_batch() {
        let mut c = core();
        c.set_split(1.0, true);
        c.on_motion(2.0, Role::Secondary, 50, 0);
        c.take();
        c.on_button(3.0, Role::Secondary, 0x110, true);
        c.on_motion(3.05, Role::Secondary, 2, 0); // jitter within slop
        c.tick(3.1);
        c.on_button(3.1, Role::Secondary, 0x110, false);
        let cmds: Vec<_> = c.take().into_iter().filter(|c| !matches!(c, Cmd::Ghost(_))).collect();
        assert_eq!(
            cmds,
            vec![
                Cmd::MoveTo(150.0, 100.0),
                Cmd::Button(0x110, true),
                Cmd::Button(0x110, false),
                Cmd::MoveTo(100.0, 100.0),
            ]
        );
    }

    #[test]
    fn held_ghost_click_becomes_press_after_deadline() {
        let mut c = core();
        c.set_split(1.0, true);
        c.take();
        c.on_button(3.0, Role::Secondary, 0x111, true);
        assert_eq!(c.pending_deadline(), Some(3.25));
        c.tick(3.3);
        assert!(c.take().contains(&Cmd::Button(0x111, true)));
        c.on_button(3.5, Role::Secondary, 0x111, false);
        assert!(c.take().contains(&Cmd::Button(0x111, false)));
    }

    #[test]
    fn follow_tracks_without_moving() {
        let mut c = core();
        c.take();
        c.on_follow(30, -20);
        assert_eq!(c.p_pri, (130.0, 80.0));
        assert!(c.take().is_empty());
        c.on_motion(1.0, Role::Primary, 10, 0);
        assert_eq!(c.take(), vec![Cmd::MoveTo(140.0, 80.0)]);
    }

    #[test]
    fn warp_second_merges_at_ghost() {
        let mut c = core();
        c.set_split(1.0, true);
        c.on_motion(2.0, Role::Secondary, 50, 50);
        c.warp_second(3.0);
        assert!(!c.split);
        assert_eq!(c.p_pri, (150.0, 150.0));
    }

    #[test]
    fn pins_in_merged() {
        let mut c = core();
        c.pin_first();
        c.on_motion(1.0, Role::Primary, 100, 0);
        c.warp_first(2.0);
        assert_eq!(c.p_pri, (100.0, 100.0));
    }
}
