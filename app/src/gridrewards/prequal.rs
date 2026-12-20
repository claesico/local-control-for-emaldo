// SPDX-License-Identifier: GPL-3.0-only
//
// Prequalification rehearsal harness: drives the FCR droop
// controller with synthetic sine / step / ramp frequency profiles (matching
// the vendor's `prequalification` providers) and scores tracking RMSE,
// rise time, steady-state error and availability.
//
// Safety: runs are **dry-run (observe-only) by default**. A live run
// (`dry_run = false`) requires both `allow_fast_fcr = true` and
// `control.writes_enabled = true`, never overrides a paid balancing task,
// and stops immediately on BAK bank loss, stale telemetry, or stop command.

use serde::{Deserialize, Serialize};

use crate::gridrewards::config::PrequalConfig;
use crate::gridrewards::fcr::{fcr_setpoint_latched, FcrLatch, TestWaveform};
use crate::gridrewards::types::FcrKind;

/// Cap stored samples at 2 h of 1 s data (or 30 min at 250 ms).
const MAX_SAMPLES: usize = 7200;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PrequalSample {
    pub t_ms: u32,
    pub freq_hz: f64,
    pub target_w: i32,
    pub measured_w: f64,
    /// Signed grid-meter net power (+ = import), when a fresh meter sample
    /// was available at this tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter_net_w: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrequalRun {
    pub id: String,
    pub kind: FcrKind,
    pub waveform: TestWaveform,
    pub max_power_w: i32,
    pub started_unix: i64,
    pub duration_secs: u32,
    /// Observe-only (no bus writes). Defaults to true.
    pub dry_run: bool,
    /// Pack DC power before the run started (includes inverter standby).
    #[serde(default)]
    pub baseline_battery_w: f64,
    /// Grid-meter net power (+ = import) before the run started.
    #[serde(default)]
    pub baseline_grid_w: Option<f64>,
    #[serde(default)]
    pub samples: Vec<PrequalSample>,
    #[serde(default)]
    pub report: Option<PrequalReport>,
    #[serde(default)]
    pub stopped: bool,
    #[serde(skip)]
    pub(crate) latch: FcrLatch,
}

#[derive(Clone, Debug, Serialize)]
pub struct PrequalStatus {
    pub id: String,
    pub kind: String,
    pub waveform: TestWaveform,
    pub running: bool,
    pub dry_run: bool,
    pub elapsed_secs: i64,
    pub duration_secs: u32,
    pub last_freq_hz: Option<f64>,
    pub last_target_w: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<PrequalReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrequalReport {
    pub samples: usize,
    /// True when scored as a setpoint loopback (dry-run: no bus writes were
    /// made, so physical battery tracking is not measured).
    #[serde(default)]
    pub dry_run: bool,
    /// Signal scored against `target_w`: `setpoint_loopback` (dry-run),
    /// `grid_meter_ac` (baseline-corrected AC power at the grid meter — the
    /// actual grid service, free of inverter standby/conversion loss and BMS
    /// current filtering), or `battery_dc` (baseline-corrected pack DC).
    #[serde(default)]
    pub measurement: String,
    /// Baseline subtracted from the measured signal, W.
    #[serde(default)]
    pub baseline_w: f64,
    pub rmse_w: f64,
    pub max_abs_error_w: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rise_time_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steady_state_error_w: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steady_state_error_percent: Option<f64>,
    pub availability_percent: f64,
    /// True AC steady-state error (%) over plateaus where the grid-meter
    /// idle baseline before and after the plateau agreed (no house-load step).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_steady_state_error_percent: Option<f64>,
    /// Fastest AC rise time (s) observed on an uncontaminated meter plateau.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_rise_time_secs: Option<f64>,
    pub passed: bool,
    pub summary: String,
}

impl PrequalRun {
    pub fn is_running(&self, now: i64) -> bool {
        !self.stopped
            && self.report.is_none()
            && now < self.started_unix + self.duration_secs as i64
    }

    pub fn elapsed_secs(&self, now: i64) -> i64 {
        (now - self.started_unix).clamp(0, self.duration_secs as i64)
    }

    /// Frequency + droop target at `now` (advances the activation latch).
    pub fn target_at(
        &mut self,
        now: i64,
        deadband_hz: f64,
        hyst_hz: f64,
        dither: i32,
    ) -> (f64, i32) {
        let elapsed = self.elapsed_secs(now);
        let freq = self.waveform.frequency_at(elapsed as f64);
        let w = fcr_setpoint_latched(
            self.kind,
            self.max_power_w,
            self.max_power_w,
            freq,
            deadband_hz,
            &mut self.latch,
            hyst_hz,
            dither,
            now as u64,
        );
        (freq, w)
    }

    pub fn record(
        &mut self,
        now: i64,
        subsec_ms: u32,
        freq_hz: f64,
        target_w: i32,
        measured_w: f64,
        meter_net_w: Option<f64>,
    ) {
        if self.samples.len() >= MAX_SAMPLES {
            return;
        }
        let t_ms = (self.elapsed_secs(now) as u32)
            .saturating_mul(1000)
            .saturating_add(subsec_ms.min(999));
        self.samples.push(PrequalSample {
            t_ms,
            freq_hz,
            target_w,
            measured_w,
            meter_net_w,
        });
    }

    pub fn status(&self, now: i64) -> PrequalStatus {
        PrequalStatus {
            id: self.id.clone(),
            kind: self.kind.label().into(),
            waveform: self.waveform,
            running: self.is_running(now),
            dry_run: self.dry_run,
            elapsed_secs: self.elapsed_secs(now),
            duration_secs: self.duration_secs,
            last_freq_hz: self.samples.last().map(|s| s.freq_hz),
            last_target_w: self.samples.last().map(|s| s.target_w),
            report: self.report.clone(),
        }
    }

    /// Score the recorded samples against the prequalification tolerances.
    ///
    /// Signal selection:
    /// - **Dry-run:** setpoint loopback (waveform → droop/hysteresis → LER
    ///   clamp), since no bus writes are made and pack power is not actuated.
    /// - **Live:** baseline-corrected **pack DC power**
    ///   (`measured_w − baseline_battery_w`, + = charge). Unlike the net grid
    ///   meter, pack DC is immune to house-load steps during the rehearsal
    ///   (appliances/EV switching on a 16 A phase can dwarf a 450 W test).
    ///   Tolerances account for inverter standby (removed by the baseline)
    ///   and conversion loss (~10–20 % at partial load), and the summary
    ///   includes a meter-AC plateau cross-check when meter samples exist.
    pub fn finish_report(&self, tol: &PrequalConfig) -> PrequalReport {
        let n = self.samples.len();
        if n == 0 {
            return PrequalReport {
                samples: 0,
                dry_run: self.dry_run,
                measurement: if self.dry_run {
                    "setpoint_loopback"
                } else {
                    "none"
                }
                .into(),
                baseline_w: 0.0,
                rmse_w: 0.0,
                max_abs_error_w: 0.0,
                rise_time_secs: None,
                steady_state_error_w: None,
                steady_state_error_percent: None,
                availability_percent: 0.0,
                ac_steady_state_error_percent: None,
                ac_rise_time_secs: None,
                passed: false,
                summary: "no samples recorded".into(),
            };
        }

        let (measurement, baseline_w, is_dc) = if self.dry_run {
            ("setpoint_loopback", 0.0, false)
        } else {
            ("battery_dc", self.baseline_battery_w, true)
        };
        let tracked = |s: &PrequalSample| {
            if self.dry_run {
                f64::from(s.target_w)
            } else {
                s.measured_w - baseline_w
            }
        };

        let cap = self.max_power_w.max(1) as f64;
        let peak = self
            .samples
            .iter()
            .map(|s| f64::from(s.target_w).abs())
            .fold(0.0, f64::max);
        let tol_w = if is_dc {
            (cap * 0.25).max(150.0)
        } else {
            (cap * 0.05).max(50.0)
        };
        let settle_secs = tol.max_rise_secs.max(1.0).ceil() as u32;

        // Mark samples that have held a constant target for `settle_secs`
        // (availability is scored on settled plateaus; transitions are scored
        // by rise time and remain included in RMSE / max error).
        let mut last_change_ms = 0u32;
        let mut settled_flags = Vec::with_capacity(n);
        for (i, s) in self.samples.iter().enumerate() {
            if i > 0 && s.target_w != self.samples[i - 1].target_w {
                last_change_ms = s.t_ms;
            }
            settled_flags.push(s.t_ms.saturating_sub(last_change_ms) >= settle_secs * 1000);
        }
        let settled_count = settled_flags.iter().filter(|&&b| b).count();
        let score_availability_on_settled = settled_count * 5 >= n;

        let mut sq = 0.0;
        let mut max_err = 0.0f64;
        let mut on_target = 0usize;
        let mut avail_n = 0usize;
        for (i, s) in self.samples.iter().enumerate() {
            let err = tracked(s) - f64::from(s.target_w);
            sq += err * err;
            max_err = max_err.max(err.abs());
            if !score_availability_on_settled || settled_flags[i] {
                avail_n += 1;
                if err.abs() <= tol_w {
                    on_target += 1;
                }
            }
        }
        let rmse = (sq / n as f64).sqrt();
        let availability = if avail_n == 0 {
            0.0
        } else {
            100.0 * on_target as f64 / avail_n as f64
        };

        // Rise time: first transition from |target| < 25 % of the exercised
        // peak to ≥ 75 % of peak, until tracked power reaches ≥ 90 % of the
        // plateau target and stays ≥ 85 % for the rest of that plateau.
        let mut rise_time: Option<f64> = None;
        if peak >= 50.0 {
            'outer: for i in 1..n {
                let prev = f64::from(self.samples[i - 1].target_w).abs();
                let cur = f64::from(self.samples[i].target_w).abs();
                if prev < 0.25 * peak && cur >= 0.75 * peak {
                    let goal = f64::from(self.samples[i].target_w);
                    let t0 = self.samples[i].t_ms as f64 / 1000.0;
                    for (j, s) in self.samples.iter().enumerate().skip(i) {
                        if tracked(s).abs() >= 0.9 * goal.abs() {
                            let held = self.samples[j..]
                                .iter()
                                .take_while(|x| f64::from(x.target_w).abs() >= 0.75 * peak)
                                .all(|x| tracked(x).abs() >= 0.85 * goal.abs());
                            if held {
                                rise_time = Some(s.t_ms as f64 / 1000.0 - t0);
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }

        // Steady-state error over active plateaus (≥ 85 % of exercised peak).
        // DC scoring skips the BMS current-filter window (up to 6 s) after
        // each onset so mid-filter ramp samples don't skew the mean.
        let ss_skip_ms = if is_dc {
            (tol.max_rise_secs * 750.0).clamp(3000.0, 6000.0) as u32
        } else {
            3000
        };
        let thresh = 0.85 * peak;
        let mut onset_ms = 0u32;
        let mut prev_active = false;
        let full: Vec<&PrequalSample> = self
            .samples
            .iter()
            .filter(|s| {
                let active = peak >= 50.0 && f64::from(s.target_w).abs() >= thresh;
                if active && !prev_active {
                    onset_ms = s.t_ms;
                }
                prev_active = active;
                active && s.t_ms.saturating_sub(onset_ms) >= ss_skip_ms
            })
            .collect();
        let (ss_w, ss_pct) = if full.is_empty() {
            (None, None)
        } else {
            let mean_err = full
                .iter()
                .map(|s| tracked(s) - f64::from(s.target_w))
                .sum::<f64>()
                / full.len() as f64;
            let mean_tgt = full
                .iter()
                .map(|s| f64::from(s.target_w).abs())
                .sum::<f64>()
                / full.len() as f64;
            let pct = if mean_tgt > 1.0 {
                Some(mean_err.abs() / mean_tgt * 100.0)
            } else {
                None
            };
            (Some(mean_err), pct)
        };

        let rise_ok = rise_time.map(|r| r <= tol.max_rise_secs).unwrap_or(true);
        let ss_limit = if is_dc {
            tol.max_steady_error_percent + 20.0
        } else {
            tol.max_steady_error_percent
        };
        let ss_ok = ss_pct.map(|e| e <= ss_limit).unwrap_or(true);
        let avail_ok = availability >= tol.min_availability_percent;
        let passed = rise_ok && ss_ok && avail_ok;

        // Per-plateau AC analysis at the grid meter (informational): a
        // plateau counts only when the idle meter baseline before AND after
        // it agree within max(75 W, 15 % peak) — i.e. no house-load step
        // contaminated that activation.
        let (ac_ss_pct, ac_rise) = if !self.dry_run && peak >= 50.0 {
            self.clean_plateau_ac(peak)
        } else {
            (None, None)
        };
        let meter_note = match (ac_ss_pct, ac_rise) {
            (Some(e), r) => format!(
                ", AC meter {e:.1} % err, {} rise",
                r.map(|v| format!("{v:.1} s"))
                    .unwrap_or_else(|| "n/a".into())
            ),
            _ if !self.dry_run && self.samples.iter().any(|s| s.meter_net_w.is_some()) => {
                ", AC meter n/a (house-load steps)".to_string()
            }
            _ => String::new(),
        };

        let mode = if self.dry_run {
            "dry-run (setpoint loopback, battery not actuated)"
        } else {
            "live, battery DC baseline-corrected"
        };
        let summary = format!(
            "prequal {} [{}]: {} ({} samples, rmse {:.0} W, avail {:.1}%, rise {}, steady err {}{})",
            if passed { "PASS" } else { "FAIL" },
            mode,
            self.id,
            n,
            rmse,
            availability,
            rise_time
                .map(|r| format!("{r:.2} s"))
                .unwrap_or_else(|| "n/a".into()),
            ss_pct
                .map(|e| format!("{e:.1} %"))
                .unwrap_or_else(|| "n/a".into()),
            meter_note
        );
        PrequalReport {
            samples: n,
            dry_run: self.dry_run,
            measurement: measurement.into(),
            baseline_w,
            rmse_w: rmse,
            max_abs_error_w: max_err,
            rise_time_secs: rise_time,
            steady_state_error_w: ss_w,
            steady_state_error_percent: ss_pct,
            availability_percent: availability,
            ac_steady_state_error_percent: ac_ss_pct,
            ac_rise_time_secs: ac_rise,
            passed,
            summary,
        }
    }

    /// Measure true AC delivery on meter plateaus whose before/after idle
    /// baselines agree (so house-load changes cancel out).
    fn clean_plateau_ac(&self, peak: f64) -> (Option<f64>, Option<f64>) {
        let s = &self.samples;
        let active_thresh = 0.75 * peak;
        let mean = |v: &[f64]| {
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        };
        let mut i = 0;
        let mut errs = Vec::new();
        let mut best_rise: Option<f64> = None;
        while i < s.len() {
            if f64::from(s[i].target_w).abs() < active_thresh {
                i += 1;
                continue;
            }
            let start = i;
            while i < s.len() && f64::from(s[i].target_w).abs() >= active_thresh {
                i += 1;
            }
            let end = i; // exclusive
            let before: Vec<f64> = if start == 0 {
                self.baseline_grid_w.into_iter().collect()
            } else {
                s[..start]
                    .iter()
                    .rev()
                    .take_while(|x| x.target_w == 0)
                    .filter_map(|x| x.meter_net_w)
                    .take(5)
                    .collect()
            };
            let after: Vec<f64> = s[end..]
                .iter()
                .take_while(|x| x.target_w == 0)
                .filter_map(|x| x.meter_net_w)
                .take(5)
                .collect();
            if before.is_empty() || after.is_empty() {
                continue;
            }
            let (b, a) = (mean(&before), mean(&after));
            if (b - a).abs() > (0.15 * peak).max(75.0) {
                continue; // house load changed across this activation
            }
            let base = (b + a) / 2.0;
            let goal = mean(
                &s[start..end]
                    .iter()
                    .map(|x| f64::from(x.target_w))
                    .collect::<Vec<_>>(),
            );
            if goal.abs() < 1.0 {
                continue;
            }
            let t0 = s[start].t_ms;
            let settled: Vec<&PrequalSample> = s[start..end]
                .iter()
                .filter(|x| x.t_ms.saturating_sub(t0) >= 3000)
                .collect();
            if settled.is_empty() {
                continue;
            }
            let active_ac: Vec<f64> = settled
                .iter()
                .filter_map(|x| x.meter_net_w.map(|m| base - m))
                .collect();
            if !active_ac.is_empty() {
                let delivered = mean(&active_ac);
                errs.push(((delivered - goal).abs() / goal.abs()) * 100.0);
            }
            let t0_s = t0 as f64 / 1000.0;
            for x in &s[start..end] {
                if let Some(m) = x.meter_net_w {
                    if (base - m).abs() >= 0.9 * goal.abs() {
                        let r = x.t_ms as f64 / 1000.0 - t0_s;
                        if best_rise.map(|br| r < br).unwrap_or(true) {
                            best_rise = Some(r);
                        }
                        break;
                    }
                }
            }
        }
        let ss = if errs.is_empty() {
            None
        } else {
            Some(mean(&errs))
        };
        (ss, best_rise)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_run(dry_run: bool) -> PrequalRun {
        PrequalRun {
            id: "pq1".into(),
            kind: FcrKind::FcrDUp,
            waveform: TestWaveform::Step {
                base_hz: 50.0,
                step_hz: -0.25,
                period_secs: 20.0,
                duty_percent: 50.0,
            },
            max_power_w: 1200,
            started_unix: 1000,
            duration_secs: 40,
            dry_run,
            baseline_battery_w: -120.0,
            baseline_grid_w: Some(2500.0),
            samples: Vec::new(),
            report: None,
            stopped: false,
            latch: FcrLatch::default(),
        }
    }

    #[test]
    fn dry_run_scores_setpoint_loopback_even_when_battery_is_not_actuated() {
        let mut run = step_run(true);
        for t in 0..40 {
            let (f, w) = run.target_at(1000 + t, 0.05, 0.02, 0);
            // Battery stays at its -120 W standby draw because dry-run never writes.
            run.record(1000 + t, 0, f, w, -120.0, Some(2500.0));
        }
        let rep = run.finish_report(&PrequalConfig::default());
        assert!(rep.passed, "{}", rep.summary);
        assert!(rep.dry_run);
        assert_eq!(rep.measurement, "setpoint_loopback");
        assert_eq!(rep.rise_time_secs, Some(0.0));
        assert!(rep.steady_state_error_percent.unwrap() < 1e-6);

        let mut live_unresponsive = run.clone();
        live_unresponsive.dry_run = false;
        live_unresponsive.baseline_grid_w = None;
        for s in &mut live_unresponsive.samples {
            s.meter_net_w = None;
            s.measured_w = -120.0;
        }
        let rep_live = live_unresponsive.finish_report(&PrequalConfig::default());
        assert!(!rep_live.passed, "{}", rep_live.summary);
        assert_eq!(rep_live.measurement, "battery_dc");
    }

    #[test]
    fn live_dc_baseline_correction_handles_standby_losses_and_house_load_steps() {
        let mut run = step_run(false);
        for t in 0..40 {
            let (f, w) = run.target_at(1000 + t, 0.05, 0.02, 0);
            // DC pack draw has -120 W standby plus ~18 % conversion loss and
            // a 3 s BMS lag. Meanwhile the grid meter sees a 1.8 kW house-load
            // step mid-run, which must NOT fail DC scoring.
            let dc_frac = ((t % 20).saturating_sub(3) as f64 / 2.0).min(1.0);
            let dc = -120.0 + w as f64 * 1.18 * dc_frac;
            let house_step = if t >= 15 { 1800.0 } else { 0.0 };
            let ac_frac = ((t % 20).saturating_sub(1) as f64 / 2.0).min(1.0);
            let meter = 2500.0 + house_step - w as f64 * ac_frac;
            run.record(1000 + t, 0, f, w, dc, Some(meter));
        }
        let rep = run.finish_report(&PrequalConfig::default());
        assert!(rep.passed, "{}", rep.summary);
        assert_eq!(rep.measurement, "battery_dc");
        assert!((rep.baseline_w - -120.0).abs() < 1.0);
        assert!(
            rep.rise_time_secs.unwrap() <= 5.0,
            "{:?}",
            rep.rise_time_secs
        );
        assert!(rep.steady_state_error_percent.unwrap() <= 20.0);
        assert!(rep.availability_percent >= 95.0);
        // Cycle 1 had a 1.8 kW house-load step; cycle 2 is clean and must
        // report ~0 % AC error and a 1 s AC rise.
        let ac_err = rep.ac_steady_state_error_percent.unwrap();
        assert!(ac_err < 2.0, "{ac_err}");
        assert!(rep.ac_rise_time_secs.unwrap() <= 3.0);
        assert!(rep.summary.contains("AC meter"), "{}", rep.summary);
    }

    #[test]
    fn laggy_live_step_fails_rise_time() {
        let mut slow = step_run(false);
        slow.waveform = TestWaveform::Step {
            base_hz: 50.0,
            step_hz: -0.25,
            period_secs: 30.0,
            duty_percent: 50.0,
        };
        slow.duration_secs = 60;
        slow.baseline_grid_w = None;
        for t in 0..60 {
            let (f, w) = slow.target_at(1000 + t, 0.05, 0.02, 0);
            let in_step = t % 30 < 15;
            let meas = if in_step && t % 30 < 10 {
                -120.0
            } else {
                -120.0 + w as f64
            };
            slow.record(1000 + t, 0, f, w, meas, None);
        }
        let rep = slow.finish_report(&PrequalConfig::default());
        assert!(!rep.passed, "{}", rep.summary);
        assert!(rep.rise_time_secs.is_none() || rep.rise_time_secs.unwrap() > 8.0);
    }
}
