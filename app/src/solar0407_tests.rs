//! Offline regression: exact production telemetry and AC handoff functions.
use super::*;
use crate::config::{AcPlanning, ExternalPvConfig};

// Test-only, thread-local clock: cross-mode planner comparisons must receive
// the same instant, including the partly elapsed current quarter.
thread_local! { static NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }; }
pub(super) fn test_now() -> Option<u64> {
    NOW.with(|n| n.get())
}
pub(crate) struct Clock(Option<u64>);
pub(crate) fn clock(now: u64) -> Clock {
    Clock(NOW.with(|n| n.replace(Some(now))))
}
impl Drop for Clock {
    fn drop(&mut self) {
        NOW.with(|n| n.set(self.0));
    }
}

fn configured() -> ExternalPvConfig {
    let c = ExternalPvConfig {
        enabled: true,
        host: "offline.invalid".into(),
        planning: AcPlanning::Net,
        topology_confirmed: true,
        external_limit_w: 24500,
        ..Default::default()
    };
    crate::acsolar::configure(&c);
    crate::acsolar::current_config().unwrap()
}
fn fresh(net: f64, battery: f64) -> State {
    let now = now_unix();
    let mut st = State::default();
    st.load.net_w = 600.0;
    st.load.derived = true;
    st.grid.net_w = net + battery;
    st.grid.updated_at = now;
    st.battery.power_w = battery;
    st.battery.modules = 1;
    st.can.enabled = true;
    st.can.active_poll = true;
    st.can.expected_seats = vec![(1, 1)];
    st.can.batteries = vec![CanBattery {
        cabinet: 1,
        position: 1,
        last_seen: now,
        ..Default::default()
    }];
    st
}

#[test]
fn solar0407_accepts_confirmed_strong_net_export() {
    let _g = crate::acsolar::test_guard();
    let c = configured();
    crate::acsolar::publish_checked(&c, Some(3000.0), false);
    let mut st = fresh(-2400.0, 0.0);
    derive_load(&mut st);
    assert_eq!(st.load.net_w, -2400.0);
    assert_eq!(crate::acsolar::derived_reason(&st, 1.0, 3000.0), None);
}

#[test]
fn solar0407_sweep_roofs_ac_envelope_and_battery_directions() {
    let _g = crate::acsolar::test_guard();
    let c = configured();
    let mut cases = 0;
    for pv in (0..=16560).chain([20000, 24499, 24500]) {
        crate::acsolar::publish_checked(&c, Some(pv as f64), false);
        for house in [0.0, 600.0, 3000.0, 12000.0] {
            for bat in [-10000.0, -3000.0, 0.0, 3000.0, 10000.0] {
                let net = house - pv as f64;
                let mut st = fresh(net, bat);
                derive_load(&mut st);
                assert_eq!(st.load.net_w, net, "pv={pv} house={house} bat={bat}");
                assert_eq!(crate::acsolar::derived_reason(&st, 1.0, pv as f64), None);
                cases += 1;
            }
        }
    }
    println!("solar0407 swept {cases} actual derive_load/derived_reason combinations");
}

#[test]
fn solar0407_scope_and_glitches_fail_closed() {
    let _g = crate::acsolar::test_guard();
    let c = configured();
    let check = |mut st: State, watts: f64| {
        crate::acsolar::publish_checked(&c, Some(watts), false);
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 600.0);
    };
    for w in [0.0, 2399.0, 24501.0, -1.0, f64::NAN, f64::INFINITY] {
        check(fresh(-2400.0, 0.0), w);
    }
    // The historic stale-grid + charging-spike failure is still impossible
    // after reconstruction with the actual smaller external production.
    check(fresh(-7600.0, 8000.0), 3000.0);
    for mutate in [
        |s: &mut State| s.grid.updated_at = now_unix() - 6,
        |s: &mut State| s.grid.updated_at = 0,
        |s: &mut State| s.grid.updated_at = now_unix() + 1,
        |s: &mut State| s.can.batteries[0].last_seen = now_unix() - 6,
        |s: &mut State| s.can.batteries[0].last_seen = now_unix() + 1,
        |s: &mut State| s.can.batteries.clear(),
        |s: &mut State| s.can.expected_seats.push((1, 2)),
        |s: &mut State| s.can.enabled = false,
        |s: &mut State| s.pv.power_w = 100.0,
        |s: &mut State| s.pv.mppts = 1,
        |s: &mut State| s.grid.net_w = f64::NAN,
        |s: &mut State| s.battery.power_w = f64::INFINITY,
    ] {
        let mut st = fresh(-2400.0, 0.0);
        mutate(&mut st);
        check(st, 3000.0);
    }
    for mutate in [
        |c: &mut ExternalPvConfig| c.enabled = false,
        |c: &mut ExternalPvConfig| c.planning = AcPlanning::Off,
        |c: &mut ExternalPvConfig| c.planning = AcPlanning::Gross,
        |c: &mut ExternalPvConfig| c.topology_confirmed = false,
        |c: &mut ExternalPvConfig| c.external_limit_w = 0,
        |c: &mut ExternalPvConfig| c.external_limit_w = 2500,
    ] {
        let mut bad = c.clone();
        mutate(&mut bad);
        crate::acsolar::configure(&bad);
        let bad = crate::acsolar::current_config().unwrap();
        crate::acsolar::publish_checked(&bad, Some(3000.0), false);
        let mut st = fresh(-2400.0, 0.0);
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 600.0);
    }
    crate::acsolar::configure(&c);
    let mut stale = fresh(-2400.0, 0.0);
    stale.load.net_w = -2400.0;
    stale.grid.updated_at = now_unix() - 6;
    assert!(crate::acsolar::derived_reason(&stale, 1.0, 3000.0).is_some());
}

#[test]
fn solar0407_rejected_missing_recovery_and_bootstrap() {
    let _g = crate::acsolar::test_guard();
    let c = configured();
    for rejected in [false, true] {
        crate::acsolar::publish_checked(&c, None, rejected);
        let mut st = fresh(-2400.0, 0.0);
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 600.0);
        // The worker checks a private candidate against the fresh complete
        // group before publishing; the old rejected snapshot is not trusted.
        derive_load_with_external(&mut st, 3000.0);
        assert_eq!(st.load.net_w, -2400.0);
        assert_eq!(crate::acsolar::derived_reason(&st, 1.0, 3000.0), None);
        crate::acsolar::publish_checked(&c, Some(3000.0), false);
        let mut actual = fresh(-2400.0, 0.0);
        derive_load(&mut actual);
        assert_eq!(actual.load.net_w, -2400.0);
    }
    let mut direct = fresh(-2400.0, 0.0);
    direct.load.derived = false;
    derive_load(&mut direct);
    derive_load_with_external(&mut direct, 3000.0);
    assert_eq!(direct.load.net_w, 600.0);
}

#[test]
fn solar0407_original_limits_without_external_evidence() {
    let _g = crate::acsolar::test_guard();
    for (net, want) in [
        (-2000.0, -2000.0),
        (-2000.001, 600.0),
        (50000.0, 50000.0),
        (50000.001, 600.0),
    ] {
        let mut st = fresh(net, 0.0);
        derive_load(&mut st);
        assert_eq!(st.load.net_w, want);
    }
}

#[test]
fn solar0407_passive_can_aggregate_charge_discharge_and_silent_pack() {
    let _g = crate::acsolar::test_guard();
    let c = configured();
    crate::acsolar::publish_checked(&c, Some(3000.0), false);
    for ma in [-10000, 0, 10000] {
        let mut st = fresh(-2400.0, 0.0);
        st.can.active_poll = false;
        st.can.expected_seats.clear();
        st.can.batteries = (1..=3)
            .map(|position| CanBattery {
                cabinet: 1,
                position,
                voltage_mv: 51200,
                current_ma: ma,
                last_seen: now_unix(),
                ..Default::default()
            })
            .collect();
        crate::can::apply_bank(&mut st.battery, &st.can.batteries);
        st.grid.net_w = -2400.0 + st.battery.power_w;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, -2400.0);
        assert_eq!(crate::acsolar::derived_reason(&st, 1.0, 3000.0), None);
        st.load.net_w = 600.0;
        st.can.batteries[2].last_seen = now_unix() - 6;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 600.0);
        st.can.batteries.pop();
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 600.0, "aggregate module count mismatch");
    }
}
