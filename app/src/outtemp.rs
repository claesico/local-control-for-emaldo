// SPDX-License-Identifier: GPL-3.0-only
//
// Outdoor air temperature for the house-load forecast (keyless, Open-Meteo).
//
// A house with electric heating or a heat pump uses more energy the colder it
// is, and the learned weekday profile (`loadforecast.rs`) cannot know that
// tomorrow is ten degrees colder than the days it learned from. This module
// keeps an hourly temperature series — the recent past plus the next days — so
// the load forecast can take the weather out of the recorded load and put the
// forecast weather back in (`policy.optimizer.load_temp`).
//
// One request covers both directions: Open-Meteo's forecast endpoint returns
// `past_days` of history together with the forecast. The series is cached next
// to the price cache and merged on every refresh, so hours that have left the
// request window stay available for as long as the raw history is kept.

use crate::config::LoadTempConfig;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

pub const HOST: &str = "api.open-meteo.com";
/// Open-Meteo's limit for `past_days` on the forecast endpoint.
const MAX_PAST_DAYS: u64 = 92;
/// Hours older than this are dropped from the cache.
const KEEP_SECS: i64 = 100 * 86400;
const REFRESH_SECS: u64 = 3 * 3600;

/// UNIX seconds of the last successful refresh in this process (0 = none).
/// Part of the plan cache key, so a new forecast replans.
static UPDATED_AT: AtomicU64 = AtomicU64::new(0);

pub fn updated_at() -> u64 {
    UPDATED_AT.load(Ordering::Relaxed)
}

/// Hourly outdoor temperature, sorted by time. `hours[i]` is the UNIX start of
/// the hour `temp_c[i]` belongs to.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Series {
    #[serde(default)]
    pub latitude: f64,
    #[serde(default)]
    pub longitude: f64,
    #[serde(default)]
    pub fetched_at: i64,
    #[serde(default)]
    pub hours: Vec<i64>,
    #[serde(default)]
    pub temp_c: Vec<f64>,
}

impl Series {
    pub fn is_empty(&self) -> bool {
        self.hours.is_empty()
    }

    /// Temperature of the hour containing `ts`. Outside the series the nearest
    /// end is used for up to a day (a plan may reach a little past the
    /// forecast); further away there is no answer.
    pub fn at(&self, ts: i64) -> Option<f64> {
        let (first, last) = (*self.hours.first()?, *self.hours.last()?);
        if ts < first - 86400 || ts >= last + 3600 + 86400 {
            return None;
        }
        let hour = ts - ts.rem_euclid(3600);
        let i = match self.hours.binary_search(&hour) {
            Ok(i) => i,
            // A gap, or outside the ends: the hour before, else the first.
            Err(0) => 0,
            Err(i) => i - 1,
        };
        self.temp_c.get(i).copied()
    }

    /// Mean temperature over `[from, to)`, or None when no hour is covered.
    pub fn mean(&self, from: i64, to: i64) -> Option<f64> {
        let v: Vec<f64> = self
            .hours
            .iter()
            .zip(&self.temp_c)
            .filter(|(h, _)| **h + 3600 > from && **h < to)
            .map(|(_, t)| *t)
            .collect();
        if v.is_empty() {
            None
        } else {
            Some(v.iter().sum::<f64>() / v.len() as f64)
        }
    }

    /// Add `other`'s hours, replacing the ones both have, and drop hours older
    /// than the keep window before `now`.
    fn merge(&mut self, other: Series, now: i64) {
        let mut all: std::collections::BTreeMap<i64, f64> = self
            .hours
            .iter()
            .copied()
            .zip(self.temp_c.iter().copied())
            .collect();
        // A moved installation's old temperatures say nothing about the new place.
        if (self.latitude - other.latitude).abs() > 0.05
            || (self.longitude - other.longitude).abs() > 0.05
        {
            all.clear();
        }
        all.extend(
            other
                .hours
                .iter()
                .copied()
                .zip(other.temp_c.iter().copied()),
        );
        all.retain(|h, _| *h >= now - KEEP_SECS);
        self.hours = all.keys().copied().collect();
        self.temp_c = all.values().copied().collect();
        self.latitude = other.latitude;
        self.longitude = other.longitude;
        self.fetched_at = other.fetched_at;
    }
}

pub fn build_path(lat: f64, lon: f64, past_days: u64) -> String {
    format!(
        "/v1/forecast?latitude={lat:.5}&longitude={lon:.5}&hourly=temperature_2m\
         &past_days={}&forecast_days=3&timezone=UTC",
        past_days.clamp(1, MAX_PAST_DAYS)
    )
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    hourly: RawHourly,
}

#[derive(Deserialize, Default)]
struct RawHourly {
    #[serde(default)]
    time: Vec<String>,
    #[serde(default)]
    temperature_2m: Vec<Option<f64>>,
}

/// Parse an Open-Meteo answer. Hours without a value (the far end of a
/// forecast can be null) are left out rather than read as 0 °C.
pub fn parse(body: &str) -> Result<Series, String> {
    let raw: Raw = serde_json::from_str(body).map_err(|e| format!("json: {e}"))?;
    let mut out = Series::default();
    for (i, t) in raw.hourly.time.iter().enumerate() {
        let ts = crate::solar::parse_hour(t).ok_or_else(|| format!("bad time {t:?}"))?;
        if let Some(Some(c)) = raw.hourly.temperature_2m.get(i) {
            out.hours.push(ts);
            out.temp_c.push(*c);
        }
    }
    if out.hours.is_empty() {
        return Err("no hourly temperature".into());
    }
    Ok(out)
}

fn cache_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("outdoor-temp.json")
}

pub fn load_cached(dir: &std::path::Path) -> Option<Series> {
    let txt = std::fs::read_to_string(cache_path(dir)).ok()?;
    serde_json::from_str(&txt).ok()
}

fn store_cached(dir: &std::path::Path, s: &Series) {
    if let Ok(txt) = serde_json::to_string(s) {
        let tmp = cache_path(dir).with_extension("json.tmp");
        if std::fs::write(&tmp, txt).is_ok() {
            let _ = std::fs::rename(&tmp, cache_path(dir));
        }
    }
}

/// Fetch, merge into the cache, and return the whole series. Read-only
/// outbound HTTPS.
pub fn refresh(
    dir: &std::path::Path,
    lat: f64,
    lon: f64,
    past_days: u64,
) -> Result<Series, String> {
    let body = crate::prices::https_get(HOST, 443, &build_path(lat, lon, past_days))?;
    let mut fresh = parse(&body)?;
    let now = crate::timectl::now_unix();
    fresh.latitude = lat;
    fresh.longitude = lon;
    fresh.fetched_at = now;
    let mut series = load_cached(dir).unwrap_or_default();
    series.merge(fresh, now);
    store_cached(dir, &series);
    UPDATED_AT.store(now.max(0) as u64, Ordering::Relaxed);
    Ok(series)
}

/// The location is the one the solar forecast uses; 0/0 means "never set".
pub fn has_location(lat: f64, lon: f64) -> bool {
    lat.abs() > 0.001 || lon.abs() > 0.001
}

/// Background refresher. Reads the live config on every pass, so switching the
/// setting on, or moving the location, needs no restart.
pub fn start(
    dir: std::path::PathBuf,
    cfg: std::sync::Arc<crate::config::Store>,
    telem: std::sync::Arc<crate::telemetry::Store>,
) {
    std::thread::Builder::new()
        .name("outtemp".into())
        .spawn(move || {
            // (lat, lon) of the last good fetch and when it happened.
            let mut last: Option<(f64, f64, std::time::Instant)> = None;
            let mut retry_at: Option<std::time::Instant> = None;
            loop {
                let c = cfg.get();
                let lt: &LoadTempConfig = &c.policy.optimizer.load_temp;
                let (lat, lon) = (c.solar.latitude, c.solar.longitude);
                let now = std::time::Instant::now();
                let due = match last {
                    Some((la, lo, at)) => {
                        (la - lat).abs() > 0.0005
                            || (lo - lon).abs() > 0.0005
                            || now.duration_since(at).as_secs() >= REFRESH_SECS
                    }
                    None => true,
                };
                let waiting = retry_at.map(|t| now < t).unwrap_or(false);
                if lt.enabled && due && !waiting {
                    if !has_location(lat, lon) {
                        telem.add_event(
                            "warn",
                            "outtemp",
                            "load forecast by outdoor temperature is on, but no location is set (Settings → PV array → latitude/longitude)",
                        );
                        retry_at = Some(now + std::time::Duration::from_secs(3600));
                    } else {
                        // Enough history for every raw sample the profile learns from.
                        let past = c.history.raw_days.saturating_add(2);
                        match refresh(&dir, lat, lon, past) {
                            Ok(s) => {
                                let t = crate::timectl::now_unix();
                                telem.add_event(
                                    "info",
                                    "outtemp",
                                    format!(
                                        "outdoor temperature: {} hours, now {}",
                                        s.hours.len(),
                                        s.at(t).map(|c| format!("{c:.1} °C")).unwrap_or_else(|| "unknown".into())
                                    ),
                                );
                                last = Some((lat, lon, now));
                                retry_at = None;
                            }
                            Err(e) => {
                                telem.add_event("warn", "outtemp", format!("outdoor temperature: {e} (retry 600s)"));
                                retry_at = Some(now + std::time::Duration::from_secs(600));
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        })
        .expect("spawn outdoor temperature refresher");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(start: i64, temps: &[f64]) -> Series {
        Series {
            hours: (0..temps.len() as i64).map(|i| start + i * 3600).collect(),
            temp_c: temps.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn parse_skips_null_hours() {
        let body = r#"{"hourly":{"time":["2026-12-10T00:00","2026-12-10T01:00","2026-12-10T02:00"],
          "temperature_2m":[-2.5,null,-4.0]}}"#;
        let s = parse(body).unwrap();
        assert_eq!(s.hours.len(), 2);
        assert_eq!(s.temp_c, vec![-2.5, -4.0]);
        assert_eq!(s.hours[1] - s.hours[0], 7200);
        assert!(parse(r#"{"hourly":{"time":[],"temperature_2m":[]}}"#).is_err());
    }

    #[test]
    fn at_reads_the_containing_hour_and_holds_the_ends_for_a_day() {
        let s = series(36000, &[1.0, 2.0, 3.0]);
        assert_eq!(s.at(36000), Some(1.0));
        assert_eq!(s.at(36000 + 3599), Some(1.0));
        assert_eq!(s.at(36000 + 3600), Some(2.0));
        // Past the last hour: held for a day, then unknown.
        assert_eq!(s.at(36000 + 3 * 3600 + 100), Some(3.0));
        assert_eq!(s.at(36000 + 3 * 3600 + 86400 + 1), None);
        // Before the first hour likewise.
        assert_eq!(s.at(36000 - 100), Some(1.0));
        assert_eq!(s.at(36000 - 86400 - 1), None);
        assert_eq!(Series::default().at(0), None);
    }

    #[test]
    fn mean_covers_only_the_asked_window() {
        let s = series(0, &[0.0, 10.0, 20.0, 30.0]);
        assert_eq!(s.mean(3600, 3 * 3600), Some(15.0));
        assert_eq!(s.mean(100 * 3600, 101 * 3600), None);
    }

    #[test]
    fn merge_replaces_overlap_keeps_older_hours_and_prunes() {
        let now = 200 * 86400;
        let mut a = series(now - 5 * 3600, &[1.0, 1.0, 1.0]);
        // One hour far outside the keep window.
        a.hours.insert(0, now - KEEP_SECS - 3600);
        a.temp_c.insert(0, 99.0);
        let b = series(now - 4 * 3600, &[5.0, 5.0, 5.0, 5.0]);
        a.merge(b, now);
        assert_eq!(a.hours.len(), 5);
        assert_eq!(a.temp_c, vec![1.0, 5.0, 5.0, 5.0, 5.0]);
    }

    #[test]
    fn merge_forgets_another_location() {
        let now = 200 * 86400;
        let mut a = series(now - 10 * 3600, &[1.0, 1.0]);
        a.latitude = 55.0;
        let mut b = series(now - 2 * 3600, &[7.0]);
        b.latitude = 61.5;
        a.merge(b, now);
        assert_eq!(a.temp_c, vec![7.0]);
        assert_eq!(a.latitude, 61.5);
    }

    #[test]
    fn path_caps_past_days() {
        assert!(build_path(61.5, 23.75, 500).contains("past_days=92"));
        assert!(build_path(61.5, 23.75, 0).contains("past_days=1"));
        assert!(build_path(61.5, 23.75, 32).contains("latitude=61.50000&longitude=23.75000"));
    }
}
