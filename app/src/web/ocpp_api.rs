// SPDX-License-Identifier: GPL-3.0-only
//
// Web endpoints for the car charger: its status, the pause/resume control and
// the charging settings. The charge point's password is never sent back.

use std::io::Write;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{respond_json, WebServer};
use crate::config::OcppChargerConfig;
use crate::ev_control::{
    dual_charger_warning, OcppChargeMode, Priority, MAX_CURRENT_A, MIN_CURRENT_A,
};
use crate::ev_driver::EvHub;
use crate::ev_schedule::{self, OutsideMode, ScheduleMode};
use crate::ocpp_server;
use crate::telemetry::now_unix;

type Outcome = Result<Value, (u16, String)>;

fn bad_request(message: impl Into<String>) -> (u16, String) {
    (400, message.into())
}

impl WebServer {
    /// Install the car charger's control once the driver has started it.
    pub fn set_ocpp(&self, hub: Arc<EvHub>) {
        let _ = self.ocpp.set(hub);
    }

    /// Handle `GET` or `POST /api/v1/ocpp`. The caller has checked the session.
    pub(super) fn ocpp_api(&self, stream: &mut impl Write, method: &str, body: &[u8]) {
        let outcome = match method {
            "GET" => Ok(self.ocpp_view()),
            "POST" => self.ocpp_change(body),
            _ => Err((405, "method not allowed".into())),
        };
        let _ = match outcome {
            Ok(value) => respond_json(stream, 200, &value),
            Err((status, error)) => respond_json(stream, status, &json!({ "error": error })),
        };
    }

    fn ocpp_view(&self) -> Value {
        let config = self.cfg.get();
        let ev = &config.policy.ocpp_charger;
        let hub = self.ocpp.get();
        let status = hub.map(|h| h.status()).unwrap_or_default();
        let (connected, charge_point, vehicle) = match hub {
            Some(h) => {
                let link = ocpp_server::lock(&h.link);
                let point = link.point();
                (
                    link.connected(),
                    json!({
                        "vendor": point.vendor,
                        "model": point.model,
                        "connector_status": point.connector_status,
                        "charging": point.transaction_id.is_some(),
                    }),
                    json!({
                        "power_w": point.meter.power_w,
                        "energy_kwh": point.meter.energy_kwh,
                        "current_a": point.meter.current_offered_a,
                        "phase_a": point.meter.current_a,
                    }),
                )
            }
            None => (false, json!({}), json!({})),
        };
        let now = now_unix();
        let charge_now_left_s = self
            .cfg
            .charge_now()
            .active_until(now, u64::from(ev.charge_now_hours) * 3600)
            .map_or(0, |until| until - now);
        json!({
            "enabled": ev.enabled,
            "paused": ev.paused,
            "max_current_a": ev.max_current_a,
            "min_current_a": ev.min_current_a,
            "phases": ev.phases,
            "priority": ev.priority,
            "charge_from_battery_discharge": ev.charge_from_battery_discharge,
            "in_grid_meter": ev.in_grid_meter,
            "night_start": ev.night_start,
            "night_end": ev.night_end,
            "schedule_mode": ev.schedule_mode,
            "outside_mode": ev.outside_mode,
            "charge_now_hours": ev.charge_now_hours,
            "charge_mode": ev.charge_mode,
            "ready_by": ev.ready_by,
            "target_kwh": ev.target_kwh,
            "manual_start_a": hub.and_then(|h| h.manual_start_a()),
            "charge_now": { "active": charge_now_left_s > 0, "left_s": charge_now_left_s },
            "ocpp_port": ev.ocpp_port,
            "password_set": !ev.ocpp_password.is_empty(),
            "listening_port": hub.map_or(0, |h| h.listen_port),
            // Only an enabled charger that is not listening on its port needs a restart.
            "restart_needed": ev.enabled && hub.is_some_and(|h| h.listen_port != ev.ocpp_port),
            "fuse": {
                "enabled": config.policy.fuse_guard.enabled,
                "limit_a": config.policy.fuse_guard.limit_a(),
            },
            "limits": { "min_current_a": MIN_CURRENT_A, "max_current_a": MAX_CURRENT_A },
            "connected": connected,
            "charge_point": charge_point,
            "vehicle": vehicle,
            "status": status,
        })
    }

    /// `{"action":"pause"}` / `{"action":"resume"}`, or `{"settings":{...}}` with any of
    /// `enabled`, `max_current_a`, `phases`, `priority`, `charge_from_battery_discharge`.
    fn ocpp_change(&self, body: &[u8]) -> Outcome {
        let request: Value =
            serde_json::from_slice(body).map_err(|e| bad_request(format!("bad request: {e}")))?;
        if let Some(action) = request["action"].as_str() {
            return match action {
                "pause" => {
                    if let Some(h) = self.ocpp.get() {
                        h.clear_manual();
                    }
                    self.telem
                        .add_event("warn", "ocpp", "charging paused from the web");
                    self.ocpp_update(|ev| ev.paused = true)
                }
                "resume" => {
                    self.telem
                        .add_event("info", "ocpp", "charging resumed from the web");
                    self.ocpp_update(|ev| ev.paused = false)
                }
                "start" => {
                    let ev = &self.cfg.get().policy.ocpp_charger;
                    if !ev.enabled {
                        return Err(bad_request("switch the car charger on first"));
                    }
                    let a = request["current_a"]
                        .as_u64()
                        .map(|a| a as u32)
                        .unwrap_or(ev.max_current_a);
                    if !(ev.min_current_a..=ev.max_current_a).contains(&a) {
                        return Err(bad_request(format!(
                            "current_a must be {} to {} A",
                            ev.min_current_a, ev.max_current_a
                        )));
                    }
                    if let Some(h) = self.ocpp.get() {
                        h.start_manual(a);
                    }
                    self.telem.add_event(
                        "info",
                        "ocpp",
                        format!("manual start requested at {a} A"),
                    );
                    Ok(self.ocpp_view())
                }
                "stop" => {
                    if let Some(h) = self.ocpp.get() {
                        h.clear_manual();
                        let tx = ocpp_server::lock(&h.link).point().transaction_id;
                        if let (Some(id), true) = (tx, self.cfg.get().control.writes_enabled) {
                            ocpp_server::lock(&h.link).command(crate::ocpp::remote_stop(id));
                        }
                    }
                    self.telem
                        .add_event("info", "ocpp", "stop requested from the web");
                    Ok(self.ocpp_view())
                }
                "charge_now" => self.charge_now(true),
                "cancel_charge_now" => self.charge_now(false),
                other => Err(bad_request(format!("unknown action {other}"))),
            };
        }
        let settings = request.get("settings").cloned().unwrap_or(request);
        let parsed = parse_settings(&settings)?;
        self.ocpp_update(|ev| parsed.apply(ev))
    }

    /// Start or cancel "Charge now" (for the configured hours). It needs the
    /// charger switched on; the fuse guard and the other safety rules still
    /// apply while it runs.
    fn charge_now(&self, start: bool) -> Outcome {
        if start {
            let hours = self.cfg.get().policy.ocpp_charger.charge_now_hours;
            if !self.cfg.get().policy.ocpp_charger.enabled {
                return Err(bad_request("switch the car charger on first"));
            }
            let until = self
                .cfg
                .charge_now()
                .start(now_unix(), u64::from(hours) * 3600)
                .map_err(|e| (500, e))?;
            self.telem.add_event(
                "info",
                "ocpp",
                format!("charge now started for {hours} h, until {until}"),
            );
        } else {
            self.cfg.charge_now().stop().map_err(|e| (500, e))?;
            self.telem.add_event("info", "ocpp", "charge now cancelled");
        }
        Ok(self.ocpp_view())
    }

    /// Change the charger settings and save the whole document. The minimal
    /// current may not exceed the maximal one; the other values were checked.
    fn ocpp_update(&self, change: impl FnOnce(&mut OcppChargerConfig)) -> Outcome {
        let mut config = self.cfg.get();
        change(&mut config.policy.ocpp_charger);
        if config.policy.ocpp_charger.min_current_a > config.policy.ocpp_charger.max_current_a {
            return Err(bad_request(
                "the minimal current cannot be above the maximal current",
            ));
        }
        config.policy.clamp_power_limits();
        if let Some(w) = dual_charger_warning(&config) {
            self.telem.add_event("warn", "ocpp", w);
        }
        self.cfg.save(&config).map_err(|e| (500, e))?;
        Ok(self.ocpp_view())
    }
}

/// Settings from a request. Each field is optional; absent ones are kept.
#[derive(Debug, Default, PartialEq)]
struct Settings {
    enabled: Option<bool>,
    max_current_a: Option<u32>,
    phases: Option<u32>,
    priority: Option<Priority>,
    charge_from_battery_discharge: Option<bool>,
    in_grid_meter: Option<bool>,
    ocpp_port: Option<u16>,
    /// Some("") clears the password; the masked placeholder keeps the stored one.
    ocpp_password: Option<String>,
    min_current_a: Option<u32>,
    night_start: Option<String>,
    night_end: Option<String>,
    schedule_mode: Option<ScheduleMode>,
    outside_mode: Option<OutsideMode>,
    charge_now_hours: Option<u32>,
    charge_mode: Option<OcppChargeMode>,
    ready_by: Option<String>,
    target_kwh: Option<f64>,
}

impl Settings {
    fn apply(&self, ev: &mut OcppChargerConfig) {
        if let Some(v) = self.min_current_a {
            ev.min_current_a = v;
        }
        if let Some(v) = self.charge_mode {
            ev.charge_mode = v;
        }
        if let Some(v) = self.charge_now_hours {
            ev.charge_now_hours = v;
        }
        if let Some(v) = &self.night_start {
            ev.night_start = v.clone();
        }
        if let Some(v) = &self.night_end {
            ev.night_end = v.clone();
        }
        if let Some(v) = &self.ready_by {
            ev.ready_by = v.clone();
        }
        if let Some(v) = self.target_kwh {
            ev.target_kwh = v;
        }
        if let Some(v) = self.schedule_mode {
            ev.schedule_mode = v;
        }
        if let Some(v) = self.outside_mode {
            ev.outside_mode = v;
        }
        if let Some(v) = self.enabled {
            ev.enabled = v;
        }
        if let Some(v) = self.ocpp_port {
            ev.ocpp_port = v;
        }
        if let Some(v) = &self.ocpp_password {
            if v != MASKED_PASSWORD {
                ev.ocpp_password = v.clone();
            }
        }
        if let Some(v) = self.max_current_a {
            ev.max_current_a = v;
        }
        if let Some(v) = self.phases {
            ev.phases = v;
        }
        if let Some(v) = self.priority {
            ev.priority = v;
        }
        if let Some(v) = self.charge_from_battery_discharge {
            ev.charge_from_battery_discharge = v;
        }
        if let Some(v) = self.in_grid_meter {
            ev.in_grid_meter = v;
        }
    }
}

/// Shown in place of the stored password; sending it back keeps the stored one.
const MASKED_PASSWORD: &str = "********";

/// Reject out-of-range values with a message, rather than quietly changing them.
fn parse_settings(v: &Value) -> Result<Settings, (u16, String)> {
    let mut s = Settings::default();
    if let Some(n) = v.get("ocpp_port") {
        match n.as_u64().and_then(|p| u16::try_from(p).ok()) {
            Some(p) if crate::config::OCPP_PORT_RANGE.contains(&p) => s.ocpp_port = Some(p),
            _ => return Err(bad_request("ocpp_port must be 1024 to 65535")),
        }
    }
    if let Some(p) = v.get("ocpp_password") {
        s.ocpp_password = Some(
            p.as_str()
                .ok_or_else(|| bad_request("ocpp_password must be text"))?
                .to_string(),
        );
    }
    if let Some(b) = v.get("enabled") {
        s.enabled = Some(
            b.as_bool()
                .ok_or_else(|| bad_request("enabled must be true or false"))?,
        );
    }
    if let Some(n) = v.get("max_current_a") {
        let a = n
            .as_u64()
            .ok_or_else(|| bad_request("max_current_a must be a whole number"))?;
        if !(u64::from(MIN_CURRENT_A)..=u64::from(MAX_CURRENT_A)).contains(&a) {
            return Err(bad_request(format!(
                "max_current_a must be {MIN_CURRENT_A} to {MAX_CURRENT_A} A"
            )));
        }
        s.max_current_a = Some(a as u32);
    }
    if let Some(n) = v.get("min_current_a") {
        let a = n
            .as_u64()
            .ok_or_else(|| bad_request("min_current_a must be a whole number"))?;
        if !(u64::from(MIN_CURRENT_A)..=u64::from(MAX_CURRENT_A)).contains(&a) {
            return Err(bad_request(format!(
                "min_current_a must be {MIN_CURRENT_A} to {MAX_CURRENT_A} A"
            )));
        }
        s.min_current_a = Some(a as u32);
    }
    if let Some(n) = v.get("charge_now_hours") {
        let h = n
            .as_u64()
            .ok_or_else(|| bad_request("charge_now_hours must be a whole number"))?;
        if !(1..=u64::from(crate::ev_charge_now::MAX_CHARGE_NOW_HOURS)).contains(&h) {
            return Err(bad_request(format!(
                "charge_now_hours must be 1 to {} hours",
                crate::ev_charge_now::MAX_CHARGE_NOW_HOURS
            )));
        }
        s.charge_now_hours = Some(h as u32);
    }
    if let Some(m) = v.get("charge_mode") {
        s.charge_mode = Some(match m.as_str() {
            Some("schedule") => OcppChargeMode::Schedule,
            Some("cheapest") => OcppChargeMode::Cheapest,
            Some("direct") => OcppChargeMode::Direct,
            Some("pv_excess") => OcppChargeMode::PvExcess,
            Some("manual") => OcppChargeMode::Manual,
            _ => {
                return Err(bad_request(
                    "charge_mode must be schedule, cheapest, direct, pv_excess or manual",
                ))
            }
        });
    }
    if let Some(text) = v.get("ready_by") {
        let text = text
            .as_str()
            .ok_or_else(|| bad_request("ready_by must be text"))?;
        if !text.is_empty() && ev_schedule::parse_hhmm(text).is_none() {
            return Err(bad_request("ready_by must be a time as HH:MM (or empty)"));
        }
        s.ready_by = Some(text.to_string());
    }
    if let Some(n) = v.get("target_kwh") {
        let k = n
            .as_f64()
            .ok_or_else(|| bad_request("target_kwh must be a number"))?;
        if !k.is_finite() || !(0.0..=100.0).contains(&k) {
            return Err(bad_request("target_kwh must be 0 to 100 kWh"));
        }
        s.target_kwh = Some(k);
    }
    for (key, field) in [
        ("night_start", &mut s.night_start),
        ("night_end", &mut s.night_end),
    ] {
        if let Some(text) = v.get(key) {
            let text = text
                .as_str()
                .ok_or_else(|| bad_request(format!("{key} must be text")))?;
            if ev_schedule::parse_hhmm(text).is_none() {
                return Err(bad_request(format!("{key} must be a time as HH:MM")));
            }
            *field = Some(text.to_string());
        }
    }
    if let Some(m) = v.get("schedule_mode") {
        s.schedule_mode = Some(match m.as_str() {
            Some("cheap_only") => ScheduleMode::CheapOnly,
            Some("avoid_high") => ScheduleMode::AvoidHigh,
            Some("follow_schedule") => ScheduleMode::FollowSchedule,
            _ => {
                return Err(bad_request(
                    "schedule_mode must be cheap_only, avoid_high or follow_schedule",
                ))
            }
        });
    }
    if let Some(m) = v.get("outside_mode") {
        s.outside_mode = Some(match m.as_str() {
            Some("low") => OutsideMode::Low,
            Some("not_high") => OutsideMode::NotHigh,
            Some("off") => OutsideMode::Off,
            _ => return Err(bad_request("outside_mode must be low, not_high or off")),
        });
    }
    if let Some(n) = v.get("phases") {
        match n.as_u64() {
            Some(p @ (1 | 3)) => s.phases = Some(p as u32),
            _ => return Err(bad_request("phases must be 1 or 3")),
        }
    }
    if let Some(p) = v.get("priority") {
        s.priority = Some(match p.as_str() {
            Some("battery") => Priority::Battery,
            Some("ev") => Priority::Ev,
            _ => return Err(bad_request("priority must be \"battery\" or \"ev\"")),
        });
    }
    if let Some(b) = v.get("charge_from_battery_discharge") {
        s.charge_from_battery_discharge =
            Some(b.as_bool().ok_or_else(|| {
                bad_request("charge_from_battery_discharge must be true or false")
            })?);
    }
    if let Some(b) = v.get("in_grid_meter") {
        s.in_grid_meter = Some(
            b.as_bool()
                .ok_or_else(|| bad_request("in_grid_meter must be true or false"))?,
        );
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked_not_clamped() {
        assert!(parse_settings(&json!({ "max_current_a": 5 })).is_err());
        assert!(parse_settings(&json!({ "max_current_a": 33 })).is_err());
        assert!(parse_settings(&json!({ "phases": 2 })).is_err());
        assert!(parse_settings(&json!({ "priority": "sun" })).is_err());
        assert!(parse_settings(&json!({ "enabled": "yes" })).is_err());
        let ok =
            parse_settings(&json!({ "max_current_a": 10, "phases": 1, "priority": "ev" })).unwrap();
        assert_eq!(ok.max_current_a, Some(10));
        assert_eq!(ok.phases, Some(1));
        assert_eq!(ok.priority, Some(Priority::Ev));
    }

    #[test]
    fn the_masked_password_keeps_the_stored_one() {
        let mut ev = OcppChargerConfig {
            ocpp_password: "old".into(),
            ..OcppChargerConfig::default()
        };
        parse_settings(&json!({ "ocpp_password": "********" }))
            .unwrap()
            .apply(&mut ev);
        assert_eq!(ev.ocpp_password, "old");
        parse_settings(&json!({ "ocpp_password": "new" }))
            .unwrap()
            .apply(&mut ev);
        assert_eq!(ev.ocpp_password, "new");
        assert!(
            parse_settings(&json!({ "ocpp_port": 80 })).is_err(),
            "privileged ports refused"
        );
    }

    #[test]
    fn the_night_window_and_modes_are_checked() {
        assert!(parse_settings(&json!({ "night_start": "25:00" })).is_err());
        assert!(parse_settings(&json!({ "night_end": "6am" })).is_err());
        assert!(parse_settings(&json!({ "schedule_mode": "sometimes" })).is_err());
        assert!(parse_settings(&json!({ "outside_mode": "always" })).is_err());
        assert!(parse_settings(&json!({ "min_current_a": 5 })).is_err());
        assert!(parse_settings(&json!({ "charge_now_hours": 0 })).is_err());
        assert!(parse_settings(&json!({ "charge_now_hours": 25 })).is_err());
        assert!(parse_settings(&json!({ "charge_mode": "sometimes" })).is_err());
        let ok = parse_settings(&json!({
            "night_start": "22:30",
            "night_end": "07:00",
            "schedule_mode": "cheap_only",
            "outside_mode": "off",
            "min_current_a": 10,
            "charge_now_hours": 8,
            "charge_mode": "pv_excess",
        }))
        .unwrap();
        assert_eq!(ok.night_start.as_deref(), Some("22:30"));
        assert_eq!(ok.schedule_mode, Some(ScheduleMode::CheapOnly));
        assert_eq!(ok.outside_mode, Some(OutsideMode::Off));
        assert_eq!(ok.min_current_a, Some(10));
        assert_eq!(ok.charge_now_hours, Some(8));
        assert_eq!(ok.charge_mode, Some(OcppChargeMode::PvExcess));
    }

    #[test]
    fn absent_fields_keep_their_value() {
        let mut ev = OcppChargerConfig {
            max_current_a: 12,
            ..OcppChargerConfig::default()
        };
        parse_settings(&json!({ "enabled": true }))
            .unwrap()
            .apply(&mut ev);
        assert!(ev.enabled);
        assert_eq!(ev.max_current_a, 12);
        assert!(!ev.charge_from_battery_discharge, "default is unchecked");
    }
}
