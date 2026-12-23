// SPDX-License-Identifier: GPL-3.0-only
//
// Settings steered from MQTT: `mqtt.overrides` maps an external topic to a
// config field (a JSON pointer such as `/policy/emergency_charge_enabled`).
// The MQTT client only records the latest payload per topic; the policy
// engine applies it at the start of its tick, before it writes setpoints.
//
// Semantics: "the latest change wins". A payload is applied only when it
// differs from the one last applied from that topic (or the first time after
// start, e.g. a retained value). A change made in the web UI therefore stays
// until the MQTT value changes again, instead of being reverted every tick.
//
// (Ported from Hannes Westman's fork, commit cc74d90.)

use crate::config::{Config, MqttOverride};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// Config sections MQTT may never change: a bad payload there could lock the
/// owner out (web, admin, mqtt), turn writes on or off (control), or change
/// what hardware the driver thinks it drives.
const BLOCKED_PREFIXES: &[&str] = &["/mqtt", "/web", "/admin", "/control", "/paths", "/hardware"];

/// Latest payload per topic and the payload last applied per rule.
#[derive(Default)]
pub struct Overrides {
    inbox: Mutex<HashMap<String, String>>,
    applied: Mutex<HashMap<(String, String), String>>,
}

impl Overrides {
    /// Called from the MQTT thread for every message on an override topic.
    pub fn note(&self, topic: &str, payload: &[u8]) {
        let text = String::from_utf8_lossy(payload).trim().to_string();
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(topic.to_string(), text);
    }

    /// Rules whose topic has a payload not yet applied to them. Each is
    /// marked as applied here, so an invalid value is reported once, not on
    /// every tick.
    pub fn take_pending(&self, rules: &[MqttOverride]) -> Vec<(MqttOverride, String)> {
        let inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        let mut applied = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for rule in rules {
            let Some(payload) = inbox.get(&rule.topic) else {
                continue;
            };
            let key = (rule.topic.clone(), rule.path.clone());
            if applied.get(&key) == Some(payload) {
                continue;
            }
            applied.insert(key, payload.clone());
            out.push((rule.clone(), payload.clone()));
        }
        out
    }
}

/// MQTT topic filters with wildcards cannot be matched to one value.
pub fn topic_is_valid(topic: &str) -> bool {
    !topic.is_empty() && !topic.contains('+') && !topic.contains('#')
}

fn path_is_allowed(path: &str) -> bool {
    path.starts_with('/')
        && !BLOCKED_PREFIXES
            .iter()
            .any(|p| path == *p || path.starts_with(&format!("{p}/")))
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim_matches('"').to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" => Some(true),
        "false" | "off" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Convert the payload to the JSON type the field already has.
fn coerce(current: &Value, payload: &str) -> Result<Value, String> {
    match current {
        Value::Bool(_) => parse_bool(payload)
            .map(Value::Bool)
            .ok_or_else(|| format!("{payload:?} is not on/off")),
        Value::Number(n) => {
            let x: f64 = payload
                .trim_matches('"')
                .parse()
                .map_err(|_| format!("{payload:?} is not a number"))?;
            if !x.is_finite() {
                return Err(format!("{payload:?} is not a finite number"));
            }
            if n.is_f64() {
                serde_json::Number::from_f64(x)
                    .map(Value::Number)
                    .ok_or_else(|| format!("{payload:?} is not a number"))
            } else if x.fract() != 0.0 {
                Err(format!("{payload:?} must be a whole number"))
            } else if x < 0.0 {
                Ok(Value::from(x as i64))
            } else {
                Ok(Value::from(x as u64))
            }
        }
        // Accept both a bare word and a JSON string ("\"ev\"").
        Value::String(_) => Ok(Value::String(
            serde_json::from_str::<String>(payload).unwrap_or_else(|_| payload.to_string()),
        )),
        _ => Err("the field is not a single value".into()),
    }
}

/// The config with the rule's field set to the payload, or None when the
/// field already holds that value. Errors leave the config untouched.
pub fn apply(cfg: &Config, path: &str, payload: &str) -> Result<Option<(Config, Value)>, String> {
    if !path_is_allowed(path) {
        return Err(format!("path {path} may not be set from MQTT"));
    }
    let mut doc = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    let slot = doc
        .pointer_mut(path)
        .ok_or_else(|| format!("no config field at {path}"))?;
    let value = coerce(slot, payload)?;
    if *slot == value {
        return Ok(None);
    }
    *slot = value.clone();
    // Round-trip through the typed config: enums and ranges serde knows
    // about reject a bad value here instead of on the next load.
    let new: Config = serde_json::from_value(doc).map_err(|e| format!("{path}: {e}"))?;
    Ok(Some((new, value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(topic: &str, path: &str) -> MqttOverride {
        MqttOverride {
            topic: topic.into(),
            path: path.into(),
        }
    }

    #[test]
    fn bool_field_accepts_ha_style_payloads() {
        let cfg = Config::default();
        assert!(!cfg.policy.emergency_charge_enabled);
        for on in ["ON", "true", "1", "on", "\"on\""] {
            let (new, v) = apply(&cfg, "/policy/emergency_charge_enabled", on)
                .unwrap()
                .unwrap();
            assert!(new.policy.emergency_charge_enabled, "{on}");
            assert_eq!(v, Value::Bool(true));
        }
        assert!(apply(&cfg, "/policy/emergency_charge_enabled", "OFF")
            .unwrap()
            .is_none());
        assert!(apply(&cfg, "/policy/emergency_charge_enabled", "maybe").is_err());
    }

    #[test]
    fn nested_ev_flag_can_be_set() {
        let cfg = Config::default();
        let (new, _) = apply(
            &cfg,
            "/policy/ocpp_charger/charge_from_battery_discharge",
            "on",
        )
        .unwrap()
        .unwrap();
        assert!(new.policy.ocpp_charger.charge_from_battery_discharge);
    }

    #[test]
    fn numbers_keep_the_field_type() {
        let cfg = Config::default();
        let (new, _) = apply(&cfg, "/policy/emergency_charge_margin_percent", "2.5")
            .unwrap()
            .unwrap();
        assert_eq!(new.policy.emergency_charge_margin_percent, 2.5);
        // An integer field refuses a fraction and text.
        assert!(apply(&cfg, "/policy/charge_limit_w", "1500.5").is_err());
        assert!(apply(&cfg, "/policy/charge_limit_w", "lots").is_err());
        let (new, _) = apply(&cfg, "/policy/charge_limit_w", "1500")
            .unwrap()
            .unwrap();
        assert_eq!(new.policy.charge_limit_w, 1500);
    }

    #[test]
    fn string_enums_are_checked_by_the_config_type() {
        let cfg = Config::default();
        assert!(apply(&cfg, "/policy/ocpp_charger/priority", "nonsense").is_err());
    }

    #[test]
    fn unknown_and_blocked_paths_are_refused() {
        let cfg = Config::default();
        assert!(apply(&cfg, "/policy/no_such_field", "1").is_err());
        assert!(apply(&cfg, "/policy/ocpp_charger", "1").is_err());
        for p in [
            "/control/writes_enabled",
            "/mqtt/broker_url",
            "/admin/password_hash",
            "/web",
            "policy/x",
        ] {
            assert!(apply(&cfg, p, "1").unwrap_err().contains("may not"), "{p}");
        }
    }

    #[test]
    fn a_value_is_applied_once_until_it_changes() {
        let o = Overrides::default();
        let rules = vec![rule(
            "ha/emaldo/emergency",
            "/policy/emergency_charge_enabled",
        )];
        assert!(o.take_pending(&rules).is_empty(), "nothing received yet");
        o.note("ha/emaldo/emergency", b"on");
        let pending = o.take_pending(&rules);
        assert_eq!(pending.len(), 1);
        // Applied: a second take is empty until the payload changes.
        assert!(o.take_pending(&rules).is_empty());
        o.note("ha/emaldo/emergency", b"off");
        assert_eq!(o.take_pending(&rules).len(), 1);
    }
}
