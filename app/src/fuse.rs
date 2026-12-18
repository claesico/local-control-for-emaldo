// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Main fuse guard: lowers the charge setpoint so that no phase of the grid
// connection exceeds a chosen share of the main fuse rating.
//
// A fuse trips per phase, so the decision uses the grid meter's per-phase
// current (which includes reactive current), not the total power. The three
// phase inverters share a setpoint equally, so the most loaded phase decides
// for all of them. The guard only ever lowers charging.
//
// It is a software aid that reacts within seconds; it does not replace the
// fuses or a certified load balancer.

use std::collections::VecDeque;

use crate::config::FuseGuardConfig;
use crate::telemetry::{FuseStatus, State};

/// A meter sample older than this cannot be trusted to protect the fuses.
const METER_MAX_AGE_SECS: u64 = 20;
/// A phase voltage below this means the sample (or the phase) is not usable.
const MIN_PHASE_VOLTAGE: f64 = 150.0;
/// Largest increase per step. Reductions are immediate (every meter sample);
/// increases come at most once per `RAMP_UP_INTERVAL_SECS`, so the battery
/// cannot overshoot while the meter and the inverters lag behind each other.
const RAMP_UP_W: i32 = 1000;
const RAMP_UP_INTERVAL_SECS: u64 = 10;
/// The inverters are one per phase.
const PHASES: usize = 3;

#[derive(Debug, Default)]
pub struct FuseGuard {
    /// Highest charge power currently allowed.
    cap_w: i32,
    /// What the last call let through; bounds how much of the measured grid
    /// current can be attributed to the battery.
    granted_w: i32,
    sample_at: u64,
    /// When the cap last rose (unix seconds).
    raised_at: u64,
}

impl FuseGuard {
    pub(crate) fn policy_limit(
        &mut self,
        policy: &crate::config::PolicyConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
    ) -> (i32, FuseStatus) {
        let result = self.limit(&policy.fuse_guard, st, wanted_w, now);
        if wanted_w > 0 && policy.derate.enabled && st.battery.charge_blocked {
            // The MOS veto follows this guard. Forget the unused grant but
            // keep sample_at so only a new meter sample can restart charging.
            self.cap_w = 0;
            self.granted_w = 0;
            self.raised_at = 0;
        }
        result
    }

    /// Return the setpoint to use instead of `wanted_w` (+ = charge) and what
    /// to show the user. Non-charging setpoints pass through unchanged.
    pub fn limit(
        &mut self,
        cfg: &FuseGuardConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
    ) -> (i32, FuseStatus) {
        let mut status = FuseStatus {
            enabled: cfg.enabled,
            limit_a: cfg.limit_a(),
            meter_ok: meter_usable(st, now),
            phase_a: st.meter.current_a,
            limiting: false,
            planning_charge_w: None,
        };
        if !cfg.enabled {
            *self = FuseGuard::default();
            return (wanted_w, status);
        }
        if !status.meter_ok {
            // Fail safe: without a measurement, do not charge.
            *self = FuseGuard::default();
            status.limiting = wanted_w > 0;
            return (wanted_w.min(0), status);
        }
        if wanted_w <= 0 {
            // The next charge starts from zero and ramps up again.
            *self = FuseGuard::default();
            return (wanted_w, status);
        }
        if st.meter.updated_at != self.sample_at {
            self.sample_at = st.meter.updated_at;
            let allowed = allowed_charge_w(cfg, st, self.granted_w);
            if allowed < self.cap_w {
                // Overload protection: down at once, never gradually.
                self.cap_w = allowed;
            } else if now.saturating_sub(self.raised_at) >= RAMP_UP_INTERVAL_SECS {
                self.cap_w = allowed.min(self.cap_w.saturating_add(RAMP_UP_W));
                self.raised_at = now;
            }
        }
        let granted = wanted_w.min(self.cap_w);
        status.limiting = granted < wanted_w;
        self.granted_w = granted;
        (granted, status)
    }
}

/// Charge power the fuses leave room for right now, whether or not the battery
/// is charging. None when the guard is off or there is no usable measurement.
pub fn headroom_w(cfg: &FuseGuardConfig, st: &State, now: u64) -> Option<i32> {
    // i32::MAX: everything the battery draws from the grid is counted as its own.
    (cfg.enabled && meter_usable(st, now)).then(|| allowed_charge_w(cfg, st, i32::MAX))
}

/// How long the house load is remembered when estimating room. Minutes, not
/// hours: after a blocked period the plan must see freed-up fuses soon, and the
/// guard itself lowers charging at once if the load returns.
const ROOM_WINDOW_SECS: u64 = 5 * 60;
const ROOM_SAMPLE_SECS: u64 = 10;
/// One minute of data before the estimate is used.
const ROOM_MIN_SAMPLES: usize = 6;
/// Margin below the cautious reading, so a plan is not late if the house draws
/// more than it has lately.
const ROOM_MARGIN_PERCENT: i64 = 90;
/// Rounded down to this, so that small changes do not cause replanning.
const ROOM_STEP_W: i32 = 500;
/// Never plan as if charging were impossible: the guard still has the last word.
const ROOM_FLOOR_W: i32 = 1000;

/// Recent fuse headroom, to tell the planner what charging power to count on.
/// Without it the planner assumes the configured maximum, reserves too few
/// quarter-hours and the battery is not full in time.
#[derive(Debug, Default)]
pub struct ChargeRoom {
    /// (time, headroom W), oldest first.
    samples: VecDeque<(u64, i32)>,
}

impl ChargeRoom {
    pub fn note(&mut self, now: u64, headroom_w: Option<i32>) {
        while self
            .samples
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) > ROOM_WINDOW_SECS)
        {
            self.samples.pop_front();
        }
        let due = self
            .samples
            .back()
            .is_none_or(|&(at, _)| now.saturating_sub(at) >= ROOM_SAMPLE_SECS);
        if let (Some(watts), true) = (headroom_w, due) {
            self.samples.push_back((now, watts));
        }
    }

    /// A cautious figure: a quarter of the recent readings were lower, less a
    /// margin. None until there is enough data.
    pub fn planning_w(&self) -> Option<i32> {
        if self.samples.len() < ROOM_MIN_SAMPLES {
            return None;
        }
        let mut watts: Vec<i32> = self.samples.iter().map(|&(_, w)| w).collect();
        watts.sort_unstable();
        let cautious = i64::from(watts[watts.len() / 4]) * ROOM_MARGIN_PERCENT / 100;
        let stepped = i32::try_from(cautious).unwrap_or(i32::MAX) / ROOM_STEP_W * ROOM_STEP_W;
        Some(stepped.max(ROOM_FLOOR_W))
    }
}

/// True when any phase is above the limit right now.
pub fn overloaded(cfg: &FuseGuardConfig, st: &State, now: u64) -> bool {
    cfg.enabled
        && meter_usable(st, now)
        && st
            .meter
            .current_a
            .iter()
            .zip(st.meter.power_w)
            .any(|(amps, watts)| watts > 0 && *amps > cfg.limit_a())
}

/// True when the grid meter reading is fresh and its voltages are plausible.
pub fn meter_usable(st: &State, now: u64) -> bool {
    st.meter.available
        && now.saturating_sub(st.meter.updated_at) <= METER_MAX_AGE_SECS
        && st.meter.voltage_v.iter().all(|v| *v >= MIN_PHASE_VOLTAGE)
}

/// Total charge power that keeps every phase within the limit: what the
/// battery already draws from the grid plus the headroom of the fullest phase.
fn allowed_charge_w(cfg: &FuseGuardConfig, st: &State, granted_w: i32) -> i32 {
    // PV charges the battery on the DC side and does not load the fuses.
    // Taking the smallest estimate of the battery's grid draw errs on the
    // side of less charging.
    let from_grid = (st.battery.power_w - st.pv.power_w).clamp(0.0, f64::from(granted_w));
    let headroom_per_phase = (0..PHASES)
        .map(|i| {
            let volts = st.meter.voltage_v[i];
            let exported_w = f64::from(-st.meter.power_w[i].min(0));
            if exported_w > 0.0 {
                // The measured current also holds reactive current, which
                // charging would not cancel.
                volts * cfg.limit_a() + exported_w
            } else {
                volts * (cfg.limit_a() - st.meter.current_a[i])
            }
        })
        .fold(f64::INFINITY, f64::min);
    (from_grid + headroom_per_phase * PHASES as f64).max(0.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn cfg() -> FuseGuardConfig {
        FuseGuardConfig {
            enabled: true,
            main_fuse_a: 20,
            limit_percent: 80,
        }
    }

    /// 230 V on all phases with the given currents, all importing.
    fn state(amps: [f64; 3], at: u64) -> State {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.updated_at = at;
        st.meter.voltage_v = [230.0; 3];
        st.meter.current_a = amps;
        st.meter.power_w = amps.map(|a| (a * 230.0) as i32);
        st
    }

    /// Run `samples` meter updates with a constant house load plus a battery
    /// that follows the previous setpoint.
    fn settle(house_a: [f64; 3], wanted: i32, samples: u64) -> (i32, [f64; 3]) {
        // One meter sample every 5 s, as on the real meter.
        let mut guard = FuseGuard::default();
        let (mut out, mut amps) = (0, house_a);
        for n in 0..samples {
            amps = house_a.map(|a| a + f64::from(out) / 3.0 / 230.0);
            let mut st = state(amps, NOW + n * 5);
            st.battery.power_w = f64::from(out);
            out = guard.limit(&cfg(), &st, wanted, NOW + n * 5).0;
        }
        (out, amps)
    }

    #[test]
    fn headroom_is_known_while_idle_and_while_charging() {
        // Limit 16 A, fullest phase 10 A: 6 A x 3 x 230 V.
        assert_eq!(
            headroom_w(&cfg(), &state([2.0, 10.0, 3.0], NOW), NOW),
            Some(4140)
        );
        // The battery's own 3 kW is part of the measured current and counts as room.
        let mut charging = state([2.0, 10.0, 3.0], NOW);
        charging.battery.power_w = 3000.0;
        assert_eq!(headroom_w(&cfg(), &charging, NOW), Some(7140));
        assert_eq!(headroom_w(&cfg(), &State::default(), NOW), None);
    }

    #[test]
    fn planning_power_is_cautious_stepped_and_forgets() {
        let mut room = ChargeRoom::default();
        for (n, watts) in [6000, 4000, 5000, 6000, 7000].into_iter().enumerate() {
            room.note(NOW + n as u64 * ROOM_SAMPLE_SECS, Some(watts));
        }
        assert_eq!(room.planning_w(), None, "not enough data yet");
        room.note(NOW + 50, Some(8000));
        // Sorted 4000 5000 6000 6000 7000 8000: index 1 is 5000, less 10 %, stepped.
        assert_eq!(room.planning_w(), Some(4500));
        room.note(NOW + 52, Some(0)); // too soon after the last one
        assert_eq!(room.planning_w(), Some(4500));
        // A busy house for a while: never below the floor.
        for n in 0..40 {
            room.note(NOW + 60 + n * ROOM_SAMPLE_SECS, Some(200));
        }
        assert_eq!(room.planning_w(), Some(ROOM_FLOOR_W));
        // Freed-up fuses are seen within the window, not hours later.
        for n in 0..40 {
            room.note(NOW + 460 + n * ROOM_SAMPLE_SECS, Some(6000));
        }
        assert_eq!(room.planning_w(), Some(5000));
        room.note(NOW + 1000 + 3 * ROOM_WINDOW_SECS, None);
        assert_eq!(room.planning_w(), None, "old readings are dropped");
    }

    #[test]
    fn ramps_to_the_wanted_power_when_there_is_room() {
        assert_eq!(settle([1.0, 1.0, 1.0], 5000, 1).0, 1000);
        // Samples 5 s apart, one step per 10 s: 1 kW at 0 s, 2 kW at 10 s ...
        assert_eq!(settle([1.0, 1.0, 1.0], 5000, 3).0, 2000);
        assert_eq!(settle([1.0, 1.0, 1.0], 5000, 10).0, 5000);
    }

    #[test]
    fn charge_reconnection_starts_a_fresh_ramp() {
        let mut guard = FuseGuard::default();
        let wanted = 7586;
        let policy = crate::config::PolicyConfig {
            fuse_guard: cfg(),
            ..Default::default()
        };
        let mut previous = 0;
        let mut tick = |offset, mos_open| {
            let t = NOW + offset;
            let mut st = state([1.0 + f64::from(previous) / 3.0 / 230.0; 3], t);
            st.battery.power_w = f64::from(previous);
            st.battery.charge_blocked = mos_open;
            let grant = guard.policy_limit(&policy, &st, wanted, t).0;
            let verdict = crate::derate::apply(
                &policy.derate,
                grant,
                50.0,
                20.0,
                25.0,
                3300,
                st.battery.charge_blocked,
                &crate::derate::DerateSource::Policy,
            );
            previous = crate::derate::apply_current_caps(&policy.derate, verdict, &st, t).watts;
            previous
        };
        for step in 0..15 {
            tick(5 * step, false);
        }
        assert_eq!(tick(75, false), wanted);
        assert_eq!(tick(80, true), 0);
        assert_eq!(tick(85, true), 0);
        assert_eq!(tick(90, false), 1000);
        assert_eq!(tick(95, false), 1000);
        assert_eq!(tick(100, false), 2000);
    }

    #[test]
    fn mos_restart_waits_for_a_new_meter_sample() {
        let policy = crate::config::PolicyConfig {
            fuse_guard: cfg(),
            ..Default::default()
        };
        let mut guard = FuseGuard::default();
        let mut st = state([1.0; 3], NOW);
        st.battery.charge_blocked = true;
        guard.policy_limit(&policy, &st, 5000, NOW);
        st.battery.charge_blocked = false;
        assert_eq!(guard.policy_limit(&policy, &st, 5000, NOW + 5).0, 0);
        st.meter.updated_at = NOW + 10;
        assert_eq!(guard.policy_limit(&policy, &st, 5000, NOW + 10).0, 1000);
    }

    #[test]
    fn the_fullest_phase_sets_the_limit() {
        // Limit 16 A; phase 2 has 10 A of house load, so 6 A x 3 x 230 V.
        let (out, amps) = settle([2.0, 10.0, 3.0], 10_000, 20);
        assert!((4100..=4140).contains(&out), "{out}");
        assert!(amps.iter().all(|a| *a <= 16.01), "{amps:?}");
    }

    #[test]
    fn a_new_load_reduces_charging_at_once() {
        let mut guard = FuseGuard::default();
        let mut out = 0;
        for n in 0..10 {
            let mut st = state([f64::from(out) / 690.0; 3], NOW + n * 10);
            st.battery.power_w = f64::from(out);
            out = guard.limit(&cfg(), &st, 8000, NOW + n * 10).0;
        }
        assert_eq!(out, 8000);
        // The very next sample, no waiting for a ramp interval.
        let mut st = state([f64::from(out) / 690.0 + 8.0; 3], NOW + 91);
        st.battery.power_w = f64::from(out);
        let (reduced, status) = guard.limit(&cfg(), &st, 8000, NOW + 91);
        assert!((5510..=5530).contains(&reduced), "{reduced}");
        assert!(status.limiting);
    }

    #[test]
    fn house_load_above_the_limit_stops_charging() {
        assert_eq!(settle([18.0, 1.0, 1.0], 5000, 10).0, 0);
        assert!(overloaded(&cfg(), &state([18.0, 1.0, 1.0], NOW), NOW));
    }

    #[test]
    fn stale_or_missing_meter_data_stops_charging_only() {
        let st = state([1.0; 3], NOW - METER_MAX_AGE_SECS - 1);
        let mut guard = FuseGuard::default();
        assert_eq!(guard.limit(&cfg(), &st, 5000, NOW).0, 0);
        assert_eq!(guard.limit(&cfg(), &st, -3000, NOW).0, -3000);
        assert_eq!(guard.limit(&cfg(), &State::default(), 5000, NOW).0, 0);
    }

    #[test]
    fn an_unchanged_sample_does_not_ramp_further() {
        let mut guard = FuseGuard::default();
        let st = state([1.0; 3], NOW);
        assert_eq!(guard.limit(&cfg(), &st, 5000, NOW).0, 1000);
        assert_eq!(guard.limit(&cfg(), &st, 5000, NOW + 5).0, 1000);
    }

    #[test]
    fn an_exporting_phase_gets_room_for_its_exported_power_only() {
        // Seen on the real meter: 2.24 A of current while exporting 137 W.
        let mut st = state([2.24; 3], NOW);
        st.meter.power_w = [-137; 3];
        let allowed = allowed_charge_w(&cfg(), &st, 0);
        assert_eq!(allowed, ((230.0 * 16.0 + 137.0) * 3.0) as i32);
    }

    #[test]
    fn disabled_guard_changes_nothing() {
        let off = FuseGuardConfig {
            enabled: false,
            ..cfg()
        };
        let mut guard = FuseGuard::default();
        assert_eq!(guard.limit(&off, &State::default(), 9000, NOW).0, 9000);
    }
}
