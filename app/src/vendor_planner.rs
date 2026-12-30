// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// "Vendor" planner — local translation of the stock on-battery local
// price-tracking planner (`linpricetrack` / `linrules` + `buyadditioncond` +
// segment reserve classification + block dispatch), using only local runtime
// inputs (local spot cache with host-price fallback, clock, SoC, battery
// limits, and host load/PV forecasts). It never contacts vendor servers and
// never reads vendor tokens or cloud plans.
//
// The rule engine (`linrules`), ranked time-block allowance engine
// (`allowance`), local relative-price formula (`vendor_prices`) and schedule
// hysteresis (`vendor_hysteresis`) are machine-verified against the 2.36.8
// firmware ELF; the 2.37.3 core planner functions are unchanged (see
// docs/VENDOR_PLANS.md §2.13). This module supplies local equivalents for the
// stock cloud/local runtime inputs they consume (relative prices, template
// thresholds, reserve levels, load/solar forecasts) and converts the resulting
// `Limp` mode to driver plan slots. Details and validation are in
// docs/VENDOR_PLANS.md section 2.

use lce_planner_api as api;
use lce_planner_api::{
    Intent, Plan, PlanSlot, Planner, PlannerError, SettingKind, SettingSpec, SettingValue,
};

pub const PLANNER_ID: &str = "vendor";
const PLANNER_LABEL: &str = "Vendor";

const SLOT_SECS: i64 = 900;

const SETTING_C1: &str = "c1";
const SETTING_C2: &str = "c2";
const SETTING_S1: &str = "s1";
const SETTING_S2: &str = "s2";
const SETTING_SMART_RESERVE: &str = "smart_reserve";

// Default stock price-template thresholds (`vendor_cloud_plan_input.json`:
// smart=76, s1=s2=5, c1=c2=c3=0). NewSegments defaults are
// [-40,-10,0,20,40] and the frozen snapshot had all-zero RelativePrice; these
// are the local default threshold template used when the user has not set
// planner threshold overrides. Other observed unit templates (e.g.
// -18/-18/-16/-16 or -8/-8/-3/10) can be entered as advanced settings.
const STOCK_C1: f64 = 0.0;
const STOCK_C2: f64 = 0.0;
const STOCK_C3: f64 = 0.0;
const STOCK_S1: f64 = 5.0;
const STOCK_S2: f64 = 5.0;

// Stock iotVer=2 PeakShavingThresholds.Original.C lower bound / emergency
// fallback (GetPeakShavingC returns the reserve Emergency threshold when peak
// shaving is disabled, clamped >=10 by UpdateReserveByMode in the stock app
// path), and NewSegments reserve thresholds.
const STOCK_PEAK_SHAVING_C: f64 = 10.0;
// Snapshot `st_price_track` `ReserveThresholds.Filtered` low-battery
// thresholds (LowBatteryProt=2, LowBatteryWarn=7; Template/NewSegments defaults
// and stock Original low fields are 5/10, and runtime ReserveKind uses Original
// buffers). Follow-up area-A RE showed the exact-default Original 5/10/74/17
// buffers score worse on the FI trace (which may use a filtered/displayed SoC
// scale); 2/7 remains an FI-calibrated local approximation, not direct stock
// Original equivalence. See docs/VENDOR_PLANS.md §2.11.
const STOCK_LOW_PROT: f64 = 2.0;
const STOCK_LOW_WARN: f64 = 7.0;
const STOCK_PLENTY: f64 = 98.0;
// Captured AI/cloud reserve setting smart=76. The user/host reserve floor is
// used as the emergency boundary below the smart boundary.
const STOCK_SMART_DEFAULT: f64 = 76.0;

// Stock `solar.(*mppt).CalcEfficiency` returns 1 for the no-PV / unknown
// branch (all three MPPT phase sums and max capacity are <= 0).
const STOCK_MPPT_NO_PV: u8 = 1;

// Power-model calibration for the local planner (not exact stock wire
// constants): stock LInControl sends only Mode/Policy; the MCU/BMS decides
// watt-level current limits. These band caps use stock reserve SoC cut points
// (LowWarn=7, smart=76, Plenty=98) and were cross-validated on the FI trace
// (see docs/VENDOR_PLANS.md §2.11); live host policy still applies derates.
fn charge_power_cap_w(soc: f64) -> f64 {
    if soc <= STOCK_LOW_WARN {
        1500.0
    } else if soc <= STOCK_SMART_DEFAULT {
        8500.0
    } else if soc <= STOCK_PLENTY {
        6000.0
    } else {
        1300.0
    }
}

// Fallback negative discharge power when the host has no load measurement or
// forecast. On live hardware `policy.rs` follows measured house load whenever
// Intent::Discharge has negative power; this prior only affects offline power
// replay / plan display when load is unavailable.
const STOCK_DISCHARGE_PRIOR_W: f64 = 1500.0;

// Stock `Limp` mode values from the verified rule engine.
const LIMP_MODE1: u8 = 1;
const LIMP_MODE2_CHARGE: u8 = 2;
const LIMP_MODE3_DISCHARGE: u8 = 3;
const LIMP_MODE4_HOLD: u8 = 4;
const LIMP_MODE5_PEAK: u8 = 5;

pub struct VendorPlanner;

impl Planner for VendorPlanner {
    fn id(&self) -> &'static str {
        PLANNER_ID
    }

    fn label(&self) -> &'static str {
        PLANNER_LABEL
    }

    fn description(&self) -> &'static str {
        "Emulates the stock on-battery AI price-tracking behavior (rule scoring and ranked charge/discharge allowances) for units running in AI mode without phone-app schedule blocks, using only local spot prices, clock, battery state and host load/PV forecasts. This is a local approximation of firmware behavior, not an official vendor plan."
    }

    fn settings(&self) -> Vec<SettingSpec> {
        let threshold = |key: &str, label: &str, help: &str, default: f64| SettingSpec {
            key: key.into(),
            label: label.into(),
            help: help.into(),
            kind: SettingKind::Number,
            default: SettingValue::Number(default),
            unit: "%".into(),
            min: Some(-100.0),
            max: Some(100.0),
            step: Some(1.0),
            options: Vec::new(),
            advanced: true,
        };
        vec![
            threshold(
                SETTING_C1,
                "C1 relative-price threshold",
                "Relative-price scale is 100*tanh(price/reference - 1) in percent. C1 sets the cheap C1 flag in rule scoring (slots strictly below C1). Default 0; observed unit templates include -18 and -8.",
                STOCK_C1,
            ),
            threshold(
                SETTING_C2,
                "C2 relative-price threshold",
                "Slots strictly below C2 form charge blocks for the ranked discharge/charge allowance budget and set the cheap C2 flag in rule scoring. Default 0; observed unit templates include -18 and -8.",
                STOCK_C2,
            ),
            threshold(
                SETTING_S1,
                "S1 relative-price threshold",
                "Slots strictly above S1 form discharge blocks for the ranked allowance budget, set the S1 rule flags and bound the 24 h peak window in the SoC additional condition. Default 5; observed unit templates include -16 and -3. Narrow bands (e.g. C2=-18, S1=-16) differ strongly from the 0/5 default.",
                STOCK_S1,
            ),
            threshold(
                SETTING_S2,
                "S2 relative-price threshold",
                "S2 sets the greater-than-S2 / at-most-S2 flags in rule scoring (relative-price scale). Default 5; observed unit templates include -16 and 10.",
                STOCK_S2,
            ),
            SettingSpec {
                key: SETTING_SMART_RESERVE.into(),
                label: "Smart reserve SoC threshold".into(),
                help: "SoC percent boundary of the smart reserve band in local reserve-kind classification and the surplus additional condition (stock Original Smart reserve level). Default 76; observed around 27-76 depending on unit reserve settings. Also keep the driver reserve floor near the unit's emergency reserve (e.g. 12%), since it sets local emergency and peak-shaving-C floors.".into(),
                kind: SettingKind::Number,
                default: SettingValue::Number(STOCK_SMART_DEFAULT),
                unit: "%".into(),
                min: Some(5.0),
                max: Some(99.0),
                step: Some(1.0),
                options: Vec::new(),
                advanced: true,
            },
        ]
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<Plan, PlannerError> {
        let spot =
            crate::prices::local_cached_spot_range(input.now - 2 * 86_400, input.now + 3 * 86_400);
        build_vendor_plan(input, &spot)
    }
}

fn number_setting(input: &api::PlannerInput, key: &str, default: f64, min: f64, max: f64) -> f64 {
    input
        .settings
        .get(key)
        .and_then(|v| match v {
            SettingValue::Number(x) if x.is_finite() => Some(*x),
            _ => None,
        })
        .unwrap_or(default)
        .clamp(min, max)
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

fn load_at(input: &api::PlannerInput, start: i64) -> Option<f64> {
    input
        .load
        .iter()
        .find(|(s, _)| *s == start)
        .map(|(_, w)| *w)
}

fn spot_at_ts(spot: &[(i64, f64)], ts: i64) -> bool {
    spot.iter().any(|(s, _)| *s == ts)
}

/// `ceilTime(t, tu)` from `socadditioncond.go` (`0x806b00`): align up to the
/// next time-unit boundary, leaving an already-aligned time unchanged.
fn ceil_time(t: i64, tu: i64) -> i64 {
    if tu <= 0 {
        return t;
    }
    let r = t.div_euclid(tu) * tu;
    if r == t {
        t
    } else {
        r + tu
    }
}

fn align_floor(t: i64, tu: i64) -> i64 {
    if tu <= 0 {
        t
    } else {
        t.div_euclid(tu) * tu
    }
}

/// Build the 24 hourly energy forecasts (Wh) starting at `start` from a W
/// series. Missing series produce zeros, matching stock datasource defaults
/// when no forecast payload is available.
fn hourly_wh(series: &[(i64, f64)], start: i64, slot_secs: i64) -> [i64; 24] {
    let mut out = [0.0_f64; 24];
    if slot_secs <= 0 {
        return [0; 24];
    }
    let slot_h = slot_secs as f64 / 3600.0;
    // Stock 24-hour forecast arrays are indexed from the current local hour
    // floor (ForecastPowerNext24Items / ForecastSolarNext24HoursItems), not
    // from the 15-min slot start; align to the hour floor.
    let hour_floor = align_floor(start, 3600);
    for &(s, w) in series {
        let dt = s - hour_floor;
        if (0..24 * 3600).contains(&dt) && w.is_finite() && w > 0.0 {
            let h = (dt / 3600) as usize;
            if h < 24 {
                out[h] += w * slot_h;
            }
        }
    }
    let mut res = [0i64; 24];
    for h in 0..24 {
        res[h] = out[h].max(0.0) as i64;
    }
    res
}

/// Exact `datasource.ProvideNetEnergySurplusEnergy` (`0x5e9acc`): sum of
/// `max(0, solar[h] - load[h])` over 24 hours.
fn net_energy_surplus(load: &[i64; 24], solar: &[i64; 24]) -> i64 {
    let mut sum = 0i64;
    for h in 0..24 {
        if solar[h] > load[h] {
            sum = sum.saturating_add(solar[h] - load[h]);
        }
    }
    sum
}

/// Exact `datasource.ProvideNetEnergyDeficitEnergy` (`0x5e9b9c`): sum of
/// `max(0, load[h] - solar[h])` until the first non-deficit hour after at
/// least one deficit hour (matches the verified loop break).
fn net_energy_deficit(load: &[i64; 24], solar: &[i64; 24]) -> i64 {
    let mut sum = 0i64;
    let mut saw_deficit = false;
    for h in 0..24 {
        if solar[h] < load[h] {
            sum = sum.saturating_add(load[h] - solar[h]);
            saw_deficit = true;
        } else if saw_deficit {
            break;
        }
    }
    sum
}

/// Exact `datasource.ProvideDischargeableSurplusEnergy` (`0x5e9c80`) with
/// f32 arithmetic and truncation toward zero.
fn dischargeable_surplus_wh(soc: f64, threshold: f64, full_energy_wh: f64) -> i64 {
    let s = soc as f32 - threshold as f32;
    let v = (s / 100.0_f32) * (full_energy_wh as f32);
    let x = v as i64; // truncates toward zero like runtime.float64toint64
    if x < 0 {
        0
    } else {
        x
    }
}

/// Exact `datasource.ProvideCFullChargeEnergy` (`0x5e9cfc`): signed int8
/// difference divided by 100 times full energy (f32), truncated to int64.
#[allow(dead_code)]
fn full_charge_energy_wh(max_soc: i8, soc: i8, full_energy_wh: u32) -> i64 {
    let d = max_soc.wrapping_sub(soc) as f32;
    let v = (d / 100.0_f32) * (full_energy_wh as f32);
    v as i64
}

/// `firstPeakDeficitWindow` (`0x8066a8`): scan from the time-unit floor of
/// `now` in time-unit steps up to `now + 24 h` for the first contiguous window
/// whose Relative price is `> s1`. Returns `(start, end)` on success.
fn first_peak_window(rel_series: &[(i64, f64)], now: i64, tu: i64, s1: f64) -> Option<(i64, i64)> {
    if tu <= 0 || rel_series.is_empty() {
        return None;
    }
    let t0 = align_floor(now, tu);
    let limit = now.saturating_add(24 * 3600);
    let mut t = t0;
    let mut start: Option<i64> = None;
    while t <= limit {
        let above = find_price(rel_series, t).is_some_and(|p| p > s1);
        if let Some(st) = start {
            if !above {
                return Some((st, ceil_time(t, tu)));
            }
        } else if above {
            start = Some(t);
        }
        t += tu;
    }
    start.map(|st| (st, ceil_time(t, tu)))
}

/// Exact `socAdditionalCondition.IsSocAdditionalConditionSatisfied`
/// (`0x805f0c`) with local forecasts and S1 threshold `s1`. Returns `false`
/// when no peak window is found (no future price > S1 in the next 24 h).
#[allow(clippy::too_many_arguments)]
fn soc_additional_condition(
    now: i64,
    soc: f64,
    full_energy_wh: f64,
    peak_shaving_c: f64,
    rel_series: &[(i64, f64)],
    load_series: &[(i64, f64)],
    solar_series: &[(i64, f64)],
    tu: i64,
    s1: f64,
) -> bool {
    let Some((start, end)) = first_peak_window(rel_series, now, tu, s1) else {
        return false;
    };
    if end <= start {
        return false;
    }
    let now_hour_floor = align_floor(now, 3600);
    // Disassembly at 0x806044-0x806140:
    //   startOffset = max(0, (start - now.Truncate(1h)) / 1h)
    //   endOffset   = min(24, (ceilTime(end, 1h) - now.Truncate(1h)) / 1h)
    // (Go integer division truncates toward zero).
    let start_off = ((start - now_hour_floor) / 3600).clamp(0, 24);
    let end_aligned = ceil_time(end, 3600);
    let end_off = ((end_aligned - now_hour_floor) / 3600).clamp(0, 24);
    if end_off <= start_off {
        return false;
    }
    let load_h = hourly_wh(load_series, now, SLOT_SECS);
    let solar_h = hourly_wh(solar_series, now, SLOT_SECS);
    let mut deficit = 0i64;
    for h in start_off as usize..end_off as usize {
        if load_h[h] > solar_h[h] {
            deficit = deficit.saturating_add(load_h[h] - solar_h[h]);
        }
    }
    let dischargeable = (((soc - peak_shaving_c) / 100.0 * full_energy_wh) as i64).max(0);
    if dischargeable <= deficit {
        return true;
    }
    let x = (((100.0 - soc) / 100.0 * full_energy_wh) as i64).max(0);
    let surplus = net_energy_surplus(&load_h, &solar_h);
    x >= surplus
}

/// Exact `surplusAdditionCond.IsEnergySurplusConditionSatisfied` (`0x806bf4`).
fn surplus_additional_condition(
    now: i64,
    soc: f64,
    full_energy_wh: f64,
    smart_threshold: f64,
    load_series: &[(i64, f64)],
    solar_series: &[(i64, f64)],
) -> bool {
    let load_h = hourly_wh(load_series, now, SLOT_SECS);
    let solar_h = hourly_wh(solar_series, now, SLOT_SECS);
    let surplus = net_energy_surplus(&load_h, &solar_h);
    let deficit = net_energy_deficit(&load_h, &solar_h);
    let dischargeable = dischargeable_surplus_wh(soc, smart_threshold, full_energy_wh);
    if dischargeable <= deficit {
        return false;
    }
    if surplus < deficit {
        return false;
    }
    let x = (((100.0 - soc) as f32 / 100.0_f32) * full_energy_wh as f32) as i64;
    let x = x.max(0);
    x < surplus - deficit
}

/// Local reserve classification used for `ReserveKind`. Mirrors the observed
/// firmware thresholds: 0/unknown at SoC 0, protection <=5, warning <=10,
/// emergency <= host reserve floor, smart <=76, plenty/fully above.
fn reserve_kind(soc: f64, emergency: f64, smart: f64) -> u16 {
    let s = soc.round().clamp(0.0, 255.0);
    if s <= 0.0 {
        0x800
    } else if s <= STOCK_LOW_PROT {
        0x001
    } else if s <= STOCK_LOW_WARN {
        0x002
    } else if s <= emergency {
        0x004
    } else if s <= smart {
        0x008
    } else if s >= STOCK_PLENTY {
        0x020
    } else {
        0x010
    }
}

/// Exact `scheduled.handler.calc` core (see docs §2.3.1): SoC-target
/// hysteresis using the verified `HysteresisCtrl[int8]` port. Stock uses this
/// only when a fresh AI/traditional schedule is present; local PlannerInput
/// carries no AI schedule payload, and `Vendor` intentionally emulates only
/// the AI price-tracking path (phone-app / `0x1A` schedule blocks are out of
/// scope — the host drives AI-mode units directly over MQTT/HA). Helper kept
/// as unit-tested coverage of the verified `HysteresisCtrl` wrapper.
#[allow(dead_code)]
fn scheduled_limp(
    target: i8,
    soc: i8,
    hyst: &mut crate::vendor_hysteresis::HysteresisCtrl,
) -> crate::linrules::Limp {
    use crate::linrules::Limp;
    hyst.update(soc);
    if target > 0 {
        if hyst.is_lower_than(target, 3) {
            Limp::new(2, 0, 0)
        } else {
            Limp::new(4, 0, 0)
        }
    } else if target == 0 {
        Limp::new(4, 0, 0)
    } else {
        let reserve = target.wrapping_neg();
        if hyst.is_higher_than(reserve, 3) {
            Limp::new(3, 0, 0)
        } else {
            Limp::new(4, 0, 0)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_allowance(
    tb: &crate::allowance::TimeBlockers,
    offset: i32,
    soc: f64,
    full_energy_wh: f64,
    max_soc: f64,
    charge_power: f64,
    peak_shaving_c: f64,
    tu_ns: i64,
) -> i8 {
    use crate::allowance::{
        calc_energy_allow_times, discharge_power_for_block, ALLOW_CHARGE, ALLOW_DISCHARGE,
    };
    let Some(block) = tb.get_by_time_offset(offset) else {
        return 0;
    };
    let (charge_n, discharge_n) = if block.allowance == ALLOW_CHARGE {
        let n = calc_energy_allow_times(
            true,
            max_soc,
            charge_power,
            soc,
            full_energy_wh,
            max_soc,
            tu_ns,
        );
        (n, 0)
    } else if block.allowance == ALLOW_DISCHARGE {
        let remaining = block.remaining_offsets(offset);
        // Stock `power_forecast` is empty locally (no cached hourly discharge
        // forecast), so `ForecastDisChargePower` is 0 for every remaining slot
        // and `DisChargePower` uses its exact 100 W fallback.
        let p = discharge_power_for_block(&remaining, tu_ns, |_| 0.0, 0.0);
        let n = calc_energy_allow_times(
            false,
            peak_shaving_c,
            p,
            soc,
            full_energy_wh,
            max_soc,
            tu_ns,
        );
        (0, n)
    } else {
        (0, 0)
    };
    block
        .calc_allowance_with_budgets(offset, charge_n, discharge_n)
        .0
}

/// Build the vendor planner from local spot prices (already fetched from cache
/// by the caller, in the same currency/MWh unit as cached spot; ratios are
/// currency-independent) and host price fallback.
pub fn build_vendor_plan(
    input: &api::PlannerInput,
    spot: &[(i64, f64)],
) -> Result<Plan, PlannerError> {
    if input.capacity_wh <= 0.0 {
        return Err(PlannerError("Vendor: battery capacity unknown".into()));
    }
    let slot_secs = if input.slot_secs > 0 {
        input.slot_secs
    } else {
        SLOT_SECS
    };
    let slot_h = slot_secs as f64 / 3600.0;
    // PlannerInput prices are import EUR/kWh while local cached spot slots are
    // price per MWh (`eur_mwh`): convert host prices to per-MWh scale so host
    // fallback slots never mix per-kWh numbers into per-MWh spot series (a
    // 1000x jump would otherwise pin tanh Relative at -100 / +100).
    let mut host_series: Vec<(i64, f64)> = input
        .prices
        .iter()
        .map(|(s, imp, _)| (*s, *imp * 1000.0))
        .filter(|(_, p)| p.is_finite())
        .collect();
    host_series.sort_by_key(|s| s.0);
    host_series.dedup_by_key(|s| s.0);

    // Zero and negative spot prices are real published prices and feed both
    // tanh Relative and the is_negative flag; only non-finite entries dropped.
    let mut spot_sorted: Vec<(i64, f64)> = spot
        .iter()
        .copied()
        .filter(|(_, p)| p.is_finite())
        .collect();
    spot_sorted.sort_by_key(|s| s.0);
    spot_sorted.dedup_by_key(|s| s.0);
    let host_sorted = host_series.clone();

    let day_num = local_day_number(input.now);
    let m_today = local_midnight_of_day(day_num);
    let m_tomorrow = local_midnight_of_day(day_num + 1);
    if m_tomorrow - m_today < 20 * 3600 {
        return Err(PlannerError("Vendor: unexpected local day geometry".into()));
    }
    let m_day2 = local_midnight_of_day(day_num + 2);
    let t_1330 = local_clock_of_day(day_num, 13 * 3600 + 30 * 60);

    let price_for_ts = |ts: i64| -> Option<(f64, bool)> {
        if let Some(p) = find_price(&spot_sorted, ts) {
            return Some((p, true));
        }
        find_price(&host_sorted, ts).map(|p| (p, false))
    };

    // Fallback combined series for reference means when pure spot does not
    // cover the full reference window: spot values preferred, unit-normalized
    // host prices filling gaps on the m_today quarter lattice.
    let mut combined: Vec<(i64, f64)> = Vec::new();
    let mut t = m_today - 3 * 86_400;
    let end = m_today + 6 * 86_400;
    while t < end {
        if let Some((p, _)) = price_for_ts(t) {
            combined.push((t, p));
        }
        t = t.saturating_add(slot_secs);
    }
    combined.sort_by_key(|s| s.0);
    combined.dedup_by_key(|s| s.0);

    // Prefer complete-window pure-spot means for M1 and M2 so tariff-inclusive
    // host import prices are never averaged into spot reference levels. Only
    // when spot lacks part of the window do we fall back to `combined` (and
    // ultimately today's/tomorrow's mean via local_reference_mean).
    let t1330_yesterday = local_clock_of_day(day_num - 1, 13 * 3600 + 30 * 60);
    let m1 = crate::vendor_prices::complete_window_mean(
        &spot_sorted,
        t1330_yesterday,
        m_tomorrow,
        slot_secs,
    )
    .or_else(|| {
        crate::vendor_prices::local_reference_mean(
            &combined,
            m_today,
            m_tomorrow,
            slot_secs,
            local_offset,
        )
    })
    .ok_or_else(|| PlannerError("Vendor: no prices available for reference mean".into()))?;
    let m2 = crate::vendor_prices::complete_window_mean(&spot_sorted, t_1330, m_day2, slot_secs)
        .or_else(|| {
            crate::vendor_prices::local_reference_mean(
                &combined,
                m_tomorrow,
                m_day2,
                slot_secs,
                local_offset,
            )
        })
        .unwrap_or(m1);

    let n_slots = ((m_day2 - m_today) / slot_secs).max(0) as usize;
    if n_slots < 24 {
        return Err(PlannerError("Vendor: unexpected horizon".into()));
    }
    let mut rels: Vec<(i64, f64)> = Vec::with_capacity(n_slots);
    let mut abs_prices: Vec<f64> = Vec::with_capacity(n_slots);
    let mut host_fallback_count = 0usize;
    for i in 0..n_slots {
        let ts = m_today + i as i64 * slot_secs;
        let Some((p, from_cache)) = price_for_ts(ts) else {
            return Err(PlannerError(format!("Vendor: missing price at slot {ts}")));
        };
        if !from_cache {
            host_fallback_count += 1;
        }
        let reference = if ts < t_1330 { m1 } else { m2 };
        let r = crate::vendor_prices::relative_percent(p, reference);
        rels.push((ts, r));
        abs_prices.push(p);
    }

    // Today+tomorrow relative block table: the stock system calls
    // `TimeBlockers.Update(AllValues(), C2, S1)` with indices starting at local
    // midnight today. Days shorter/longer than 96 slots are still handled by
    // the same slot-index offsets.
    let c1 = number_setting(input, SETTING_C1, STOCK_C1, -100.0, 100.0);
    let c2 = number_setting(input, SETTING_C2, STOCK_C2, -100.0, 100.0);
    let s1 = number_setting(input, SETTING_S1, STOCK_S1, -100.0, 100.0);
    let s2 = number_setting(input, SETTING_S2, STOCK_S2, -100.0, 100.0);
    let smart_setting =
        number_setting(input, SETTING_SMART_RESERVE, STOCK_SMART_DEFAULT, 5.0, 99.0);

    let mut tb = crate::allowance::TimeBlockers::default();
    let rel_values: Vec<f64> = rels.iter().map(|(_, r)| *r).collect();
    tb.update(&rel_values, c2, s1);

    let slice_per_hour = (3600 / slot_secs).max(1);
    let offset_now = crate::vendor_prices::time_unit_offset(
        ((input.now + local_offset(input.now)).rem_euclid(86_400)) / 3600,
        (((input.now + local_offset(input.now)).rem_euclid(86_400)) % 3600) / 60,
        slice_per_hour,
        slot_secs,
    ) as i32;

    let emergency = input.reserve_percent.clamp(5.0, 95.0);
    let smart = smart_setting.max(emergency + 1.0);
    // Peak shaving is disabled in the local baseline; stock GetPeakShavingC
    // then returns the reserve Emergency threshold (and UpdateReserveByMode
    // clamps Original.Emergency >= 10). Keep that effective lower bound.
    let peak_shaving_c = emergency.max(STOCK_PEAK_SHAVING_C);
    let floor = crate::optimizer::planner_floor_percent(
        input.reserve_percent,
        input.reserve_margin_percent,
    );
    let cap = input.max_soc_percent.clamp(floor, 100.0);
    let max_soc_threshold = cap;
    let tu_ns = slot_secs.saturating_mul(1_000_000_000);
    let one_way = input.round_trip_eff.clamp(0.5, 1.0).sqrt();
    let floor_wh = input.capacity_wh * floor / 100.0;
    let max_wh = input.capacity_wh * cap / 100.0;
    let mut stored = (input.capacity_wh * input.soc / 100.0).clamp(0.0, max_wh.max(floor_wh));

    let mut slots: Vec<PlanSlot> = Vec::new();
    for i in 0..n_slots {
        let start = m_today + i as i64 * slot_secs;
        let end_ts = start + slot_secs;
        if end_ts <= input.now {
            continue;
        }
        let rel = rels[i].1;
        let abs_price = abs_prices[i];
        // Stock State.Soc is an integer uint16 percentage; rounding here also
        // keeps band/threshold boundaries stable against f64 round-trip noise.
        let soc = (stored / input.capacity_wh * 100.0)
            .round()
            .clamp(0.0, 100.0);
        let offset_i = i as i32;
        let offset = if start <= input.now && input.now < end_ts {
            offset_now.max(0)
        } else {
            offset_i
        };
        let allow = compute_allowance(
            &tb,
            offset,
            soc,
            input.capacity_wh,
            max_soc_threshold,
            input.charge_limit_w.max(1.0),
            peak_shaving_c,
            tu_ns,
        );
        // Stock `ProvideLoadForecastNext24HoursItem` is actually the rotated
        // `PowerForecastData.DisChargePower` array, not house load. The local
        // runtime has no stock power forecast, so it is zero when absent; host
        // PV forecast is used for the solar item array.
        let soc_cond = soc_additional_condition(
            start,
            soc,
            input.capacity_wh,
            peak_shaving_c,
            &rels,
            &[],
            &input.pv,
            slot_secs,
            s1,
        );
        let surplus_cond =
            surplus_additional_condition(start, soc, input.capacity_wh, smart, &[], &input.pv);
        let rk = reserve_kind(soc, emergency, smart);
        let ev_block = input.ev_slots.contains(&start);
        let factors = crate::linrules::FactorInputs {
            buy_price: crate::linrules::BuyPriceFlags {
                is_negative: abs_price < 0.0,
                greater_than_s1: rel > s1,
                greater_than_s2: rel > s2,
                less_than_c1: rel < c1,
                less_than_c2: rel < c2,
                less_than_equal_s1: rel <= s1,
                less_than_equal_s2: rel <= s2,
            },
            mppt_efficiency: STOCK_MPPT_NO_PV,
            reserve_kind: rk,
            reserve_peak_shaving_kind: 0,
            should_peak_shaving_capacity_alert: false,
            m2pv_conditions: false,
            buy_addition_cond: allow,
            is_sell_back_to_grid_enabled: input.sell_from_battery,
            is_selling_protect_limited: false,
            is_third_party_pv: false,
            is_soc_additional_condition_satisfied: soc_cond,
            is_surplus_additional_condition_satisfied: surplus_cond,
            // Stock LInEvState only reports charging on HP5000 hardware
            // (GetAdvanceStatus == 2); host ev_slots remains a power guard.
            is_ev_charging: false,
            is_pv_dist_prefer_load: false,
            is_peak_shaving_enabled: false,
            is_peak_shaving_triggered: false,
            is_actual_soc_allow_charge: true,
            is_actual_soc_allow_discharge: true,
            has_additional_load: false,
            has_bsensor: true,
            support_3: true,
            pull: true,
            has_built_in_pv: false,
            neg_price_additional_supported: false,
            pv_supply_custom_supported: false,
        };
        let pt = crate::linrules::price_track_calc(&factors);
        let mode = pt.limp.mode;
        let force_idle = input.forced_idle.contains(&start);
        let mut intent = Intent::Idle;
        let mut power = 0.0_f64;
        if !force_idle {
            match mode {
                LIMP_MODE2_CHARGE if !ev_block && input.charge_limit_w > 0.0 => {
                    let room_wh = max_wh - stored;
                    if room_wh > 1.0 {
                        let raw = (room_wh / one_way / slot_h)
                            .min(input.charge_limit_w)
                            .min(charge_power_cap_w(soc));
                        if raw >= 1.0 {
                            intent = Intent::Charge;
                            power = raw;
                            stored = (stored + raw * slot_h * one_way).min(max_wh);
                        }
                    }
                }
                LIMP_MODE3_DISCHARGE if !ev_block && input.discharge_limit_w > 0.0 => {
                    let spare_wh = stored - floor_wh.max(0.0);
                    if spare_wh > 1.0 {
                        let load_w = load_at(input, start)
                            .filter(|w| w.is_finite() && *w > 1.0)
                            .or_else(|| {
                                if input.load_now_w.is_finite() && input.load_now_w > 1.0 {
                                    Some(input.load_now_w)
                                } else {
                                    None
                                }
                            });
                        let requested = match load_w {
                            Some(w) => w.min(input.discharge_limit_w),
                            // No local load measurement/forecast: use the
                            // calibrated discharge prior (live host follows
                            // measured house load for any negative Discharge).
                            None => STOCK_DISCHARGE_PRIOR_W.min(input.discharge_limit_w),
                        };
                        let raw = (spare_wh * one_way / slot_h).min(requested).max(0.0);
                        if raw >= 1.0 {
                            intent = Intent::Discharge;
                            power = -raw;
                            stored = (stored - raw * slot_h / one_way).max(floor_wh);
                        }
                    }
                }
                LIMP_MODE1 | LIMP_MODE4_HOLD | LIMP_MODE5_PEAK | LIMP_MODE2_CHARGE
                | LIMP_MODE3_DISCHARGE => {
                    intent = Intent::Idle;
                }
                _ => {
                    intent = Intent::Idle;
                }
            }
        }
        let estimated = input.estimated_from.is_some_and(|from| start >= from)
            || (start >= m_today && !spot_at_ts(&spot_sorted, start));
        slots.push(PlanSlot {
            start,
            price: price_at_host(input, start),
            pv_w: pv_at(input, start),
            intent,
            power_w: power,
            estimated,
            reserved_up_w: None,
            reserved_down_w: None,
            balancing_revenue_eur: 0.0,
        });
    }

    if slots.is_empty() {
        return Err(PlannerError("Vendor: no future slots in horizon".into()));
    }
    let current = slots
        .iter()
        .find(|s| s.start <= input.now && s.start + slot_secs > input.now)
        .or_else(|| slots.first())
        .ok_or_else(|| PlannerError("Vendor: empty plan".into()))?;
    let now_power_w = current.power_w.round() as i32;
    let now_intent = current.intent;
    let reason = format!(
        "Vendor: local stock on-battery price-tracking emulation, template C1/C2/C3/S1/S2={:.0}/{:.0}/{:.0}/{:.0}/{:.0}, peak-shaving floor {:.0}%, reserve smart/emergency={:.0}/{:.0}%, local spot cache on {} of {} slots, host prices on {}",
        c1,
        c2,
        STOCK_C3,
        s1,
        s2,
        STOCK_PEAK_SHAVING_C,
        smart,
        emergency,
        n_slots - host_fallback_count,
        n_slots,
        host_fallback_count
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const REF_MIDNIGHT: i64 = 1_798_498_800; // fixed reference instant for pure-function tests

    /// Local midnight (in the test process's timezone) of the local calendar
    /// day containing `REF_MIDNIGHT + 12 h` — timezone-independent lattice.
    fn test_local_midnight() -> i64 {
        local_midnight_of_day(local_day_number(REF_MIDNIGHT + 12 * 3600))
    }

    fn fixture_input(now: i64) -> api::PlannerInput {
        let m_today = test_local_midnight();
        // Continuous prices from yesterday 12:00 local through day+3 00:00
        // local (84 h), covering the 48 h plan window in any timezone.
        let spot: Vec<(i64, f64)> = (-48..336)
            .map(|i: i64| {
                let r = i.rem_euclid(96);
                let p = if r < 32 {
                    0.02
                } else if r < 64 {
                    0.08
                } else {
                    0.15
                };
                (m_today + i * 900, p)
            })
            .collect();
        api::PlannerInput {
            prices: spot.iter().map(|(s, p)| (*s, *p, *p)).collect(),
            pv: vec![],
            load: vec![],
            load_now_w: 0.0,
            soc: 50.0,
            capacity_wh: 15_000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 0.0,
            max_soc_percent: 100.0,
            charge_limit_w: 10_000.0,
            discharge_limit_w: 5_000.0,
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

    /// Cached spot is per-MWh (`eur_mwh`) while fixture `input.prices` is
    /// EUR/kWh; scale by 1000 to build a realistic local spot cache series.
    fn spot_mwh_of(inp: &api::PlannerInput) -> Vec<(i64, f64)> {
        inp.prices
            .iter()
            .map(|(s, imp, _)| (*s, *imp * 1000.0))
            .collect()
    }

    #[test]
    fn vendor_planner_has_no_vendor_brand_in_ui_strings_and_registers() {
        let p = VendorPlanner;
        assert_eq!(p.id(), "vendor");
        assert_eq!(p.label(), "Vendor");
        assert!(!p.description().to_lowercase().contains("emaldo"));
        let specs = p.settings();
        assert_eq!(specs.len(), 5);
        for s in &specs {
            assert_eq!(s.kind, SettingKind::Number);
            assert!(s.advanced);
            assert!(!s.label.to_lowercase().contains("emaldo"));
            assert!(!s.help.to_lowercase().contains("emaldo"));
            assert!(!s.key.to_lowercase().contains("emaldo"));
        }
        assert!(crate::planners::is_registered("vendor"));
        let reg = crate::planners::make_planner("vendor").unwrap();
        assert_eq!(reg.id(), "vendor");
    }

    #[test]
    fn vendor_plan_builds_and_validates() {
        let inp = fixture_input(test_local_midnight() + 12 * 3600);
        let spot = spot_mwh_of(&inp);
        let plan = build_vendor_plan(&inp, &spot).expect("plan builds");
        assert!(api::validate(&plan, &inp).is_ok());
        assert!(plan.slots.iter().any(|s| s.intent == Intent::Charge));
        assert!(plan.slots.iter().any(|s| s.intent == Intent::Discharge));
        assert!(!plan.reason.to_lowercase().contains("emaldo"));
        assert!(plan.reason.contains("local stock on-battery"));
    }

    #[test]
    fn vendor_plan_builds_when_now_is_not_aligned_to_quarter_seconds() {
        let base = test_local_midnight() + 12 * 3600;
        // Host prices only (empty local spot cache). Sub-second offsets into
        // the same slot must not change reference means or slot intents.
        let mut reference: Option<Vec<Intent>> = None;
        for offset in [0, 1, 437, 899] {
            let inp = fixture_input(base + offset);
            let plan = build_vendor_plan(&inp, &[]).expect("unaligned now must build plan");
            assert!(api::validate(&plan, &inp).is_ok());
            let intents: Vec<Intent> = plan.slots.iter().map(|s| s.intent).collect();
            if let Some(first) = &reference {
                assert_eq!(first, &intents, "offset {offset} changed slot intents");
            } else {
                reference = Some(intents);
            }
        }
    }

    #[test]
    fn stock_rule_reference_matches_expected_signs_and_limits() {
        let inp = fixture_input(test_local_midnight() + 6 * 3600);
        let spot = spot_mwh_of(&inp);
        let plan = build_vendor_plan(&inp, &spot).expect("plan builds");
        for s in &plan.slots {
            assert!(s.power_w <= inp.charge_limit_w + 1.0);
            assert!(-s.power_w <= inp.discharge_limit_w + 1.0);
            match s.intent {
                Intent::Charge => assert!(s.power_w > 0.0),
                Intent::Discharge => assert!(s.power_w < 0.0),
                _ => assert_eq!(s.power_w, 0.0),
            }
        }
    }

    #[test]
    fn reserve_kind_uses_snapshot_filtered_low_battery_thresholds() {
        assert_eq!(reserve_kind(0.0, 5.0, 76.0), 0x800);
        assert_eq!(reserve_kind(2.0, 5.0, 76.0), 0x001);
        assert_eq!(reserve_kind(3.0, 5.0, 76.0), 0x002);
        assert_eq!(reserve_kind(7.0, 5.0, 76.0), 0x002);
        assert_eq!(reserve_kind(8.0, 5.0, 76.0), 0x008);
        assert_eq!(reserve_kind(76.0, 5.0, 76.0), 0x008);
        assert_eq!(reserve_kind(77.0, 5.0, 76.0), 0x010);
        assert_eq!(reserve_kind(98.0, 5.0, 76.0), 0x020);
    }

    #[test]
    fn subcondition_helpers_match_verified_stock_semantics() {
        let load = [100i64; 24];
        let solar = [0i64; 24];
        assert_eq!(net_energy_surplus(&load, &solar), 0);
        assert_eq!(net_energy_deficit(&load, &solar), 2400);
        assert_eq!(dischargeable_surplus_wh(70.0, 30.0, 15_000.0), 6000);
        assert_eq!(dischargeable_surplus_wh(20.0, 30.0, 15_000.0), 0);
        assert_eq!(full_charge_energy_wh(100, 50, 15_000), 7500);
        assert_eq!(ceil_time(900, 900), 900);
        assert_eq!(ceil_time(901, 900), 1800);
        let rel_t = vec![
            (REF_MIDNIGHT, 0.0),
            (REF_MIDNIGHT + 900, 0.0),
            (REF_MIDNIGHT + 2 * 3600, 10.0),
            (REF_MIDNIGHT + 3 * 3600, 10.0),
            (REF_MIDNIGHT + 4 * 3600, 0.0),
        ];
        assert_eq!(
            first_peak_window(&rel_t, REF_MIDNIGHT, 900, STOCK_S1),
            Some((REF_MIDNIGHT + 2 * 3600, REF_MIDNIGHT + 4 * 3600))
        );
        // No future peak -> false.
        let rels_low = vec![(0, 0.0), (900, 0.0), (1800, 0.0)];
        assert_eq!(first_peak_window(&rels_low, 0, 900, STOCK_S1), None);
        assert!(!surplus_additional_condition(
            0,
            80.0,
            15_000.0,
            30.0,
            &[],
            &[]
        ));
        assert!(soc_additional_condition(
            REF_MIDNIGHT,
            50.0,
            15_000.0,
            10.0,
            &rel_t,
            &[],
            &[],
            900,
            STOCK_S1
        ));
        // Higher S1 above the 10.0 peak values leaves no peak window.
        assert!(!soc_additional_condition(
            REF_MIDNIGHT,
            50.0,
            15_000.0,
            10.0,
            &rel_t,
            &[],
            &[],
            900,
            20.0
        ));
    }

    #[test]
    fn negative_spot_prices_are_used_not_filtered_to_host() {
        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        let base_inp = fixture_input(now);
        let mut spot = spot_mwh_of(&base_inp);
        let neg_ts: Vec<i64> = (0..4).map(|k| now + k * 900).collect();
        let neg_vals = [-40.0, -80.0, -20.0, -60.0];
        for (ts, v) in neg_ts.iter().zip(neg_vals) {
            let e = spot.iter_mut().find(|(s, _)| s == ts).unwrap();
            e.1 = v;
        }

        let mut inp_a = base_inp.clone();
        let mut inp_b = base_inp.clone();
        for (s, imp, _) in &mut inp_a.prices {
            if neg_ts.contains(s) {
                *imp = 0.5;
            }
        }
        for (s, imp, _) in &mut inp_b.prices {
            if neg_ts.contains(s) {
                *imp = 50.0;
            }
        }
        let pa = build_vendor_plan(&inp_a, &spot).expect("negative spot plan builds");
        let pb = build_vendor_plan(&inp_b, &spot).expect("negative spot plan builds");
        // Host import prices at negative-spot slots must not influence decisions.
        let ia: Vec<(Intent, i64)> = pa
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        let ib: Vec<(Intent, i64)> = pb
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        assert_eq!(ia, ib);
        assert_eq!(pa.now_intent, pb.now_intent);
        assert_eq!(pa.now_power_w, pb.now_power_w);
        // Negative published spot slots count as local spot cache (not estimated/missing).
        for s in &pa.slots {
            if neg_ts.contains(&s.start) {
                assert!(!s.estimated, "negative spot slot wrongly marked estimated");
            }
        }
        assert!(pa.reason.contains("host prices on 0"), "{}", pa.reason);
    }

    #[test]
    fn host_fallback_uses_mwh_scale_matching_spot() {
        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        // Exact binary-fraction prices so EUR/kWh * 1000 round-trips exactly.
        let mut spot = spot_mwh_of(&fixture_input(now));
        for (i, (_, p)) in spot.iter_mut().enumerate() {
            *p = match i % 4 {
                0 => 31.25,
                1 => 62.5,
                2 => 125.0,
                _ => 250.0,
            };
        }
        let inp_full = fixture_input(now);
        // Omit six consecutive quarters around 14:00 local from spot cache
        // (span > 1 h so find_price does not bridge from neighbors) and
        // provide their exact EUR/kWh equivalents in host prices.
        let omit_ts: Vec<i64> = (0..6).map(|k| m_today + 14 * 3600 + k * 900).collect();
        let mut spot_gap = spot.clone();
        spot_gap.retain(|(s, _)| !omit_ts.contains(s));
        let mut inp_gap = inp_full.clone();
        for (s, imp, _) in &mut inp_gap.prices {
            if omit_ts.contains(s) {
                let p_mwh = spot.iter().find(|(x, _)| x == s).unwrap().1;
                *imp = p_mwh / 1000.0;
            }
        }
        let p_full = build_vendor_plan(&inp_full, &spot).expect("full plan");
        let p_gap = build_vendor_plan(&inp_gap, &spot_gap).expect("gap plan");
        assert!(
            p_gap.reason.contains("host prices on 6"),
            "{}",
            p_gap.reason
        );
        let ia: Vec<(Intent, i64)> = p_full
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        let ib: Vec<(Intent, i64)> = p_gap
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        assert_eq!(
            ia, ib,
            "unit-scaled host fallback should reproduce omitted spot slots"
        );
    }

    #[test]
    fn pure_spot_reference_mean_ignores_host_prices_on_covered_slots() {
        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        let inp_a = fixture_input(now);
        let spot = spot_mwh_of(&inp_a);
        let mut inp_b = inp_a.clone();
        // Distort host prices on past and near-future slots; every such slot is
        // covered by local spot cache so neither p nor M1 may consult host.
        for (s, imp, _) in &mut inp_b.prices {
            if *s < m_today + 13 * 3600 + 1800 {
                *imp = 500.0 + (*s as f64 % 97.0);
            }
        }
        let pa = build_vendor_plan(&inp_a, &spot).expect("plan a");
        let pb = build_vendor_plan(&inp_b, &spot).expect("plan b");
        let ia: Vec<(Intent, i64)> = pa
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        let ib: Vec<(Intent, i64)> = pb
            .slots
            .iter()
            .map(|s| (s.intent, s.power_w as i64))
            .collect();
        assert_eq!(ia, ib);
    }

    #[test]
    fn vendor_settings_control_thresholds_and_smart_reserve() {
        let specs = VendorPlanner.settings();
        let defaults = api::resolve_settings(&specs, None);
        let mut stored = BTreeMap::new();
        stored.insert("c2".into(), SettingValue::Number(-250.0));
        stored.insert("c1".into(), SettingValue::Text("bad".into()));
        stored.insert("smart_reserve".into(), SettingValue::Number(150.0));
        let clamped = api::resolve_settings(&specs, Some(&stored));
        assert_eq!(clamped.get("c2"), Some(&SettingValue::Number(-100.0)));
        assert_eq!(clamped.get("c1"), Some(&SettingValue::Number(0.0)));
        assert_eq!(
            clamped.get("smart_reserve"),
            Some(&SettingValue::Number(99.0))
        );

        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        // Rich non-step price curve so relative values populate several bands.
        let mut spot: Vec<(i64, f64)> = Vec::new();
        let mut triples = Vec::new();
        for i in -48i64..336 {
            let t = m_today + i * 900;
            let x = i as f64 * 0.13;
            let p = (60.0 + 35.0 * x.sin() + 18.0 * (2.3 * x).cos()).max(5.0);
            spot.push((t, p));
            triples.push((t, p / 1000.0, p / 1000.0));
        }
        let mut inp_def = fixture_input(now);
        inp_def.prices = triples;
        inp_def.settings = defaults;

        let mut narrow = BTreeMap::new();
        narrow.insert("c1".into(), SettingValue::Number(-18.0));
        narrow.insert("c2".into(), SettingValue::Number(-18.0));
        narrow.insert("s1".into(), SettingValue::Number(-16.0));
        narrow.insert("s2".into(), SettingValue::Number(-16.0));
        narrow.insert("smart_reserve".into(), SettingValue::Number(27.0));
        let mut inp_narrow = inp_def.clone();
        inp_narrow.settings = api::resolve_settings(&specs, Some(&narrow));

        let p_def = build_vendor_plan(&inp_def, &spot).expect("default template plan");
        let p_narrow = build_vendor_plan(&inp_narrow, &spot).expect("narrow template plan");
        assert!(p_def.reason.contains("C1/C2/C3/S1/S2=0/0/0/5/5"));
        assert!(p_narrow.reason.contains("C1/C2/C3/S1/S2=-18/-18/0/-16/-16"));
        assert!(p_narrow.reason.contains("reserve smart/emergency=27/10%"));
        let ia: Vec<Intent> = p_def.slots.iter().map(|s| s.intent).collect();
        let ib: Vec<Intent> = p_narrow.slots.iter().map(|s| s.intent).collect();
        assert_ne!(
            ia, ib,
            "changing C1..S2 settings should change slot intents"
        );

        // Smart reserve alone is reflected in reserve parameters.
        let mut sr_only = BTreeMap::new();
        sr_only.insert("smart_reserve".into(), SettingValue::Number(30.0));
        let mut inp_sr = inp_def.clone();
        inp_sr.settings = api::resolve_settings(&specs, Some(&sr_only));
        let p_sr = build_vendor_plan(&inp_sr, &spot).expect("smart reserve plan");
        assert!(p_sr.reason.contains("reserve smart/emergency=30/10%"));
        assert!(api::validate(&p_sr, &inp_sr).is_ok());
    }

    #[test]
    fn stock_power_band_caps_and_discharge_prior() {
        assert_eq!(charge_power_cap_w(0.0), 1500.0);
        assert_eq!(charge_power_cap_w(7.0), 1500.0);
        assert_eq!(charge_power_cap_w(8.0), 8500.0);
        assert_eq!(charge_power_cap_w(76.0), 8500.0);
        assert_eq!(charge_power_cap_w(77.0), 6000.0);
        assert_eq!(charge_power_cap_w(98.0), 6000.0);
        assert_eq!(charge_power_cap_w(99.0), 1300.0);
        assert_eq!(STOCK_DISCHARGE_PRIOR_W, 1500.0);
    }

    #[test]
    fn scheduled_hysteresis_core_tracks_target_band() {
        let mut h = crate::vendor_hysteresis::HysteresisCtrl::new();
        // Positive target: charge while below target band, hold at/above.
        assert_eq!(scheduled_limp(80, 50, &mut h).mode, LIMP_MODE2_CHARGE);
        assert_eq!(scheduled_limp(80, 90, &mut h).mode, LIMP_MODE4_HOLD);
        // Negative target -R: discharge while above R+margin band, hold below.
        let mut h2 = crate::vendor_hysteresis::HysteresisCtrl::new();
        assert_eq!(scheduled_limp(-15, 80, &mut h2).mode, LIMP_MODE3_DISCHARGE);
        assert_eq!(scheduled_limp(-15, 10, &mut h2).mode, LIMP_MODE4_HOLD);
        // Zero target always holds.
        assert_eq!(scheduled_limp(0, 90, &mut h2).mode, LIMP_MODE4_HOLD);
    }
}
