// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Contract for pluggable battery planning models ("planners").
//
// A planner decides, over the next 24–48 h, when the battery should charge or
// discharge. Third parties may implement this trait in their own crates (or as
// an out-of-process service speaking the JSON form of `PlannerInput`/`Plan`),
// and the host (`local-control-for-emaldo`) will run them. The host owns the
// hardware, validates every returned `Plan`, and always keeps the greedy
// planner as the fallback — so a planner only ever *proposes* a plan; it never
// drives the battery.
//
// Design goals:
//   * one tiny, stable surface (this file) that third-party crates depend on;
//   * pure planners (`PlannerInput -> Plan`), easy to test and reason about;
//   * serialisable so the same contract works over HTTP and for the web UI.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What the battery should do in a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Idle,
    Charge,
    Discharge,
    /// Charge from surplus PV only. `power_w` is the store planned from the
    /// forecast; the host stores the measured surplus, up to the charge
    /// limit, and never imports to reach `power_w`. A planned grid top-up is
    /// a `Charge`. With `PlannerInput::pv_routing` on, a SelfUse slot at 0 W
    /// is a planned PV export: the host keeps 0 W and the surplus goes to
    /// the grid.
    SelfUse,
    /// Buy the housekeeping bleed from the grid (net battery ~0) instead of
    /// letting the pack drain and replacing it later at round-trip loss.
    Hold,
    /// Switch the inverters off for the slot (policy.sleep); only in runs of at
    /// least `sleep_min_slots` PV-free idle slots.
    Sleep,
}

/// One planned slot.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanSlot {
    /// Slot start (UNIX seconds).
    pub start: i64,
    /// Electricity price used for planning, EUR/kWh.
    pub price: f64,
    /// Forecast PV power for the slot, W.
    pub pv_w: f64,
    /// Planned intent.
    pub intent: Intent,
    /// Planned battery power for the slot, W (+ = charge, − = discharge).
    pub power_w: f64,
    /// True when `price` is an estimate (tomorrow extrapolated), not a
    /// published day-ahead price.
    #[serde(default)]
    pub estimated: bool,
    /// Reserved balancing discharge / charge capacity in this slot, W.
    #[serde(default)]
    pub reserved_up_w: Option<f64>,
    #[serde(default)]
    pub reserved_down_w: Option<f64>,
    /// Expected balancing revenue in this slot, EUR.
    #[serde(default)]
    pub balancing_revenue_eur: f64,
    /// Planned grid-sale power in W for a `Discharge` slot, mirroring the host
    /// `PlanSlot::sell_w` marker: `Some(0.0)` marks a house-covering discharge
    /// (host follows measured house load and aims for zero grid export even
    /// when `sell_from_battery` is true); `Some(w > 0)` marks intentional
    /// export above the house; `None` keeps legacy unmarked behavior (fixed
    /// planned power when `sell_from_battery` is true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sell_w: Option<f64>,
}

/// A complete plan. This is the sole output of a planner.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    pub slots: Vec<PlanSlot>,
    /// Action for the current slot, W (+ = charge). The host applies this.
    pub now_power_w: i32,
    /// Intent for the current slot.
    pub now_intent: Intent,
    /// Human-readable explanation (shown in the UI and logs).
    pub reason: String,
    /// Rough expected saving vs. doing nothing, EUR.
    #[serde(default)]
    pub est_saving_eur: f64,
    /// Expected balancing capacity + energy revenue over the horizon, EUR
    /// (0 when no balancing windows are present).
    #[serde(default)]
    pub balancing_revenue_eur: f64,
}

/// A reserved grid-balancing window (FCR / mFRR) the planner must plan
/// around: keep enough SOC headroom, never sleep the inverters, and (for
/// scheduled `fixed_power_w` blocks such as mFRR) deliver the contracted
/// power while earning capacity and energy revenue.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BalancingWindow {
    #[serde(default)]
    pub id: String,
    pub start: i64,
    pub end: i64,
    /// e.g. "fcr-n", "fcr-d up", "fcr-d down", "fcr-d complex", "mfrr-up", "mfrr-down".
    pub kind: String,
    /// Reserved discharge capability (W, positive number).
    #[serde(default)]
    pub up_power_w: f64,
    /// Reserved charge capability (W, positive number).
    #[serde(default)]
    pub down_power_w: f64,
    /// `Some(w)` for fixed scheduled delivery (+ = charge, − = discharge,
    /// e.g. mFRR); `None` for frequency-driven FCR capacity reservation.
    #[serde(default)]
    pub fixed_power_w: Option<i32>,
    #[serde(default)]
    pub capacity_eur_per_kw_h: f64,
    #[serde(default)]
    pub energy_eur_per_kwh: f64,
    /// SOC window (%) the balancing service needs inside this slot.
    pub min_soc_percent: f64,
    pub max_soc_percent: f64,
    /// Endurance (minutes) at full reserved power used to size the SOC band.
    #[serde(default = "default_endurance_minutes")]
    pub endurance_minutes: u32,
    /// Expected |power| for wear costing on symmetric FCR windows, W.
    #[serde(default)]
    pub expected_throughput_w: f64,
}

fn default_endurance_minutes() -> u32 {
    60
}

/// A sample of recorded history, offered to planners that learn from it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Sample {
    pub t: i64,
    pub soc: f64,
    pub bat: f64,
    pub grid: f64,
    pub pv: f64,
    pub load: f64,
    pub price: f64,
}

/// One PV string of the installation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PvString {
    /// Peak power, kWp.
    pub kwp: f64,
    /// Tilt from horizontal, degrees.
    pub tilt_deg: f64,
    /// Azimuth clockwise from north, degrees (180 = south).
    pub azimuth_deg: f64,
}

/// Where the battery is and which PV feeds it, for planners with their own
/// solar or weather model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Site {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub pv_strings: Vec<PvString>,
}

/// A value of a planner setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

/// A planner's settings by key, as stored by the host and passed in
/// `PlannerInput::settings`.
pub type Settings = BTreeMap<String, SettingValue>;

/// How the host shows and checks a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingKind {
    /// A number, clamped to `min`/`max` when they are given.
    Number,
    /// A switch.
    Bool,
    /// One of `options` (by `value`).
    Choice,
}

/// One entry of a `Choice` setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingOption {
    pub value: String,
    pub label: String,
}

/// A setting a planner declares (`Planner::settings`). The host lists these
/// with the planner (`GET /api/v1/planners`), shows them in Settings under
/// the planner, stores the values per planner id and passes them back,
/// checked, in `PlannerInput::settings`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingSpec {
    /// Stable key, unique within the planner.
    pub key: String,
    /// Label in the UI.
    pub label: String,
    /// Longer explanation (tooltip).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    pub kind: SettingKind,
    /// Used when nothing valid is stored.
    pub default: SettingValue,
    /// Unit shown after the label, e.g. "kWh".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// The choices of a `Choice` setting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SettingOption>,
    /// Shown only with the UI's Advanced switch on.
    #[serde(default)]
    pub advanced: bool,
}

/// The settings a planner gets: one value per declared key. A stored value
/// is kept when it has the declared kind (a number clamped to `min`/`max`, a
/// choice that is one of the options); otherwise the default is used. Keys
/// the planner does not declare are dropped.
pub fn resolve_settings(specs: &[SettingSpec], stored: Option<&Settings>) -> Settings {
    let mut out = Settings::new();
    for spec in specs {
        let v = stored.and_then(|m| m.get(&spec.key));
        let checked = match (spec.kind, v) {
            (SettingKind::Number, Some(SettingValue::Number(x))) if x.is_finite() => {
                let mut x = *x;
                if let Some(lo) = spec.min {
                    x = x.max(lo);
                }
                if let Some(hi) = spec.max {
                    x = x.min(hi);
                }
                Some(SettingValue::Number(x))
            }
            (SettingKind::Bool, Some(SettingValue::Bool(b))) => Some(SettingValue::Bool(*b)),
            (SettingKind::Choice, Some(SettingValue::Text(t)))
                if spec.options.iter().any(|o| &o.value == t) =>
            {
                Some(SettingValue::Text(t.clone()))
            }
            _ => None,
        };
        out.insert(
            spec.key.clone(),
            checked.unwrap_or_else(|| spec.default.clone()),
        );
    }
    out
}

/// Everything a planner may use to build a `Plan`.
///
/// Prices are given as the *resolved* buy/sell prices so a planner does not
/// need to know the host's tariff model: `prices[i] = (start, import, export)`
/// in EUR/kWh.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlannerInput {
    /// (start unix, import EUR/kWh, export EUR/kWh), time-sorted, future only.
    pub prices: Vec<(i64, f64, f64)>,
    /// (start unix, PV W); may be empty when no PV forecast is available.
    pub pv: Vec<(i64, f64)>,
    /// (start unix, house load W); may be empty (use `load_now_w`).
    pub load: Vec<(i64, f64)>,
    /// Current house load, W.
    pub load_now_w: f64,

    pub soc: f64,
    pub capacity_wh: f64,
    /// Planning floor = reserve + margin, %.
    pub reserve_percent: f64,
    pub reserve_margin_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    pub round_trip_eff: f64,
    /// Minimum profit (EUR/kWh) a cycle must clear on top of wear.
    pub min_spread: f64,
    /// Wear cost per kWh of throughput, EUR/kWh.
    pub wear_eur_per_kwh: f64,
    /// Housekeeping bleed at rest, W (0 = unknown).
    pub self_consumption_w: f64,

    /// Allow exporting battery energy to the grid for profit.
    pub sell_from_battery: bool,
    /// The host executes a SelfUse slot at 0 W as a PV export instead of
    /// storing the surplus, so a planner may choose which PV hours fill the
    /// pack. False: the host stores any PV surplus in a SelfUse slot.
    #[serde(default)]
    pub pv_routing: bool,
    /// Slot starts the schedule pins to idle (hard constraint).
    pub forced_idle: Vec<i64>,
    /// Slot starts the schedule pins to "charge to N %" (byte 1..=100) or
    /// "discharge to N %" (byte 129..=255). The host runs these at full power
    /// until the target whatever the plan says; a planner that simulates the
    /// pack can plan the other slots around them.
    #[serde(default)]
    pub forced: Vec<(i64, u8)>,
    /// Slot starts where the car is charging (no battery discharge).
    pub ev_slots: Vec<i64>,
    /// Reserved grid-balancing windows (FCR / mFRR) inside the horizon.
    /// Empty by default; planners that do not know about balancing may
    /// ignore it (the host still enforces active balancing setpoints).
    #[serde(default)]
    pub balancing: Vec<BalancingWindow>,

    pub now: i64,
    pub slot_secs: i64,
    /// Runs of battery-idle, PV-free slots of at least this length may become
    /// `Sleep` (inverters off). 0 disables sleep.
    pub sleep_min_slots: u32,
    /// The inverters' standby draw (W) while they run. Slots that cannot
    /// sleep burn this for nothing; built-in planners value it at the slot's
    /// import price so micro-arbitrage below the awake cost loses to Sleep.
    /// 0 keeps the legacy behaviour (standby not priced).
    #[serde(default)]
    pub idle_cost_w: f64,

    /// Recent history, for planners that learn (may be empty). The host
    /// passes what `history.jsonl` keeps.
    #[serde(default)]
    pub history: Vec<Sample>,

    /// First slot start whose price is an estimate (tomorrow extrapolated)
    /// rather than a published day-ahead price. None = all published.
    #[serde(default)]
    pub estimated_from: Option<i64>,
    /// PV forecast before the host's learned calibration (`pv` is after it),
    /// for planners that calibrate PV themselves. Same shape as `pv`.
    #[serde(default)]
    pub pv_raw: Vec<(i64, f64)>,
    /// Location and PV strings, when PV is configured.
    #[serde(default)]
    pub site: Option<Site>,
    /// A directory private to this planner id where it may keep learned
    /// state between calls. The host creates it; None when it has no
    /// writable state directory.
    #[serde(default)]
    pub state_dir: Option<String>,
    /// This planner's settings (see `Planner::settings`), checked by
    /// `resolve_settings`: every declared key is present.
    #[serde(default)]
    pub settings: Settings,
}

/// Errors a planner may return. The host falls back to the greedy planner when
/// a planner fails, so these never stop the control loop.
#[derive(Clone, Debug)]
pub struct PlannerError(pub String);

impl std::fmt::Display for PlannerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for PlannerError {}
impl From<String> for PlannerError {
    fn from(s: String) -> Self {
        PlannerError(s)
    }
}
impl From<&str> for PlannerError {
    fn from(s: &str) -> Self {
        PlannerError(s.to_string())
    }
}

/// A pluggable planning model.
pub trait Planner: Send + Sync {
    /// Stable id used in config and the HTTP API, e.g. "greedy", "dp".
    fn id(&self) -> &'static str;
    /// Human-readable label for the UI.
    fn label(&self) -> &'static str;
    /// One or two plain sentences for the Plan tab: what this planner does
    /// and when to choose it. Empty by default (the UI then says so).
    fn description(&self) -> &'static str {
        ""
    }
    /// Build a plan from the inputs. Must be pure: no hardware side effects.
    fn plan(&self, input: &PlannerInput) -> Result<Plan, PlannerError>;
    /// Settings the user may change for this planner. The host shows them in
    /// Settings when this planner is selected and passes the values in
    /// `PlannerInput::settings`. None by default.
    fn settings(&self) -> Vec<SettingSpec> {
        Vec::new()
    }
}

/// Why a returned `Plan` was rejected by the host.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    /// No slots at all.
    Empty,
    /// Slots are not time-ordered.
    Unordered,
    /// A slot's power exceeds the configured limits (+ small tolerance).
    OverLimit { slot: usize, w: f64 },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::Empty => write!(f, "plan has no slots"),
            PlanError::Unordered => write!(f, "plan slots are not time-ordered"),
            PlanError::OverLimit { slot, w } => {
                write!(f, "slot {slot} power {w:.0} W exceeds limits")
            }
        }
    }
}

/// Validate a plan before the host will apply it. Checks the cheap invariants a
/// buggy planner most often breaks: non-empty, ordered, within power limits.
/// The SOC-floor defence still happens in the host's policy engine — this is a
/// first line of defence, not the last.
pub fn validate(plan: &Plan, input: &PlannerInput) -> Result<(), PlanError> {
    if plan.slots.is_empty() {
        return Err(PlanError::Empty);
    }
    // 10 % tolerance for rounding in the planner's own discretisation.
    let charge_cap = input.charge_limit_w.max(0.0) * 1.1 + 1.0;
    let discharge_cap = input.discharge_limit_w.max(0.0) * 1.1 + 1.0;
    let mut prev = i64::MIN;
    for (i, s) in plan.slots.iter().enumerate() {
        if s.start <= prev && prev != i64::MIN {
            return Err(PlanError::Unordered);
        }
        prev = s.start;
        let w = s.power_w;
        if w > charge_cap || -w > discharge_cap {
            return Err(PlanError::OverLimit { slot: i, w });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> PlannerInput {
        PlannerInput {
            prices: vec![(0, 0.2, 0.2), (900, 0.3, 0.3)],
            pv: vec![],
            load: vec![],
            load_now_w: 400.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            reserve_percent: 20.0,
            reserve_margin_percent: 3.0,
            max_soc_percent: 95.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.03,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            sell_from_battery: false,
            pv_routing: false,
            forced_idle: vec![],
            forced: vec![],
            ev_slots: vec![],
            balancing: vec![],
            now: 0,
            slot_secs: 900,
            sleep_min_slots: 0,
            idle_cost_w: 0.0,
            history: vec![],
            estimated_from: None,
            pv_raw: vec![],
            site: None,
            state_dir: None,
            settings: Settings::new(),
        }
    }

    fn slot(start: i64, w: f64) -> PlanSlot {
        PlanSlot {
            start,
            power_w: w,
            ..Default::default()
        }
    }

    #[test]
    fn empty_plan_is_rejected() {
        let p = Plan::default();
        assert_eq!(validate(&p, &input()), Err(PlanError::Empty));
    }

    #[test]
    fn ordered_within_limits_is_ok() {
        let p = Plan {
            slots: vec![slot(0, 3000.0), slot(900, -3000.0)],
            ..Default::default()
        };
        assert!(validate(&p, &input()).is_ok());
    }

    #[test]
    fn over_limit_is_rejected() {
        let p = Plan {
            slots: vec![slot(0, 9000.0)],
            ..Default::default()
        };
        assert!(matches!(
            validate(&p, &input()),
            Err(PlanError::OverLimit { .. })
        ));
    }

    #[test]
    fn unordered_is_rejected() {
        let p = Plan {
            slots: vec![slot(900, 0.0), slot(0, 0.0)],
            ..Default::default()
        };
        assert_eq!(validate(&p, &input()), Err(PlanError::Unordered));
    }

    #[test]
    fn input_without_the_newer_fields_still_parses() {
        // A sidecar or caller written before estimated_from/pv_raw/site/
        // state_dir existed must keep working.
        let mut v = serde_json::to_value(input()).unwrap();
        let o = v.as_object_mut().unwrap();
        for k in [
            "estimated_from",
            "pv_raw",
            "site",
            "state_dir",
            "history",
            "settings",
            "balancing",
        ] {
            o.remove(k);
        }
        let back: PlannerInput = serde_json::from_value(v).unwrap();
        assert!(back.estimated_from.is_none() && back.pv_raw.is_empty());
        assert!(back.site.is_none() && back.state_dir.is_none());
        assert!(back.settings.is_empty());
        assert!(back.balancing.is_empty());
    }

    fn specs() -> Vec<SettingSpec> {
        vec![
            SettingSpec {
                key: "terminal_value".into(),
                label: "Value of energy left at the end".into(),
                help: String::new(),
                kind: SettingKind::Number,
                default: SettingValue::Number(1.0),
                unit: "x".into(),
                min: Some(0.0),
                max: Some(2.0),
                step: Some(0.1),
                options: vec![],
                advanced: true,
            },
            SettingSpec {
                key: "learn".into(),
                label: "Learn efficiency".into(),
                help: String::new(),
                kind: SettingKind::Bool,
                default: SettingValue::Bool(true),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: vec![],
                advanced: false,
            },
            SettingSpec {
                key: "season".into(),
                label: "Season".into(),
                help: String::new(),
                kind: SettingKind::Choice,
                default: SettingValue::Text("auto".into()),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: vec![
                    SettingOption {
                        value: "auto".into(),
                        label: "Automatic".into(),
                    },
                    SettingOption {
                        value: "winter".into(),
                        label: "Winter".into(),
                    },
                ],
                advanced: false,
            },
        ]
    }

    #[test]
    fn settings_fall_back_to_defaults() {
        let r = resolve_settings(&specs(), None);
        assert_eq!(r.len(), 3);
        assert_eq!(r["terminal_value"], SettingValue::Number(1.0));
        assert_eq!(r["learn"], SettingValue::Bool(true));
        assert_eq!(r["season"], SettingValue::Text("auto".into()));
    }

    #[test]
    fn stored_settings_are_checked() {
        let stored: Settings = serde_json::from_str(
            r#"{"terminal_value": 5, "learn": "yes", "season": "winter", "old_key": 1}"#,
        )
        .unwrap();
        let r = resolve_settings(&specs(), Some(&stored));
        assert_eq!(
            r["terminal_value"],
            SettingValue::Number(2.0),
            "clamped to max"
        );
        assert_eq!(r["learn"], SettingValue::Bool(true), "wrong kind: default");
        assert_eq!(r["season"], SettingValue::Text("winter".into()));
        assert!(!r.contains_key("old_key"), "undeclared keys are dropped");

        let stored: Settings =
            serde_json::from_str(r#"{"season": "summer", "learn": false}"#).unwrap();
        let r = resolve_settings(&specs(), Some(&stored));
        assert_eq!(
            r["season"],
            SettingValue::Text("auto".into()),
            "not an option: default"
        );
        assert_eq!(r["learn"], SettingValue::Bool(false));
    }

    #[test]
    fn setting_specs_roundtrip_as_flat_json() {
        let v = serde_json::to_value(specs()).unwrap();
        assert_eq!(v[0]["kind"], "number");
        assert_eq!(v[0]["max"], 2.0);
        assert!(v[1].get("min").is_none(), "unset bounds are left out");
        assert_eq!(v[2]["options"][1]["value"], "winter");
        let back: Vec<SettingSpec> = serde_json::from_value(v).unwrap();
        assert_eq!(back, specs());
    }

    #[test]
    fn site_roundtrips() {
        let mut i = input();
        i.site = Some(Site {
            latitude: 55.34,
            longitude: 10.27,
            pv_strings: vec![PvString {
                kwp: 8.75,
                tilt_deg: 27.0,
                azimuth_deg: 173.0,
            }],
        });
        let back: PlannerInput = serde_json::from_str(&serde_json::to_string(&i).unwrap()).unwrap();
        assert_eq!(back.site.unwrap().pv_strings[0].azimuth_deg, 173.0);
    }

    #[test]
    fn json_roundtrips() {
        let p = Plan {
            slots: vec![slot(0, 1000.0)],
            now_power_w: 1000,
            reason: "x".into(),
            ..Default::default()
        };
        let s = serde_json::to_string(&p).unwrap();
        let back: Plan = serde_json::from_str(&s).unwrap();
        assert_eq!(back.slots.len(), 1);
        assert_eq!(back.now_power_w, 1000);
    }
}
