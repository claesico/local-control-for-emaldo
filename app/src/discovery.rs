// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Home Assistant MQTT discovery + state publishing. Topic layout matches
// the established layout so existing HA setups keep
// working: <prefix>/<field...> for state, <discovery>/<comp>/<id>/<obj>/config
// for discovery.

use crate::mqtt::Client;
use crate::telemetry::State;

/// The externally meaningful mode: distinguishes the Cost-optimizer
/// planners ("quick" = greedy, "optimal" = DP, "simple" = the simple
/// planner, "patient" = the Simple variant that holds a sale for a later peak)
/// from the plain modes, so a controller can tell which model is
/// planning and keep its hands off. `auto` and the manual modes pass
/// through unchanged.
pub fn mode_label(st: &State) -> String {
    match st.policy.mode.as_str() {
        "optimize" => match st.policy.planner.as_str() {
            "dp" => "optimal".to_string(),
            "greedy" => "quick".to_string(),
            "simple" => "simple".to_string(),
            other => other.to_string(),
        },
        other => other.to_string(),
    }
}

/// Value template for text states. JSON strings are decoded through
/// `value_json` (unescaping `\"`, `\n`, `\\`, unicode escapes); bare strings
/// fall back to `value` (`value_json` is then Undefined or not a string).
pub(crate) const UNQUOTE: &str = "{{ value_json if value_json is string else value }}";
/// Text states within the 255 characters Home Assistant accepts as a state.
pub(crate) const TEXT: &str = "{{ (value_json if value_json is string else value)[:255] }}";
/// On/off values reach the same topic as `"on"`, `"true"` or `true`. Anything
/// else renders `None` (Home Assistant's `PAYLOAD_NONE` -> state unknown).
pub(crate) const ON_OFF: &str = concat!(
    "{{ 'on' if (value | trim | trim('\"') | trim | lower) in ['true', 'on'] ",
    "else 'off' if (value | trim | trim('\"') | trim | lower) in ['false', 'off'] else None }}"
);

/// Switch state label for an EV controller session (`Phase::label`).
pub(crate) fn ev_switch_state(session: &str) -> &'static str {
    match session {
        "waking" | "starting" | "charging" => "charging",
        _ => "idle",
    }
}

/// The topic the Home Assistant mode select reads. Its payload is the bare
/// label ("simple", not "\"simple\""), because the select matches the text
/// against its options. Only this module writes it: any other writer (the JSON
/// telemetry or the minute snapshot) would replace the label with a different
/// encoding or value and HA would reject it.
pub const MODE_TOPIC: &str = "policy/mode";

/// The bare mode label for `MODE_TOPIC`, or None while the engine has never
/// ticked (nothing to report yet).
pub fn mode_payload(st: &State) -> Option<String> {
    if st.policy.mode.is_empty() {
        None
    } else {
        Some(mode_label(st))
    }
}

/// Last retained `policy/mode` published per base topic, so the retained
/// update is sent only on change (not on every telemetry tick).
static LAST_MODE: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn publish_mode_retained(c: &Client, base: &str, st: &State) {
    let Some(label) = mode_payload(st) else {
        return;
    };
    let changed = {
        let mut g = LAST_MODE.lock().unwrap();
        match g.iter_mut().find(|(b, _)| b == base) {
            Some(entry) if entry.1 == label => false,
            Some(entry) => {
                entry.1 = label.clone();
                true
            }
            None => {
                g.push((base.to_string(), label.clone()));
                true
            }
        }
    };
    if changed {
        c.publish_retained(&format!("{base}/{MODE_TOPIC}"), label.as_bytes());
    }
}

pub fn publish_state(c: &Client, base: &str, st: &State, policy: &crate::config::PolicyConfig) {
    let base = base.trim_end_matches('/');
    publish_mode_retained(c, base, st);
    let base = base.trim_end_matches('/');
    let p = |t: &str, v: serde_json::Value| {
        if let Ok(b) = serde_json::to_vec(&v) {
            c.publish_changed(&format!("{base}/{t}"), &b);
        }
    };
    // The settings and override table, so an external controller can read
    // back what it wrote (the number/select entities' stat_t topics live
    // here too).
    p("policy/reserve_percent", policy.reserve_percent.into());
    p("policy/charge_limit_w", policy.charge_limit_w.into());
    p("policy/discharge_limit_w", policy.discharge_limit_w.into());
    p("policy/grid_limit_w", policy.grid_limit_w.into());
    p(
        "ev/state",
        serde_json::to_value(&st.ev).unwrap_or(serde_json::json!({})),
    );
    p("ev/switch_state", ev_switch_state(&st.ev.session).into());
    p("ev/charging_w", st.ev.charging_w.into());
    p("ev/fuse_headroom_a", st.ev.fuse_headroom_a.into());
    p("ev/target_current_a", st.ev.target_current_a.into());
    p("ev/mode", st.ev.mode.clone().into());
    // Kept for external MQTT readers; the HA select reads ev/mode.
    p(
        "ev/auto_mode",
        serde_json::Value::String(if st.ev.auto {
            "auto".into()
        } else {
            "manual".into()
        }),
    );
    p("policy/override_default", policy.override_default.into());
    p(
        "policy/override",
        serde_json::json!({
            "slots": policy.override_slots,
            "repeat": policy.override_repeat,
            "until": policy.override_until,
            "high": policy.override_high,
            "low": policy.override_low,
        }),
    );
    if let Some(v) = optimizer_values(st) {
        for (t, val) in v {
            p(t.as_str(), val);
        }
    }
    p("grid/net_w", st.grid.net_w.into());
    p("grid/import_w", st.grid.import_w.into());
    p("grid/export_w", st.grid.export_w.into());
    p("battery/soc_percent", st.battery.soc_percent.into());
    p("battery/power_w", st.battery.power_w.into());
    p("battery/voltage_v", st.battery.voltage_v.into());
    p("battery/current_a", st.battery.current_a.into());
    p("battery/temp_c", st.battery.temp_c.into());
    p("battery/soh_percent", st.battery.soh_percent.into());
    p("battery/remaining_wh", st.battery.remaining_wh.into());
    p("battery/charge_blocked", st.battery.charge_blocked.into());
    p("battery/temp_min_c", st.battery.temp_min_c.into());
    p("battery/temp_max_c", st.battery.temp_max_c.into());
    p("battery/cell_min_mv", st.battery.cell_min_mv.into());
    p("battery/cell_max_mv", st.battery.cell_max_mv.into());
    // Battery-protection derating (derate.rs): why power is capped.
    p("derate/enabled", st.derate.enabled.into());
    p("derate/level_percent", st.derate.level.into());
    p("derate/charge_percent", st.derate.charge_percent.into());
    p(
        "derate/discharge_percent",
        st.derate.discharge_percent.into(),
    );
    p("derate/charge_blocked", st.derate.charge_blocked.into());
    p(
        "derate/discharge_blocked",
        st.derate.discharge_blocked.into(),
    );
    p("derate/requested_w", st.derate.requested_w.into());
    p("derate/applied_w", st.derate.applied_w.into());
    p("derate/limit", st.derate.limit.clone().into());
    p(
        "battery/current_limiting",
        st.battery.current_limiting.into(),
    );
    p(
        "battery/heat_film_active",
        st.battery.heat_film_active.into(),
    );
    p(
        "battery/heat_film_mode",
        st.battery.heat_film_mode.clone().into(),
    );
    p("pv/power_w", st.pv.power_w.into());
    p("load/net_w", st.load.net_w.into());
    if st.prices.enabled || !st.prices.today.is_empty() {
        p("prices/area", st.prices.area.clone().into());
        p("prices/currency", st.prices.currency.clone().into());
        p("prices/today", st.prices.today.clone().into());
        if let Some(v) = st.prices.today_mean_eur_mwh {
            p("prices/today_mean_eur_kwh", (v / 1000.0).into());
        }
        if let Some(v) = st.prices.tomorrow_mean_eur_mwh {
            p("prices/tomorrow_mean_eur_kwh", (v / 1000.0).into());
        }
        if let Some(next) = st.prices.next_slots.first() {
            p("prices/next_eur_kwh", next.eur_kwh.into());
            p("prices/next_at", next.local_hhmm.clone().into());
        }
    }
    if st.policy.mode == "optimize" {
        p(
            "plan/now_intent",
            format!("{:?}", st.policy.plan.now_intent)
                .to_lowercase()
                .into(),
        );
        p("plan/now_power_w", st.policy.plan.now_power_w.into());
        p("plan/est_saving_eur", st.policy.plan.est_saving_eur.into());
        p("plan/reason", st.policy.reason.clone().into());
    }
    if st.meter.available {
        p("grid/import_w", st.meter.import_w.into());
        p("grid/export_w", st.meter.export_w.into());
        p("grid/net_w", st.meter.net_w.into());
        p("grid/import_today_kwh", st.meter.import_kwh.into());
        p("grid/export_today_kwh", st.meter.export_kwh.into());
        p("meter/day", st.meter.day.clone().into());
    }
    if st.grid_freq_hz > 0.0 {
        p("grid/freq_hz", st.grid_freq_hz.into());
    }
    // [gridrewards] seam
    if st.gridrewards.enabled {
        if let Some(state) = &st.gridrewards.state {
            p("gridrewards/state", state.clone().into());
        }
        p(
            "gridrewards/paused",
            if st.gridrewards.paused { "on" } else { "off" }.into(),
        );
        p(
            "gridrewards/status",
            serde_json::to_value(&st.gridrewards).unwrap_or(serde_json::json!({})),
        );
    }
    if st.solar.enabled {
        p("solar/current_w", st.solar.current_w.into());
        p("solar/peak_w", st.solar.peak_w.into());
        p("solar/today_kwh", st.solar.today_kwh.into());
        p("solar/kwp", st.solar.kwp.into());
    }
    for inv in &st.inverters {
        p(
            &format!("inverter/{}/power_w", inv.index),
            inv.power_w.into(),
        );
        p(
            &format!("inverter/{}/frequency_hz", inv.index),
            inv.frequency_hz.into(),
        );
        p(
            &format!("inverter/{}/running", inv.index),
            inv.running.into(),
        );
        if let Some(raw) = inv.fan_raw {
            p(&format!("inverter/{}/fan", inv.index), (raw == 1).into());
            p(&format!("inverter/{}/fan_raw", inv.index), raw.into());
        }
    }
    // Always published (not only when `cabinets` is non-empty) so an active
    // water alarm or cleared switches-off flag never goes stale on HA if all
    // cabinets drop out of telemetry while the hold is still on.
    p("can/water_since", st.can.water_since.into());
    p(
        "can/water_switches_off",
        if st.can.water_switches_off {
            serde_json::Value::String("on".into())
        } else {
            serde_json::Value::String("off".into())
        },
    );
    p("can/water_status", st.can.water_status.clone().into());
    // MCU sysfs snapshot (raw; encoding still being validated).
    if st.mcu.present {
        for (i, v) in st.mcu.inverter.iter().enumerate() {
            p(&format!("mcu/inverter_{i}"), v.clone().into());
        }
        p("mcu/mcu_status", st.mcu.mcu_status.clone().into());
        p("mcu/con_power", st.mcu.con_power.clone().into());
        for (k, v) in &st.mcu.extra {
            p(&format!("mcu/{k}"), v.clone().into());
        }
    }
}

/// Retained availability flag plus the role marker. Kept separate from the
/// configs so they are published even when Home Assistant discovery is off.
/// An external controller can require `<base>/role` before steering (and the
/// discovery device's sw_version); the availability last will takes the
/// retained role offline with the publisher, so a stale role cannot mislead.
pub fn publish_availability(c: &Client, base: &str, role: &str) {
    let base = base.trim_end_matches('/');
    c.publish_retained(&format!("{base}/status"), b"online");
    c.publish_retained(&format!("{base}/role"), role.as_bytes());
}

/// The policy engine's and write controller's own topics: what was decided,
/// and what happened when it was applied. Empty (nothing published) while the
/// engine has never ticked, so an installation without policy keeps its entity
/// set unchanged.
pub fn optimizer_values(st: &State) -> Option<Vec<(String, serde_json::Value)>> {
    if st.policy.mode.is_empty() {
        return None;
    }
    // policy/mode is deliberately not here: it is published raw by
    // publish_mode_retained, and a JSON copy would be quoted.
    Some(vec![
        ("policy/setpoint_w".into(), st.policy.setpoint_w.into()),
        ("policy/reason".into(), st.policy.reason.clone().into()),
        (
            "control/writes_enabled".into(),
            if st.control.writes_enabled {
                serde_json::Value::String("on".into())
            } else {
                serde_json::Value::String("off".into())
            },
        ),
        ("control/write_count".into(), st.control.write_count.into()),
        (
            "control/last_result".into(),
            st.control.last_result.clone().into(),
        ),
        (
            "sleep/sleeping".into(),
            if st.sleep.sleeping {
                serde_json::Value::String("on".into())
            } else {
                serde_json::Value::String("off".into())
            },
        ),
        (
            "policy/status".into(),
            serde_json::json!({
                "mode": mode_label(st),
                "planner": st.policy.planner,
                "setpoint_w": st.policy.setpoint_w,
                "reason": st.policy.reason,
                "plan_slots": st.policy.plan.slots.len(),
                "plan_now_intent": format!("{:?}", st.policy.plan.now_intent),
                "plan_now_w": st.policy.plan.now_power_w,
                "plan_est_saving_eur": st.policy.plan.est_saving_eur,
                "writes_enabled": st.control.writes_enabled,
                "write_count": st.control.write_count,
                "last_result": st.control.last_result,
                "sleeping": st.sleep.sleeping,
            }),
        ),
    ])
}

/// Which optional entity groups `publish_discovery` would announce for this
/// state. The configs are sent on connect, which is usually before the policy
/// engine, the meter and the price fetch have produced anything; the caller
/// compares this value and announces again when it changes, so those entities
/// appear (and pick up changed configs) without waiting for a reconnect.
pub fn discovery_groups(st: &State) -> u16 {
    (!st.policy.mode.is_empty()) as u16
        | (st.ev.available as u16) << 1
        | ((st.prices.enabled || !st.prices.today.is_empty()) as u16) << 2
        | ((st.policy.mode == "optimize") as u16) << 3
        | (st.meter.available as u16) << 4
        | (st.solar.enabled as u16) << 5
        // Fan packs: how many inverters have reported one (0-3), so a pack
        // whose inverter answers later is still announced.
        | (st.inverters.iter().filter(|i| i.fan_raw.is_some()).count().min(3) as u16) << 6
        | ((!st.can.cabinets.is_empty() || st.can.water_since != 0 || st.can.water_hold()) as u16) << 8
}

pub fn publish_discovery(
    c: &Client,
    prefix: &str,
    device_id: &str,
    device_name: &str,
    st: &State,
    base: &str,
    uniq_prefix: &str,
) -> usize {
    let base = base.trim_end_matches('/');
    let dev = serde_json::json!({
        "ids": [device_id],
        "name": device_name,
        "mf": "Emaldo (community Rust driver)",
        "sw_version": env!("CARGO_PKG_VERSION"),
    });
    let mut ents: Vec<(String, serde_json::Value)> = Vec::new();
    let mut add = |comp: &str, object_id: &str, name: &str, extra: serde_json::Value| {
        let mut obj = serde_json::json!({
            "name": name,
            "uniq_id": uniq_id(uniq_prefix, device_id, object_id),
            "avty_t": format!("{base}/status"),
            "dev": dev,
        });
        if let (Some(o), Some(e)) = (obj.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                o.insert(k.clone(), v.clone());
            }
        }
        ents.push((
            format!("{prefix}/{comp}/{device_id}/{object_id}/config"),
            obj,
        ));
    };
    add(
        "sensor",
        "grid_net_power",
        "Grid net power",
        serde_json::json!({
        "stat_t": format!("{base}/grid/net_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
    );
    if st.grid_freq_hz > 0.0 {
        add(
            "sensor",
            "grid_frequency",
            "Grid frequency",
            serde_json::json!({
            "stat_t": format!("{base}/grid/freq_hz"), "unit_of_meas": "Hz", "dev_cla": "frequency", "stat_cla": "measurement"}),
        );
    }
    // [gridrewards] seam
    if st.gridrewards.enabled {
        add(
            "sensor",
            "gridrewards_state",
            "Grid rewards state",
            serde_json::json!({
                "stat_t": format!("{base}/gridrewards/state"),
                "val_tpl": UNQUOTE,
                "icon": "mdi:sine-wave",
                "json_attributes_topic": format!("{base}/gridrewards/status"),
            }),
        );
        add(
            "switch",
            "gridrewards_paused",
            "Grid rewards paused",
            serde_json::json!({
                "cmd_t": format!("{base}/cmd/gridrewards_pause"),
                "stat_t": format!("{base}/gridrewards/paused"),
                "val_tpl": ON_OFF,
                "payload_on": "true", "payload_off": "false",
                "state_on": "on", "state_off": "off",
                "icon": "mdi:pause-circle-outline",
                "entity_category": "config"
            }),
        );
    }
    if !st.policy.mode.is_empty() {
        add(
            "sensor",
            "optimizer",
            "Optimizer",
            serde_json::json!({
                "stat_t": format!("{base}/policy/mode"),
                "val_tpl": UNQUOTE,
                "json_attributes_topic": format!("{base}/policy/status"),
                "json_attributes": [
                    "mode",
                    "setpoint_w",
                    "reason",
                    "plan_slots",
                    "plan_now_intent",
                    "plan_now_w",
                    "plan_est_saving_eur",
                    "writes_enabled",
                    "write_count",
                    "last_result",
                    "sleeping"
                ],
            }),
        );
        add(
            "binary_sensor",
            "inverter_sleep",
            "Inverter sleep",
            serde_json::json!({
            "stat_t": format!("{base}/sleep/sleeping"),
            "val_tpl": ON_OFF, "payload_on": "on", "payload_off": "off",
            "icon": "mdi:sleep"}),
        );
    }
    // ---- Controls (HA writes to cmd_t, the bridge dispatches) -------------
    // Each takes the JSON object the command wants, e.g. {"percent": 20} or
    // {"mode": "auto"}; HA sends the templated payload from the dashboard.
    add(
        "number",
        "reserve_percent",
        "Reserve SOC",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_reserve"),
        "stat_t": format!("{base}/policy/reserve_percent"),
        "unit_of_meas": "%", "min": 0, "max": 100, "step": 1,
        "mode": "box", "entity_category": "config"}),
    );
    add(
        "number",
        "charge_limit",
        "Max charge power (0 = no limit)",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_charge_limit"),
        "stat_t": format!("{base}/policy/charge_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": crate::config::MAX_BATTERY_POWER_W, "step": 50,
        "mode": "box", "entity_category": "config"}),
    );
    add(
        "number",
        "discharge_limit",
        "Max discharge power (0 = no limit)",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_discharge_limit"),
        "stat_t": format!("{base}/policy/discharge_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": crate::config::MAX_BATTERY_POWER_W, "step": 50,
        "mode": "box", "entity_category": "config"}),
    );
    add(
        "number",
        "grid_limit",
        "Grid limit",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_grid_limit"),
        "stat_t": format!("{base}/policy/grid_limit_w"),
        "unit_of_meas": "W", "min": 0, "max": 20000, "step": 100,
        "mode": "box", "entity_category": "config"}),
    );
    if st.ev.available {
        add(
            "sensor",
            "ev",
            "EV charger",
            serde_json::json!({
                "stat_t": format!("{base}/ev/session"),
                "val_tpl": UNQUOTE,
                "json_attributes_topic": format!("{base}/ev/state"),
            }),
        );
        add(
            "sensor",
            "ev_power",
            "EV charging power",
            serde_json::json!({
            "stat_t": format!("{base}/ev/charging_w"),
            "unit_of_meas": "W", "dev_cla": "power", "state_class": "measurement"}),
        );
        add(
            "switch",
            "ev_charging",
            "EV charging",
            serde_json::json!({
            "cmd_t": format!("{base}/cmd/ev_switch"),
            "stat_t": format!("{base}/ev/switch_state"),
            "val_tpl": UNQUOTE,
            "payload_on": "start", "payload_off": "stop",
            "state_on": "charging", "state_off": "idle",
            "device_class": "outlet"}),
        );
        add(
            "number",
            "ev_current",
            "EV charging current",
            serde_json::json!({
            "cmd_t": format!("{base}/cmd/ev_set_current"),
            "stat_t": format!("{base}/ev/target_current_a"),
            "unit_of_meas": "A", "min": 0, "max": 16, "step": 1,
            "mode": "box", "entity_category": "config"}),
        );
        add(
            "select",
            "ev_mode",
            "EV mode",
            serde_json::json!({
            "cmd_t": format!("{base}/cmd/ev_mode"),
            "stat_t": format!("{base}/ev/mode"),
            "val_tpl": UNQUOTE,
            "options": ["manual", "pv_excess", "cheapest", "scheduled"],
            "entity_category": "config"}),
        );
    }
    add(
        "select",
        "work_mode",
        "Work mode",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/set_mode"),
        "stat_t": format!("{base}/policy/mode"),
        "val_tpl": UNQUOTE,
        "options": ["auto", "quick", "simple", "patient", "optimal", "idle", "charge", "discharge"],
        "entity_category": "config"}),
    );
    add(
        "sensor",
        "battery_soc",
        "Battery SOC",
        serde_json::json!({
        "stat_t": format!("{base}/battery/soc_percent"), "unit_of_meas": "%", "dev_cla": "battery"}),
    );
    add(
        "sensor",
        "battery_power",
        "Battery power",
        serde_json::json!({
        "stat_t": format!("{base}/battery/power_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
    );
    add(
        "sensor",
        "battery_temp",
        "Battery temperature",
        serde_json::json!({
        "stat_t": format!("{base}/battery/temp_c"), "unit_of_meas": "°C", "dev_cla": "temperature", "stat_cla": "measurement"}),
    );
    add(
        "sensor",
        "battery_temp_max",
        "Battery temperature (hottest pack)",
        serde_json::json!({
        "stat_t": format!("{base}/battery/temp_max_c"), "unit_of_meas": "°C", "dev_cla": "temperature", "stat_cla": "measurement"}),
    );
    add(
        "sensor",
        "derate_level",
        "Battery power limit",
        serde_json::json!({
        "stat_t": format!("{base}/derate/level_percent"), "unit_of_meas": "%", "icon": "mdi:battery-alert"}),
    );
    add(
        "sensor",
        "derate_limit",
        "Battery limit reason",
        serde_json::json!({
        "stat_t": format!("{base}/derate/limit"), "val_tpl": TEXT, "icon": "mdi:shield-alert-outline"}),
    );
    add(
        "binary_sensor",
        "derate_charge_blocked",
        "Charging blocked (protection)",
        serde_json::json!({
        "stat_t": format!("{base}/derate/charge_blocked"), "payload_on": "true", "payload_off": "false",
        "dev_cla": "problem"}),
    );
    add(
        "binary_sensor",
        "derate_discharge_blocked",
        "Discharging blocked (protection)",
        serde_json::json!({
        "stat_t": format!("{base}/derate/discharge_blocked"), "payload_on": "true", "payload_off": "false",
        "dev_cla": "problem"}),
    );
    if !st.can.cabinets.is_empty() || st.can.water_since != 0 || st.can.water_hold() {
        add(
            "binary_sensor",
            "cabinet_water",
            "Water in the battery cabinet",
            serde_json::json!({
            "stat_t": format!("{base}/can/water_since"),
            "val_tpl": "{{ 'off' if value | int(0) == 0 else 'on' }}",
            "payload_on": "on", "payload_off": "off",
            "dev_cla": "moisture"}),
        );
    }
    // Honest switch-off verification + detail (distinct from the moisture
    // alarm itself: the alarm stays on until 10 dry minutes, while this says
    // whether the switches are actually verified off right now).
    add(
        "binary_sensor",
        "water_switches_off",
        "Water protection: inverters switched off",
        serde_json::json!({
        "stat_t": format!("{base}/can/water_switches_off"),
        "val_tpl": ON_OFF, "payload_on": "on", "payload_off": "off",
        "icon": "mdi:electric-switch", "entity_category": "diagnostic"}),
    );
    add(
        "sensor",
        "water_status",
        "Water protection status",
        serde_json::json!({
        "stat_t": format!("{base}/can/water_status"),
        "val_tpl": TEXT, "entity_category": "diagnostic"}),
    );
    add(
        "binary_sensor",
        "current_limiting",
        "Proactive current limiting",
        serde_json::json!({
        "stat_t": format!("{base}/battery/current_limiting"), "payload_on": "true", "payload_off": "false",
        "icon": "mdi:current-dc"}),
    );
    add(
        "binary_sensor",
        "heat_film",
        "Battery heating (heat film)",
        serde_json::json!({
        "stat_t": format!("{base}/battery/heat_film_active"), "payload_on": "true", "payload_off": "false",
        "dev_cla": "running", "icon": "mdi:heat-wave"}),
    );
    add(
        "select",
        "heat_film_mode",
        "Battery heating mode",
        serde_json::json!({
        "cmd_t": format!("{base}/cmd/heat_film"), "stat_t": format!("{base}/battery/heat_film_mode"),
        "val_tpl": UNQUOTE,
        "options": ["auto", "on", "off"], "icon": "mdi:thermometer", "entity_category": "config"}),
    );
    add(
        "sensor",
        "pv_power",
        "PV power",
        serde_json::json!({
        "stat_t": format!("{base}/pv/power_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
    );
    add(
        "sensor",
        "load_net_power",
        "Load net power",
        serde_json::json!({
        "stat_t": format!("{base}/load/net_w"), "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
    );
    if st.prices.enabled || !st.prices.today.is_empty() {
        add(
            "sensor",
            "price_today_mean",
            "Price today (mean)",
            serde_json::json!({
            "stat_t": format!("{base}/prices/today_mean_eur_kwh"),
            "unit_of_meas": "EUR/kWh", "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:currency-eur"}),
        );
        add(
            "sensor",
            "price_tomorrow_mean",
            "Price tomorrow (mean)",
            serde_json::json!({
            "stat_t": format!("{base}/prices/tomorrow_mean_eur_kwh"),
            "unit_of_meas": "EUR/kWh", "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:currency-eur"}),
        );
        add(
            "sensor",
            "price_next",
            "Spot price (current slot)",
            serde_json::json!({
            "stat_t": format!("{base}/prices/next_eur_kwh"),
            "unit_of_meas": "EUR/kWh", "dev_cla": "monetary", "stat_cla": "measurement",
            "icon": "mdi:flash"}),
        );
    }
    if st.policy.mode == "optimize" {
        add(
            "sensor",
            "plan_power",
            "Optimizer setpoint",
            serde_json::json!({
            "stat_t": format!("{base}/plan/now_power_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:battery-sync"}),
        );
        add(
            "sensor",
            "plan_intent",
            "Optimizer intent",
            serde_json::json!({
            "stat_t": format!("{base}/plan/now_intent"), "val_tpl": UNQUOTE, "icon": "mdi:state-machine"}),
        );
        add(
            "sensor",
            "plan_est_saving",
            "Optimizer est. saving",
            serde_json::json!({
            "stat_t": format!("{base}/plan/est_saving_eur"), "unit_of_meas": "EUR",
            "dev_cla": "monetary", "stat_cla": "measurement", "icon": "mdi:cash-plus"}),
        );
    }
    if st.meter.available {
        add(
            "sensor",
            "grid_import_today",
            "Grid import today",
            serde_json::json!({
            "stat_t": format!("{base}/grid/import_today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:transmission-tower-import"}),
        );
        add(
            "sensor",
            "grid_export_today",
            "Grid export today",
            serde_json::json!({
            "stat_t": format!("{base}/grid/export_today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:transmission-tower-export"}),
        );
    }
    if st.solar.enabled {
        add(
            "sensor",
            "solar_forecast_now",
            "PV forecast (next hour)",
            serde_json::json!({
            "stat_t": format!("{base}/solar/current_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:solar-power"}),
        );
        add(
            "sensor",
            "solar_forecast_peak",
            "PV forecast peak",
            serde_json::json!({
            "stat_t": format!("{base}/solar/peak_w"), "unit_of_meas": "W",
            "dev_cla": "power", "stat_cla": "measurement", "icon": "mdi:solar-power"}),
        );
        add(
            "sensor",
            "solar_forecast_today",
            "PV forecast today",
            serde_json::json!({
            "stat_t": format!("{base}/solar/today_kwh"), "unit_of_meas": "kWh",
            "dev_cla": "energy", "stat_cla": "total_increasing", "icon": "mdi:solar-power"}),
        );
    }
    for inv in &st.inverters {
        add(
            "sensor",
            &format!("inverter_{}_power", inv.index),
            &format!("Inverter {} power", inv.index),
            serde_json::json!({
                "stat_t": format!("{base}/inverter/{}/power_w", inv.index),
                "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement"}),
        );
        if inv.fan_raw.is_some() {
            // "Fans Pack 01-03" in the vendor app: one fan pack per inverter.
            add(
                "binary_sensor",
                &format!("inverter_{}_fan", inv.index),
                &format!("Fan pack {}", inv.index + 1),
                serde_json::json!({
                    "stat_t": format!("{base}/inverter/{}/fan", inv.index),
                    "payload_on": "true", "payload_off": "false",
                    "dev_cla": "running", "icon": "mdi:fan"}),
            );
            add(
                "sensor",
                &format!("inverter_{}_fan_raw", inv.index),
                &format!("Fan pack {} status (raw)", inv.index + 1),
                serde_json::json!({
                    "stat_t": format!("{base}/inverter/{}/fan_raw", inv.index),
                    "entity_category": "diagnostic", "icon": "mdi:fan-alert"}),
            );
        }
    }
    // Every other snapshot value gets a diagnostic entity. Values that a
    // hand-written entity already reads are skipped, so nothing appears twice.
    let mut covered: std::collections::HashSet<String> = ents
        .iter()
        .filter_map(|(_, obj)| {
            obj.get("stat_t")
                .and_then(|t| t.as_str())
                .map(str::to_string)
        })
        .collect();
    // Read by "Water in the battery cabinet", which is announced only once a
    // cabinet has answered (or while its alarm is still active).
    covered.insert(format!("{base}/can/water_since"));
    covered.insert(format!("{base}/can/water_switches_off"));
    covered.insert(format!("{base}/can/water_status"));
    // The EV mode select used to read `ev/auto_mode`, so a generated diagnostic
    // sensor on `ev/mode` may already be retained on brokers. Keep announcing it
    // rather than orphaning that retained config.
    covered.remove(&format!("{base}/ev/mode"));
    ents.extend(crate::mqtt_snapshot::discovery_entries(
        st,
        prefix,
        device_id,
        &dev,
        base,
        uniq_prefix,
        &covered,
    ));
    let mut n = 0usize;
    for (topic, obj) in ents {
        if let Ok(b) = serde_json::to_vec(&obj) {
            c.publish_retained(&topic, &b);
            n += 1;
        }
    }
    n
}

/// Home Assistant unique id for one entity. The prefix is configurable
/// ([`crate::config::MqttConfig::unique_prefix`]) because Home Assistant keeps
/// the unique ids of entities deleted in its UI and then ignores their discovery
/// configs; bumping the prefix is how an operator re-registers the device.
pub(crate) fn uniq_id(prefix: &str, device_id: &str, object_id: &str) -> String {
    format!("{prefix}:{device_id}:{object_id}")
}

#[cfg(test)]
mod tests {
    use super::{mode_label, mode_payload, optimizer_values, uniq_id, MODE_TOPIC};
    use crate::telemetry::State;

    #[test]
    fn mode_label_distinguishes_planners() {
        let mut st = State::default();
        st.policy.mode = "auto".into();
        assert_eq!(mode_label(&st), "auto");
        st.policy.mode = "optimize".into();
        st.policy.planner = "greedy".into();
        assert_eq!(mode_label(&st), "quick");
        st.policy.planner = "simple".into();
        assert_eq!(mode_label(&st), "simple");
        st.policy.planner = "patient".into();
        assert_eq!(mode_label(&st), "patient");
        st.policy.planner = "dp".into();
        assert_eq!(mode_label(&st), "optimal");
        st.policy.mode = "idle".into();
        assert_eq!(mode_label(&st), "idle");
    }

    #[test]
    fn ev_switch_state_matches_ev_controller_phases() {
        for (phase, expected) in [
            ("idle", "idle"),
            ("waking", "charging"),
            ("starting", "charging"),
            ("charging", "charging"),
            ("stopping", "idle"),
        ] {
            assert_eq!(super::ev_switch_state(phase), expected, "{phase}");
        }
        assert_eq!(super::ev_switch_state("unexpected"), "idle");
    }

    #[test]
    fn mode_payload_is_the_bare_option_text_for_the_select() {
        // HA matches the payload against the select's options as plain text,
        // so a JSON-quoted "simple" is an invalid option.
        let mut stp = state_with_policy();
        stp.policy.planner = "simple".into();
        let payload = mode_payload(&stp).expect("policy is on");
        assert_eq!(payload, "simple"); // planner-faithful: quick is greedy only
        assert!(!payload.contains('"'));
        assert_eq!(mode_payload(&State::default()), None);
    }

    #[test]
    fn unique_id_honours_the_configured_namespace() {
        assert_eq!(
            uniq_id("emaldo-local", "HMvTESTDEVICE1", "battery_soc"),
            "emaldo-local:HMvTESTDEVICE1:battery_soc"
        );
        assert_eq!(
            uniq_id("emaldo-local2", "HMvTESTDEVICE1", "battery_soc"),
            "emaldo-local2:HMvTESTDEVICE1:battery_soc"
        );
    }
    fn state_with_policy() -> State {
        let mut st = State::default();
        st.policy.mode = "optimize".into();
        st.policy.setpoint_w = -1200;
        st.policy.reason = "mode=optimize; soc=24.0%".into();
        st.policy.plan.slots = vec![crate::optimizer::PlanSlot::default(); 96];
        st.policy.plan.est_saving_eur = 1.75;
        st.control.writes_enabled = false;
        st.control.write_count = 0;
        st.control.last_result = "WOULD-WRITE override (96 slots): mode=optimize".into();
        st
    }

    /// An installation that never runs the policy engine must not gain entities.
    #[test]
    fn no_policy_means_no_optimizer_topics() {
        assert!(
            optimizer_values(&State::default()).is_none(),
            "engine never ticked"
        );
    }

    #[test]
    fn the_optimizer_topics_carry_the_decision_and_the_write_result() {
        let mut stp = state_with_policy();
        stp.policy.planner = "dp".into();
        let vals = optimizer_values(&stp).expect("policy is on");
        let get = |t: &str| {
            vals.iter()
                .find(|(k, _)| k == t)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        // optimize + dp → "optimal" (quick = greedy). This is the mode a
        // controller reads to know the box is planning for itself.
        assert!(
            vals.iter().all(|(k, _)| k != MODE_TOPIC),
            "the mode topic must come only from the raw label writer"
        );
        assert_eq!(mode_payload(&stp).as_deref(), Some("optimal"));
        assert_eq!(get("policy/setpoint_w"), serde_json::json!(-1200));
        assert_eq!(
            get("control/writes_enabled"),
            serde_json::json!("off"),
            "dry-run has to be visible as such"
        );
        let attrs = get("policy/status");
        assert_eq!(attrs["plan_slots"], serde_json::json!(96));
        assert_eq!(attrs["plan_est_saving_eur"], serde_json::json!(1.75));
        assert!(
            attrs["last_result"]
                .as_str()
                .unwrap_or_default()
                .starts_with("WOULD-WRITE"),
            "the dry-run note is the operator's evidence: {attrs}"
        );
    }
}

#[cfg(test)]
mod fan_tests {
    use super::*;

    #[test]
    fn fan_entities_are_announced_once_the_fan_byte_was_read() {
        let mut st = State {
            inverters: vec![crate::telemetry::InverterState::default()],
            ..State::default()
        };
        let before = discovery_groups(&st);
        st.inverters[0].fan_raw = Some(1);
        let one = discovery_groups(&st);
        assert_ne!(one, before, "re-announce when fans appear");
        st.inverters.push(crate::telemetry::InverterState {
            index: 1,
            fan_raw: Some(0),
            ..Default::default()
        });
        assert_ne!(
            discovery_groups(&st),
            one,
            "and again when another pack appears"
        );
        st.inverters.truncate(1);
        assert_eq!(st.inverters[0].fan_on(), Some(true));
        st.inverters[0].fan_raw = Some(0);
        assert_eq!(st.inverters[0].fan_on(), Some(false));
    }

    /// Capture everything published during one discovery + state pass.
    fn capture_mqtt(st: &State) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(500)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
            }
            let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]);
            let _ = sock.flush();
            std::thread::sleep(std::time::Duration::from_millis(400));
            let mut rest = Vec::new();
            let _ = sock.read_to_end(&mut rest);
            buf.extend_from_slice(&rest);
            String::from_utf8_lossy(&buf).into_owned()
        });
        let c = Client::new(
            &format!("mqtt://127.0.0.1:{port}"),
            "",
            "",
            "HMvTESTDEVICE1",
            false,
            None,
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        let pol = crate::config::PolicyConfig::default();
        publish_discovery(
            &c,
            "homeassistant",
            "HMvTESTDEVICE1",
            "Test",
            st,
            "emaldo/powercore",
            "t",
        );
        publish_state(&c, "emaldo/powercore", st, &pol);
        std::thread::sleep(std::time::Duration::from_millis(300));
        c.close();
        handle.join().unwrap()
    }

    fn config_from(sent: &str, entity: &str) -> Option<serde_json::Value> {
        let topic = format!("homeassistant/{entity}/config");
        let rest = &sent[sent.find(&topic)? + topic.len()..];
        let json = &rest[rest.find('{')?..];
        serde_json::Deserializer::from_str(json)
            .into_iter()
            .next()?
            .ok()
    }

    fn published_json(sent: &str, topic: &str) -> serde_json::Value {
        // QoS 0 PUBLISH: 2-byte big-endian topic length (topic < 128 bytes), then
        // the topic, then the payload immediately.
        let len = char::from(u8::try_from(topic.len()).unwrap());
        let needle = format!("\0{len}{topic}");
        let rest = &sent[sent.rfind(&needle).expect("topic published") + needle.len()..];
        serde_json::Deserializer::from_str(rest)
            .into_iter()
            .next()
            .expect("JSON payload")
            .expect("valid JSON payload")
    }

    #[test]
    fn control_entities_accept_the_values_they_are_sent() {
        let mut st = State::default();
        st.ev.available = true;
        st.ev.mode = "cheapest".into();
        st.ev.auto = false;
        st.ev.session = "waking".into();
        st.policy.mode = "optimize".into();
        let sent = capture_mqtt(&st);
        let config = |entity: &str| config_from(&sent, entity).expect("entity announced");
        // Everything the settings page accepts has to fit the number entity.
        for limit in ["charge_limit", "discharge_limit"] {
            let c = config(&format!("number/HMvTESTDEVICE1/{limit}"));
            assert_eq!(c["max"], crate::config::MAX_BATTERY_POWER_W);
            assert!(c["name"].as_str().unwrap().contains("0 = no limit"));
        }
        // 0 A while nothing charges.
        assert_eq!(config("number/HMvTESTDEVICE1/ev_current")["min"], 0);
        for text in [
            "select/HMvTESTDEVICE1/ev_mode",
            "switch/HMvTESTDEVICE1/ev_charging",
            "select/HMvTESTDEVICE1/heat_film_mode",
        ] {
            assert_eq!(config(text)["val_tpl"], UNQUOTE, "{text}");
        }
        let ev_mode = config("select/HMvTESTDEVICE1/ev_mode");
        assert_eq!(ev_mode["stat_t"], "emaldo/powercore/ev/mode");
        assert_eq!(
            ev_mode["options"],
            serde_json::json!(["manual", "pv_excess", "cheapest", "scheduled"])
        );
        assert_eq!(
            published_json(&sent, "emaldo/powercore/ev/mode"),
            serde_json::json!("cheapest")
        );
        assert_eq!(
            published_json(&sent, "emaldo/powercore/ev/auto_mode"),
            serde_json::json!("manual")
        );
        assert_eq!(
            published_json(&sent, "emaldo/powercore/ev/switch_state"),
            serde_json::json!("charging")
        );
        // The pre-existing diagnostic sensor on ev/mode is not orphaned.
        assert!(config_from(&sent, "sensor/HMvTESTDEVICE1/ev_mode").is_some());
        assert_eq!(
            config("sensor/HMvTESTDEVICE1/derate_limit")["val_tpl"],
            crate::discovery::TEXT
        );
        assert_eq!(
            config("binary_sensor/HMvTESTDEVICE1/inverter_sleep")["val_tpl"],
            ON_OFF
        );
    }

    #[test]
    fn water_alarm_is_announced_once_a_cabinet_answered() {
        let mut st = State::default();
        let before = discovery_groups(&st);
        let sent = capture_mqtt(&st);
        assert!(!sent.contains("cabinet_water"));
        assert!(!sent.contains("/can_water_since/config"));
        st.can.cabinets = vec![crate::telemetry::CabinetStatus::default()];
        assert_ne!(discovery_groups(&st), before, "re-announce");
        let sent = capture_mqtt(&st);
        assert!(sent.contains("binary_sensor/HMvTESTDEVICE1/cabinet_water/config"));
        assert!(
            !sent.contains("/can_water_since/config"),
            "one entity, not a second one from the snapshot"
        );
    }

    #[test]
    fn water_switch_off_and_status_mqtt_honest_dedup_and_survive_empty_cabinets() {
        let mut st = State::default();
        let now = crate::telemetry::now_unix();
        st.can.water_since = now;
        st.can.cabinets.clear(); // all cabinets dropped from telemetry while alarm still latched
        st.can.water_switches_off = false;
        st.can.water_status = "switch-off NOT confirmed — retrying".into();
        st.sleep.sleeping = false;
        let sent = capture_mqtt(&st);
        assert!(
            config_from(&sent, "binary_sensor/HMvTESTDEVICE1/cabinet_water").is_some(),
            "moisture alarm entity stays announced while water_since != 0"
        );
        assert!(config_from(&sent, "binary_sensor/HMvTESTDEVICE1/water_switches_off").is_some());
        assert!(config_from(&sent, "sensor/HMvTESTDEVICE1/water_status").is_some());
        assert_eq!(
            sent.matches("water_switches_off/config").count(),
            1,
            "no duplicate discovery configs"
        );
        assert_eq!(
            sent.matches("water_status/config").count(),
            1,
            "no duplicate status config"
        );
        assert_eq!(sent.matches("cabinet_water/config").count(), 1);
        // Numeric JSON payloads are not self-delimiting in a raw TCP capture;
        // check the exact bytes right after topic instead of StreamDeserializer.
        let ws_topic = "emaldo/powercore/can/water_since";
        let ws_needle = format!(
            "\0{}{}",
            char::from(u8::try_from(ws_topic.len()).unwrap()),
            ws_topic
        );
        let ws_pos = sent.rfind(&ws_needle).expect("water_since topic published") + ws_needle.len();
        assert!(
            sent[ws_pos..].starts_with(&now.to_string()),
            "water_since value published even with empty cabinets"
        );
        assert_eq!(
            published_json(&sent, "emaldo/powercore/can/water_switches_off"),
            serde_json::json!("off")
        );
        assert_eq!(
            published_json(&sent, "emaldo/powercore/can/water_status"),
            serde_json::json!("switch-off NOT confirmed — retrying")
        );

        // Verified physical off during water -> water_switches_off topic flips to on.
        st.can.water_switches_off = true;
        st.can.water_status = "inverters switched off (all switch nodes read back 0)".into();
        let sent2 = capture_mqtt(&st);
        assert_eq!(
            published_json(&sent2, "emaldo/powercore/can/water_switches_off"),
            serde_json::json!("on")
        );
    }

    #[test]
    fn gridrewards_entities_only_appear_when_enabled() {
        let off = capture_mqtt(&State::default());
        // Hand-written entities stay hidden while disabled; generated false
        // boolean flags may still get diagnostic binary sensors.
        assert!(config_from(&off, "sensor/HMvTESTDEVICE1/gridrewards_state").is_none());
        assert!(config_from(&off, "switch/HMvTESTDEVICE1/gridrewards_paused").is_none());

        let st = State {
            grid_freq_hz: 50.02,
            gridrewards: crate::gridrewards::Status {
                enabled: true,
                state: Some("idle".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let on = capture_mqtt(&st);
        assert!(on.contains("gridrewards_state/config"), "{on}");
        assert!(on.contains("gridrewards_paused/config"), "{on}");
        assert!(on.contains("grid_frequency/config"), "{on}");
        assert!(on.contains("emaldo/powercore/gridrewards/state"), "{on}");
        assert!(on.contains("emaldo/powercore/grid/freq_hz"), "{on}");
        let pause = config_from(&on, "switch/HMvTESTDEVICE1/gridrewards_paused").unwrap();
        assert_eq!(pause["payload_on"], "true");
        assert_eq!(pause["payload_off"], "false");
        assert_eq!(pause["state_on"], "on");
        assert_eq!(pause["state_off"], "off");
        assert_eq!(pause["val_tpl"], ON_OFF);
    }
}
