// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Rolling history of the key energy signals, for the dashboard's history
// chart, the learned forecasts and offline analysis.
//
// Layout in the state dir (all plain JSON, one object per line):
//
//   history.jsonl              legacy single file (read, trimmed, migrated)
//   history-YYYYMMDD.jsonl     raw 5-minute samples, one file per local day
//   history-daily.jsonl        one roll-up line per day older than the raw
//                              window: means/max, kWh in/out, price, coverage
//   history-rollup/..?         (none; the roll-up is the single file above)
//
// Appends only ever touch *today's* segment, so the cost of a write does not
// grow with the retained history (the old single-file trim parsed and rewrote
// the whole window on every sample). Once a day a housekeeping pass:
//   * trims segments older than `raw_days` (raw 5-min data),
//   * folds the days that just left the raw window into one roll-up line each,
//     so a year of history costs ~ a few hundred KiB,
//   * prunes roll-up lines older than `rollup_days` (0 = keep forever).
// Everything the learners and the backtest need lives in the raw window; the
// roll-up is for long-term trends and for uploading a user's history.

use crate::telemetry::Store as TelemStore;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[path = "history_learning.rs"]
pub mod learning;

pub const SAMPLE_SECS: u64 = 300; // 5 minutes

/// Raw window and roll-up retention while the config is not yet available
/// (the sampler starts before the policy thread reads the store).
pub const DEFAULT_RAW_DAYS: u64 = 30;
pub const DEFAULT_ROLLUP_DAYS: u64 = 0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    /// UNIX seconds (slot start, floored to SAMPLE_SECS).
    pub t: i64,
    pub soc: f64,
    /// Battery power, W (+ charge / - discharge).
    pub bat: f64,
    /// Grid, W (+ import / - export).
    pub grid: f64,
    pub pv: f64,
    pub load: f64,
    /// Spot price EUR/kWh at the time (if known).
    pub price: f64,
    /// Inverter line/backup output, W (vendor "KeepOn" channel). Default so
    /// history written before this field keeps loading.
    #[serde(default)]
    pub keepon: f64,
    /// EV-gun load, W (0 while no gun answers).
    #[serde(default)]
    pub veh: f64,
    /// The policy's sleep slot was active (inverters off): power flows are
    /// genuinely zero and PV reads nothing, so the plan chart shades these
    /// spans instead of showing an unexplained empty stretch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sleep: bool,
    /// Policy setpoint active at the time, W (+ = charge). Needed to tell
    /// commanded flow apart from the housekeeping bleed in analysis.
    #[serde(default)]
    pub sp: f64,
}

impl Sample {
    /// One sample from a possibly-foreign JSON line (our own history, an
    /// import, or another system's export). Accepts the unit aliases used by
    /// Home Assistant / Emaldo exports (power in W, energy in per-slot Wh or
    /// kWh fields are not needed here). Missing optional fields default.
    pub fn from_json_line(line: &str) -> Option<Sample> {
        // Fast path: our own format.
        if let Ok(s) = serde_json::from_str::<Sample>(line) {
            return Some(s);
        }
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let num = |keys: &[&str]| -> Option<f64> {
            keys.iter().find_map(|k| {
                v.get(*k).and_then(|x| {
                    x.as_f64()
                        .or_else(|| x.as_i64().map(|n| n as f64))
                        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
                })
            })
        };
        // Timestamps: unix seconds, unix ms, or ISO-8601.
        let t = v
            .get("t")
            .or_else(|| v.get("ts"))
            .or_else(|| v.get("timestamp"));
        let t = t.and_then(|x| {
            if let Some(n) = x.as_i64() {
                Some(if n > 100_000_000_000 { n / 1000 } else { n })
            } else {
                x.as_str().and_then(parse_iso_utc)
            }
        })?;
        Some(Sample {
            t,
            soc: num(&["soc", "soc_percent", "battery_soc"])?,
            bat: num(&["bat", "battery_power_w", "battery_power", "bat_power"]).unwrap_or(0.0),
            grid: num(&["grid", "grid_power_w", "grid_power"]).unwrap_or(0.0),
            pv: num(&["pv", "pv_power_w", "pv_power", "solar_power_w"]).unwrap_or(0.0),
            load: num(&["load", "load_power_w", "load_power"]).unwrap_or(0.0),
            price: num(&["price", "price_eur_kwh", "spot_eur_kwh"]).unwrap_or(0.0),
            keepon: num(&["keepon"]).unwrap_or(0.0),
            veh: num(&["veh", "ev_w", "ev_power_w"]).unwrap_or(0.0),
            sp: num(&["sp", "setpoint_w"]).unwrap_or(0.0),
            sleep: num(&["sleep", "sleeping"]).is_some_and(|v| v != 0.0),
        })
    }
}

/// Parse `2026-12-07T04:15:00Z` / `...+01:00` / `...04:15:00` (no fraction) to
/// unix seconds. Kept dependency-free and strict enough to reject junk.
fn parse_iso_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, se) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // days from civil (Howard Hinnant's algorithm)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let mut epoch = days * 86400 + h * 3600 + mi * 60 + se;
    // explicit offset, e.g. +02:00 / -0500
    let rest = &s[19..];
    if let Some(off) = rest.find(['+', '-']) {
        let tz = &rest[off..];
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let hh: i64 = tz.get(1..3)?.parse().ok()?;
        let mm: i64 = tz.get(4..6).unwrap_or("00").parse().ok()?;
        epoch -= sign * (hh * 3600 + mm * 60);
    }
    Some(epoch)
}

fn seg_name(day: i64) -> String {
    let (y, mo, d) = civil_from_days(day);
    format!("history-{y:04}{mo:02}{d:02}.jsonl")
}

/// (y, month, day) from days since the unix epoch (UTC day bucket; the
/// roll-up is keyed in UTC so it is portable across timezones).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn day_of(t: i64) -> i64 {
    t.div_euclid(86400)
}

fn seg_path(dir: &Path, day: i64) -> PathBuf {
    dir.join(seg_name(day))
}

fn legacy_path(dir: &Path) -> PathBuf {
    dir.join("history.jsonl")
}

fn rollup_path(dir: &Path) -> PathBuf {
    dir.join("history-daily.jsonl")
}

/// Retention settings the sampler needs. Read from the config once per sample;
/// a missing/zero value falls back to the defaults.
#[derive(Clone, Copy, Debug)]
pub struct Retention {
    pub raw_days: u64,
    pub rollup_days: u64,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            raw_days: DEFAULT_RAW_DAYS,
            rollup_days: DEFAULT_ROLLUP_DAYS,
        }
    }
}

/// Append one sample to today's segment (dedup by slot within that segment).
pub fn append(dir: &Path, s: &Sample) {
    append_record(dir, s, None);
}

/// Record aggregate external AC coverage without changing measured fields.
#[cfg(test)]
pub fn append_with_ac(dir: &Path, s: &Sample, ac: Option<(f64, f64)>) {
    append_scoped(dir, s, ac, &crate::acsolar::context().0);
}

fn append_scoped(dir: &Path, s: &Sample, ac: Option<(f64, f64)>, scope: &str) {
    let observation = ac.map(|(power_w, add_back)| {
        let mut a = learning::Observation::capture(dir, s.t, power_w, add_back);
        if a.scope != scope {
            a.rejected = Some("configuration changed during history sample".into());
        }
        let (_, limit, _) = crate::acsolar::context();
        if let Some(reason) =
            crate::acsolar::measurement_reason(s.load, s.pv, power_w, add_back, limit)
        {
            a.rejected = Some(reason.into());
        }
        a
    });
    append_record(dir, s, observation);
}

static LEARNING_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn learning_revision() -> u64 {
    LEARNING_REVISION.load(std::sync::atomic::Ordering::Relaxed)
}

fn append_record(dir: &Path, s: &Sample, ac_solar: Option<learning::Observation>) {
    let p = seg_path(dir, day_of(s.t));
    let mut planning_sample = ac_solar.is_some();
    let line = serde_json::to_string(&learning::Record {
        sample: s.clone(),
        ac_solar,
    })
    .unwrap_or_default();
    // Drop a previous write of the same slot in this file (the sampler can be
    // restarted inside a slot). Only today's file is read, never the window.
    let mut lines: Vec<String> = Vec::new();
    if let Ok(txt) = std::fs::read_to_string(&p) {
        // Also invalidate on removal of opt-in metadata, while keeping
        // ordinary display-only installations on their usual plan cadence.
        planning_sample |= txt
            .lines()
            .last()
            .is_some_and(|l| l.contains("\"ac_solar\""));
        for l in txt.lines() {
            if let Some(v) = Sample::from_json_line(l) {
                if v.t != s.t {
                    lines.push(l.to_string());
                } else {
                    planning_sample |= l.contains("\"ac_solar\"");
                }
            }
        }
    }
    lines.push(line);
    if let Ok(mut f) = std::fs::File::create(&p) {
        let mut ok = true;
        for l in &lines {
            ok &= writeln!(f, "{l}").is_ok();
        }
        if ok && f.flush().is_ok() && planning_sample {
            LEARNING_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Read the raw samples from the last `raw_days` (oldest first), including
/// any legacy `history.jsonl` that has not been migrated yet.
pub fn load_window(dir: &Path, raw_days: u64) -> Vec<Sample> {
    let mut out = Vec::new();
    let now = crate::telemetry::now_unix() as i64;
    let from = day_of(now - raw_days as i64 * 86400) - 1;
    let mut days: Vec<i64> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix("history-") {
                if let Some(yyyymmdd) = rest.strip_suffix(".jsonl") {
                    if yyyymmdd.len() == 8 && yyyymmdd.bytes().all(|b| b.is_ascii_digit()) {
                        let (y, m, d) = (
                            yyyymmdd[0..4].parse::<i64>().unwrap_or(1970),
                            yyyymmdd[4..6].parse::<i64>().unwrap_or(1),
                            yyyymmdd[6..8].parse::<i64>().unwrap_or(1),
                        );
                        days.push(days_from_civil(y, m, d));
                    }
                }
            }
        }
    }
    for day in days.iter().filter(|d| **d >= from) {
        read_samples(&seg_path(dir, *day), &mut out);
    }
    if from <= day_of(now) {
        read_samples(&legacy_path(dir), &mut out);
    }
    // A legacy file is only split on the first housekeeping pass, which may be
    // up to an hour after start: read it whenever it still holds data so the
    // learners see the history immediately after an upgrade.
    if let Ok(txt) = std::fs::read_to_string(legacy_path(dir)) {
        if txt.lines().any(|l| !l.trim().is_empty()) {
            read_samples(&legacy_path(dir), &mut out);
        }
    }
    out.sort_by_key(|s| s.t);
    out.dedup_by_key(|s| s.t);
    if out.is_empty() {
        // Nothing inside `raw_days` (e.g. a stale legacy file on a unit that
        // has been off): keep the most recent `raw_days` of what exists rather
        // than hiding the history.
        out = load_existing(dir);
        if let Some(last) = out.last().map(|s| s.t) {
            let keep_from = last - raw_days as i64 * 86400;
            out.retain(|s| s.t >= keep_from);
        }
    }
    out
}

/// The raw samples with `from <= t < to`, oldest first. Reads only the day
/// segments the span touches (two for a local day), never the whole window.
pub fn load_span(dir: &Path, from: i64, to: i64) -> Vec<Sample> {
    let mut out = Vec::new();
    if to <= from {
        return out;
    }
    for day in day_of(from)..=day_of(to - 1) {
        read_samples(&seg_path(dir, day), &mut out);
    }
    out.retain(|s| s.t >= from && s.t < to);
    out.sort_by_key(|s| s.t);
    out.dedup_by_key(|s| s.t);
    out
}

/// Every raw sample present (all segments + the legacy file), oldest first.
fn load_existing(dir: &Path) -> Vec<Sample> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("history-")
                && name.ends_with(".jsonl")
                && name.len() == "history-YYYYMMDD.jsonl".len()
            {
                read_samples(&e.path(), &mut out);
            }
        }
    }
    read_samples(&legacy_path(dir), &mut out);
    out.sort_by_key(|s| s.t);
    out.dedup_by_key(|s| s.t);
    out
}

/// Load the history the learners use (the configured raw window).
pub fn load(dir: &Path) -> Vec<Sample> {
    load_window(dir, DEFAULT_RAW_DAYS)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn read_samples(p: &Path, out: &mut Vec<Sample>) {
    if let Ok(txt) = std::fs::read_to_string(p) {
        for l in txt.lines() {
            if let Some(v) = Sample::from_json_line(l) {
                out.push(v);
            }
        }
    }
}

/// One roll-up line: a completed day folded into means/counts. Fields mirror
/// the raw sample names so an importer can produce the same shape.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DailyRollup {
    /// UTC day start, unix seconds.
    pub t: i64,
    /// Number of raw samples folded into this line.
    pub n: u64,
    pub soc_mean: f64,
    pub soc_min: f64,
    pub soc_max: f64,
    /// Battery energy in / out over the day, kWh.
    pub bat_in_kwh: f64,
    pub bat_out_kwh: f64,
    /// Grid import / export, kWh.
    pub grid_in_kwh: f64,
    pub grid_out_kwh: f64,
    pub pv_kwh: f64,
    pub load_kwh: f64,
    /// Volume-weighted mean spot price, EUR/kWh.
    pub price_mean: f64,
}

/// Today's running totals from the raw samples (the roll-up only covers
/// completed days): added for the Overview's Today card. (Ported from Joel
/// Agrell's fork: daily kWh breakdown house/EV/grid/battery/solar.)
pub fn today_totals(dir: &Path) -> Option<DailyRollup> {
    let today = day_of(crate::telemetry::now_unix() as i64);
    rollup_day(dir, today)
}

fn rollup_day(dir: &Path, day: i64) -> Option<DailyRollup> {
    let mut v = Vec::new();
    read_samples(&seg_path(dir, day), &mut v);
    if v.is_empty() {
        return None;
    }
    let n = v.len() as f64;
    let mean = |f: &dyn Fn(&Sample) -> f64| v.iter().map(f).sum::<f64>() / n;
    let e = |f: &dyn Fn(&Sample) -> f64, pos: bool| {
        v.iter()
            .map(|s| f(s) * SAMPLE_SECS as f64 / 60.0 / 60000.0)
            .filter(|x| if pos { *x > 0.0 } else { *x < 0.0 })
            .map(f64::abs)
            .sum::<f64>()
    };
    let socs: Vec<f64> = v.iter().map(|s| s.soc).collect();
    let price_mean = {
        let (mut w, mut p) = (0.0, 0.0);
        for s in &v {
            let wh = (s.grid.abs() + s.bat.abs() + s.pv) * SAMPLE_SECS as f64 / 3600.0;
            w += wh;
            p += wh * s.price;
        }
        if w > 0.0 {
            p / w
        } else {
            mean(&|s| s.price)
        }
    };
    Some(DailyRollup {
        t: day * 86400,
        n: v.len() as u64,
        soc_mean: mean(&|s| s.soc),
        soc_min: socs.iter().cloned().fold(f64::INFINITY, f64::min),
        soc_max: socs.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
        bat_in_kwh: e(&|s| s.bat, true),
        bat_out_kwh: e(&|s| s.bat, false),
        grid_in_kwh: e(&|s| s.grid, true),
        grid_out_kwh: e(&|s| s.grid, false),
        pv_kwh: e(&|s| s.pv, true),
        load_kwh: e(&|s| s.load, true),
        price_mean,
    })
}

/// Housekeeping: migrate the legacy file, fold days leaving the raw window
/// into the roll-up, trim raw segments older than `raw_days`, and drop
/// roll-up lines older than `rollup_days` (0 keeps them).
pub fn maintain(dir: &Path, ret: Retention) {
    let today = day_of(crate::telemetry::now_unix() as i64);
    migrate_legacy(dir, today);
    // Fold every completed day older than the raw window that is not already
    // in the roll-up.
    let have: std::collections::HashSet<i64> = std::fs::read_to_string(rollup_path(dir))
        .map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str::<DailyRollup>(l).ok().map(|r| r.t))
                .collect()
        })
        .unwrap_or_default();
    let mut rollups: Vec<DailyRollup> = std::fs::read_to_string(rollup_path(dir))
        .map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        })
        .unwrap_or_default();
    let raw_from = today - ret.raw_days as i64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(yyyymmdd) = name
                .strip_prefix("history-")
                .and_then(|r| r.strip_suffix(".jsonl"))
            else {
                continue;
            };
            if yyyymmdd.len() != 8 {
                continue;
            }
            let Ok(day) = yyyymmdd.parse::<i64>() else {
                continue;
            };
            let day_secs = days_from_civil(day / 10000, (day / 100) % 100, day % 100);
            if day_secs >= raw_from {
                continue; // still in the raw window
            }
            if !have.contains(&(day_secs * 86400)) {
                if let Some(r) = rollup_day(dir, day_secs) {
                    rollups.push(r);
                }
            }
            let _ = std::fs::remove_file(e.path());
        }
    }
    if !rollups.is_empty() {
        rollups.sort_by_key(|r| r.t);
        if ret.rollup_days > 0 {
            let keep_from = (today - ret.rollup_days as i64) * 86400;
            rollups.retain(|r| r.t >= keep_from);
        }
        let mut buf = String::new();
        for r in &rollups {
            if let Ok(l) = serde_json::to_string(r) {
                buf.push_str(&l);
                buf.push('\n');
            }
        }
        let _ = std::fs::write(rollup_path(dir), buf);
    }
}

/// One-time: split a legacy `history.jsonl` into day segments.
fn migrate_legacy(dir: &Path, today: i64) {
    let p = legacy_path(dir);
    let Ok(txt) = std::fs::read_to_string(&p) else {
        return;
    };
    let mut by_day: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    for l in txt.lines() {
        if let Some(v) = Sample::from_json_line(l) {
            by_day.entry(day_of(v.t)).or_default().push(l.to_string());
        }
    }
    if by_day.is_empty() {
        return;
    }
    for (day, lines) in by_day {
        let target = seg_path(dir, day);
        if target.exists() {
            continue;
        }
        if let Ok(mut f) = std::fs::File::create(&target) {
            for l in lines {
                let _ = writeln!(f, "{l}");
            }
        }
    }
    // Keep the legacy file only as an empty marker of the migration.
    let _ = std::fs::write(&p, "");
    let _ = today;
}

/// The daily roll-up lines, oldest first.
pub fn load_rollups(dir: &Path) -> Vec<DailyRollup> {
    let mut v: Vec<DailyRollup> = std::fs::read_to_string(rollup_path(dir))
        .map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|r| r.t);
    v
}

/// Export every raw sample plus the roll-up as one JSONL download body,
/// oldest first: raw `Sample` lines first (with optional `ac_solar` metadata
/// attached where recorded; `Sample` fields themselves are unchanged), then
/// `DailyRollup` lines (they carry `n` and `soc_mean`, which a raw `Sample`
/// never does).
pub fn export_jsonl(dir: &Path, raw_days: u64) -> String {
    let mut out = String::new();
    for r in learning::raw_records_window(dir, raw_days) {
        if let Ok(l) = serde_json::to_string(&r) {
            out.push_str(&l);
            out.push('\n');
        }
    }
    if let Ok(t) = std::fs::read_to_string(rollup_path(dir)) {
        let mut v: Vec<DailyRollup> = t
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        v.sort_by_key(|r| r.t);
        for r in v {
            if let Ok(l) = serde_json::to_string(&r) {
                out.push_str(&l);
                out.push('\n');
            }
        }
    }
    out
}

/// Spot price of the quarter-hour that contains `t`, EUR/kWh (0 when the
/// price list does not cover it).
pub fn spot_now(st: &crate::telemetry::State, t: i64) -> f64 {
    st.prices
        .next_slots
        .iter()
        .find(|s| s.start as i64 <= t && t < s.start as i64 + 900)
        .map(|s| s.eur_kwh)
        .unwrap_or(0.0)
}

/// Background sampler thread. `retention` is re-read every sample so a
/// settings change applies without a restart; housekeeping runs hourly.
pub fn start(
    dir: PathBuf,
    telem: Arc<TelemStore>,
    retention: impl Fn() -> Retention + Send + 'static,
) {
    std::thread::Builder::new()
        .name("history".into())
        .spawn(move || {
            let mut last_maintain = 0u64;
            let mut last_guard_reason = None;
            loop {
                let ret = retention();
                let st = telem.current();
                // Only record once we have some real signal (avoid a wall of
                // zeros at startup before CAN/grid come up).
                if st.battery.modules > 0 || st.meter.available {
                    let now = crate::telemetry::now_unix() as i64;
                    let slot = now - now.rem_euclid(SAMPLE_SECS as i64);
                    let s = Sample {
                        t: slot,
                        soc: st.battery.soc_percent,
                        bat: st.battery.power_w,
                        // Display figures: a front-of-meter wallbox's draw is
                        // added to grid and house exactly as if it were
                        // wired behind the meter, so the graphs read the
                        // same either way (raw `st.grid` stays for control).
                        grid: st.grid.net_w + crate::telemetry::display_car_w(&st),
                        pv: st.pv.power_w,
                        load: st.load.net_w + crate::telemetry::display_car_w(&st),
                        price: spot_now(&st, slot),
                        keepon: st.keepon_w,
                        veh: st.vehicle_w,
                        sp: st.policy.setpoint_w as f64,
                        sleep: st.sleep.sleeping,
                    };
                    let scope = crate::acsolar::context().0;
                    let mut ac = crate::acsolar::snapshot();
                    let derived_reason =
                        ac.and_then(|(w, r)| crate::acsolar::derived_reason(&st, r, w));
                    if derived_reason.is_some() {
                        ac = ac.map(|(_, r)| (-2.0, r));
                    }
                    let reason = derived_reason.map(str::to_string).or_else(|| {
                        ac.and_then(|(w, r)| {
                            crate::acsolar::context()
                                .2
                                .or_else(|| {
                                    crate::acsolar::measurement_reason(
                                        s.load,
                                        s.pv,
                                        w,
                                        r,
                                        crate::acsolar::context().1,
                                    )
                                    .map(str::to_string)
                                })
                                .or_else(|| {
                                    (w == -2.0).then(|| {
                                        "collector rejected external AC observation".into()
                                    })
                                })
                        })
                    });
                    if reason != last_guard_reason {
                        if let Some(e) = &reason {
                            telem.add_event("warn", "extpv", format!("history rejected: {e}"));
                        }
                        last_guard_reason = reason;
                    }
                    if let Some(pair) = ac {
                        append_scoped(&dir, &s, Some(pair), &scope);
                    } else {
                        append(&dir, &s);
                    }
                    // Housekeeping at most hourly, and not on every sample.
                    let nowu = crate::telemetry::now_unix();
                    if nowu - last_maintain >= 3600 {
                        last_maintain = nowu;
                        maintain(&dir, ret);
                    }
                }
                std::thread::sleep(Duration::from_secs(SAMPLE_SECS));
            }
        })
        .expect("spawn history sampler");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, soc: f64) -> Sample {
        Sample {
            t,
            soc,
            bat: 100.0,
            grid: -100.0,
            pv: 0.0,
            load: 200.0,
            price: 0.1,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
            sleep: false,
        }
    }

    #[test]
    fn recorded_price_is_the_running_quarters() {
        let quarter = |start: u64, eur_kwh: f64| crate::telemetry::PriceSlot {
            start,
            local_hhmm: String::new(),
            eur_kwh,
            estimated: false,
        };
        let mut st = crate::telemetry::State::default();
        st.prices.next_slots = vec![quarter(900, 0.10), quarter(1800, 0.20)];
        // Every 5-minute sample of a quarter carries that quarter's price.
        for (t, price) in [
            (600, 0.0),
            (900, 0.10),
            (1200, 0.10),
            (1500, 0.10),
            (1800, 0.20),
            (2700, 0.0),
        ] {
            assert_eq!(spot_now(&st, t), price, "sample at {t}");
        }
    }

    #[test]
    fn append_dedup_and_window_load() {
        let dir = std::env::temp_dir().join(format!("hist2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now % 300;
        append(&dir, &sample(t, 50.0));
        append(&dir, &sample(t, 51.0)); // same slot: replaced
        append(&dir, &sample(t + 300, 52.0));
        let v = load_window(&dir, 30);
        assert_eq!(v.len(), 2);
        assert!((v[0].soc - 51.0).abs() < 1e-9);
        assert!((v[1].soc - 52.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_span_reads_only_its_own_samples_across_the_utc_day_edge() {
        let dir = std::env::temp_dir().join(format!("hist-span-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let midnight = 20_000 * 86400; // a UTC day edge
        for t in [midnight - 7200, midnight - 3600, midnight, midnight + 300] {
            append(&dir, &sample(t, 50.0));
        }
        let v = load_span(&dir, midnight - 3600, midnight + 300);
        let ts: Vec<i64> = v.iter().map(|s| s.t).collect();
        assert_eq!(ts, vec![midnight - 3600, midnight]);
        assert!(load_span(&dir, midnight, midnight).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_days_roll_up_and_trim() {
        let dir = std::env::temp_dir().join(format!("hist3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        // A day 40 days ago, full of samples.
        let old_day = day_of(now) - 40;
        let seg = seg_path(&dir, old_day);
        let mut body = String::new();
        for i in 0..288 {
            body.push_str(
                &serde_json::to_string(&sample(old_day * 86400 + i * 300, 40.0 + i as f64 / 10.0))
                    .unwrap(),
            );
            body.push('\n');
        }
        std::fs::write(&seg, body).unwrap();
        // Today's sample stays raw.
        let t = now - now % 300;
        append(&dir, &sample(t, 60.0));
        maintain(
            &dir,
            Retention {
                raw_days: 30,
                rollup_days: 0,
            },
        );
        assert!(!seg.exists(), "old raw segment trimmed");
        let roll = std::fs::read_to_string(rollup_path(&dir)).unwrap();
        let r: DailyRollup = serde_json::from_str(roll.lines().next().unwrap()).unwrap();
        assert_eq!(r.n, 288);
        assert!(r.soc_mean > 40.0 && r.soc_mean < 69.0);
        assert!(r.bat_in_kwh > 0.0);
        assert_eq!(load_window(&dir, 30).len(), 1, "today's raw sample kept");
        // Idempotent: a second pass does not duplicate the day.
        maintain(
            &dir,
            Retention {
                raw_days: 30,
                rollup_days: 0,
            },
        );
        let roll = std::fs::read_to_string(rollup_path(&dir)).unwrap();
        assert_eq!(roll.lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_file_is_split_into_segments() {
        let dir = std::env::temp_dir().join(format!("hist4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let mut body = String::new();
        for i in 0..10 {
            body.push_str(&serde_json::to_string(&sample(now - 86400 - i * 300, 50.0)).unwrap());
            body.push('\n');
        }
        std::fs::write(legacy_path(&dir), body).unwrap();
        maintain(
            &dir,
            Retention {
                raw_days: 30,
                rollup_days: 0,
            },
        );
        assert_eq!(std::fs::read_to_string(legacy_path(&dir)).unwrap(), "");
        assert_eq!(load_window(&dir, 30).len(), 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_data_outside_the_window_is_still_loaded() {
        // A unit that was off for months: its only data is older than the
        // window; the chart and learners must still see it.
        let dir = std::env::temp_dir().join(format!("hist6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let old = now - 60 * 86400;
        append(&dir, &sample(old - old % 300, 33.0));
        let v = load_window(&dir, 30);
        assert_eq!(v.len(), 1, "recent-most data kept when nothing is in range");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn range_timestamp_parses() {
        assert_eq!(
            super::parse_iso_utc("2026-12-07T04:15:00Z"),
            Some(1796616900)
        );
        assert_eq!(super::parse_iso_utc("1970-01-02T00:00:00"), Some(86400));
    }

    #[test]
    fn foreign_lines_map_to_samples() {
        let s = Sample::from_json_line(
            r#"{"timestamp":"2026-12-07T04:15:00+01:00","soc_percent":42,"battery_power_w":-500,"grid_power_w":600,"pv_power_w":0,"load_power_w":100}"#,
        )
        .expect("iso line");
        assert_eq!(s.t, 1796613300); // 03:15 UTC
        assert!((s.soc - 42.0).abs() < 1e-9 && s.bat == -500.0 && s.grid == 600.0);
        let ms = Sample::from_json_line(r#"{"t":1796613300000,"soc":30}"#).expect("ms");
        assert_eq!(ms.t, 1796613300);
        assert!(Sample::from_json_line("not json").is_none());
        assert!(
            Sample::from_json_line(r#"{"t":1}"#).is_none(),
            "soc required"
        );
    }

    #[test]
    fn export_has_raw_then_rollup() {
        let dir = std::env::temp_dir().join(format!("hist5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        append(&dir, &sample(now - now % 300, 55.0));
        let out = export_jsonl(&dir, 30);
        let first: serde_json::Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
        assert!(first.get("soc").is_some() && first.get("n").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
