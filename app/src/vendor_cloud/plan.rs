// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Recorded Emaldo cloud plan + the selectable "Emaldo cloud" planner.
//
// `[vendor_cloud] seam` — part of the removable vendor-cloud folder. The
// vendor cloud's charge/discharge plan is captured passively (never executed
// directly) into a small JSON file under `planners/emaldo/`. The planner below
// turns that recorded plan into the driver's normal `PlanSlot`/`Plan` shape;
// the policy engine still applies reserve, absolute-minimum, fuse guard,
// derate and hard limits on top, and grid-rewards directives still beat every
// planner. When no fresh plan is recorded the planner fails cleanly and the
// host falls back to greedy (as with any other external planner).

use std::io::Write;
use std::path::{Path, PathBuf};

use lce_planner_api as api;
use lce_planner_api::{
    Intent, Plan, PlanSlot, Planner, PlannerError, SettingKind, SettingSpec, SettingValue,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PLANNER_ID: &str = "emaldo";
const PLANNER_LABEL: &str = "Emaldo cloud";
const PLAN_FILE: &str = "vendor_cloud_plan.json";
/// Optional operator/CLI drop file: raw `get-charging-discharging-plans`
/// payload copied into the config directory (the device cloud token cannot
/// call the user-auth stats endpoint itself). Read once per modification.
pub const INPUT_FILE: &str = "vendor_cloud_plan_input.json";
const SERVER_LOG: &str = "vendor_cloud_server.jsonl";
const SERVER_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Passive capture of E2E directives (unknown opcodes, undecryptable frames).
const DIRECTIVE_LOG: &str = "vendor_cloud_directives.jsonl";
const DIRECTIVE_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// A recorded plan older than this is treated as stale and falls back.
const MAX_PLAN_AGE_SECS: u64 = 48 * 3600;
const SLOT_SECS: i64 = 900;

/// The planner's private state directory, matching `policy::planner_state_dir`
/// for `PLANNER_ID` (`<config dir>/planners/emaldo/`).
pub fn state_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("planners").join(PLANNER_ID)
}

pub fn plan_path(config_dir: &Path) -> PathBuf {
    state_dir(config_dir).join(PLAN_FILE)
}

/// Normalised plan recorded from the vendor cloud. Slot codes follow the
/// vendor's plan semantics: positive = charge-to %, negative = discharge-to
/// abs %, 0 = idle.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct VendorPlan {
    pub recorded_at: u64,
    pub source: String,
    pub start_time: i64,
    pub gap_secs: i64,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub smart: u8,
    #[serde(default)]
    pub emergency: u8,
    pub slots: Vec<i32>,
    #[serde(default)]
    pub prices: Vec<f64>,
}

/// Normalise one vendor plan slot value into charge-to (+), discharge-to (−),
/// idle (0). `0x80` (no override / follow smart) has no plan action of its own
/// here and is treated as idle.
fn normalize_slot(v: i64) -> i32 {
    match v {
        0..=100 => v as i32,
        101..=127 => 0,
        128 => 0,
        129..=255 => -((256 - v) as i32),
        -100..=-1 => v as i32,
        _ => 0,
    }
}

fn number_array(v: &Value) -> Option<Vec<f64>> {
    let arr = v.as_array()?;
    arr.iter()
        .map(|x| x.as_f64().or_else(|| x.as_i64().map(|n| n as f64)))
        .collect()
}

fn plan_slots_from(v: &Value) -> Option<Vec<i32>> {
    let arr = v
        .get("hope_charge_discharges")
        .or_else(|| v.get("hopeChargeDischarges"))?
        .as_array()?;
    let mut out = Vec::new();
    for item in arr {
        if let Some(inner) = item.as_array() {
            // Older `/plans/` responses nest one array per day.
            for x in inner {
                let n = x
                    .as_i64()
                    .or_else(|| x.as_f64().map(|f| f.round() as i64))?;
                out.push(normalize_slot(n));
            }
        } else {
            let n = item
                .as_i64()
                .or_else(|| item.as_f64().map(|f| f.round() as i64))?;
            out.push(normalize_slot(n));
        }
    }
    (!out.is_empty() && out.len() <= 4096).then_some(out)
}

/// Locate the object carrying a vendor plan in a possibly wrapped payload.
fn find_plan_object(v: &Value) -> Option<&Value> {
    if v.get("hope_charge_discharges").is_some() || v.get("hopeChargeDischarges").is_some() {
        return Some(v);
    }
    match v {
        Value::Object(o) => {
            for key in [
                "Result", "result", "data", "Data", "payload", "plan", "schedule", "body",
            ] {
                if let Some(found) = o.get(key).and_then(find_plan_object) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(a) => a.iter().find_map(find_plan_object),
        _ => None,
    }
}

/// Parse the vendor app's plan payload (`get-charging-discharging-plans` /
/// `-v2-minute` Result, or an equivalent CloudConn body) into a normalised
/// plan. Returns None when this is not a plan payload.
pub fn parse_vendor_plan(v: &Value, source: &str, now: u64) -> Option<VendorPlan> {
    let obj = find_plan_object(v)?;
    let slots = plan_slots_from(obj)?;
    let start_time = obj
        .get("start_time")
        .or_else(|| obj.get("startTime"))
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))?;
    let start_time = if start_time > 10_000_000_000 {
        start_time / 1000
    } else {
        start_time
    };
    if start_time <= 0 {
        return None;
    }
    let gap_secs = if let Some(g) = obj.get("gap_secs").and_then(|x| x.as_i64()) {
        g
    } else {
        let gap_min = obj
            .get("gap")
            .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
            .unwrap_or(15);
        if gap_min <= 0 {
            15 * 60
        } else {
            gap_min * 60
        }
    };
    if gap_secs <= 0 {
        return None;
    }
    let smart = obj
        .get("smart")
        .and_then(|x| x.as_u64())
        .unwrap_or(0)
        .min(100) as u8;
    let emergency = obj
        .get("emergency")
        .and_then(|x| x.as_u64())
        .unwrap_or(0)
        .min(100) as u8;
    let timezone = obj
        .get("timezone")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let prices = obj
        .get("market_prices")
        .and_then(number_array)
        .unwrap_or_default();
    Some(VendorPlan {
        recorded_at: now,
        source: source.to_string(),
        start_time,
        gap_secs,
        timezone,
        smart,
        emergency,
        slots,
        prices,
    })
}

fn save_plan(path: &Path, plan: &VendorPlan) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("plan dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(plan).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| format!("plan write: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("plan rename: {e}"))
}

pub fn load_plan(path: &Path) -> Option<VendorPlan> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Parse and persist a plan carried by an incoming payload. Returns true when
/// the recorded plan changed (so the caller can log once instead of on every
/// retransmit).
pub fn record_plan_payload(config_dir: &Path, value: &Value, source: &str, now: u64) -> bool {
    let Some(plan) = parse_vendor_plan(value, source, now) else {
        return false;
    };
    store_plan(config_dir, plan, now)
}

fn local_midnight(t: i64) -> i64 {
    unsafe {
        let tt = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tt, &mut tm);
        t - i64::from(tm.tm_hour) * 3600 - i64::from(tm.tm_min) * 60 - i64::from(tm.tm_sec)
    }
}

pub fn hex_str(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Append one passively-captured E2E directive frame to the diagnostics log
/// (`vendor_cloud_directives.jsonl`). This is how we learn what the vendor
/// actually pushes before mapping it: unknown opcodes, undecryptable frames
/// and MQTT downlink deliveries land here with their bytes, never actuated.
/// `data` carries hex for binary frames and the raw text otherwise.
pub fn log_directive(config_dir: &Path, kind: &str, opcode: &str, data: &str, now: u64) {
    let mut data = data.to_string();
    data.truncate(data.len().min(64 * 1024));
    let line = serde_json::json!({"ts": now, "kind": kind, "opcode": opcode, "data": data});
    let path = config_dir.join(DIRECTIVE_LOG);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > DIRECTIVE_LOG_MAX_BYTES {
            let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", line);
    }
}

/// Store a parsed plan with the shared dedup: identical start/gap/slots only
/// refresh the timestamp (returns false, no event); a real change saves and
/// returns true.
fn store_plan(config_dir: &Path, plan: VendorPlan, now: u64) -> bool {
    let mut plan = plan;
    plan.recorded_at = now;
    let path = plan_path(config_dir);
    if let Some(old) = load_plan(&path) {
        if old.start_time == plan.start_time
            && old.gap_secs == plan.gap_secs
            && old.slots == plan.slots
        {
            // Same plan re-sent: refresh the timestamp silently so freshness
            // follows the latest receipt.
            let _ = save_plan(&path, &plan);
            return false;
        }
    }
    save_plan(&path, &plan).is_ok()
}

/// Record a decrypted `0x1A`/`0x91` override-table write as a vendor plan.
/// The table covers the local day in quarter-hour slots: `0x80` = follow
/// smart (no plan content), 0..=100 charge-to %, 129..=255 discharge-to %
/// (`normalize_slot`). Payload layout: `[high, low, range_override,
/// slot_count, slots...]`. A clear write (`range_override == 0`, hands off
/// to AI) and a table without a single actionable slot carry no plan and are
/// not recorded. Returns true when a changed plan was stored.
pub fn record_override_plan(config_dir: &Path, payload: &[u8], now: u64) -> bool {
    let high = payload.first().copied().unwrap_or(0);
    let low = payload.get(1).copied().unwrap_or(0);
    let range_override = payload.get(2).copied().unwrap_or(0);
    let slot_count = *payload.get(3).unwrap_or(&0) as usize;
    let slots_raw = payload.get(4..).unwrap_or(&[]);
    if slot_count == 0 || slots_raw.len() < slot_count {
        return false;
    }
    if range_override == 0 || slots_raw[..slot_count].iter().all(|&s| s == 0x80) {
        return false;
    }
    let slots: Vec<i32> = slots_raw[..slot_count]
        .iter()
        .map(|&s| normalize_slot(i64::from(s)))
        .collect();
    let plan = VendorPlan {
        recorded_at: now,
        source: "e2e:0x1a".to_string(),
        start_time: local_midnight(i64::try_from(now).unwrap_or(0)),
        gap_secs: SLOT_SECS,
        timezone: String::new(),
        smart: high.min(100),
        emergency: low.min(100),
        slots,
        prices: Vec::new(),
    };
    store_plan(config_dir, plan, now)
}

/// Record a `set_reserve_setting`-style AI schedule push: the JSON carries
/// the plan table under `sd` (top level, or nested inside `a` —
/// `ReserveAiScheduledSetting{ass, sdl, sd}`), as `24 × SlicePerHour` int8
/// slots anchored at **local midnight** (module `GetByTime` selects
/// `hour < 24`, then the sub-slot). Slot values follow the same semantics as
/// the `0x1A` table: charge-to-% (0..100), discharge-to-% (-100..-1 or
/// 129..255), follow-smart sentinel (`0x80` / `-128`), idle (101..127).
/// A table without a single actionable slot is not recorded. Returns true
/// when a changed plan was stored.
pub fn record_reserve_settings(config_dir: &Path, value: &Value, now: u64) -> bool {
    let Some(slots_raw) = schedules_data(value) else {
        return false;
    };
    let n = slots_raw.len() / 24;
    if n == 0 || slots_raw.len() % 24 != 0 || n > 4 {
        return false;
    }
    if slots_raw
        .iter()
        .all(|v| v.as_i64().map(is_sentinel).unwrap_or(false))
    {
        return false;
    }
    let slots: Vec<i32> = slots_raw
        .iter()
        .map(|v| normalize_slot_i64(v.as_i64().unwrap_or(0)))
        .collect();
    let smart = value
        .pointer("/a/srt")
        .or_else(|| value.get("srt"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .clamp(0, 100) as i32;
    let emergency = value
        .pointer("/a/ert")
        .or_else(|| value.get("ert"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .clamp(0, 100) as i32;
    let plan = VendorPlan {
        recorded_at: now,
        source: "e2e:reserve_settings".to_string(),
        start_time: local_midnight(i64::try_from(now).unwrap_or(0)),
        gap_secs: 3600 / n as i64,
        timezone: String::new(),
        smart: smart as u8,
        emergency: emergency as u8,
        slots,
        prices: Vec::new(),
    };
    store_plan(config_dir, plan, now)
}

/// SchedulesData array: `sd` at the top level, or nested in `a`
/// (`ReserveAiScheduledSetting` inside `ReserveSettings`).
fn schedules_data(value: &Value) -> Option<&Vec<Value>> {
    if let Some(direct) = value.get("sd").and_then(|v| v.as_array()) {
        if !direct.is_empty() {
            return Some(direct);
        }
    }
    value
        .pointer("/a/sd")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
}

fn is_sentinel(v: i64) -> bool {
    v == -128 || v == 128
}

/// int8-or-u8 slot value → the plan.rs slot convention.
fn normalize_slot_i64(v: i64) -> i32 {
    if is_sentinel(v) {
        return 0; // follow-smart sentinel
    }
    normalize_slot(v)
}

/// Append a (non-destructive) CloudConn server command to the diagnostic log.
/// This is how we learn what the vendor actually pushes before mapping it;
/// remote-support, reboot/reset and OTA commands are omitted so their payloads
/// (e.g. SSH keys) never touch disk.
pub fn log_server_command(config_dir: &Path, name: &str, value: &Value, now: u64) {
    let lower = name.to_ascii_lowercase();
    if lower.contains("dc_act")
        || lower.contains("diag")
        || lower.contains("reboot")
        || lower.contains("reset")
        || lower.contains("restart")
        || lower.contains("upgrade")
        || lower.contains("ota")
        || lower.contains("firmware")
    {
        return;
    }
    let mut body = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    body.truncate(body.len().min(64 * 1024));
    let line = serde_json::json!({"ts": now, "cmd": name, "body": body});
    let path = config_dir.join(SERVER_LOG);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > SERVER_LOG_MAX_BYTES {
            let _ = std::fs::rename(&path, path.with_extension("jsonl.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", line);
    }
}

fn price_at(input: &api::PlannerInput, start: i64) -> f64 {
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

/// The selectable "Emaldo cloud" planner. Reads the recorded plan from its
/// planner state directory and turns charge-to/discharge-to slot targets into
/// ordinary driver plan intents.
pub struct EmaldoCloudPlanner;

impl Planner for EmaldoCloudPlanner {
    fn id(&self) -> &'static str {
        PLANNER_ID
    }

    fn label(&self) -> &'static str {
        PLANNER_LABEL
    }

    fn description(&self) -> &'static str {
        "Follows the charge/discharge plan recorded from Emaldo's cloud. The driver's reserve, fuse guard, derate and hard limits still apply; grid-rewards directives still win. Falls back to Quick when no fresh plan has been recorded."
    }

    fn settings(&self) -> Vec<SettingSpec> {
        vec![SettingSpec {
            key: "sleep".into(),
            label: "Sleep inverters in quiet slots".into(),
            help: "Switch the inverters off during long idle, PV-free runs in the Emaldo plan, using the sleep minimum run length from Settings.".into(),
            kind: SettingKind::Bool,
            default: SettingValue::Bool(false),
            unit: String::new(),
            min: None,
            max: None,
            step: None,
            options: Vec::new(),
            advanced: false,
        }]
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<Plan, PlannerError> {
        let dir = input
            .state_dir
            .as_deref()
            .ok_or_else(|| PlannerError("emaldo cloud: no planner state directory".into()))?;
        let path = Path::new(dir).join(PLAN_FILE);
        let vp = load_plan(&path)
            .ok_or_else(|| PlannerError("emaldo cloud: no recorded plan yet".into()))?;
        let now = input.now;
        if vp.recorded_at > now.saturating_add(300) as u64
            || now.max(0) as u64 > vp.recorded_at.saturating_add(MAX_PLAN_AGE_SECS)
        {
            return Err(PlannerError("emaldo cloud: recorded plan is stale".into()));
        }
        if vp.gap_secs <= 0 || vp.gap_secs % SLOT_SECS != 0 || vp.slots.is_empty() {
            return Err(PlannerError("emaldo cloud: unsupported plan shape".into()));
        }
        let chunks_per_slot = (vp.gap_secs / SLOT_SECS) as usize;
        let plan_end = vp.start_time + vp.slots.len() as i64 * vp.gap_secs;
        if now >= plan_end {
            return Err(PlannerError("emaldo cloud: recorded plan has ended".into()));
        }
        if input.capacity_wh <= 0.0 {
            return Err(PlannerError(
                "emaldo cloud: battery capacity unknown".into(),
            ));
        }

        let sleep_overlay = matches!(input.settings.get("sleep"), Some(SettingValue::Bool(true)));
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
        'entries: for (i, code) in vp.slots.iter().enumerate() {
            let entry_start = vp.start_time + i as i64 * vp.gap_secs;
            for k in 0..chunks_per_slot {
                let start = entry_start + k as i64 * SLOT_SECS;
                let end = start + SLOT_SECS;
                if end <= now {
                    continue;
                }
                if start > plan_end {
                    break 'entries;
                }
                let price = price_at(input, start);
                let pv = pv_at(input, start);
                let mut intent = Intent::Idle;
                let mut power = 0.0f64;
                let ev_block = input.ev_slots.contains(&start);
                if *code > 0 && input.charge_limit_w > 0.0 {
                    let target_pct = (*code as f64).clamp(0.0, cap);
                    let target_wh = input.capacity_wh * target_pct / 100.0;
                    let room_wh = target_wh - stored;
                    if room_wh > 1.0 {
                        let w = (room_wh / one_way / slot_h).min(input.charge_limit_w);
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
                        let w = (spare_wh * one_way / slot_h).min(input.discharge_limit_w);
                        if w >= 1.0 {
                            intent = Intent::Discharge;
                            power = -w;
                            stored = (stored - w * slot_h / one_way).max(target_wh);
                        }
                    }
                }
                slots.push(PlanSlot {
                    start,
                    price,
                    pv_w: pv,
                    intent,
                    power_w: power.trunc(),
                    estimated: input.estimated_from.is_some_and(|from| start >= from),
                    reserved_up_w: None,
                    reserved_down_w: None,
                    balancing_revenue_eur: 0.0,
                });
            }
        }
        if slots.is_empty() {
            return Err(PlannerError(
                "emaldo cloud: plan has no future slots".into(),
            ));
        }

        // Explicit planner setting: optionally overlay the driver's sleep mode
        // on long idle, PV-free runs of the recorded plan.
        if sleep_overlay && input.sleep_min_slots > 0 {
            let min = input.sleep_min_slots as usize;
            let quiet = |s: &PlanSlot| s.intent == Intent::Idle && s.pv_w < 50.0;
            for run in slots.chunk_by_mut(|a, b| quiet(a) == quiet(b)) {
                if run.len() >= min && quiet(&run[0]) {
                    run.iter_mut().for_each(|s| s.intent = Intent::Sleep);
                }
            }
        }

        let current = slots
            .iter()
            .find(|s| s.start <= now && s.start + SLOT_SECS > now)
            .ok_or_else(|| PlannerError("emaldo cloud: plan does not cover now".into()))?;
        let age = now.max(0) as u64 - vp.recorded_at;
        let reason = format!(
            "Emaldo cloud plan ({} recorded {}s ago, {} slots, sleep overlay {})",
            vp.source,
            age,
            slots.len(),
            if sleep_overlay { "on" } else { "off" }
        );
        Ok(Plan {
            now_power_w: current.power_w as i32,
            now_intent: current.intent,
            reason,
            slots,
            est_saving_eur: 0.0,
            balancing_revenue_eur: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-vc-plan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_plan(start: i64) -> Value {
        serde_json::json!({
            "smart": 72,
            "emergency": 20,
            "start_time": start,
            "gap": 15,
            "timezone": "Europe/Copenhagen",
            "hope_charge_discharges": [
                0, 100, 100, 100, -20, -20, 0
            ],
            "market_prices": [0.1, 0.2, 0.2, 0.2, 0.5, 0.5, 0.3]
        })
    }

    fn override_payload(slots: &[u8]) -> Vec<u8> {
        let mut p = vec![15u8, 15, 1, slots.len() as u8];
        p.extend_from_slice(slots);
        p
    }

    #[test]
    fn record_override_plan_stores_actionable_table() {
        let cfg = temp_dir("ovr");
        let now = 1_800_000_000u64;
        // follow-smart, charge-to-60%, follow-smart, discharge-to-56%:
        let payload = override_payload(&[0x80, 60, 0x80, 200]);
        assert!(record_override_plan(&cfg, &payload, now));
        let stored = load_plan(&plan_path(&cfg)).unwrap();
        assert_eq!(stored.source, "e2e:0x1a");
        assert_eq!(stored.gap_secs, SLOT_SECS);
        assert_eq!(stored.slots, vec![0, 60, 0, -56]);
        assert_eq!(stored.smart, 15);
        assert_eq!(stored.emergency, 15);
        // start_time is a local midnight of the recording instant
        let mid = local_midnight(now as i64);
        assert!(mid <= now as i64 && now as i64 - mid < 86_400);
        assert_eq!(stored.start_time, mid);
        // identical re-send: refresh only
        assert!(!record_override_plan(&cfg, &payload, now + 5));
        assert_eq!(load_plan(&plan_path(&cfg)).unwrap().recorded_at, now + 5);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn record_override_plan_skips_non_plan_tables() {
        let cfg = temp_dir("ovrskip");
        let now = 1_800_000_000u64;
        // all follow-smart: no plan content
        assert!(!record_override_plan(
            &cfg,
            &override_payload(&[0x80; 96]),
            now
        ));
        // clear write (range_override = 0): hands off to AI
        let mut clear = override_payload(&[60, 60]);
        clear[2] = 0;
        assert!(!record_override_plan(&cfg, &clear, now));
        // truncated table
        assert!(!record_override_plan(&cfg, &[15, 15, 1, 4, 60], now));
        assert!(load_plan(&plan_path(&cfg)).is_none());
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn log_directive_appends_lines() {
        let cfg = temp_dir("dirlog");
        log_directive(&cfg, "unknown", "4aa0", "deadbeef", 1_800_000_000);
        log_directive(&cfg, "raw", "", "cafebabe", 1_800_000_005);
        let text = std::fs::read_to_string(cfg.join(DIRECTIVE_LOG)).expect("directive log exists");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"opcode\":\"4aa0\""));
        assert!(lines[0].contains("\"data\":\"deadbeef\""));
        assert!(lines[1].contains("\"kind\":\"raw\""));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn input(now: i64, dir: &Path, sleep: bool) -> api::PlannerInput {
        let start = now - now.rem_euclid(900) - 1800;
        let mut prices = Vec::new();
        let mut pv = Vec::new();
        for i in 0..8 {
            let t = start + i * 900;
            prices.push((t, 0.1 + i as f64 * 0.05, 0.05));
            pv.push((t, 0.0));
        }
        let mut settings = BTreeMap::new();
        settings.insert("sleep".into(), SettingValue::Bool(sleep));
        api::PlannerInput {
            prices,
            pv,
            load: vec![],
            load_now_w: 500.0,
            soc: 30.0,
            capacity_wh: 10_000.0,
            reserve_percent: 20.0,
            reserve_margin_percent: 0.0,
            max_soc_percent: 95.0,
            charge_limit_w: 2000.0,
            discharge_limit_w: 2000.0,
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
            now,
            slot_secs: 900,
            sleep_min_slots: 2,
            idle_cost_w: 0.0,
            history: vec![],
            estimated_from: None,
            pv_raw: vec![],
            site: None,
            state_dir: Some(dir.to_string_lossy().into_owned()),
            settings,
        }
    }

    #[test]
    fn parses_vendor_plan_and_normalizes_slots() {
        let now = 1_800_000_000u64;
        let v = sample_plan(1_800_000_000);
        let p = parse_vendor_plan(&v, "test", now).expect("plan parses");
        assert_eq!(p.slots, vec![0, 100, 100, 100, -20, -20, 0]);
        assert_eq!(p.gap_secs, 900);
        assert_eq!(p.start_time, 1_800_000_000);
        assert_eq!(p.prices[1], 0.2);
        // Byte-style override values (241 = discharge to 15%) also normalize.
        let mut v2 = v.clone();
        v2["hope_charge_discharges"] = serde_json::json!([100, 241, 0x80]);
        let p2 = parse_vendor_plan(&v2, "test", now).unwrap();
        assert_eq!(p2.slots, vec![100, -15, 0]);
        // Wrapped responses are found too.
        let wrapped = serde_json::json!({"Status": 1, "Result": v});
        assert!(parse_vendor_plan(&wrapped, "test", now).is_some());
        assert!(parse_vendor_plan(&serde_json::json!({"cmd":"ping"}), "test", now).is_none());
    }

    #[test]
    fn record_plan_payload_persists_and_ignores_identical() {
        let cfg = temp_dir("record");
        let now = 1_800_000_000u64;
        let v = sample_plan(now as i64 - 1800);
        assert!(record_plan_payload(&cfg, &v, "cloud", now));
        let path = plan_path(&cfg);
        let stored = load_plan(&path).unwrap();
        assert_eq!(stored.slots.len(), 7);
        assert!(!record_plan_payload(&cfg, &v, "cloud", now + 5));
        // The same plan refreshes recorded_at (freshness).
        assert_eq!(load_plan(&path).unwrap().recorded_at, now + 5);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn planner_follows_targets_with_reserve_and_cap() {
        let cfg = temp_dir("targets");
        let now = 1_800_000_000i64;
        let start = now - now.rem_euclid(900) - 1800;
        // At start: code 0 -> idle; current is second slot = 100 -> charge.
        record_plan_payload(&cfg, &sample_plan(start), "test", (start + 1800) as u64);
        let mut inp = input(now, &state_dir(&cfg), false);
        inp.now = start + 1900;
        let p = EmaldoCloudPlanner.plan(&inp).unwrap();
        let cur = p
            .slots
            .iter()
            .find(|s| s.start <= inp.now && s.start + 900 > inp.now)
            .unwrap();
        assert_eq!(cur.intent, Intent::Charge);
        assert!(cur.power_w > 0.0 && cur.power_w <= inp.charge_limit_w);
        // All powers stay within limits.
        assert!(p.slots.iter().all(|s| s.power_w <= inp.charge_limit_w));
        assert!(p.slots.iter().all(|s| -s.power_w <= inp.discharge_limit_w));
        // No discharge target drops the simulated plan below the floor.
        let wall = &p;
        assert!(!wall
            .slots
            .iter()
            .any(|s| s.intent == Intent::Discharge && s.power_w > 0.0));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn planner_sleep_overlay_is_opt_in() {
        let cfg = temp_dir("sleep");
        let now = 1_800_000_000i64;
        let start = now - now.rem_euclid(900);
        // Slots: current idle, then three idle slots.
        let mut v = sample_plan(start);
        v["hope_charge_discharges"] = serde_json::json!([0, 0, 0, 0, 0, 0, 0]);
        record_plan_payload(&cfg, &v, "test", now as u64);
        let mut off = input(now + 900, &state_dir(&cfg), false);
        off.now = now + 900;
        let p_off = EmaldoCloudPlanner.plan(&off).unwrap();
        assert!(p_off.slots.iter().all(|s| s.intent == Intent::Idle));
        let mut on = off.clone();
        on.settings.insert("sleep".into(), SettingValue::Bool(true));
        let p_on = EmaldoCloudPlanner.plan(&on).unwrap();
        assert!(p_on.slots.iter().any(|s| s.intent == Intent::Sleep));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn planner_falls_back_when_plan_missing_or_ended() {
        let cfg = temp_dir("missing");
        let now = 1_800_000_000i64;
        let start = now - now.rem_euclid(900);
        let mut inp = input(now, &state_dir(&cfg), false);
        assert!(EmaldoCloudPlanner.plan(&inp).is_err());
        record_plan_payload(&cfg, &sample_plan(start), "test", now as u64);
        inp.now = start + 7 * 900;
        assert!(EmaldoCloudPlanner.plan(&inp).is_err());
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn server_log_redacts_destructive_and_remote_commands() {
        let dir = temp_dir("log");
        let now = 1u64;
        log_server_command(&dir, "dc_act", &serde_json::json!({"lk":"secret"}), now);
        log_server_command(&dir, "reboot_batteries", &serde_json::json!({}), now);
        log_server_command(&dir, "set_schedule", &serde_json::json!({"x":1}), now);
        let text = std::fs::read_to_string(dir.join(SERVER_LOG)).unwrap();
        assert!(text.contains("set_schedule"));
        assert!(!text.contains("dc_act"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("reboot"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
