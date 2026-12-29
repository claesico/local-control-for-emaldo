// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Passive vendor plan/directive recording and directive/server logs.
//
// `[vendor_cloud] seam` — part of the removable vendor-cloud folder. Incoming
// vendor plan payloads (E2E 0x1A overrides, AI reserve settings, stats replies)
// are captured passively (never executed directly by this software) into a
// small JSON file under `planners/emaldo/` for inspection and diagnostics.
// The old selectable "Emaldo cloud" planner was retired and replaced by the
// local, login-free `Phone` planner (`crate::phone_planner`).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const STORAGE_SUBDIR: &str = "emaldo";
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
const SLOT_SECS: i64 = 900;

/// Passive recording directory (`<config dir>/planners/emaldo/`).
pub fn state_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("planners").join(STORAGE_SUBDIR)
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
                "Result", "result", "data", "Data", "payload", "plan", "schedule", "body", "args",
                "params", "a",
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
/// Payload layout: `[high, low, range_override, slot_count, slots...]`.
/// Byte 2 is `0x00` on app "AI range" tables that still carry real slot
/// targets (same rule as `override_write_args`), so tables with non-`0x80`
/// slots are recorded regardless of byte 2. Only non-96/192 tables,
/// truncated tables and all-`0x80` tables (hands off to AI) carry no plan
/// and are skipped. Returns true when a changed plan was stored.
///
/// Time anchoring verified in bmt-go 2.36.8 `ReserveScheduledAiData`:
/// `parseScheduledBmtpData` (`0x56a8a4`) copies `span[i*k..(i+1)*k]` straight
/// into `HoursData[i]` (no rotation); `GetByTime` (`0x569fd4`) looks up by
/// local clock hour (`absSec()%86400/3600`) and expires entries whose
/// `UpdateAt` (stamped `time.Now()` on import for hours with any byte != 0x80)
/// is older than 24 h (`time.Since > 86400s` resets slices to `0x80`). A
/// 96-slot table is thus clock-indexed over a 24 h window from `now`: indices
/// below the current quarter slot already passed today and next run tomorrow
/// morning. We rotate 96-slot tables into a forward 24 h timeline starting at
/// the current quarter so `VendorCloudPlanner` (linear `start_time + i*gap`)
/// places every slot at its next occurrence. (`0x80` normalizes to `0` here
/// only because the full-plan `VendorPlan` format has no follow-base code;
/// live `0x1A` actuation does not use `VendorPlan` — `set_override` keeps raw
/// `0x80` bytes in `policy.override_slots` where policy treats them as
/// "no override", distinct from `0x00` idle.)
pub fn record_override_plan(config_dir: &Path, payload: &[u8], now: u64) -> bool {
    let high = payload.first().copied().unwrap_or(0);
    let low = payload.get(1).copied().unwrap_or(0);
    let slot_count = *payload.get(3).unwrap_or(&0) as usize;
    let slots_raw = payload.get(4..).unwrap_or(&[]);
    if !matches!(slot_count, 96 | 192) || slots_raw.len() < slot_count {
        return false;
    }
    if slots_raw[..slot_count].iter().all(|&s| s == 0x80) {
        return false;
    }
    let mut slots: Vec<i32> = slots_raw[..slot_count]
        .iter()
        .map(|&s| normalize_slot(i64::from(s)))
        .collect();
    let now_i = i64::try_from(now).unwrap_or(0);
    let (start_time, slots) = if slot_count == 96 {
        let tt = now as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&tt, &mut tm) };
        let now_slot = ((tm.tm_hour * 60 + tm.tm_min) / 15).max(0) as usize;
        slots.rotate_left(now_slot.min(95));
        ((now_i / SLOT_SECS) * SLOT_SECS, slots)
    } else {
        (local_midnight(now_i), slots)
    };
    let plan = VendorPlan {
        recorded_at: now,
        source: "e2e:0x1a".to_string(),
        start_time,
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
    let smart = deep_i64_field(value, "srt", 0).unwrap_or(0).clamp(0, 100) as i32;
    let emergency = deep_i64_field(value, "ert", 0).unwrap_or(0).clamp(0, 100) as i32;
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

/// SchedulesData array: `sd` at the top level, inside `a`
/// (`ReserveAiScheduledSetting` inside `ReserveSettings`), or wrapped in a
/// magic-directive envelope (`payload`, `data`, `body`, …).
fn schedules_data(value: &Value) -> Option<&Vec<Value>> {
    fn find(v: &Value, depth: usize) -> Option<&Vec<Value>> {
        if depth > 6 {
            return None;
        }
        if let Some(arr) = v.get("sd").and_then(|x| x.as_array()) {
            if !arr.is_empty() && arr.iter().all(|x| x.is_number()) {
                return Some(arr);
            }
        }
        v.as_object()?
            .values()
            .find_map(|child| find(child, depth + 1))
    }
    find(value, 0)
}

fn deep_i64_field(v: &Value, key: &str, depth: usize) -> Option<i64> {
    if depth > 6 {
        return None;
    }
    if let Some(n) = v.get(key).and_then(|x| x.as_i64()) {
        return Some(n);
    }
    v.as_object()?
        .values()
        .find_map(|child| deep_i64_field(child, key, depth + 1))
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
/// True when a server command name must never have its body written to disk
/// (remote-support keys, reset/reboot and OTA payloads).
pub fn server_command_redacted(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("dc_act")
        || lower.contains("diag")
        || lower.contains("reboot")
        || lower.contains("reset")
        || lower.contains("restart")
        || lower.contains("upgrade")
        || lower.contains("ota")
        || lower.contains("firmware")
}

pub fn log_server_command(config_dir: &Path, name: &str, value: &Value, now: u64) {
    if server_command_redacted(name) {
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

/// Parse a cloud directive body into a JSON-shaped `Value`: UTF-8 JSON first
/// (E2E CloudConn bodies are JSON), then MessagePack (some magic directives /
/// MQTT deliveries use msgpack). Only object or array roots are accepted so
/// random binary cannot parse as a bare scalar.
pub fn parse_directive_value(bytes: &[u8]) -> Option<Value> {
    let b = trim_ascii(bytes);
    if b.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_slice::<Value>(b) {
        if v.is_object() || v.is_array() {
            return Some(v);
        }
    }
    let mut pos = 0usize;
    let v = msgpack_value(b, &mut pos, 0)?;
    (pos == b.len() && (v.is_object() || v.is_array())).then_some(v)
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while matches!(b.first(), Some(c) if c.is_ascii_whitespace()) {
        b = &b[1..];
    }
    while matches!(b.last(), Some(c) if c.is_ascii_whitespace()) {
        b = &b[..b.len() - 1];
    }
    b
}

fn mp_take<'a>(b: &'a [u8], pos: &mut usize, n: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(n)?;
    if end > b.len() {
        return None;
    }
    let s = &b[*pos..end];
    *pos = end;
    Some(s)
}

fn mp_u16(b: &[u8], pos: &mut usize) -> Option<u16> {
    let s = mp_take(b, pos, 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn mp_u32(b: &[u8], pos: &mut usize) -> Option<u32> {
    let s = mp_take(b, pos, 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn mp_u64(b: &[u8], pos: &mut usize) -> Option<u64> {
    let s = mp_take(b, pos, 8)?;
    Some(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn mp_str(b: &[u8], pos: &mut usize, n: usize) -> Option<String> {
    let s = mp_take(b, pos, n)?;
    std::str::from_utf8(s).ok().map(|s| s.to_string())
}

fn mp_key(v: Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn msgpack_value(b: &[u8], pos: &mut usize, depth: usize) -> Option<Value> {
    if depth > 32 {
        return None;
    }
    let lead = *mp_take(b, pos, 1)?.first()?;
    // Positive fixint / negative fixint
    if lead <= 0x7f {
        return Some(json!(lead as i64));
    }
    if lead >= 0xe0 {
        return Some(json!(lead as i8 as i64));
    }
    // fixmap (0x80..=0x8f)
    if lead & 0xf0 == 0x80 {
        return mp_map(b, pos, (lead & 0x0f) as usize, depth);
    }
    // fixarray (0x90..=0x9f)
    if lead & 0xf0 == 0x90 {
        return mp_array(b, pos, (lead & 0x0f) as usize, depth);
    }
    // fixstr (0xa0..=0xbf)
    if lead & 0xe0 == 0xa0 {
        return mp_str(b, pos, (lead & 0x1f) as usize).map(Value::String);
    }
    match lead {
        0xc0 => Some(Value::Null),
        0xc2 => Some(Value::Bool(false)),
        0xc3 => Some(Value::Bool(true)),
        0xc4..=0xc6 => {
            let n = match lead {
                0xc4 => *mp_take(b, pos, 1)?.first()? as usize,
                0xc5 => mp_u16(b, pos)? as usize,
                _ => mp_u32(b, pos)? as usize,
            };
            let raw = mp_take(b, pos, n)?;
            Some(Value::Array(raw.iter().map(|x| json!(*x as u64)).collect()))
        }
        0xca => {
            let bits = mp_u32(b, pos)?;
            serde_json::Number::from_f64(f32::from_bits(bits) as f64).map(Value::Number)
        }
        0xcb => {
            let bits = mp_u64(b, pos)?;
            serde_json::Number::from_f64(f64::from_bits(bits)).map(Value::Number)
        }
        0xcc => Some(json!(*mp_take(b, pos, 1)?.first()? as u64)),
        0xcd => Some(json!(mp_u16(b, pos)? as u64)),
        0xce => Some(json!(mp_u32(b, pos)? as u64)),
        0xcf => Some(json!(mp_u64(b, pos)?)),
        0xd0 => Some(json!(*mp_take(b, pos, 1)?.first()? as i8 as i64)),
        0xd1 => {
            let s = mp_take(b, pos, 2)?;
            Some(json!(i16::from_be_bytes([s[0], s[1]]) as i64))
        }
        0xd2 => Some(json!(mp_u32(b, pos)? as i32 as i64)),
        0xd3 => Some(json!(mp_u64(b, pos)? as i64)),
        0xd9..=0xdb => {
            let n = match lead {
                0xd9 => *mp_take(b, pos, 1)?.first()? as usize,
                0xda => mp_u16(b, pos)? as usize,
                _ => mp_u32(b, pos)? as usize,
            };
            mp_str(b, pos, n).map(Value::String)
        }
        0xdc => {
            let n = mp_u16(b, pos)? as usize;
            mp_array(b, pos, n, depth)
        }
        0xdd => {
            let n = mp_u32(b, pos)? as usize;
            mp_array(b, pos, n, depth)
        }
        0xde => {
            let n = mp_u16(b, pos)? as usize;
            mp_map(b, pos, n, depth)
        }
        0xdf => {
            let n = mp_u32(b, pos)? as usize;
            mp_map(b, pos, n, depth)
        }
        _ => None, // ext types and reserved 0xc1 are not JSON directives
    }
}

fn mp_array(b: &[u8], pos: &mut usize, n: usize, depth: usize) -> Option<Value> {
    // Every element takes at least 1 byte; never pre-allocate past input size.
    if n > b.len().saturating_sub(*pos) {
        return None;
    }
    let mut out = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        out.push(msgpack_value(b, pos, depth + 1)?);
    }
    Some(Value::Array(out))
}

fn mp_map(b: &[u8], pos: &mut usize, n: usize, depth: usize) -> Option<Value> {
    // Every pair takes at least 2 bytes (key byte + value byte).
    if n > b.len().saturating_sub(*pos) / 2 {
        return None;
    }
    let mut map = serde_json::Map::new();
    for _ in 0..n {
        let k = msgpack_value(b, pos, depth + 1)?;
        let k = mp_key(k)?;
        let v = msgpack_value(b, pos, depth + 1)?;
        map.insert(k, v);
    }
    Some(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn override_payload(head_slots: &[u8]) -> Vec<u8> {
        let mut slots = [0x80u8; 96];
        slots[..head_slots.len()].copy_from_slice(head_slots);
        let mut p = vec![15u8, 15, 1, 96];
        p.extend_from_slice(&slots);
        p
    }

    fn test_now_slot(now: u64) -> usize {
        let tt = now as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&tt, &mut tm) };
        ((tm.tm_hour * 60 + tm.tm_min) / 15).max(0) as usize
    }

    #[test]
    fn record_override_plan_stores_actionable_table() {
        let cfg = temp_dir("ovr");
        let now = 1_800_000_000u64;
        let now_slot = test_now_slot(now);
        // Place follow-smart, charge-to-60%, follow-smart, discharge-to-56%
        // in consecutive clock slots starting at the current quarter slot.
        let mut raw = vec![0x80u8; 96];
        raw[now_slot] = 0x80;
        raw[(now_slot + 1) % 96] = 60;
        raw[(now_slot + 2) % 96] = 0x80;
        raw[(now_slot + 3) % 96] = 200;
        let payload = override_payload(&raw);
        assert!(record_override_plan(&cfg, &payload, now));
        let stored = load_plan(&plan_path(&cfg)).unwrap();
        assert_eq!(stored.source, "e2e:0x1a");
        assert_eq!(stored.gap_secs, SLOT_SECS);
        assert_eq!(stored.slots.len(), 96);
        assert_eq!(&stored.slots[..4], &[0, 60, 0, -56]);
        assert!(stored.slots[4..].iter().all(|s| *s == 0));
        assert_eq!(stored.smart, 15);
        assert_eq!(stored.emergency, 15);
        // start_time is the current quarter-hour slot start (forward 24 h table).
        let now_i = now as i64;
        assert_eq!(stored.start_time, (now_i / SLOT_SECS) * SLOT_SECS);
        assert!(stored.start_time <= now_i && now_i - stored.start_time < SLOT_SECS);
        // identical re-send: refresh only
        assert!(!record_override_plan(&cfg, &payload, now + 5));
        assert_eq!(load_plan(&plan_path(&cfg)).unwrap().recorded_at, now + 5);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn record_override_plan_wraps_past_clock_slots_into_tomorrow() {
        let cfg = temp_dir("ovrwrap");
        let now = 1_800_000_000u64;
        let now_i = now as i64;
        let now_slot = test_now_slot(now);
        // Every clock slot gets a distinct-ish non-sentinel value so we can
        // verify the exact permutation of all 96 slots after rotation.
        let mut raw = [0x80u8; 96];
        for (i, v) in raw.iter_mut().enumerate() {
            *v = (1 + (i % 100)) as u8; // 1..=100 charge targets, never 0x80
        }
        let mut p = vec![50u8, 20, 1, 96];
        p.extend_from_slice(&raw);
        assert!(record_override_plan(&cfg, &p, now));
        let stored = load_plan(&plan_path(&cfg)).unwrap();
        assert_eq!(stored.slots.len(), 96);
        assert_eq!(stored.start_time, (now_i / SLOT_SECS) * SLOT_SECS);

        for (orig_idx, &raw_byte) in raw.iter().enumerate() {
            // Rotated position in stored.slots:
            let k = (orig_idx + 96 - now_slot) % 96;
            assert_eq!(
                stored.slots[k],
                i32::from(raw_byte),
                "slot orig {orig_idx} at rotated {k}"
            );
            let entry_start = stored.start_time + k as i64 * SLOT_SECS;
            assert!(
                entry_start + SLOT_SECS > now_i,
                "slot {orig_idx} placed in the past: {entry_start} <= {now_i}"
            );
            // Clock time-of-day (seconds within local day via localtime_r) matches orig_idx*900:
            let tt = entry_start as libc::time_t;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            unsafe { libc::localtime_r(&tt, &mut tm) };
            let local_sec = tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec;
            assert_eq!(
                local_sec,
                (orig_idx * 900) as libc::c_int,
                "orig {orig_idx}"
            );
        }
        // Explicit midnight wrap example: original slot 0 (00:00) is at k = 96 - now_slot;
        // when now_slot > 0 its timestamp is strictly after `now` (tomorrow, not today 00:00).
        if now_slot > 0 {
            let k0 = 96 - now_slot;
            assert!(stored.start_time + k0 as i64 * SLOT_SECS > now_i);
        }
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
        // byte 2 = 0 (AI range) on an all-0x80 table: hands off to AI
        let mut clear = vec![15u8, 15, 0, 96];
        clear.extend_from_slice(&[0x80u8; 96]);
        assert!(!record_override_plan(&cfg, &clear, now));
        // non-standard slot count (2) is not a day table
        let short = vec![15u8, 15, 0, 2, 60, 60];
        assert!(!record_override_plan(&cfg, &short, now));
        // range=1 non-standard count (4) is also not a day table
        let short2 = vec![15u8, 15, 1, 4, 60, 60, 60, 60];
        assert!(!record_override_plan(&cfg, &short2, now));
        // truncated 96-slot table (count=96, fewer slot bytes)
        let mut trunc = vec![15u8, 15, 0, 96];
        trunc.extend_from_slice(&[60u8; 20]);
        assert!(!record_override_plan(&cfg, &trunc, now));
        assert!(!record_override_plan(&cfg, &[15, 15, 1, 4, 60], now));
        assert!(load_plan(&plan_path(&cfg)).is_none());
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn record_override_plan_records_ai_range_byte_zero_with_slots() {
        let cfg = temp_dir("ovr_ai0");
        let now = 1_800_000_000u64;
        // App sends byte 2 = 0 ("AI range") with 96 real slots (non-0x80).
        let mut payload = vec![76u8, 18, 0, 96];
        let mut slots = [0x80u8; 96];
        slots[10] = 90;
        slots[20] = 200; // discharge-to 56% (256-200)
        payload.extend_from_slice(&slots);
        assert!(record_override_plan(&cfg, &payload, now));
        let stored = load_plan(&plan_path(&cfg)).unwrap();
        assert_eq!(stored.source, "e2e:0x1a");
        assert_eq!(stored.slots.len(), 96);
        let now_slot = test_now_slot(now);
        assert_eq!(stored.slots[(10 + 96 - now_slot) % 96], 90);
        assert_eq!(stored.slots[(20 + 96 - now_slot) % 96], -56);
        assert_eq!(stored.smart, 76);
        assert_eq!(stored.emergency, 18);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn mp_put_str(out: &mut Vec<u8>, s: &str) {
        assert!(s.len() < 32);
        out.push(0xa0 | s.len() as u8);
        out.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn parse_directive_value_handles_json_msgpack_and_rejects_garbage() {
        let j = parse_directive_value(b"{\"a\":{\"sd\":[1,-2]}}").unwrap();
        assert_eq!(j.pointer("/a/sd/0").and_then(|v| v.as_i64()), Some(1));
        assert!(parse_directive_value(b"123").is_none());
        assert!(parse_directive_value(&[0xff, 0x00, 0x01, 0x99]).is_none());

        // msgpack: {"cmd":"set_reserve_setting","payload":{"m":2,"a":{"srt":76,"ert":15,"sd":[...]}}}
        let mut mp: Vec<u8> = vec![0x82]; // map(2)
        mp_put_str(&mut mp, "cmd");
        mp_put_str(&mut mp, "set_reserve_setting");
        mp_put_str(&mut mp, "payload");
        mp.push(0x82); // map(2)
        mp_put_str(&mut mp, "m");
        mp.push(0x02);
        mp_put_str(&mut mp, "a");
        mp.push(0x83); // map(3)
        mp_put_str(&mut mp, "srt");
        mp.push(76);
        mp_put_str(&mut mp, "ert");
        mp.push(15);
        mp_put_str(&mut mp, "sd");
        mp.push(0xdc); // array16(24)
        mp.extend_from_slice(&24u16.to_be_bytes());
        for i in 0..24 {
            if i == 20 {
                mp.push(90); // positive fixint 90
            } else if i == 22 {
                mp.push(0xd0); // int8
                mp.push((-40i8) as u8);
            } else {
                mp.push(0xd0); // int8 -128 (follow-smart sentinel)
                mp.push(0x80);
            }
        }

        let v = parse_directive_value(&mp).expect("msgpack directive parses");
        assert_eq!(
            v.get("cmd").and_then(|c| c.as_str()),
            Some("set_reserve_setting")
        );

        // Trailing garbage is rejected
        let mut mp_bad = mp.clone();
        mp_bad.push(0x00);
        assert!(parse_directive_value(&mp_bad).is_none());

        // Wrapped ReserveSettings `sd` records into a plan
        let cfg = temp_dir("mp_sd");
        assert!(record_reserve_settings(&cfg, &v, 1_800_000_000));
        let stored = load_plan(&plan_path(&cfg)).unwrap();
        assert_eq!(stored.slots.len(), 24);
        assert_eq!(stored.slots[20], 90);
        assert_eq!(stored.slots[22], -40);
        assert_eq!(stored.smart, 76);
        assert_eq!(stored.emergency, 15);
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
