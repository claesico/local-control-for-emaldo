// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// The realtime power figures for the sign-in page. This is the one reading
// available without a login, so it holds only what the flow diagram draws.

use crate::config::Config;
use crate::telemetry::State;

/// None unless the server is closed to everything outside the LAN: these
/// figures show when a home is in use. Also none before a password is set,
/// and none when `web.live_without_login` is off — then the sign-in page
/// has no figures at all, everything behind the login.
pub fn live_json(cfg: &Config, st: &State) -> Option<serde_json::Value> {
    if !cfg.web.lan_only || cfg.admin.password_hash.is_empty() || !cfg.web.live_without_login {
        return None;
    }
    // Current slot price, so the flow diagram can show cost per hour. Market
    // currency; the signed-in page converts to the display currency.
    let now = st.updated_at;
    let price = st
        .prices
        .next_slots
        .iter()
        .find(|s| s.start <= now && now < s.start + 900)
        .or_else(|| st.prices.next_slots.last());
    Some(serde_json::json!({
        "pv_w": st.pv.power_w,
        // Display figures: a front-of-meter wallbox's draw is added to the
        // shown grid and house consumption, so the diagram reads the same
        // either way (the EV node lifts it back out via `ev_w`).
        "grid_w": st.grid.net_w + crate::telemetry::display_car_w(st),
        "grid_phase_w": grid_phase_w(st),
        "grid_phase_a": grid_phase_a(st),
        "battery_w": st.battery.power_w,
        "load_w": st.load.net_w + crate::telemetry::display_car_w(st),
        "keepon_w": st.keepon_w,
        "ev_w": st.vehicle_w,
        "ev_phase_a": st.ocpp_ev.phase_a,
        "ev_unmetered": st.ocpp_ev.unmetered,
        "ev_phases": if st.ocpp_ev.charging && st.ocpp_ev.phases > 0 {
            st.ocpp_ev.phases
        } else {
            cfg.hardware.ev_phases.max(1)
        },
        "ev_enabled": st.ev.enabled,
        "soc_percent": st.battery.soc_percent,
        "price_eur_kwh": price.map(|s| s.eur_kwh),
        "price_currency": st.prices.currency,
        "updated_at": st.updated_at,
        "devices": devices_json(cfg),
    }))
}

/// Which devices the Overview draws. A symbol for a device that is not set
/// up would only show a dash, so the page hides it. The same answer goes to
/// the sign-in page and to the status reply, so the diagram looks alike in both.
pub fn devices_json(cfg: &Config) -> serde_json::Value {
    serde_json::json!({
        // Either solar setting counts: the production forecast, or an
        // external inverter that is switched on and has an address.
        "solar": cfg.solar.enabled || cfg.external_pv.active(),
        // Either the built-in gun or an external OCPP wallbox.
        "ev": cfg.hardware.ev_enabled || cfg.policy.ocpp_charger.enabled,
        // Backup circuits ("Keep-On") hang off the inverters; the setting
        // says the home has any.
        "keepon": cfg.hardware.display_ups_installed,
    })
}

/// Per-phase power at the meter, W (+ = import), when the meter is present.
fn grid_phase_w(st: &State) -> Option<[i32; 3]> {
    st.meter.available.then_some(st.meter.power_w)
}

/// Per-phase current as the meter measures it, A (apparent: it includes the
/// reactive current that the active power alone does not show). None while the
/// meter is absent.
fn grid_phase_a(st: &State) -> Option<[f64; 3]> {
    st.meter
        .available
        .then(|| st.meter.current_a.map(|a| (a * 100.0).round() / 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_up() -> Config {
        let mut cfg = Config::default();
        cfg.admin.password_hash = "set".into();
        cfg.web.lan_only = true;
        cfg
    }

    #[test]
    fn gives_only_the_flow_figures() {
        let reply = live_json(&signed_up(), &State::default()).unwrap();
        let mut keys: Vec<_> = reply.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "battery_w",
                "devices",
                "ev_enabled",
                "ev_phase_a",
                "ev_phases",
                "ev_unmetered",
                "ev_w",
                "grid_phase_a",
                "grid_phase_w",
                "grid_w",
                "keepon_w",
                "load_w",
                "price_currency",
                "price_eur_kwh",
                "pv_w",
                "soc_percent",
                "updated_at"
            ]
        );
    }

    #[test]
    fn keepon_power_goes_to_the_sign_in_page() {
        let st = State {
            keepon_w: 240.0,
            ..State::default()
        };
        let reply = live_json(&signed_up(), &st).unwrap();
        assert_eq!(reply["keepon_w"], 240.0);
    }

    /// The three devices are decided by their own settings and by nothing else.
    #[test]
    fn each_device_follows_its_own_setting() {
        let mut base = Config::default();
        base.hardware.ev_enabled = false;
        let none = devices_json(&base);
        assert_eq!(
            none,
            serde_json::json!({ "solar": false, "ev": false, "keepon": false })
        );

        let mut cfg = base.clone();
        cfg.hardware.display_ups_installed = true;
        assert_eq!(
            devices_json(&cfg),
            serde_json::json!({ "solar": false, "ev": false, "keepon": true })
        );

        let mut gun = base.clone();
        gun.hardware.ev_enabled = true;
        assert_eq!(devices_json(&gun)["ev"], true);

        let mut ocpp = base.clone();
        ocpp.policy.ocpp_charger.enabled = true;
        assert_eq!(devices_json(&ocpp)["ev"], true);
    }

    #[test]
    fn solar_shows_for_the_forecast_or_for_an_external_inverter_with_an_address() {
        let mut forecast = Config::default();
        forecast.solar.enabled = true;
        assert_eq!(devices_json(&forecast)["solar"], true);

        let mut external = Config::default();
        external.external_pv.enabled = true;
        external.external_pv.host = "192.0.2.10".into();
        assert_eq!(devices_json(&external)["solar"], true);

        // Switched on without an address, the poller has nothing to read.
        let mut no_address = Config::default();
        no_address.external_pv.enabled = true;
        assert_eq!(devices_json(&no_address)["solar"], false);

        // An address that is switched off does not count.
        let mut off = Config::default();
        off.external_pv.host = "192.0.2.10".into();
        assert_eq!(devices_json(&off)["solar"], false);
    }

    #[test]
    fn the_sign_in_page_gets_the_same_flags() {
        let mut cfg = signed_up();
        cfg.hardware.display_ups_installed = true;
        let reply = live_json(&cfg, &State::default()).unwrap();
        assert_eq!(reply["devices"], devices_json(&cfg));
    }

    #[test]
    fn the_meter_s_measured_phase_currents_reach_the_flow_feed() {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.current_a = [2.464, 2.2, 3.9];
        let reply = live_json(&signed_up(), &st).unwrap();
        // Rounded to whole centiamps of display precision; apparent current,
        // not W / 230 V.
        assert_eq!(reply["grid_phase_a"], serde_json::json!([2.46, 2.2, 3.9]));
        assert_eq!(reply["grid_phase_w"], serde_json::json!([0, 0, 0]));
        // Without a meter there is nothing to show.
        let reply = live_json(&signed_up(), &State::default()).unwrap();
        assert!(reply["grid_phase_a"].is_null());
        assert!(reply["grid_phase_w"].is_null());
    }

    #[test]
    fn closed_to_anonymous_viewers_when_the_switch_is_off() {
        let mut cfg = signed_up();
        cfg.web.live_without_login = false;
        assert!(live_json(&cfg, &State::default()).is_none());
    }

    #[test]
    fn gives_the_price_of_the_current_quarter() {
        let slots = vec![
            crate::telemetry::PriceSlot {
                start: 0,
                local_hhmm: String::new(),
                eur_kwh: 0.10,
                estimated: false,
            },
            crate::telemetry::PriceSlot {
                start: 900,
                local_hhmm: String::new(),
                eur_kwh: 0.20,
                estimated: false,
            },
        ];
        let price_at = |now: u64| {
            let st = crate::telemetry::State {
                updated_at: now,
                prices: crate::telemetry::PricesState {
                    currency: "EUR".into(),
                    next_slots: slots.clone(),
                    ..Default::default()
                },
                ..Default::default()
            };
            live_json(&signed_up(), &st).unwrap()["price_eur_kwh"].as_f64()
        };
        assert_eq!(price_at(500), Some(0.10));
        assert_eq!(price_at(1000), Some(0.20));
        // Past the last known slot: fall back to the newest price rather than none.
        assert_eq!(price_at(5000), Some(0.20));
    }

    #[test]
    fn closed_without_the_lan_boundary_or_a_password() {
        let mut open = signed_up();
        open.web.lan_only = false;
        assert!(live_json(&open, &State::default()).is_none());
        assert!(live_json(&Config::default(), &State::default()).is_none());
    }
}
