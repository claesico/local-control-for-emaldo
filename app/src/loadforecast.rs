// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// House-load forecast learned from the recorded history (`history.jsonl`).
//
// The planner needs a per-slot consumption estimate for the whole horizon, not
// just "now". This builds a simple, robust profile: for each (weekday,
// quarter-hour) bucket it takes the median recorded load over the retained
// history, then smooths across quarters to avoid a spiky forecast. With too
// little data for a bucket it falls back, in order, to: the same bucket on any
// weekday, the mean of the neighbouring quarters, and finally a flat default.
//
// Deliberately simple (median of a few hundred samples) so it is explainable,
// cheap on the module, and robust to EV-charging outliers — a car charge is a
// rare, large spike that the median ignores.
//
// Optional outdoor-temperature term (`policy.optimizer.load_temp`): a heated
// house uses more the colder it is, which a weekday profile cannot follow.
// With the term on, each recorded sample first has its heating share removed
// (`w_per_degree` × degrees below `below_c` at that hour), the profile is
// learned from what is left, and the forecast temperature of each planned
// quarter puts the heating share back. The result follows the weather
// forecast instead of the weather of the last weeks.

use crate::history::Sample;

pub const QUARTERS: usize = 96;
/// Seconds per quarter-hour slot (used by callers that key by time).
#[allow(dead_code)]
pub const SECS_PER_QUARTER: i64 = 900;

/// Minimum samples in a (weekday, quarter) bucket before it is trusted.
const MIN_BUCKET: usize = 4;
/// Flat fallback when there is no usable history (W).
const DEFAULT_LOAD_W: f64 = 400.0;

/// A learned weekly load profile. `weekday_quarter[d][q]` is the forecast
/// consumption in W for day-of-week `d` (0 = Sunday) at quarter `q`.
#[derive(Clone, Debug)]
pub struct LoadForecast {
    /// Present only when the latest history row explicitly enables external AC.
    pub ac: Option<AcProfile>,
    pub weekday_quarter: Vec<f64>,
    /// True once any bucket had enough samples to be trusted.
    pub learned: bool,
    /// Outdoor-temperature term added on top of the profile, when in use.
    pub temp: Option<TempTerm>,
}

/// Coverage is quarter-specific: never mix a learned net bucket with a new
/// production forecast. The net profile has no heating or solar adjustment.
#[derive(Clone, Debug)]
pub struct AcProfile {
    pub scope: String,
    pub ready: Vec<bool>,
    pub net_known: Vec<bool>,
    pub net: Box<LoadForecast>,
    pub add_back: f64,
}

/// The heating share of the load: `w_per_degree` W for every degree the
/// outdoor air is below `below_c`.
#[derive(Clone, Debug)]
pub struct TempTerm {
    pub w_per_degree: f64,
    pub below_c: f64,
    pub series: crate::outtemp::Series,
    /// Mean heating share over the samples the profile was learned from; used
    /// for a planned quarter the temperature forecast does not reach.
    pub mean_extra_w: f64,
}

impl TempTerm {
    pub fn new(cfg: &crate::config::LoadTempConfig, series: crate::outtemp::Series) -> TempTerm {
        TempTerm {
            w_per_degree: cfg.w_per_degree.max(0.0),
            below_c: cfg.below_c,
            series,
            mean_extra_w: 0.0,
        }
    }

    /// Heating share (W) at an outdoor temperature.
    pub fn extra_at_temp(&self, temp_c: f64) -> f64 {
        self.w_per_degree * (self.below_c - temp_c).max(0.0)
    }

    /// Heating share (W) at a time, or None when the temperature is unknown.
    pub fn extra_w(&self, ts: i64) -> Option<f64> {
        self.series.at(ts).map(|c| self.extra_at_temp(c))
    }
}

impl LoadForecast {
    /// Forecast load (W) for a UNIX timestamp, using the local clock for the
    /// weekday/quarter bucket (schedule tables are local time elsewhere too).
    pub fn at(&self, ts: i64) -> f64 {
        let (dow, q) = local_dow_quarter(ts);
        let base = self.weekday_quarter[dow * QUARTERS + q];
        match &self.temp {
            Some(t) => base + t.extra_w(ts).unwrap_or(t.mean_extra_w),
            None => base,
        }
    }

    /// Forecast energy (kWh) over `[from, to)`, summed per quarter-hour.
    pub fn energy_kwh(&self, from: i64, to: i64) -> f64 {
        let mut wh = 0.0;
        let mut t = from;
        while t < to {
            let end = (t - t.rem_euclid(SECS_PER_QUARTER) + SECS_PER_QUARTER).min(to);
            wh += self.at(t) * (end - t) as f64 / 3600.0;
            t = end;
        }
        wh / 1000.0
    }
}

/// Start of the local day containing `ts`, and of the two days after it.
pub fn local_day_starts(ts: i64) -> (i64, i64, i64) {
    fn midnight(ts: i64) -> i64 {
        unsafe {
            let t = ts as libc::time_t;
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            ts - (tm.tm_hour as i64 * 3600 + tm.tm_min as i64 * 60 + tm.tm_sec as i64)
        }
    }
    // 26 h past a midnight is always inside the next day, DST days included.
    let today = midnight(ts);
    let tomorrow = midnight(today + 26 * 3600);
    let after = midnight(tomorrow + 26 * 3600);
    (today, tomorrow, after)
}

/// What the Plan page says about the consumption the plan counts on.
pub fn summarize(
    f: &LoadForecast,
    now: i64,
    fallback_load_w: f64,
    scale: f64,
) -> crate::telemetry::LoadForecastInfo {
    let (_, tomorrow, after) = local_day_starts(now);
    let kwh = |from: i64, to: i64| {
        if f.learned {
            f.energy_kwh(from, to) * scale
        } else {
            fallback_load_w.max(0.0) * scale * (to - from).max(0) as f64 / 3_600_000.0
        }
    };
    let temp = f.temp.as_ref().filter(|_| f.learned);
    crate::telemetry::LoadForecastInfo {
        learned: f.learned,
        temp_adjusted: temp.is_some(),
        today_rest_kwh: kwh(now, tomorrow),
        tomorrow_kwh: kwh(tomorrow, after),
        today_rest_temp_c: temp.and_then(|t| t.series.mean(now, tomorrow)),
        tomorrow_temp_c: temp.and_then(|t| t.series.mean(tomorrow, after)),
        w_per_degree: temp.map(|t| t.w_per_degree).unwrap_or(0.0),
        below_c: temp.map(|t| t.below_c).unwrap_or(0.0),
    }
}

/// Day-of-week (0 = Sunday) and quarter (0..95) of a UNIX timestamp in local
/// time — the same clock the schedule override and tariff presets assume.
fn local_dow_quarter(ts: i64) -> (usize, usize) {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let dow = tm.tm_wday.clamp(0, 6) as usize;
        let q = (((tm.tm_hour * 60 + tm.tm_min) / 15) as usize).min(QUARTERS - 1);
        (dow, q)
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return DEFAULT_LOAD_W;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Build the profile from history samples. Each sample's `t` keys its bucket;
/// its `load` value is the measurement. Negative loads (net export before the
/// load is isolated) are ignored.
pub fn build(samples: &[Sample]) -> LoadForecast {
    build_with(samples, None)
}

/// Like `build`, with an optional outdoor-temperature term. Samples from hours
/// without a known temperature cannot have their heating share removed, so
/// they are left out; when that leaves nothing to learn from (the temperature
/// history does not reach the recorded days yet), the plain profile is used.
pub fn build_with(samples: &[Sample], temp: Option<TempTerm>) -> LoadForecast {
    build_profile(samples, temp, false)
}

fn build_profile(samples: &[Sample], temp: Option<TempTerm>, signed: bool) -> LoadForecast {
    let mut temp = temp.filter(|t| t.w_per_degree > 0.0 && !t.series.is_empty());
    let mut buckets: Vec<Vec<f64>> = vec![Vec::new(); 7 * QUARTERS];
    let mut by_quarter: Vec<Vec<f64>> = vec![Vec::new(); QUARTERS];
    let (mut extra_sum, mut extra_n) = (0.0, 0usize);
    for s in samples {
        if !s.load.is_finite() || (!signed && s.load <= 0.0) {
            continue;
        }
        let load = match &temp {
            Some(t) => match t.extra_w(s.t) {
                Some(extra) => {
                    extra_sum += extra;
                    extra_n += 1;
                    (s.load - extra).max(0.0)
                }
                None => continue,
            },
            None => s.load,
        };
        let (dow, q) = local_dow_quarter(s.t);
        buckets[dow * QUARTERS + q].push(load);
        by_quarter[q].push(load);
    }
    if temp.is_some() {
        let enough = buckets.iter().any(|b| b.len() >= MIN_BUCKET);
        if !enough {
            return build_profile(samples, None, signed);
        }
        if let Some(t) = temp.as_mut() {
            t.mean_extra_w = extra_sum / extra_n.max(1) as f64;
        }
    }

    let mut weekday_quarter = vec![f64::NAN; 7 * QUARTERS];
    let mut learned = false;
    for d in 0..7 {
        for q in 0..QUARTERS {
            let b = &buckets[d * QUARTERS + q];
            if b.len() >= MIN_BUCKET {
                weekday_quarter[d * QUARTERS + q] = median(b.clone());
                learned = true;
            }
        }
    }
    // Fill gaps: any-weekday median for that quarter, then neighbour smoothing.
    for d in 0..7 {
        for (q, qv) in by_quarter.iter().enumerate() {
            let idx = d * QUARTERS + q;
            if weekday_quarter[idx].is_nan() && !qv.is_empty() {
                weekday_quarter[idx] = median(qv.clone());
            }
        }
    }
    // Smooth across quarters so a single noisy bucket does not zig-zag.
    for d in 0..7 {
        let row: Vec<f64> = (0..QUARTERS)
            .map(|q| {
                let v = weekday_quarter[d * QUARTERS + q];
                if v.is_nan() {
                    DEFAULT_LOAD_W
                } else {
                    v
                }
            })
            .collect();
        for q in 0..QUARTERS {
            let prev = row[(q + QUARTERS - 1) % QUARTERS];
            let cur = row[q];
            let next = row[(q + 1) % QUARTERS];
            weekday_quarter[d * QUARTERS + q] = (prev + 2.0 * cur + next) / 4.0;
        }
    }
    LoadForecast {
        ac: None,
        weekday_quarter,
        learned,
        temp: temp.filter(|_| learned),
    }
}

/// Build a forecast from a history directory, or return an empty (flat)
/// forecast when there is no usable history. The outdoor-temperature term is
/// added when it is switched on and a temperature series has been fetched
/// (`outtemp.rs` keeps it next to the history).
pub fn from_dir_with(dir: &std::path::Path, cfg: &crate::config::LoadTempConfig) -> LoadForecast {
    let temp = if cfg.enabled && cfg.w_per_degree > 0.0 {
        crate::outtemp::load_cached(dir).map(|s| TempTerm::new(cfg, s))
    } else {
        None
    };
    let Some(requested) = crate::acsolar::requested() else {
        // Planning off (or legacy installation): exact stock raw-sample path.
        let samples = crate::history::load(dir);
        return match temp {
            Some(t) => build_with(&samples, Some(t)),
            None => build(&samples),
        };
    };
    let records = crate::history::learning::records(dir);
    let active = records
        .last()
        .and_then(|r| r.ac_solar.as_ref())
        .map(|a| {
            if a.rejected.is_some() {
                -1.0
            } else {
                a.add_back
            }
        })
        .unwrap_or_else(|| {
            if crate::acsolar::context().2.is_some() {
                -1.0
            } else {
                requested
            }
        });
    let samples: Vec<_> = records
        .iter()
        .filter(|r| r.ac_solar.is_some())
        .filter_map(|r| r.corrected())
        .collect();
    let mut f = build_profile(&samples, temp, true);
    {
        let add_back = active;
        let mut counts = vec![0usize; QUARTERS];
        for s in &samples {
            counts[local_dow_quarter(s.t).1] += 1;
        }
        // Smoothing includes both neighbours; all three must have coverage.
        let ready: Vec<_> = (0..QUARTERS)
            .map(|q| {
                [(q + QUARTERS - 1) % QUARTERS, q, (q + 1) % QUARTERS]
                    .iter()
                    .all(|i| counts[*i] >= MIN_BUCKET)
            })
            .collect();
        f.learned = ready.iter().any(|r| *r);
        let net_samples: Vec<_> = records.iter().filter_map(|r| r.signed_net()).collect();
        let mut net_known = vec![false; QUARTERS];
        for s in &net_samples {
            net_known[local_dow_quarter(s.t).1] = true;
        }
        // Do not smooth signed fallback over missing quarters using defaults.
        let mut net = build_profile(&net_samples, None, true);
        let mut net_quarters = vec![Vec::new(); QUARTERS];
        for s in &net_samples {
            net_quarters[local_dow_quarter(s.t).1].push(s.load);
        }
        for (q, values) in net_quarters.into_iter().enumerate() {
            if !values.is_empty() {
                let value = median(values);
                for d in 0..7 {
                    net.weekday_quarter[d * QUARTERS + q] = value;
                }
            }
        }
        f.ac = Some(AcProfile {
            scope: crate::acsolar::context().0,
            ready,
            net_known,
            net: Box::new(net),
            add_back,
        });
    }
    f
}

/// Prepare once before planner dispatch, including all extended horizon slots.
/// None means legacy behaviour. Net fallback is split into consumption and
/// surplus because the planner contract expects nonnegative load and PV.
pub type AcSeries = (Vec<(i64, f64)>, Vec<(i64, f64)>);

pub fn ac_series(
    f: Option<&LoadForecast>,
    times: &[i64],
    current_load: f64,
    current_net: f64,
    scale: f64,
    pv: &[(i64, f64)],
) -> Option<AcSeries> {
    // Only forecasts built with an active AC profile participate; a non-AC
    // forecast (or None) always keeps stock behaviour regardless of globals.
    let (f, ac) = f.and_then(|f| f.ac.as_ref().map(|ac| (f, ac)))?;
    let missing = || {
        Some((
            times
                .iter()
                .map(|t| (*t, current_load.max(0.0) * scale))
                .collect(),
            times.iter().map(|t| (*t, 0.0)).collect(),
        ))
    };
    if crate::acsolar::blocked() {
        return missing();
    }
    let trusted = ac.add_back >= 0.0 && ac.scope == crate::acsolar::context().0;
    if !trusted {
        // Topology/mode is untrusted: no historical net and no PV credit.
        return missing();
    }
    let now = crate::telemetry::now_unix() as i64;
    let mut loads = Vec::with_capacity(times.len());
    let mut solar = Vec::with_capacity(times.len());
    for &t in times {
        let q = local_dow_quarter(t).1;
        let production = pv
            .iter()
            .filter(|(s, _)| *s <= t && t < *s + 3600)
            .max_by_key(|(s, _)| *s)
            .map(|(_, w)| *w)
            .unwrap_or(0.0);
        if ac.ready[q] {
            loads.push((t, f.at(t).max(0.0) * scale));
            solar.push((t, production));
        } else if ac.add_back == 0.0 && !ac.net_known[q] {
            // A verified gross meter still measures gross load during an AC
            // collection gap. No reconstruction or training is needed here.
            loads.push((t, current_load.max(0.0) * scale));
            solar.push((t, production));
        } else {
            // An instantaneous export cannot justify surplus in later slots.
            let net = if ac.net_known[q] {
                ac.net.at(t)
            } else if t <= now && now < t + SECS_PER_QUARTER {
                current_net
            } else {
                current_net.max(0.0)
            };
            // A margin raises demand, never an already measured surplus.
            loads.push((t, net.max(0.0) * scale));
            solar.push((t, (-net).max(0.0)));
        }
    }
    Some((loads, solar))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, load: f64) -> Sample {
        Sample {
            t,
            soc: 50.0,
            bat: 0.0,
            grid: 0.0,
            pv: 0.0,
            load,
            price: 0.0,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
            sleep: false,
        }
    }

    /// Hourly temperatures covering `[from, to)`, from a function of the time.
    fn temps(from: i64, to: i64, f: impl Fn(i64) -> f64) -> crate::outtemp::Series {
        let start = from - from.rem_euclid(3600);
        let hours: Vec<i64> = (0..)
            .map(|i| start + i * 3600)
            .take_while(|h| *h < to)
            .collect();
        crate::outtemp::Series {
            temp_c: hours.iter().map(|h| f(*h)).collect(),
            hours,
            ..Default::default()
        }
    }

    fn term(w_per_degree: f64, below_c: f64, series: crate::outtemp::Series) -> TempTerm {
        TempTerm::new(
            &crate::config::LoadTempConfig {
                enabled: true,
                w_per_degree,
                below_c,
            },
            series,
        )
    }

    #[test]
    fn temperature_term_follows_the_forecast_not_the_history() {
        // Four weeks at 0 °C with 1000 W base + 200 W/°C below 10 °C = 3000 W.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let end = base + 4 * 7 * 86400;
        let samples: Vec<Sample> = (0..(4 * 7 * QUARTERS))
            .map(|q| sample(base + q as i64 * SECS_PER_QUARTER, 3000.0))
            .collect();
        // History at 0 °C; the next day -10 °C, the day after +20 °C.
        let series = temps(base, end + 2 * 86400, |h| {
            if h < end {
                0.0
            } else if h < end + 86400 {
                -10.0
            } else {
                20.0
            }
        });
        let plain = build(&samples);
        assert!((plain.at(end + 3600) - 3000.0).abs() < 1.0);
        let f = build_with(&samples, Some(term(200.0, 10.0, series)));
        assert!(f.learned && f.temp.is_some());
        // Base profile has the heating share removed.
        assert!(
            (f.weekday_quarter[0] - 1000.0).abs() < 1.0,
            "{}",
            f.weekday_quarter[0]
        );
        // Cold day: 1000 + 200 × 20; mild day: base only.
        assert!(
            (f.at(end + 3600) - 5000.0).abs() < 1.0,
            "{}",
            f.at(end + 3600)
        );
        assert!((f.at(end + 86400 + 3600) - 1000.0).abs() < 1.0);
        // Beyond the temperature forecast: the history's mean heating share.
        assert!((f.at(end + 10 * 86400) - 3000.0).abs() < 1.0);
        // A day at -10 °C is 24 h × 5 kW.
        assert!((f.energy_kwh(end, end + 86400) - 120.0).abs() < 0.5);
    }

    #[test]
    fn temperature_term_needs_temperatures_for_the_recorded_days() {
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let samples: Vec<Sample> = (0..(4 * 7 * QUARTERS))
            .map(|q| sample(base + q as i64 * SECS_PER_QUARTER, 2000.0))
            .collect();
        // Temperatures only for a period long after the history: nothing can
        // be normalised, so the plain profile is used and no term is added.
        let far = base + 400 * 86400;
        let f = build_with(
            &samples,
            Some(term(200.0, 10.0, temps(far, far + 86400, |_| -20.0))),
        );
        assert!(f.learned);
        assert!(f.temp.is_none());
        assert!((f.at(far + 3600) - 2000.0).abs() < 1.0);
        // A zero slope is the same as off.
        let f = build_with(
            &samples,
            Some(term(0.0, 10.0, temps(base, base + 86400, |_| 0.0))),
        );
        assert!(f.temp.is_none());
    }

    #[test]
    fn heating_share_never_makes_the_base_negative() {
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let end = base + 4 * 7 * 86400;
        let samples: Vec<Sample> = (0..(4 * 7 * QUARTERS))
            .map(|q| sample(base + q as i64 * SECS_PER_QUARTER, 500.0))
            .collect();
        // A slope far too steep for this house: 1000 W/°C × 10 °C > 500 W.
        let f = build_with(
            &samples,
            Some(term(1000.0, 10.0, temps(base, end + 86400, |_| 0.0))),
        );
        assert!(f.weekday_quarter.iter().all(|w| *w >= 0.0));
        assert!(f.at(end + 3600) >= 0.0);
    }

    #[test]
    fn local_days_are_consecutive() {
        let now = 1_700_000_000i64;
        let (today, tomorrow, after) = local_day_starts(now);
        assert!(today <= now && now < tomorrow && tomorrow < after);
        // 23..25 h apart (a DST change moves a day by an hour).
        for d in [tomorrow - today, after - tomorrow] {
            assert!((23 * 3600..=25 * 3600).contains(&d), "{d}");
        }
    }

    #[test]
    fn summary_uses_the_current_load_until_something_is_learned() {
        let now = 1_700_000_000i64;
        let (_, tomorrow, after) = local_day_starts(now);
        let s = summarize(&build(&[]), now, 2000.0, 1.0);
        assert!(!s.learned && !s.temp_adjusted);
        let day_h = (after - tomorrow) as f64 / 3600.0;
        assert!((s.tomorrow_kwh - 2.0 * day_h).abs() < 1e-6);
        assert!(s.tomorrow_temp_c.is_none());
    }

    #[test]
    fn empty_history_is_flat_default() {
        let f = build(&[]);
        assert!(!f.learned);
        assert!((f.at(1_000_000) - DEFAULT_LOAD_W).abs() < 1e-6);
    }

    #[test]
    fn day_curve_is_learned_and_smoothed() {
        // Four identical weeks of 15-min samples with a strong midday bump,
        // keyed to the local clock so buckets line up in any timezone and
        // each bucket clears the min-sample bar.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let mut samples = Vec::new();
        for q in 0..(4 * 7 * QUARTERS) {
            let t = base + q as i64 * SECS_PER_QUARTER;
            let (_, qq) = local_dow_quarter(t);
            let load = if (44..=52).contains(&qq) {
                1200.0
            } else {
                300.0
            };
            samples.push(sample(t, load));
        }
        let f = build(&samples);
        assert!(f.learned);
        // Midday is clearly higher than night after smoothing.
        let midday = f.weekday_quarter[3 * QUARTERS + 48];
        let night = f.weekday_quarter[3 * QUARTERS + 8];
        assert!(midday > 700.0, "midday {midday}");
        assert!(night < 400.0, "night {night}");
    }

    #[test]
    fn ev_spike_is_ignored_by_median() {
        // A single huge EV charge must not lift the whole bucket: one week of
        // spikes against four weeks of normal load keeps the median low.
        let base = 1_700_000_000i64 - (1_700_000_000 % 3600);
        let mut samples = Vec::new();
        for q in 0..(5 * 7 * QUARTERS) {
            let t = base + q as i64 * SECS_PER_QUARTER;
            let (_, qq) = local_dow_quarter(t);
            let spike = q < 7 * QUARTERS && qq == 40;
            samples.push(sample(t, if spike { 7000.0 } else { 350.0 }));
        }
        let f = build(&samples);
        let q40 = f.weekday_quarter[2 * QUARTERS + 40];
        assert!(q40 < 600.0, "ev spike leaked into the profile: {q40}");
    }
}
