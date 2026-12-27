// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Pluggable planning models behind a single contract (`lce-planner-api`).
//
// The host builds one `PlannerInput` per replan (see `policy::build_planner_input`)
// and asks the registry for the configured planner. If it is an *external*
// model (a third-party crate registered behind a cargo feature), we call it
// through the `Planner` trait, validate the returned `Plan`, and fall back to
// the greedy planner on any error or invalid plan. The built-in planners
// (greedy, dp) keep their existing inline code paths; they are also exposed
// here as `Planner` impls so they appear in the registry and can be previewed
// and backtested like any other model.
//
// To add a model from your own repo:
//   1. depend on `lce-planner-api` and `impl Planner for YourModel`;
//   2. add it as a feature-gated optional dependency in `app/Cargo.toml`;
//   3. register it in `registry()` below (behind `#[cfg(feature = "...")]`).
// See docs/PLANNER_PLUGINS.md for the full proposal.

use std::sync::Arc;

use lce_planner_api as api;
use lce_planner_api::Planner as _;

/// Registry entry: id, label, and a constructor for a fresh instance.
pub struct Entry {
    pub id: &'static str,
    pub label: &'static str,
    /// Stable order for the UI (greedy and dp first).
    pub order: u8,
    make: fn() -> Arc<dyn api::Planner>,
}

impl Entry {
    /// The settings this planner declares.
    pub fn settings(&self) -> Vec<api::SettingSpec> {
        (self.make)().settings()
    }

    /// The planner's own description for the Plan tab.
    pub fn description(&self) -> &'static str {
        (self.make)().description()
    }
}

/// All planners the host knows about, built-in first.
pub fn registry() -> Vec<Entry> {
    let mut v = vec![
        Entry {
            id: "greedy",
            label: "Quick",
            order: 0,
            make: || Arc::new(GreedyPlanner),
        },
        Entry {
            id: "dp",
            label: "Optimal",
            order: 1,
            make: || Arc::new(DpPlanner),
        },
        Entry {
            id: "simple",
            label: "Simple",
            order: 2,
            make: || {
                Arc::new(crate::simple::SimplePlanner {
                    hold_for_later: false,
                })
            },
        },
        Entry {
            id: "patient",
            label: "Patient",
            order: 3,
            make: || {
                Arc::new(crate::simple::SimplePlanner {
                    hold_for_later: true,
                })
            },
        },
        // [vendor_cloud] seam: recorded Emaldo cloud plan as a selectable planner.
        Entry {
            id: crate::vendor_cloud::plan::PLANNER_ID,
            label: "Emaldo cloud",
            order: 4,
            make: || Arc::new(crate::vendor_cloud::plan::EmaldoCloudPlanner),
        },
    ];
    // --- third-party models (feature-gated) -------------------------------
    // Example:
    // #[cfg(feature = "planner-martin")]
    // v.push(Entry {
    //     id: "martin",
    //     label: "Martin DP",
    //     order: 10,
    //     make: || Arc::new(emaldo_plan_martin::Martin::default()),
    // });
    // ----------------------------------------------------------------------
    #[cfg(test)]
    v.push(Entry {
        id: "test-settings",
        label: "Test (settings)",
        order: 99,
        make: || Arc::new(tests::SettingsPlanner),
    });
    #[cfg(test)]
    v.push(Entry {
        id: "test-recorder",
        label: "Test (recorder)",
        order: 99,
        make: || Arc::new(InputRecorderPlanner),
    });
    v.sort_by_key(|e| e.order);
    v
}

/// Look up a planner by id. Returns `None` for unknown ids (the caller then
/// falls back to greedy).
pub fn make_planner(id: &str) -> Option<Arc<dyn api::Planner>> {
    registry()
        .into_iter()
        .find(|e| e.id == id)
        .map(|e| (e.make)())
}

/// The settings a planner declares; none for unknown ids and sidecars.
pub fn settings_for(id: &str) -> Vec<api::SettingSpec> {
    make_planner(id).map(|p| p.settings()).unwrap_or_default()
}

/// True when `id` names a registered planner.
pub fn is_registered(id: &str) -> bool {
    registry().iter().any(|e| e.id == id)
}

/// Built-in greedy planner as a `Planner` impl (delegates to `optimizer::plan`).
pub struct GreedyPlanner;

impl api::Planner for GreedyPlanner {
    fn id(&self) -> &'static str {
        "greedy"
    }
    fn label(&self) -> &'static str {
        "Quick"
    }
    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        let single: Vec<(i64, f64)> = input.prices.iter().map(|(s, imp, _)| (*s, *imp)).collect();
        let inp = crate::optimizer::Inputs {
            prices: &single,
            pv: &input.pv,
            load: &input.load,
            load_w: input.load_now_w,
            soc: input.soc,
            capacity_wh: input.capacity_wh,
            reserve_percent: input.reserve_percent,
            reserve_margin_percent: input.reserve_margin_percent,
            max_soc_percent: input.max_soc_percent,
            charge_limit_w: input.charge_limit_w,
            discharge_limit_w: input.discharge_limit_w,
            round_trip_eff: input.round_trip_eff,
            min_spread: input.min_spread,
            self_consumption_w: input.self_consumption_w,
            forced_idle: &input.forced_idle,
            forced: &input.forced,
            balancing: &input.balancing,
            estimated_from: input.estimated_from,
            sleep_min_slots: input.sleep_min_slots,
            sell_from_battery: input.sell_from_battery,
            now: input.now,
            slot_secs: input.slot_secs,
        };
        Ok(to_api_plan(crate::optimizer::plan(&inp)))
    }
}

/// Built-in DP planner as a `Planner` impl (delegates to `dp::plan`).
pub struct DpPlanner;

impl api::Planner for DpPlanner {
    fn id(&self) -> &'static str {
        "dp"
    }
    fn label(&self) -> &'static str {
        "Optimal"
    }
    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        let inp = crate::dp::Inputs {
            prices: &input.prices,
            pv: &input.pv,
            load: &input.load,
            load_w: input.load_now_w,
            soc: input.soc,
            capacity_wh: input.capacity_wh,
            reserve_percent: input.reserve_percent,
            reserve_margin_percent: input.reserve_margin_percent,
            max_soc_percent: input.max_soc_percent,
            charge_limit_w: input.charge_limit_w,
            discharge_limit_w: input.discharge_limit_w,
            round_trip_eff: input.round_trip_eff,
            min_spread: input.min_spread,
            wear_eur_per_kwh: input.wear_eur_per_kwh,
            self_consumption_w: input.self_consumption_w,
            forced_idle: &input.forced_idle,
            forced: &input.forced,
            ev_slots: &input.ev_slots,
            balancing: &input.balancing,
            sell_from_battery: input.sell_from_battery,
            estimated_from: input.estimated_from,
            now: input.now,
            slot_secs: input.slot_secs,
            sleep_min_slots: input.sleep_min_slots,
            idle_cost_w: input.idle_cost_w,
            running_w: None,
        };
        match crate::dp::plan(&inp) {
            Some(p) => Ok(to_api_plan(p)),
            None => Err(api::PlannerError("dp: no plan (missing prices)".into())),
        }
    }
}

// --- HTTP sidecar (Tier B): run a model as a local service ---------------
// A sidecar is any process that accepts `POST /plan {PlannerInput}` and
// returns `{Plan}` as JSON. It lets a model written in another language (e.g.
// a Python optimizer) plug in without being compiled into this binary. Only
// plain HTTP to a loopback/LAN address is supported — it is meant to run on
// the same box, not over the internet.

/// Test-only plugin that records the `PlannerInput` the host built for it,
/// so the policy tests can assert what a registered plugin receives.
#[cfg(test)]
pub(crate) struct RecordedPluginInput {
    pub(crate) load_now_w: f64,
    pub(crate) load: Vec<(i64, f64)>,
    pub(crate) pv_routing: bool,
}

#[cfg(test)]
pub(crate) static PLUGIN_INPUT: std::sync::Mutex<Option<RecordedPluginInput>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) struct InputRecorderPlanner;

#[cfg(test)]
impl api::Planner for InputRecorderPlanner {
    fn id(&self) -> &'static str {
        "test-recorder"
    }
    fn label(&self) -> &'static str {
        "Test (recorder)"
    }
    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        *PLUGIN_INPUT.lock().unwrap() = Some(RecordedPluginInput {
            load_now_w: input.load_now_w,
            load: input.load.clone(),
            pv_routing: input.pv_routing,
        });
        GreedyPlanner.plan(input)
    }
}

/// Take the last recorded plugin input, if any.
#[cfg(test)]
pub(crate) fn take_recorded_plugin_input() -> Option<RecordedPluginInput> {
    PLUGIN_INPUT.lock().unwrap().take()
}

pub struct SidecarPlanner {
    url: String,
}

impl SidecarPlanner {
    pub fn new(url: &str) -> Self {
        SidecarPlanner {
            url: url.to_string(),
        }
    }
}

impl api::Planner for SidecarPlanner {
    fn id(&self) -> &'static str {
        "sidecar"
    }
    fn label(&self) -> &'static str {
        "External (sidecar)"
    }
    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        let body =
            serde_json::to_vec(input).map_err(|e| api::PlannerError(format!("encode: {e}")))?;
        let text = http_post_json(&self.url, &body).map_err(api::PlannerError::from)?;
        serde_json::from_str::<api::Plan>(&text)
            .map_err(|e| api::PlannerError(format!("decode plan: {e}")))
    }
}

/// True when a planner id is a sidecar URL (e.g. "http://127.0.0.1:8099").
pub fn is_sidecar(id: &str) -> bool {
    id.starts_with("http://")
}

/// Minimal blocking HTTP/1.1 POST of a JSON body to a plain-HTTP URL. Only
/// `http://host:port/path` is supported (sidecars are local); returns the body.
fn http_post_json(url: &str, body: &[u8]) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("sidecar url must be http://…, got {url}"))?;
    let (hostport, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/plan".to_string()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>().map_err(|_| "bad port".to_string())?,
        ),
        None => (hostport.to_string(), 80),
    };
    let ip = crate::dns::resolve(&host).map_err(|e| format!("resolve {host}: {e}"))?;
    let addr = SocketAddr::new(ip, port);
    let mut sock = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes())
        .map_err(|e| format!("write head: {e}"))?;
    sock.write_all(body)
        .map_err(|e| format!("write body: {e}"))?;
    let mut resp = Vec::new();
    sock.read_to_end(&mut resp)
        .map_err(|e| format!("read: {e}"))?;
    let text = String::from_utf8_lossy(&resp);
    let (hdr, payload) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "malformed http response".to_string())?;
    let status = hdr.lines().next().unwrap_or("");
    if !status.contains(" 200") {
        return Err(format!("sidecar http: {status}"));
    }
    Ok(payload.to_string())
}

// --- conversions between the host's internal types and the API -----------

fn to_api_plan(p: crate::optimizer::Plan) -> api::Plan {
    api::Plan {
        slots: p
            .slots
            .into_iter()
            .map(|s| api::PlanSlot {
                start: s.start,
                price: s.price,
                pv_w: s.pv_w,
                intent: to_api_intent(s.intent),
                power_w: s.power_w,
                estimated: s.estimated,
                reserved_up_w: s.reserved_up_w,
                reserved_down_w: s.reserved_down_w,
                balancing_revenue_eur: s.balancing_revenue_eur,
            })
            .collect(),
        now_power_w: p.now_power_w,
        now_intent: to_api_intent(p.now_intent),
        reason: p.reason,
        est_saving_eur: p.est_saving_eur,
        balancing_revenue_eur: p.balancing_revenue_eur,
    }
}

fn from_api_plan(p: api::Plan) -> crate::optimizer::Plan {
    crate::optimizer::Plan {
        slots: p
            .slots
            .into_iter()
            .map(|s| crate::optimizer::PlanSlot {
                start: s.start,
                price: s.price,
                pv_w: s.pv_w,
                intent: from_api_intent(s.intent),
                power_w: s.power_w,
                estimated: s.estimated,
                sell_w: None,
                soc_end: None,
                reserved_up_w: s.reserved_up_w,
                reserved_down_w: s.reserved_down_w,
                balancing_revenue_eur: s.balancing_revenue_eur,
            })
            .collect(),
        now_power_w: p.now_power_w,
        now_intent: from_api_intent(p.now_intent),
        reason: p.reason,
        est_saving_eur: p.est_saving_eur,
        balancing_revenue_eur: p.balancing_revenue_eur,
        sell_eur_kwh: 0.0,
        keep_eur_kwh: 0.0,
    }
}

fn to_api_intent(i: crate::optimizer::Intent) -> api::Intent {
    match i {
        crate::optimizer::Intent::Idle => api::Intent::Idle,
        crate::optimizer::Intent::Charge => api::Intent::Charge,
        crate::optimizer::Intent::Discharge => api::Intent::Discharge,
        crate::optimizer::Intent::SelfUse => api::Intent::SelfUse,
        crate::optimizer::Intent::Hold => api::Intent::Hold,
        crate::optimizer::Intent::Sleep => api::Intent::Sleep,
    }
}

fn from_api_intent(i: api::Intent) -> crate::optimizer::Intent {
    match i {
        api::Intent::Idle => crate::optimizer::Intent::Idle,
        api::Intent::Charge => crate::optimizer::Intent::Charge,
        api::Intent::Discharge => crate::optimizer::Intent::Discharge,
        api::Intent::SelfUse => crate::optimizer::Intent::SelfUse,
        api::Intent::Hold => crate::optimizer::Intent::Hold,
        api::Intent::Sleep => crate::optimizer::Intent::Sleep,
    }
}

/// Run a planner by id with fallback: if it is unknown, missing, errors, or
/// returns an invalid plan, fall back to greedy. Returns the plan and the id
/// actually used ("greedy" on fallback) so callers can report it.
pub fn run(planner_id: &str, input: &api::PlannerInput) -> (crate::optimizer::Plan, &'static str) {
    let chosen: Option<Arc<dyn api::Planner>> = if is_sidecar(planner_id) {
        Some(Arc::new(SidecarPlanner::new(planner_id)))
    } else {
        make_planner(planner_id)
    };
    match chosen {
        Some(p) => match p.plan(input) {
            Ok(plan) => match api::validate(&plan, input) {
                Ok(()) => return (from_api_plan(plan), p.id()),
                Err(e) => {
                    eprintln!("planner {planner_id} returned an invalid plan ({e}); using greedy")
                }
            },
            Err(e) => eprintln!("planner {planner_id} failed ({e}); using greedy"),
        },
        None if planner_id != "greedy" => eprintln!("unknown planner {planner_id:?}; using greedy"),
        None => {}
    }
    // Fallback: greedy (always present in the registry).
    let g = GreedyPlanner;
    match g.plan(input) {
        Ok(plan) => (from_api_plan(plan), "greedy"),
        Err(_) => (crate::optimizer::Plan::default(), "greedy"),
    }
}

/// Mark which discharges are sales (`PlanSlot::sell_w`), as the DP does for its
/// own plans: the contract has no such field, and with selling on an unmarked
/// discharge keeps its planned power instead of following the house
/// (`policy::covers_house`), so it exports or imports the forecast error.
pub fn mark_sales(plan: &mut crate::optimizer::Plan, input: &api::PlannerInput) {
    for s in &mut plan.slots {
        let load = crate::dp::nearest(&input.load, s.start, input.load_now_w).max(0.0);
        let pv = crate::dp::nearest(&input.pv, s.start, 0.0).max(0.0);
        let beyond = -s.power_w - (load - pv).max(0.0);
        let sale = s.power_w < 0.0 && beyond > 50.0;
        s.sell_w = Some(if sale { beyond } else { 0.0 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_discharge_sized_to_the_house_is_not_a_sale() {
        let mut i = input();
        i.load = i.prices.iter().map(|p| (p.0, 1500.0)).collect();
        i.pv = i.prices.iter().map(|p| (p.0, 500.0)).collect();
        let slot = |k: usize, power_w: f64| crate::optimizer::PlanSlot {
            start: i.prices[k].0,
            power_w,
            ..Default::default()
        };
        let mut plan = crate::optimizer::Plan {
            slots: vec![slot(0, -1000.0), slot(1, -5000.0), slot(2, 3000.0)],
            ..Default::default()
        };
        mark_sales(&mut plan, &i);
        let sold: Vec<_> = plan.slots.iter().map(|s| s.sell_w).collect();
        assert_eq!(sold, [Some(0.0), Some(4000.0), Some(0.0)]);
    }

    fn input() -> api::PlannerInput {
        api::PlannerInput {
            prices: (0..96)
                .map(|i| {
                    let p = if i < 32 {
                        0.10
                    } else if i < 64 {
                        0.40
                    } else {
                        0.15
                    };
                    (1_000_000 + i as i64 * 900, p, p)
                })
                .collect(),
            pv: vec![],
            load: vec![],
            load_now_w: 500.0,
            soc: 50.0,
            capacity_wh: 15000.0,
            reserve_percent: 10.0,
            reserve_margin_percent: 2.0,
            max_soc_percent: 100.0,
            charge_limit_w: 3000.0,
            discharge_limit_w: 3000.0,
            round_trip_eff: 0.9,
            min_spread: 0.0,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 0.0,
            sell_from_battery: true,
            pv_routing: false,
            forced_idle: vec![],
            forced: vec![],
            ev_slots: vec![],
            balancing: vec![],
            now: 1_000_000,
            slot_secs: 900,
            sleep_min_slots: 0,
            idle_cost_w: 0.0,
            history: vec![],
            estimated_from: None,
            pv_raw: vec![],
            site: None,
            state_dir: None,
            settings: Default::default(),
        }
    }

    /// Greedy with one declared setting, echoed in the reason.
    pub(super) struct SettingsPlanner;

    impl api::Planner for SettingsPlanner {
        fn id(&self) -> &'static str {
            "test-settings"
        }
        fn label(&self) -> &'static str {
            "Test (settings)"
        }
        fn description(&self) -> &'static str {
            "Greedy with one setting, for the tests."
        }
        fn settings(&self) -> Vec<api::SettingSpec> {
            vec![api::SettingSpec {
                key: "terminal_value".into(),
                label: "Value of energy left at the end".into(),
                help: String::new(),
                kind: api::SettingKind::Number,
                default: api::SettingValue::Number(1.0),
                unit: "x".into(),
                min: Some(0.0),
                max: Some(2.0),
                step: Some(0.1),
                options: vec![],
                advanced: true,
            }]
        }
        fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
            let mut p = GreedyPlanner.plan(input)?;
            p.reason = format!("terminal_value={:?}", input.settings.get("terminal_value"));
            Ok(p)
        }
    }

    #[test]
    fn settings_come_from_the_registered_planner() {
        assert!(settings_for("greedy").is_empty() && settings_for("dp").is_empty());
        assert!(settings_for("http://127.0.0.1:8099").is_empty());
        assert!(settings_for("does-not-exist").is_empty());
        assert_eq!(settings_for("test-settings")[0].key, "terminal_value");
    }

    #[test]
    fn a_planner_describes_itself_through_the_registry() {
        let reg = registry();
        let get = |id: &str| reg.iter().find(|e| e.id == id).unwrap().description();
        assert_eq!(
            get("test-settings"),
            "Greedy with one setting, for the tests."
        );
        // The built-ins are explained by the page itself.
        assert_eq!(get("greedy"), "");
    }

    #[test]
    fn registry_has_builtins() {
        let ids: Vec<_> = registry().iter().map(|e| e.id).collect();
        assert!(ids.contains(&"greedy"));
        assert!(ids.contains(&"dp"));
    }

    #[test]
    fn greedy_and_dp_produce_plans_via_trait() {
        let inp = input();
        let g = GreedyPlanner.plan(&inp).expect("greedy");
        let d = DpPlanner.plan(&inp).expect("dp");
        assert!(!g.slots.is_empty());
        assert!(!d.slots.is_empty());
        assert!(api::validate(&g, &inp).is_ok());
        assert!(api::validate(&d, &inp).is_ok());
    }

    #[test]
    fn unknown_planner_falls_back_to_greedy() {
        let inp = input();
        let (plan, used) = run("does-not-exist", &inp);
        assert_eq!(used, "greedy");
        assert!(!plan.slots.is_empty());
    }

    #[test]
    fn known_planner_reports_itself() {
        let inp = input();
        let (_plan, used) = run("dp", &inp);
        assert_eq!(used, "dp");
    }
}
