// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// The slow MQTT schedule: every measurable value in the telemetry State, sent
// once a minute as <prefix>/<path>. The fast schedule (discovery::publish_state)
// keeps the realtime values at the current rate. Discovery entries for values
// that have no hand-written entity are generated here, marked as diagnostic so
// they do not clutter dashboards.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::mqtt::Client;
use crate::telemetry::State;

/// Top-level keys left out of the snapshot: debug dumps, not measurements.
const SKIPPED_KEYS: &[&str] = &["raw"];

/// Arrays of this many scalars or fewer are split into one topic per element
/// (cells, temperatures, phases). Longer or object arrays (price and plan
/// slots) go out as one JSON topic, so a minute does not become thousands of
/// topics.
const MAX_INDEXED_ARRAY: usize = 32;

/// Text values are published as JSON strings; shared with hand-written text
/// sensors and capped at Home Assistant's 255-character state limit.
const TEXT: &str = crate::discovery::TEXT;

/// Every non-null leaf of the state as (path, value). Paths use '/' and follow
/// the field names, so `battery.soc_percent` becomes `battery/soc_percent`.
/// Grid-rewards booleans are always leaves even when `false` is skipped in JSON,
/// so a binary sensor never gets stuck `on` after the flag clears.
pub fn leaves(state: &State) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    if let Ok(Value::Object(mut root)) = serde_json::to_value(state) {
        insert_gridrewards_booleans(&mut root, state);
        for (key, value) in &root {
            if SKIPPED_KEYS.contains(&key.as_str()) {
                continue;
            }
            walk(value, key, &mut out);
        }
    }
    out
}

fn insert_gridrewards_booleans(root: &mut Map<String, Value>, state: &State) {
    let gr = &state.gridrewards;
    let gr_value = root
        .entry("gridrewards".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(map) = gr_value {
        for (key, value) in [
            ("enabled", gr.enabled),
            ("paused", gr.paused),
            ("preempt_ev", gr.preempt_ev),
            ("fast", gr.fast),
            ("fast_active", gr.fast_active),
        ] {
            map.insert(key.to_string(), Value::Bool(value));
        }
        if let Some(uplink) = &gr.uplink {
            let u_value = map
                .entry("uplink".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(u_map) = u_value {
                u_map.insert("enabled".to_string(), Value::Bool(uplink.enabled));
            }
        }
    }
}

fn walk(value: &Value, path: &str, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Null => {}
        Value::Object(map) => walk_object(map, path, out),
        Value::Array(items) if is_splittable(items) => {
            for (i, item) in items.iter().enumerate() {
                walk(item, &format!("{path}/{i}"), out);
            }
        }
        other => out.push((path.to_string(), other.clone())),
    }
}

fn walk_object(map: &Map<String, Value>, path: &str, out: &mut Vec<(String, Value)>) {
    for (key, value) in map {
        walk(value, &format!("{path}/{key}"), out);
    }
}

/// Short arrays of plain values are indexed; anything else stays one value.
fn is_splittable(items: &[Value]) -> bool {
    items.len() <= MAX_INDEXED_ARRAY && items.iter().all(|v| !v.is_object() && !v.is_array())
}

/// Publish the whole snapshot. Every value is sent on every run, even when
/// unchanged, so Home Assistant sees a fresh reading each minute.
pub fn publish_snapshot(c: &Client, base: &str, state: &State) {
    let base = base.trim_end_matches('/');
    for (path, value) in leaves(state) {
        // The mode topic is a bare label for the HA select (see
        // discovery::MODE_TOPIC). The raw state value ("optimize") is not a
        // valid option, so it is replaced by the label, sent unquoted.
        if path == crate::discovery::MODE_TOPIC {
            if let Some(label) = crate::discovery::mode_payload(state) {
                c.publish(&format!("{base}/{path}"), label.as_bytes(), 0);
            }
            continue;
        }
        if let Ok(payload) = serde_json::to_vec(&value) {
            c.publish(&format!("{base}/{path}"), &payload, 0);
        }
    }
}

/// Home Assistant classes for one numeric value, from its field name.
#[derive(Debug, PartialEq)]
pub struct Meta {
    pub unit: &'static str,
    pub device_class: &'static str,
    pub state_class: &'static str,
}

/// The unit and device class for a leaf, from its field name (the last segment
/// that is not an array index). None means no unit can be inferred and the
/// value is published without one.
pub fn classify(path: &str) -> Option<Meta> {
    let name = path
        .rsplit('/')
        .find(|seg| !seg.is_empty() && !seg.chars().all(|c| c.is_ascii_digit()))?;
    let measured = "measurement";
    let total = "total_increasing";
    let meta = |unit, device_class, state_class| Meta {
        unit,
        device_class,
        state_class,
    };
    // Checked from the most specific suffix, so `_mv` is not read as `_v`.
    Some(if name.ends_with("_eur_kwh") {
        meta("EUR/kWh", "monetary", measured)
    } else if name.ends_with("_eur") {
        meta("EUR", "monetary", measured)
    } else if name.ends_with("_kwh") {
        // Import/export counters grow through the day, so they are totals.
        // Forecasts (and other kWh values) go up and down.
        let counter =
            name.contains("import") || name.contains("export") || name.contains("lifetime");
        meta("kWh", "energy", if counter { total } else { measured })
    } else if name.ends_with("_wh") {
        meta("Wh", "energy", measured)
    } else if name.ends_with("_w") {
        meta("W", "power", measured)
    } else if name.ends_with("_mv") {
        meta("mV", "voltage", measured)
    } else if name.ends_with("_v") {
        meta("V", "voltage", measured)
    } else if name.ends_with("_ma") {
        meta("mA", "current", measured)
    } else if name.ends_with("_a") {
        meta("A", "current", measured)
    } else if name.ends_with("_hz") {
        meta("Hz", "frequency", measured)
    } else if name.ends_with("_c") {
        meta("°C", "temperature", measured)
    } else if name.ends_with("_percent") {
        // Battery state of charge gets the battery class; other percentages
        // (health, state of health) only the unit.
        let class = if name.contains("soc") { "battery" } else { "" };
        Meta {
            unit: "%",
            device_class: class,
            state_class: measured,
        }
    } else {
        return None;
    })
}

/// Discovery entries for every snapshot value that the hand-written entities
/// do not already cover. `covered` holds the state topics those entities read.
/// Returns (config topic, payload) pairs ready to publish.
pub fn discovery_entries(
    state: &State,
    discovery_prefix: &str,
    device_id: &str,
    dev: &Value,
    base: &str,
    uniq_prefix: &str,
    covered: &HashSet<String>,
) -> Vec<(String, Value)> {
    let base = base.trim_end_matches('/');
    let mut out = Vec::new();
    for (path, value) in leaves(state) {
        let topic = format!("{base}/{path}");
        if covered.contains(&topic) {
            continue;
        }
        let object_id = object_id(&path);
        let (component, mut config) = match value {
            Value::Bool(_) => (
                "binary_sensor",
                json!({
                    "val_tpl": crate::discovery::ON_OFF,
                    "payload_on": "on",
                    "payload_off": "off",
                }),
            ),
            // The fast schedule sends the whole charger record on this topic.
            Value::Number(_) if path == "ev/state" => (
                "sensor",
                json!({"val_tpl":
                    "{{ value_json.state if value_json is mapping else value }}"}),
            ),
            Value::Number(_) => ("sensor", json!({})),
            Value::String(_) => ("sensor", json!({"val_tpl": TEXT})),
            _ => continue,
        };
        if let (Some(meta), true) = (classify(&path), component == "sensor" && value.is_number()) {
            let o = config.as_object_mut().expect("object");
            o.insert("unit_of_meas".into(), json!(meta.unit));
            if !meta.device_class.is_empty() {
                o.insert("dev_cla".into(), json!(meta.device_class));
            }
            o.insert("stat_cla".into(), json!(meta.state_class));
        }
        let o = config.as_object_mut().expect("object");
        o.insert("name".into(), json!(display_name(&path)));
        o.insert("stat_t".into(), json!(topic));
        o.insert(
            "uniq_id".into(),
            json!(crate::discovery::uniq_id(
                uniq_prefix,
                device_id,
                &object_id
            )),
        );
        o.insert("avty_t".into(), json!(format!("{base}/status")));
        // Two missed minute snapshots make a vanished leaf unavailable instead
        // of leaving its last value (or `on`) stuck forever.
        o.insert("expire_after".into(), json!(180));
        o.insert("dev".into(), dev.clone());
        o.insert("entity_category".into(), json!("diagnostic"));
        out.push((
            format!("{discovery_prefix}/{component}/{device_id}/{object_id}/config"),
            config,
        ));
    }
    out
}

/// Entity id part for a path: letters, digits and '_' only.
fn object_id(path: &str) -> String {
    path.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Readable entity name: "battery/soc_percent" becomes "Battery soc percent".
fn display_name(path: &str) -> String {
    let spaced = path.replace(['/', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf_paths(state: &State) -> Vec<String> {
        leaves(state).into_iter().map(|(p, _)| p).collect()
    }

    #[test]
    fn leaves_use_field_names_and_skip_raw() {
        let paths = leaf_paths(&State::default());
        assert!(paths.contains(&"battery/soc_percent".to_string()));
        assert!(paths.contains(&"grid/net_w".to_string()));
        assert!(!paths.iter().any(|p| p.starts_with("raw")));
    }

    #[test]
    fn short_scalar_arrays_are_indexed_and_object_arrays_kept_whole() {
        let mut state = State::default();
        state.meter.voltage_v = [230.0, 231.0, 229.5];
        state.inverters.push(crate::telemetry::InverterState {
            index: 1,
            ..Default::default()
        });
        let leaves = leaves(&state);
        let get = |p: &str| leaves.iter().find(|(k, _)| k == p).map(|(_, v)| v.clone());
        assert_eq!(get("meter/voltage_v/1"), Some(json!(231.0)));
        assert!(get("inverters").is_some(), "object array stays one topic");
    }

    #[test]
    fn null_values_are_not_published() {
        let state = State::default();
        let leaves = leaves(&state);
        assert!(leaves.iter().all(|(_, v)| !v.is_null()));
    }

    #[test]
    fn gridrewards_false_booleans_stay_leaves() {
        let paths = [
            "gridrewards/enabled",
            "gridrewards/paused",
            "gridrewards/preempt_ev",
            "gridrewards/fast",
            "gridrewards/fast_active",
        ];
        let mut state = State {
            gridrewards: crate::gridrewards::Status {
                enabled: true,
                paused: true,
                preempt_ev: true,
                fast: true,
                fast_active: true,
                uplink: Some(crate::gridrewards::uplink::UplinkStatus {
                    enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let get = |st: &State, path: &str| {
            leaves(st)
                .into_iter()
                .find(|(p, _)| p == path)
                .map(|(_, v)| v)
        };
        for p in paths {
            assert_eq!(get(&state, p), Some(json!(true)), "{p}");
        }
        assert_eq!(get(&state, "gridrewards/uplink/enabled"), Some(json!(true)));

        state.gridrewards.enabled = false;
        state.gridrewards.paused = false;
        state.gridrewards.preempt_ev = false;
        state.gridrewards.fast = false;
        state.gridrewards.fast_active = false;
        state.gridrewards.uplink.as_mut().unwrap().enabled = false;
        for p in paths {
            assert_eq!(get(&state, p), Some(json!(false)), "{p}");
        }
        assert_eq!(
            get(&state, "gridrewards/uplink/enabled"),
            Some(json!(false))
        );

        state.gridrewards.uplink = None;
        assert_eq!(get(&state, "gridrewards/uplink/enabled"), None);
        for p in paths {
            assert_eq!(get(&state, p), Some(json!(false)), "{p}");
        }
    }

    #[test]
    fn classify_picks_unit_and_class_from_the_name() {
        assert_eq!(
            classify("battery/soc_percent"),
            Some(Meta {
                unit: "%",
                device_class: "battery",
                state_class: "measurement"
            })
        );
        assert_eq!(
            classify("grid/import_today_kwh"),
            Some(Meta {
                unit: "kWh",
                device_class: "energy",
                state_class: "total_increasing"
            })
        );
        assert_eq!(
            classify("solar/today_kwh").unwrap().state_class,
            "measurement",
            "forecast is not a counter"
        );
        assert_eq!(
            classify("battery/voltage_v").unwrap().device_class,
            "voltage"
        );
        assert_eq!(classify("can/batteries/0/cells_mv/3").unwrap().unit, "mV");
        assert_eq!(
            classify("battery/current_a").unwrap().device_class,
            "current"
        );
        assert_eq!(
            classify("battery/temp_c").unwrap().device_class,
            "temperature"
        );
        assert_eq!(
            classify("meter/power_w/0").unwrap().unit,
            "W",
            "array index is skipped"
        );
        assert_eq!(
            classify("prices/today_mean_eur_kwh").unwrap().unit,
            "EUR/kWh"
        );
        assert_eq!(classify("battery/cycle_count"), None);
    }

    #[test]
    fn covered_topics_get_no_generated_entity() {
        let state = State::default();
        let dev = json!({"ids": ["x"]});
        let covered: HashSet<String> = ["emaldo/t/battery/soc_percent".to_string()]
            .into_iter()
            .collect();
        let entries = discovery_entries(
            &state,
            "homeassistant",
            "x",
            &dev,
            "emaldo/t",
            "u",
            &covered,
        );
        assert!(!entries
            .iter()
            .any(|(_, c)| c["stat_t"] == "emaldo/t/battery/soc_percent"));
        assert!(entries
            .iter()
            .any(|(_, c)| c["stat_t"] == "emaldo/t/grid/net_w"));
        assert!(entries
            .iter()
            .all(|(_, c)| c["entity_category"] == "diagnostic"));
        assert!(entries.iter().all(|(_, c)| c["expire_after"] == 180));
    }

    #[test]
    fn generated_entities_can_read_the_published_json() {
        let entries = discovery_entries(
            &State::default(),
            "homeassistant",
            "x",
            &json!({"ids": ["x"]}),
            "emaldo/t",
            "u",
            &HashSet::new(),
        );
        let config = |path: &str| {
            let topic = format!("emaldo/t/{path}");
            entries
                .iter()
                .find(|(_, c)| c["stat_t"] == topic.as_str())
                .map(|(_, c)| c.clone())
                .unwrap_or_else(|| panic!("{path} has an entity"))
        };
        // The payload is `true`, Home Assistant's default is `ON`.
        let on_off = config("meter/available");
        assert_eq!(on_off["payload_on"], "on");
        assert_eq!(on_off["payload_off"], "off");
        assert_eq!(on_off["val_tpl"], crate::discovery::ON_OFF);
        assert_eq!(on_off["expire_after"], 180);
        assert_eq!(config("grid/net_w")["expire_after"], 180);
        // The payload is `"text"`, quotes included.
        assert_eq!(config("can/iface")["val_tpl"], TEXT);
        assert_eq!(TEXT, crate::discovery::TEXT);
        // The fast schedule puts the whole charger record on this topic.
        assert!(config("ev/state")["val_tpl"]
            .as_str()
            .unwrap()
            .contains("value_json.state"));
        assert!(config("grid/net_w").get("val_tpl").is_none());
    }

    #[test]
    fn object_ids_and_names_are_readable() {
        assert_eq!(object_id("battery/soc_percent"), "battery_soc_percent");
        assert_eq!(display_name("battery/soc_percent"), "Battery soc percent");
    }
}
