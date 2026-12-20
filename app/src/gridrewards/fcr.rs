// SPDX-License-Identifier: GPL-3.0-only
//
// Frequency-to-power curves (FCR-N, FCR-D Up/Down/Complex), mFRR ramp curves,
// and synthetic grid-frequency profiles for prequalification rehearsal.
//
// Curve parameters recovered from the vendor firmware
// (`NFcrEntity.calcNormalActivatePower` @ 0x5b6530, `DUpFcrEntity` @ 0x5b59e8,
// `DDownFcrEntity` @ 0x5b4ea8, `frr/const.NewGridFreq` @ 0x4bbabc):
//   * FCR-N:     symmetric linear droop across 49.9–50.1 Hz (±0.1 Hz band).
//   * FCR-D Up:  starts below 49.9 Hz, full discharge at 49.5 Hz (0.4 Hz slope).
//   * FCR-D Down: starts above 50.1 Hz, full charge at 50.5 Hz (0.4 Hz slope).
//
// Sign convention: `lce` uses **+ = charge, − = discharge** (the vendor's
// internal hermes entities use the opposite sign and negate at the register
// boundary; see `docs/REGISTERS.md` 0x0FB6).

use serde::{Deserialize, Serialize};

use crate::gridrewards::types::{FcrKind, Task};

pub const NOMINAL_HZ: f64 = 50.0;
pub const FCR_N_BAND_HZ: f64 = 0.1;
pub const FCR_D_UP_THRESHOLD_HZ: f64 = 49.9;
pub const FCR_D_DOWN_THRESHOLD_HZ: f64 = 50.1;
pub const FCR_D_SLOPE_HZ: f64 = 0.4;

/// FCR-N power (+ = charge) at `freq_hz` for symmetric `capacity_w`.
/// `deadband_hz` (0.0..0.09) is the zero-response half-band around 50.00 Hz
/// (e.g. 0.05 Hz gives the 49.95–50.05 Hz deadband from `NewGridFreq`).
pub fn fcr_n_power(freq_hz: f64, capacity_w: i32, deadband_hz: f64) -> i32 {
    if !freq_hz.is_finite() || capacity_w <= 0 {
        return 0;
    }
    let db = deadband_hz.clamp(0.0, FCR_N_BAND_HZ - 0.01);
    let span = FCR_N_BAND_HZ - db;
    let delta = NOMINAL_HZ - freq_hz;
    if delta.abs() <= db {
        return 0;
    }
    let frac = ((delta.abs() - db) / span).min(1.0);
    (delta.signum() * frac * capacity_w as f64).round() as i32
}

/// FCR-D Up power (+ = charge): discharges (negative W) when frequency falls
/// below `FCR_D_UP_THRESHOLD_HZ` (49.9 Hz), saturating at 49.5 Hz.
pub fn fcr_d_up_power(freq_hz: f64, capacity_w: i32) -> i32 {
    if !freq_hz.is_finite() || capacity_w <= 0 || freq_hz >= FCR_D_UP_THRESHOLD_HZ {
        return 0;
    }
    let frac = ((FCR_D_UP_THRESHOLD_HZ - freq_hz) / FCR_D_SLOPE_HZ).min(1.0);
    -(frac * capacity_w as f64).round() as i32
}

/// FCR-D Down power (+ = charge): charges (positive W) when frequency rises
/// above `FCR_D_DOWN_THRESHOLD_HZ` (50.1 Hz), saturating at 50.5 Hz.
pub fn fcr_d_down_power(freq_hz: f64, capacity_w: i32) -> i32 {
    if !freq_hz.is_finite() || capacity_w <= 0 || freq_hz <= FCR_D_DOWN_THRESHOLD_HZ {
        return 0;
    }
    let frac = ((freq_hz - FCR_D_DOWN_THRESHOLD_HZ) / FCR_D_SLOPE_HZ).min(1.0);
    (frac * capacity_w as f64).round() as i32
}

/// FCR-D Complex (Up+Down): independent up/down capacities; at any grid
/// frequency at most one direction is active, so the sum never exceeds the
/// larger of the two reservations.
pub fn fcr_d_complex_power(freq_hz: f64, up_capacity_w: i32, down_capacity_w: i32) -> i32 {
    fcr_d_up_power(freq_hz, up_capacity_w) + fcr_d_down_power(freq_hz, down_capacity_w)
}

/// Stateful FCR-D activation latch with release hysteresis: a product arms
/// when frequency crosses its threshold (49.9 / 50.1 Hz) and stays armed
/// until frequency recovers past `threshold ± hysteresis_hz`, so noise right
/// on the threshold does not chatter the contactors/setpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FcrLatch {
    pub up_armed: bool,
    pub down_armed: bool,
}

impl FcrLatch {
    pub fn update(&mut self, freq_hz: f64, hysteresis_hz: f64) {
        if !freq_hz.is_finite() {
            self.up_armed = false;
            self.down_armed = false;
            return;
        }
        let h = hysteresis_hz.clamp(0.0, 0.1);
        if freq_hz < FCR_D_UP_THRESHOLD_HZ {
            self.up_armed = true;
        } else if freq_hz > FCR_D_UP_THRESHOLD_HZ + h {
            self.up_armed = false;
        }
        if freq_hz > FCR_D_DOWN_THRESHOLD_HZ {
            self.down_armed = true;
        } else if freq_hz < FCR_D_DOWN_THRESHOLD_HZ - h {
            self.down_armed = false;
        }
    }
}

/// Deterministic symmetric dither in `[-amp_w, +amp_w]` (the vendor's
/// `CommonFcrEntity.addRandomPower` equivalent: breaks inverter deadband
/// stiction on FCR-N). Seeded per tick so tests are reproducible.
pub fn dither_w(seed: u64, amp_w: i32) -> i32 {
    if amp_w <= 0 {
        return 0;
    }
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
    let span = (2 * amp_w + 1) as u64;
    (r % span) as i32 - amp_w
}

/// FCR setpoint using the activation latch and optional dither. Dither is
/// only added when the product is capable of both directions (FCR-N), so a
/// one-directional FCR-D product never runs against its contracted sign.
#[allow(clippy::too_many_arguments)]
pub fn fcr_setpoint_latched(
    kind: FcrKind,
    up_w: i32,
    down_w: i32,
    freq_hz: f64,
    deadband_hz: f64,
    latch: &mut FcrLatch,
    hysteresis_hz: f64,
    dither_amp_w: i32,
    seed: u64,
) -> i32 {
    if !kind.is_fcr() || !freq_hz.is_finite() {
        *latch = FcrLatch::default();
        return 0;
    }
    latch.update(freq_hz, hysteresis_hz);
    match kind {
        FcrKind::FcrN => {
            let base = fcr_n_power(freq_hz, up_w, deadband_hz);
            let d = dither_w(seed, dither_amp_w);
            (base + d).clamp(-up_w, up_w)
        }
        FcrKind::FcrDUp if latch.up_armed => fcr_d_up_power(freq_hz, up_w),
        FcrKind::FcrDDown if latch.down_armed => fcr_d_down_power(freq_hz, down_w),
        FcrKind::FcrDComplex => fcr_d_complex_power(
            freq_hz,
            if latch.up_armed { up_w } else { 0 },
            if latch.down_armed { down_w } else { 0 },
        ),
        _ => 0,
    }
}

/// mFRR target power (+ = charge) at `now`: linear ramp-up from
/// `effective_activation()`, hold, linear ramp-down into `end_unix`.
/// `min_step_secs` (> 0) quantises ramp updates so a slow ramp does not
/// outrun the shared write controller's per-register rate limit.
pub fn mfrr_setpoint(task: &Task, now: i64, min_step_secs: i64) -> i32 {
    if !task.kind.is_mfrr() || task.max_power_w <= 0 {
        return 0;
    }
    let target = match task.kind {
        FcrKind::MfrrUp => -task.max_power_w,  // discharge
        FcrKind::MfrrDown => task.max_power_w, // charge
        _ => 0,
    };
    let act = task.effective_activation();
    let end = task.end_unix;
    if now < act || now >= end {
        return 0;
    }
    let step = min_step_secs.max(1);
    let quant = |t: i64| (t / step) * step;

    let up = task.ramp_up_secs as i64;
    if up > 0 && now < act + up {
        let t = quant(now - act).clamp(0, up);
        return (target as f64 * (t as f64 / up as f64)).round() as i32;
    }
    let down = task.ramp_down_secs as i64;
    if down > 0 && now > end - down {
        let remaining = (end - now).clamp(0, down);
        let t = quant(remaining).clamp(0, down);
        return (target as f64 * (t as f64 / down as f64)).round() as i32;
    }
    target
}

/// Synthetic grid-frequency profiles matching the vendor's prequalification
/// providers (`newSineFCRReviewGridConditionProvider`,
/// `newStepFCRReviewGridConditionProvider`, `newRampFCRReviewGridConditionProvider`).
/// Used by tests and the bench harness — never fed to hardware actuation
/// unless an operator explicitly runs a prequalification rehearsal.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "waveform")]
pub enum TestWaveform {
    Sine {
        center_hz: f64,
        amplitude_hz: f64,
        period_secs: f64,
    },
    Step {
        base_hz: f64,
        step_hz: f64,
        period_secs: f64,
        duty_percent: f64,
    },
    Ramp {
        start_hz: f64,
        end_hz: f64,
        duration_secs: f64,
    },
}

impl TestWaveform {
    pub fn frequency_at(&self, elapsed_secs: f64) -> f64 {
        let t = elapsed_secs.max(0.0);
        match *self {
            TestWaveform::Sine {
                center_hz,
                amplitude_hz,
                period_secs,
            } => {
                let p = period_secs.max(0.1);
                center_hz + amplitude_hz * (2.0 * std::f64::consts::PI * t / p).sin()
            }
            TestWaveform::Step {
                base_hz,
                step_hz,
                period_secs,
                duty_percent,
            } => {
                let p = period_secs.max(0.1);
                let phase = (t % p) / p * 100.0;
                if phase < duty_percent.clamp(0.0, 100.0) {
                    base_hz + step_hz
                } else {
                    base_hz
                }
            }
            TestWaveform::Ramp {
                start_hz,
                end_hz,
                duration_secs,
            } => {
                let d = duration_secs.max(0.1);
                let f = (t / d).min(1.0);
                start_hz + (end_hz - start_hz) * f
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcr_n_deadband_and_saturation() {
        // 0.05 Hz deadband: 49.95..50.05 is 0; 49.925 -> +half; 49.90 -> +full.
        assert_eq!(fcr_n_power(50.0, 3000, 0.05), 0);
        assert_eq!(fcr_n_power(50.04, 3000, 0.05), 0);
        assert_eq!(fcr_n_power(49.95, 3000, 0.05), 0);
        assert_eq!(fcr_n_power(49.925, 3000, 0.05), 1500);
        assert_eq!(fcr_n_power(50.075, 3000, 0.05), -1500);
        assert_eq!(fcr_n_power(49.80, 3000, 0.05), 3000);
        assert_eq!(fcr_n_power(50.20, 3000, 0.05), -3000);
        // Zero deadband: 49.95 -> +1500.
        assert_eq!(fcr_n_power(49.95, 3000, 0.0), 1500);
        assert_eq!(fcr_n_power(f64::NAN, 3000, 0.05), 0);
    }

    #[test]
    fn fcr_d_directions_match_grid_physics() {
        // Low frequency -> discharge (negative W in lce).
        assert_eq!(fcr_d_up_power(50.0, 3000), 0);
        assert_eq!(fcr_d_up_power(49.9, 3000), 0);
        assert_eq!(fcr_d_up_power(49.7, 3000), -1500);
        assert_eq!(fcr_d_up_power(49.4, 3000), -3000);
        // High frequency -> charge (positive W in lce).
        assert_eq!(fcr_d_down_power(50.0, 3000), 0);
        assert_eq!(fcr_d_down_power(50.1, 3000), 0);
        assert_eq!(fcr_d_down_power(50.3, 3000), 1500);
        assert_eq!(fcr_d_down_power(50.6, 3000), 3000);
        // Complex never exceeds max(up, down) because only one side fires.
        for f in [49.0, 49.7, 50.0, 50.3, 50.7] {
            let p = fcr_d_complex_power(f, 2000, 1000);
            assert!(p.abs() <= 2000, "complex power {p} at {f}");
        }
        assert_eq!(fcr_d_complex_power(49.7, 2000, 1000), -1000);
        assert_eq!(fcr_d_complex_power(50.3, 2000, 1000), 500);
    }

    fn mfrr(kind: FcrKind, act: i64, end: i64, up: u32, down: u32) -> Task {
        Task {
            id: "t".into(),
            kind,
            max_power_w: 2400,
            down_power_w: None,
            start_unix: act,
            end_unix: end,
            activation_unix: act,
            ramp_up_secs: up,
            ramp_down_secs: down,
            preparation: Default::default(),
            stop: false,
            dry_run: false,
            aborted: false,
            created_unix: 0,
            metering: Default::default(),
            settled: false,
            latch: Default::default(),
        }
    }

    #[test]
    fn mfrr_ramps_hold_and_quantises_steps() {
        let t = mfrr(FcrKind::MfrrUp, 1000, 1900, 60, 30);
        assert_eq!(mfrr_setpoint(&t, 999, 10), 0);
        // Quantised to 10 s steps: 0, 400, 800, 1200, 1600, 2000, 2400.
        assert_eq!(mfrr_setpoint(&t, 1005, 10), 0);
        assert_eq!(mfrr_setpoint(&t, 1012, 10), -400);
        assert_eq!(mfrr_setpoint(&t, 1030, 10), -1200);
        assert_eq!(mfrr_setpoint(&t, 1060, 10), -2400);
        assert_eq!(mfrr_setpoint(&t, 1500, 10), -2400);
        // Ramp down over last 30 s: at 1875 -> 20 s remaining -> 1600 W.
        assert_eq!(mfrr_setpoint(&t, 1875, 10), -1600);
        assert_eq!(mfrr_setpoint(&t, 1900, 10), 0);
        let dn = mfrr(FcrKind::MfrrDown, 1000, 1900, 0, 0);
        assert_eq!(mfrr_setpoint(&dn, 1200, 10), 2400);
    }

    #[test]
    fn latch_hysteresis_and_dither_bounds() {
        let mut l = FcrLatch::default();
        l.update(49.89, 0.02);
        assert!(l.up_armed);
        l.update(49.91, 0.02); // still below 49.9 + 0.02 -> stays armed
        assert!(l.up_armed);
        l.update(49.93, 0.02);
        assert!(!l.up_armed);
        l.update(50.11, 0.02);
        assert!(l.down_armed);
        l.update(50.09, 0.02);
        assert!(l.down_armed);
        l.update(50.07, 0.02);
        assert!(!l.down_armed);

        let t = Task {
            id: "d".into(),
            kind: FcrKind::FcrDUp,
            max_power_w: 2000,
            down_power_w: None,
            start_unix: 0,
            end_unix: 1000,
            activation_unix: 0,
            ramp_up_secs: 0,
            ramp_down_secs: 0,
            preparation: Default::default(),
            stop: false,
            dry_run: false,
            aborted: false,
            created_unix: 0,
            metering: Default::default(),
            settled: false,
            latch: Default::default(),
        };
        // Dither never flips a one-directional FCR-D product positive.
        let mut latch = FcrLatch::default();
        for seed in 0..200 {
            let p = fcr_setpoint_latched(
                t.kind,
                t.max_power_w,
                2000,
                49.89,
                0.05,
                &mut latch,
                0.02,
                200,
                seed,
            );
            assert!((-2000..=0).contains(&p), "{p}");
        }
        for seed in 0..200 {
            let d = dither_w(seed, 50);
            assert!((-50..=50).contains(&d));
        }
        assert_eq!(dither_w(42, 0), 0);
    }

    #[test]
    fn prequalification_waveforms() {
        let s = TestWaveform::Sine {
            center_hz: 50.0,
            amplitude_hz: 0.2,
            period_secs: 4.0,
        };
        assert!((s.frequency_at(0.0) - 50.0).abs() < 1e-9);
        assert!((s.frequency_at(1.0) - 50.2).abs() < 1e-9);
        let st = TestWaveform::Step {
            base_hz: 50.0,
            step_hz: -0.3,
            period_secs: 10.0,
            duty_percent: 50.0,
        };
        assert!((st.frequency_at(1.0) - 49.7).abs() < 1e-9);
        assert!((st.frequency_at(6.0) - 50.0).abs() < 1e-9);
        let r = TestWaveform::Ramp {
            start_hz: 50.1,
            end_hz: 49.5,
            duration_secs: 60.0,
        };
        assert!((r.frequency_at(30.0) - 49.8).abs() < 1e-9);
        assert!((r.frequency_at(120.0) - 49.5).abs() < 1e-9);
    }
}
