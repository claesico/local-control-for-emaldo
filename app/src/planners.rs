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

use std::cell::Cell;
use std::sync::{Arc, Mutex, TryLockError};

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
        // Local price-only emulation of the phone app's default plan. Replaces
        // the old cloud-fetched "Emaldo cloud" planner (no login needed).
        Entry {
            id: crate::phone_planner::PLANNER_ID,
            label: "Phone",
            order: 4,
            make: || Arc::new(crate::phone_planner::PhonePlanner),
        },
        // Local translation of the stock on-battery price-tracking planner.
        Entry {
            id: crate::vendor_planner::PLANNER_ID,
            label: "Vendor",
            order: 5,
            make: || Arc::new(crate::vendor_planner::VendorPlanner),
        },
    ];
    // --- third-party models (feature-gated) -------------------------------
    #[cfg(feature = "pendulum")]
    v.push(Entry {
        id: pendulum_planner::lce::ID,
        label: "Pendulum (DP + sleep)",
        order: 10,
        make: || Arc::new(PendulumAdapter),
    });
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
    #[cfg(test)]
    v.push(Entry {
        id: "test-panic",
        label: "Test (panic)",
        order: 99,
        make: || Arc::new(tests::PanicPlanner),
    });
    #[cfg(test)]
    v.push(Entry {
        id: "test-concurrency",
        label: "Test (concurrency)",
        order: 99,
        make: || Arc::new(tests::ConcurrencyPlanner),
    });
    v.sort_by_key(|e| e.order);
    v
}

/// Legacy planner id alias: configurations that still name the retired
/// `"emaldo"` cloud-table planner are mapped to the local `"phone"` planner.
/// `"emaldo"` is intentionally NOT in `registry()`, so the UI only lists Phone.
fn canonical_id(id: &str) -> &str {
    if id == "emaldo" {
        "phone"
    } else {
        id
    }
}

/// Look up a planner by id. Returns `None` for unknown ids (the caller then
/// falls back to greedy).
pub fn make_planner(id: &str) -> Option<Arc<dyn api::Planner>> {
    let id = canonical_id(id);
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
    let id = canonical_id(id);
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

/// Host adapter around `pendulum_planner` that fills `PlanSlot::sell_w` from
/// `pendulum`'s own optimal-path grid-export flows (`pendulum-planner` 0.1.1's
/// `lce` bridge uses `api::PlanSlot { ..Default::default() }`, leaving
/// `sell_w` at `None`, which makes the host treat every discharge as fixed
/// grid-sale power whenever `sell_from_battery` is true — spilling surplus
/// onto the grid instead of covering the house).
///
/// Mirrors `src/dp.rs`'s convention: a discharge is house-covering (`Some(0.0)`)
/// unless its planned grid export exceeds the `50 W` deadband, in which case
/// `Some(export_w)` marks a real planned sale. Every other plan field is
/// identical to `pendulum_planner::lce::PendulumPlanner`.
#[cfg(feature = "pendulum")]
struct PendulumAdapter;

#[cfg(feature = "pendulum")]
impl api::Planner for PendulumAdapter {
    fn id(&self) -> &'static str {
        pendulum_planner::lce::PendulumPlanner.id()
    }

    fn label(&self) -> &'static str {
        pendulum_planner::lce::PendulumPlanner.label()
    }

    fn description(&self) -> &'static str {
        pendulum_planner::lce::PendulumPlanner.description()
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        let inputs = pendulum_planner::lce::inputs(input);
        let slot_secs = inputs.slot_secs.max(1);
        let slot_h = slot_secs as f64 / 3600.0;
        let internal = pendulum_planner::plan(&inputs).ok_or_else(|| {
            api::PlannerError("pendulum: no plan (no prices for the horizon)".into())
        })?;
        let sell_w_per_slot: Vec<Option<f64>> = internal
            .slots
            .iter()
            .map(|s| {
                if s.intent == pendulum_planner::Intent::Discharge && s.power_w < 0.0 {
                    let export_w = s.export_wh.max(0.0) / slot_h;
                    Some(if export_w > 50.0 { export_w } else { 0.0 })
                } else {
                    None
                }
            })
            .collect();
        let mut out = pendulum_planner::lce::to_api(internal);
        // Same balancing annotation as `pendulum_planner::lce::annotate`.
        for s in &mut out.slots {
            for w in input
                .balancing
                .iter()
                .filter(|w| w.start < s.start + slot_secs && s.start < w.end)
            {
                let hours = (w.end.min(s.start + slot_secs) - w.start.max(s.start)) as f64 / 3600.0;
                let (up, down) = (w.up_power_w.max(0.0), w.down_power_w.max(0.0));
                s.reserved_up_w = Some(s.reserved_up_w.unwrap_or(0.0).max(up));
                s.reserved_down_w = Some(s.reserved_down_w.unwrap_or(0.0).max(down));
                let fixed_kw = w.fixed_power_w.map_or(0.0, |f| f64::from(f).abs() / 1000.0);
                s.balancing_revenue_eur += hours
                    * (up.max(down) / 1000.0 * w.capacity_eur_per_kw_h.max(0.0)
                        + fixed_kw * w.energy_eur_per_kwh.max(0.0));
            }
        }
        out.balancing_revenue_eur = out.slots.iter().map(|s| s.balancing_revenue_eur).sum();
        for (slot, sw) in out.slots.iter_mut().zip(sell_w_per_slot) {
            slot.sell_w = sw;
        }
        Ok(out)
    }

    fn settings(&self) -> Vec<api::SettingSpec> {
        pendulum_planner::lce::PendulumPlanner.settings()
    }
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
                sell_w: s.sell_w,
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
                sell_w: s.sell_w,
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

/// External planners run one at a time inside the driver process. Policy runs
/// wait for the lock; HTTP previews take it with `try_lock` (`with_preview_lock`)
/// so concurrent web requests never stack planner CPU work on the single-core
/// module. Plugin memory is bounded upstream (Pendulum 0.1.1), and this lock
/// also prevents concurrent solver allocations in general.
static EXTERNAL_RUN_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    /// True on a thread that already holds `EXTERNAL_RUN_LOCK` via
    /// `with_preview_lock`, so `run` inside a preview does not self-deadlock.
    static HOLDS_RUN_LOCK: Cell<bool> = const { Cell::new(false) };
}

/// Returned immediately by `with_preview_lock` when another planner run holds
/// the single-flight lock. Callers translate this to an HTTP 409 "busy"
/// response instead of queueing CPU work.
#[derive(Debug)]
pub(crate) struct PlannerBusy;

struct ResetRunLockFlag(bool);
impl Drop for ResetRunLockFlag {
    fn drop(&mut self) {
        HOLDS_RUN_LOCK.with(|c| c.set(self.0));
    }
}

/// Run `f` with the external-planner single-flight lock held, without waiting
/// if another planner run is active. Re-entrant `run` calls on the same thread
/// reuse the held lock (tracked by `HOLDS_RUN_LOCK`).
pub(crate) fn with_preview_lock<T>(f: impl FnOnce() -> T) -> Result<T, PlannerBusy> {
    let guard = match EXTERNAL_RUN_LOCK.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(PlannerBusy),
    };
    let prev = HOLDS_RUN_LOCK.with(|c| c.replace(true));
    let _reset = ResetRunLockFlag(prev);
    let out = f();
    drop(guard);
    Ok(out)
}

/// Run a planner by id with single-flight serialisation, panic containment and
/// greedy fallback: unknown, missing, erroring, panicking or invalid plugin
/// plans fall back to greedy. Returns the plan and the id actually used
/// ("greedy" on fallback) so callers can report it.
pub fn run(planner_id: &str, input: &api::PlannerInput) -> (crate::optimizer::Plan, &'static str) {
    if HOLDS_RUN_LOCK.with(|c| c.get()) {
        return run_locked(planner_id, input);
    }
    let _guard = EXTERNAL_RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    run_locked(planner_id, input)
}

fn run_locked(
    planner_id: &str,
    input: &api::PlannerInput,
) -> (crate::optimizer::Plan, &'static str) {
    let planner_id = canonical_id(planner_id);
    let chosen: Option<Arc<dyn api::Planner>> = if is_sidecar(planner_id) {
        Some(Arc::new(SidecarPlanner::new(planner_id)))
    } else {
        make_planner(planner_id)
    };
    match chosen {
        Some(p) => {
            // A third-party planner must not be able to unwind through the
            // policy thread (which would silently kill optimisation while the
            // process stays up, so systemd never restarts it).
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.plan(input)));
            match attempt {
                Ok(Ok(plan)) => match api::validate(&plan, input) {
                    Ok(()) => return (from_api_plan(plan), p.id()),
                    Err(e) => eprintln!(
                        "planner {planner_id} returned an invalid plan ({e}); using greedy"
                    ),
                },
                Ok(Err(e)) => eprintln!("planner {planner_id} failed ({e}); using greedy"),
                Err(payload) => {
                    let detail = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("non-string panic payload");
                    eprintln!("planner {planner_id} panicked ({detail}); using greedy");
                }
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn api_plan_conversions_preserve_sell_w() {
        let mut api_p = GreedyPlanner.plan(&input()).unwrap();
        api_p.slots.truncate(3);
        api_p.slots[0].sell_w = Some(0.0);
        api_p.slots[1].sell_w = Some(600.0);
        api_p.slots[2].sell_w = None;
        let host_p = from_api_plan(api_p.clone());
        assert_eq!(host_p.slots[0].sell_w, Some(0.0));
        assert_eq!(host_p.slots[1].sell_w, Some(600.0));
        assert_eq!(host_p.slots[2].sell_w, None);
        let round_trip = to_api_plan(host_p);
        for (a, b) in round_trip.slots.iter().zip(api_p.slots.iter()) {
            assert_eq!(a.sell_w, b.sell_w);
        }
    }

    #[cfg(feature = "pendulum")]
    #[test]
    fn pendulum_adapter_marks_house_slots_and_preserves_plan() {
        // Case 1: sell_from_battery off and explicit load/PV=0 -> every discharge
        // is house-covering; every other plan field matches upstream PendulumPlanner.
        let mut inp = input();
        inp.now = inp.prices[0].0;
        inp.sell_from_battery = false;
        inp.pv = vec![];
        inp.load = inp.prices.iter().map(|(t, _, _)| (*t, 400.0)).collect();
        let orig = pendulum_planner::lce::PendulumPlanner.plan(&inp).unwrap();
        let got = PendulumAdapter.plan(&inp).unwrap();
        assert_eq!(got.slots.len(), orig.slots.len());
        assert_eq!(got.now_power_w, orig.now_power_w);
        assert_eq!(got.now_intent, orig.now_intent);
        assert_eq!(got.reason, orig.reason);
        assert_eq!(got.balancing_revenue_eur, orig.balancing_revenue_eur);
        assert!(
            got.slots.iter().any(|s| s.intent == api::Intent::Discharge),
            "fixture should contain discharge slots"
        );
        for (g, o) in got.slots.iter().zip(orig.slots.iter()) {
            assert_eq!(g.start, o.start);
            assert_eq!(g.intent, o.intent);
            assert_eq!(g.power_w, o.power_w);
            assert_eq!(g.price, o.price);
            assert_eq!(g.pv_w, o.pv_w);
            assert_eq!(g.estimated, o.estimated);
            if g.intent == api::Intent::Discharge {
                assert_eq!(g.sell_w, Some(0.0));
            } else {
                assert_eq!(g.sell_w, None);
            }
        }

        // Case 2: sell_from_battery on, tiny house load and rich peak export
        // prices with plenty of SoC -> intentional sales are kept marked, and
        // sell_w always matches pendulum's own per-slot export flow.
        let mut sale_inp = input();
        sale_inp.now = sale_inp.prices[0].0;
        sale_inp.sell_from_battery = true;
        sale_inp.soc = 90.0;
        sale_inp.reserve_percent = 10.0;
        sale_inp.reserve_margin_percent = 0.0;
        sale_inp.prices = sale_inp
            .prices
            .iter()
            .enumerate()
            .map(|(i, (t, _, _))| {
                if i < 16 {
                    (*t, 0.50, 0.50)
                } else {
                    (*t, 0.02, 0.02)
                }
            })
            .collect();
        sale_inp.load = sale_inp.prices.iter().map(|(t, _, _)| (*t, 50.0)).collect();
        let inputs = pendulum_planner::lce::inputs(&sale_inp);
        let internal = pendulum_planner::plan(&inputs).unwrap();
        let slot_h = inputs.slot_secs.max(1) as f64 / 3600.0;
        let got_sale = PendulumAdapter.plan(&sale_inp).unwrap();
        assert_eq!(got_sale.slots.len(), internal.slots.len());
        let mut sales_marked = 0usize;
        for (g, int_s) in got_sale.slots.iter().zip(internal.slots.iter()) {
            if g.intent == api::Intent::Discharge {
                let ew = int_s.export_wh.max(0.0) / slot_h;
                if ew > 50.0 {
                    assert_eq!(g.sell_w, Some(ew));
                    sales_marked += 1;
                } else {
                    assert_eq!(g.sell_w, Some(0.0));
                }
            } else {
                assert_eq!(g.sell_w, None);
            }
        }
        assert!(
            sales_marked > 0,
            "fixture should produce planned grid sales"
        );
    }

    pub(super) struct PanicPlanner;
    impl api::Planner for PanicPlanner {
        fn id(&self) -> &'static str {
            "test-panic"
        }
        fn label(&self) -> &'static str {
            "Test (panic)"
        }
        fn plan(&self, _input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
            panic!("intentional planner panic from unit test");
        }
    }

    static CONC_ACTIVE: AtomicUsize = AtomicUsize::new(0);
    static CONC_MAX: AtomicUsize = AtomicUsize::new(0);

    pub(super) struct ConcurrencyPlanner;
    impl api::Planner for ConcurrencyPlanner {
        fn id(&self) -> &'static str {
            "test-concurrency"
        }
        fn label(&self) -> &'static str {
            "Test (concurrency)"
        }
        fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
            let now = CONC_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
            CONC_MAX.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            CONC_ACTIVE.fetch_sub(1, Ordering::SeqCst);
            GreedyPlanner.plan(input)
        }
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

    #[cfg(feature = "pendulum")]
    #[test]
    fn pendulum_through_the_host() {
        let mut i = input();
        i.sleep_min_slots = 4;
        let (p, used) = run("pendulum", &i);
        assert_eq!((used, p.slots.len()), ("pendulum", 96));
        // A 2 kW mFRR up block for slots 80-83.
        i.balancing = vec![api::BalancingWindow {
            start: 1_000_000 + 80 * 900,
            end: 1_000_000 + 84 * 900,
            kind: "mfrr-up".into(),
            up_power_w: 2000.0,
            fixed_power_w: Some(-2000),
            min_soc_percent: 10.0,
            max_soc_percent: 95.0,
            endurance_minutes: 15,
            capacity_eur_per_kw_h: 0.1,
            ..Default::default()
        }];
        let (p, used) = run("pendulum", &i);
        assert_eq!(used, "pendulum");
        assert!(p.slots[80..84]
            .iter()
            .all(|s| (s.power_w + 2000.0).abs() < 1.0));
        assert!(p.slots[78..84]
            .iter()
            .all(|s| s.intent != crate::optimizer::Intent::Sleep));
        assert!((p.balancing_revenue_eur - 0.2).abs() < 1e-9);
    }

    #[test]
    fn a_panicking_plugin_falls_back_to_greedy_and_lock_stays_usable() {
        let inp = input();
        let (plan, used) = run("test-panic", &inp);
        assert_eq!(used, "greedy");
        assert!(!plan.slots.is_empty(), "greedy fallback produced a plan");
        // Subsequent planners still acquire the lock and run normally.
        let (_p2, used2) = run("dp", &inp);
        assert_eq!(used2, "dp");
    }

    #[test]
    fn planner_runs_are_single_flight_and_previews_never_queue() {
        CONC_ACTIVE.store(0, Ordering::SeqCst);
        CONC_MAX.store(0, Ordering::SeqCst);

        // Concurrent policy-style calls all run the plugin, but never overlap.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let (_p, used) = run("test-concurrency", &input());
                    used
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), "test-concurrency");
        }
        assert_eq!(CONC_MAX.load(Ordering::SeqCst), 1);

        // While a preview holds the lock: same-thread run is re-entrant, a
        // concurrent preview is refused without waiting on the lock, and a
        // policy run waits for the lock and completes after it is released.
        // All joins happen outside the lock so an assertion failure cannot
        // leave the test deadlocked on a still-held mutex.
        CONC_MAX.store(0, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        // Other unit tests may briefly hold the global planner lock; retry
        // acquisition instead of making this test depend on Cargo's thread
        // schedule.
        let mut lock_attempts = 0;
        let (h_preview, h_policy, preview_refused, policy_waited) = loop {
            lock_attempts += 1;
            assert!(
                lock_attempts <= 500,
                "preview lock stayed busy for 5 s ({lock_attempts} attempts)"
            );
            match with_preview_lock(|| {
                let (_p, nested_used) = run("test-concurrency", &input());
                assert_eq!(nested_used, "test-concurrency", "re-entrant run works");

                let (busy_tx, busy_rx) = std::sync::mpsc::channel();
                let h_preview = std::thread::spawn(move || {
                    let r = with_preview_lock(|| 123);
                    busy_tx.send(r.is_err()).unwrap();
                });

                let (entered_tx, entered_rx) = std::sync::mpsc::channel();
                let tx_thread = tx.clone();
                let h_policy = std::thread::spawn(move || {
                    entered_tx.send(()).unwrap();
                    let (_p, used) = run("test-concurrency", &input());
                    tx_thread.send(used).unwrap();
                });
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("policy thread started");
                std::thread::sleep(std::time::Duration::from_millis(70));
                let policy_waited = rx.try_recv().is_err();
                let preview_refused = busy_rx.recv_timeout(std::time::Duration::from_secs(2));
                (h_preview, h_policy, preview_refused, policy_waited)
            }) {
                Ok(v) => break v,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        };
        assert!(
            preview_refused.is_ok() && preview_refused.unwrap(),
            "concurrent preview returned busy instead of queueing"
        );
        assert!(
            policy_waited,
            "policy planner run waited while preview held lock"
        );
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "test-concurrency"
        );
        h_preview.join().unwrap();
        h_policy.join().unwrap();
        assert_eq!(
            CONC_MAX.load(Ordering::SeqCst),
            1,
            "never two planners at once"
        );
    }
}
