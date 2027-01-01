// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Nordpool day-ahead price feed (keyless Data Portal API) plus an on-disk
// two-day cache.
//
//   GET https://dataportal-api.nordpoolgroup.com/api/DayAheadPrices
//         ?date=YYYY-MM-DD&market=DayAhead&deliveryArea=SE4&currency=EUR
//
// Response: {"deliveryDateCET":"...","version":N,"multiAreaEntries":[
//   {"deliveryStart":"2026-11-24T23:00:00Z","deliveryEnd":"...",
//    "entryPerArea":{"SE4":225.63}}, ...]}
//
// 96 quarter-hour entries per local delivery day; price in EUR/MWh.
// Prices are immutable once a day is published, so the cache only needs a
// refetch when a calendar day rolls over or tomorrow's `version` changes.

use crate::timectl;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const API_HOST: &str = "dataportal-api.nordpoolgroup.com";
pub const API_PORT: u16 = 443;
pub const PATH: &str = "/api/DayAheadPrices";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Slot {
    /// Slot start, UNIX seconds (UTC).
    pub start: i64,
    /// Spot price EUR/MWh (integer source value kept as f64).
    pub eur_mwh: f64,
}

impl Slot {
    pub fn eur_kwh(&self) -> f64 {
        self.eur_mwh / 1000.0
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Prices {
    pub delivery_area: String,
    pub currency: String,
    /// Local delivery date the cache was built for (`YYYY-MM-DD`).
    pub today: String,
    pub tomorrow: Option<String>,
    pub version_today: Option<i64>,
    pub version_tomorrow: Option<i64>,
    pub fetched_at: i64,
    /// The local day's slots then the 96 of tomorrow's delivery day (if
    /// known), sorted by start. East of Central European time the local day
    /// begins in yesterday's delivery day, so those slots are here too.
    pub slots: Vec<Slot>,
}

fn offset_at(fixed: Option<i64>, ts: i64) -> i64 {
    fixed.unwrap_or_else(|| timectl::local_offset_secs(ts))
}

impl Prices {
    /// Mean EUR/MWh for the slots of a given local date.
    pub fn day_mean(&self, local_date: &str, offset: Option<i64>) -> Option<f64> {
        let v: Vec<f64> = self
            .slots
            .iter()
            .filter(|s| timectl::date_string(s.start, offset_at(offset, s.start)) == local_date)
            .map(|s| s.eur_mwh)
            .collect();
        if v.is_empty() {
            None
        } else {
            Some(v.iter().sum::<f64>() / v.len() as f64)
        }
    }
}

/// Raw API shape (the fields we use).
#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    version: Option<i64>,
    #[serde(rename = "multiAreaEntries", default)]
    entries: Vec<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(rename = "deliveryStart")]
    delivery_start: String,
    #[serde(rename = "entryPerArea", default)]
    per_area: std::collections::BTreeMap<String, Option<f64>>,
}

/// Parse `YYYY-MM-DDTHH:MM:SSZ` to UNIX seconds (UTC only; Nordpool always
/// emits Z here).
pub fn parse_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |a: usize, n: usize| -> Option<i64> { s.get(a..a + n)?.parse().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (h, mi, se) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    Some(timectl::ymd_to_unix_days(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

/// Parse a day's JSON into slots for `area`.
pub fn parse_day(body: &str, area: &str) -> Result<(Option<i64>, Vec<Slot>), String> {
    let t = body.trim();
    // Some Nordpool responses for unpublished/future days are a bare
    // integer (e.g. "2") rather than an object; treat as "no data".
    if !t.starts_with('{') {
        return Ok((None, Vec::new()));
    }
    let raw: Raw = serde_json::from_str(t).map_err(|e| format!("json: {e}"))?;
    let mut slots = Vec::with_capacity(raw.entries.len());
    for e in raw.entries {
        let start = parse_utc(&e.delivery_start)
            .ok_or_else(|| format!("bad deliveryStart {:?}", e.delivery_start))?;
        if let Some(Some(price)) = e.per_area.get(area) {
            slots.push(Slot {
                start,
                eur_mwh: *price,
            });
        }
    }
    slots.sort_by_key(|s| s.start);
    Ok((raw.version, slots))
}

pub fn build_url(area: &str, date: &str, currency: &str) -> String {
    format!(
        "https://{API_HOST}{PATH}?date={date}&market=DayAhead&deliveryArea={area}&currency={currency}"
    )
}

fn cache_path(dir: &Path, area: &str, date: &str) -> PathBuf {
    dir.join(format!("prices-{area}-{date}.json"))
}

/// Load a cached day file (top-level shape of `Prices` is fine to reuse; we
/// only need the slots/version). Check market, date and currency before use.
fn load_cached(path: &Path) -> Option<Prices> {
    let txt = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Prices>(&txt).ok()
}

fn matching_day(path: &Path, area: &str, currency: &str, date: &str) -> Option<Prices> {
    load_cached(path).filter(|p| {
        p.currency == currency && p.delivery_area == area && p.today == date && !p.slots.is_empty()
    })
}

fn store_cached(path: &Path, p: &Prices) {
    if let Ok(txt) = serde_json::to_string_pretty(p) {
        let _ = std::fs::write(path, txt);
    }
}

/// Local spot-cache context (cache dir, Nordpool area, currency) registered from
/// the price feed setup so local planners can read the cached Nordpool spot
/// files without doing network requests or touching vendor services.
static LOCAL_CACHE_CTX: std::sync::OnceLock<std::sync::Mutex<Option<(PathBuf, String, String)>>> =
    std::sync::OnceLock::new();

pub fn set_local_cache_context(dir: PathBuf, area: String, currency: String) {
    let cell = LOCAL_CACHE_CTX.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = cell.lock() {
        *g = Some((dir, area, currency));
    }
}

/// Directory holding local price cache files (`prices-<area>-<date>.json` and
/// non-secret local caches such as `vendor_cloud_price_template.json`).
pub(crate) fn local_cache_dir() -> Option<PathBuf> {
    LOCAL_CACHE_CTX.get().and_then(|cell| {
        cell.lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(dir, _, _)| dir.clone()))
    })
}

#[cfg(test)]
static LOCAL_CACHE_CTX_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serialize tests that override the process-global local cache context or run
/// planners (`phone`/`vendor`) that read it.
#[cfg(test)]
pub fn local_cache_test_guard() -> std::sync::MutexGuard<'static, ()> {
    LOCAL_CACHE_CTX_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub fn clear_local_cache_context() {
    let cell = LOCAL_CACHE_CTX.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = cell.lock() {
        *g = None;
    }
}

/// Read cached day-ahead spot slots in `[from_ts, to_ts)` from the local
/// `prices-<area>-<date>.json` files only. Never performs network fetches.
/// Values are in the cached `currency` unit (`eur_mwh` field = price/MWh in that
/// currency); ratios between them are currency-independent.
pub fn local_cached_spot_range(from_ts: i64, to_ts: i64) -> Vec<(i64, f64)> {
    let cell = LOCAL_CACHE_CTX.get_or_init(|| std::sync::Mutex::new(None));
    let ctx = cell.lock().ok().and_then(|g| g.clone());
    let Some((dir, area, currency)) = ctx else {
        return Vec::new();
    };
    if from_ts >= to_ts {
        return Vec::new();
    }
    // Collect every local delivery date touched by [from_ts, to_ts).
    let mut dates: Vec<String> = Vec::new();
    let mut t = from_ts;
    while t < to_ts {
        let d = timectl::date_string(t, timectl::local_offset_secs(t));
        if dates.last() != Some(&d) {
            dates.push(d);
        }
        t += 3600;
    }
    let last_t = to_ts - 1;
    let d = timectl::date_string(last_t, timectl::local_offset_secs(last_t));
    if dates.last() != Some(&d) {
        dates.push(d);
    }
    let mut out: Vec<Slot> = Vec::new();
    for date in dates {
        let path = cache_path(&dir, &area, &date);
        if let Some(p) = matching_day(&path, &area, &currency, &date) {
            out.extend(p.slots);
        }
    }
    out.retain(|s| s.start >= from_ts && s.start < to_ts);
    out.sort_by_key(|s| s.start);
    out.dedup_by_key(|s| s.start);
    out.into_iter().map(|s| (s.start, s.eur_mwh)).collect()
}

/// Fetch one local delivery day. Tries the cache first; on a miss fetches the
/// API. `fetcher` is injected so the bench can run without network.
pub fn day(
    dir: &Path,
    area: &str,
    currency: &str,
    date: &str,
    mut fetcher: impl FnMut(&str) -> Result<String, String>,
) -> Result<(Option<i64>, Vec<Slot>), String> {
    let path = cache_path(dir, area, date);

    let body = match fetcher(&build_url(area, date, currency)) {
        Ok(b) if !b.trim().is_empty() => b,
        // Empty body (HTTP 204) = day not published yet; or a network error.
        _ => {
            if let Some(cached) = matching_day(&path, area, currency, date) {
                return Ok((cached.version_today, cached.slots));
            }
            return Err(format!("no data for {date} @ {area}"));
        }
    };

    let (version, slots) = parse_day(&body, area)?;
    if slots.is_empty() {
        return Err(format!("no slots for {area} on {date}"));
    }
    let p = Prices {
        delivery_area: area.into(),
        currency: currency.into(),
        today: date.into(),
        version_today: version,
        fetched_at: timectl::now_unix(),
        slots: slots.clone(),
        ..Default::default()
    };
    store_cached(&path, &p);
    Ok((version, slots))
}

/// Refresh today (+ tomorrow when published) into one `Prices` object.
/// Also fetches yesterday's day file once into the per-day cache when it is
/// not already cached (local planners' M1 reference window spans yesterday
/// 13:30 to today 24:00 local). Of yesterday's slots only those that fall on
/// the local date today are part of the returned `Prices`: a delivery day runs
/// midnight to midnight Central European time, which is 01:00 to 01:00 in
/// Finland and the Baltics, so their first hour is in yesterday's file.
/// `offset_secs` is the local UTC offset used to key delivery days.
/// Delete per-day price cache files (`prices-<area>-YYYY-MM-DD.json`) whose
/// date is older than `keep_days` relative to `today`. The `-latest.json`
/// combined view is never touched. Best-effort.
pub fn prune_cache(dir: &Path, area: &str, today: &str, keep_days: u64) {
    let prefix = format!("prices-{area}-");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let today_days = crate::timectl::ymd_to_unix_days_from_str(today);
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) || !name.ends_with(".json") || name.contains("latest") {
            continue;
        }
        // extract the date part between prefix and ".json"
        let date = &name[prefix.len()..name.len() - 5];
        if let Some(file_days) = crate::timectl::ymd_to_unix_days_from_str(date) {
            if let Some(td) = today_days {
                if td - file_days > keep_days as i64 {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Like `refresh` but with an explicit price-cache retention in days.
pub fn refresh_keep(
    dir: &Path,
    area: &str,
    currency: &str,
    offset_secs: i64,
    keep_days: u64,
    fetcher: impl FnMut(&str) -> Result<String, String>,
) -> Result<Prices, String> {
    let now = timectl::now_unix();
    refresh_at(now, dir, area, currency, offset_secs, keep_days, fetcher)
}

fn refresh_at(
    now: i64,
    dir: &Path,
    area: &str,
    currency: &str,
    offset_secs: i64,
    keep_days: u64,
    mut fetcher: impl FnMut(&str) -> Result<String, String>,
) -> Result<Prices, String> {
    let today = timectl::date_string(now, offset_secs);
    let tomorrow = timectl::date_string(now + 86400, offset_secs);

    let mut out = Prices {
        delivery_area: area.into(),
        currency: currency.into(),
        today: today.clone(),
        fetched_at: now,
        ..Default::default()
    };

    let (tv, mut slots) = day(dir, area, currency, &today, &mut fetcher)?;
    out.version_today = tv;

    // Local planners compute M1 over [yesterday 13:30 local, today 24:00 local);
    // on a fresh install (or after a cache gap) yesterday's day file is missing
    // and M1 falls back to today's mean. Fetch yesterday once when missing on
    // disk; already-cached past days are never re-fetched. Best-effort so an
    // unavailable yesterday never fails the today/tomorrow refresh.
    let today_days = timectl::ymd_to_unix_days_from_str(&today).unwrap_or(0);
    let yesterday = timectl::date_string((today_days - 1) * 86_400, 0);
    if let Ok(yslots) = published_day(dir, area, currency, &yesterday, &mut fetcher) {
        // The local day's first hour, where the delivery day starts later.
        slots.extend(
            yslots
                .into_iter()
                .filter(|s| timectl::date_string(s.start, offset_secs) == today),
        );
    }

    // Tomorrow is optional: before ~13:00 the API 400s / returns no slots.
    if let Ok((dv, tslots)) = day(dir, area, currency, &tomorrow, &mut fetcher) {
        if !tslots.is_empty() {
            out.tomorrow = Some(tomorrow.clone());
            out.version_tomorrow = dv;
            slots.extend(tslots);
        }
    }
    slots.sort_by_key(|s| s.start);
    slots.dedup_by_key(|s| s.start);
    out.slots = slots;
    // Persist the combined view for fast reload.
    store_cached(&dir.join(format!("prices-{area}-latest.json")), &out);
    // Housekeeping: drop per-day cache files older than the retention, but
    // never the history the Plan graph can ask for.
    prune_cache(dir, area, &today, keep_days.max(HISTORY_DAYS));
    Ok(out)
}

/// How far back `range` serves published prices (the Plan graph's history).
/// (The range/rate machinery below is ported from Hannes Westman's fork.)
pub const HISTORY_DAYS: u64 = 31;

/// Fetch a URL with this module's HTTPS client (used by the web API's price
/// range endpoint and the FX-rate cache).
pub fn fetch_url(url: &str) -> Result<String, String> {
    let rest = url
        .split_once("://")
        .map(|(_, r)| r)
        .ok_or_else(|| "bad url".to_string())?;
    let (hostport, pathq) = rest.split_once('/').ok_or_else(|| "bad url".to_string())?;
    let host = hostport.split(':').next().unwrap_or(hostport);
    https_get(host, API_PORT, &format!("/{pathq}"))
}

/// Nord Pool's own rate (units of `currency` per EUR) in a day response.
pub fn parse_rate(body: &str) -> Option<f64> {
    let reply: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    reply["exchangeRate"]
        .as_f64()
        .filter(|r| r.is_finite() && *r > 0.0)
}

/// Exchange rate per delivery date, from Nord Pool. A published day keeps its
/// rate, so each is asked for once and remembered.
pub fn day_rates(
    dir: &Path,
    area: &str,
    currency: &str,
    dates: &[String],
    mut fetcher: impl FnMut(&str) -> Result<String, String>,
) -> std::collections::BTreeMap<String, f64> {
    let path = dir.join(format!("rates-{currency}.json"));
    let mut known: std::collections::BTreeMap<String, f64> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let mut changed = false;
    for date in dates {
        if known.contains_key(date) {
            continue;
        }
        let url = build_url(area, date, currency);
        if let Some(rate) = fetcher(&url).ok().as_deref().and_then(parse_rate) {
            known.insert(date.clone(), rate);
            changed = true;
        }
    }
    // ISO dates sort by age, so the first entries are the oldest.
    while known.len() > 2 * HISTORY_DAYS as usize {
        known.pop_first();
    }
    if changed {
        if let Err(e) = store_rates(&path, &known) {
            eprintln!("prices: cannot save {}: {e}", path.display());
        }
    }
    known
}

fn store_rates(
    path: &Path,
    rates: &std::collections::BTreeMap<String, f64>,
) -> std::io::Result<()> {
    let partial = path.with_extension("json.tmp");
    std::fs::write(&partial, serde_json::to_string(rates)?)?;
    std::fs::rename(partial, path)
}

/// A published day never changes, so the cache is preferred over the API.
fn published_day(
    dir: &Path,
    area: &str,
    currency: &str,
    date: &str,
    fetcher: impl FnMut(&str) -> Result<String, String>,
) -> Result<Vec<Slot>, String> {
    match matching_day(&cache_path(dir, area, date), area, currency, date) {
        Some(c) => Ok(c.slots),
        _ => day(dir, area, currency, date, fetcher).map(|(_, slots)| slots),
    }
}

/// Slots starting in `[from, to)`, and the delivery dates that could not be
/// had. The span is cut to the newest `HISTORY_DAYS` before `to`.
pub fn range(
    dir: &Path,
    area: &str,
    currency: &str,
    offset_secs: i64,
    (from, to): (i64, i64),
    mut fetcher: impl FnMut(&str) -> Result<String, String>,
) -> (Vec<Slot>, Vec<String>) {
    let from = from.max(to.saturating_sub(HISTORY_DAYS as i64 * 86_400));
    let mut slots = Vec::new();
    let mut missing = Vec::new();
    if from >= to {
        return (slots, missing);
    }
    let first = (from + offset_secs).div_euclid(86_400);
    let last = (to - 1 + offset_secs).div_euclid(86_400);
    for day_number in first..=last {
        let date = timectl::date_string(day_number * 86_400, 0);
        match published_day(dir, area, currency, &date, &mut fetcher) {
            Ok(found) => {
                // East of Central European time the local day starts up to an
                // hour before its delivery day: that hour is in the day before.
                let gap = found.first().map_or(0, |s| s.start - from);
                if day_number == first && (1..=3600).contains(&gap) {
                    let before = timectl::date_string((first - 1) * 86_400, 0);
                    if let Ok(tail) = published_day(dir, area, currency, &before, &mut fetcher) {
                        slots.extend(tail);
                    }
                }
                slots.extend(found);
            }
            Err(_) => missing.push(date),
        }
    }
    slots.retain(|s| s.start >= from && s.start < to);
    slots.sort_by_key(|s| s.start);
    slots.dedup_by_key(|s| s.start);
    (slots, missing)
}

/// Minimal HTTPS GET using the crate's rustls client config.
pub fn https_get(host: &str, port: u16, path: &str) -> Result<String, String> {
    use rustls::StreamOwned;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let ip = crate::dns::resolve(host).map_err(|e| format!("resolve {host}: {e}"))?;
    let addr = SocketAddr::new(ip, port);
    let sock = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(10))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    let cfg = crate::tls::client_config(false);
    let name = crate::tls::server_name(host)?;
    let conn = rustls::ClientConnection::new(cfg, name).map_err(|e| format!("tls: {e}"))?;
    let mut tls = StreamOwned::new(conn, sock);
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: emaldo-driver\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp)
        .map_err(|e| format!("read: {e}"))?;
    // Split on bytes and de-chunk on bytes: the chunk framing's offsets are
    // byte counts, so the text must be decoded only after the chunks are cut.
    // A lossy conversion first would turn an invalid byte into the 3-byte
    // U+FFFD and shift every later offset — a slice could then land
    // mid-character and panic (seen on a live Energi Data Service payload).
    let sep = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed http response".to_string())?;
    let head = String::from_utf8_lossy(&resp[..sep]);
    let body_bytes = &resp[sep + 4..];
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        String::from_utf8_lossy(&dechunk(body_bytes)).into_owned()
    } else {
        String::from_utf8_lossy(body_bytes).into_owned()
    };
    let status = head.lines().next().unwrap_or("");
    if status.contains(" 204") || body.trim().is_empty() {
        // Nordpool answers 204 (empty body) for a day not yet published.
        return Ok(String::new());
    }
    if !status.contains(" 200") {
        return Err(format!("http: {status}"));
    }
    Ok(body)
}

/// Decode a chunked HTTP body if it uses `<hexlen>\r\n<data>\r\n` framing;
/// pass through otherwise. Runs on the raw bytes — see the caller.
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut rest = body;
    let mut out = Vec::new();
    let mut first = true;
    loop {
        let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") else {
            if first {
                return body.to_vec();
            }
            break;
        };
        let size_s = std::str::from_utf8(&rest[..nl])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let Ok(size) = usize::from_str_radix(&size_s, 16) else {
            // Not chunked: return original.
            return body.to_vec();
        };
        first = false;
        if size == 0 {
            break;
        }
        let start = nl + 2;
        let end = (start + size).min(rest.len());
        out.extend_from_slice(&rest[start..end]);
        rest = rest.get(end + 2..).unwrap_or(&[]);
    }
    out
}

/// Convenience wrapper used by the background refresher / CLI.
pub fn refresh_live(
    dir: &Path,
    area: &str,
    currency: &str,
    offset_secs: i64,
) -> Result<Prices, String> {
    refresh_live_keep(dir, area, currency, offset_secs, 3)
}

pub fn refresh_live_keep(
    dir: &Path,
    area: &str,
    currency: &str,
    offset_secs: i64,
    keep_days: u64,
) -> Result<Prices, String> {
    refresh_keep(dir, area, currency, offset_secs, keep_days, |url| {
        let rest = url
            .split_once("://")
            .map(|(_, r)| r)
            .ok_or_else(|| "bad url".to_string())?;
        let (hostport, pathq) = rest.split_once('/').ok_or_else(|| "bad url".to_string())?;
        let host = hostport.split(':').next().unwrap_or(hostport);
        https_get(host, API_PORT, &format!("/{pathq}"))
    })
}

/// Settings for the background refresher.
#[derive(Clone, Debug)]
pub struct Refresher {
    pub area: String,
    pub currency: String,
    /// None follows the system zone, including changes while running.
    pub offset: Option<i64>,
    pub refresh_secs: u64,
    /// Per-day price cache retention.
    pub keep_days: u64,
    /// Days of price profile to publish (0 = no profile).
    pub profile_days: u32,
    /// `prices.forecast`: the price forecast source ("" = none).
    pub forecast: String,
}

/// Background refresher: fetch today+tomorrow and publish a compact view into
/// the telemetry store. Read-only (outbound HTTPS GET). Refreshes every
/// `refresh_secs`; a failed fetch keeps the last good data. `profile_days`
/// > 0 also publishes the median price profile built from the per-day cache.
pub fn start(
    dir: std::path::PathBuf,
    r: Refresher,
    telem: std::sync::Arc<crate::telemetry::Store>,
) {
    set_local_cache_context(dir.clone(), r.area.clone(), r.currency.clone());
    let profile_days = r.profile_days;
    std::thread::Builder::new()
        .name("prices".into())
        .spawn(move || {
            let mut last_ok: Option<Prices> = None;
            let mut last_profile: Option<(Vec<f64>, Vec<f64>, u32)> = None;
            let mut delay = 0u64;
            // Optional forecast for unpublished quarters (off by default).
            let forecast_source = crate::price_forecast::source_for(&r.forecast, &r.area);
            let mut forecast = forecast_source.and_then(|s| crate::price_forecast::load(&dir, s));
            let mut forecast_next_try = 0i64;
            loop {
                if delay > 0 {
                    std::thread::sleep(std::time::Duration::from_secs(delay.min(300)));
                }
                if let Some(source) = forecast_source {
                    let now = timectl::now_unix();
                    let due = forecast
                        .as_ref()
                        .is_none_or(|f| now - f.fetched_at >= crate::price_forecast::REFRESH_SECS);
                    if due && now >= forecast_next_try {
                        match crate::price_forecast::fetch(source, now, fetch_url) {
                            Ok(f) => {
                                crate::price_forecast::store(&dir, &f);
                                telem.add_event(
                                    "info",
                                    "prices",
                                    format!("forecast {source}: {} hours", f.hours.len()),
                                );
                                forecast = Some(f);
                            }
                            Err(e) => {
                                forecast_next_try = now + crate::price_forecast::RETRY_SECS;
                                telem.add_event(
                                    "warn",
                                    "prices",
                                    format!("forecast {source}: {e} (the median estimate is used meanwhile)"),
                                );
                            }
                        }
                    }
                }
                let offset = offset_at(r.offset, timectl::now_unix());
                match refresh_live_keep(&dir, &r.area, &r.currency, offset, r.keep_days) {
                    Ok(p) => {
                        if profile_days > 0 {
                            if let Some(prof) = cached_profile(
                                &dir,
                                &r.area,
                                &p.currency,
                                &p.today,
                                offset,
                                profile_days,
                            ) {
                                last_profile = Some(prof);
                            }
                        }
                        publish(&telem, &p, r.offset, last_profile.as_ref(), forecast.as_ref());
                        telem.add_event(
                            "info",
                            "prices",
                            format!(
                                "{} {}: {} slots, today mean {:?} EUR/MWh",
                                p.delivery_area,
                                p.currency,
                                p.slots.len(),
                                p.day_mean(&p.today, r.offset)
                                    .map(|v| (v * 100.0).round() / 100.0)
                            ),
                        );
                        last_ok = Some(p);
                        delay = r.refresh_secs.max(300);
                    }
                    Err(e) => {
                        if let Some(p) = &last_ok {
                            publish(&telem, p, r.offset, last_profile.as_ref(), forecast.as_ref());
                        }
                        telem.add_event(
                            "warn",
                            "prices",
                            format!("refresh: {e} (retrying in 120s)"),
                        );
                        delay = 120;
                    }
                }
            }
        })
        .expect("spawn prices refresher");
}

/// Synthetic "tomorrow": today's slots shifted +24 h. Used while the
/// day-ahead auction for tomorrow is still unpublished (Nordpool posts it
/// around midday) so the optimizer can already place tonight's charging
/// against tomorrow's expected price shape. +86400 maps local wall time an
/// hour off on DST switch days — acceptable for an estimate.
fn estimated_tomorrow(p: &Prices, offset: i64) -> Vec<Slot> {
    p.slots
        .iter()
        .filter(|s| timectl::date_string(s.start, offset) == p.today)
        .map(|s| Slot {
            start: s.start + 86400,
            eur_mwh: s.eur_mwh,
        })
        .collect()
}

/// Median spot price (EUR/kWh) per quarter of the local day, over the last
/// `days` complete published delivery days before `today`, read from the
/// per-day price cache only (no network; a quiet day with a cold cache
/// returns fewer days or none). Returns the 96 median values, the 96
/// rolling day-after values and the day count, or `None` below
/// `MIN_PROFILE_DAYS` days. Quarter index is
/// `((start + offset) mod 86 400) / 900`, so it drifts an hour across a DST
/// switch day — the same accepted inaccuracy as `estimated_tomorrow`.
pub const MIN_PROFILE_DAYS: u32 = 3;

pub fn cached_profile(
    dir: &Path,
    area: &str,
    currency: &str,
    today: &str,
    offset: i64,
    days: u32,
) -> Option<(Vec<f64>, Vec<f64>, u32)> {
    if days == 0 {
        return None;
    }
    let today_days = timectl::ymd_to_unix_days_from_str(today)?;
    // Per quarter the most recent complete days first (back = 1 is
    // yesterday), so the day-after window can take the newest `used - 1`.
    let mut vals: Vec<Vec<f64>> = vec![Vec::new(); 96];
    let mut used = 0u32;
    for back in 1..=days {
        let day = today_days - back as i64;
        let date = timectl::date_string(day * 86_400, 0);
        let Some(c) = matching_day(&cache_path(dir, area, &date), area, currency, &date) else {
            continue;
        };
        used += 1;
        for s in &c.slots {
            let q = (s.start + offset).rem_euclid(86_400) / 900;
            vals[q as usize].push(s.eur_kwh());
        }
    }
    if used < MIN_PROFILE_DAYS {
        return None;
    }
    let grand: Vec<f64> = vals.iter().flatten().copied().collect();
    let fill = median(&mut grand.clone());
    // Clone per quarter so `vals` keeps its newest-first order for the
    // day-after window below (`median` sorts its argument in place).
    let profile = (0..96)
        .map(|q| {
            if vals[q].is_empty() {
                fill
            } else {
                median(&mut vals[q].clone())
            }
        })
        .collect::<Vec<f64>>();
    // Day-after-tomorrow estimate: the same per-quarter median shape, but
    // with the window rolled one day forward so it uses the estimated
    // tomorrow (the median profile) as one day plus the `used - 1` most
    // recent real days. This keeps a far day near the recent median instead
    // of pulling it toward the current horizon's mean.
    let keep = used.saturating_sub(1) as usize;
    let day_after = (0..96)
        .map(|q| {
            let mut w: Vec<f64> = vals[q].iter().take(keep).copied().collect();
            w.push(profile[q]);
            median(&mut w)
        })
        .collect();
    Some((profile, day_after, used))
}

/// Median of a slice (mean of the two middle values for even lengths).
fn median(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = vals.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) / 2.0
    }
}

/// The slots the planner sees at `now`: the running one and all known later
/// ones, then today's mirrored for tomorrow while that is unpublished.
fn upcoming(p: &Prices, offset: Option<i64>, now: i64) -> Vec<crate::telemetry::PriceSlot> {
    let in_window = |start: i64| start + 900 > now && start <= now + 48 * 3600;
    let to_slot = |s: &Slot, estimated: bool| crate::telemetry::PriceSlot {
        start: s.start as u64,
        local_hhmm: timectl::local_hhmm(s.start, offset_at(offset, s.start)),
        eur_kwh: s.eur_kwh(),
        estimated,
    };
    let mut next: Vec<crate::telemetry::PriceSlot> = p
        .slots
        .iter()
        .filter(|s| in_window(s.start))
        .take(192)
        .map(|s| to_slot(s, false))
        .collect();
    if p.tomorrow.is_none() {
        // Where the delivery day ends after local midnight, tomorrow's first
        // hour is already published: the estimate starts after it.
        let known = next.last().map_or(0, |s| s.start as i64);
        next.extend(
            estimated_tomorrow(p, offset_at(offset, p.fetched_at))
                .iter()
                .filter(|s| s.start > known && in_window(s.start))
                .map(|s| to_slot(s, true)),
        );
    }
    next
}

fn publish(
    telem: &crate::telemetry::Store,
    p: &Prices,
    offset: Option<i64>,
    profile: Option<&(Vec<f64>, Vec<f64>, u32)>,
    forecast: Option<&crate::price_forecast::Forecast>,
) {
    let now = timectl::now_unix();
    // A forecast too old to trust is not handed to the planner.
    let forecast = forecast.filter(|f| f.fresh(now));
    let forecast_hours: Vec<(i64, f64)> = forecast
        .map(|f| {
            f.hours
                .iter()
                .copied()
                .filter(|(t, _)| t + 3600 > now)
                .collect()
        })
        .unwrap_or_default();
    let next = upcoming(p, offset, now);
    telem.update(|st| {
        st.prices = crate::telemetry::PricesState {
            enabled: true,
            area: p.delivery_area.clone(),
            currency: p.currency.clone(),
            today: p.today.clone(),
            tomorrow: p.tomorrow.clone(),
            updated_at: p.fetched_at as u64,
            today_mean_eur_mwh: p.day_mean(&p.today, offset),
            tomorrow_mean_eur_mwh: p.tomorrow.as_deref().and_then(|d| p.day_mean(d, offset)),
            slots: p.slots.len(),
            next_slots: next,
            price_profile: profile.map(|(v, _, _)| v.clone()).unwrap_or_default(),
            price_day_after: profile.map(|(_, da, _)| da.clone()).unwrap_or_default(),
            price_profile_days: profile.map(|(_, _, d)| *d).unwrap_or(0),
            forecast_source: forecast.map(|f| f.source.clone()).unwrap_or_default(),
            forecast_updated_at: forecast.map(|f| f.fetched_at.max(0) as u64).unwrap_or(0),
            forecast_hours_ahead: forecast_hours.len() as u32,
            price_forecast: forecast_hours,
        };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Finland in winter (UTC+2): midnight on 2026-12-31 there, and the API's
    /// answers, whose delivery days start at 23:00 UTC the day before. Each
    /// quarter's price is its own number in the delivery day plus 1000 times
    /// the day of the month.
    const FI_OFFSET: i64 = 7200;

    fn fi_midnight() -> i64 {
        parse_utc("2026-12-30T22:00:00Z").unwrap()
    }

    fn fi_api(last_published: &str) -> impl FnMut(&str) -> Result<String, String> + '_ {
        move |url| {
            let date = url.split("date=").nth(1).unwrap()[..10].to_string();
            if date.as_str() > last_published {
                return Ok(String::new());
            }
            let first = timectl::ymd_to_unix_days_from_str(&date).unwrap() * 86_400 - 3600;
            let base = date[8..].parse::<i64>().unwrap() * 1000;
            let entries: Vec<String> = (0..96)
                .map(|q| {
                    let t = first + q * 900;
                    format!(
                        r#"{{"deliveryStart":"{}T{}:00Z","entryPerArea":{{"FI":{}.0}}}}"#,
                        timectl::date_string(t, 0),
                        timectl::local_hhmm(t, 0),
                        base + q
                    )
                })
                .collect();
            Ok(format!(r#"{{"multiAreaEntries":[{}]}}"#, entries.join(",")))
        }
    }

    fn fi_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_local_hour_has_prices_where_the_delivery_day_starts_later() {
        let dir = fi_dir("first-hour");
        let midnight = fi_midnight();
        for (minute, price) in [(0, 30_092.0), (50, 30_095.0), (60, 31_000.0)] {
            let now = midnight + minute * 60;
            let p = refresh_at(now, &dir, "FI", "EUR", FI_OFFSET, 3, fi_api("2026-12-31")).unwrap();
            assert_eq!(p.today, "2026-12-31");
            let next = upcoming(&p, Some(FI_OFFSET), now);
            assert_eq!(next[0].start as i64, now - now.rem_euclid(900));
            assert_eq!(next[0].eur_kwh, price / 1000.0, "minute {minute}");
            assert!(next.windows(2).all(|w| w[1].start == w[0].start + 900));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_published_first_hour_of_tomorrow_is_not_estimated() {
        let dir = fi_dir("estimate");
        let now = fi_midnight() + 9 * 3600;
        let p = refresh_at(now, &dir, "FI", "EUR", FI_OFFSET, 3, fi_api("2026-12-31")).unwrap();
        assert_eq!(p.tomorrow, None);
        // The local day in full, plus the hour the delivery day runs past it.
        assert_eq!(p.slots.len(), 100);
        assert_eq!(p.slots[0].start, fi_midnight());
        let next = upcoming(&p, Some(FI_OFFSET), now);
        assert!(next.windows(2).all(|w| w[1].start == w[0].start + 900));
        let tomorrow = (fi_midnight() + 86_400) as u64;
        let first_estimate = next.iter().find(|s| s.estimated).unwrap();
        assert_eq!(first_estimate.start, tomorrow + 3600);
        assert_eq!(next.last().unwrap().start, tomorrow + 86_400 - 900);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_from_local_midnight_includes_the_first_hour() {
        let dir = fi_dir("range-first-hour");
        let from = fi_midnight();
        let span = (from, from + 86_400);
        let (slots, missing) = range(&dir, "FI", "EUR", FI_OFFSET, span, fi_api("2026-12-31"));
        assert!(missing.is_empty());
        assert_eq!(slots.len(), 96);
        assert_eq!((slots[0].start, slots[0].eur_mwh), (from, 30_092.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn day_body(start: &str) -> String {
        format!(
            r#"{{"multiAreaEntries":[{{"deliveryStart":"{start}","entryPerArea":{{"SE4":100.0}}}}]}}"#
        )
    }

    #[test]
    fn range_uses_the_cache_filters_and_reports_missing_days() {
        let dir = std::env::temp_dir().join(format!("lce-price-range-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 2026-12-06 and 07, as UTC delivery days.
        let from = timectl::ymd_to_unix_days(2026, 12, 6) * 86_400;
        let span = (from, from + 2 * 86_400);
        let mut calls = 0;
        let (slots, missing) = range(&dir, "SE4", "EUR", 0, span, |url| {
            calls += 1;
            if url.contains("2026-12-06") {
                Ok(day_body("2026-12-06T10:00:00Z"))
            } else {
                Err("offline".into())
            }
        });
        assert_eq!((slots.len(), calls), (1, 2));
        assert_eq!(missing, vec!["2026-12-07".to_string()]);
        // The fetched day now comes from the cache.
        let (again, _) = range(&dir, "SE4", "EUR", 0, span, |url| {
            assert!(url.contains("2026-12-07"), "{url}");
            Err("offline".into())
        });
        assert_eq!(again.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_rates_are_asked_for_once() {
        let dir = std::env::temp_dir().join(format!("lce-rates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dates = ["2026-12-07".to_string(), "2026-12-08".to_string()];
        let rates = day_rates(&dir, "SE4", "SEK", &dates, |url| {
            assert!(url.contains("currency=SEK"), "{url}");
            if url.contains("2026-12-07") {
                Ok(r#"{"exchangeRate":11.25}"#.into())
            } else {
                Ok("2".into()) // what the API sends for an unpublished day
            }
        });
        assert_eq!(rates.get("2026-12-07"), Some(&11.25));
        assert_eq!(rates.len(), 1);
        let again = day_rates(&dir, "SE4", "SEK", &dates[..1], |_| unreachable!());
        assert_eq!(again, rates);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_is_bounded() {
        let mut calls = 0;
        let to = timectl::ymd_to_unix_days(2026, 12, 8) * 86_400;
        let dir = std::path::Path::new("/nonexistent");
        range(dir, "SE4", "EUR", 0, (0, to), |_| {
            calls += 1;
            Err("offline".into())
        });
        assert_eq!(calls, HISTORY_DAYS);
        assert!(range(dir, "SE4", "EUR", 0, (to, to), |_| unreachable!())
            .0
            .is_empty());
    }

    const SAMPLE: &str = r#"{"deliveryDateCET":"2026-11-25","version":3,"deliveryAreas":["SE4"],
      "multiAreaEntries":[
        {"deliveryStart":"2026-11-24T23:00:00Z","deliveryEnd":"2026-11-24T23:15:00Z","entryPerArea":{"SE4":225.63}},
        {"deliveryStart":"2026-11-24T23:15:00Z","deliveryEnd":"2026-11-24T23:30:00Z","entryPerArea":{"SE4":205.10}},
        {"deliveryStart":"2026-11-24T23:30:00Z","deliveryEnd":"2026-11-24T23:45:00Z","entryPerArea":{"NO1":1.0,"SE4":204.04}}
      ]}"#;

    #[test]
    fn prune_cache_removes_old_day_files() {
        let dir = std::env::temp_dir().join(format!("np-prune-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for d in ["2026-11-20", "2026-11-24", "2026-11-25"] {
            std::fs::write(dir.join(format!("prices-SE4-{d}.json")), "{}").unwrap();
        }
        std::fs::write(dir.join("prices-SE4-latest.json"), "{}").unwrap();
        prune_cache(&dir, "SE4", "2026-11-25", 3);
        assert!(!dir.join("prices-SE4-2026-11-20.json").exists()); // 5 days old → gone
        assert!(dir.join("prices-SE4-2026-11-24.json").exists()); // 1 day old → kept
        assert!(dir.join("prices-SE4-2026-11-25.json").exists()); // today → kept
        assert!(dir.join("prices-SE4-latest.json").exists()); // never pruned
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Write one cached delivery day: every quarter costs `base + q` EUR/MWh.
    fn write_day(dir: &Path, today_days: i64, back: i64, quarters: usize, base: f64) {
        let day = today_days - back;
        let date = timectl::date_string(day * 86_400, 0);
        let slots: Vec<Slot> = (0..quarters)
            .map(|q| Slot {
                start: day * 86_400 + q as i64 * 900,
                eur_mwh: base + q as f64,
            })
            .collect();
        store_cached(
            &cache_path(dir, "SE4", &date),
            &Prices {
                delivery_area: "SE4".into(),
                currency: "EUR".into(),
                today: date,
                slots,
                ..Default::default()
            },
        );
    }

    #[test]
    fn cached_profile_is_the_median_of_complete_cached_days() {
        let dir = std::env::temp_dir().join(format!("lce-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let today_days = timectl::ymd_to_unix_days(2026, 12, 8);
        write_day(&dir, today_days, 1, 96, 100.0);
        write_day(&dir, today_days, 2, 96, 300.0);
        write_day(&dir, today_days, 3, 96, 200.0);
        // Today must not leak into the profile, and a partial day only
        // contributes the quarters it has.
        write_day(&dir, today_days, 0, 96, 999.0);
        write_day(&dir, today_days, 4, 1, 0.0);
        let (prof, day_after, days) =
            cached_profile(&dir, "SE4", "EUR", "2026-12-08", 0, 7).expect("profile");
        assert_eq!(days, 4);
        // Quarter 0 across the days: [0, 100, 200, 300] → median 150.
        assert!((prof[0] - 0.15).abs() < 1e-12, "{}", prof[0]);
        // Quarter 50 (missing in the partial day): [150, 250, 350] → 250.
        assert!((prof[50] - 0.25).abs() < 1e-12, "{}", prof[50]);
        // Day-after window for quarter 0: the three most recent real days
        // (100, 200, 300) plus the estimated tomorrow (= profile 150) →
        // median of [300, 200, 100, 150] = 175.
        assert!((day_after[0] - 0.175).abs() < 1e-12, "{}", day_after[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_profile_needs_three_days() {
        let dir = std::env::temp_dir().join(format!("lce-profile-few-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let today_days = timectl::ymd_to_unix_days(2026, 12, 8);
        write_day(&dir, today_days, 1, 96, 100.0);
        assert!(cached_profile(&dir, "SE4", "EUR", "2026-12-08", 0, 7).is_none());
        write_day(&dir, today_days, 2, 96, 200.0);
        assert!(cached_profile(&dir, "SE4", "EUR", "2026-12-08", 0, 7).is_none());
        write_day(&dir, today_days, 3, 96, 300.0);
        let (prof, _day_after, days) =
            cached_profile(&dir, "SE4", "EUR", "2026-12-08", 0, 7).expect("profile");
        assert_eq!(days, 3);
        // Quarter 10 across the days: [110, 210, 310] → median 210 EUR/MWh.
        assert!((prof[10] - 0.21).abs() < 1e-12, "{}", prof[10]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn estimated_tomorrow_mirrors_today() {
        let now = crate::timectl::now_unix();
        let today = crate::timectl::date_string(now, 3600);
        let slots: Vec<Slot> = (0..48)
            .map(|i| Slot {
                start: now - 24 * 3600 + i * 3600,
                eur_mwh: 100.0 + i as f64,
            })
            .collect();
        let p = Prices {
            today: today.clone(),
            slots,
            ..Default::default()
        };
        let est = estimated_tomorrow(&p, 3600);
        let todays: Vec<&Slot> = p
            .slots
            .iter()
            .filter(|s| crate::timectl::date_string(s.start, 3600) == today)
            .collect();
        assert!(!est.is_empty());
        assert_eq!(est.len(), todays.len());
        for (e, t) in est.iter().zip(todays.iter()) {
            assert_eq!(e.start, t.start + 86400);
            assert_eq!(e.eur_mwh, t.eur_mwh);
        }
    }

    #[test]
    fn parse_and_filter_area() {
        let (v, slots) = parse_day(SAMPLE, "SE4").unwrap();
        assert_eq!(v, Some(3));
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].eur_mwh, 225.63);
        assert!((slots[0].eur_kwh() - 0.22563).abs() < 1e-9);
        // sorted, contiguous 15-min starts
        assert_eq!(slots[1].start - slots[0].start, 900);
    }

    #[test]
    fn dechunk_decodes() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".as_slice();
        assert_eq!(dechunk(raw), b"hello world".to_vec());
        assert_eq!(dechunk(b"plain body".as_slice()), b"plain body".to_vec());
    }

    /// The old str version converted the whole response with
    /// `from_utf8_lossy` first: an invalid byte became the 3-byte U+FFFD and
    /// every later offset shifted, so a chunk slice could land mid-character
    /// and panic. Framing offsets are byte counts — cut on bytes, decode
    /// once, after.
    #[test]
    fn dechunk_runs_on_bytes_so_invalid_utf8_cannot_shift_the_offsets() {
        let body: &[u8] = b"4\r\na\xffbc\r\n3\r\ndef\r\n0\r\n\r\n";
        assert_eq!(dechunk(body), b"a\xffbcdef".to_vec());
        // Truncated body: whatever arrived is returned, no panic.
        assert_eq!(dechunk(b"5\r\nabc".as_slice()), b"abc".to_vec());
    }

    #[test]
    fn parse_utc_known() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2026-11-24T23:00:00Z"), Some(1795561200));
        assert_eq!(parse_utc("bogus"), None);
    }

    #[test]
    fn url_shape() {
        let u = build_url("SE4", "2026-11-26", "EUR");
        assert!(u.contains("deliveryArea=SE4"));
        assert!(u.contains("date=2026-11-26"));
        assert!(u.starts_with("https://dataportal-api.nordpoolgroup.com/api/DayAheadPrices?"));
    }

    #[test]
    fn refresh_uses_fetcher_and_handles_missing_tomorrow() {
        let dir = std::env::temp_dir().join(format!("np-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Make "tomorrow" relative to the clock so the test is date-stable.
        let tomorrow = crate::timectl::date_string(crate::timectl::now_unix() + 86400, 3600);
        let p = refresh_keep(&dir, "SE4", "EUR", 3600, 3, |url| {
            if url.contains(&format!("date={tomorrow}")) {
                Err("http: 400".into())
            } else {
                Ok(SAMPLE.to_string())
            }
        })
        .unwrap();
        // today derived from the real clock; we just assert structural sanity
        assert_eq!(p.delivery_area, "SE4");
        assert_eq!(p.slots.len(), 3);
        assert!(p.tomorrow.is_none());
        assert!(dir.join("prices-SE4-latest.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_keep_caches_missing_yesterday_once_and_never_refetches_it() {
        let dir = std::env::temp_dir().join(format!("np-yday-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = timectl::now_unix();
        let offset = 3600;
        let today = timectl::date_string(now, offset);
        let tomorrow = timectl::date_string(now + 86_400, offset);
        let today_days = timectl::ymd_to_unix_days_from_str(&today).unwrap_or(0);
        let yesterday = timectl::date_string((today_days - 1) * 86_400, 0);

        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let fetcher = |url: &str| {
            let date = url
                .split("date=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .unwrap_or("")
                .to_string();
            calls.borrow_mut().push(date.clone());
            Ok(day_body(&format!("{date}T00:00:00Z")))
        };

        let p = refresh_keep(&dir, "SE4", "EUR", offset, 3, fetcher).unwrap();
        {
            let c = calls.borrow();
            assert_eq!(c.len(), 3, "expected yesterday, today, tomorrow: {c:?}");
            assert_eq!(c.iter().filter(|d| **d == yesterday).count(), 1);
            assert_eq!(c.iter().filter(|d| **d == today).count(), 1);
            assert_eq!(c.iter().filter(|d| **d == tomorrow).count(), 1);
        }
        assert!(dir.join(format!("prices-SE4-{yesterday}.json")).exists());
        // Yesterday's slots are cached for planners but not merged into today's view.
        assert_eq!(p.slots.len(), 2);

        calls.borrow_mut().clear();
        let p2 = refresh_keep(&dir, "SE4", "EUR", offset, 3, fetcher).unwrap();
        assert_eq!(
            calls.borrow().as_slice(),
            &[today.clone(), tomorrow.clone()]
        );
        assert_eq!(p2.slots.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_mean_buckets_by_local_date() {
        let p = Prices {
            slots: vec![
                Slot {
                    start: 1795561200,
                    eur_mwh: 100.0,
                },
                Slot {
                    start: 1795562100,
                    eur_mwh: 200.0,
                },
                Slot {
                    start: 1795561200 + 86400,
                    eur_mwh: 0.0,
                },
            ],
            ..Default::default()
        };
        let d = timectl::date_string(1795561200, 3600);
        assert!((p.day_mean(&d, Some(3600)).unwrap() - 150.0).abs() < 1e-9);
    }

    #[test]
    fn delivery_days_follow_system_time_across_clock_changes() {
        let march = parse_utc("2026-03-29T22:00:00Z").unwrap();
        let october = parse_utc("2026-10-25T23:00:00Z").unwrap();
        for t in [march, october] {
            let at = timectl::local_offset_secs(t);
            let midnight = crate::savings::local_midnight(t);
            if timectl::local_offset_secs(midnight - 900) != timectl::local_offset_secs(midnight) {
                continue;
            }
            let p = Prices {
                slots: vec![
                    Slot {
                        start: midnight - 900,
                        eur_mwh: 10.0,
                    },
                    Slot {
                        start: midnight,
                        eur_mwh: 30.0,
                    },
                ],
                ..Default::default()
            };
            let date = timectl::date_string(t, at);
            assert_eq!(p.day_mean(&date, None), Some(30.0));
            assert_eq!(
                p.day_mean(&date, Some(timectl::local_offset_secs(midnight))),
                Some(30.0)
            );
        }
    }

    #[test]
    fn offline_day_checks_cache_identity() {
        let dir = std::env::temp_dir().join(format!("lce-identity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let date = "2026-12-07";
        write_day(&dir, timectl::ymd_to_unix_days(2026, 12, 8), 1, 96, -10.0);
        let offline = |_: &str| Err("offline".to_string());
        assert_eq!(
            day(&dir, "SE4", "EUR", date, offline).unwrap().1[0].eur_mwh,
            -10.0
        );
        assert!(day(&dir, "SE4", "SEK", date, offline).is_err());
        assert!(published_day(&dir, "SE4", "SEK", date, offline).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn misplaced_day_is_not_a_published_price() {
        let dir = std::env::temp_dir().join(format!("lce-misplaced-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_day(&dir, timectl::ymd_to_unix_days(2026, 12, 8), 1, 96, 100.0);
        for (area, date) in [("SE3", "2026-12-07"), ("SE4", "2026-12-06")] {
            std::fs::copy(
                cache_path(&dir, "SE4", "2026-12-07"),
                cache_path(&dir, area, date),
            )
            .unwrap();
            assert!(published_day(&dir, area, "EUR", date, |_| Err("offline".into())).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn profiles_exclude_misplaced_days() {
        let dir = std::env::temp_dir().join(format!("lce-mixed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let today = timectl::ymd_to_unix_days(2026, 12, 8);
        for n in 1..=3 {
            write_day(&dir, today, n, 96, -10.0);
        }
        let profile = || cached_profile(&dir, "SE4", "EUR", "2026-12-08", 0, 3);
        assert!(profile().is_some());
        let path = cache_path(&dir, "SE4", "2026-12-07");
        let mut bad = load_cached(&path).unwrap();
        bad.currency = "SEK".into();
        store_cached(&path, &bad);
        assert!(profile().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
