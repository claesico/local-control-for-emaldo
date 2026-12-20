// SPDX-License-Identifier: GPL-3.0-only
//
// JSON command handlers for grid rewards. Called from `commands::dispatch`
// (shared by MQTT `cmd/#` and REST `POST /api/v1/cmd`). Accepts both lce's
// `gridrewards_*` verbs and the vendor's MQTT schedule verbs
// (`set_fcr_schedule`, `set_complex_fcr_schedule`, `set_mfrr_schedule`,
// `del_fcr_tasks`) so existing controllers can target `lce` directly.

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
        "gridrewards_task_cancel" | "del_fcr_tasks" => {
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
        "gridrewards_task_add" | "set_fcr_schedule" | "set_mfrr_schedule" => {
            let kind_hint = match cmd {
                "set_fcr_schedule" => None,
                "set_mfrr_schedule" => Some(true),
                _ => None,
            };
            let t = parse_task(payload, kind_hint)?;
            insert_task(store, t)
        }
        "set_complex_fcr_schedule" | "set_fcr_complex_schedule" => {
            let t = parse_complex_task(payload)?;
            insert_task(store, t)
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
    let g = &mut c.gridrewards;
    if let Some(v) = args["enabled"].as_bool() {
        g.enabled = v;
    }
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
        if g.enabled { "enabled" } else { "disabled" },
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
    if !g.enabled {
        return Err("enable grid rewards first".into());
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
    if let Some(s) = v["id"].as_str().filter(|s| !s.is_empty()) {
        return vec![s.to_string()];
    }
    v["params"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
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

fn parse_kind(v: &Value, mfrr_hint: Option<bool>) -> Result<FcrKind, String> {
    if let Some(n) = v.as_u64() {
        if n == 0 && mfrr_hint == Some(true) {
            return Ok(FcrKind::Off); // vendor mFRR kind=0 stops the task id
        }
        return FcrKind::from_vendor_u8(n as u8)
            .ok_or_else(|| format!("unknown balancing kind {n} (1,2,3,11,12,100)"));
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.parse::<u8>() {
            return parse_kind(&json!(n), mfrr_hint);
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
        return Err("kind=0 stops a task via gridrewards_task_cancel / del_fcr_tasks".into());
    }
    if mfrr_hint == Some(false) && !kind.is_fcr() {
        return Err(format!("{} is not an FCR product", kind.label()));
    }
    if mfrr_hint == Some(true) && !kind.is_mfrr() {
        return Err(format!("{} is not an mFRR product", kind.label()));
    }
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

    Ok(Task {
        id,
        kind,
        max_power_w: max_power_w as i32,
        down_power_w: pick_i64(v, &["down_power_w"]).map(|w| w as i32),
        start_unix: start.unwrap_or(act),
        end_unix: end,
        activation_unix: act,
        ramp_up_secs: pick_i64(v, &["ramp_up_secs", "ramp_up_duration_sec"]).unwrap_or(0) as u32,
        ramp_down_secs: pick_i64(v, &["ramp_down_secs", "ramp_down_duration_sec"]).unwrap_or(0)
            as u32,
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
    let now = now_unix() as i64;
    if store
        .list()
        .iter()
        .any(|t| t.id == task.id && !t.is_finished(now))
    {
        return Err(format!("task id {:?} already exists", task.id));
    }
    // Overlap check against pending/active tasks (vendor task_insert_util).
    if let Some(clash) = store.list().iter().find(|t| {
        !t.is_finished(now)
            && !t.aborted
            && task.effective_activation() < t.end_unix
            && t.effective_activation() < task.end_unix
    }) {
        return Err(format!(
            "overlaps existing task {:?} ({}..{})",
            clash.id,
            clash.effective_activation(),
            clash.end_unix
        ));
    }
    let id = task.id.clone();
    let kind = task.kind.label();
    let act = task.effective_activation();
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
        let msg = f
            .call(
                "gridrewards_configure",
                &json!({"enabled": true, "reward_mode": "ai", "max_power_w": 2500, "prep_enabled": true}),
            )
            .unwrap();
        assert!(msg.contains("enabled"));
        let again = ConfigStore::load(&f.dir.join("config.json")).unwrap();
        assert!(again.get().gridrewards.enabled);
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
        f.call("gridrewards_configure", &json!({"enabled": true}))
            .unwrap();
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
}
