// SPDX-License-Identifier: GPL-3.0-only
//
// JSON command handlers for grid rewards. Called from `commands::dispatch`
// (shared by MQTT `cmd/#` and REST `POST /api/v1/cmd`). Accepts both lce's
// `gridrewards_*` verbs and the vendor's schedule verbs (`set_fcr_schedule`,
// `set_complex_fcr_schedule`, `set_mfrr_schedule`, `set_mfrr_eam_schedule`,
// `del_fcr_tasks`, plus the `set_fcr_complex_schedule` alias) so existing
// controllers and the vendor MQTT `down/cmd` watch can target `lce` directly.

use serde_json::{json, Value};

use crate::config::Store as ConfigStore;
use crate::control::Controller;
use crate::gridrewards::fcr::TestWaveform;
use crate::gridrewards::prequal::PrequalRun;
use crate::gridrewards::store::TaskStore;
use crate::gridrewards::types::{FcrKind, Preparation, RewardMode, Task};
use crate::telemetry::{now_unix, Store as TelemStore};

pub fn handles(cmd: &str) -> bool {
    matches!(
        cmd,
        "gridrewards_configure"
            | "gridrewards_pause"
            | "gridrewards_resume"
            | "gridrewards_task_add"
            | "gridrewards_task_cancel"
            | "gridrewards_clear_finished"
            | "gridrewards_prequal_start"
            | "gridrewards_prequal_stop"
            | "gridrewards_benchmark"
            | "gridrewards_uplink_test"
            | "set_fcr_schedule"
            | "set_complex_fcr_schedule"
            | "set_fcr_complex_schedule"
            | "set_mfrr_schedule"
            | "set_mfrr_eam_schedule"
            | "del_fcr_tasks"
    )
}

/// Result of a vendor schedule command: human summary plus the task IDs it
/// affected (for the stock-shaped MQTT `task_ids` response field).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskOutcome {
    pub message: String,
    pub task_ids: Vec<String>,
}

/// Vendor schedule verbs (not local `gridrewards_*` management verbs) handled
/// with vendor lifecycle semantics (`kind=0` stop, `force`, `task_ids`).
pub fn is_vendor_schedule_verb(cmd: &str) -> bool {
    matches!(
        cmd,
        "set_fcr_schedule"
            | "set_complex_fcr_schedule"
            | "set_fcr_complex_schedule"
            | "set_mfrr_schedule"
            | "set_mfrr_eam_schedule"
            | "del_fcr_tasks"
    )
}

pub fn dispatch(
    cmd: &str,
    args: &Value,
    store: &TaskStore,
    cfg: &ConfigStore,
    ctrl: &Controller,
    telem: &TelemStore,
) -> Result<String, String> {
    if is_vendor_schedule_verb(cmd) {
        return dispatch_vendor(cmd, args, store).map(|o| o.message);
    }
    let payload = args
        .get("payload")
        .filter(|p| p.is_object())
        .unwrap_or(args);
    match cmd {
        "gridrewards_configure" => configure(payload, cfg),
        "gridrewards_prequal_start" => prequal_start(payload, store, cfg, telem),
        "gridrewards_prequal_stop" => prequal_stop(store, cfg),
        "gridrewards_benchmark" => benchmark(payload, cfg, ctrl, telem),
        "gridrewards_uplink_test" => {
            let c = cfg.get();
            let dev_id = crate::util::device_id(&cfg.dir());
            crate::gridrewards::uplink::send_test(&c.gridrewards.uplink, &dev_id)
                .map(|_| "uplink test delivered (2xx)".to_string())
        }
        "gridrewards_pause" => {
            let p = match payload {
                Value::Bool(b) => *b,
                Value::String(s) => !matches!(s.as_str(), "off" | "false" | "0" | "resume"),
                Value::Object(_) => payload["paused"].as_bool().unwrap_or(true),
                _ => true,
            };
            set_paused(p, cfg)
        }
        "gridrewards_resume" => set_paused(false, cfg),
        "gridrewards_task_cancel" => {
            let ids = task_ids(payload);
            if ids.is_empty() {
                return Err("missing task id".into());
            }
            let now = now_unix() as i64;
            let mut removed = 0;
            for id in &ids {
                if store.cancel(id, now)? {
                    removed += 1;
                }
            }
            store.set_directive(None);
            Ok(format!("cancelled {removed} balancing task(s)"))
        }
        "gridrewards_clear_finished" => {
            let now = now_unix() as i64;
            let n = store.prune_finished(now, 0)?;
            Ok(format!("cleared {n} finished task(s)"))
        }
        "gridrewards_task_add" => {
            let t = parse_task(payload, None)?;
            insert_task(store, t)
        }
        other => Err(format!("unknown gridrewards command {other:?}")),
    }
}

/// Vendor schedule dispatch used by both `dispatch` (via `commands::dispatch`
/// from MQTT/REST/E2E `cloudr`) and `vendor_cloud::mqtt_watch` (which needs the
/// affected task IDs for the `iot/<id>/up/resp/<verb>` ACK without parsing
/// message strings).
pub fn dispatch_vendor(cmd: &str, args: &Value, store: &TaskStore) -> Result<TaskOutcome, String> {
    let payload = args
        .get("payload")
        .filter(|p| p.is_object())
        .unwrap_or(args);
    match cmd {
        "del_fcr_tasks" => {
            // Kept for existing controllers and E2E `cloudr`; stock 2.36.8
            // `CmdDomain.Register` does not register `del_fcr_tasks` on MQTT
            // `down/cmd` (stock MQTT stops use `kind=0`).
            let ids = task_ids(payload);
            if ids.is_empty() {
                return Err("missing task id".into());
            }
            let now = now_unix() as i64;
            let mut removed = 0;
            let mut cancelled_ids = Vec::new();
            for id in &ids {
                if store.cancel(id, now)? {
                    removed += 1;
                    cancelled_ids.push(id.clone());
                }
            }
            store.set_directive(None);
            Ok(TaskOutcome {
                message: format!("cancelled {removed} balancing task(s)"),
                task_ids: cancelled_ids,
            })
        }
        "set_fcr_schedule" | "set_mfrr_schedule" | "set_mfrr_eam_schedule" => {
            // `kind=0` (FcrKind::Off) cancels by `id` before power/duration
            // validation: verified in firmware 2.36.8 `fcrctrl.(*ctrl).SetSchedule`
            // (`0x7dba84` Kind==0 -> `0x7dbb38` `(*ctrl).abort(ID)`), `SetMfrrSchedule`
            // (`0x7dc56c` -> `0x7dc660` `abort(ID)`) and `SetMfrrEamSchedule`
            // (`0x7dcfd0` -> `0x7dd300` `abort(ID)`); `abort` (`0x7dd398`) -> `abortTask`
            // (`0x7dd460`) -> task-store `Abort([]string{ID})`.
            if let Ok(kind) = parse_kind(&payload["kind"], None) {
                if kind == FcrKind::Off {
                    return stop_vendor_task(payload, store);
                }
            }
            let t = if cmd == "set_mfrr_eam_schedule" {
                parse_eam_task(payload)?
            } else {
                let kind_hint = match cmd {
                    "set_mfrr_schedule" => Some(true),
                    _ => None, // stock SetSchedule accepts 0..=3, 11, 12, 100
                };
                parse_task(payload, kind_hint)?
            };
            let force = pick_bool(payload, &["force"]).unwrap_or(false);
            let id = t.id.clone();
            insert_task_opts(store, t, force).map(|message| TaskOutcome {
                message,
                task_ids: vec![id],
            })
        }
        "set_complex_fcr_schedule" | "set_fcr_complex_schedule" => {
            let t = parse_complex_task(payload)?;
            let force = pick_bool(payload, &["force"]).unwrap_or(false);
            let id = t.id.clone();
            insert_task_opts(store, t, force).map(|message| TaskOutcome {
                message,
                task_ids: vec![id],
            })
        }
        other => Err(format!("unknown gridrewards command {other:?}")),
    }
}

fn set_paused(paused: bool, cfg: &ConfigStore) -> Result<String, String> {
    let mut c = cfg.get();
    c.gridrewards.paused = paused;
    cfg.save(&c)?;
    Ok(if paused {
        "grid rewards paused".into()
    } else {
        "grid rewards resumed".into()
    })
}

fn configure(args: &Value, cfg: &ConfigStore) -> Result<String, String> {
    let mut c = cfg.get();
    let enabled = c.vendor_cloud.enabled;
    let g = &mut c.gridrewards;
    if let Some(v) = args["paused"].as_bool() {
        g.paused = v;
    }
    if let Some(v) = args["reward_mode"].as_str() {
        g.reward_mode = match v {
            "traditional" => RewardMode::Traditional,
            "ai" => RewardMode::Ai,
            other => return Err(format!("invalid reward_mode {other:?} (traditional|ai)")),
        };
    }
    if let Some(v) = args["max_power_w"].as_i64() {
        g.max_power_w = v.clamp(0, crate::config::MAX_BATTERY_POWER_W as i64) as i32;
    }
    if let Some(v) = args["preempt_ev"].as_bool() {
        g.preempt_ev = v;
    }
    if let Some(v) = args["allow_fast_fcr"].as_bool() {
        g.allow_fast_fcr = v;
    }
    if let Some(v) = args["prepare_lead_secs"].as_u64() {
        g.prepare_lead_secs = v as u32;
    }
    if let Some(v) = args["fcr_deadband_hz"].as_f64() {
        g.fcr_deadband_hz = v;
    }
    if let Some(v) = args["soc_margin_percent"].as_f64() {
        g.ler.soc_margin_percent = v;
    }
    if let Some(v) = args["min_endurance_minutes"].as_u64() {
        g.ler.min_endurance_minutes = v as u32;
    }
    if let Some(v) = args["prep_enabled"].as_bool() {
        g.preparation.enabled = v;
    }
    if let Some(v) = args["prep_upper_percent"].as_f64() {
        g.preparation.upper_percent = v;
    }
    if let Some(v) = args["prep_lower_percent"].as_f64() {
        g.preparation.lower_percent = v;
    }
    // Fast FCR tuning + prequalification tolerances.
    if let Some(v) = args["fast_tick_ms"].as_u64() {
        g.fast_tick_ms = v;
    }
    if let Some(v) = args["fcr_hysteresis_hz"].as_f64() {
        g.fcr_hysteresis_hz = v;
    }
    if let Some(v) = args["fcr_dither_w"].as_i64() {
        g.fcr_dither_w = v as i32;
    }
    if let Some(v) = args["prequal_max_rise_secs"].as_f64() {
        g.prequal.max_rise_secs = v;
    }
    if let Some(v) = args["prequal_max_steady_error_percent"].as_f64() {
        g.prequal.max_steady_error_percent = v;
    }
    // Aggregator contract prices + settlement uplink.
    if let Some(v) = args["fcr_capacity_eur_per_kw_h"].as_f64() {
        g.pricing.fcr_capacity_eur_per_kw_h = v;
    }
    if let Some(v) = args["fcr_energy_eur_per_kwh"].as_f64() {
        g.pricing.fcr_energy_eur_per_kwh = v;
    }
    if let Some(v) = args["mfrr_capacity_eur_per_kw_h"].as_f64() {
        g.pricing.mfrr_capacity_eur_per_kw_h = v;
    }
    if let Some(v) = args["mfrr_energy_eur_per_kwh"].as_f64() {
        g.pricing.mfrr_energy_eur_per_kwh = v;
    }
    if let Some(v) = args["expected_fcr_throughput_w"].as_f64() {
        g.pricing.expected_fcr_throughput_w = v;
    }
    if let Some(v) = args["uplink_enabled"].as_bool() {
        g.uplink.enabled = v;
    }
    if let Some(v) = args["uplink_url"].as_str() {
        g.uplink.url = v.trim().to_string();
    }
    if let Some(v) = args["uplink_bearer_token"].as_str() {
        if v != "********" {
            g.uplink.bearer_token = v.to_string();
        }
    }
    if let Some(v) = args["uplink_tls_insecure"].as_bool() {
        g.uplink.tls_insecure = v;
    }
    if let Some(v) = args["uplink_interval_secs"].as_u64() {
        g.uplink.interval_secs = v;
    }
    if let Some(v) = args["uplink_send_on_complete"].as_bool() {
        g.uplink.send_on_complete = v;
    }
    g.clamp();
    let summary = format!(
        "grid rewards {} (mode={:?}, paused={}, max_power_w={})",
        if enabled { "enabled" } else { "disabled" },
        g.reward_mode,
        g.paused,
        g.max_power_w
    );
    cfg.save(&c)?;
    Ok(summary)
}

fn prequal_start(
    v: &Value,
    store: &TaskStore,
    cfg: &ConfigStore,
    telem: &TelemStore,
) -> Result<String, String> {
    let c = cfg.get();
    let g = &c.gridrewards;
    if !c.vendor_cloud.enabled {
        return Err("enable Emaldo cloud / grid rewards first".into());
    }
    let now = now_unix() as i64;
    if store.list().iter().any(|t| {
        !t.is_finished(now) && !t.aborted && now >= t.effective_activation() && now < t.end_unix
    }) {
        return Err(
            "a balancing task is currently active; prequalification never overrides paid tasks"
                .into(),
        );
    }
    if store.prequal().is_some_and(|p| p.is_running(now)) {
        return Err("a prequalification run is already active".into());
    }
    let kind = parse_kind(&v["kind"], Some(false))?;
    if !kind.is_fcr() {
        return Err(
            "prequalification requires an FCR product (fcr-n, fcr-d-up, fcr-d-down, fcr-d-complex)"
                .into(),
        );
    }
    let wv_val = &v["waveform"];
    let mut wv_obj = wv_val.clone();
    if let Some(obj) = wv_obj.as_object_mut() {
        if !obj.contains_key("waveform") {
            if let Some(t) = obj.remove("type").or_else(|| obj.remove("shape")) {
                obj.insert("waveform".into(), t);
            }
        }
    }
    let waveform: TestWaveform =
        serde_json::from_value(wv_obj).map_err(|e| format!("invalid waveform: {e}"))?;
    let max_power_w = pick_i64(v, &["max_power_w", "maxPower", "max_power"])
        .unwrap_or(2000)
        .clamp(1, crate::config::MAX_BATTERY_POWER_W as i64) as i32;
    let duration_secs = pick_i64(v, &["duration_secs", "seconds"])
        .unwrap_or(120)
        .clamp(10, 7200) as u32;
    let dry_run = pick_bool(v, &["dry_run", "dryRun"]).unwrap_or(true);
    if !dry_run && (!g.allow_fast_fcr || !c.control.writes_enabled) {
        return Err(
            "live prequalification requires allow_fast_fcr=true and control.writes_enabled=true"
                .into(),
        );
    }
    let st = telem.current();
    if !crate::can_poll::bank_ready(&st.can, now.max(0) as u64) {
        return Err("battery bank incomplete or stale".into());
    }
    let meter_fresh = st.meter.available && now.saturating_sub(st.meter.updated_at as i64) <= 10;
    let id = format!("pq-{now}");
    let run = PrequalRun {
        id: id.clone(),
        kind,
        waveform,
        max_power_w,
        started_unix: now,
        duration_secs,
        dry_run,
        baseline_battery_w: st.battery.power_w,
        baseline_grid_w: meter_fresh.then_some(st.meter.net_w),
        samples: Vec::new(),
        report: None,
        stopped: false,
        latch: Default::default(),
    };
    store.set_prequal(Some(run), true)?;
    Ok(format!(
        "started {id} ({} Hz profile, {} W, {duration_secs}s, {})",
        kind.label(),
        max_power_w,
        if dry_run { "dry-run" } else { "LIVE" }
    ))
}

fn prequal_stop(store: &TaskStore, cfg: &ConfigStore) -> Result<String, String> {
    let g = cfg.get().gridrewards;
    let Some(mut run) = store.prequal() else {
        return Err("no prequalification run".into());
    };
    run.stopped = true;
    let rep = run.finish_report(&g.prequal);
    let summary = rep.summary.clone();
    run.report = Some(rep);
    store.set_prequal(Some(run), true)?;
    store.set_fast_tick_ms(None);
    store.set_directive(None);
    Ok(summary)
}

/// Measure real 3-phase setpoint write latency without changing battery
/// power: re-writes the currently latched setpoint (0 W when idle) over the
/// fast lane `samples` times and reports round-trip statistics.
fn benchmark(
    v: &Value,
    cfg: &ConfigStore,
    ctrl: &Controller,
    telem: &TelemStore,
) -> Result<String, String> {
    let c = cfg.get();
    if !c.control.writes_enabled {
        return Err(
            "benchmark requires control.writes_enabled=true (dry-run never touches the bus)".into(),
        );
    }
    // Re-writing the current setpoint must never overwrite a concurrent
    // planner/schedule/boost decision, so require hands-off Auto or Idle.
    if !matches!(c.policy.mode.as_str(), "auto" | "idle")
        || !c.policy.override_slots.is_empty()
        || cfg.boost().active_until(now_unix()).is_some()
    {
        return Err(
            "switch Work mode to Auto (or Idle) with no schedule override or manual charge before benchmarking"
                .into(),
        );
    }
    let now = now_unix() as i64;
    if cfg.gridrewards().list().iter().any(|t| {
        !t.is_finished(now) && !t.aborted && now >= t.effective_activation() && now < t.end_unix
    }) {
        return Err("stop active balancing tasks before running the bus benchmark".into());
    }
    let samples = pick_i64(v, &["samples"]).unwrap_or(8).clamp(1, 30) as usize;
    let target_w = ctrl
        .status()
        .verified
        .get(&crate::regs::hs_control::MAX_POWER)
        .copied()
        .unwrap_or(0);
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let before = ctrl.status().write_count;
        ctrl.request_system_fast_verified(
            crate::regs::hs_control::MAX_POWER,
            target_w,
            "gridrewards-bench",
            "bus latency benchmark (holding current setpoint)",
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while ctrl.status().write_count == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let st = ctrl.status();
        if !st.last_result.ends_with("written+verified") {
            return Err(format!(
                "benchmark write did not verify ({}); check inverter bus and family detection",
                st.last_result
            ));
        }
        if let Some(ms) = st.last_write_ms {
            times.push(ms);
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    if times.is_empty() {
        return Err("no write timings recorded".into());
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min = times[0];
    let med = times[times.len() / 2];
    let p95 = times[((times.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(times.len() - 1)];
    let max = *times.last().unwrap();
    let _ = telem;
    let verdict = if p95 <= 800.0 {
        "suitable for 1 s FCR-N / FCR-D"
    } else if p95 <= 2000.0 {
        "marginal for 1 s FCR-N; increase fast_tick_ms"
    } else {
        "too slow for fast FCR over Modbus (consider MCU offload)"
    };
    Ok(json!({
        "samples": times.len(),
        "setpoint_w": target_w,
        "min_ms": (min * 10.0).round() / 10.0,
        "median_ms": (med * 10.0).round() / 10.0,
        "p95_ms": (p95 * 10.0).round() / 10.0,
        "max_ms": (max * 10.0).round() / 10.0,
        "verdict": verdict,
    })
    .to_string())
}

fn task_ids(v: &Value) -> Vec<String> {
    if let Some(s) = v["id"].as_str().filter(|s| !s.trim().is_empty()) {
        return vec![s.to_string()];
    }
    for key in ["params", "task_ids"] {
        if let Some(a) = v[key].as_array() {
            let ids: Vec<String> = a
                .iter()
                .filter_map(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .collect();
            if !ids.is_empty() {
                return ids;
            }
        }
    }
    Vec::new()
}

fn stop_vendor_task(v: &Value, store: &TaskStore) -> Result<TaskOutcome, String> {
    let id = v["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing task id for kind=0 stop")?;
    let now = now_unix() as i64;
    let cancelled = store.cancel(id, now)?;
    if cancelled {
        // Drop the RAM-only directive immediately so a cancelled active task
        // is not steered until the next engine tick re-evaluates the list.
        store.set_directive(None);
    }
    Ok(TaskOutcome {
        message: if cancelled {
            format!("cancelled balancing task {id} (kind=0 stop)")
        } else {
            format!("kind=0 stop for unknown or finished task {id} (no-op)")
        },
        task_ids: vec![id.to_string()],
    })
}

/// Vendor prequalification waveforms (`testCase` / `test_case`) must never be
/// silently executed as constant-power blocks. Verified in 2.36.8
/// `prequalification.newFCRGridProvider` (`0x619d4c`): non-zero `testCase`
/// selects synthetic frequency providers (`NStepGridProvider` for FCR-N case 2,
/// `NSineGridProvider` for case 3, `NLERGridProvider` for case 4, DDown/DUp
/// cases 1/3/4), and `FcrTestCase.ISMFRRPQ` (`0x50bb14`) marks `5` and `6` as
/// mFRR PQ tests (`.String()` `0x50bb40`: `5 -> "15"`, `6 -> "30"`).
/// `lce` rejects them explicitly instead of running wrong power.
fn reject_unsupported_test_case(v: &Value) -> Result<(), String> {
    let tc = pick_i64(v, &["testCase", "test_case"]).unwrap_or(0);
    if tc != 0 {
        return Err(format!(
            "unsupported vendor testCase {tc}: prequalification waveform schedules are not executed as regular balancing tasks"
        ));
    }
    Ok(())
}

fn pick_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| v[*k].as_i64())
}

fn pick_f64(v: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| v[*k].as_f64())
}

fn pick_bool(v: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| v[*k].as_bool())
}

fn parse_kind(v: &Value, _mfrr_hint: Option<bool>) -> Result<FcrKind, String> {
    if let Some(n) = v.as_u64() {
        if n > u8::MAX as u64 {
            return Err(format!("unknown balancing kind {n} (0,1,2,3,11,12,100)"));
        }
        return FcrKind::from_vendor_u8(n as u8)
            .ok_or_else(|| format!("unknown balancing kind {n} (0,1,2,3,11,12,100)"));
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.parse::<u8>() {
            return parse_kind(&json!(n), _mfrr_hint);
        }
        return FcrKind::from_name(s).ok_or_else(|| format!("unknown balancing kind {s:?}"));
    }
    Err("missing kind".into())
}

fn parse_task(v: &Value, mfrr_hint: Option<bool>) -> Result<Task, String> {
    let now = now_unix() as i64;
    let kind = parse_kind(&v["kind"], mfrr_hint)?;
    let id = v["id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("gr-{}-{now}", kind.vendor_u8()));
    if kind == FcrKind::Off {
        return Err(
            "kind=0 stops a task via vendor set_*_schedule or gridrewards_task_cancel".into(),
        );
    }
    reject_unsupported_test_case(v)?;
    if mfrr_hint == Some(false) && !kind.is_fcr() {
        return Err(format!("{} is not an FCR product", kind.label()));
    }
    if mfrr_hint == Some(true) && !kind.is_mfrr() {
        return Err(format!("{} is not an mFRR product", kind.label()));
    }
    // `bidding_capacity` is NOT a power override: verified in `mfrrScheduleParams`
    // (`0x842d44` copies `max_power` into `InsertTaskParams.MaxPower` and
    // `bidding_capacity` separately into `BiddingCapacity`), `setCmSchedule`
    // (`0x7dcd8c` maps `MaxPower` to `SetCmScheduleParams.ReservedPower`) and
    // `NewMfrrTaskFromParams` (`0x7e4bc0` maps `MaxPower` to `Task.MaxPower`).
    // `pqFrequency` likewise only sets CSV log cadence (`Task.PQFrequency`).
    let max_power_w = pick_i64(v, &["max_power_w", "maxPower", "max_power"])
        .ok_or("missing max_power_w / maxPower")?;
    if !(1..=crate::config::MAX_BATTERY_POWER_W as i64).contains(&max_power_w) {
        return Err(format!(
            "max_power_w out of range 1..={}",
            crate::config::MAX_BATTERY_POWER_W
        ));
    }
    let force = pick_bool(v, &["force"]).unwrap_or(false);
    let default_mins: i64 = if kind.is_mfrr() { 15 } else { 60 };
    let minutes = pick_i64(v, &["minutes"]).unwrap_or(default_mins);
    if !(1..=10_080).contains(&minutes) {
        return Err("minutes must be 1..=10080".into());
    }

    let start = pick_i64(v, &["start_unix", "start_time", "start"]);
    let activation = pick_i64(v, &["activation_unix", "activation_time"]);
    let act = if kind.is_mfrr() {
        match activation.or(start) {
            Some(t) => t,
            None if force => now + 5,
            // Vendor rule: next quarter-hour at least 6 minutes away.
            None => (now + 360 + 899) / 900 * 900,
        }
    } else {
        start.unwrap_or(now + 5)
    };
    let min_lead = if kind.is_mfrr() { 360 } else { 10 };
    if !force && act < now + min_lead {
        return Err(format!(
            "activation {act} is too soon (now {now}, needs ≥{min_lead}s ahead); pass force=true for an immediate test"
        ));
    }
    let end = pick_i64(v, &["end_unix", "end_time"]).unwrap_or(act + minutes * 60);
    if end <= act {
        return Err("end_time must be after activation_time".into());
    }
    if kind.is_mfrr() && !force && act % 900 != 0 {
        return Err("mFRR activation_time must fall on a 15-minute boundary".into());
    }

    let prep_enabled = pick_bool(v, &["soc_preparation", "preparation_enabled"]).unwrap_or(false);
    let prep = Preparation {
        enabled: prep_enabled,
        upper_percent: pick_f64(v, &["preparation_upper_limit", "preparation_upper_percent"])
            .unwrap_or(80.0),
        lower_percent: pick_f64(v, &["preparation_lower_limit", "preparation_lower_percent"])
            .unwrap_or(40.0),
    };
    if prep.upper_percent <= prep.lower_percent {
        return Err("preparation_upper_limit must exceed preparation_lower_limit".into());
    }

    let (ramp_up, ramp_down) = parse_ramps(v, end - act)?;

    Ok(Task {
        id,
        kind,
        max_power_w: max_power_w as i32,
        down_power_w: pick_i64(v, &["down_power_w"]).map(|w| w as i32),
        start_unix: start.unwrap_or(act),
        end_unix: end,
        activation_unix: act,
        ramp_up_secs: ramp_up,
        ramp_down_secs: ramp_down,
        preparation: prep,
        stop: false,
        dry_run: pick_bool(v, &["dry_run", "dryRun"]).unwrap_or(false),
        aborted: false,
        created_unix: now_unix(),
        metering: Default::default(),
        settled: false,
        latch: Default::default(),
    })
}

fn parse_ramps(v: &Value, window_secs: i64) -> Result<(u32, u32), String> {
    let up = pick_i64(v, &["ramp_up_secs", "ramp_up_duration_sec"]).unwrap_or(0);
    let down = pick_i64(v, &["ramp_down_secs", "ramp_down_duration_sec"]).unwrap_or(0);
    // Stock rejects negative ramp durations (`validateMFRRSchedule` `0x7e3d9c`,
    // code 14) and ramp durations exceeding the task window
    // (`SetMfrrEamSchedule` `0x7dd03c..0x7dd0b0`, code 16).
    if up < 0 || down < 0 || up + down > window_secs {
        return Err("invalid task duration: ramp durations out of range".into());
    }
    Ok((up as u32, down as u32))
}

/// Vendor `set_mfrr_eam_schedule` payload `model.MfrrEamScheduleTask`
/// (struct tags verified in 2.36.8 type metadata @ `0x1d8dd6c`):
/// `id, kind (u8), activation_type (u8), start_time (i64), end_time (i64),
/// max_power (int W), force (bool), dry_run (bool), remote_log_dir,
/// log_format (u8), postHighFreqDataCounter (i8), log_extend_duration_sec,
/// ramp_up_duration_sec, ramp_down_duration_sec` (no `minutes`, no `activation_time`,
/// no `soc_preparation`).
///
/// Verified mapping from `mqtt.mfrrEamScheduleParams` (`0x8438c0`),
/// `fcrctrl.(*ctrl).SetMfrrEamSchedule` (`0x7dce50`) and `NewMfrrTaskFromParams`
/// (`0x7e4ae0`):
/// - `kind` must be `11` (MfrrUp) or `12` (MfrrDown) (`0x7dcfd4..0x7dcfe4` rejects
///   anything else with code 4); `kind=0` cancels by `id` (handled by caller).
/// - `MFRRActivationTime` = `start_time` (`0x843ba4` copies `start_time` time.Time
///   to `InsertMFRRTaskParam+0`), `MFRREndTime` = `end_time` (`0x843bb0`); duration
///   = `end_time - start_time` must be positive (else code 16, `0x7dd0b4`).
///   `NewMfrrTaskFromParams` sets `Task.StartTime = MFRRActivationTime` and
///   `Task.EndTime = MFRREndTime`, so activation/execution start is `start_time`.
/// - `activation_type` is copied to `InsertTaskParams.ActivationType` (`0x843b5c`)
///   and stored on `Task.ActivationType` (`0x7e4cb0`, byte offset 161), which is
///   metadata only: no `fcrctrl`/`cmreserve`/`frr` code reads it for timing or
///   direction (direction comes from `kind` 11/12). EAM also skips the
///   quarter-hour boundary check that `setCmSchedule` applies to non-EAM mFRR,
///   and `RefreshMFRREAM` (`classifyMFRREAMReceiveTime` @ `0x7e4144`) explicitly
///   accepts already-started windows (`start_time <= now < end_time`).
fn parse_eam_task(v: &Value) -> Result<Task, String> {
    let now = now_unix() as i64;
    let kind = parse_kind(&v["kind"], Some(true))?;
    if kind == FcrKind::Off {
        return Err("kind=0 stop is handled before parse_eam_task".into());
    }
    if !kind.is_mfrr() {
        return Err(format!("{} is not an mFRR product", kind.label()));
    }
    reject_unsupported_test_case(v)?;
    let _activation_type = pick_i64(v, &["activation_type"]).unwrap_or(0);

    let max_power_w = pick_i64(v, &["max_power", "max_power_w"]).ok_or("missing max_power")?;
    if !(1..=crate::config::MAX_BATTERY_POWER_W as i64).contains(&max_power_w) {
        return Err(format!(
            "max_power out of range 1..={}",
            crate::config::MAX_BATTERY_POWER_W
        ));
    }
    let start = pick_i64(v, &["start_time", "start_unix"])
        .filter(|t| *t > 0)
        .ok_or("missing start_time (invalid task duration)")?;
    let end = pick_i64(v, &["end_time", "end_unix"])
        .filter(|t| *t > 0)
        .ok_or("missing end_time (invalid task duration)")?;
    if end <= start {
        return Err("invalid task duration: end_time must be after start_time".into());
    }
    if end <= now {
        return Err("invalid task duration: end_time must be in the future".into());
    }
    let (ramp_up, ramp_down) = parse_ramps(v, end - start)?;
    let id = v["id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("gr-{}-{now}", kind.vendor_u8()));

    Ok(Task {
        id,
        kind,
        max_power_w: max_power_w as i32,
        down_power_w: None,
        start_unix: start,
        end_unix: end,
        activation_unix: start,
        ramp_up_secs: ramp_up,
        ramp_down_secs: ramp_down,
        preparation: Preparation::default(),
        stop: false,
        dry_run: pick_bool(v, &["dry_run", "dryRun"]).unwrap_or(false),
        aborted: false,
        created_unix: now_unix(),
        metering: Default::default(),
        settled: false,
        latch: Default::default(),
    })
}

/// Vendor `set_complex_fcr_schedule`: `{start, minutes, tasks: [{kind: 2|3,
/// maxPower, ...}, ...]}` → one `FcrDComplex` task with separate Up/Down caps.
fn parse_complex_task(v: &Value) -> Result<Task, String> {
    let now = now_unix() as i64;
    let sub = v["tasks"]
        .as_array()
        .ok_or("complex schedule requires a tasks array")?;
    let mut up_w = 0i64;
    let mut down_w = 0i64;
    let mut prep = None;
    for item in sub {
        reject_unsupported_test_case(item)?;
        let k = parse_kind(&item["kind"], Some(false))?;
        let w = pick_i64(item, &["max_power_w", "maxPower", "max_power"]).unwrap_or(0);
        match k {
            FcrKind::FcrDUp => up_w = up_w.max(w),
            FcrKind::FcrDDown => down_w = down_w.max(w),
            other => {
                return Err(format!(
                    "complex sub-task must be FCR-D Up/Down, got {other:?}"
                ))
            }
        }
        if prep.is_none() && pick_bool(item, &["soc_preparation"]).unwrap_or(false) {
            prep = Some(Preparation {
                enabled: true,
                upper_percent: pick_f64(item, &["preparation_upper_limit"]).unwrap_or(80.0),
                lower_percent: pick_f64(item, &["preparation_lower_limit"]).unwrap_or(40.0),
            });
        }
    }
    if up_w <= 0 || down_w <= 0 {
        return Err("complex FCR requires both an Up (3) and a Down (2) sub-task".into());
    }
    let max_w = crate::config::MAX_BATTERY_POWER_W as i64;
    if up_w > max_w || down_w > max_w {
        return Err(format!("complex maxPower out of range 1..={max_w}"));
    }
    let start = pick_i64(v, &["start_unix", "start"]).unwrap_or(now + 5);
    let minutes = pick_i64(v, &["minutes"]).unwrap_or(60);
    let end = pick_i64(v, &["end_unix", "end_time"]).unwrap_or(start + minutes * 60);
    if end <= start {
        return Err("end_time must be after start".into());
    }
    Ok(Task {
        id: v["id"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("gr-100-{now}")),
        kind: FcrKind::FcrDComplex,
        max_power_w: up_w as i32,
        down_power_w: Some(down_w as i32),
        start_unix: start,
        end_unix: end,
        activation_unix: start,
        ramp_up_secs: 0,
        ramp_down_secs: 0,
        preparation: prep.unwrap_or_default(),
        stop: false,
        dry_run: pick_bool(v, &["dry_run", "dryRun"]).unwrap_or(false),
        aborted: false,
        created_unix: now_unix(),
        metering: Default::default(),
        settled: false,
        latch: Default::default(),
    })
}

fn insert_task(store: &TaskStore, task: Task) -> Result<String, String> {
    insert_task_opts(store, task, false)
}

/// Insert with vendor `force` semantics. Verified in firmware 2.36.8:
/// `tasks.refresh` (`0x7e7de4`) asks `judgeNewTaskInsertCondition` for the list
/// of conflicting tasks to delete (`(*tasks).delete` at `0x7e7e70`) before
/// inserting and saving; `cmreserve.(*cmReserve).SetSchedule` (`0x7b0ab0..0x7b0c4c`)
/// collects overlapping tasks to delete via `(*cmReserve).delete` and rejects
/// overlapping *active* tasks only when `Force` is false (code 15).
/// In `lce` with `force = true` we deterministically replace an existing
/// same-id task and abort other overlapping unfinished tasks (so they settle
/// normally and `engine.rs` never sees two overlapping active windows), in a
/// single atomic `TaskStore::update` persist. With `force = false` the existing
/// duplicate-id and overlap rejections apply unchanged.
fn insert_task_opts(store: &TaskStore, task: Task, force: bool) -> Result<String, String> {
    let now = now_unix() as i64;
    let id = task.id.clone();
    let kind = task.kind.label();
    let act = task.effective_activation();

    if force {
        let end = task.end_unix;
        let mut superseded = 0usize;
        store.update(|list| {
            // Drop same-id entries (including aborted ones `upsert` refuses to
            // overwrite) so the replacement task can take the id cleanly.
            list.retain(|t| t.id != id);
            for t in list.iter_mut() {
                let overlaps = !t.is_finished(now)
                    && !t.aborted
                    && act < t.end_unix
                    && t.effective_activation() < end;
                if overlaps {
                    t.aborted = true;
                    if t.metering.activated_secs == 0.0 {
                        t.end_unix = t.end_unix.min(now);
                    }
                    superseded += 1;
                }
            }
            list.push(task);
            list.sort_by_key(|t| t.effective_activation());
        })?;
        store.set_directive(None);
        return Ok(format!(
            "scheduled {id} ({kind}) activating at {act} (force replaced/aborted {superseded} task(s))"
        ));
    }

    if store
        .list()
        .iter()
        .any(|t| t.id == id && !t.is_finished(now))
    {
        return Err(format!("task id {id:?} already exists"));
    }
    // Overlap check against pending/active tasks (vendor task_insert_util).
    if let Some(clash) = store.list().iter().find(|t| {
        !t.is_finished(now)
            && !t.aborted
            && act < t.end_unix
            && t.effective_activation() < t.end_unix
    }) {
        return Err(format!(
            "overlaps existing task {:?} ({}..{})",
            clash.id,
            clash.effective_activation(),
            clash.end_unix
        ));
    }
    store.upsert(task)?;
    Ok(format!("scheduled {id} ({kind}) activating at {act}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Fixture {
        dir: std::path::PathBuf,
        cfg: Arc<ConfigStore>,
        store: TaskStore,
        telem: Arc<TelemStore>,
        ctrl: Arc<Controller>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lce-gr-cmd-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
            let store = cfg.gridrewards().clone();
            let telem = TelemStore::new();
            telem.update(|s| {
                s.battery.modules = 3;
                s.battery.capacity_wh = 15_000.0;
                s.battery.soc_percent = 50.0;
            });
            let ctrl = Controller::new(
                cfg.clone(),
                telem.clone(),
                crate::bus::Bus::new(),
                dir.clone(),
            );
            Self {
                dir,
                cfg,
                store,
                telem,
                ctrl,
            }
        }

        fn call(&self, cmd: &str, args: &Value) -> Result<String, String> {
            dispatch(cmd, args, &self.store, &self.cfg, &self.ctrl, &self.telem)
        }
    }

    #[test]
    fn configure_pause_and_resume_persist() {
        let f = Fixture::new("cfg");
        {
            let mut c = f.cfg.get();
            c.vendor_cloud.enabled = true;
            f.cfg.save(&c).unwrap();
        }
        let msg = f
            .call(
                "gridrewards_configure",
                &json!({"reward_mode": "ai", "max_power_w": 2500, "prep_enabled": true}),
            )
            .unwrap();
        assert!(msg.contains("enabled"));
        let again = ConfigStore::load(&f.dir.join("config.json")).unwrap();
        assert!(again.get().vendor_cloud.enabled);
        assert_eq!(again.get().gridrewards.reward_mode, RewardMode::Ai);
        assert_eq!(again.get().gridrewards.max_power_w, 2500);
        f.call("gridrewards_pause", &json!({})).unwrap();
        assert!(f.cfg.get().gridrewards.paused);
        f.call("gridrewards_resume", &json!({})).unwrap();
        assert!(!f.cfg.get().gridrewards.paused);
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn vendor_fcr_and_mfrr_payloads_validate_and_schedule() {
        let f = Fixture::new("vendor");
        let now = now_unix() as i64;
        let act = (now + 360 + 899) / 900 * 900;
        // Vendor camelCase FCR payload (wrapped in payload like MQTT).
        f.call(
            "set_fcr_schedule",
            &json!({"cmd": "set_fcr_schedule", "payload": {
                "id": "fcr-1", "kind": 1, "maxPower": 2000, "start": now + 10, "minutes": 5, "force": true,
                "soc_preparation": true, "preparation_upper_limit": 75.0, "preparation_lower_limit": 45.0
            }}),
        )
        .unwrap();
        // Vendor snake_case mFRR payload.
        f.call(
            "set_mfrr_schedule",
            &json!({"id": "mfrr-1", "kind": 11, "max_power": 1500, "activation_time": act,
                    "start_time": act, "end_time": act + 900, "ramp_up_duration_sec": 60}),
        )
        .unwrap();
        // Overlap with mfrr-1 is rejected.
        let err = f
            .call(
                "set_mfrr_schedule",
                &json!({"id": "mfrr-2", "kind": 12, "max_power": 1500, "activation_time": act, "minutes": 15}),
            )
            .unwrap_err();
        assert!(err.contains("overlaps"), "{err}");
        // Complex Up+Down.
        f.call(
            "set_complex_fcr_schedule",
            &json!({"id": "cx-1", "start": now + 4000, "minutes": 30, "tasks": [
                {"kind": 3, "maxPower": 2000}, {"kind": 2, "maxPower": 1000}
            ]}),
        )
        .unwrap();
        let tasks = f.store.list();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[2].kind, FcrKind::FcrDComplex);
        assert_eq!(tasks[2].down_power_w, Some(1000));
        assert!(tasks[0].preparation.enabled);
        // mFRR activation too close without force is refused.
        let err = f
            .call(
                "set_mfrr_schedule",
                &json!({"id": "mfrr-3", "kind": 11, "max_power": 1000, "activation_time": now + 30, "minutes": 15}),
            )
            .unwrap_err();
        assert!(err.contains("too soon"), "{err}");
        f.call("del_fcr_tasks", &json!({"params": ["fcr-1"]}))
            .unwrap();
        assert!(
            f.store
                .list()
                .iter()
                .find(|t| t.id == "fcr-1")
                .unwrap()
                .aborted
        );
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn prequal_gating_and_benchmark_dry_run_refusal() {
        let f = Fixture::new("pq");
        {
            let mut c = f.cfg.get();
            c.vendor_cloud.enabled = true;
            f.cfg.save(&c).unwrap();
        }
        // Dry-run prequal is allowed by default.
        let msg = f
            .call(
                "gridrewards_prequal_start",
                &json!({"kind": "fcr-d-up", "max_power_w": 2000, "duration_secs": 30,
                        "waveform": {"type": "step", "base_hz": 50.0, "step_hz": -0.5, "period_secs": 10, "duty_percent": 50}}),
            )
            .unwrap();
        assert!(msg.contains("dry-run"), "{msg}");
        f.call("gridrewards_prequal_stop", &json!({})).unwrap();
        assert!(f.store.prequal().unwrap().report.is_some());
        // Live prequal refused until allow_fast_fcr = true.
        let err = f
            .call(
                "gridrewards_prequal_start",
                &json!({"kind": "fcr-n", "dry_run": false,
                        "waveform": {"waveform": "sine", "center_hz": 50.0, "amplitude_hz": 0.1, "period_secs": 4}}),
            )
            .unwrap_err();
        assert!(err.contains("allow_fast_fcr"), "{err}");
        // Benchmark without an attached inverter bus fails honestly.
        let err = f.call("gridrewards_benchmark", &json!({})).unwrap_err();
        assert!(err.contains("did not verify"), "{err}");
        // ... and refuses outright in dry-run (writes disabled).
        let mut ro = f.cfg.get();
        ro.control.writes_enabled = false;
        f.cfg.save(&ro).unwrap();
        let err = f.call("gridrewards_benchmark", &json!({})).unwrap_err();
        assert!(err.contains("writes_enabled"), "{err}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn pricing_and_uplink_token_roundtrip_and_masking() {
        let f = Fixture::new("pricing");
        f.call(
            "gridrewards_configure",
            &json!({
                "fcr_capacity_eur_per_kw_h": 1.25, "mfrr_energy_eur_per_kwh": 0.45,
                "uplink_enabled": true, "uplink_url": "https://agg.example/ingest",
                "uplink_bearer_token": "tok-secret"
            }),
        )
        .unwrap();
        let masked = ConfigStore::masked(&f.cfg.get());
        assert_eq!(masked.gridrewards.uplink.bearer_token, "********");
        assert_eq!(masked.gridrewards.pricing.fcr_capacity_eur_per_kw_h, 1.25);
        // Sending back the masked config keeps the stored token.
        let mut edited = masked.clone();
        edited.gridrewards.pricing.mfrr_energy_eur_per_kwh = 0.50;
        f.cfg.merge_secrets(&mut edited);
        assert_eq!(edited.gridrewards.uplink.bearer_token, "tok-secret");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    fn vendor_call(f: &Fixture, cmd: &str, args: &Value) -> Result<TaskOutcome, String> {
        dispatch_vendor(cmd, args, &f.store)
    }

    #[test]
    fn eam_schedule_parses_firmware_fields_and_dry_run() {
        let f = Fixture::new("eam");
        let now = now_unix() as i64;
        // Deliberately NOT quarter-hour aligned and <360 s ahead: EAM in stock
        // uses start_time directly and does not apply setCmSchedule's rule.
        let start = now + 123;
        let msg = vendor_call(
            &f,
            "set_mfrr_eam_schedule",
            &json!({"cmd": "set_mfrr_eam_schedule", "bmt_id": "BMT_TEST_001", "payload": {
                "id": "eam-1", "kind": 11, "activation_type": 2,
                "start_time": start, "end_time": start + 600,
                "max_power": 2500, "bidding_capacity": 50, "force": false, "dry_run": true,
                "remote_log_dir": "/tmp/eam", "log_format": 1, "postHighFreqDataCounter": 0,
                "ramp_up_duration_sec": 45, "ramp_down_duration_sec": 45, "log_extend_duration_sec": 30
            }}),
        )
        .unwrap();
        assert_eq!(msg.task_ids, vec!["eam-1".to_string()]);
        let t = f
            .store
            .list()
            .into_iter()
            .find(|t| t.id == "eam-1")
            .unwrap();
        assert_eq!(t.kind, FcrKind::MfrrUp);
        assert_eq!(
            t.max_power_w, 2500,
            "bidding_capacity does not override max_power"
        );
        assert_eq!(t.start_unix, start);
        assert_eq!(t.activation_unix, start, "EAM activation is start_time");
        assert_eq!(t.end_unix, start + 600);
        assert_eq!((t.ramp_up_secs, t.ramp_down_secs), (45, 45));
        assert!(t.dry_run, "EAM dry_run is carried onto Task.dry_run");
        assert!(!t.preparation.enabled, "EAM has no soc_preparation field");

        // kind=12 -> MfrrDown; kind=1 (FCR product) on EAM rejected.
        let start2 = (now + 360 + 899) / 900 * 900 + 900;
        vendor_call(
            &f,
            "set_mfrr_eam_schedule",
            &json!({"id": "eam-down", "kind": 12, "activation_type": 0, "start_time": start2,
                    "end_time": start2 + 900, "max_power": 1000, "force": true}),
        )
        .unwrap();
        assert_eq!(
            f.store
                .list()
                .into_iter()
                .find(|t| t.id == "eam-down")
                .unwrap()
                .kind,
            FcrKind::MfrrDown
        );
        let err = vendor_call(
            &f,
            "set_mfrr_eam_schedule",
            &json!({"id": "eam-bad-kind", "kind": 1, "start_time": start2,
                    "end_time": start2 + 900, "max_power": 1000, "force": true}),
        )
        .unwrap_err();
        assert!(err.contains("not an mFRR product"), "{err}");

        // Missing or non-positive end_time fails explicitly.
        let err = vendor_call(
            &f,
            "set_mfrr_eam_schedule",
            &json!({"id": "eam-no-end", "kind": 11, "start_time": start2, "max_power": 1000}),
        )
        .unwrap_err();
        assert!(err.contains("end_time"), "{err}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn kind_zero_cancels_by_id_and_rejects_empty_id() {
        let f = Fixture::new("kind0");
        let now = now_unix() as i64;
        f.call(
            "set_fcr_schedule",
            &json!({"id": "fcr-stop", "kind": 1, "maxPower": 2000, "start": now + 1000, "minutes": 10}),
        )
        .unwrap();
        // FCR kind=0 stop needs no maxPower or minutes (stock aborts by ID first).
        let out = vendor_call(
            &f,
            "set_fcr_schedule",
            &json!({"kind": 0, "id": "fcr-stop"}),
        )
        .unwrap();
        assert_eq!(out.task_ids, vec!["fcr-stop".to_string()]);
        assert!(
            f.store
                .list()
                .iter()
                .find(|t| t.id == "fcr-stop")
                .unwrap()
                .aborted
        );

        let mfrr_act = (now + 360 + 899) / 900 * 900;
        f.call(
            "set_mfrr_schedule",
            &json!({"id": "mfrr-stop", "kind": 11, "max_power": 1000, "activation_time": mfrr_act, "minutes": 15}),
        )
        .unwrap();
        vendor_call(
            &f,
            "set_mfrr_schedule",
            &json!({"kind": 0, "id": "mfrr-stop"}),
        )
        .unwrap();
        assert!(
            f.store
                .list()
                .iter()
                .find(|t| t.id == "mfrr-stop")
                .unwrap()
                .aborted
        );

        // Empty or missing id never cancels other tasks.
        let before = f.store.list();
        for bad in [
            json!({"kind": 0, "id": ""}),
            json!({"kind": 0}),
            json!({"kind": 0, "id": "  "}),
        ] {
            assert!(vendor_call(&f, "set_mfrr_eam_schedule", &bad).is_err());
        }
        let after = f.store.list();
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(after.iter()) {
            assert_eq!(b.aborted, a.aborted);
        }
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn task_ids_field_and_force_lifecycle_semantics() {
        let f = Fixture::new("lifecycle");
        let now = now_unix() as i64;
        let start = now + 2000;
        f.call(
            "set_fcr_schedule",
            &json!({"id": "a", "kind": 1, "maxPower": 1000, "start": start, "minutes": 30}),
        )
        .unwrap();
        // Duplicate id and overlap are refused when force is false.
        let err = f
            .call(
                "set_fcr_schedule",
                &json!({"id": "a", "kind": 1, "maxPower": 1200, "start": start, "minutes": 30}),
            )
            .unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        let err = f
            .call(
                "set_fcr_schedule",
                &json!({"id": "b", "kind": 1, "maxPower": 1200, "start": start + 600, "minutes": 30}),
            )
            .unwrap_err();
        assert!(err.contains("overlaps"), "{err}");

        // Non-overlapping task b is aborted by a force insert overlapping it.
        f.call(
            "set_fcr_schedule",
            &json!({"id": "b", "kind": 1, "maxPower": 1200, "start": start + 2400, "minutes": 30}),
        )
        .unwrap();
        let out = vendor_call(
            &f,
            "set_fcr_schedule",
            &json!({"id": "a", "kind": 1, "maxPower": 1800, "start": start + 1800, "minutes": 30, "force": true}),
        )
        .unwrap();
        assert_eq!(out.task_ids, vec!["a".to_string()]);
        let list = f.store.list();
        let a_tasks: Vec<_> = list.iter().filter(|t| t.id == "a").collect();
        assert_eq!(a_tasks.len(), 1, "same id replaced, not duplicated");
        assert_eq!(a_tasks[0].max_power_w, 1800);
        assert!(!a_tasks[0].aborted);
        assert!(
            list.iter().find(|t| t.id == "b").unwrap().aborted,
            "overlapping task aborted on force"
        );

        // del_fcr_tasks accepts task_ids as well as params and id.
        let out = vendor_call(&f, "del_fcr_tasks", &json!({"task_ids": ["a", "missing"]})).unwrap();
        assert_eq!(out.task_ids, vec!["a".to_string()]);
        assert!(f.store.list().iter().find(|t| t.id == "a").unwrap().aborted);

        // Force replaces an already-aborted id too (upsert alone refuses).
        vendor_call(
            &f,
            "set_fcr_schedule",
            &json!({"id": "a", "kind": 1, "maxPower": 900, "start": start + 5000, "minutes": 20, "force": true}),
        )
        .unwrap();
        let t = f.store.list().into_iter().find(|t| t.id == "a").unwrap();
        assert!(!t.aborted);
        assert_eq!(t.max_power_w, 900);

        // kind wider than u8 must not wrap around (257 != 1).
        let err = f
            .call(
                "set_fcr_schedule",
                &json!({"id": "wrap", "kind": 257, "maxPower": 500}),
            )
            .unwrap_err();
        assert!(err.contains("unknown balancing kind"), "{err}");
        let _ = std::fs::remove_dir_all(&f.dir);
    }

    #[test]
    fn non_zero_test_case_is_rejected_explicitly_and_never_scheduled() {
        let f = Fixture::new("testcase");
        let now = now_unix() as i64;
        for payload in [
            json!({"id": "tc-fcr-step", "kind": 1, "maxPower": 2000, "start": now + 1000, "minutes": 30, "testCase": 2}),
            json!({"id": "tc-fcr-sine", "kind": 1, "maxPower": 2000, "start": now + 1000, "minutes": 30, "testCase": 3,
                   "testSineCycleTime": 10, "testSineTotalCycles": 5, "pqFrequency": 1}),
            json!({"id": "tc-complex", "kind": 2, "maxPower": 2000, "testCase": 4}),
        ] {
            let cmd = if payload.get("id") == Some(&json!("tc-complex")) {
                "set_complex_fcr_schedule"
            } else {
                "set_fcr_schedule"
            };
            let arg = if cmd == "set_complex_fcr_schedule" {
                json!({"id": "tc-complex", "start": now + 1000, "minutes": 30, "tasks": [payload.clone(), {"kind": 3, "maxPower": 1000}]})
            } else {
                payload.clone()
            };
            let err = f.call(cmd, &arg).unwrap_err();
            assert!(err.contains("unsupported vendor testCase"), "{cmd}: {err}");
        }
        let err = f
            .call(
                "set_mfrr_schedule",
                &json!({"id": "tc-mfrr-pq", "kind": 11, "max_power": 1500, "start_time": now + 3600,
                        "activation_time": now + 3600, "minutes": 15, "test_case": 5, "force": true}),
            )
            .unwrap_err();
        assert!(err.contains("unsupported vendor testCase 5"), "{err}");
        assert!(
            f.store.list().is_empty(),
            "no testCase task may be scheduled"
        );
        assert!(f.store.prequal().is_none(), "local prequal runs untouched");

        // testCase = 0 is normal operation and accepted.
        f.call(
            "set_fcr_schedule",
            &json!({"id": "normal", "kind": 1, "maxPower": 2000, "start": now + 1000, "minutes": 30, "testCase": 0}),
        )
        .unwrap();
        assert_eq!(f.store.list().len(), 1);
        let _ = std::fs::remove_dir_all(&f.dir);
    }
}
