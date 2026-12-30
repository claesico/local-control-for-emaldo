// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Learned correction for the PV forecast. `solar.rs` is a deterministic
// physics model; it is close, but every array differs from the ideal (soiling,
// shading, real inverter clipping, a wrong kWp guess, wiring losses). This
// module calibrates that model against the *actual* PV the history recorded
// (`history.jsonl` records measured PV every 5 minutes), so the optimizer sees
// a forecast closer to reality without the user tuning numbers by hand.
//
// The correction is deliberately simple and robust:
//   * a per-hour-of-day scale factor (median of actual/forecast) captures the
//     shape errors (morning/evening shading, orientation mismatch);
//   * one overall scale captures a systematic bias (all values too high/low).
//   * With too few matched samples, the factor stays 1.0 (no correction).
//
// Nothing here calls out to the network: it only learns from the recorded
// history and the currently cached forecast.

use crate::history::Sample;

/// Minimum paired (forecast, actual) samples before a correction is trusted.
const MIN_SAMPLES: usize = 24;
/// Overall correction is clamped so a broken sensor cannot distort the model.
const SCALE_MIN: f64 = 0.5;
const SCALE_MAX: f64 = 1.5;

/// Learned PV correction: a global scale plus a 24-entry hour-of-day scale.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SolarCalibration {
    #[allow(dead_code)]
    pub global: f64,
    pub hourly: [f64; 24],
    /// Number of paired samples that fed the correction (diagnostic).
    #[allow(dead_code)]
    pub samples: usize,
    /// True once enough data was seen to change the forecast.
    pub learned: bool,
}

impl Default for SolarCalibration {
    fn default() -> Self {
        Self {
            global: 1.0,
            hourly: [1.0; 24],
            samples: 0,
            learned: false,
        }
    }
}

impl SolarCalibration {
    /// Apply the correction to a forecast PV power (W) at a UNIX time. The
    /// hourly factor already carries the overall bias (buckets with too few
    /// samples fall back to `global`), so only it is multiplied in.
    pub fn apply(&self, ts: i64, forecast_w: f64) -> f64 {
        if !self.learned || forecast_w <= 0.0 {
            return forecast_w;
        }
        let h = local_hour(ts);
        (forecast_w * self.hourly[h]).max(0.0)
    }
}

fn local_hour(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour.clamp(0, 23) as usize
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 1.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Learn a calibration from history samples and the cached forecast. The
/// forecast's `hours`/`power_w` are matched to the history by nearest hour;
/// only hours where the model predicts daylight (>= 50 W) are used, so night
/// noise does not skew the ratio.
pub fn learn(samples: &[Sample], forecast_hours: &[i64], forecast_w: &[f64]) -> SolarCalibration {
    if forecast_hours.len() != forecast_w.len() || forecast_hours.is_empty() {
        return SolarCalibration::default();
    }
    let mut all: Vec<f64> = Vec::new();
    let mut per_hour: Vec<Vec<f64>> = vec![Vec::new(); 24];
    for s in samples {
        // Nearest forecast hour within 30 min of the sample.
        let f = forecast_hours
            .iter()
            .zip(forecast_w)
            .filter(|(t, _)| (**t - s.t).abs() <= 1800)
            .max_by_key(|(t, _)| -*t)
            .map(|(_, w)| *w);
        let Some(pred) = f else { continue };
        if pred < 50.0 || s.pv <= 0.0 {
            continue;
        }
        let ratio = (s.pv / pred).clamp(0.0, 3.0);
        all.push(ratio);
        per_hour[local_hour(s.t)].push(ratio);
    }
    if all.len() < MIN_SAMPLES {
        return SolarCalibration {
            samples: all.len(),
            ..Default::default()
        };
    }
    let global = median(all.clone()).clamp(SCALE_MIN, SCALE_MAX);
    let mut hourly = [global; 24];
    for (h, v) in per_hour.iter().enumerate() {
        if v.len() >= 3 {
            hourly[h] = median(v.clone()).clamp(SCALE_MIN, SCALE_MAX);
        }
    }
    SolarCalibration {
        global,
        hourly,
        samples: all.len(),
        learned: true,
    }
}

/// Learn from a history directory plus the cached forecast on disk; without
/// a forecast, the identity (no correction). Relearned on every replan, so it
/// follows the panels as the season and the shading change. (A one-off
/// calibration from Open-Meteo's historical forecast used to be stored here
/// and then won over this for good, which froze the learning.)
pub fn learn_dir(dir: &std::path::Path) -> SolarCalibration {
    if crate::acsolar::requested().is_some() {
        return learn_records(&crate::history::learning::records(dir));
    }
    let samples = crate::history::load(dir);
    match crate::solar::load_cached(dir) {
        Some(f) => learn(&samples, &f.hours, &f.power_w),
        None => SolarCalibration::default(),
    }
}

/// Each opt-in observation is paired only with its own archived forecast.
/// Pairwise learning prevents nearest-hour matching from borrowing another
/// row's forecast or a forecast fetched after the observation.
pub fn learn_records(records: &[crate::history::learning::Record]) -> SolarCalibration {
    let mut ratios = Vec::new();
    let mut per_hour = vec![Vec::new(); 24];
    for r in records {
        let Some(s) = r.corrected() else { continue };
        let Some((issued, predicted)) = r.ac_solar.as_ref().and_then(|a| a.forecast) else {
            continue;
        };
        if issued >= s.t || !predicted.is_finite() || predicted < 50.0 {
            continue;
        }
        let ratio = (s.pv / predicted).clamp(0.0, 3.0);
        ratios.push(ratio);
        per_hour[local_hour(s.t)].push(ratio);
    }
    if ratios.len() < MIN_SAMPLES {
        return SolarCalibration {
            samples: ratios.len(),
            ..Default::default()
        };
    }
    let global = median(ratios.clone()).clamp(SCALE_MIN, SCALE_MAX);
    let mut hourly = [global; 24];
    for (h, v) in per_hour.iter().enumerate() {
        if v.len() >= 3 {
            hourly[h] = median(v.clone()).clamp(SCALE_MIN, SCALE_MAX);
        }
    }
    SolarCalibration {
        global,
        hourly,
        samples: ratios.len(),
        learned: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, pv: f64) -> Sample {
        Sample {
            t,
            soc: 0.0,
            bat: 0.0,
            grid: 0.0,
            pv,
            load: 0.0,
            price: 0.0,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
            sleep: false,
        }
    }

    #[test]
    fn too_little_data_is_identity() {
        let cal = learn(&[sample(1_000, 100.0)], &[1_000], &[200.0]);
        assert!(!cal.learned);
        assert_eq!(cal.apply(1_000, 200.0), 200.0);
    }

    #[test]
    fn systematic_overpredict_is_scaled_down() {
        // Forecast says 1000 W, actual is 600 W, every hour for several days.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let mut samples = Vec::new();
        let mut hours = Vec::new();
        let mut fw = Vec::new();
        for h in 0..(24 * 5) {
            let t = base + h as i64 * 3600;
            samples.push(sample(t, 600.0));
            hours.push(t);
            fw.push(1000.0);
        }
        let cal = learn(&samples, &hours, &fw);
        assert!(cal.learned);
        // global ~0.6 -> applying it to 1000 W gives ~600 W.
        let adj = cal.apply(base + 3600, 1000.0);
        assert!((adj - 600.0).abs() < 120.0, "adj {adj}");
    }

    #[test]
    fn apply_leaves_zero_alone() {
        let cal = SolarCalibration {
            global: 0.5,
            hourly: [0.5; 24],
            samples: 100,
            learned: true,
        };
        assert_eq!(cal.apply(1_000, 0.0), 0.0);
    }

    #[test]
    fn a_second_learn_pass_follows_changed_production() {
        // Learning is never frozen: a second pass over changed production
        // data must produce updated corrections, not repeat the first ones.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let pass = |pv: f64| {
            let mut samples = Vec::new();
            let mut hours = Vec::new();
            let mut fw = Vec::new();
            for h in 0..(24 * 5) {
                let t = base + h as i64 * 3600;
                samples.push(sample(t, pv));
                hours.push(t);
                fw.push(1000.0);
            }
            learn(&samples, &hours, &fw)
        };
        let first = pass(600.0); // actual 60 % of the forecast
        let second = pass(1000.0); // production now matches the forecast
        assert!(first.learned && second.learned);
        let t = base + 3600;
        assert!((first.apply(t, 1000.0) - 600.0).abs() < 120.0, "{first:?}");
        assert!(
            (second.apply(t, 1000.0) - 1000.0).abs() < 60.0,
            "{second:?}"
        );
        assert_ne!(first.hourly, second.hourly);
    }

    #[test]
    fn learn_dir_ignores_a_stored_calibration_file() {
        let _guard = crate::acsolar::test_guard();
        // The one-off calibration used to be stored here and then won over
        // the learners for good (frozen learning). learn_dir must not read
        // it: without a forecast the correction is the identity, and with
        // history it is learned from the data, never from the stale file.
        let dir = std::env::temp_dir().join(format!("lce-solarcal-relearn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = SolarCalibration {
            global: 0.5,
            hourly: [0.5; 24],
            samples: 9_999,
            learned: true,
        };
        std::fs::write(
            dir.join("solar-calibration.json"),
            serde_json::to_string(&stale).unwrap(),
        )
        .unwrap();
        // No forecast cached yet: identity, not the stale 0.5 scale.
        let cal = learn_dir(&dir);
        assert!(!cal.learned);
        assert_eq!(cal.apply(1_000, 500.0), 500.0);
        // History + cached forecast: the correction is learned from the data.
        let now = crate::telemetry::now_unix() as i64;
        let base = now - now % 3600 - 4 * 86_400;
        let mut lines = String::new();
        let mut hours = Vec::new();
        let mut power = Vec::new();
        for h in 0..48 {
            let t = base + h as i64 * 3600;
            lines.push_str(&serde_json::to_string(&sample(t, 1000.0)).unwrap());
            lines.push('\n');
            hours.push(t);
            power.push(1000.0);
        }
        std::fs::write(dir.join("history.jsonl"), lines).unwrap();
        let f = crate::solar::Forecast {
            latitude: 55.4,
            longitude: 13.1,
            kwp: 9.0,
            fetched_at: now,
            hours: hours.clone(),
            power_w: power,
            peak_w: 1000.0,
            day_kwh: 48.0,
        };
        crate::solar::store_cached(&dir, &f);
        let cal = learn_dir(&dir);
        assert!(cal.learned, "learning must run despite the stale file");
        assert!(
            (cal.apply(hours[0], 1000.0) - 1000.0).abs() < 1.0,
            "actual == forecast -> scale 1.0, not the stale 0.5"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
