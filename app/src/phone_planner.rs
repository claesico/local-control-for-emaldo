// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// "Phone" planner — local, price-only emulation of the default plan shown in
// the vendor's phone app (the `is_master: false` / omitted table).
//
// Runtime inputs are ONLY our own electricity prices (local Nordpool day-ahead
// spot cache written by `prices.rs`, falling back to the host's resolved
// PlannerInput prices for unpublished future quarters) plus local clock time
// and battery state. It never contacts vendor servers, never reads tokens or
// login state, and never reads vendor plan files.
//
// Formula and validation notes: docs/VENDOR_PLANS.md.

use lce_planner_api as api;
use lce_planner_api::{
    Intent, Plan, PlanSlot, Planner, PlannerError, SettingKind, SettingSpec, SettingValue,
};

pub const PLANNER_ID: &str = "phone";
const PLANNER_LABEL: &str = "Phone";

const SLOT_SECS: i64 = 900;
const RPN_CHEAP_MAX: f64 = -0.30;
const RPN_DISCHARGE_MIN: f64 = -0.25;
/// Throughput slider default / reference: the original phone app cycles about
/// 25 kWh/day per side on the reference 15 kWh pack.
pub const DEFAULT_THROUGHPUT_KWH: f64 = 25.0;
pub const MIN_THROUGHPUT_KWH: f64 = 3.0;

const SETTING_THRESHOLD_SOURCE: &str = "threshold_source";
const SETTING_CHARGE_THRESHOLD: &str = "charge_threshold";
const SETTING_DISCHARGE_THRESHOLD: &str = "discharge_threshold";
const PHONE_SRC_TEMPLATE: &str = "cached_template";
const PHONE_SRC_ECON: &str = "local_econ";

pub struct PhonePlanner;

impl Planner for PhonePlanner {
    fn id(&self) -> &'static str {
        PLANNER_ID
    }

    fn label(&self) -> &'static str {
        PLANNER_LABEL
    }

    fn description(&self) -> &'static str {
        "Emulates the default plan visible in the original phone app with quite high accuracy, computed locally from Nordpool electricity spot prices only (no vendor account login and no cloud plan input). It is a local emulation, not an official vendor plan. The original phone app is tuned to about 25 kWh/day of cycling; that is the default below, and the slider lets you trade cycling down toward 3 kWh/day."
    }

    fn settings(&self) -> Vec<SettingSpec> {
        vec![
            SettingSpec {
                key: "throughput_kwh".into(),
                label: "Daily throughput".into(),
                help: "Battery energy cycled per day. The original phone app has it at about 25 kWh/day: at 25 kWh/day the plan runs unchanged; sliding below 25 scales charge and discharge power linearly (and tracks simulated state of charge accordingly) to reduce cycling. The driver's reserve, fuse guard and hard limits still apply on top.".into(),
                kind: SettingKind::Number,
                default: SettingValue::Number(DEFAULT_THROUGHPUT_KWH),
                unit: "kWh/day".into(),
                min: Some(MIN_THROUGHPUT_KWH),
                max: Some(DEFAULT_THROUGHPUT_KWH),
                step: Some(1.0),
                options: Vec::new(),
                advanced: false,
            },
            SettingSpec {
                key: "sleep".into(),
                label: "Sleep inverters in quiet slots".into(),
                help: "Opt-in, off by default. Overlay planned Sleep slots on long idle, PV-free runs in the emulated phone plan (runs of at least the driver's sleep min_slots). Takes effect only when the driver's global Sleep switch is also enabled — without global Sleep this planner emits plain Idle slots (the driver's dynamic idle doze still follows its global settings).".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(false),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: false,
            },
            SettingSpec {
                key: SETTING_THRESHOLD_SOURCE.into(),
                label: "Threshold source (charge/discharge cutoffs)".into(),
                help: "Published by vendor (default) follows the local cached server template c2/s1 (divided by 100 onto the rpn score) with fallback to the manual cutoffs (-30/-25 by default) if no cache exists. Calculated locally computes C2/S1 break-even thresholds from horizon price ratios, round-trip efficiency and battery wear cost (wear_eur_per_kwh). Manual thresholds always uses the manual numbers below. This planner never uses network or tokens.".into(),
                kind: SettingKind::Choice,
                default: SettingValue::Text(PHONE_SRC_TEMPLATE.into()),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: vec![
                    api::SettingOption {
                        value: PHONE_SRC_TEMPLATE.into(),
                        label: "Published by vendor (server template)".into(),
                    },
                    api::SettingOption {
                        value: PHONE_SRC_ECON.into(),
                        label: "Calculated locally (optimal break-even + wear)".into(),
                    },
                    api::SettingOption {
                        value: "settings".into(),
                        label: "Manual thresholds".into(),
                    },
                ],
                advanced: false,
            },
            SettingSpec {
                key: SETTING_CHARGE_THRESHOLD.into(),
                label: "Manual charge cutoff (relative %)".into(),
                help: "Charge cutoff C in percent of tanh relative price score (rpn <= C/100 is cheap band). Default -30 (i.e. rpn -0.30). Used in Manual thresholds mode and as fallback in Published-by-vendor mode if no cached server template exists.".into(),
                kind: SettingKind::Number,
                default: SettingValue::Number(-30.0),
                unit: "%".into(),
                min: Some(-100.0),
                max: Some(100.0),
                step: Some(1.0),
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_DISCHARGE_THRESHOLD.into(),
                label: "Manual discharge cutoff (relative %)".into(),
                help: "Discharge cutoff S in percent of tanh relative price score (rpn > S/100 is discharge). Default -25 (i.e. rpn -0.25). Used in Manual thresholds mode and as fallback in Published-by-vendor mode if no cached server template exists.".into(),
                kind: SettingKind::Number,
                default: SettingValue::Number(-25.0),
                unit: "%".into(),
                min: Some(-100.0),
                max: Some(100.0),
                step: Some(1.0),
                options: Vec::new(),
                advanced: true,
            },
        ]
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<Plan, PlannerError> {
        // Wide local cache window covering yesterday's pre-midnight M1 window
        // and through tomorrow's end. Cache-only read, never network fetches.
        let spot =
            crate::prices::local_cached_spot_range(input.now - 2 * 86_400, input.now + 3 * 86_400);
        let throughput = input
            .settings
            .get("throughput_kwh")
            .and_then(|v| match v {
                SettingValue::Number(x) if x.is_finite() => Some(*x),
                _ => None,
            })
            .unwrap_or(DEFAULT_THROUGHPUT_KWH);
        let sleep_overlay = matches!(input.settings.get("sleep"), Some(SettingValue::Bool(true)));
        build_phone_plan_opts(input, &spot, throughput, sleep_overlay)
    }
}

fn local_offset(ts: i64) -> i64 {
    crate::timectl::local_offset_secs(ts)
}

fn local_clock_of_day(day_num: i64, sec_of_day: i64) -> i64 {
    let base = day_num * 86_400 + sec_of_day;
    let t1 = base - local_offset(base);
    base - local_offset(t1)
}

fn local_midnight_of_day(day_num: i64) -> i64 {
    local_clock_of_day(day_num, 0)
}

fn local_day_number(ts: i64) -> i64 {
    (ts + local_offset(ts)).div_euclid(86_400)
}

fn find_price(series: &[(i64, f64)], ts: i64) -> Option<f64> {
    if series.is_empty() {
        return None;
    }
    if let Ok(i) = series.binary_search_by_key(&ts, |s| s.0) {
        return Some(series[i].1);
    }
    // Host price series may use a coarser time unit: accept the slot covering ts
    // when its span is at most one hour.
    let i = series.partition_point(|s| s.0 < ts);
    if i == 0 {
        return None;
    }
    let (s0, p0) = series[i - 1];
    let next_s = series.get(i).map(|x| x.0).unwrap_or(s0 + 3600);
    if ts < next_s && next_s - s0 <= 3600 {
        Some(p0)
    } else {
        None
    }
}

struct CodeTable {
    codes: Vec<i32>,
    m_today: i64,
    host_fallback_count: usize,
    m1_used_fallback: bool,
    rc: f64,
    rs: f64,
    cutoff_note: String,
}

fn num_setting(input: &api::PlannerInput, key: &str, default: f64) -> f64 {
    match input.settings.get(key) {
        Some(SettingValue::Number(x)) if x.is_finite() => *x,
        _ => default,
    }
}

/// Resolve `(rc, rs)` on the `rpn` fraction scale (`tanh(p/M - 1)`).
fn resolve_phone_cutoffs(
    input: &api::PlannerInput,
    m2_prices: &[f64],
    m2: f64,
) -> (f64, f64, String) {
    let src = match input.settings.get(SETTING_THRESHOLD_SOURCE) {
        Some(SettingValue::Text(t)) => t.as_str(),
        _ => PHONE_SRC_TEMPLATE,
    };
    let manual_c = num_setting(input, SETTING_CHARGE_THRESHOLD, -30.0).clamp(-99.0, 99.0);
    let manual_s = num_setting(input, SETTING_DISCHARGE_THRESHOLD, -25.0).clamp(-99.0, 99.0);
    if src == PHONE_SRC_ECON {
        let wear = if input.wear_eur_per_kwh.is_finite() {
            input.wear_eur_per_kwh.max(0.0)
        } else {
            0.0
        };
        if let Some((c_pct, s_pct)) =
            crate::vendor_planner::local_econ_c2_s1(m2_prices, m2, input.round_trip_eff, wear)
        {
            return (
                c_pct / 100.0,
                s_pct / 100.0,
                format!(
                    "local econ C2/S1={c_pct:.0}/{s_pct:.0}, eta={:.2}, wear={wear:.4}",
                    input.round_trip_eff.clamp(0.3, 1.0)
                ),
            );
        }
        return (
            manual_c / 100.0,
            manual_s / 100.0,
            "manual cutoffs (local econ unavailable)".into(),
        );
    }
    if src == PHONE_SRC_TEMPLATE {
        if let Some((c_pct, s_pct, src_note)) =
            crate::vendor_planner::cached_template_c2_s1("main", input.now)
        {
            if c_pct.is_finite() && s_pct.is_finite() {
                let rc = (c_pct / 100.0).clamp(-0.99, 0.99);
                let rs = (s_pct / 100.0).clamp(-0.99, 0.99);
                return (
                    rc,
                    rs,
                    format!("server template c2/s1={c_pct:.0}/{s_pct:.0} ({src_note})"),
                );
            }
        }
        return (
            manual_c / 100.0,
            manual_s / 100.0,
            "manual cutoffs (no cached server template)".into(),
        );
    }
    (manual_c / 100.0, manual_s / 100.0, "manual settings".into())
}

/// Compute the local-day anchors for `now` in the process timezone.
fn local_anchors(now: i64) -> (i64, i64, i64, i64) {
    let day_num = local_day_number(now);
    let m_today = local_midnight_of_day(day_num);
    let m_tomorrow = local_midnight_of_day(day_num + 1);
    let m_day2 = local_midnight_of_day(day_num + 2);
    let t_1330 = local_clock_of_day(day_num, 13 * 3600 + 30 * 60);
    (m_today, m_tomorrow, m_day2, t_1330)
}

/// Compute the phone code table from spot prices `(start_unix, price)` for the
/// local-midnight-to-local-midnight 48h window `[m_today, m_day2)` with segment
/// split at `t_1330` and segment-1 window `[t_1330 - 24h, m_tomorrow)`.
#[cfg(test)]
fn compute_code_table(
    spot: &[(i64, f64)],
    host_series: &[(i64, f64)],
    m_today: i64,
    m_tomorrow: i64,
    m_day2: i64,
    t_1330: i64,
) -> Result<CodeTable, PlannerError> {
    compute_code_table_inner(spot, host_series, m_today, m_tomorrow, m_day2, t_1330, None)
}

fn compute_code_table_inner(
    spot: &[(i64, f64)],
    host_series: &[(i64, f64)],
    m_today: i64,
    m_tomorrow: i64,
    m_day2: i64,
    t_1330: i64,
    input: Option<&api::PlannerInput>,
) -> Result<CodeTable, PlannerError> {
    let mut s_sorted: Vec<(i64, f64)> = spot
        .iter()
        .copied()
        .filter(|(_, p)| p.is_finite())
        .collect();
    s_sorted.sort_by_key(|s| s.0);
    s_sorted.dedup_by_key(|s| s.0);

    let spot_at = |ts: i64| -> Option<f64> { find_price(&s_sorted, ts) };
    let host_price_at = |ts: i64| -> Option<f64> { find_price(host_series, ts) };
    let price_for_ts = |ts: i64| -> Option<(f64, bool)> {
        if let Some(p) = spot_at(ts) {
            return Some((p, true));
        }
        host_price_at(ts).map(|p| (p, false))
    };

    if m_tomorrow - m_today < 20 * 3600 || m_day2 - m_tomorrow < 20 * 3600 {
        return Err(PlannerError("Phone: unexpected local day geometry".into()));
    }

    // Segment 2 reference mean M2 = mean over [today 13:30 local, tomorrow end)
    // (exact server formula). Every slot on this window must have a price.
    let mut m2_sum = 0.0;
    let mut m2_cnt = 0usize;
    let mut m2_prices: Vec<f64> = Vec::new();
    let mut t = t_1330;
    while t < m_day2 {
        let Some((p, _)) = price_for_ts(t) else {
            return Err(PlannerError(format!(
                "Phone: no price available for slot {t} (local spot cache and host prices missing)"
            )));
        };
        m2_sum += p;
        m2_cnt += 1;
        m2_prices.push(p);
        t += SLOT_SECS;
    }
    if m2_cnt == 0 {
        return Err(PlannerError("Phone: empty segment-2 window".into()));
    }
    let m2 = m2_sum / m2_cnt as f64;
    let (rc, rs, cutoff_note) = match input {
        Some(inp) => resolve_phone_cutoffs(inp, &m2_prices, m2),
        None => (RPN_CHEAP_MAX, RPN_DISCHARGE_MIN, "reference cutoffs".into()),
    };

    // Segment 1 reference mean M1 window: [today 13:30 - 24h, tonight 24:00 local).
    let w1_start = t_1330 - 86_400;
    let mut m1_sum = 0.0;
    let mut m1_cnt = 0usize;
    let mut w1_missing = false;
    let mut t = w1_start;
    while t < m_tomorrow {
        match price_for_ts(t) {
            Some((p, _)) => {
                m1_sum += p;
                m1_cnt += 1;
            }
            None => w1_missing = true,
        }
        t += SLOT_SECS;
    }
    // If yesterday's cache was pruned, fall back to today's 24h mean.
    let mut m1_used_fallback = false;
    let m1 = if !w1_missing && m1_cnt > 0 {
        m1_sum / m1_cnt as f64
    } else {
        m1_used_fallback = true;
        let mut s = 0.0;
        let mut n = 0usize;
        let mut tt = m_today;
        while tt < m_tomorrow {
            if let Some((p, _)) = price_for_ts(tt) {
                s += p;
                n += 1;
            }
            tt += SLOT_SECS;
        }
        if n == 0 {
            return Err(PlannerError(
                "Phone: no prices available for M1 estimate".into(),
            ));
        }
        s / n as f64
    };

    let n_slots = ((m_day2 - m_today) / SLOT_SECS) as usize;
    let mut codes = Vec::with_capacity(n_slots);
    let mut host_fallback_count = 0usize;
    for i in 0..n_slots {
        let ts = m_today + i as i64 * SLOT_SECS;
        let Some((p, from_cache)) = price_for_ts(ts) else {
            return Err(PlannerError(format!("Phone: missing price at {ts}")));
        };
        if !from_cache {
            host_fallback_count += 1;
        }
        let p_next = if ts + SLOT_SECS < m_day2 {
            price_for_ts(ts + SLOT_SECS).map(|x| x.0).unwrap_or(p)
        } else {
            // Last quarter of tomorrow: first quarter after tomorrow midnight
            // is usually unpublished; use if known, else non-falling.
            price_for_ts(m_day2).map(|x| x.0).unwrap_or(p)
        };
        let reference = if ts < t_1330 { m1 } else { m2 };
        let r = if reference.is_finite() && reference.abs() > 1e-12 {
            (p / reference - 1.0).tanh()
        } else {
            0.0
        };
        let falling = p_next < p;
        let plans_idle = r <= rc && falling;
        let code = if r > rs {
            -15
        } else if plans_idle {
            0
        } else if r <= rc {
            100
        } else {
            0
        };
        codes.push(code);
    }

    Ok(CodeTable {
        codes,
        m_today,
        host_fallback_count,
        m1_used_fallback,
        rc,
        rs,
        cutoff_note,
    })
}

#[cfg(test)]
fn build_phone_plan(
    input: &api::PlannerInput,
    spot: &[(i64, f64)],
    throughput_kwh: f64,
) -> Result<Plan, PlannerError> {
    build_phone_plan_opts(input, spot, throughput_kwh, false)
}

pub fn build_phone_plan_opts(
    input: &api::PlannerInput,
    spot: &[(i64, f64)],
    throughput_kwh: f64,
    sleep_overlay: bool,
) -> Result<Plan, PlannerError> {
    if input.capacity_wh <= 0.0 {
        return Err(PlannerError("Phone: battery capacity unknown".into()));
    }
    let mut host_series: Vec<(i64, f64)> =
        input.prices.iter().map(|(s, imp, _)| (*s, *imp)).collect();
    host_series.sort_by_key(|s| s.0);

    let (m_today, m_tomorrow, m_day2, t_1330) = local_anchors(input.now);
    let ct = compute_code_table_inner(
        spot,
        &host_series,
        m_today,
        m_tomorrow,
        m_day2,
        t_1330,
        Some(input),
    )?;

    // Map slot codes into driver PlanSlots using charge-to-% / discharge-to-%
    // semantics, with linear throughput scaling (scale = 1 at 25 kWh/day).
    let t_target = throughput_kwh.clamp(MIN_THROUGHPUT_KWH, DEFAULT_THROUGHPUT_KWH);
    let scale = (t_target / DEFAULT_THROUGHPUT_KWH).clamp(0.0, 1.0);
    let slot_h = SLOT_SECS as f64 / 3600.0;
    let eta = input.round_trip_eff.clamp(0.5, 1.0);
    let one_way = eta.sqrt();
    let floor = crate::optimizer::planner_floor_percent(
        input.reserve_percent,
        input.reserve_margin_percent,
    );
    let cap = input.max_soc_percent.clamp(floor, 100.0);
    let floor_wh = input.capacity_wh * floor / 100.0;
    let mut stored = (input.capacity_wh * input.soc / 100.0).max(0.0);

    let mut slots: Vec<PlanSlot> = Vec::new();
    for (i, code) in ct.codes.iter().enumerate() {
        let start = ct.m_today + i as i64 * SLOT_SECS;
        let end = start + SLOT_SECS;
        if end <= input.now {
            continue;
        }
        let mut intent = Intent::Idle;
        let mut power = 0.0f64;
        let ev_block = input.ev_slots.contains(&start);
        let force_idle = input.forced_idle.contains(&start);
        if !force_idle {
            if *code > 0 && input.charge_limit_w > 0.0 {
                let target_pct = (*code as f64).clamp(0.0, cap);
                let target_wh = input.capacity_wh * target_pct / 100.0;
                let room_wh = target_wh - stored;
                if room_wh > 1.0 {
                    let w_raw = (room_wh / one_way / slot_h).min(input.charge_limit_w);
                    let w = w_raw * scale;
                    if w >= 1.0 {
                        intent = Intent::Charge;
                        power = w;
                        stored = (stored + w * slot_h * one_way).min(target_wh);
                    }
                }
            } else if *code < 0 && !ev_block && input.discharge_limit_w > 0.0 {
                let target_pct = ((-*code) as f64).clamp(floor, 100.0);
                let target_wh = input.capacity_wh * target_pct / 100.0;
                let spare_wh = stored - target_wh.max(floor_wh);
                if spare_wh > 1.0 {
                    let w_raw = (spare_wh * one_way / slot_h).min(input.discharge_limit_w);
                    let w = w_raw * scale;
                    if w >= 1.0 {
                        intent = Intent::Discharge;
                        power = -w;
                        stored = (stored - w * slot_h / one_way).max(target_wh);
                    }
                }
            }
        }
        let est = input.estimated_from.is_some_and(|from| start >= from)
            || (start >= ct.m_today && !spot_at_ts(spot, start));
        slots.push(PlanSlot {
            start,
            price: price_at_host(input, start),
            pv_w: pv_at(input, start),
            intent,
            power_w: power,
            estimated: est,
            reserved_up_w: None,
            reserved_down_w: None,
            balancing_revenue_eur: 0.0,
            // Phone schedule slots keep their pre-existing dispatch semantics.
            sell_w: None,
        });
    }

    // Opt-in sleep overlay (same semantics as the retired cloud planner):
    // overlay Sleep on quiet idle runs only when both the planner option and
    // the driver's global sleep switch (sleep_min_slots > 0) are enabled.
    if sleep_overlay && input.sleep_min_slots > 0 {
        let min = input.sleep_min_slots as usize;
        let quiet = |s: &PlanSlot| s.intent == Intent::Idle && s.pv_w < 50.0;
        for run in slots.chunk_by_mut(|a, b| quiet(a) == quiet(b)) {
            if run.len() >= min && quiet(&run[0]) {
                run.iter_mut().for_each(|s| s.intent = Intent::Sleep);
            }
        }
    }

    if slots.is_empty() {
        return Err(PlannerError("Phone: no future slots in horizon".into()));
    }
    let current = slots
        .iter()
        .find(|s| s.start <= input.now && s.start + SLOT_SECS > input.now)
        .or_else(|| slots.first())
        .ok_or_else(|| PlannerError("Phone: empty plan".into()))?;
    let now_power_w = current.power_w.round() as i32;
    let now_intent = current.intent;
    let m1_note = if ct.m1_used_fallback {
        ", M1 from today mean"
    } else {
        ""
    };
    let n_slots = ct.codes.len();
    let reason = format!(
        "Phone: local price-only phone-app emulation, throughput {t_target:.1} kWh/day (full at 25), local spot cache on {} of {} slots, host prices on {}{}, rpn cutoffs <= {:.4} / > {:.4} ({})",
        n_slots - ct.host_fallback_count,
        n_slots,
        ct.host_fallback_count,
        m1_note,
        ct.rc,
        ct.rs,
        ct.cutoff_note
    );

    Ok(Plan {
        now_power_w,
        now_intent,
        reason,
        slots,
        est_saving_eur: 0.0,
        balancing_revenue_eur: 0.0,
    })
}

fn spot_at_ts(spot: &[(i64, f64)], ts: i64) -> bool {
    spot.iter().any(|(s, _)| *s == ts)
}

fn price_at_host(input: &api::PlannerInput, start: i64) -> f64 {
    input
        .prices
        .iter()
        .find(|(s, _, _)| *s == start)
        .map(|(_, import, _)| *import)
        .unwrap_or(0.0)
}

fn pv_at(input: &api::PlannerInput, start: i64) -> f64 {
    input
        .pv
        .iter()
        .find(|(s, _)| *s == start)
        .map(|(_, w)| *w)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SPOT_FIRST_INDEX: i64 = -48;
    const SPOT_EUR_MWH: [f64; 240] = [
        19.96, 20.66, 19.64, 17.55, 21.29, 18.22, 16.46, 15.12, 12.47, 14.67, 25.79, 39.41, 24.89,
        28.89, 31.19, 33.19, 29.22, 28.91, 29.94, 29.90, 29.96, 28.90, 28.90, 28.83, 32.60, 29.96,
        23.68, 15.72, 29.07, 27.83, 18.19, 12.08, 29.06, 25.17, 15.40, 7.63, 27.73, 22.00, 14.91,
        7.84, 25.82, 17.10, 9.24, 5.86, 17.21, 8.48, 6.21, 4.01, 9.26, 9.29, 6.19, 3.97, 7.30,
        7.33, 7.27, 5.45, 6.17, 5.38, 4.31, 3.97, 4.33, 4.33, 4.45, 4.69, 4.22, 3.99, 4.42, 4.92,
        4.28, 4.38, 6.82, 9.51, 4.37, 9.63, 19.96, 25.63, 18.43, 22.11, 27.80, 37.39, 30.04, 37.47,
        42.46, 40.16, 39.07, 34.07, 40.74, 37.26, 39.37, 34.23, 37.90, 37.42, 40.62, 37.94, 37.21,
        34.31, 36.35, 33.96, 36.17, 35.68, 33.55, 41.75, 34.15, 33.62, 37.06, 37.88, 41.51, 48.68,
        49.94, 50.61, 54.80, 65.90, 63.55, 55.61, 55.68, 54.26, 61.11, 55.35, 49.85, 52.09, 55.83,
        59.68, 54.31, 54.04, 46.28, 59.71, 59.01, 57.22, 61.11, 53.29, 48.82, 40.72, 57.01, 49.32,
        45.35, 36.66, 54.46, 49.51, 44.24, 37.64, 50.92, 37.02, 37.56, 31.69, 70.64, 34.56, 25.54,
        16.40, 31.18, 31.50, 32.56, 32.76, 33.24, 34.26, 34.08, 31.04, 29.46, 31.72, 33.96, 37.70,
        34.34, 35.10, 37.71, 38.03, 35.26, 35.76, 37.71, 50.79, 29.37, 32.95, 49.06, 69.87, 45.50,
        52.40, 62.45, 75.29, 67.57, 75.18, 75.17, 81.58, 90.59, 90.21, 93.60, 94.88, 95.98, 97.59,
        92.19, 90.14, 91.79, 91.16, 89.77, 89.13, 87.49, 91.19, 96.32, 99.95, 96.33, 99.65, 100.73,
        105.08, 105.23, 118.14, 125.78, 127.95, 124.91, 127.75, 128.38, 131.65, 131.57, 132.53,
        131.07, 133.85, 133.58, 133.39, 140.87, 143.00, 137.42, 136.82, 134.27, 133.29, 133.41,
        131.34, 131.55, 128.08, 137.83, 131.19, 128.31, 122.78, 125.05, 113.05, 101.47, 86.06,
        122.92, 107.16, 90.72, 80.83, 98.10, 86.07, 75.80, 68.30,
    ];
    const EXPECTED_HCD: [i32; 192] = [
        100, 0, 0, 100, 100, 0, 0, 100, 0, 0, 0, 100, 100, 100, 100, 0, 0, 100, 100, 0, 100, 100,
        100, 0, 100, 100, 100, -15, 100, 0, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15,
        -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, 0, 100, 100, 100, 100,
        100, 100, 100, 0, -15, -15, 0, 0, 0, -15, 0, 100, 0, -15, -15, 0, 0, 100, -15, -15, -15,
        -15, 0, 0, 100, -15, 0, 0, 100, 0, 0, 0, 100, 0, 100, 0, 100, -15, 0, 0, 100, 100, 100,
        100, 100, 100, 0, 0, 0, 100, 100, 100, 0, 100, 100, 100, 0, 100, 100, 100, 0, 100, 100,
        100, -15, 100, 0, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15,
        -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15,
        -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15,
        -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15, -15,
    ];

    const REF_MIDNIGHT: i64 = 1_798_498_800; // 2026-12-28 23:00 UTC: reference table midnight (UTC+1)

    /// Local midnight (in the test process's timezone) of the local calendar day
    /// containing `REF_MIDNIGHT + 12 h`, so planner-level tests build on the
    /// local-day lattice regardless of the machine's timezone.
    fn test_local_midnight() -> i64 {
        local_midnight_of_day(local_day_number(REF_MIDNIGHT + 12 * 3600))
    }

    /// 60 h of fixture prices starting 12 h before `midnight` (yesterday 12:00
    /// local through day-after-tomorrow 00:00 local on a 24 h day), covering
    /// both reference-mean windows and the 48 h plan horizon.
    fn fixture_spot_at(midnight: i64) -> Vec<(i64, f64)> {
        SPOT_EUR_MWH
            .iter()
            .enumerate()
            .map(|(k, p)| (midnight + (SPOT_FIRST_INDEX + k as i64) * 900, *p))
            .collect()
    }

    fn fixture_input(now: i64, spot: &[(i64, f64)]) -> api::PlannerInput {
        let prices: Vec<(i64, f64, f64)> = spot
            .iter()
            .map(|(s, p)| (*s, *p / 1000.0, *p / 1000.0))
            .collect();
        api::PlannerInput {
            prices,
            pv: vec![],
            load: vec![],
            load_now_w: 500.0,
            soc: 50.0,
            capacity_wh: 15_000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 0.0,
            max_soc_percent: 100.0,
            charge_limit_w: 10_000.0,
            discharge_limit_w: 10_000.0,
            round_trip_eff: 0.95,
            min_spread: 0.01,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            sell_from_battery: false,
            pv_routing: false,
            forced_idle: vec![],
            forced: vec![],
            ev_slots: vec![],
            balancing: vec![],
            now,
            slot_secs: 900,
            sleep_min_slots: 0,
            idle_cost_w: 0.0,
            history: vec![],
            estimated_from: None,
            pv_raw: vec![],
            site: None,
            state_dir: None,
            settings: BTreeMap::new(),
        }
    }

    #[test]
    fn phone_formula_matches_reference_phone_table_from_public_spot() {
        // Fixed absolute timestamps: pure formula reference vector (UTC+1 day).
        let spot = fixture_spot_at(REF_MIDNIGHT);
        let ct = compute_code_table(
            &spot,
            &[],
            REF_MIDNIGHT,
            REF_MIDNIGHT + 86_400,
            REF_MIDNIGHT + 2 * 86_400,
            REF_MIDNIGHT + 13 * 3600 + 1800,
        )
        .expect("codes compute");
        assert_eq!(ct.codes.len(), 192);
        assert_eq!(ct.host_fallback_count, 0, "test uses pure spot input only");
        let exact = ct
            .codes
            .iter()
            .zip(EXPECTED_HCD.iter())
            .filter(|(a, b)| **a == **b)
            .count();
        assert_eq!(exact, 192, "expected 192/192 exact slot match, got {exact}");

        // Planner output at default 25 kWh/day passes host validation (anchored
        // to this machine's local midnight so the test is timezone-independent).
        let m_today = test_local_midnight();
        let local_spot = fixture_spot_at(m_today);
        let inp = fixture_input(m_today + 13 * 3600, &local_spot);
        let plan =
            build_phone_plan(&inp, &local_spot, DEFAULT_THROUGHPUT_KWH).expect("plan builds");
        assert!(api::validate(&plan, &inp).is_ok());
    }

    #[test]
    fn throughput_slider_defaults_to_25_and_scales_energy_down() {
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);
        let inp = fixture_input(m_today, &spot);
        let p25 = build_phone_plan(&inp, &spot, 25.0).expect("25 plan");
        let p125 = build_phone_plan(&inp, &spot, 12.5).expect("12.5 plan");
        let p3 = build_phone_plan(&inp, &spot, 3.0).expect("3 plan");
        for p in [&p25, &p125, &p3] {
            assert!(api::validate(p, &inp).is_ok());
        }
        let kwh_out = |p: &Plan| -> f64 {
            p.slots
                .iter()
                .filter(|s| s.power_w < 0.0)
                .map(|s| -s.power_w * 0.25 / 1000.0)
                .sum()
        };
        let kwh_in = |p: &Plan| -> f64 {
            p.slots
                .iter()
                .filter(|s| s.power_w > 0.0)
                .map(|s| s.power_w * 0.25 / 1000.0)
                .sum()
        };
        assert!(
            kwh_out(&p25) > 20.0,
            "full throughput kWh out = {}",
            kwh_out(&p25)
        );
        assert!(kwh_out(&p125) < kwh_out(&p25));
        assert!(kwh_out(&p3) < kwh_out(&p125));
        assert!(kwh_in(&p125) < kwh_in(&p25));
        assert!(kwh_in(&p3) < kwh_in(&p125));
        for (s25, s3) in p25.slots.iter().zip(p3.slots.iter()) {
            if s25.intent == Intent::Discharge && s3.intent == Intent::Discharge {
                assert!(s3.power_w.abs() <= s25.power_w.abs() + 1e-6);
            }
        }
    }

    #[test]
    fn settings_spec_has_bounded_25_kwh_slider() {
        let specs = PhonePlanner.settings();
        assert_eq!(specs.len(), 5);
        for sp in &specs {
            assert!(!sp.help.contains("Emaldo"), "brand word in help {}", sp.key);
            assert!(
                !sp.label.contains("Emaldo"),
                "brand word in label {}",
                sp.key
            );
        }
        let s = &specs[0];
        assert_eq!(s.key, "throughput_kwh");
        assert_eq!(s.kind, SettingKind::Number);
        assert_eq!(s.default, SettingValue::Number(25.0));
        assert_eq!(s.min, Some(3.0));
        assert_eq!(s.max, Some(25.0));
        assert!(!s.help.contains("Emaldo"));
        assert!(!specs[1].help.contains("Emaldo"));
        assert!(!PhonePlanner.label().contains("Emaldo"));
        assert!(!PhonePlanner.description().contains("Emaldo"));
        assert_eq!(specs[1].key, "sleep");
        assert_eq!(specs[1].default, SettingValue::Bool(false));

        let mut stored = BTreeMap::new();
        stored.insert("throughput_kwh".into(), SettingValue::Number(99.0));
        let resolved = api::resolve_settings(&specs, Some(&stored));
        assert_eq!(
            resolved.get("throughput_kwh"),
            Some(&SettingValue::Number(25.0))
        );
        stored.insert("throughput_kwh".into(), SettingValue::Number(-1.0));
        let resolved = api::resolve_settings(&specs, Some(&stored));
        assert_eq!(
            resolved.get("throughput_kwh"),
            Some(&SettingValue::Number(3.0))
        );
    }

    #[test]
    fn falls_back_to_host_prices_when_spot_cache_empty() {
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);
        let now = m_today + 12 * 3600; // midday local
        let inp = fixture_input(now, &spot);
        let plan = build_phone_plan(&inp, &[], 25.0).expect("host price fallback works");
        assert!(api::validate(&plan, &inp).is_ok());
        assert!(plan.slots.iter().all(|s| s.start + SLOT_SECS > now));
    }

    #[test]
    fn planner_reads_local_nordpool_cache_files_end_to_end() {
        let _ctx_guard = crate::prices::local_cache_test_guard();
        struct CacheCtxReset;
        impl Drop for CacheCtxReset {
            fn drop(&mut self) {
                crate::prices::clear_local_cache_context();
            }
        }
        let _cache_reset = CacheCtxReset;

        let dir = std::env::temp_dir().join(format!("lce-phone-cache-it-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let area = "TESTAREA_PHONE";
        let currency = "EUR";
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);
        // Group fixture spot values into per-local-date cache files exactly like prices.rs.
        let mut by_date: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
            std::collections::BTreeMap::new();
        for (s, p) in &spot {
            let d = crate::timectl::date_string(*s, crate::timectl::local_offset_secs(*s));
            by_date.entry(d).or_default().push(serde_json::json!({
                "start": s,
                "eur_mwh": p,
            }));
        }
        for (date, slots) in &by_date {
            let doc = serde_json::json!({
                "delivery_area": area,
                "currency": currency,
                "today": date,
                "fetched_at": REF_MIDNIGHT,
                "slots": slots,
            });
            std::fs::write(
                dir.join(format!("prices-{area}-{date}.json")),
                serde_json::to_string(&doc).unwrap(),
            )
            .unwrap();
        }
        crate::prices::set_local_cache_context(dir.clone(), area.into(), currency.into());

        // Evaluate at 14:00 local -> future starts inside segment 2.
        let now = m_today + 14 * 3600;
        let mut inp = fixture_input(now, &spot);
        let specs = PhonePlanner.settings();
        inp.settings = api::resolve_settings(&specs, None);
        let plan = PhonePlanner
            .plan(&inp)
            .expect("PhonePlanner reads local cache");
        assert!(api::validate(&plan, &inp).is_ok());
        assert!(
            plan.reason.contains(&format!(
                "local spot cache on {} of {} slots",
                plan.slots.len(),
                plan.slots.len()
            )) || plan.reason.contains("host prices on 0"),
            "{}",
            plan.reason
        );
        assert!(
            !plan.reason.contains("M1 from today mean"),
            "yesterday cache should be present: {}",
            plan.reason
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sleep_overlay_is_opt_in_and_requires_global_sleep() {
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);
        let mut inp = fixture_input(m_today + 11 * 3600, &spot); // late morning local
                                                                 // Default (opt-in off): no Sleep slots even when global sleep is enabled.
        inp.sleep_min_slots = 4;
        let off = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(off.slots.iter().all(|s| s.intent != Intent::Sleep));
        // Opt-in on AND global sleep enabled (sleep_min_slots = 4): at least one Sleep slot.
        let on = build_phone_plan_opts(&inp, &spot, 25.0, true).unwrap();
        assert!(on.slots.iter().any(|s| s.intent == Intent::Sleep));
        assert!(api::validate(&on, &inp).is_ok());
        // Opt-in on but global sleep disabled (sleep_min_slots = 0): no Sleep slots.
        let mut no_global = inp.clone();
        no_global.sleep_min_slots = 0;
        let no_g = build_phone_plan_opts(&no_global, &spot, 25.0, true).unwrap();
        assert!(no_g.slots.iter().all(|s| s.intent != Intent::Sleep));
    }

    #[test]
    fn registered_as_phone_planner() {
        assert!(crate::planners::is_registered("phone"));
        assert!(
            crate::planners::is_registered("emaldo"),
            "legacy id maps to Phone"
        );
        let p = crate::planners::make_planner("phone").unwrap();
        assert_eq!(p.id(), "phone");
        assert_eq!(p.label(), "Phone");
    }

    struct TestDirGuard;
    impl Drop for TestDirGuard {
        fn drop(&mut self) {
            crate::vendor_planner::set_test_template_cache_dir(None);
        }
    }

    #[test]
    fn phone_threshold_source_modes_fallback_and_manual() {
        let _guard = TestDirGuard;
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);

        let mut inp = fixture_input(m_today, &spot);
        let (m0, mt, m2d, t1330) = (
            m_today,
            m_today + 86_400,
            m_today + 2 * 86_400,
            m_today + 13 * 3600 + 1800,
        );
        let ct_default =
            compute_code_table_inner(&spot, &[], m0, mt, m2d, t1330, Some(&inp)).unwrap();
        assert!((ct_default.rc - -0.30).abs() < 1e-12 && (ct_default.rs - -0.25).abs() < 1e-12);
        let plan_default = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(api::validate(&plan_default, &inp).is_ok());
        assert!(plan_default
            .reason
            .contains("manual cutoffs (no cached server template)"));

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("lce-phone-tpl-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::vendor_planner::set_test_template_cache_dir(Some(dir.clone()));
        let doc = serde_json::json!({"fetched_at": m_today, "template": {"c1": -10, "c2": -10, "c3": 0, "s1": 0, "s2": 0}});
        let path = dir.join("vendor_cloud_price_template.json");
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let plan_cached = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(api::validate(&plan_cached, &inp).is_ok());
        assert!(
            plan_cached
                .reason
                .contains("rpn cutoffs <= -0.1000 / > 0.0000"),
            "{}",
            plan_cached.reason
        );
        assert!(
            plan_cached.reason.contains("server template c2/s1=-10/0"),
            "{}",
            plan_cached.reason
        );

        let doc2 = serde_json::json!({"fetched_at": m_today, "template": {"c1": -18, "c2": -18, "c3": 0, "s1": -16, "s2": -16}});
        std::fs::write(&path, serde_json::to_vec(&doc2).unwrap()).unwrap();
        let plan_cached2 = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(
            plan_cached2
                .reason
                .contains("rpn cutoffs <= -0.1800 / > -0.1600"),
            "{}",
            plan_cached2.reason
        );

        std::fs::write(&path, b"{bad").unwrap();
        inp.settings
            .insert(SETTING_CHARGE_THRESHOLD.into(), SettingValue::Number(-12.0));
        inp.settings.insert(
            SETTING_DISCHARGE_THRESHOLD.into(),
            SettingValue::Number(-8.0),
        );
        let plan_fb = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(
            plan_fb
                .reason
                .contains("rpn cutoffs <= -0.1200 / > -0.0800"),
            "{}",
            plan_fb.reason
        );
        assert!(api::validate(&plan_fb, &inp).is_ok());

        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        inp.settings.insert(
            SETTING_THRESHOLD_SOURCE.into(),
            SettingValue::Text("settings".into()),
        );
        let plan_man = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(
            plan_man
                .reason
                .contains("rpn cutoffs <= -0.1200 / > -0.0800 (manual settings)"),
            "{}",
            plan_man.reason
        );

        crate::vendor_planner::set_test_template_cache_dir(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phone_local_econ_thresholds_use_wear_setting() {
        let _guard = TestDirGuard;
        let m_today = test_local_midnight();
        let spot = fixture_spot_at(m_today);
        fn rs_from(reason: &str) -> f64 {
            let part = reason.split("rpn cutoffs <= ").nth(1).unwrap();
            let rhs = part
                .split(" / > ")
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap();
            rhs.parse().unwrap()
        }
        let mut inp = fixture_input(m_today, &spot);
        inp.settings.insert(
            SETTING_THRESHOLD_SOURCE.into(),
            SettingValue::Text(PHONE_SRC_ECON.into()),
        );
        inp.round_trip_eff = 0.90;
        inp.wear_eur_per_kwh = 0.0;
        let plan_w0 = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        inp.wear_eur_per_kwh = 0.04;
        let plan_w1 = build_phone_plan_opts(&inp, &spot, 25.0, false).unwrap();
        assert!(plan_w0.reason.contains("local econ"), "{}", plan_w0.reason);
        assert!(
            !plan_w1.reason.to_lowercase().contains("emaldo"),
            "{}",
            plan_w1.reason
        );
        assert!(api::validate(&plan_w1, &inp).is_ok());
        assert!(
            rs_from(&plan_w1.reason) > rs_from(&plan_w0.reason),
            "higher wear must raise discharge cutoff"
        );
    }
}
