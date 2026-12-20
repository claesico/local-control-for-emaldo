// SPDX-License-Identifier: GPL-3.0-only
//
// Per-task energy metering for balancing settlement and verification.
// Integrates measured battery power by the trapezoidal rule (the same method
// the vendor's `balancingcollector.trapezoidWh` uses for mFRR), and tracks
// how much of the contracted energy/power window was actually delivered.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskMetering {
    /// Last unix timestamp (seconds, float for sub-second ticks) integrated.
    #[serde(default)]
    pub last_ts: f64,
    /// Net measured battery energy while activated, Wh (+ = charged).
    #[serde(default)]
    pub measured_wh: f64,
    /// Net commanded balancing energy while activated, Wh (+ = charged).
    #[serde(default)]
    pub commanded_wh: f64,
    /// Absolute energy throughput (charge + discharge magnitude), Wh — the
    /// figure that drives battery wear and gross mFRR settlement volume.
    #[serde(default)]
    pub throughput_wh: f64,
    /// Seconds spent in the `Activated` state.
    #[serde(default)]
    pub activated_secs: f64,
    /// Seconds in `Activated` where the measured battery power followed the
    /// commanded direction within tolerance (`on_target_secs / activated_secs`
    /// is the availability ratio).
    #[serde(default)]
    pub on_target_secs: f64,
    /// Inverter standby DC draw (W) captured at the 0 W start of activation,
    /// subtracted from measured DC power for the on-target check so standby
    /// overhead and conversion loss don't look like missed delivery.
    #[serde(default)]
    pub baseline_w: f64,
    #[serde(default)]
    pub baseline_set: bool,
    /// Previous (measured_w, commanded_w) sample for the trapezoid; runtime only.
    #[serde(skip)]
    prev: (f64, f64),
}

impl TaskMetering {
    /// Integrate one sample. `measured_w` is CAN BMS battery power
    /// (+ = charge), `commanded_w` is the balancing setpoint (+ = charge).
    /// Non-finite or out-of-order samples reset the baseline without adding
    /// energy, so a clock step or restart never injects a huge Wh spike.
    pub fn sample(&mut self, ts: f64, measured_w: f64, commanded_w: f64, tolerance_w: f64) {
        if !ts.is_finite() || !measured_w.is_finite() || !commanded_w.is_finite() {
            self.last_ts = ts;
            return;
        }
        if self.last_ts > 0.0 && ts <= self.last_ts {
            // Duplicate or out-of-order sample: keep the last valid baseline.
            return;
        }
        if !self.baseline_set {
            // Capture inverter standby draw while the activation ramp is still
            // at ~0 W; if metering starts mid-ramp, assume no standby offset.
            self.baseline_w = if commanded_w.abs() < 25.0 {
                measured_w
            } else {
                0.0
            };
            self.baseline_set = true;
        }
        if self.last_ts > 0.0 {
            let dt = (ts - self.last_ts).min(300.0); // cap gaps at 5 min
            let hours = dt / 3600.0;
            let avg_meas = 0.5 * (self.prev.0 + measured_w);
            let avg_cmd = 0.5 * (self.prev.1 + commanded_w);
            self.measured_wh += avg_meas * hours;
            self.commanded_wh += avg_cmd * hours;
            self.throughput_wh += 0.5 * (self.prev.0.abs() + measured_w.abs()) * hours;
            self.activated_secs += dt;
            let tol = tolerance_w.max(100.0);
            let tracked_w = measured_w - self.baseline_w;
            if commanded_w.abs() < 25.0 || (tracked_w - commanded_w).abs() <= tol {
                self.on_target_secs += dt;
            }
        }
        self.last_ts = ts;
        self.prev = (measured_w, commanded_w);
    }

    pub fn availability(&self) -> Option<f64> {
        if self.activated_secs < 1.0 {
            None
        } else {
            Some((self.on_target_secs / self.activated_secs).clamp(0.0, 1.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trapezoid_integrates_a_ramp_and_reset_does_not_spike() {
        let mut m = TaskMetering::default();
        // Baseline sample at t=100: 0 W.
        m.sample(100.0, 0.0, 0.0, 100.0);
        assert_eq!(m.activated_secs, 0.0);
        // Ramp 0 -> 2000 W over 60 s: average 1000 W * 60/3600 h = 16.667 Wh.
        m.sample(160.0, 2000.0, 2000.0, 100.0);
        assert!((m.measured_wh - 16.6667).abs() < 1e-3, "{}", m.measured_wh);
        assert_eq!(m.activated_secs, 60.0);
        assert_eq!(m.availability(), Some(1.0));
        // Backwards clock / duplicate timestamp adds nothing.
        m.sample(150.0, 5000.0, 5000.0, 100.0);
        assert!((m.measured_wh - 16.6667).abs() < 1e-3);
        // A long gap (restart) is capped at 300 s.
        m.sample(1000.0, 2000.0, 2000.0, 100.0);
        assert_eq!(m.activated_secs, 360.0);
        assert!((m.measured_wh - (16.6667 + 2000.0 * 300.0 / 3600.0)).abs() < 1e-3);
    }

    #[test]
    fn off_target_samples_lower_availability() {
        let mut m = TaskMetering::default();
        m.sample(10.0, 1000.0, 1000.0, 100.0);
        m.sample(20.0, 1000.0, 1000.0, 100.0); // on target
        m.sample(30.0, -500.0, 1000.0, 100.0); // wrong direction
        assert!((m.availability().unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn availability_subtracts_inverter_standby_baseline() {
        let mut m = TaskMetering::default();
        // Activation starts at 0 W with -120 W inverter standby draw.
        m.sample(10.0, -120.0, 0.0, 150.0);
        // -1000 W AC command draws -1200 W DC (standby + conversion loss):
        // 200 W above the AC setpoint, but only 80 W above standby-adjusted.
        m.sample(20.0, -1200.0, -1000.0, 150.0);
        m.sample(30.0, -1205.0, -1000.0, 150.0);
        assert_eq!(m.baseline_w, -120.0);
        assert!((m.availability().unwrap() - 1.0).abs() < 1e-9);
    }
}
