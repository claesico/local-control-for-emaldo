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
const RAMP_UP_INTERVAL_SECS: u64 = 3;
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
    /// What each meter phase can take, when the inverters get different
    /// shares (set only with a per-phase split).
    phase_caps: Option<[i32; 3]>,
}

impl FuseGuard {
    /// Room per meter phase for the split of the last call; None without a
    /// per-phase split or without charging.
    pub fn phase_caps(&self) -> Option<[i32; 3]> {
        self.phase_caps
    }

    /// `per_phase`: the split last sent per meter phase when the inverters
    /// get different shares; the guard then limits each phase by itself
    /// instead of limiting all by the fullest one.
    #[cfg(test)]
    pub(crate) fn policy_limit(
        &mut self,
        policy: &crate::config::PolicyConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
    ) -> (i32, FuseStatus) {
        self.policy_limit_phases(policy, st, wanted_w, now, None)
    }

    pub(crate) fn policy_limit_phases(
        &mut self,
        policy: &crate::config::PolicyConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
        per_phase: Option<[i32; 3]>,
    ) -> (i32, FuseStatus) {
        let result = self.limit_phases(&policy.fuse_guard, st, wanted_w, now, per_phase);
        if wanted_w > 0 && policy.derate.enabled && st.battery.charge_blocked {
            // The MOS veto follows this guard. Forget the unused grant but
            // keep sample_at so only a new meter sample can restart charging.
            self.cap_w = 0;
            self.granted_w = 0;
            self.raised_at = 0;
            self.phase_caps = None;
        }
        result
    }

    /// Return the setpoint to use instead of `wanted_w` (+ = charge) and what
    /// to show the user. Non-charging setpoints pass through unchanged.
    #[cfg(test)]
    pub fn limit(
        &mut self,
        cfg: &FuseGuardConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
    ) -> (i32, FuseStatus) {
        self.limit_phases(cfg, st, wanted_w, now, None)
    }

    pub fn limit_phases(
        &mut self,
        cfg: &FuseGuardConfig,
        st: &State,
        wanted_w: i32,
        now: u64,
        per_phase: Option<[i32; 3]>,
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
            let allowed = match per_phase {
                Some(prev) => {
                    let caps = allowed_charge_phases(cfg, st, self.granted_w, prev, now);
                    self.phase_caps = Some(caps);
                    caps.iter().sum::<i32>()
                }
                None => {
                    self.phase_caps = None;
                    allowed_charge_w(cfg, st, self.granted_w, now)
                }
            };
            if allowed < self.cap_w {
                // Overload protection: down at once, never gradually. With a
                // per-phase split `allowed` leans on the battery's own
                // (lagging, DC) reading and reads low while charging ramps
                // up; there the cap is lowered only when a phase really is
                // above the limit, else it saws up and down around the limit.
                let overloaded = st.meter.current_a.iter().any(|a| *a > cfg.limit_a());
                if per_phase.is_none() || overloaded {
                    self.cap_w = allowed;
                }
            } else if now.saturating_sub(self.raised_at) >= RAMP_UP_INTERVAL_SECS {
                self.cap_w = allowed.min(self.cap_w.saturating_add(RAMP_UP_W));
                self.raised_at = now;
            }
        }
        let granted = wanted_w.min(self.cap_w);
        if per_phase.is_none() {
            self.phase_caps = None;
        }
        status.limiting = granted < wanted_w;
        self.granted_w = granted;
        (granted, status)
    }
}

/// Charge power the fuses leave room for right now, whether or not the battery
/// is charging. None when the guard is off or there is no usable measurement.
pub fn headroom_w(cfg: &FuseGuardConfig, st: &State, now: u64) -> Option<i32> {
    // i32::MAX: everything the battery draws from the grid is counted as its own.
    (cfg.enabled && meter_usable(st, now)).then(|| allowed_charge_w(cfg, st, i32::MAX, now))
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

/// Amps per phase the car is about to draw but the meter does not show yet.
/// Reserved only while the car has really started (or its target was just
/// raised): a plugged-in but full car, or one not plugged in, draws nothing
/// and must not shrink the battery's headroom. After the ramp window
/// (`hardware.ev_ramp_reserve_secs`) the measured grid current already
/// contains the car.
fn ev_unmet_a(st: &State, phase: usize, now: u64) -> f64 {
    let ev = &st.ev;
    // A session that is waking the inverters will draw the target as soon as
    // the gun is powered: reserve it from the start, not from the first poll.
    let waking = ev.session == "waking";
    let ramping =
        ev.ready && now <= ev.ramp_until && (ev.session == "charging" || ev.session == "starting");
    if !(ev.enabled && (waking || ramping) && ev.target_current_a >= crate::ev::MIN_CURRENT_A) {
        return 0.0;
    }
    let drawn = if ev.current_a[phase] > 0.05 {
        ev.current_a[phase]
    } else if ev.charging_w > 50.0 {
        ev.charging_w / (3.0 * st.meter.voltage_v[phase].max(1.0))
    } else {
        0.0
    };
    (f64::from(ev.target_current_a) - drawn).max(0.0)
}

/// Charge headroom of each phase, W: what the fuse limit leaves above the
/// current the meter shows (the battery's own grid draw is part of it).
fn headroom_per_phase(cfg: &FuseGuardConfig, st: &State, now: u64) -> [f64; PHASES] {
    std::array::from_fn(|i| {
        let volts = st.meter.voltage_v[i];
        let exported_w = f64::from(-st.meter.power_w[i].min(0));
        let reserved_w = volts * ev_unmet_a(st, i, now);
        if exported_w > 0.0 {
            // The measured current also holds reactive current, which
            // charging would not cancel.
            volts * cfg.limit_a() + exported_w - reserved_w
        } else {
            volts * (cfg.limit_a() - st.meter.current_a[i]) - reserved_w
        }
    })
}

/// What the battery draws from the grid right now, W.
fn battery_grid_draw_w(st: &State, granted_w: i32) -> f64 {
    // PV charges the battery on the DC side and does not load the fuses.
    // Taking the smallest estimate of the battery's grid draw errs on the
    // side of less charging.
    (st.battery.power_w - st.pv.power_w).clamp(0.0, f64::from(granted_w))
}

/// Total charge power that keeps every phase within the limit: what the
/// battery already draws from the grid plus the headroom of the fullest phase.
fn allowed_charge_w(cfg: &FuseGuardConfig, st: &State, granted_w: i32, now: u64) -> i32 {
    let from_grid = battery_grid_draw_w(st, granted_w);
    let headroom = headroom_per_phase(cfg, st, now)
        .into_iter()
        .fold(f64::INFINITY, f64::min);
    (from_grid + headroom * PHASES as f64).max(0.0) as i32
}

/// What each phase can take in charge, W, own draw included, when the
/// inverters are given different shares (`prev_phase_w` = the split last
/// sent, per meter phase). A heavy phase then limits only itself.
fn allowed_charge_phases(
    cfg: &FuseGuardConfig,
    st: &State,
    granted_w: i32,
    prev_phase_w: [i32; 3],
    now: u64,
) -> [i32; PHASES] {
    let from_grid = battery_grid_draw_w(st, granted_w);
    let prev_sum: f64 = prev_phase_w.iter().map(|w| f64::from((*w).max(0))).sum();
    let room = headroom_per_phase(cfg, st, now);
    std::array::from_fn(|i| {
        let own = if prev_sum > 0.0 {
            from_grid * f64::from(prev_phase_w[i].max(0)) / prev_sum
        } else {
            from_grid / PHASES as f64
        };
        (own + room[i]).clamp(0.0, f64::from(crate::regs::hs_control::POWER_LIMIT_ABS_MAX)) as i32
    })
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
    fn a_heavy_phase_limits_only_itself_with_a_per_phase_split() {
        // 16 A limit; L3 is nearly full, L1 and L2 are almost idle.
        let st = state([2.0, 2.0, 15.0], NOW);
        let one_for_all = allowed_charge_w(&cfg(), &st, 0, NOW);
        let caps = allowed_charge_phases(&cfg(), &st, 0, [0; 3], NOW);
        assert!(caps[2] < 300 && caps[0] > 3000, "caps {caps:?}");
        assert!(caps.iter().sum::<i32>() > 5 * one_for_all);
        // The guard hands the caps on, and only with a per-phase split.
        let mut guard = FuseGuard::default();
        guard.limit_phases(&cfg(), &st, 5000, NOW, Some([0; 3]));
        assert_eq!(guard.phase_caps(), Some(caps));
        let st = state([2.0, 2.0, 15.0], NOW + 5);
        guard.limit_phases(&cfg(), &st, 5000, NOW + 5, None);
        assert_eq!(guard.phase_caps(), None);
    }

    #[test]
    fn with_a_per_phase_split_the_cap_drops_only_on_a_real_overload() {
        // 16 A limit. The charge runs at 6 kW; a low battery reading makes
        // `allowed` smaller than the cap while no phase is above the limit.
        let mut guard = FuseGuard::default();
        let mut st = state([5.0; 3], NOW);
        st.battery.power_w = 3000.0;
        for n in 0..10 {
            st.meter.updated_at = NOW + n * 5;
            guard.limit_phases(&cfg(), &st, 6000, NOW + n * 5, Some([2000; 3]));
        }
        st.meter.updated_at = NOW + 100;
        let held = guard.limit_phases(&cfg(), &st, 6000, NOW + 100, Some([2000; 3]));
        assert_eq!(held.0, 6000);
        // Some of the reading's room goes away but no phase is over 16 A.
        st.meter.updated_at = NOW + 105;
        st.meter.current_a = [15.0, 15.0, 15.0];
        assert_eq!(
            guard
                .limit_phases(&cfg(), &st, 6000, NOW + 105, Some([2000; 3]))
                .0,
            6000
        );
        // A phase over the limit cuts it at once.
        st.meter.updated_at = NOW + 106;
        st.meter.current_a = [15.0, 15.0, 17.0];
        let cut = guard
            .limit_phases(&cfg(), &st, 6000, NOW + 106, Some([2000; 3]))
            .0;
        assert!(cut < 6000, "cut {cut}");
    }

    #[test]
    fn ramps_to_the_wanted_power_when_there_is_room() {
        assert_eq!(settle([1.0, 1.0, 1.0], 5000, 1).0, 1000);
        // Samples 5 s apart, one step per 3 s: 1 kW at 0 s, 2 kW at 5 s ...
        assert_eq!(settle([1.0, 1.0, 1.0], 5000, 3).0, 3000);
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
        assert_eq!(tick(91, false), 1000);
        assert_eq!(tick(95, false), 2000);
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
    fn the_car_is_reserved_only_while_it_ramps() {
        // Limit 16 A, 2 A of house load per phase.
        let mut st = state([2.0; 3], NOW);
        st.ev.enabled = true;
        st.ev.session = "charging".into();
        st.ev.target_current_a = 10;
        let allowed = |s: &State, now: u64| allowed_charge_w(&cfg(), s, 0, now);

        // Car not reporting active (full / unplugged): nothing reserved.
        st.ev.ready = false;
        st.ev.ramp_until = 0;
        assert_eq!(allowed(&st, NOW), (230.0 * 14.0 * 3.0) as i32);

        // Car just started: its 10 A are held back (14 - 10 = 4 A per phase).
        st.ev.ready = true;
        st.ev.ramp_until = NOW + 45;
        assert_eq!(allowed(&st, NOW), (230.0 * 4.0 * 3.0) as i32);

        // Once it draws, only the unmet part is reserved (the meter now shows it).
        st.ev.current_a = [6.0; 3];
        st.meter.current_a = [8.0; 3];
        assert_eq!(allowed(&st, NOW), (230.0 * 4.0 * 3.0) as i32);

        // Window over: the measured grid current already holds the car.
        assert_eq!(allowed(&st, NOW + 46), (230.0 * 8.0 * 3.0) as i32);

        // A session that is still waking the inverters reserves the target.
        st.ev.ready = false;
        st.ev.session = "waking".into();
        st.ev.current_a = [0.0; 3];
        st.meter.current_a = [2.0; 3];
        assert_eq!(allowed(&st, NOW + 100), (230.0 * 4.0 * 3.0) as i32);
    }

    #[test]
    fn an_exporting_phase_gets_room_for_its_exported_power_only() {
        // Seen on the real meter: 2.24 A of current while exporting 137 W.
        let mut st = state([2.24; 3], NOW);
        st.meter.power_w = [-137; 3];
        let allowed = allowed_charge_w(&cfg(), &st, 0, NOW);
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
