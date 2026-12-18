//! Optional forecast of spot prices for the quarters the day-ahead auction
//! has not published yet. Off by default.
//!
//! Without a forecast the planner fills those quarters from the median of
//! the last days (`prices::cached_profile`), which lags a change in the
//! weather by about a week. A forecast that knows wind, temperature and
//! outages does better: over 24 Nov - 18 Dec 2026 in FI the hourly error for
//! the day after tomorrow was 3.5 c/kWh against 7.6 c/kWh for the median.
//!
//! One source so far: `nordpool-predict-fi` (Finland only), the open model
//! behind sahkovatkain.web.app. Its `deploy/prediction.json` is a plain
//! array of `[unix ms UTC, euro cents per kWh with VAT 25.5 %]`, one pair
//! per hour, about a week ahead, updated a few times a day.
//!
//! Read-only: one outbound HTTPS GET every few hours. A failed or stale
//! fetch leaves the planner on its median, as if the setting were off.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The `prices.forecast` value that turns the Finnish forecast on.
pub const NORDPOOL_PREDICT_FI: &str = "nordpool-predict-fi";
const NPF_URL: &str =
    "https://raw.githubusercontent.com/vividfog/nordpool-predict-fi/main/deploy/prediction.json";
/// The file's prices include Finnish VAT; the planner works on bare spot.
const NPF_VAT: f64 = 0.255;

/// Fetch again once the stored forecast is this old.
pub const REFRESH_SECS: i64 = 3 * 3600;
/// After a failed fetch, wait this long before the next try.
pub const RETRY_SECS: i64 = 15 * 60;
/// A forecast older than this is not used: the weather it was built on has
/// been replaced, and the median is the safer estimate.
pub const MAX_AGE_SECS: i64 = 36 * 3600;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    pub source: String,
    pub fetched_at: i64,
    /// (hour start, UNIX s; spot EUR/kWh without VAT), ascending.
    pub hours: Vec<(i64, f64)>,
}

impl Forecast {
    pub fn fresh(&self, now: i64) -> bool {
        now - self.fetched_at <= MAX_AGE_SECS
    }
}

/// The forecast source to use for this setting and price area, if any. The
/// Finnish forecast applies to area FI only; elsewhere the setting is inert.
pub fn source_for(setting: &str, area: &str) -> Option<&'static str> {
    (setting.trim() == NORDPOOL_PREDICT_FI && area.trim().eq_ignore_ascii_case("FI"))
        .then_some(NORDPOOL_PREDICT_FI)
}

/// The forecast spot price (EUR/kWh) for the hour that holds `start`.
pub fn spot_at(hours: &[(i64, f64)], start: i64) -> Option<f64> {
    let hour = start - start.rem_euclid(3600);
    hours
        .binary_search_by_key(&hour, |(t, _)| *t)
        .ok()
        .map(|i| hours[i].1)
}

/// Parse nordpool-predict-fi's `prediction.json`. Rows that are not a whole
/// hour, not a number, or outside any plausible price are dropped; fewer
/// than a day of usable hours is an error.
pub fn parse_npf(body: &str, fetched_at: i64) -> Result<Forecast, String> {
    let rows: Vec<(f64, Option<f64>)> =
        serde_json::from_str(body).map_err(|e| format!("forecast json: {e}"))?;
    let mut hours: Vec<(i64, f64)> = rows
        .into_iter()
        .filter_map(|(ms, cents)| {
            let cents = cents?;
            if !ms.is_finite() || !cents.is_finite() || ms <= 0.0 {
                return None;
            }
            let start = (ms / 1000.0).round() as i64;
            let eur = cents / 100.0 / (1.0 + NPF_VAT);
            (start % 3600 == 0 && (-1.0..=10.0).contains(&eur)).then_some((start, eur))
        })
        .collect();
    hours.sort_by_key(|(t, _)| *t);
    hours.dedup_by_key(|(t, _)| *t);
    if hours.len() < 24 {
        return Err(format!("forecast: only {} usable hours", hours.len()));
    }
    Ok(Forecast {
        source: NORDPOOL_PREDICT_FI.into(),
        fetched_at,
        hours,
    })
}

/// Fetch and parse the forecast of `source`. `fetch` is injected so tests
/// run without the network.
pub fn fetch(
    source: &str,
    now: i64,
    fetch: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Forecast, String> {
    match source {
        NORDPOOL_PREDICT_FI => parse_npf(&fetch(NPF_URL)?, now),
        other => Err(format!("unknown price forecast source {other:?}")),
    }
}

fn cache_path(dir: &Path, source: &str) -> PathBuf {
    dir.join(format!("price-forecast-{source}.json"))
}

/// The forecast stored by an earlier run, so a restart does not wait for
/// the network.
pub fn load(dir: &Path, source: &str) -> Option<Forecast> {
    let txt = std::fs::read_to_string(cache_path(dir, source)).ok()?;
    serde_json::from_str::<Forecast>(&txt)
        .ok()
        .filter(|f| f.source == source)
}

pub fn store(dir: &Path, f: &Forecast) {
    if let Ok(txt) = serde_json::to_string(f) {
        let _ = std::fs::write(cache_path(dir, &f.source), txt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(first_hour: i64, cents: &[f64]) -> String {
        let rows: Vec<String> = cents
            .iter()
            .enumerate()
            .map(|(i, c)| format!("[{}.0, {c}]", (first_hour + i as i64 * 3600) * 1000))
            .collect();
        format!("[{}]", rows.join(", "))
    }

    #[test]
    fn npf_prices_lose_their_vat_and_become_eur_per_kwh() {
        let t0 = 1_797_372_000; // a whole hour
        let cents: Vec<f64> = (0..48).map(|i| 12.55 + i as f64).collect();
        let f = parse_npf(&body(t0, &cents), 1000).unwrap();
        assert_eq!(f.source, NORDPOOL_PREDICT_FI);
        assert_eq!(f.fetched_at, 1000);
        assert_eq!(f.hours.len(), 48);
        // 12.55 c with VAT 25.5 % is 10 c without: 0.10 EUR/kWh.
        assert!((f.hours[0].1 - 0.10).abs() < 1e-12, "{}", f.hours[0].1);
        // Every quarter of an hour reads that hour's price.
        assert_eq!(spot_at(&f.hours, t0 + 2700), Some(f.hours[0].1));
        assert_eq!(spot_at(&f.hours, t0 + 3600), Some(f.hours[1].1));
        assert_eq!(spot_at(&f.hours, t0 - 900), None);
        assert_eq!(spot_at(&f.hours, t0 + 48 * 3600), None);
    }

    #[test]
    fn npf_drops_bad_rows_and_refuses_a_short_file() {
        let t0 = 1_797_372_000;
        let mut rows: Vec<String> = (0..30)
            .map(|i| format!("[{}.0, 8.0]", (t0 + i * 3600) * 1000))
            .collect();
        rows.push(format!("[{}.0, null]", (t0 + 30 * 3600) * 1000)); // no value
        rows.push(format!("[{}.0, 8.0]", (t0 + 31 * 3600 + 60) * 1000)); // not a whole hour
        rows.push(format!("[{}.0, 999999.0]", (t0 + 32 * 3600) * 1000)); // absurd
        rows.push(format!("[{}.0, 9.0]", t0 * 1000)); // a repeated hour
        let f = parse_npf(&format!("[{}]", rows.join(",")), 0).unwrap();
        assert_eq!(f.hours.len(), 30);
        assert!(f.hours.windows(2).all(|w| w[0].0 < w[1].0));

        assert!(parse_npf(&body(t0, &[8.0; 23]), 0).is_err());
        assert!(parse_npf("{\"not\":\"an array\"}", 0).is_err());
        assert!(parse_npf("<html>rate limited</html>", 0).is_err());
    }

    #[test]
    fn the_finnish_forecast_is_for_area_fi_only_and_off_by_default() {
        assert_eq!(source_for("", "FI"), None);
        assert_eq!(
            source_for(NORDPOOL_PREDICT_FI, "FI"),
            Some(NORDPOOL_PREDICT_FI)
        );
        assert_eq!(
            source_for(NORDPOOL_PREDICT_FI, "fi"),
            Some(NORDPOOL_PREDICT_FI)
        );
        assert_eq!(source_for(NORDPOOL_PREDICT_FI, "SE3"), None);
        assert_eq!(source_for("something-else", "FI"), None);
        assert_eq!(
            crate::config::PricesConfig::default().forecast,
            "",
            "off unless chosen"
        );
    }

    #[test]
    fn fetch_goes_to_the_source_and_the_cache_round_trips() {
        let t0 = 1_797_372_000;
        let mut asked = String::new();
        let f = fetch(NORDPOOL_PREDICT_FI, 77, |url| {
            asked = url.to_string();
            Ok(body(t0, &[10.0; 30]))
        })
        .unwrap();
        assert!(asked.ends_with("/deploy/prediction.json"), "{asked}");
        assert!(fetch("nope", 0, |_| Ok(String::new())).is_err());
        assert!(fetch(NORDPOOL_PREDICT_FI, 0, |_| Err("offline".into())).is_err());

        let dir = std::env::temp_dir().join(format!("lce-price-forecast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(load(&dir, NORDPOOL_PREDICT_FI), None);
        store(&dir, &f);
        assert_eq!(load(&dir, NORDPOOL_PREDICT_FI), Some(f.clone()));
        assert_eq!(load(&dir, "another-source"), None);
        assert!(f.fresh(77 + MAX_AGE_SECS));
        assert!(!f.fresh(77 + MAX_AGE_SECS + 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
