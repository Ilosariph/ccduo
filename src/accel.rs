//! Pointer acceleration for grabbed mice. A grab bypasses compositor and kernel accel (e.g.
//! yeetmouse, an input handler: the grabbing client gets the raw events), so ccduo applies its
//! own curve. The math is the yeetmouse/RawAccel "jump" curve (f64 instead of Q32.32; no carry,
//! ccduo keeps sub-pixel positions), so the same numbers give the same feel.

use serde::{Deserialize, Serialize};

const EXP_ARG_THRESHOLD: f64 = 16.0;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Constant multiplier (`sensitivity`); raw counts at 1.0.
    #[default]
    None,
    /// Sigmoid step from 1× to `acceleration`× around `midpoint` (counts/ms).
    Jump,
}

/// `[accel]` config section (names follow yeetmouse).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Params {
    pub mode: Mode,
    /// Final multiplier.
    pub sensitivity: f64,
    /// Y sensitivity relative to X.
    pub ratio_yx: f64,
    /// Applied to counts before everything (DPI adjust).
    pub pre_scale: f64,
    /// Max input speed (counts/ms), 0 = none.
    pub input_cap: f64,
    /// Max multiplier, 0 = none.
    pub output_cap: f64,
    /// Subtracted from input speed.
    pub offset: f64,
    /// Jump: multiplier reached above the midpoint.
    pub acceleration: f64,
    /// Jump: input speed (counts/ms) of the step.
    pub midpoint: f64,
    /// Jump: smoothness of the step (yeetmouse "Exponent").
    pub smoothness: f64,
    /// Jump: use the smoothed (integrated) curve.
    pub smoothing: bool,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            mode: Mode::None,
            sensitivity: 1.0,
            ratio_yx: 1.0,
            pre_scale: 1.0,
            input_cap: 0.0,
            output_cap: 0.0,
            offset: 0.0,
            acceleration: 1.0,
            midpoint: 1.0,
            smoothness: 1.0,
            smoothing: true,
        }
    }
}

impl Params {
    /// No-op curve (skip the math).
    pub fn is_identity(&self) -> bool {
        self.mode == Mode::None
            && self.sensitivity == 1.0
            && self.ratio_yx == 1.0
            && self.pre_scale == 1.0
            && (self.output_cap == 0.0 || self.output_cap >= 1.0)
    }
}

/// Precomputed curve.
#[derive(Debug, Clone)]
pub struct Curve {
    p: Params,
    /// Jump: 2π / (smoothness · midpoint), 0 = hard step.
    r: f64,
    /// Jump: smoothed "integral" at 0.
    c0: f64,
    at_zero: f64,
}

impl Curve {
    pub fn new(mut p: Params) -> Curve {
        if p.mode == Mode::Jump && p.midpoint <= 0.0 {
            log::warn!("accel: jump needs midpoint > 0, using none");
            p.mode = Mode::None;
        }
        let mut c = Curve { r: 0.0, c0: 1.0, at_zero: 1.0, p };
        if c.p.mode == Mode::Jump {
            let smooth_inv = c.p.smoothness * c.p.midpoint;
            c.r = if smooth_inv < 1.0 { 0.0 } else { std::f64::consts::TAU / smooth_inv };
            let rm = c.r * c.p.midpoint;
            let a1 = c.p.acceleration - 1.0;
            c.c0 = if c.r == 0.0 {
                1.0
            } else if rm < EXP_ARG_THRESHOLD {
                a1 * (1.0 + rm.exp()).ln() / c.r
            } else {
                a1 * rm / c.r
            };
            c.at_zero = c.jump(0.001);
        }
        c
    }

    pub fn params(&self) -> &Params {
        &self.p
    }

    fn jump(&self, speed: f64) -> f64 {
        if speed <= 0.0 {
            return 1.0;
        }
        let p = &self.p;
        let a1 = p.acceleration - 1.0;
        let exp_arg = self.r * (p.midpoint - speed);
        if p.smoothing {
            if self.r != 0.0 {
                let ln = if exp_arg > EXP_ARG_THRESHOLD { exp_arg } else { (1.0 + exp_arg.exp()).ln() };
                let integral = a1 * (speed + ln / self.r);
                (integral - self.c0) / speed + 1.0
            } else if speed <= p.midpoint {
                1.0
            } else {
                a1 * (speed - p.midpoint) / speed + 1.0
            }
        } else if self.r != 0.0 {
            a1 / (1.0 + exp_arg.exp()) + 1.0
        } else if speed <= p.midpoint {
            1.0
        } else {
            a1 + 1.0
        }
    }

    /// Multipliers (x, y) for a packet of (dx, dy) counts arriving `dt_ms` after the previous.
    pub fn gain(&self, dx: i32, dy: i32, dt_ms: f64) -> (f64, f64) {
        let p = &self.p;
        let ms = dt_ms.min(100.0);
        let (x, y) = (dx as f64 * p.pre_scale, dy as f64 * p.pre_scale);
        let mut speed = if ms > 0.0 { x.hypot(y) / ms } else { 0.0 };
        if p.input_cap > 0.0 {
            speed = speed.min(p.input_cap);
        }
        speed -= p.offset;
        let mut k = if speed > 0.0 {
            match p.mode {
                Mode::Jump => self.jump(speed),
                Mode::None => 1.0,
            }
        } else {
            self.at_zero
        };
        k *= p.sensitivity;
        let mut ky = k * p.ratio_yx;
        if p.output_cap > 0.0 {
            k = k.min(p.output_cap);
            ky = ky.min(p.output_cap);
        }
        (k * p.pre_scale, ky * p.pre_scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jump() -> Curve {
        Curve::new(Params {
            mode: Mode::Jump,
            sensitivity: 0.257,
            acceleration: 7.07,
            midpoint: 3.63,
            smoothness: 1.0,
            ..Params::default()
        })
    }

    #[test]
    fn jump_slow_is_sensitivity_fast_approaches_accel() {
        let c = jump();
        let slow = c.gain(1, 0, 8.0).0; // 0.125 counts/ms
        assert!((slow - 0.257).abs() < 0.03, "{slow}");
        let fast = c.gain(200, 0, 1.0).0; // 200 counts/ms
        assert!(fast > 0.257 * 6.0 && fast < 0.257 * 7.07, "{fast}");
        // Monotonic.
        let mid = c.gain(5, 0, 1.0).0;
        assert!(slow < mid && mid < fast);
    }

    #[test]
    fn none_is_sensitivity() {
        let c = Curve::new(Params { sensitivity: 0.5, ..Params::default() });
        assert_eq!(c.gain(10, 3, 1.0), (0.5, 0.5));
    }
}
