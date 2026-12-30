// SPDX-License-Identifier: GPL-3.0-only
//! Opt-in interpretation of recorded external AC generation. Raw Sample fields
//! remain untouched. The collector owns source deduplication and freshness.
use super::Sample;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Observation {
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub rejected: Option<String>,
    pub power_w: f64,
    pub add_back: f64,
    /// A forecast archived before the observation, never a hindsight forecast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast: Option<(i64, f64)>,
    /// Staged offline comparison rows (scripts/ac_history.py): usable by
    /// offline `replay`, never by live learners or `corrected()`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline_only: bool,
}

impl Observation {
    pub fn capture(dir: &Path, t: i64, power_w: f64, add_back: f64) -> Self {
        let forecast = crate::solar::load_cached(dir).and_then(|f| {
            if f.fetched_at >= t || f.hours.len() != f.power_w.len() {
                return None;
            }
            f.hours
                .iter()
                .zip(&f.power_w)
                .filter(|(h, w)| **h <= t && t < **h + 3600 && w.is_finite() && **w >= 0.0)
                .max_by_key(|(h, _)| **h)
                .map(|(_, w)| (f.fetched_at, *w))
        });
        let (scope, _, rejected) = crate::acsolar::context();
        Self {
            scope,
            rejected: rejected
                .or_else(|| (power_w == -2.0).then(|| "collector rejected observation".into()))
                .or_else(|| {
                    (crate::acsolar::requested() != Some(add_back))
                        .then(|| "net/gross configuration mismatch".into())
                }),
            power_w: if power_w.is_finite() && power_w >= 0.0 {
                power_w
            } else {
                -1.0
            },
            add_back: if add_back == 0.0 || add_back == 1.0 {
                add_back
            } else {
                -1.0
            },
            forecast,
            offline_only: false,
        }
    }

    fn valid(&self) -> bool {
        !self.scope.is_empty()
            && !self.offline_only
            && self.rejected.is_none()
            && self.power_w.is_finite()
            && self.power_w >= 0.0
            && (self.add_back == 0.0 || self.add_back == 1.0)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub sample: Sample,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_solar: Option<Observation>,
}

impl Record {
    /// Gross household demand and total configured PV, both in W. Assumes
    /// core PV is already included in reported load, external AC is separate.
    pub fn corrected(&self) -> Option<Sample> {
        let mut s = self.sample.clone();
        if let Some(ac) = &self.ac_solar {
            if !ac.valid() || s.sleep {
                return None;
            }
            s.load += ac.power_w * ac.add_back;
            s.pv += ac.power_w;
        }
        if !s.load.is_finite() || !s.pv.is_finite() || s.load < 0.0 || s.pv < 0.0 {
            return None;
        }
        Some(s)
    }

    /// Signed demand after *all* PV, for a fallback with no further solar
    /// subtraction. An explicit net-metering gap still preserves signed net.
    pub fn signed_net(&self) -> Option<Sample> {
        let ac = self.ac_solar.as_ref()?;
        if ac.scope.is_empty() || ac.offline_only || ac.rejected.is_some() || self.sample.sleep {
            return None;
        }
        let mut s = self.sample.clone();
        if ac.add_back == 1.0 {
            s.load -= s.pv;
        } else if ac.add_back == 0.0 && ac.valid() {
            s.load -= s.pv + ac.power_w;
        } else {
            return None;
        }
        s.pv = 0.0;
        s.load.is_finite().then_some(s)
    }
}

/// Read the same raw window as history::load, including its legacy fallback.
/// Segment metadata wins over a duplicate in the legacy migration file.
pub fn records(dir: &Path) -> Vec<Record> {
    records_window(dir, super::DEFAULT_RAW_DAYS)
}

pub fn raw_records_window(dir: &Path, days: u64) -> Vec<Record> {
    let raw = super::load_window(dir, days);
    let days: std::collections::BTreeSet<_> = raw.iter().map(|s| super::day_of(s.t)).collect();
    let mut metadata = std::collections::BTreeMap::new();
    for path in std::iter::once(super::legacy_path(dir))
        .chain(days.into_iter().map(|d| super::seg_path(dir, d)))
    {
        if let Ok(txt) = std::fs::read_to_string(path) {
            for line in txt.lines() {
                // Skip lines without opt-in metadata without a second JSON
                // parse (legacy history takes the exact stock fast path).
                if !line.contains("\"ac_solar\"") {
                    continue;
                }
                // Reject malformed opt-in metadata as an explicit gap rather
                // than silently downgrading that row to legacy behaviour.
                if let Some(sample) = Sample::from_json_line(line) {
                    let ac = serde_json::from_str::<serde_json::Value>(line)
                        .ok()
                        .and_then(|v| v.get("ac_solar").cloned())
                        .filter(|v| !v.is_null())
                        .map(|v| {
                            serde_json::from_value::<Observation>(v).unwrap_or(Observation {
                                scope: String::new(),
                                rejected: Some("malformed metadata".into()),
                                power_w: -1.0,
                                add_back: -1.0,
                                forecast: None,
                                offline_only: false,
                            })
                        });
                    metadata.insert(sample.t, ac);
                }
            }
        }
    }
    raw.into_iter()
        .map(|sample| {
            let ac_solar = metadata.remove(&sample.t).flatten();
            Record { sample, ac_solar }
        })
        .collect()
}

pub fn records_window(dir: &Path, days: u64) -> Vec<Record> {
    let mut result = raw_records_window(dir, days);
    // Only the contiguous tail of the current topology may train. Old rows
    // (including unmarked legacy opt-in data) never regain trust on a revert.
    let (scope, _, reason) = crate::acsolar::context();
    if crate::acsolar::requested().is_none() {
        // Switching off restores the original samples even in a mixed window.
        // Leave the archive intact for raw exports.
        for r in &mut result {
            r.ac_solar = None;
        }
    } else {
        let boundary = result
            .iter()
            .rposition(|r| r.ac_solar.as_ref().is_none_or(|a| a.scope != scope));
        for (i, r) in result.iter_mut().enumerate() {
            if boundary.is_some_and(|b| i <= b) || reason.is_some() {
                let a = r.ac_solar.get_or_insert(Observation {
                    scope: String::new(),
                    rejected: None,
                    power_w: -1.0,
                    add_back: -1.0,
                    forecast: None,
                    offline_only: false,
                });
                a.rejected = Some("unconfirmed or changed topology history".into());
            }
        }
    }
    result
}

/// History for replay/plugins: complete current-topology opt-in rows are
/// corrected; net-mode gaps with an untrusted/missing external watts value are
/// represented as positive load / positive surplus without a second PV debit.
/// Legacy rows and other rejected rows keep their raw recorded sample, and
/// explicitly staged offline-only rows are replayed from their own values.
/// Rows are never dropped (timestamps stay complete and ordered).
pub fn replay(dir: &Path) -> Vec<Sample> {
    if crate::acsolar::requested().is_none() {
        return super::load(dir);
    }
    let (scope, _, reason) = crate::acsolar::context();
    raw_records_window(dir, super::DEFAULT_RAW_DAYS)
        .iter()
        .map(|r| replay_sample(r, &scope, reason.is_none()))
        .collect()
}

fn replay_sample(r: &Record, live_scope: &str, context_ok: bool) -> Sample {
    let Some(ac) = r.ac_solar.as_ref() else {
        return r.sample.clone();
    };
    if ac.offline_only {
        if ac.rejected.is_none()
            && ac.power_w.is_finite()
            && ac.power_w >= 0.0
            && (ac.add_back == 0.0 || ac.add_back == 1.0)
            && !r.sample.sleep
        {
            let mut s = r.sample.clone();
            s.load += ac.power_w * ac.add_back;
            s.pv += ac.power_w;
            if s.load.is_finite() && s.pv.is_finite() && s.load >= 0.0 && s.pv >= 0.0 {
                return s;
            }
        }
        return r.sample.clone();
    }
    if context_ok && !ac.scope.is_empty() && ac.scope == live_scope {
        if let Some(s) = r.corrected() {
            return s;
        }
        if ac.rejected.is_none() {
            if let Some(mut s) = r.signed_net() {
                s.pv = (-s.load).max(0.0);
                s.load = s.load.max(0.0);
                return s;
            }
        }
    }
    r.sample.clone()
}
