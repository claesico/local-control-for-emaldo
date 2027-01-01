// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// "Vendor" planner — local translation of the stock on-battery local
// price-tracking planner (`linpricetrack` / `linrules` + `buyadditioncond` +
// segment reserve classification + block dispatch), using only local runtime
// inputs (local spot cache with host-price fallback, clock, SoC, battery
// limits, and host load/PV forecasts). It never contacts vendor servers and
// never reads vendor tokens or cloud plans. By default (`threshold_source` =
// `cached_template`) it reads C1..S2 from the local on-disk server template
// cache file (written by lce's optional vendor_cloud fetch) and falls back to
// the c1..s2 number settings when no readable cache exists. `local_econ`
// computes C1..S2 locally from M2-window price ratios, round-trip efficiency
// and battery wear cost.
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
const SETTING_RESERVE_HYSTERESIS: &str = "reserve_hysteresis";
const SETTING_HAS_ADDITIONAL_LOAD: &str = "has_additional_load";
const SETTING_HAS_BUILT_IN_PV: &str = "has_built_in_pv";
const SETTING_LOCAL_POWER_FORECAST: &str = "local_power_forecast";
const SETTING_THRESHOLD_SOURCE: &str = "threshold_source";
const SETTING_TEMPLATE_KIND: &str = "template_kind";
const SETTING_DEBUG_LOGGING: &str = "debug_logging";

const THRESHOLD_SOURCE_CACHED: &str = "cached_template";
const THRESHOLD_SOURCE_ECON: &str = "local_econ";
const THRESHOLD_SOURCE_SETTINGS: &str = "settings";
const TEMPLATE_KIND_MAIN: &str = "main";
const TEMPLATE_KIND_NON_PV: &str = "non_pv";

// Charge-reference quantile for `local_econ` C1..S2 (20th percentile of M2-window
// price ratios). Fixed constant: in offline backtests q0.20 was the best-performing
// economic variant on both SE4 bill savings and FI stability, and keeping it fixed
// avoids extra tuning knobs. Users tune round-trip losses via `round_trip_eff` and
// wear via the existing battery wear cost setting (`wear_eur_per_kwh`).
const ECON_CHARGE_QUANTILE: f64 = 0.20;

static EVENT_LOG: std::sync::OnceLock<std::sync::Arc<crate::eventlog::EventLog>> =
    std::sync::OnceLock::new();

/// Register the process event log so `debug_logging` can write debug entries
/// from inside planner runs (which receive no `Telem` handle). Optional: when
/// not registered (e.g. sidecar builds) debug lines still go to stderr.
pub(crate) fn set_event_log(log: std::sync::Arc<crate::eventlog::EventLog>) {
    let _ = EVENT_LOG.set(log);
}

/// Directory where `vendor_cloud` writes `vendor_cloud_price_template.json`
/// (`Store::dir()`, config-file parent). Registered from `main` with
/// `store.dir()`: in driver role `prices::local_cache_dir()` points to
/// `<config>/state` (spot cache files), whereas `vendor_cloud` writes to
/// `store.dir()` — so template lookup must not rely on spot cache dir alone.
static TEMPLATE_CACHE_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub(crate) fn set_template_cache_dir(dir: std::path::PathBuf) {
    let _ = TEMPLATE_CACHE_DIR.set(dir);
}

// Stock iotVer != 1 `iostate.CalcOriginalSoc` (`0x55fca0`): input uint8 clamped
// to <=100, then `athena.UnDecorateSOC` (`0x55c980`) with negative results
// clamped to 0. Extracted by executing ELF `CalcOriginalSoc` in Unicorn for all
// inputs 0..=105 (values identical for every input >=100).
const CALC_ORIGINAL_SOC_V2: [u8; 101] = [
    6, 6, 6, 6, 7, 8, 9, 10, 11, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 42, 43, 44, 45, 46, 47, 48,
    49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71,
    72, 73, 74, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 89, 90, 91, 92, 93,
    94, 95, 96, 97,
];

fn calc_original_soc(raw: i32) -> i8 {
    CALC_ORIGINAL_SOC_V2[raw.clamp(0, 100) as usize] as i8
}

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

// Stock `power_forecast` DiscountCoefficient observed at 0.85 in persisted DB
// snapshots (FI Dec 10 and SE4 Dec 5 `power_forecast` values). Stock
// `PowerForecastData.DisChargePower` holds the 7-day hourly house-load mean.
const STOCK_POWER_FORECAST_DISCOUNT: f64 = 0.85;

// Stock `PolicyOption` flags from `product.Features.BuiltInPv()` (`0x54d5b0`)
// and `linfactors` `Powers.Dual < 0`. `BuiltInPv()` returns false only for
// model strings `"PS1-BAK10-HS10"` and `"VB1-BAK5-HS10"` (true for PC1/PC3 and
// other Power Core models), and `M3P3` (`linpricetrack` load-following
// discharge) requires `has_bsensor && has_additional_load` in `rule3_match`.
const STOCK_HAS_BUILT_IN_PV_DEFAULT: bool = true;
const STOCK_HAS_ADDITIONAL_LOAD_DEFAULT: bool = true;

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
// forecast. `Vendor` marks all `Discharge` slots with `sell_w = Some(0.0)` so
// the live host follows measured house load (stock M3P3 is
// `fullEffortLoadWithoutSell`, which never exports battery power to the grid
// even when host `sell_from_battery` is on); this prior only affects offline
// power replay / plan display when load is unavailable.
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
        "Emulates the stock on-battery AI price-tracking behavior (rule scoring, ranked charge/discharge allowances, stock M3 policy dispatch and 7-day load power forecast) for units running in AI mode without phone-app schedule blocks, using only local spot prices, clock, battery state and host load/PV forecasts. This is a local approximation of firmware behavior, not an official vendor plan."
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
                help: "Smart reserve level in SoC percent. With default stateless reserve mode this is the SoC boundary directly (default 76). With 'Stock hysteresis reserve buffers' enabled it is the raw user smart reserve threshold (srt, as set in the app) and is converted by stock calcOriginalSoc (e.g. 25 -> Original.Smart 27, 76 -> 74).".into(),
                kind: SettingKind::Number,
                default: SettingValue::Number(STOCK_SMART_DEFAULT),
                unit: "%".into(),
                min: Some(5.0),
                max: Some(99.0),
                step: Some(1.0),
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_RESERVE_HYSTERESIS.into(),
                label: "Stock hysteresis reserve buffers".into(),
                help: "Off by default (keeps simple stateless SoC reserve tiers). On uses stock's exact SegmentBuffer hysteresis comparer (initReserveBuffers + FindCurrentBuffer) on Original reserve thresholds derived by stock UpdateReserveByMode rules: Original.Smart = min(calcOriginalSoc(smart_reserve), Plenty 98), Original.Emergency = max(calcOriginalSoc(driver reserve floor as ert), 10), LowBatteryWarn/Prot 10/5, Fully 100. Also uses Original.Emergency as GetPeakShavingC (peak shaving off) and Original.Smart in surplus conditions. For SE4 srt/ert=25/10 set smart_reserve=25 and driver reserve floor=10% to get Original Smart/Emergency 27/12.".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(false),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_HAS_ADDITIONAL_LOAD.into(),
                label: "Has additional load (M3P3 load discharge)".into(),
                help: "On by default (stock linpricetrack load-following discharge). Stock linfactors sets HasAdditionalLoad from Powers.Dual < 0 on a BSensor unit, and Rule3 / ensureM3P3 only emit M3P3 (policy=2) when has_bsensor and has_additional_load hold. Stock's M3P3 handler (fullEffortLoadWithoutSell) discharges to follow house load; M3P1/M3P2 handlers only cover backup-port ensureLoadPower and output 0 W battery when backup load is 0. With this on and 'Built-in PV capability' on, only allowance-passing Rule3 discharge slots discharge (matching stock's Allowance rationing).".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(STOCK_HAS_ADDITIONAL_LOAD_DEFAULT),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_HAS_BUILT_IN_PV.into(),
                label: "Built-in PV capability (stock model feature)".into(),
                help: "On by default, matching stock product.Features.BuiltInPv() (`0x54d5b0`) which returns false only for model strings PS1-BAK10-HS10 and VB1-BAK5-HS10 (true for PC1/PC3 Power Core models, independent of whether PV panels are currently active). Controls policy.ensureM3P3: when off (and additional load on), ensureM3P3 also upgrades fallback M3 to M3P3 discharge; when on, fallback M3 stays M3P2/M3P1 which holds the battery when backup load is 0.".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(STOCK_HAS_BUILT_IN_PV_DEFAULT),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_LOCAL_POWER_FORECAST.into(),
                label: "Local 7-day load power forecast budget".into(),
                help: "On by default. Stock PowerForecastData.DisChargePower is the mean house load per local hour of day over the previous 7 complete local days (verified against external meter history within ~13 W mean abs error) with DiscountCoefficient 0.85. Computes the same mean locally from PlannerInput.history (host's local recorded history) for Allowance discharge budgets. Requires samples on all 7 prior local days in every hour; falls back to stock's exact 100 W allowance fallback until enough history exists (or when switched off).".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(true),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: true,
            },
            SettingSpec {
                key: SETTING_THRESHOLD_SOURCE.into(),
                label: "Threshold source (C1..S2)".into(),
                help: "Choose where C1/C2/S1/S2 come from. 'Published by vendor' (default) reads the local on-disk cached server template vendor_cloud_price_template.json (written by lce's optional device-token vendor-cloud fetch) and falls back to the manual c1..s2 numbers below if no readable cache exists. 'Calculated locally' computes C1=C2 and S1=S2 each run from the M2-window price ratios (20th-percentile charge reference, round-trip break-even plus battery wear), using the host's existing 'Round-trip efficiency' and 'Battery wear cost' (EUR/kWh) optimizer settings — modify battery wear cost to shift discharge thresholds. 'Manual C1..S2 settings' always uses the numbers below. This planner itself never uses network or tokens.".into(),
                kind: SettingKind::Choice,
                default: SettingValue::Text(THRESHOLD_SOURCE_CACHED.into()),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: vec![
                    api::SettingOption {
                        value: THRESHOLD_SOURCE_CACHED.into(),
                        label: "Published by vendor (cached server template)".into(),
                    },
                    api::SettingOption {
                        value: THRESHOLD_SOURCE_ECON.into(),
                        label: "Calculated locally (break-even + wear)".into(),
                    },
                    api::SettingOption {
                        value: THRESHOLD_SOURCE_SETTINGS.into(),
                        label: "Manual C1..S2 settings".into(),
                    },
                ],
                advanced: true,
            },
            SettingSpec {
                key: SETTING_TEMPLATE_KIND.into(),
                label: "Server template variant".into(),
                help: "Used when threshold source is 'Published by vendor'. Stock ImportPricesTemplate imports the main PricesTemplate (TemplateType Default) when mppt.IsActive() is true and the Non-PV sub-template when false. 'Default (main template)' uses top-level c1/c2/s1/s2. 'Non-PV (sub-template)' uses the sub_template entry with type 'Non-PV' (falls back to main if none or incomplete).".into(),
                kind: SettingKind::Choice,
                default: SettingValue::Text(TEMPLATE_KIND_MAIN.into()),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: vec![
                    api::SettingOption {
                        value: TEMPLATE_KIND_MAIN.into(),
                        label: "Default (main template)".into(),
                    },
                    api::SettingOption {
                        value: TEMPLATE_KIND_NON_PV.into(),
                        label: "Non-PV (sub-template)".into(),
                    },
                ],
                advanced: true,
            },
            SettingSpec {
                key: SETTING_DEBUG_LOGGING.into(),
                label: "Debug logging of planner thresholds and inputs".into(),
                help: "Off by default. On emits one debug-level event-log line (category 'vendor') and one stderr line per planner run with the C1/C2/S1/S2 values used and their source (cached template variant and age in seconds, or manual settings), M1/M2 reference means and split clock time, reserve values, load-forecast hours, SoC and current intent. Never includes credentials.".into(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(false),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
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

fn bool_setting(input: &api::PlannerInput, key: &str, default: bool) -> bool {
    match input.settings.get(key) {
        Some(SettingValue::Bool(b)) => *b,
        _ => default,
    }
}

/// Local economic C1..S2 calculation for `threshold_source = "local_econ"`.
///
/// `prices` are the horizon slot prices over the M2 window and `m2` their mean in
/// the same (per-MWh) scale, so ratios `p/m2` are unit-free and `m2` must be
/// positive. `eta_rt` is round-trip efficiency (0.3..=1.0) and `wear_eur_kwh` is
/// battery wear cost in currency/kWh (currency assumed EUR, matching default
/// `prices.currency`). Charge reference ratio is the `ECON_CHARGE_QUANTILE`
/// quantile; discharge ratio is the break-even ratio `r_c/eta_rt + wear/m2`.
/// Returns rounded `[C1, C2, S1, S2]` with `C1 == C2` and `S1 == S2` (matching the
/// integer server-template convention and the offline backtest formula).
fn local_econ_thresholds(
    prices: &[f64],
    m2: f64,
    eta_rt: f64,
    wear_eur_kwh: f64,
) -> Option<[f64; 4]> {
    if prices.len() < 10 || !m2.is_finite() || m2 <= 0.0 || !eta_rt.is_finite() {
        return None;
    }
    let mut ratios: Vec<f64> = prices
        .iter()
        .filter(|p| p.is_finite())
        .map(|p| *p / m2)
        .collect();
    if ratios.len() < 10 {
        return None;
    }
    ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = ratios.len();
    let pos = (n - 1) as f64 * ECON_CHARGE_QUANTILE;
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(n - 1);
    let r_c = ratios[lo] + (ratios[hi] - ratios[lo]) * (pos - lo as f64);
    let eta = eta_rt.clamp(0.3, 1.0);
    let wear_kwh = if wear_eur_kwh.is_finite() {
        wear_eur_kwh.max(0.0)
    } else {
        0.0
    };
    // Convert EUR/kWh wear to per-MWh to match `m2` per-MWh scale.
    let wear_mwh = wear_kwh * 1000.0;
    let r_s = r_c / eta + wear_mwh / m2;
    let c = (100.0 * (r_c - 1.0).tanh()).round().clamp(-95.0, 95.0);
    let s = (100.0 * (r_s - 1.0).tanh()).round().clamp(-95.0, 95.0);
    Some([c, c, s, s])
}

/// Shared cached server template `(c2, s1)` in relative-score percent units plus
/// source label, for other local planners (e.g. `Phone`) following published
/// template values. Reads only the local on-disk cache file.
pub(crate) fn cached_template_c2_s1(template_kind: &str, now: i64) -> Option<(f64, f64, String)> {
    load_cached_template_thresholds(template_kind, now).map(|rt| (rt.c2, rt.s1, rt.source))
}

/// Shared `local_econ` `(C2, S1)` in relative-score percent units (rounded
/// integers), computed from M2-window slot prices and reference mean `m2` in
/// matching scale. Used by both `Vendor` and `Phone` so one formula is shared.
pub(crate) fn local_econ_c2_s1(
    prices: &[f64],
    m2: f64,
    eta_rt: f64,
    wear_eur_kwh: f64,
) -> Option<(f64, f64)> {
    local_econ_thresholds(prices, m2, eta_rt, wear_eur_kwh).map(|t| (t[1], t[2]))
}

fn text_setting(input: &api::PlannerInput, key: &str, default: &str) -> String {
    match input.settings.get(key) {
        Some(SettingValue::Text(t)) => t.clone(),
        _ => default.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedThresholds {
    c1: f64,
    c2: f64,
    s1: f64,
    s2: f64,
    source: String,
}

fn tpl_four_thresholds(t: &serde_json::Value) -> Option<(f64, f64, f64, f64)> {
    let g = |k: &str| {
        t.get(k)
            .and_then(|v| v.as_f64())
            .filter(|x| x.is_finite())
            .map(|x| x.clamp(-100.0, 100.0))
    };
    Some((g("c1")?, g("c2")?, g("s1")?, g("s2")?))
}

/// Pure extraction from a persisted `vendor_cloud_price_template.json` file
/// (`{"fetched_at": unix, "template": {...}}`, or a bare template object).
/// Source strings deliberately avoid vendor brand words (`plan.reason` and
/// setting strings are brand-neutral). Returns `None` when no complete
/// `c1, c2, s1, s2` tuple is present so callers fall back to settings.
fn thresholds_from_cached_doc(
    doc: &serde_json::Value,
    template_kind: &str,
    now: i64,
) -> Option<ResolvedThresholds> {
    let age = match doc.get("fetched_at").and_then(|v| v.as_u64()) {
        Some(ts) => format!(", age {}s", (now - ts as i64).max(0)),
        None => ", age unknown".to_string(),
    };
    let tpl = doc.get("template").unwrap_or(doc);
    if template_kind == TEMPLATE_KIND_NON_PV {
        if let Some(arr) = tpl.get("sub_template").and_then(|v| v.as_array()) {
            for s in arr {
                if s.get("type").and_then(|v| v.as_str()) == Some("Non-PV") {
                    if let Some((c1, c2, s1, s2)) = tpl_four_thresholds(s) {
                        return Some(ResolvedThresholds {
                            c1,
                            c2,
                            s1,
                            s2,
                            source: format!("server cache Non-PV{age}"),
                        });
                    }
                }
            }
        }
        if let Some((c1, c2, s1, s2)) = tpl_four_thresholds(tpl) {
            return Some(ResolvedThresholds {
                c1,
                c2,
                s1,
                s2,
                source: format!("server cache main (Non-PV unavailable){age}"),
            });
        }
        return None;
    }
    tpl_four_thresholds(tpl).map(|(c1, c2, s1, s2)| ResolvedThresholds {
        c1,
        c2,
        s1,
        s2,
        source: format!("server cache main{age}"),
    })
}

fn pick_template_cache_dir(
    registered: Option<std::path::PathBuf>,
    spot_cache_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    registered.or(spot_cache_dir)
}

fn production_template_cache_dir() -> Option<std::path::PathBuf> {
    pick_template_cache_dir(
        TEMPLATE_CACHE_DIR.get().cloned(),
        crate::prices::local_cache_dir(),
    )
}

/// Read only the local on-disk cache file (never network, never tokens).
#[cfg(not(test))]
fn load_cached_template_thresholds(template_kind: &str, now: i64) -> Option<ResolvedThresholds> {
    let dir = production_template_cache_dir()?;
    thresholds_from_cache_dir(&dir, template_kind, now)
}

#[cfg(test)]
thread_local! {
    static TEST_TEMPLATE_CACHE_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_template_cache_dir(dir: Option<std::path::PathBuf>) {
    TEST_TEMPLATE_CACHE_DIR.with(|c| *c.borrow_mut() = dir);
}

#[cfg(test)]
fn load_cached_template_thresholds(template_kind: &str, now: i64) -> Option<ResolvedThresholds> {
    let dir = TEST_TEMPLATE_CACHE_DIR
        .with(|c| c.borrow().clone())
        .or_else(production_template_cache_dir)?;
    thresholds_from_cache_dir(&dir, template_kind, now)
}

fn thresholds_from_cache_dir(
    dir: &std::path::Path,
    template_kind: &str,
    now: i64,
) -> Option<ResolvedThresholds> {
    let path = dir.join(crate::vendor_cloud::mqtt_watch::PRICE_TEMPLATE_FILE);
    let txt = std::fs::read_to_string(path).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&txt).ok()?;
    thresholds_from_cached_doc(&doc, template_kind, now)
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

/// One `SegmentBuffer` band (`kind` uint16 value; `0` models the initial nil
/// `Kind` interface in a zeroed `currentBuffer`; `upper`/`lower` int8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SegmentBand {
    kind: u16,
    upper: i8,
    lower: i8,
}

/// Exact stock normal-reserve `segmentBufferComparer` (`initReserveBuffers`
/// `0x7d0220`, `FindCurrentBuffer` `0x7bbfd8`) plus `ReserveKind` cache semantics
/// (`0x7d2410`) for the non-balancing path. State advances per SoC update from a
/// cold-start comparer (`cur` zeroed, `cached_rk = 0x800`). Verified 8,472/8,472
/// exact in checked-in unit tests against real 2.36.8 ELF `ReserveKind` calls
/// (23,100/23,100 ELF calls matched across all checked-in and offline sweeps).
#[derive(Clone, Copy)]
struct SegmentBufferReserve {
    asc: [SegmentBand; 6],
    desc: [SegmentBand; 6],
    cur: SegmentBand,
    cached_rk: u16,
}

impl SegmentBufferReserve {
    /// `orig` is the 7-byte `Original` detail `[F, P, Sm, E, Note, LW, LP]`
    /// (`initReserveBuffers` offsets `+0x73..+0x79`; `Note` is unused in bands).
    fn from_original_detail(orig: [i8; 7]) -> Self {
        let (f, p, sm, e, lw, lp) = (orig[0], orig[1], orig[2], orig[3], orig[5], orig[6]);
        // int8 wrapping arithmetic exactly as ARM int8 add/sub in stock.
        let asc = [
            SegmentBand {
                kind: 0x001,
                upper: lp.wrapping_add(2),
                lower: 0,
            },
            SegmentBand {
                kind: 0x002,
                upper: lw.wrapping_add(3),
                lower: lp,
            },
            SegmentBand {
                kind: 0x004,
                upper: e.wrapping_add(3),
                lower: lw,
            },
            SegmentBand {
                kind: 0x008,
                upper: sm,
                lower: e,
            },
            SegmentBand {
                kind: 0x010,
                upper: p,
                lower: sm.wrapping_sub(3),
            },
            SegmentBand {
                kind: 0x020,
                upper: f,
                lower: p.wrapping_sub(6),
            },
        ];
        let desc = [asc[5], asc[4], asc[3], asc[2], asc[1], asc[0]];
        Self {
            asc,
            desc,
            cur: SegmentBand::default(),
            cached_rk: 0x800,
        }
    }

    /// `UpdateReserveByMode` `Original` derivation for iotVer=2:
    /// `Sm = min(calcOriginalSoc(rawSmart), Plenty)`, `E = max(calcOriginalSoc(rawE), 10)`,
    /// `F = 100` (`NewSegments` `Original.Fully`), `P = Template.Plenty`, `LW = 10`, `LP = 5`.
    fn from_raw_reserve(raw_smart: i32, raw_emergency: i32, plenty: i8) -> Self {
        let sm = (calc_original_soc(raw_smart) as i32).min(plenty as i32) as i8;
        let e = calc_original_soc(raw_emergency).max(10);
        Self::from_original_detail([100, plenty, sm, e, 15, 10, 5])
    }

    fn set_cur(&mut self, b: SegmentBand) {
        self.cur = b;
        if b.kind != 0 {
            self.cached_rk = b.kind;
        }
    }

    fn update(&mut self, soc: i32) -> u16 {
        // `FindCurrentBuffer(a uint8)` compares zero-extended uint8 SoC against
        // int8 `upper`/`lower`. Early-return when inside `[curLo, curUp]` keeps
        // both `cur` and `cached_rk` unchanged.
        let cur_up = self.cur.upper as i32;
        let cur_lo = self.cur.lower as i32;
        if soc > cur_up {
            let mut cand = self.desc[0];
            for elem in self.desc.iter().copied() {
                if soc <= elem.upper as i32 {
                    cand = elem;
                    continue;
                }
                self.set_cur(cand);
                return self.cached_rk;
            }
            self.set_cur(self.desc[5]);
            if soc >= cur_lo {
                return self.cached_rk;
            }
        } else if soc >= cur_lo {
            return self.cached_rk;
        }
        let mut cand = self.asc[0];
        for elem in self.asc.iter().copied() {
            if soc >= elem.lower as i32 {
                cand = elem;
                continue;
            }
            self.set_cur(cand);
            return self.cached_rk;
        }
        self.set_cur(self.asc[5]);
        self.cached_rk
    }

    fn valid_state(&self, cur: SegmentBand, cached_rk: u16) -> bool {
        let cur_ok = (cur.kind == 0 && cur.upper == 0 && cur.lower == 0) || self.asc.contains(&cur);
        cur_ok
            && matches!(
                cached_rk,
                0x800 | 0x001 | 0x002 | 0x004 | 0x008 | 0x010 | 0x020
            )
    }

    fn with_state(&self, cur: SegmentBand, cached_rk: u16) -> Self {
        Self {
            asc: self.asc,
            desc: self.desc,
            cur,
            cached_rk,
        }
    }

    /// Advance persistent comparer state for a live tick at `now` and persist
    /// pre/post states (best-effort) so repeated calls at the same `now` are
    /// idempotent and later ticks continue from the previous tick's post-state.
    /// Only continues a stored state when `last_now` is within the last hour
    /// and not in the future relative to `now` (cold start otherwise).
    fn step_persistent(
        &self,
        state_file: Option<&std::path::Path>,
        now: i64,
        soc_now: i32,
    ) -> (Self, u16) {
        let mut base = self.with_state(SegmentBand::default(), 0x800);
        if let Some(path) = state_file {
            if let Ok(txt) = std::fs::read_to_string(path) {
                let nums: Vec<&str> = txt.split_whitespace().collect();
                if let [a0, a1, a2, a3, a4, a5, a6, a7, a8] = nums.as_slice() {
                    if let (
                        Ok(kb),
                        Ok(ub),
                        Ok(lb),
                        Ok(rb),
                        Ok(ka),
                        Ok(ua),
                        Ok(la),
                        Ok(ra),
                        Ok(ln),
                    ) = (
                        a0.parse::<u16>(),
                        a1.parse::<i8>(),
                        a2.parse::<i8>(),
                        a3.parse::<u16>(),
                        a4.parse::<u16>(),
                        a5.parse::<i8>(),
                        a6.parse::<i8>(),
                        a7.parse::<u16>(),
                        a8.parse::<i64>(),
                    ) {
                        let (b_cur, b_rk) = (
                            SegmentBand {
                                kind: kb,
                                upper: ub,
                                lower: lb,
                            },
                            rb,
                        );
                        let (a_cur, a_rk) = (
                            SegmentBand {
                                kind: ka,
                                upper: ua,
                                lower: la,
                            },
                            ra,
                        );
                        if ln <= now
                            && now - ln <= 3600
                            && self.valid_state(b_cur, b_rk)
                            && self.valid_state(a_cur, a_rk)
                        {
                            let (c0, r0) = if ln == now {
                                (b_cur, b_rk)
                            } else {
                                (a_cur, a_rk)
                            };
                            base = self.with_state(c0, r0);
                        }
                    }
                }
            }
        }
        let before = base;
        let mut after = base;
        let rk_now = after.update(soc_now);
        if let Some(path) = state_file {
            let line = format!(
                "{} {} {} {} {} {} {} {} {}\n",
                before.cur.kind,
                before.cur.upper,
                before.cur.lower,
                before.cached_rk,
                after.cur.kind,
                after.cur.upper,
                after.cur.lower,
                after.cached_rk,
                now
            );
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, line).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
        (after, rk_now)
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
    discharge_pf: &[u64],
    pf_discount: f64,
) -> i8 {
    use crate::allowance::{
        calc_energy_allow_times, discharge_power_for_block, forecast_discharge_power_hour,
        ALLOW_CHARGE, ALLOW_DISCHARGE,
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
        // Stock `ForecastDisChargePower` (`0x5e4a68`): targetTime = Bod(now) +
        // off*tu, then hour-of-day of targetTime indexes DisChargePower[24].
        // `off` is the slot offset from local midnight (`remaining` serials);
        // with empty/zero `DisChargePower` `discharge_power_for_block` uses
        // stock's exact 100 W fallback.
        let slot_secs = (tu_ns / 1_000_000_000).max(1);
        let slice_per_hour = ((3600 / slot_secs).max(1)) as usize;
        let p = if discharge_pf.len() == 24 {
            discharge_power_for_block(
                &remaining,
                tu_ns,
                |off| {
                    let h = ((off.max(0) as usize) / slice_per_hour) % 24;
                    forecast_discharge_power_hour(discharge_pf, h, false)
                },
                pf_discount,
            )
        } else {
            discharge_power_for_block(&remaining, tu_ns, |_| 0.0, 0.0)
        };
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

/// Compute stock-like local `PowerForecastData.DisChargePower` (24 hourly
/// house-load mean Wh/W values) from causal `PlannerInput.history` over the
/// previous 7 local days `[m_today - 7*86400, m_today)`. Stock syncs this once
/// per day (`ExpiredAt` = next local midnight) from the previous 7 days.
/// Returns `None` unless every hour-of-day bucket has samples on all 7 prior
/// local days (so the 7-day window mean is complete, never partial).
fn local_discharge_power_from_history(input: &api::PlannerInput, m_today: i64) -> Option<Vec<u64>> {
    if input.history.is_empty() {
        return None;
    }
    let today_day_num = local_day_number(m_today);
    let first_day_num = today_day_num - 7;
    let mut sums = [0.0_f64; 24];
    let mut counts = [0u32; 24];
    let mut day_masks = [0u32; 24];
    for s in &input.history {
        if !s.load.is_finite() || s.load < 0.0 {
            continue;
        }
        let day_idx = local_day_number(s.t) - first_day_num;
        if !(0..7).contains(&day_idx) {
            continue;
        }
        let local_t = s.t + local_offset(s.t);
        let h = (local_t.rem_euclid(86_400) / 3600) as usize;
        if h >= 24 {
            continue;
        }
        sums[h] += s.load;
        counts[h] += 1;
        day_masks[h] |= 1u32 << (day_idx as u32);
    }
    let mut out = Vec::with_capacity(24);
    for h in 0..24 {
        if counts[h] == 0 || day_masks[h] != 0x7f {
            return None;
        }
        out.push((sums[h] / counts[h] as f64).round() as u64);
    }
    Some(out)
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
    let threshold_source = text_setting(input, SETTING_THRESHOLD_SOURCE, THRESHOLD_SOURCE_CACHED);
    let template_kind = text_setting(input, SETTING_TEMPLATE_KIND, TEMPLATE_KIND_MAIN);
    let manual_thresholds = |fallback_note: &str| -> (f64, f64, f64, f64, String) {
        let desc = if fallback_note.is_empty() {
            "manual settings".to_string()
        } else {
            format!("manual settings ({fallback_note})")
        };
        (
            number_setting(input, SETTING_C1, STOCK_C1, -100.0, 100.0),
            number_setting(input, SETTING_C2, STOCK_C2, -100.0, 100.0),
            number_setting(input, SETTING_S1, STOCK_S1, -100.0, 100.0),
            number_setting(input, SETTING_S2, STOCK_S2, -100.0, 100.0),
            desc,
        )
    };
    let (c1, c2, s1, s2, thresholds_source_desc) = if threshold_source == THRESHOLD_SOURCE_ECON {
        let mut econ_prices: Vec<f64> = Vec::new();
        for (i, (ts, _)) in rels.iter().enumerate() {
            if *ts >= t_1330 {
                econ_prices.push(abs_prices[i]);
            }
        }
        let wear_in = input.wear_eur_per_kwh;
        match local_econ_thresholds(&econ_prices, m2, input.round_trip_eff, wear_in) {
            Some([a, b, c, d]) => {
                let desc = format!(
                    "local econ (q{:.2}, eta={:.2}, wear={:.4}/kWh)",
                    ECON_CHARGE_QUANTILE,
                    input.round_trip_eff.clamp(0.3, 1.0),
                    if wear_in.is_finite() {
                        wear_in.max(0.0)
                    } else {
                        0.0
                    }
                );
                (a, b, c, d, desc)
            }
            None => manual_thresholds("local econ reference mean not positive"),
        }
    } else if threshold_source == THRESHOLD_SOURCE_CACHED {
        match load_cached_template_thresholds(&template_kind, input.now) {
            Some(rt) => (rt.c1, rt.c2, rt.s1, rt.s2, rt.source),
            None => manual_thresholds("no readable cached template"),
        }
    } else {
        manual_thresholds("")
    };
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
    let use_reserve_hyst = matches!(
        input.settings.get(SETTING_RESERVE_HYSTERESIS),
        Some(SettingValue::Bool(true))
    );
    // Peak shaving is disabled in the local baseline; stock GetPeakShavingC
    // returns the reserve Emergency threshold. Default stateless mode keeps
    // the host-reserve approximation; buffered Original mode uses exact
    // Original.Emergency = max(calcOriginalSoc(ert), 10).
    let orig_e = calc_original_soc(emergency.round() as i32).max(10);
    let orig_sm =
        (calc_original_soc(smart_setting.round() as i32) as i32).min(STOCK_PLENTY as i32) as i8;
    let peak_shaving_c = if use_reserve_hyst {
        orig_e as f64
    } else {
        emergency.max(STOCK_PEAK_SHAVING_C)
    };
    let surplus_smart = if use_reserve_hyst {
        orig_sm as f64
    } else {
        smart
    };
    let (shown_smart, shown_emergency) = if use_reserve_hyst {
        (orig_sm as f64, orig_e as f64)
    } else {
        (smart, emergency)
    };
    let seg_proto = SegmentBufferReserve::from_raw_reserve(
        smart_setting.round() as i32,
        emergency.round() as i32,
        STOCK_PLENTY as i8,
    );
    // Live comparer state at current SoC (persisted via state_dir when host
    // provides one and hysteresis mode is on; cold-started otherwise).
    let state_file = if use_reserve_hyst {
        input
            .state_dir
            .as_deref()
            .map(|d| std::path::PathBuf::from(d).join("segment_buffer_reserve_v1.txt"))
    } else {
        None
    };
    let (seg_now, seg_now_rk) = seg_proto.step_persistent(
        state_file.as_deref(),
        input.now,
        (input.soc.round()).clamp(0.0, 100.0) as i32,
    );
    let mut seg_fwd = seg_now;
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

    let has_additional_load = bool_setting(
        input,
        SETTING_HAS_ADDITIONAL_LOAD,
        STOCK_HAS_ADDITIONAL_LOAD_DEFAULT,
    );
    let has_built_in_pv = bool_setting(
        input,
        SETTING_HAS_BUILT_IN_PV,
        STOCK_HAS_BUILT_IN_PV_DEFAULT,
    );
    let use_local_pf = bool_setting(input, SETTING_LOCAL_POWER_FORECAST, true);
    let discharge_pf: Vec<u64> = if use_local_pf {
        local_discharge_power_from_history(input, m_today).unwrap_or_default()
    } else {
        Vec::new()
    };
    let pf_hour_count = discharge_pf.len();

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
            &discharge_pf,
            STOCK_POWER_FORECAST_DISCOUNT,
        );
        // Stock `ProvideLoadForecastNext24HoursItem` is the rotated
        // `PowerForecastData.DisChargePower` array; kept empty here as before
        // (`load24` input in soc condition had 0 measured action effect on the
        // FI trace). Host PV forecast is used for the solar item array.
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
        let surplus_cond = surplus_additional_condition(
            start,
            soc,
            input.capacity_wh,
            surplus_smart,
            &[],
            &input.pv,
        );
        let rk = if use_reserve_hyst {
            if start <= input.now && input.now < end_ts {
                // Current slot: state already advanced once at soc_now above.
                seg_now_rk
            } else {
                seg_fwd.update(soc.round() as i32)
            }
        } else {
            reserve_kind(soc, emergency, smart)
        };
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
            has_additional_load,
            has_bsensor: true,
            support_3: true,
            pull: true,
            has_built_in_pv,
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
                // Stock `psyche` `map[limp.Limp]psyche.HandlerLimp` dispatch:
                // of all Mode=3 policies, only M3P3 (`policy` raw byte 2 ->
                // display P3, `fullEffortLoadWithoutSell` `0x8563b8`) discharges
                // the battery to follow house/grid load (`dualPower`).
                // M3P1/M3P2 (and M3P5/P6/P7) follow only backup-port
                // `ensureLoadPower` — at `ensureLoadPower == 0` they output
                // 0 W battery (verified by executing 2.36.8 ELF handlers in
                // Unicorn). `lce` models non-backup-house `ensureLoadPower = 0`.
                LIMP_MODE3_DISCHARGE
                    if pt.limp.policy == 2 && !ev_block && input.discharge_limit_w > 0.0 =>
                {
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
            // Stock M3P3 (`fullEffortLoadWithoutSell`) discharges to follow
            // house load, never to sell into the grid: mark house-covering.
            sell_w: if intent == Intent::Discharge {
                Some(0.0)
            } else {
                None
            },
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
        "Vendor: local stock on-battery price-tracking emulation, template C1/C2/C3/S1/S2={:.0}/{:.0}/{:.0}/{:.0}/{:.0} ({}), peak-shaving floor {:.0}%, reserve smart/emergency={:.0}/{:.0}%, reserve mode {}, local spot cache on {} of {} slots, host prices on {}, local pf {}h, add-load {}, builtin-pv {}",
        c1,
        c2,
        STOCK_C3,
        s1,
        s2,
        thresholds_source_desc,
        peak_shaving_c,
        shown_smart,
        shown_emergency,
        if use_reserve_hyst {
            "stock SegmentBuffer hysteresis"
        } else {
            "stateless tiers"
        },
        n_slots - host_fallback_count,
        n_slots,
        host_fallback_count,
        pf_hour_count,
        has_additional_load,
        has_built_in_pv,
    );
    if bool_setting(input, SETTING_DEBUG_LOGGING, false) {
        let split_local = (t_1330 + local_offset(t_1330)).rem_euclid(86_400);
        let dbg = format!(
            "Vendor debug now={} C1/C2/S1/S2={:.0}/{:.0}/{:.0}/{:.0} ({}) M1={:.4} M2={:.4} split={}({:02}:{:02} loc) smart={:.0} emerg={:.0} hyst={} pf_h={} soc={:.1} intent={:?} W={}",
            input.now,
            c1,
            c2,
            s1,
            s2,
            thresholds_source_desc,
            m1,
            m2,
            t_1330,
            split_local / 3600,
            (split_local % 3600) / 60,
            smart,
            emergency,
            use_reserve_hyst,
            pf_hour_count,
            input.soc,
            now_intent,
            now_power_w,
        );
        if let Some(log) = EVENT_LOG.get() {
            log.push("debug", "vendor", &dbg);
        }
        eprintln!("{dbg}");
    }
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
        assert_eq!(specs.len(), 12);
        for s in &specs {
            match (&s.kind, &s.default) {
                (SettingKind::Number, SettingValue::Number(_)) => {}
                (SettingKind::Bool, SettingValue::Bool(_)) => {}
                (SettingKind::Choice, SettingValue::Text(t)) => {
                    assert!(!s.options.is_empty(), "choice {} has no options", s.key);
                    assert!(
                        s.options.iter().any(|o| &o.value == t),
                        "choice {} default {:?} not in options",
                        s.key,
                        t
                    );
                }
                _ => panic!("setting {} kind/default mismatch", s.key),
            }
            assert!(s.advanced);
            assert!(!s.label.to_lowercase().contains("emaldo"));
            assert!(!s.help.to_lowercase().contains("emaldo"));
            assert!(!s.key.to_lowercase().contains("emaldo"));
        }
        let defaults = api::resolve_settings(&specs, None);
        assert_eq!(
            defaults.get(SETTING_THRESHOLD_SOURCE),
            Some(&SettingValue::Text(THRESHOLD_SOURCE_CACHED.into()))
        );
        assert_eq!(
            defaults.get(SETTING_DEBUG_LOGGING),
            Some(&SettingValue::Bool(false))
        );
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
    fn calc_original_soc_matches_extracted_elf_table() {
        assert_eq!(calc_original_soc(0), 6);
        assert_eq!(calc_original_soc(10), 12);
        assert_eq!(calc_original_soc(25), 27);
        assert_eq!(calc_original_soc(27), 28);
        assert_eq!(calc_original_soc(40), 41);
        assert_eq!(calc_original_soc(56), 56);
        assert_eq!(calc_original_soc(70), 69);
        assert_eq!(calc_original_soc(76), 74);
        assert_eq!(calc_original_soc(100), 97);
        // Out-of-range clamps input to 0..=100 (and negatives clamp >= 0 in stock).
        assert_eq!(calc_original_soc(105), 97);
        assert_eq!(calc_original_soc(-5), 6);
    }

    #[test]
    fn segment_buffer_matches_elf_reservekind_vectors() {
        // `Original` detail `[F, P, Sm, E, Note, LW, LP]` produced by real ELF
        // UpdateReserveByMode for raw (srt, ert, tplP) = (25,10,98), (76,15,98),
        // (56,56,98), (70,30,98), (27,10,98), (40,20,80). Expected uint16
        // ReserveKind outputs are from real 2.36.8 ELF ReserveKind (`0x7d2410`)
        // executed in Unicorn (derived enum values only; see fixtures README).
        const ORIG6: [[i8; 7]; 6] = [
            [100, 98, 27, 12, 15, 10, 5],
            [100, 98, 74, 17, 15, 10, 5],
            [100, 98, 56, 56, 15, 10, 5],
            [100, 98, 69, 31, 15, 10, 5],
            [100, 98, 28, 12, 15, 10, 5],
            [100, 80, 41, 22, 15, 10, 5],
        ];
        struct Lcg(u64);
        impl Lcg {
            fn next_u32(&mut self) -> u32 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 32) as u32
            }
            fn range(&mut self, n: i32) -> i32 {
                (self.next_u32() % n as u32) as i32
            }
        }
        fn lcg_seqs(seed: u64) -> Vec<Vec<i32>> {
            let mut rng = Lcg(seed);
            let mut seqs: Vec<Vec<i32>> = vec![(0..=105).collect(), (0..=105).rev().collect()];
            let deltas = [-6, -4, -3, 3, 4, 6];
            for _ in 0..6 {
                let mut soc = 50i32;
                let mut seq = Vec::with_capacity(200);
                for _ in 0..200 {
                    let r = rng.range(10);
                    if r < 4 {
                        soc += rng.range(5) - 2;
                    } else if r < 8 {
                        soc += deltas[rng.range(6) as usize];
                    } else {
                        soc = rng.range(106);
                    }
                    soc = soc.clamp(0, 105);
                    seq.push(soc);
                }
                seqs.push(seq);
            }
            seqs
        }

        let hex: String = include_str!("vendor_fixtures/rk_buf_expected_lcg.hex")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(hex.len() % 4, 0);
        let expected: Vec<u16> = hex
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u16::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();

        let mut idx = 0usize;
        for (ci, orig) in ORIG6.iter().enumerate() {
            for seq in lcg_seqs(12345 + (ci as u64) * 977) {
                // Cold start per sequence: zero currentBuffer, cache.reserveKind=0x800.
                let mut sb = SegmentBufferReserve::from_original_detail(*orig);
                for soc in seq {
                    let got = sb.update(soc);
                    assert_eq!(
                        got, expected[idx],
                        "ci={ci} tick={idx} soc={soc} orig={orig:?}"
                    );
                    idx += 1;
                }
            }
        }
        assert_eq!(idx, 8_472);
        assert_eq!(idx, expected.len());
    }

    #[test]
    fn reserve_hysteresis_setting_uses_original_bands() {
        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        let mut inp = fixture_input(now);
        inp.reserve_percent = 10.0;
        let specs = VendorPlanner.settings();
        let mut stored = BTreeMap::new();
        stored.insert("smart_reserve".into(), SettingValue::Number(25.0));
        stored.insert("reserve_hysteresis".into(), SettingValue::Bool(true));
        inp.settings = api::resolve_settings(&specs, Some(&stored));
        let spot = spot_mwh_of(&inp);
        let plan = build_vendor_plan(&inp, &spot).expect("hysteresis plan builds");
        assert!(api::validate(&plan, &inp).is_ok());
        // srt=25 -> Original.Smart=27, ert=10 -> Original.Emergency=12, PS.C=12.
        assert!(
            plan.reason.contains("peak-shaving floor 12%"),
            "{}",
            plan.reason
        );
        assert!(
            plan.reason.contains("reserve smart/emergency=27/12%"),
            "{}",
            plan.reason
        );
        assert!(plan.reason.contains("stock SegmentBuffer hysteresis"));
        assert!(!plan.reason.to_lowercase().contains("emaldo"));
    }

    #[test]
    fn segment_buffer_persistent_state_is_idempotent_and_recovers_from_garbage() {
        let dir = std::env::temp_dir().join(format!("lce-vp-segbuf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let m_today = test_local_midnight();
        let base_now = m_today + 12 * 3600;
        let mut inp = fixture_input(base_now);
        inp.reserve_percent = 10.0;
        inp.state_dir = Some(dir.to_string_lossy().into_owned());
        let mut stored = BTreeMap::new();
        stored.insert("smart_reserve".into(), SettingValue::Number(25.0));
        stored.insert("reserve_hysteresis".into(), SettingValue::Bool(true));
        inp.settings = api::resolve_settings(&VendorPlanner.settings(), Some(&stored));
        let spot = spot_mwh_of(&inp);

        // Tick 1 then tick 2 (15 min later), then repeat tick 2 (preview/tick retry).
        inp.soc = 11.0;
        let p1 = build_vendor_plan(&inp, &spot).unwrap();
        inp.now = base_now + 900;
        inp.soc = 13.0;
        let p2 = build_vendor_plan(&inp, &spot).unwrap();
        let p2_again = build_vendor_plan(&inp, &spot).unwrap();
        assert_eq!(p2.now_intent, p2_again.now_intent);
        assert_eq!(p2.now_power_w, p2_again.now_power_w);
        assert_eq!(
            p2.slots.iter().map(|s| s.intent).collect::<Vec<_>>(),
            p2_again.slots.iter().map(|s| s.intent).collect::<Vec<_>>()
        );
        assert!(dir.join("segment_buffer_reserve_v1.txt").exists());
        let _ = p1;

        // Corrupt state file must not break planning (falls back to cold start).
        std::fs::write(
            dir.join("segment_buffer_reserve_v1.txt"),
            b"not a valid state",
        )
        .unwrap();
        inp.now = base_now + 1800;
        let p3 = build_vendor_plan(&inp, &spot).unwrap();
        assert!(api::validate(&p3, &inp).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_power_forecast_history_uses_exact_prior_7_days() {
        let m_today = test_local_midnight();
        let now = m_today + 12 * 3600;
        let mut inp = fixture_input(now);
        // Build 5-min history over 10 prior days where load depends on (day, hour)
        // so a 7-day window mean is distinguishable from 8-day or partial means.
        let mut hist = Vec::new();
        for back in (1..=10i64).rev() {
            let day_base = m_today - back * 86_400;
            let mut t = day_base;
            while t < day_base + 86_400 {
                let local_t = t + local_offset(t);
                let hour = (local_t.rem_euclid(86_400) / 3600) as f64;
                let load = if back <= 7 {
                    500.0 + hour * 100.0 + (7 - back) as f64 * 10.0
                } else {
                    999_999.0 // day -8..-10 must be excluded
                };
                hist.push(api::Sample {
                    t,
                    soc: 50.0,
                    bat: 0.0,
                    grid: 0.0,
                    pv: 0.0,
                    load,
                    price: 0.0,
                });
                t += 300;
            }
        }
        // Also add bogus today samples that must not be included.
        for h in 0..24i64 {
            hist.push(api::Sample {
                t: m_today + h * 3600,
                soc: 50.0,
                bat: 0.0,
                grid: 0.0,
                pv: 0.0,
                load: 888_888.0,
                price: 0.0,
            });
        }
        inp.history = hist;
        let pf = local_discharge_power_from_history(&inp, m_today).expect("full 7d coverage");
        assert_eq!(pf.len(), 24);
        for (h, val) in pf.iter().enumerate() {
            let exp = 500.0 + (h as f64) * 100.0 + 30.0; // mean of (7-back) for back 1..=7 is 3.0 -> 3.0*10 = 30
            assert!((*val as f64 - exp).abs() <= 1.0, "h={h} pf={val} exp={exp}");
        }

        // Remove all samples on one prior day in hour 5 -> incomplete 7d window -> None.
        let target_day = local_day_number(m_today) - 3;
        inp.history.retain(|s| {
            !(local_day_number(s.t) == target_day
                && ((s.t + local_offset(s.t)).rem_euclid(86_400) / 3600) == 5)
        });
        assert_eq!(local_discharge_power_from_history(&inp, m_today), None);
    }

    #[test]
    fn vendor_m3_discharges_only_on_m3p3_and_local_pf_budget_rations() {
        // Verify the policy invariants of price_track_calc that Vendor's M3 gate uses.
        for hal in [false, true] {
            for hbip in [false, true] {
                for s in -30..30 {
                    let allow = if s % 3 == 0 {
                        crate::allowance::ALLOW_DISCHARGE
                    } else if s % 3 == 1 {
                        crate::allowance::ALLOW_CHARGE
                    } else {
                        crate::allowance::DISALLOW
                    };
                    let f = crate::linrules::FactorInputs {
                        buy_price: crate::linrules::BuyPriceFlags {
                            is_negative: false,
                            greater_than_s1: s > 5,
                            greater_than_s2: s > 5,
                            less_than_c1: s < 0,
                            less_than_c2: s < 0,
                            less_than_equal_s1: s <= 5,
                            less_than_equal_s2: s <= 5,
                        },
                        mppt_efficiency: 1,
                        reserve_kind: 0x010,
                        reserve_peak_shaving_kind: 0,
                        should_peak_shaving_capacity_alert: false,
                        m2pv_conditions: false,
                        buy_addition_cond: allow,
                        is_sell_back_to_grid_enabled: false,
                        is_selling_protect_limited: false,
                        is_third_party_pv: false,
                        is_soc_additional_condition_satisfied: false,
                        is_surplus_additional_condition_satisfied: false,
                        is_ev_charging: false,
                        is_pv_dist_prefer_load: false,
                        is_peak_shaving_enabled: false,
                        is_peak_shaving_triggered: false,
                        is_actual_soc_allow_charge: true,
                        is_actual_soc_allow_discharge: true,
                        has_additional_load: hal,
                        has_bsensor: true,
                        support_3: true,
                        pull: true,
                        has_built_in_pv: hbip,
                        neg_price_additional_supported: false,
                        pv_supply_custom_supported: false,
                    };
                    let pt = crate::linrules::price_track_calc(&f);
                    if pt.limp.mode == 3 && !hal {
                        assert_ne!(pt.limp.policy, 2, "hal=false must not emit M3P3 policy=2");
                    }
                    if !hal || (!hbip && pt.limp.mode == 3) {
                        if !hal {
                            assert_ne!(pt.limp.policy, 2);
                        } else if !hbip {
                            // hbip=false + hal=true + hbs=true: ensureM3P3 turns any non-M3P3 M3 into M3P3.
                            assert_eq!(
                                pt.limp.policy, 2,
                                "ensureM3P3 must upgrade M3 when hbip=false"
                            );
                        }
                    }
                }
            }
        }

        // End-to-end: local pf from 30-day history rations discharge budgets and is reported.
        let m_today = test_local_midnight();
        let now = m_today + 6 * 3600;
        let mut inp = fixture_input(now);
        let mut hist = Vec::new();
        for day in (1..=8i64).rev() {
            let base = m_today - day * 86_400;
            for h in 0..24i64 {
                for q in 0..4i64 {
                    hist.push(api::Sample {
                        t: base + h * 3600 + q * 900,
                        soc: 50.0,
                        bat: 0.0,
                        grid: 0.0,
                        pv: 0.0,
                        load: if (18..=21).contains(&h) {
                            4000.0
                        } else {
                            800.0
                        },
                        price: 0.0,
                    });
                }
            }
        }
        inp.history = hist;
        let plan_pf = build_vendor_plan(&inp, &spot_mwh_of(&inp)).expect("pf plan builds");
        assert!(
            plan_pf.reason.contains("local pf 24h"),
            "{}",
            plan_pf.reason
        );
        assert!(api::validate(&plan_pf, &inp).is_ok());

        let mut inp_npf = inp.clone();
        inp_npf.settings.insert(
            SETTING_LOCAL_POWER_FORECAST.into(),
            SettingValue::Bool(false),
        );
        let plan_npf =
            build_vendor_plan(&inp_npf, &spot_mwh_of(&inp_npf)).expect("no pf plan builds");
        assert!(
            plan_npf.reason.contains("local pf 0h"),
            "{}",
            plan_npf.reason
        );
        assert!(api::validate(&plan_npf, &inp_npf).is_ok());

        // has_additional_load=false disables M3P3 so Mode 3 never discharges.
        let mut inp_noal = inp.clone();
        inp_noal.settings.insert(
            SETTING_HAS_ADDITIONAL_LOAD.into(),
            SettingValue::Bool(false),
        );
        let plan_noal = build_vendor_plan(&inp_noal, &spot_mwh_of(&inp_noal)).expect("no al plan");
        assert!(
            plan_noal
                .slots
                .iter()
                .all(|s| s.intent != Intent::Discharge),
            "has_additional_load=false should hold on all M3 slots on non-backup house"
        );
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

    #[test]
    fn cached_template_threshold_extraction_pure() {
        let doc = serde_json::json!({
            "fetched_at": 1_000,
            "template": {
                "c1": -18, "c2": -18, "c3": 0, "s1": -16, "s2": -16,
                "sub_template": [{
                    "type": "Non-PV", "c1": 35, "c2": 35, "c3": 0, "s1": 40, "s2": 40
                }]
            }
        });
        let main_t = thresholds_from_cached_doc(&doc, TEMPLATE_KIND_MAIN, 1_060).unwrap();
        assert_eq!(
            (main_t.c1, main_t.c2, main_t.s1, main_t.s2),
            (-18.0, -18.0, -16.0, -16.0)
        );
        assert!(main_t.source.contains("age 60s"), "{}", main_t.source);
        assert!(!main_t.source.to_lowercase().contains("emaldo"));

        let non_pv = thresholds_from_cached_doc(&doc, TEMPLATE_KIND_NON_PV, 1_060).unwrap();
        assert_eq!(
            (non_pv.c1, non_pv.c2, non_pv.s1, non_pv.s2),
            (35.0, 35.0, 40.0, 40.0)
        );
        assert!(non_pv.source.contains("Non-PV"));

        // Bare template object without wrapper is also accepted.
        let bare = serde_json::json!({"c1": -8, "c2": -8, "s1": -3, "s2": 10});
        let b = thresholds_from_cached_doc(&bare, TEMPLATE_KIND_MAIN, 50).unwrap();
        assert_eq!((b.c1, b.c2, b.s1, b.s2), (-8.0, -8.0, -3.0, 10.0));

        // Missing Non-PV sub-template falls back to main with explicit note.
        let no_sub = serde_json::json!({"c1": 1, "c2": 2, "s1": 3, "s2": 4});
        let fb = thresholds_from_cached_doc(&no_sub, TEMPLATE_KIND_NON_PV, 50).unwrap();
        assert_eq!((fb.c1, fb.c2, fb.s1, fb.s2), (1.0, 2.0, 3.0, 4.0));
        assert!(fb.source.contains("Non-PV unavailable"), "{}", fb.source);

        // Incomplete main template never fabricates 0/5 defaults -> None.
        let incomplete = serde_json::json!({"c1": -18, "c2": -18});
        assert!(thresholds_from_cached_doc(&incomplete, TEMPLATE_KIND_MAIN, 50).is_none());
        assert!(
            thresholds_from_cached_doc(&serde_json::json!({}), TEMPLATE_KIND_NON_PV, 50).is_none()
        );
    }

    #[test]
    fn vendor_reads_local_cached_template_file_and_debug_logging() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("lce-vp-tpl-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TEST_TEMPLATE_CACHE_DIR.with(|c| *c.borrow_mut() = Some(dir.clone()));
        struct ThreadDirReset;
        impl Drop for ThreadDirReset {
            fn drop(&mut self) {
                TEST_TEMPLATE_CACHE_DIR.with(|c| *c.borrow_mut() = None);
            }
        }
        let _reset = ThreadDirReset;

        let now = test_local_midnight() + 12 * 3600;
        let inp = fixture_input(now);
        let spot = spot_mwh_of(&inp);
        let file_path = dir.join(crate::vendor_cloud::mqtt_watch::PRICE_TEMPLATE_FILE);

        // No cache file yet: default cached_template falls back to settings 0/5.
        let p0 = build_vendor_plan(&inp, &spot).unwrap();
        assert!(
            p0.reason.contains("C1/C2/C3/S1/S2=0/0/0/5/5"),
            "{}",
            p0.reason
        );

        let doc = serde_json::json!({
            "fetched_at": now - 120,
            "template": {
                "c1": -18, "c2": -18, "c3": 0, "s1": -16, "s2": -16,
                "sub_template": [{
                    "type": "Non-PV", "c1": 35, "c2": 35, "c3": 0, "s1": 40, "s2": 40
                }]
            }
        });
        std::fs::write(&file_path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let p_main = build_vendor_plan(&inp, &spot).unwrap();
        assert!(
            p_main.reason.contains("C1/C2/C3/S1/S2=-18/-18/0/-16/-16"),
            "{}",
            p_main.reason
        );
        assert!(p_main.reason.contains("age 120s"), "{}", p_main.reason);
        assert!(!p_main.reason.to_lowercase().contains("emaldo"));

        let mut inp_non_pv = inp.clone();
        inp_non_pv.settings.insert(
            SETTING_TEMPLATE_KIND.into(),
            SettingValue::Text(TEMPLATE_KIND_NON_PV.into()),
        );
        let p_np = build_vendor_plan(&inp_non_pv, &spot).unwrap();
        assert!(
            p_np.reason.contains("C1/C2/C3/S1/S2=35/35/0/40/40"),
            "{}",
            p_np.reason
        );

        // Manual settings mode ignores an existing cache file.
        let mut inp_manual = inp.clone();
        inp_manual.settings.insert(
            SETTING_THRESHOLD_SOURCE.into(),
            SettingValue::Text(THRESHOLD_SOURCE_SETTINGS.into()),
        );
        let p_man = build_vendor_plan(&inp_manual, &spot).unwrap();
        assert!(
            p_man.reason.contains("C1/C2/C3/S1/S2=0/0/0/5/5"),
            "{}",
            p_man.reason
        );

        // Corrupt cache file falls back cleanly to manual settings.
        std::fs::write(&file_path, b"{not json").unwrap();
        let p_bad = build_vendor_plan(&inp, &spot).unwrap();
        assert!(
            p_bad.reason.contains("C1/C2/C3/S1/S2=0/0/0/5/5"),
            "{}",
            p_bad.reason
        );
        assert!(p_bad.reason.contains("no readable cached template"));

        // Debug logging emits debug-level event log entries only when enabled.
        std::fs::write(&file_path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let log = EVENT_LOG
            .get_or_init(|| std::sync::Arc::new(crate::eventlog::EventLog::default()))
            .clone();
        let before_off = log.stats().1;
        let mut inp_off = inp.clone();
        inp_off
            .settings
            .insert(SETTING_DEBUG_LOGGING.into(), SettingValue::Bool(false));
        build_vendor_plan(&inp_off, &spot).unwrap();
        assert_eq!(log.stats().1, before_off);

        let mut inp_on = inp.clone();
        inp_on
            .settings
            .insert(SETTING_DEBUG_LOGGING.into(), SettingValue::Bool(true));
        build_vendor_plan(&inp_on, &spot).unwrap();
        assert!(log.stats().1 > before_off);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vendor_discharge_slots_are_marked_house_covering_through_planner_run() {
        let mut inp = fixture_input(test_local_midnight() + 12 * 3600);
        inp.sell_from_battery = true;
        let plan = build_vendor_plan(&inp, &spot_mwh_of(&inp)).unwrap();
        let dis = plan
            .slots
            .iter()
            .filter(|s| s.intent == Intent::Discharge)
            .count();
        assert!(dis > 0, "fixture should contain discharge slots");
        for s in &plan.slots {
            if s.intent == Intent::Discharge {
                assert_eq!(s.sell_w, Some(0.0));
            } else {
                assert_eq!(s.sell_w, None);
            }
        }

        // Full host registry path (`run` -> `from_api_plan`) keeps the marker.
        let (host_plan, used) = crate::planners::run(PLANNER_ID, &inp);
        assert_eq!(used, PLANNER_ID);
        for s in &host_plan.slots {
            if s.intent == crate::optimizer::Intent::Discharge {
                assert_eq!(s.sell_w, Some(0.0));
            } else {
                assert_eq!(s.sell_w, None);
            }
        }
    }

    #[test]
    fn local_econ_thresholds_pure_math_and_monotonicity() {
        // Flat curve at ratio 1.0 with eta=1 and zero wear -> r_c = r_s = 1 -> C=0, S=0.
        let flat = vec![100.0; 192];
        assert_eq!(
            local_econ_thresholds(&flat, 100.0, 1.0, 0.0),
            Some([0.0, 0.0, 0.0, 0.0])
        );
        // Same flat curve with wear 0.1 currency/kWh on m2=100 currency/MWh ->
        // wear/m2 ratio = (0.1*1000)/100 = 1.0 -> r_s = 2.0 -> S = round(100*tanh(1)) = 76.
        let flat_w = local_econ_thresholds(&flat, 100.0, 1.0, 0.1).unwrap();
        assert_eq!(flat_w, [0.0, 0.0, 76.0, 76.0]);

        // Non-flat curve: wear raises S1 only (C2 stays identical); lower eta raises S1.
        let curve: Vec<f64> = (0..192).map(|i| 30.0 + (i % 96) as f64 * 1.5).collect();
        let m2 = curve.iter().sum::<f64>() / curve.len() as f64;
        let t_w0 = local_econ_thresholds(&curve, m2, 0.90, 0.0).unwrap();
        let t_w1 = local_econ_thresholds(&curve, m2, 0.90, 0.03).unwrap();
        assert_eq!(t_w0[0], t_w0[1]);
        assert_eq!(t_w0[2], t_w0[3]);
        assert_eq!(t_w1[1], t_w0[1], "C2 must not depend on wear");
        assert!(
            t_w1[2] > t_w0[2],
            "higher wear must raise S1: {} vs {}",
            t_w1[2],
            t_w0[2]
        );

        let t_eta_low = local_econ_thresholds(&curve, m2, 0.80, 0.0).unwrap();
        let t_eta_high = local_econ_thresholds(&curve, m2, 0.95, 0.0).unwrap();
        assert!(
            t_eta_low[2] > t_eta_high[2],
            "lower efficiency must raise break-even S1"
        );

        // Non-positive or degenerate reference mean / too few slots -> None (caller falls back).
        let neg = vec![-50.0; 192];
        assert!(local_econ_thresholds(&neg, -50.0, 0.9, 0.0).is_none());
        assert!(local_econ_thresholds(&flat, 0.0, 0.9, 0.0).is_none());
        assert!(local_econ_thresholds(&[10.0; 5], 10.0, 0.9, 0.0).is_none());
    }

    #[test]
    fn vendor_local_econ_source_uses_host_wear_and_round_trip() {
        fn th_from_reason(reason: &str) -> (i64, i64, i64, i64) {
            let tail = reason.split("template C1/C2/C3/S1/S2=").nth(1).unwrap();
            let parts: Vec<&str> = tail.split('/').collect();
            let c1: i64 = parts[0].parse().unwrap();
            let c2: i64 = parts[1].parse().unwrap();
            let s1: i64 = parts[3].parse().unwrap();
            let s2: i64 = parts[4].split(' ').next().unwrap().parse().unwrap();
            (c1, c2, s1, s2)
        }

        let specs = VendorPlanner.settings();
        let src_spec = specs
            .iter()
            .find(|s| s.key == SETTING_THRESHOLD_SOURCE)
            .unwrap();
        assert_eq!(src_spec.options.len(), 3);
        assert!(src_spec
            .options
            .iter()
            .any(|o| o.value == THRESHOLD_SOURCE_ECON));
        for o in &src_spec.options {
            assert!(!o.label.to_lowercase().contains("emaldo"));
            assert!(!o.value.to_lowercase().contains("emaldo"));
        }

        let mut inp = fixture_input(test_local_midnight() + 12 * 3600);
        inp.round_trip_eff = 0.90;
        inp.wear_eur_per_kwh = 0.0;
        inp.settings.insert(
            SETTING_THRESHOLD_SOURCE.into(),
            SettingValue::Text(THRESHOLD_SOURCE_ECON.into()),
        );
        // Deliberately set manual c1..s2 to distinctive numbers to prove local_econ ignores them.
        for k in [SETTING_C1, SETTING_C2, SETTING_S1, SETTING_S2] {
            inp.settings.insert(k.into(), SettingValue::Number(99.0));
        }
        let spot = spot_mwh_of(&inp);

        let plan_w0 = build_vendor_plan(&inp, &spot).unwrap();
        assert!(plan_w0.reason.contains("local econ"), "{}", plan_w0.reason);
        assert!(!plan_w0.reason.to_lowercase().contains("emaldo"));
        let (c1_0, c2_0, s1_0, s2_0) = th_from_reason(&plan_w0.reason);

        inp.wear_eur_per_kwh = 0.05;
        let plan_w1 = build_vendor_plan(&inp, &spot).unwrap();
        let (c1_1, c2_1, s1_1, s2_1) = th_from_reason(&plan_w1.reason);
        assert_eq!(c2_0, c2_1, "changing battery wear cost must not change C2");
        assert_eq!(c1_0, c1_1);
        assert!(
            s1_1 > s1_0 && s2_1 > s2_0,
            "higher wear cost setting must raise S1/S2: {} vs {}",
            s1_1,
            s1_0
        );

        // Manual settings mode still honors the manual numbers.
        inp.settings.insert(
            SETTING_THRESHOLD_SOURCE.into(),
            SettingValue::Text(THRESHOLD_SOURCE_SETTINGS.into()),
        );
        let plan_man = build_vendor_plan(&inp, &spot).unwrap();
        assert!(
            plan_man
                .reason
                .contains("template C1/C2/C3/S1/S2=99/99/0/99/99"),
            "{}",
            plan_man.reason
        );
    }

    #[test]
    fn template_cache_dir_prefers_registered_store_dir_over_spot_state_dir() {
        use std::path::PathBuf;
        assert_eq!(
            pick_template_cache_dir(
                Some(PathBuf::from("/etc/lce-cfg")),
                Some(PathBuf::from("/etc/lce-cfg/state")),
            ),
            Some(PathBuf::from("/etc/lce-cfg"))
        );
        assert_eq!(
            pick_template_cache_dir(None, Some(PathBuf::from("/spot/state"))),
            Some(PathBuf::from("/spot/state"))
        );
        assert_eq!(pick_template_cache_dir(None, None), None);
    }
}
