// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Command dispatch shared by the REST API and MQTT cmd topics. Commands
// either update the persisted policy config (picked up by the policy
// engine within one tick) or enqueue a gated write via the controller.
// Nothing here bypasses control.rs.

use crate::config::Store as ConfigStore;
use crate::control::Controller;
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;

pub struct CmdCtx {
    pub cfg: Arc<ConfigStore>,
    pub telem: Arc<TelemStore>,
    pub ctrl: Arc<Controller>,
    pub walk: Option<Arc<dyn Fn(Vec<u8>) + Send + Sync>>,
    pub ev: Option<crate::ev_ctrl::Hub>,
    pub source: &'static str,
}

/// Decode an MQTT command payload. JSON is preferred so booleans, numbers and
/// objects keep their types; Home Assistant also sends bare command strings
/// (`start`, `auto`, `on`) when `cmd_tpl` is unset, which become strings.
pub fn parse_mqtt_args(payload: &[u8]) -> serde_json::Value {
    if let Ok(value) = serde_json::from_slice(payload) {
        return value;
    }
    match std::str::from_utf8(payload) {
        Ok(text) if !text.trim().is_empty() => serde_json::Value::String(text.trim().to_string()),
        _ => serde_json::Value::Null,
    }
}

/// Home Assistant sends the bare value on a `cmd_t` (`20`, `auto`), while the
/// command handlers read a named field. Wrap a scalar into the field that
/// command expects so both callers work unchanged.
/// Map "quick"/"optimal"/"simple" to (mode, planner); pass plain modes
/// through.
fn mode_and_planner(mode: &str) -> Result<(&'static str, Option<&'static str>), String> {
    match mode {
        "quick" => Ok(("optimize", Some("greedy"))),
        "optimal" => Ok(("optimize", Some("dp"))),
        "simple" => Ok(("optimize", Some("simple"))),
        "patient" => Ok(("optimize", Some("patient"))),
        "auto" => Ok(("auto", None)),
        "idle" => Ok(("idle", None)),
        "charge" => Ok(("charge", None)),
        "discharge" => Ok(("discharge", None)),
        "optimize" => Ok(("optimize", None)),
        other => Err(format!(
            "invalid mode {other:?} (auto|quick|simple|patient|optimal|idle|charge|discharge|optimize)"
        )),
    }
}

fn scalar_arg(cmd: &str, args: &serde_json::Value) -> serde_json::Value {
    if args.is_object() {
        return args.clone();
    }
    let key = match cmd {
        "set_reserve" => "percent",
        "set_charge_limit" | "set_discharge_limit" | "set_grid_limit" => "watts",
        "ev_set_current" => "amps",
        "ev_mode" => "mode",
        "ev_switch" => "action",
        "set_mode" => "mode",
        "heat_film" => "mode",
        // [gridrewards] seam: HA switch sends bare "true"/"false"/"on"/"off".
        "gridrewards_pause" => "paused",
        _ => return args.clone(),
    };
    serde_json::json!({ key: args })
}

/// Deadline for a one-shot override table. Default: 24 h from now. An
/// external controller can pin an absolute deadline instead — `until`
/// (unix seconds) or `expires_in` (seconds from now) — so a table written
/// mid-quarter cannot re-run that quarter tomorrow if the controller is
/// gone. Deadlines only make sense for one-shot tables.
fn override_deadline(
    args: &serde_json::Value,
    repeat: bool,
    clearing: bool,
    now: u64,
) -> Result<u64, String> {
    let until = args["until"].as_u64();
    let expires_in = args["expires_in"].as_u64();
    if until.is_some() && expires_in.is_some() {
        return Err("give either until or expires_in, not both".into());
    }
    if clearing || repeat {
        if until.is_some() || expires_in.is_some() {
            return Err("until/expires_in only applies to a one-shot table".into());
        }
        return Ok(0);
    }
    match (until, expires_in) {
        (Some(t), None) => {
            if t <= now {
                return Err(format!("until {t} is not in the future"));
            }
            Ok(t)
        }
        (None, Some(d)) => {
            if d == 0 {
                return Err("expires_in must be positive".into());
            }
            Ok(now + d)
        }
        (None, None) => Ok(now + 24 * 3600),
        (Some(_), Some(_)) => unreachable!(),
    }
}

/// MQTT command gate (app-level hardening on top of the broker's ACLs):
/// when a `command_token` is configured, a command must present it as its
/// `"token"` field. With no token configured every command is accepted —
/// that is the historical behaviour and keeps existing automations working.
pub fn authorize_mqtt_command(args: &serde_json::Value, secret: &str) -> Result<(), String> {
    if secret.is_empty() {
        return Ok(());
    }
    match args.get("token").and_then(|t| t.as_str()) {
        Some(t) if t == secret => Ok(()),
        _ => Err(
            "unauthorized: mqtt.command_token is set and the command does not carry it as \"token\""
                .into(),
        ),
    }
}

pub fn dispatch(cmd: &str, args: &serde_json::Value, ctx: &CmdCtx) -> Result<String, String> {
    let args = &scalar_arg(cmd, args);
    ctx.telem.add_event(
        "info",
        "cmd",
        format!("{cmd} {}", truncate(&args.to_string(), 120)),
    );
    // [gridrewards] seam: balancing schedule/config verbs (incl. vendor names).
    if crate::gridrewards::commands::handles(cmd) {
        return crate::gridrewards::commands::dispatch(
            cmd,
            args,
            ctx.cfg.gridrewards(),
            &ctx.cfg,
            &ctx.ctrl,
            &ctx.telem,
        );
    }
    match cmd {
        "set_mode" => {
            let mode = args["mode"].as_str().ok_or("missing mode")?;
            // "quick" / "simple" / "optimal" are the three Cost-optimizer
            // planners; they map to mode=optimize + the matching planner, so
            // an HA select whose state is the modes topic
            // (auto|quick|simple|optimal|idle|…) round-trips. `planner` (an
            // explicit {"mode":"optimize","planner":"dp"}) names the model
            // directly — the web UI sends it because the scalar
            // {"mode":"optimize"} would otherwise leave the planner untouched.
            let (mode, mut planner) = mode_and_planner(mode)?;
            if mode == "optimize" {
                if let Some(p) = args["planner"].as_str() {
                    planner = match p {
                        "greedy" | "quick" => Some("greedy"),
                        "simple" => Some("simple"),
                        "patient" => Some("patient"),
                        "dp" | "optimal" => Some("dp"),
                        other => {
                            return Err(format!(
                                "invalid planner {other:?} (greedy|simple|patient|dp)"
                            ))
                        }
                    };
                }
            }
            update_config(ctx, |c| {
                c.policy.mode = mode.to_string();
                if let Some(p) = planner {
                    c.policy.optimizer.planner = p.to_string();
                }
            })?;
            let label = match planner {
                Some("dp") => "optimal",
                Some("simple") => "simple",
                Some("patient") => "patient",
                Some(_) => "quick",
                None => mode,
            };
            Ok(format!("mode set to {label}"))
        }
        "set_charge_limit" | "set_discharge_limit" => {
            let w = args["watts"].as_i64().ok_or("missing watts")?;
            let max_w = i64::from(crate::config::MAX_BATTERY_POWER_W);
            if !(0..=max_w).contains(&w) {
                return Err(format!("watts out of range 0..{max_w} (0 = no limit)"));
            }
            let mut cfg = ctx.cfg.get();
            let current = cfg.policy.clone();
            let which = if cmd == "set_charge_limit" {
                cfg.policy.charge_limit_w = w as i32;
                BatteryPowerLimit::Charge
            } else {
                cfg.policy.discharge_limit_w = w as i32;
                BatteryPowerLimit::Discharge
            };
            validate_battery_power_limit(
                &current,
                &cfg.policy,
                which,
                &ctx.cfg.limits().current(),
            )?;
            ctx.cfg.save(&cfg)?;
            let label = match which {
                BatteryPowerLimit::Charge => "charge",
                BatteryPowerLimit::Discharge => "discharge",
            };
            Ok(format!("{label} limit set to {w} W"))
        }
        "set_reserve" => {
            let pct = args["percent"].as_f64().ok_or("missing percent")?;
            if !(0.0..=100.0).contains(&pct) {
                return Err("percent out of range 0..100".into());
            }
            update_config(ctx, |c| c.policy.reserve_percent = pct)?;
            Ok(format!("reserve set to {pct}%"))
        }
        "ev_start" | "ev_stop" | "ev_set_current" | "ev_charge_now" => {
            let hub = ctx
                .ev
                .as_ref()
                .ok_or("ev controller not running (hardware.ev_enabled is false)")?;
            let action = match cmd {
                "ev_start" => crate::ev_ctrl::Action::Start,
                "ev_stop" => crate::ev_ctrl::Action::Stop,
                "ev_charge_now" => crate::ev_ctrl::Action::ChargeNow,
                _ => crate::ev_ctrl::Action::SetCurrent,
            };
            // 0 A on ev_set_current means "default current for next start"
            // (idle) in ev_ctrl, matching the HA number's min: 0.
            let amps = match args["amps"].as_u64() {
                Some(a) => a as u8,
                None if cmd == "ev_set_current" => return Err("missing amps".into()),
                None => 0,
            };
            let wait = std::time::Duration::from_millis(
                ctx.cfg
                    .get()
                    .hardware
                    .ev_timeout_ms
                    .max(100)
                    .saturating_mul(4)
                    + 2000,
            );
            hub.request(action, amps, ctx.source, wait)
        }
        "ev_switch" => {
            let hub = ctx
                .ev
                .as_ref()
                .ok_or("ev controller not running (hardware.ev_enabled is false)")?;
            let action = match args["action"].as_str() {
                Some("start") => crate::ev_ctrl::Action::Start,
                Some("stop") => crate::ev_ctrl::Action::Stop,
                other => return Err(format!("invalid ev switch payload {other:?}")),
            };
            let wait = std::time::Duration::from_millis(
                ctx.cfg
                    .get()
                    .hardware
                    .ev_timeout_ms
                    .max(100)
                    .saturating_mul(4)
                    + 2000,
            );
            hub.request(action, 0, ctx.source, wait)
        }
        "ev_mode" => {
            let mode = args["mode"]
                .as_str()
                .ok_or("missing mode (manual|pv_excess|cheapest|scheduled)")?;
            let normalized = match mode {
                "auto" | "pv_excess" | "surplus" => "pv_excess",
                "manual" => "manual",
                "cheapest" => "cheapest",
                "scheduled" | "schedule" => "scheduled",
                other => {
                    return Err(format!(
                        "invalid ev mode {other:?} (manual|pv_excess|cheapest|scheduled)"
                    ))
                }
            };
            update_config(ctx, |c| c.hardware.ev_charge_mode = normalized.to_string())?;
            Ok(format!("ev mode set to {normalized}"))
        }
        "set_grid_limit" => {
            let w = args["watts"].as_i64().ok_or("missing watts")?;
            if !(0..=100000).contains(&w) {
                return Err("watts out of range 0..100000".into());
            }
            update_config(ctx, |c| c.policy.grid_limit_w = w as i32)?;
            Ok(format!("grid (anti-reflux) limit set to {w} W"))
        }
        "heat_film" => {
            let mode = args["mode"].as_str().ok_or("missing mode (auto|on|off)")?;
            let normalized = match mode {
                "auto" | "on" | "off" => mode,
                other => return Err(format!("invalid heat_film mode {other:?} (auto|on|off)")),
            };
            update_config(ctx, |c| c.policy.heat_film.mode = normalized.to_string())?;
            Ok(format!("heat film mode set to {normalized}"))
        }
        "set_override" => {
            let slots: Vec<u8> = match args["slots"].as_array() {
                Some(arr) => arr
                    .iter()
                    .map(|v| {
                        v.as_u64()
                            .map(|n| n as u8)
                            .ok_or("slot not a byte".to_string())
                    })
                    .collect::<Result<_, _>>()?,
                None => Vec::new(),
            };
            if !slots.is_empty() && slots.len() != 96 && slots.len() != 192 {
                return Err("slots must be empty, 96, or 192 entries".into());
            }
            let high = args["high"].as_u64().map(|v| v as u8);
            let low = args["low"].as_u64().map(|v| v as u8);
            // Default is one-shot: the table runs for 24 h (every slot
            // exactly once) and is then cleared. repeat=true (or "daily")
            // keeps it repeating every day, the vendor behavior.
            let repeat = match &args["repeat"] {
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::Number(n) => n.as_u64().unwrap_or(0) != 0,
                serde_json::Value::String(s) => {
                    matches!(s.as_str(), "1" | "true" | "daily" | "repeat" | "on")
                }
                _ => false,
            };
            let n = slots.len();
            let until = override_deadline(args, repeat, n == 0, crate::telemetry::now_unix())?;
            // Optional default (empty-table / 0x80 meaning) in the same call.
            let default = args["default"].as_u64().map(|v| v as u8);
            if let Some(d) = default {
                if !matches!(d, 0x80 | 0x00 | 101) {
                    return Err("default must be 0x80 (idle), 0x00 or 101 (cover house)".into());
                }
            }
            // A renewal that only moves `until` (same table, same repeat/high/
            // low/default) and keeps the table non-empty changes nothing the
            // controller relies on, so keep it in RAM and skip the disk write —
            // a 5-minute renewal would otherwise rewrite the config 288×/day.
            let cur = ctx.cfg.get();
            let content_unchanged = n > 0
                && cur.policy.override_slots == slots
                && cur.policy.override_repeat == repeat
                && default.is_none_or(|d| d == cur.policy.override_default)
                && high.is_none_or(|h| h == cur.policy.override_high)
                && low.is_none_or(|l| l == cur.policy.override_low);
            if content_unchanged {
                let mut cfg = cur.clone();
                cfg.policy.override_until = until;
                if let Some(d) = default {
                    cfg.policy.override_default = d;
                }
                ctx.cfg.set_runtime(cfg);
            } else {
                update_config(ctx, |c| {
                    c.policy.override_slots = slots;
                    if let Some(h) = high {
                        c.policy.override_high = h;
                    }
                    if let Some(l) = low {
                        c.policy.override_low = l;
                    }
                    if let Some(d) = default {
                        c.policy.override_default = d;
                    }
                    c.policy.override_repeat = repeat;
                    c.policy.override_until = until;
                    c.policy.override_set_by = if n == 0 {
                        String::new()
                    } else {
                        "mqtt/api".into()
                    };
                    c.policy.override_set_at = if n == 0 {
                        0
                    } else {
                        crate::telemetry::now_unix()
                    };
                })?;
            }
            if n == 0 {
                // A clear is a hand-back: in auto mode the policy engine is
                // hands-off, so the last slot's setpoint would keep running
                // against hardware that nobody steers any more. One gated
                // 0 W write stops the battery; the gates (writes_enabled,
                // rate limit) still apply. Skip it when override_default is an
                // active action (e.g. 101), since the next tick then drives
                // that instead of idling.
                let pol = ctx.cfg.get().policy;
                if pol.mode == "auto" && pol.override_default == 0x80 {
                    ctx.ctrl.request_system(
                        ctx.ctrl.setpoint_register(),
                        0,
                        "cmd",
                        "set_override clear: stop setpoint",
                    );
                }
                return Ok("override cleared (setpoint stopped)".into());
            }
            Ok(if repeat {
                format!("override set ({n} slots, repeats daily)")
            } else {
                format!("override set ({n} slots, one-shot, until {until})")
            })
        }
        "set_override_default" => {
            // What an empty table / 0x80 quarter means in auto mode:
            // 0x80 = idle (hands-off, default), 101 = cover the house.
            let v = args["value"]
                .as_u64()
                .or_else(|| args["default"].as_u64())
                .ok_or("missing value")? as u8;
            if !matches!(v, 0x80 | 0x00 | 101) {
                return Err(
                    "override_default must be 0x80 (idle), 0x00 or 101 (cover house)".into(),
                );
            }
            update_config(ctx, |c| c.policy.override_default = v)?;
            Ok(format!("override_default set to {v:#04x}"))
        }
        // Direct register write for the controlled live window. Passes
        // every control gate (table, range, rate limit, writes_enabled).
        "write_register" => {
            let reg = parse_u16(&args["register"])?;
            let value = args["value"].as_i64().ok_or("missing value")? as i32;
            // A setpoint write to the family steering register (HiSolar
            // 0x0FD8, BST 0xFE1D) also passes protection derating
            // (temperature/cell-voltage/SOC), like any policy setpoint.
            // The other family's MAX_POWER address is not a setpoint here and
            // goes to `request` where Gate 1 refuses it cleanly.
            if reg == ctx.ctrl.setpoint_register() {
                let v = ctx
                    .ctrl
                    .request_system_derated(value, "api", "api write_register");
                if v.clamped {
                    return Ok(format!(
                        "{reg:#06x}={value} derated to {} W ({}) and queued (gated by control)",
                        v.watts,
                        v.summary()
                    ));
                }
            } else {
                ctx.ctrl.request(reg, value, "api", "api write_register");
            }
            Ok(format!(
                "write {reg:#06x}={value} queued (gated by control)"
            ))
        }
        // Read-only holding-register read (fc 0x03) for window validation.
        "read_register" => {
            let reg = parse_u16(&args["register"])?;
            let count = args["count"].as_u64().unwrap_or(1) as u16;
            if count == 0 || count > 16 {
                return Err("count must be 1..16".into());
            }
            ctx.ctrl.read_holding(reg, count)
        }
        "rollback" => ctx.ctrl.rollback(),
        "walk" => {
            let ids: Vec<u8> = (1..=10).chain(240..=250).collect();
            match &ctx.walk {
                Some(f) => {
                    f(ids);
                    Ok("slave walk started; result in state.raw.slave_walk".into())
                }
                None => Err("bus not available".into()),
            }
        }
        _ => Err(format!("unknown command {cmd:?}")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatteryPowerLimit {
    Charge,
    Discharge,
}

/// Refuse an out-of-range or hard-limit-breaking power limit rather than letting
/// `Store::save` clamp it silently. `0` keeps its backend meaning ("no limit").
fn validate_battery_power_limit(
    current: &crate::config::PolicyConfig,
    candidate: &crate::config::PolicyConfig,
    which: BatteryPowerLimit,
    limits: &crate::hardlimits::HardLimits,
) -> Result<(), String> {
    let max_w = crate::config::MAX_BATTERY_POWER_W;
    let (label, watts) = match which {
        BatteryPowerLimit::Charge => ("charge", candidate.charge_limit_w),
        BatteryPowerLimit::Discharge => ("discharge", candidate.discharge_limit_w),
    };
    if !(0..=max_w).contains(&watts) {
        return Err(format!("{label} limit must be 0..{max_w} W (0 = no limit)"));
    }
    if !candidate.power_limits_valid() {
        return Err(format!("max charge and discharge must be 0..{max_w} W"));
    }
    if let Some(why) = limits.new_violation(current, candidate) {
        return Err(why);
    }
    Ok(())
}

fn update_config(ctx: &CmdCtx, f: impl FnOnce(&mut crate::config::Config)) -> Result<(), String> {
    let mut cfg = ctx.cfg.get();
    f(&mut cfg);
    ctx.cfg.save(&cfg)
}

fn parse_u16(v: &serde_json::Value) -> Result<u16, String> {
    if let Some(n) = v.as_u64() {
        return u16::try_from(n).map_err(|_| "register out of range".to_string());
    }
    if let Some(s) = v.as_str() {
        return u16::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| e.to_string());
    }
    Err("register must be a number or 0x-hex string".into())
}

fn truncate(s: &str, n: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(n).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod scalar_payload {
    use super::{parse_mqtt_args, scalar_arg, truncate};
    use serde_json::{json, Value};

    // HA writes a bare value on cmd_t; the handlers read a named field.
    #[test]
    fn bare_numbers_map_to_their_field() {
        assert_eq!(
            scalar_arg("set_reserve", &serde_json::json!(20)),
            serde_json::json!({"percent": 20})
        );
        assert_eq!(
            scalar_arg("set_charge_limit", &serde_json::json!(1500)),
            serde_json::json!({"watts": 1500})
        );
        assert_eq!(
            scalar_arg("set_mode", &serde_json::json!("auto")),
            serde_json::json!({"mode": "auto"})
        );
    }

    // An object is passed through untouched, so the REST/JSON callers and
    // set_override keep their existing shape.
    #[test]
    fn objects_pass_through() {
        let o = serde_json::json!({"percent": 15});
        assert_eq!(scalar_arg("set_reserve", &o), o);
    }

    #[test]
    fn mqtt_payloads_parse_json_then_bare_strings() {
        let cases: &[(&[u8], serde_json::Value)] = &[
            (b"start", json!("start")),
            (b"stop", json!("stop")),
            (b"auto", json!("auto")),
            (b"manual", json!("manual")),
            (b"on", json!("on")),
            (b"off", json!("off")),
            (b"true", json!(true)),
            (b"false", json!(false)),
            (b"  stop \n", json!("stop")),
            (b"1500", json!(1500)),
            (b"\"quoted\"", json!("quoted")),
            (b"\"start\"", json!("start")),
            (b"{\"mode\":\"auto\"}", json!({"mode": "auto"})),
            (b"null", json!(null)),
            (b"", json!(null)),
            (b" \t\r\n ", json!(null)),
        ];
        for (raw, expected) in cases {
            assert_eq!(&parse_mqtt_args(raw), expected, "{raw:?}");
        }
        assert_eq!(parse_mqtt_args(&[0xff, 0xfe, b'a']), Value::Null);
    }

    #[test]
    fn bare_strings_wrap_into_command_fields() {
        let cases: &[(&str, &[u8], &str, &str)] = &[
            ("ev_switch", b"start", "action", "start"),
            ("ev_switch", b"stop", "action", "stop"),
            ("ev_mode", b"auto", "mode", "auto"),
            ("ev_mode", b"manual", "mode", "manual"),
            ("heat_film", b"on", "mode", "on"),
            ("heat_film", b"off", "mode", "off"),
            ("set_mode", b"quick", "mode", "quick"),
        ];
        for (cmd, raw, key, expected) in cases {
            let wrapped = scalar_arg(cmd, &parse_mqtt_args(raw));
            assert_eq!(wrapped[key].as_str(), Some(*expected), "{cmd} {raw:?}");
        }
        assert_eq!(
            scalar_arg("ev_set_current", &parse_mqtt_args(b"0")),
            json!({"amps": 0})
        );
        assert_eq!(
            scalar_arg("gridrewards_pause", &parse_mqtt_args(b"true")),
            json!({"paused": true})
        );
        assert_eq!(
            scalar_arg("gridrewards_pause", &parse_mqtt_args(b"false")),
            json!({"paused": false})
        );
    }

    #[test]
    fn truncate_is_utf8_safe_and_counts_chars() {
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(truncate("exact", 5), "exact");
        // `é` occupies bytes 119..121, straddling byte 120.
        let s = format!("{}é{}", "a".repeat(119), "b".repeat(10));
        let t = truncate(&s, 120);
        assert_eq!(t, format!("{}é…", "a".repeat(119)));
        assert_eq!(t.chars().count(), 121);
        let emoji = format!("{}🚀", "a".repeat(120));
        assert_eq!(truncate(&emoji, 120), format!("{}…", "a".repeat(120)));
        assert_eq!(truncate(&emoji, 121), emoji);
    }
}

#[cfg(test)]
mod command_validation {
    use super::{
        dispatch, parse_mqtt_args, validate_battery_power_limit, BatteryPowerLimit, CmdCtx,
    };
    use crate::config::{PolicyConfig, Store as ConfigStore, MAX_BATTERY_POWER_W};
    use crate::hardlimits::HardLimits;
    use serde_json::json;
    use std::time::Duration;

    fn fixture(tag: &str, hard_max_w: Option<i32>) -> (std::path::PathBuf, CmdCtx) {
        let dir = std::env::temp_dir().join(format!("emaldo-cmd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(max_power_w) = hard_max_w {
            let limits = HardLimits {
                max_power_w,
                ..Default::default()
            };
            std::fs::write(
                dir.join(crate::hardlimits::FILE_NAME),
                serde_json::to_vec(&limits).unwrap(),
            )
            .unwrap();
        }
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let telem = crate::telemetry::Store::new();
        let ctrl = crate::control::Controller::new(
            cfg.clone(),
            telem.clone(),
            crate::bus::Bus::new(),
            dir.clone(),
        );
        let ctx = CmdCtx {
            cfg,
            telem,
            ctrl,
            walk: None,
            ev: None,
            source: "test",
        };
        (dir, ctx)
    }

    #[test]
    fn pure_power_limit_validation_refuses_instead_of_clamping() {
        let current = PolicyConfig::default();
        let hard = HardLimits {
            max_power_w: 6000,
            ..Default::default()
        };
        let mut cand = current.clone();
        cand.charge_limit_w = 6001;
        assert!(
            validate_battery_power_limit(&current, &cand, BatteryPowerLimit::Charge, &hard)
                .is_err()
        );
        cand.charge_limit_w = 6000;
        assert!(
            validate_battery_power_limit(&current, &cand, BatteryPowerLimit::Charge, &hard).is_ok()
        );

        cand.charge_limit_w = MAX_BATTERY_POWER_W;
        assert!(validate_battery_power_limit(
            &current,
            &cand,
            BatteryPowerLimit::Charge,
            &HardLimits::default()
        )
        .is_ok());
        cand.charge_limit_w = MAX_BATTERY_POWER_W + 1;
        assert!(validate_battery_power_limit(
            &current,
            &cand,
            BatteryPowerLimit::Charge,
            &HardLimits::default()
        )
        .is_err());

        cand = current.clone();
        cand.discharge_limit_w = 6001;
        assert!(
            validate_battery_power_limit(&current, &cand, BatteryPowerLimit::Discharge, &hard)
                .is_err()
        );
        cand.discharge_limit_w = -1;
        assert!(
            validate_battery_power_limit(&current, &cand, BatteryPowerLimit::Discharge, &hard)
                .is_err()
        );
        cand.discharge_limit_w = 0;
        assert!(
            validate_battery_power_limit(&current, &cand, BatteryPowerLimit::Discharge, &hard)
                .is_ok()
        );
        assert_eq!(cand.discharge_limit(), MAX_BATTERY_POWER_W);
    }

    #[test]
    fn power_limit_commands_enforce_ranges_and_hard_limits() {
        let (dir, ctx) = fixture("limits-default", None);
        for cmd in ["set_charge_limit", "set_discharge_limit"] {
            dispatch(cmd, &parse_mqtt_args(b"10000"), &ctx).unwrap();
        }
        assert_eq!(ctx.cfg.get().policy.charge_limit_w, 10_000);
        assert_eq!(ctx.cfg.get().policy.discharge_limit_w, 10_000);
        for raw in [&b"10001"[..], b"36000", b"-1", b"2147483648"] {
            for cmd in ["set_charge_limit", "set_discharge_limit"] {
                assert!(
                    dispatch(cmd, &parse_mqtt_args(raw), &ctx).is_err(),
                    "{cmd} {raw:?}"
                );
            }
        }
        assert_eq!(ctx.cfg.get().policy.charge_limit_w, 10_000);
        assert_eq!(ctx.cfg.get().policy.discharge_limit_w, 10_000);

        for cmd in ["set_charge_limit", "set_discharge_limit"] {
            dispatch(cmd, &parse_mqtt_args(b"0"), &ctx).unwrap();
        }
        let pol = ctx.cfg.get().policy;
        assert_eq!((pol.charge_limit_w, pol.discharge_limit_w), (0, 0));
        assert_eq!(pol.charge_limit(), MAX_BATTERY_POWER_W);
        assert_eq!(pol.discharge_limit(), MAX_BATTERY_POWER_W);
        drop(ctx);
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, ctx) = fixture("limits-hard", Some(4500));
        assert_eq!(ctx.cfg.limits().current().max_power_w, 4500);
        for cmd in ["set_charge_limit", "set_discharge_limit"] {
            let before = ctx.cfg.get().policy;
            let err = dispatch(cmd, &parse_mqtt_args(b"6000"), &ctx).unwrap_err();
            assert!(err.contains("hard limit"), "{err}");
            assert_eq!(ctx.cfg.get().policy.charge_limit_w, before.charge_limit_w);
            assert_eq!(
                ctx.cfg.get().policy.discharge_limit_w,
                before.discharge_limit_w
            );
        }
        for cmd in ["set_charge_limit", "set_discharge_limit"] {
            dispatch(cmd, &parse_mqtt_args(b"4500"), &ctx).unwrap();
        }
        assert_eq!(ctx.cfg.get().policy.charge_limit_w, 4500);
        assert_eq!(ctx.cfg.get().policy.discharge_limit_w, 4500);
        let stored = ConfigStore::load(&dir.join("config.json")).unwrap();
        assert_eq!(stored.get().policy.charge_limit_w, 4500);
        drop(stored);
        for cmd in ["set_charge_limit", "set_discharge_limit"] {
            dispatch(cmd, &parse_mqtt_args(b"0"), &ctx).unwrap();
        }
        assert_eq!(ctx.cfg.get().policy.charge_limit_w, 0);
        drop(ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_string_commands_and_pause_reach_command_handlers() {
        let (dir, mut ctx) = fixture("ha-strings", None);
        let (hub, rx) = crate::ev_ctrl::Hub::new();
        ctx.ev = Some(hub);
        let responder = std::thread::spawn(move || {
            for (expected, reply) in [
                (crate::ev_ctrl::Action::Start, "started"),
                (crate::ev_ctrl::Action::Stop, "stopped"),
            ] {
                let cmd = rx
                    .recv_timeout(Duration::from_secs(3))
                    .expect("ev hub command");
                assert_eq!(cmd.action, expected);
                cmd.reply.send(Ok(reply.to_string())).unwrap();
            }
        });
        let r1 = dispatch("ev_switch", &parse_mqtt_args(b"start"), &ctx);
        let r2 = dispatch("ev_switch", &parse_mqtt_args(b"  stop \n"), &ctx);
        responder.join().unwrap();
        assert_eq!(r1.unwrap(), "started");
        assert_eq!(r2.unwrap(), "stopped");

        for (raw, expected) in [
            ("auto", "pv_excess"),
            ("manual", "manual"),
            ("pv_excess", "pv_excess"),
            ("cheapest", "cheapest"),
            ("scheduled", "scheduled"),
        ] {
            dispatch("ev_mode", &parse_mqtt_args(raw.as_bytes()), &ctx).unwrap();
            assert_eq!(ctx.cfg.get().hardware.ev_charge_mode, expected);
        }
        for mode in ["on", "off", "auto"] {
            dispatch("heat_film", &parse_mqtt_args(mode.as_bytes()), &ctx).unwrap();
            assert_eq!(ctx.cfg.get().policy.heat_film.mode, mode);
        }
        for mode in ["auto", "quick", "optimal", "idle"] {
            dispatch("set_mode", &parse_mqtt_args(mode.as_bytes()), &ctx).unwrap();
        }
        assert_eq!(ctx.cfg.get().policy.mode, "idle");
        dispatch("set_mode", &parse_mqtt_args(b"quick"), &ctx).unwrap();
        assert_eq!(ctx.cfg.get().policy.mode, "optimize");
        assert_eq!(ctx.cfg.get().policy.optimizer.planner, "greedy");

        dispatch("gridrewards_pause", &parse_mqtt_args(b"true"), &ctx).unwrap();
        assert!(ctx.cfg.get().gridrewards.paused);
        dispatch("gridrewards_pause", &parse_mqtt_args(b"false"), &ctx).unwrap();
        assert!(!ctx.cfg.get().gridrewards.paused);
        drop(ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ev_set_current_zero_reaches_the_ev_hub() {
        let (dir, mut ctx) = fixture("ev-current-zero", None);
        let (hub, rx) = crate::ev_ctrl::Hub::new();
        ctx.ev = Some(hub);
        let responder = std::thread::spawn(move || {
            let cmd = rx
                .recv_timeout(Duration::from_secs(3))
                .expect("ev hub current command");
            assert_eq!(cmd.action, crate::ev_ctrl::Action::SetCurrent);
            assert_eq!(cmd.amps, 0);
            cmd.reply
                .send(Ok("idle default current set".into()))
                .unwrap();
        });
        let res = dispatch("ev_set_current", &parse_mqtt_args(b"0"), &ctx);
        responder.join().unwrap();
        assert_eq!(res.unwrap(), "idle default current set");
        // Missing `amps` entirely is still refused before reaching the hub.
        assert!(dispatch("ev_set_current", &json!({}), &ctx).is_err());
        drop(ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod override_deadlines {
    use super::override_deadline;

    const NOW: u64 = 1_000_000;

    #[test]
    fn default_is_24h() {
        assert_eq!(
            override_deadline(&serde_json::json!({}), false, false, NOW),
            Ok(NOW + 24 * 3600)
        );
    }

    #[test]
    fn absolute_until_and_relative_expiry() {
        assert_eq!(
            override_deadline(&serde_json::json!({"until": NOW + 900}), false, false, NOW),
            Ok(NOW + 900)
        );
        assert_eq!(
            override_deadline(&serde_json::json!({"expires_in": 1800}), false, false, NOW),
            Ok(NOW + 1800)
        );
    }

    #[test]
    fn bad_deadlines_are_refused() {
        assert!(override_deadline(&serde_json::json!({"until": NOW}), false, false, NOW).is_err());
        assert!(
            override_deadline(&serde_json::json!({"until": NOW - 5}), false, false, NOW).is_err()
        );
        assert!(
            override_deadline(&serde_json::json!({"expires_in": 0}), false, false, NOW).is_err()
        );
        assert!(override_deadline(
            &serde_json::json!({"until": NOW + 900, "expires_in": 900}),
            false,
            false,
            NOW
        )
        .is_err());
        // A repeating table has no deadline.
        assert!(
            override_deadline(&serde_json::json!({"until": NOW + 900}), true, false, NOW).is_err()
        );
        // ... and neither does a clear.
        assert!(
            override_deadline(&serde_json::json!({"expires_in": 900}), false, true, NOW).is_err()
        );
    }

    #[test]
    fn repeating_and_clearing_have_no_deadline() {
        assert_eq!(
            override_deadline(&serde_json::json!({}), true, false, NOW),
            Ok(0)
        );
        assert_eq!(
            override_deadline(&serde_json::json!({}), false, true, NOW),
            Ok(0)
        );
    }
}

#[cfg(test)]
mod mode_mapping {
    use super::mode_and_planner;

    #[test]
    fn quick_and_optimal_select_the_planner() {
        assert_eq!(mode_and_planner("quick"), Ok(("optimize", Some("greedy"))));
        assert_eq!(mode_and_planner("optimal"), Ok(("optimize", Some("dp"))));
    }

    #[test]
    fn simple_and_patient_select_the_simple_family() {
        // The HA "Work mode" select sends these bare labels to cmd/set_mode;
        // both map to mode=optimize with the matching planner.
        assert_eq!(mode_and_planner("simple"), Ok(("optimize", Some("simple"))));
        assert_eq!(
            mode_and_planner("patient"),
            Ok(("optimize", Some("patient")))
        );
    }

    #[test]
    fn explicit_planner_overrides_the_mode() {
        // The web UI sends {"mode":"optimize","planner":"dp"}; the scalar
        // "optimize" alone leaves the planner untouched, which is how Apply
        // used to revert to quick on the next status tick.
        let a = serde_json::json!({ "mode": "optimize", "planner": "dp" });
        let (m, mut planner) = mode_and_planner(a["mode"].as_str().unwrap()).unwrap();
        assert_eq!((m, planner), ("optimize", None));
        planner = match a["planner"].as_str().unwrap() {
            "dp" | "optimal" => Some("dp"),
            _ => None,
        };
        assert_eq!(planner, Some("dp"));
    }

    #[test]
    fn plain_modes_pass_through() {
        assert_eq!(mode_and_planner("auto"), Ok(("auto", None)));
        assert_eq!(mode_and_planner("optimize"), Ok(("optimize", None)));
        assert!(mode_and_planner("bogus").is_err());
    }
}

#[cfg(test)]
mod mqtt_token {
    use super::authorize_mqtt_command;

    #[test]
    fn without_a_configured_token_every_command_is_accepted() {
        assert!(authorize_mqtt_command(&serde_json::json!({"mode": "auto"}), "").is_ok());
        assert!(authorize_mqtt_command(&serde_json::Value::Null, "").is_ok());
    }

    #[test]
    fn with_a_configured_token_the_command_must_carry_it() {
        let good = serde_json::json!({"mode": "auto", "token": "s3cret"});
        assert!(authorize_mqtt_command(&good, "s3cret").is_ok());
        let missing = authorize_mqtt_command(&serde_json::json!({"mode": "auto"}), "s3cret");
        let wrong = authorize_mqtt_command(&serde_json::json!({"token": "nope"}), "s3cret");
        let non_string = authorize_mqtt_command(&serde_json::json!({"token": 5}), "s3cret");
        assert!(missing.is_err() && wrong.is_err() && non_string.is_err());
        // The refusal must not quote the configured secret.
        assert!(!missing.unwrap_err().contains("s3cret"));
        assert!(!wrong.unwrap_err().contains("s3cret"));
    }
}
