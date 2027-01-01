// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Phase-2 policy engine. Owns the app-level control state (mode, reserve,
// limits, override slots — the state the vendor kept in leveldb) and
// translates it into battery power setpoints, which it sends to the
// control queue. The engine only COMPUTES; every actual bus write goes
// through control.rs and its gates (writes_enabled=false by default).
//
// Setpoint semantics:
//   mode auto      -> no policy writes (hardware left alone)
//   mode idle      -> battery power 0
//   mode charge    -> +charge_limit_w (until override_high SOC)
//   mode discharge -> -discharge_limit_w (until reserve_percent SOC)
//   override slot  -> e2e semantics (PROTOCOL.md §8): 0x80 no override,
//                     0 idle, 1..100 charge-to-N%, 129..255 discharge-to-
//                     (256-N)%; 96 slots x 15 min, local time. Local
//                     extension: 101 = cover the house (grid net toward 0).
//   reserve        -> discharge clamped to 0 at/below reserve_percent
//   absolute min   -> at/below absolute_min_percent the battery is defended
//                     under all circumstances: discharge clamps to 0 and any
//                     non-charging setpoint becomes a hold (+bleed) so the
//                     housekeeping drain stops too (mode auto excepted)
//   grid_limit     -> basic anti-reflux: discharge reduced by export excess
//   watchdog       -> telemetry stale while non-auto: setpoint 0 + alarm

use crate::control::Actuator;
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;
use std::time::Duration;

/// The two config sections the policy loop reads, so both roles can run the
/// same engine: the driver takes them from its TOML store, the bridge role from
/// the `policy` / `control` sections of its `config.json`.
pub trait PolicySource: Send + Sync {
    // Check configuration before the first built-in charger poll.
    fn ev_uses_surplus(&self) -> bool {
        false
    }
    fn policy(&self) -> crate::config::PolicyConfig;
    fn control(&self) -> crate::config::ControlConfig;
    /// The manual "charge now" timer. The bridge role has none.
    fn boost(&self) -> Option<&crate::boost::BoostStore> {
        None
    }
    /// A fresh setpoint request from an external controller (e.g. a grid
    /// balancing / demand-response engine). The engine stays the single bus
    /// writer and still applies fuse, hard-limit and derate gates on top.
    fn external_directive(&self, _now: u64) -> Option<ExternalDirective> {
        None
    }
    /// When an external real-time controller needs sub-5s updates, return
    /// its desired tick period in ms (clamped to 200..=5000). None = 5 s.
    fn fast_tick_ms(&self) -> Option<u64> {
        None
    }
    /// Apply settings steered from outside (MQTT overrides) before the tick
    /// reads its config. Sources without such settings keep the default.
    fn sync_external(&self, _telem: &crate::telemetry::Store) {}
    /// Reserved balancing windows (FCR / mFRR) for the planner to plan
    /// around. Empty by default.
    fn balancing_windows(&self, _now: i64) -> Vec<lce_planner_api::BalancingWindow> {
        Vec::new()
    }
    /// The hard safety limits. The bridge role has none.
    fn hard_limits(&self) -> Option<&crate::hardlimits::LimitStore> {
        None
    }
    /// Clear a one-shot override table whose 24 h deadline has passed.
    /// Returns true when a table was actually cleared. Sources without a
    /// writable override keep the default.
    fn expire_override(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Persist the end of a balancing (full-charge) window. Sources without
    /// a writable optimizer section keep the default.
    fn mark_full_charge(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Directory holding `history.jsonl`, for the learned load forecast.
    /// Sources without a history directory return None (no forecast).
    fn history_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Location and PV strings for external planners. Sources without a
    /// solar section return None.
    fn site(&self) -> Option<lce_planner_api::Site> {
        None
    }
}

/// Stable hash of the planner's balancing windows, so the plan cache
/// refreshes as soon as a balancing task is added, moved or cancelled.
pub fn balancing_fingerprint(windows: &[lce_planner_api::BalancingWindow]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for w in windows {
        w.id.hash(&mut h);
        w.start.hash(&mut h);
        w.end.hash(&mut h);
        w.up_power_w.to_bits().hash(&mut h);
        w.down_power_w.to_bits().hash(&mut h);
        w.fixed_power_w.hash(&mut h);
        w.min_soc_percent.to_bits().hash(&mut h);
        w.max_soc_percent.to_bits().hash(&mut h);
    }
    h.finish()
}

/// What external planners get beyond the policy and telemetry: the history
/// directory (for `history` and their `state_dir`) and the site.
#[derive(Clone, Debug, Default)]
pub struct PlannerContext {
    pub history_dir: Option<std::path::PathBuf>,
    pub site: Option<lce_planner_api::Site>,
    /// Setpoint the current slot already runs on (the previous plan of the
    /// same slot), so a replan inside the slot does not flip it on a near
    /// tie (dp::Inputs::running_w). None for previews.
    pub running_w: Option<i32>,
    /// Reserved balancing windows (from `PolicySource::balancing_windows`).
    pub balancing: Vec<lce_planner_api::BalancingWindow>,
}

/// Site for external planners, from the solar section (None while PV is off).
pub fn site_of(s: &crate::config::SolarConfig) -> Option<lce_planner_api::Site> {
    if !s.enabled {
        return None;
    }
    Some(lce_planner_api::Site {
        latitude: s.latitude,
        longitude: s.longitude,
        pv_strings: s
            .strings
            .iter()
            .filter(|x| x.kwp() > 0.0)
            .map(|x| lce_planner_api::PvString {
                kwp: x.kwp(),
                tilt_deg: x.tilt_deg,
                azimuth_deg: x.azimuth_deg,
            })
            .collect(),
    })
}

/// Recorded history in the contract's shape.
fn planner_history(dir: &std::path::Path) -> Vec<lce_planner_api::Sample> {
    crate::history::learning::replay(dir)
        .into_iter()
        .map(|s| lce_planner_api::Sample {
            t: s.t,
            soc: s.soc,
            bat: s.bat,
            grid: s.grid,
            pv: s.pv,
            load: s.load,
            price: s.price,
        })
        .collect()
}

/// `<history dir>/planners/<id>/`, created on first use. Characters outside
/// [A-Za-z0-9_-] in the id (a sidecar URL) become `_`.
fn planner_state_dir(dir: &std::path::Path, id: &str) -> Option<String> {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let p = dir.join("planners").join(safe);
    std::fs::create_dir_all(&p).ok()?;
    Some(p.to_string_lossy().into_owned())
}

/// A time-limited setpoint request from an external controller (such as the
/// grid-rewards balancing engine). Overrides planner, schedule, boost and
/// sleep while fresh, then hands control back cleanly (writing 0 once in
/// hands-off `auto` mode so a latched setpoint never outlives its owner).
#[derive(Clone, Debug)]
pub struct ExternalDirective {
    pub source: String,
    /// Whole-bank watts (+ = charge, − = discharge).
    pub watts: i32,
    pub reason: String,
    /// Keep the inverters powered (needed for balancing activation/ramping).
    pub inhibit_sleep: bool,
    pub updated_unix: u64,
    /// Use the actuator's real-time write lane (no planner rate limits).
    pub fast: bool,
}

/// Maximum age of an external directive before the policy engine ignores it,
/// even if the producing controller failed to expire it itself.
pub const EXTERNAL_DIRECTIVE_TTL_SECS: u64 = 15;

/// Honest plain-language water summary. Never says the battery is stopped or
/// the inverters are off unless physical switch-off was verified by read-back
/// (or explicitly describes the verified 0 W setpoint state).
pub(crate) fn water_policy_summary(
    alarm: bool,
    writes_enabled: bool,
    switches_off: bool,
    confirmed_zero_w: bool,
    can: &crate::telemetry::CanState,
) -> String {
    if !writes_enabled {
        return if alarm {
            "WATER in the battery cabinet (read-only): control.writes_enabled is false — 0 W and switch-off were NOT sent. Check the cabinet.".into()
        } else {
            "Water protection hold (read-only): control.writes_enabled is false — setpoints and switches were NOT written.".into()
        };
    }
    if switches_off {
        return if alarm {
            "WATER in the battery cabinet: inverters switched off and held off (all switch nodes read back 0). Check the cabinet.".into()
        } else {
            "Water protection hold: inverters verified switched off and kept off until all expected cabinets report dry.".into()
        };
    }
    let zero_txt = if confirmed_zero_w {
        "0 W setpoint written and verified"
    } else {
        "holding/driving 0 W setpoint (not yet confirmed)"
    };
    let detail = if !can.water_status.is_empty() {
        can.water_status.as_str()
    } else if !alarm
        || can
            .water_switch_after
            .is_some_and(|t| t > std::time::Instant::now())
    {
        "inverter switch-off pending (10 s grace or waiting for dry roster)"
    } else {
        "inverter switch-off pending or unavailable on this unit"
    };
    if alarm {
        format!("WATER in the battery cabinet: {zero_txt}; {detail}. Check the cabinet.")
    } else {
        format!("Water protection hold: {zero_txt}; {detail}.")
    }
}

pub struct Engine {
    src: Arc<dyn PolicySource>,
    telem: Arc<TelemStore>,
    act: Arc<dyn Actuator>,
    sleep: Option<Arc<crate::sleep::SleepController>>,
    /// Persistent state for `tick_once_for_test`, mirroring the background
    /// loop's `state` across synchronous test ticks.
    #[cfg(test)]
    test_state: std::sync::Mutex<EngineState>,
}

impl Engine {
    pub fn new(
        src: Arc<dyn PolicySource>,
        telem: Arc<TelemStore>,
        act: Arc<dyn Actuator>,
        sleep: Option<Arc<crate::sleep::SleepController>>,
    ) -> Arc<Engine> {
        let e = Arc::new(Engine {
            src,
            telem,
            act,
            sleep,
            #[cfg(test)]
            test_state: std::sync::Mutex::new(EngineState::new()),
        });
        let e2 = e.clone();
        std::thread::Builder::new()
            .name("policy".into())
            .spawn(move || e2.run())
            .expect("spawn policy thread");
        e
    }

    fn run(&self) {
        let mut state = EngineState::new();
        let mut last_tick = std::time::Instant::now() - Duration::from_secs(10);
        let mut last_meter_at = 0;
        loop {
            let period = self
                .src
                .fast_tick_ms()
                .map(|ms| Duration::from_millis(ms.clamp(200, 5000)))
                .unwrap_or(Duration::from_millis(u64::from(state.period_ms)));
            let elapsed = last_tick.elapsed();
            // A fast loop runs right after each new meter sample instead of
            // up to a period later: the reading it steers on is then fresh.
            let fresh_sample = period <= Duration::from_secs(2)
                && elapsed >= period / 2
                && self.telem.meter_updated_at() != last_meter_at;
            if elapsed >= period || fresh_sample {
                last_tick = std::time::Instant::now();
                last_meter_at = self.telem.meter_updated_at();
                self.tick(&mut state);
            } else {
                std::thread::sleep((period - elapsed).min(Duration::from_millis(50)));
            }
        }
    }

    /// Test constructor without the 5 s background thread.
    #[cfg(test)]
    pub(crate) fn new_detached(
        src: Arc<dyn PolicySource>,
        telem: Arc<TelemStore>,
        act: Arc<dyn Actuator>,
        sleep: Option<Arc<crate::sleep::SleepController>>,
    ) -> Self {
        Self {
            src,
            telem,
            act,
            sleep,
            test_state: std::sync::Mutex::new(EngineState::new()),
        }
    }

    /// Synchronous single-tick hook for cross-module integration tests.
    #[cfg(test)]
    pub(crate) fn tick_once_for_test(&self) {
        let mut state = self.test_state.lock().unwrap();
        self.tick(&mut state);
    }

    /// One policy iteration, separated from the 5 s sleep so tests can drive
    /// it synchronously.
    fn tick(&self, state: &mut EngineState) {
        state.ticks_since_send = state.ticks_since_send.saturating_add(1);
        // Before the config is read, so a changed MQTT value takes part
        // in this tick's setpoint.
        self.src.sync_external(&self.telem);
        let mut cfg = self.src.policy();
        let control = self.src.control();
        let limits = self.src.hard_limits();
        if let Some(limits) = limits {
            limits.current().apply_to_policy(&mut cfg);
        }
        let st = self.telem.current();
        let now = crate::telemetry::now_unix();
        // Water-leak interlock sits ABOVE `policy.enabled`: disabling the
        // planner must never disable water 0 W enforcement or status updates.
        // Also covers pre-alarm wet hold and fail-closed startup water hold.
        if st.can.water_hold() {
            self.water_tick(state, &st, &control);
            return;
        }
        state.water_hold_logged = false;
        state.water_zero_sent_at = None;
        state.water_prev_switches_off = false;
        if !cfg.enabled {
            return;
        }
        if let Some(level) = state.loop_level.step(st.inverters.len()) {
            // The plant changed (an inverter dropped out or came back): the
            // setpoint worked out for the old bank no longer fits.
            state.follower.reset();
            if cfg.follow.enabled {
                let profile = cfg.follow.profile(level);
                self.telem.add_event(
                    "info",
                    "policy",
                    format!(
                        "control loop tuned for {level} answering inverter(s): {} ms tick, gain {}",
                        profile.tick_ms, profile.gain
                    ),
                );
            }
        }
        let profile = cfg.follow.profile(state.loop_level.level);
        state.period_ms = if cfg.follow.enabled {
            profile.tick_ms
        } else {
            5000
        };
        // With the follow loop disabled the previous damped loop runs
        // (`HouseFollower::step` without params) at the fixed 5 s tick.
        state.follower.params = (cfg.follow.enabled).then(|| LoopParams {
            gain: profile.gain,
            settle_secs: i64::from(profile.settle_ms.div_ceil(1000)),
            fast_settle_secs: i64::from(profile.fast_settle_ms.div_ceil(1000)),
            lag_delay_s: f64::from(profile.lag_delay_ms) / 1000.0,
            lag_tau_s: f64::from(profile.lag_tau_ms) / 1000.0,
        });
        state
            .charge_room
            .note(now, crate::fuse::headroom_w(&cfg.fuse_guard, &st, now));
        // A setpoint stays latched in the inverters, so this runs even
        // when the policy is off, asleep or hands-off.
        let latched_w = self.act.status().confirmed_w;
        if limits.is_some_and(|l| l.current().breached(&st, now, latched_w)) {
            self.act
                .apply_safety(0, "hard limit: battery level limit reached");
            state.last_sent = None;
        }

        // One-shot schedule override: past its 24 h deadline every
        // slot has run exactly once — clear the table. schedule_slot
        // already ignores it, so this tick computes correctly either
        // way; the clear just keeps the stored config honest.
        if !cfg.override_slots.is_empty()
            && !cfg.override_repeat
            && cfg.override_until != 0
            && now >= cfg.override_until
            && self.src.expire_override(now)
        {
            self.telem.add_event(
                "info",
                "policy",
                "one-shot schedule override expired after 24 h — cleared",
            );
            // In auto mode an empty table writes nothing, so the last
            // slot's setpoint would keep running — but only when the
            // effective default is idle (0x80). If override_default is an
            // active action (e.g. 101 cover-the-house), the next tick
            // simply drives that instead, so no stop is needed.
            if cfg.mode == "auto" && cfg.override_default == 0x80 {
                self.act
                    .apply(0, "one-shot override expired: stop setpoint");
                state.last_sent = None;
            }
        }

        // Balancing charge bookkeeping: compute_optimized reads the same
        // window; the persisted stamp is written here.
        let (bal_active, bal_mark) = full_charge_window(
            cfg.optimizer.full_charge_interval_days,
            cfg.optimizer.full_charge_last,
            now as i64,
            st.battery.soc_percent,
        );
        if bal_mark && self.src.mark_full_charge(now) {
            self.telem.add_event(
                "info",
                "policy",
                format!(
                    "balancing (full-charge) bookkeeping stamped; next window in {} day(s)",
                    cfg.optimizer.full_charge_interval_days
                ),
            );
            state.plan_cache = None;
        }
        if bal_active && !state.bal_prev {
            self.telem.add_event(
                "info",
                "policy",
                "balancing charge window open: charge cap 100% for up to 24 h",
            );
        }
        state.bal_prev = bal_active;

        // A live meter, UI update or one responsive module must not
        // mask an incomplete active CAN bank. Use the existing stop path.
        // Water in a cabinet counts as an unusable bank.
        if !crate::can_poll::bank_ready(&st.can, now) {
            let water = st.can.water_since != 0;
            if !state.missing_bank && !water {
                self.telem.add_event(
                    "error",
                    "policy",
                    "BAK bank incomplete or stale; holding zero",
                );
            }
            // Keep the Sleep controller's heartbeat alive during CAN loss.
            if let Some(sc) = &self.sleep {
                sc.set_desired(st.sleep.sleeping, "incomplete BAK bank");
            }
            if st.sleep.sleeping {
                self.act.poke();
            }
            if !st.sleep.sleeping
                && self.act.status().writes_enabled
                && (!state.missing_bank
                    || latched_w != Some(0)
                    || !self
                        .act
                        .status()
                        .last_result
                        .ends_with(" -> written+verified"))
            {
                self.act.apply_safety(
                    0,
                    if water {
                        "watchdog: water in the battery cabinet"
                    } else {
                        "watchdog: incomplete BAK bank"
                    },
                );
            }
            state.export_wake.reset();
            state.missing_bank = true;
            state.last_sent = None;
            state.last_split = None;
            state.follower.reset();
            state.plan_cache = None;
            state.fuse_guard = Default::default();
            self.update_policy_state("watchdog", 0);
            if water {
                self.telem.update(|s| {
                    s.policy.reason = "water in the battery cabinet".into();
                    s.policy.summary = "WATER in the battery cabinet: the battery is stopped and \
                                        the inverters are switched off. Check the cabinet."
                        .into();
                });
            }
            return;
        }
        if state.missing_bank {
            self.telem
                .add_event("info", "policy", "BAK bank reporting again");
            state.missing_bank = false;
        }

        // Watchdog: stale telemetry with an active policy is unsafe.
        let stale = now.saturating_sub(st.updated_at) > control.watchdog_secs;
        if stale && (cfg.mode != "auto" || state.boosting) {
            self.telem.add_event(
                "error",
                "policy",
                format!(
                    "watchdog: telemetry stale {}s with mode={} — setpoint 0",
                    now.saturating_sub(st.updated_at),
                    cfg.mode
                ),
            );
            if state.last_sent != Some(0) {
                state.last_sent = Some(0);
                state.ticks_since_send = 0;
                self.act.apply(0, "watchdog: stale telemetry");
            }
            self.update_policy_state("watchdog", 0);
            state.plan_cache = None;
            return;
        }

        // Manual "emergency charge" (its own file; see boost.rs).
        let boost_until = self
            .src
            .boost()
            .and_then(|b| b.active_until(now))
            .filter(|_| cfg.enabled);
        // The charge setpoint stays latched in the inverters, and the
        // normal path may not write (auto mode, sleep, policy off).
        if state.boosting && boost_until.is_none() {
            self.act.apply_safety(0, "manual charge ended");
            state.last_sent = None;
        }
        state.boosting = boost_until.is_some();
        self.telem
            .update(|s| s.policy.boost_until = boost_until.unwrap_or(0));

        // External controller directive (e.g. grid rewards): beats boost,
        // plan, schedule and sleep while fresh. When it ends, zero a latched
        // setpoint once so hands-off `auto` mode never keeps running it.
        let ext = self.src.external_directive(now).filter(|d| {
            d.updated_unix <= now.saturating_add(2)
                && now.saturating_sub(d.updated_unix) <= EXTERNAL_DIRECTIVE_TTL_SECS
        });
        if state.external_active && ext.is_none() {
            self.act
                .apply_safety(0, "external override ended: stop setpoint");
            state.last_sent = None;
        }
        state.external_active = ext.is_some();

        // Bleed measurement. Two sampling windows, both skipped while
        // sleeping (a powered-down inverter loses nothing, and 0-samples
        // would drag the EMA toward zero — that poisoning once left the
        // defence hold at 50 W against a ~200 W bleed):
        //   * setpoint 0: whatever the battery loses is the bleed;
        //   * hold-range setpoints (0 < h <= 600 W, i.e. the defence or
        //     optimizer hold): the setpoint that would zero the battery
        //     is h - power_w, which self-corrects the EMA when the hold
        //     is undersized (low-power conversion losses make the true
        //     zero-crossing higher than the setpoint-0 bleed).
        // Upward corrections weigh more so an undersized hold heals fast.
        // A sample also waits until the battery has settled after a
        // wake-up or a setpoint change (BleedEstimator).
        let sleeping = self.sleep.as_ref().map(|s| s.sleeping()).unwrap_or(false);
        state.bleed.tick(
            now as i64,
            sleeping || st.battery.modules == 0,
            state.last_sent,
            st.battery.power_w,
        );
        let bleed_ema = state.bleed.ema;
        // The DP planner plans on the measured bleed only once it has
        // settled (below); the raw EMA keeps feeding the defence hold and
        // the doze decisions as before.
        let bleed_settled = state.bleed.settled(now as i64);

        let setpoint_w;
        let reason;
        // For the plain-language summary in optimize mode: the current
        // slot's intent and price (the reason string alone doesn't say).
        let mut opt_now: Option<(crate::optimizer::Intent, f64)> = None;
        // Sleep mode: the plan's sleep slots switch the inverters off.
        let mut want_sleep = false;
        // Reason shown while a sleep (planned or doze) replaces the
        // setpoint; the doze overrides it when it fires.
        let mut sleep_why = "planned slot, inverters off".to_string();
        // Sun-up at the site's location, computed in the optimize branch.
        let mut sun_up = false;
        // A non-sleep slot starts within the pre-wake window (the
        // inverters need ~25 s to boot before their slot).
        let mut wake_soon = false;
        // Same window for slots that actually plan non-zero work (used by
        // DaylightGate doze exits, issue #68).
        let mut work_wake_soon = false;
        // A schedule override is a hard constraint and keeps the unit awake.
        let mut override_active = false;
        let mut store_export = false;
        // Whether this tick follows the house, and the within-slot
        // balancing offset in its setpoint.
        let mut balance;
        if cfg.mode == "optimize" {
            // Don't act until we have a real SOC (CAN/battery present);
            // otherwise the optimizer sees 0% and only wants to charge.
            if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
                self.update_policy_state("warming up: no battery data yet", 0);
                state.last_sent = None;
                state.plan_cache = None;
                return;
            }
            let gr_fp = balancing_fingerprint(&self.src.balancing_windows(now as i64));
            let key = PlanKey::new(&cfg, &st, now, gr_fp);
            // What the slot runs on now, when this is a replan inside it.
            let running_w = state
                .plan_cache
                .as_ref()
                .filter(|(k, _)| k.slot == key.slot)
                .map(|(_, p)| p.now_power_w);
            let plan = match &state.plan_cache {
                Some((k, p)) if *k == key => p.clone(),
                _ => {
                    // Learned load profile and PV calibration for the DP
                    // planner, rebuilt only when the plan itself recomputes
                    // (not per tick).
                    let forecast = self
                        .src
                        .history_dir()
                        .map(|d| crate::loadforecast::from_dir_with(&d, &cfg.optimizer.load_temp));
                    if let Some(f) = &forecast {
                        let info = crate::loadforecast::summarize(
                            f,
                            now as i64,
                            planning_load_w(&st),
                            1.0 + cfg.optimizer.load_margin_percent.max(0.0) / 100.0,
                        );
                        self.telem.update(|s| s.policy.load_forecast = info);
                    }
                    let solar_cal = self
                        .src
                        .history_dir()
                        .map(|d| crate::solarcal::learn_dir(&d));
                    let ctx = PlannerContext {
                        history_dir: self.src.history_dir(),
                        site: self.src.site(),
                        running_w,
                        balancing: self.src.balancing_windows(now as i64),
                    };
                    let (_, _, p) = compute_optimized_with_load(
                        &cfg,
                        &st,
                        forecast.as_ref(),
                        solar_cal.as_ref(),
                        &ctx,
                    );
                    state.plan_cache = Some((key, p.clone()));
                    p
                }
            };
            let (w, r, b) = current_action(&plan, &cfg, &st, &mut state.follower);
            balance = b;
            let now_i = now as i64;
            opt_now = plan
                .slots
                .iter()
                .find(|s| s.start <= now_i && s.start + 900 > now_i)
                .map(|s| (s.intent, s.price))
                .or(Some((plan.now_intent, 0.0)));
            // A schedule override is a hard constraint: the active
            // slot's action beats the optimizer's plan.
            override_active = schedule_slot(&cfg, now as i64).is_some();
            let (w, r) = match schedule_slot(&cfg, now as i64)
                .and_then(|s| override_setpoint(&cfg, &st, s))
            {
                Some((ow, or)) => {
                    balance = Balance::default();
                    (ow, or)
                }
                None => (w, r),
            };
            // Sleep: only the plan's sleep slots qualify. An active
            // schedule override keeps the unit awake, as does the
            // pre-wake window before the next non-sleep slot (the
            // inverters need ~25 s to boot and answer Modbus again).
            // The absolute-min floor deliberately does NOT block
            // sleep: a sleeping battery loses nothing at all, which
            // is a better defence than the grid-paid hold — the hold
            // only runs in awake slots.
            let cur = plan
                .slots
                .iter()
                .find(|s| s.start <= now_i && s.start + 900 > now_i);
            if cfg.sleep.daylight == "meter" {
                store_export = cur.is_some_and(|s| can_store_export(&cfg.optimizer, &plan, s));
            }
            if self.sleep.is_some() && cfg.sleep.enabled {
                let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
                let mut prewake = false;
                if let Some(c) = cur {
                    let end = c.start + 900;
                    if end - now_i <= cfg.sleep.prewake_secs as i64 {
                        prewake = plan
                            .slots
                            .iter()
                            .find(|s| s.start >= end)
                            .map(|n| n.intent != crate::optimizer::Intent::Sleep)
                            .unwrap_or(false);
                    }
                }
                want_sleep = cur
                    .map(|c| c.intent == crate::optimizer::Intent::Sleep)
                    .unwrap_or(false)
                    && !override_active
                    && have_battery
                    && !prewake;
            }
            sun_up = self
                .src
                .site()
                .map(|s| crate::solar::sun_position(now as i64, s.latitude, s.longitude).0 < 85.0)
                .unwrap_or(false);
            // The daylight gate needs the same boot lead time before a
            // non-sleep slot as a planned sleep does.
            wake_soon = plan_prewake(&cfg, &plan, now_i);
            work_wake_soon = plan_work_prewake(&cfg, &plan, &st, limits, now_i);
            setpoint_w = w;
            reason = r;
            // Sell or keep: taken from the quarter's first plan and
            // held until the next quarter.
            if st.policy.sell.slot != key.slot * 900 {
                let advice = sell_advice(key.slot * 900, &plan);
                self.telem.update(|s| s.policy.sell = advice);
            }
            self.telem.update(|s| s.policy.plan = plan);
        } else {
            state.plan_cache = None;
            let (w, r, b) = compute_setpoint_balanced(&cfg, &st, now, Some(&mut state.follower));
            balance = b;
            setpoint_w = w;
            reason = r;
        }
        let followed_w = setpoint_w;
        // Absolute-minimum defence, applied to whatever the mode/plan
        // produced. Mode "auto" is hands-off (no writes at all); the
        // watchdog above still wins with setpoint 0.
        state.recharging = cfg.mode != "auto" && recharge_wanted(state.recharging, &cfg, &st);
        let (setpoint_w, reason) = if cfg.mode == "auto" {
            (setpoint_w, reason)
        } else if state.recharging {
            emergency_recharge(&cfg, &st, bleed_ema, setpoint_w, reason)
        } else {
            defend_absolute_min(&cfg, &st, bleed_ema, setpoint_w, reason)
        };
        // Let the battery sink a little below the reserve, then bring it back
        // in the cheapest quarter-hours (or at once) instead of trickling.
        // (Ported from Hannes Westman's fork.)
        let reserve_prices: Vec<(u64, f64)> = st
            .prices
            .next_slots
            .iter()
            .map(|s| (s.start, s.eur_kwh))
            .collect();
        let reserve_charge = if cfg.mode == "auto" {
            None
        } else {
            state.reserve_recharge.step(
                &cfg.reserve_recharge,
                &crate::reserve::Inputs {
                    reserve_percent: cfg.reserve_percent,
                    charge_limit_w: cfg.charge_limit(),
                    soc_percent: st.battery.soc_percent,
                    capacity_wh: st.battery.capacity_wh,
                    prices: &reserve_prices,
                    now,
                },
            )
        };
        let reserving = reserve_charge.is_some();
        let (setpoint_w, reason) = match reserve_charge {
            // A larger charge that the plan already asks for is kept.
            Some(d) if setpoint_w < d.power_w => (d.power_w, d.reason),
            _ => (setpoint_w, reason),
        };
        // An external directive (balancing) beats boost; a manual charge
        // beats everything the mode, plan or schedule say.
        let (mut setpoint_w, mut reason) = if let Some(d) = &ext {
            (d.watts, format!("{}: {}", d.source, d.reason))
        } else if state.boosting {
            crate::boost::setpoint(&cfg, &st, &reason)
        } else {
            (setpoint_w, reason)
        };
        // Both kinds of forced charge and an external directive need the
        // inverters, so they beat sleep.
        let mut want_sleep =
            want_sleep && !state.recharging && !state.boosting && !reserving && ext.is_none();
        // Daylight gate: the single PV-vs-overhead thermostat for the
        // inverter switches. Run beats a planned sleep onto harvestable
        // PV (the measured surplus is stored); Doze switches an idle unit
        // off when PV sits under the inverters' own overhead; Abstain
        // leaves the decision to the plan.
        // Idleness for doze must reflect what will actually be written,
        // not a planner charge that hard limits / fuse headroom / derate
        // reduce to 0 W (a charge held at 0 W at the SOC ceiling used to
        // block doze for 20+ min while paying standby bleed, issue #68).
        // Pure previews only: the mutating fuse_guard ramp still runs once
        // on the real setpoint below.
        let idle_now = doze_idle_watts(&cfg, &st, limits, setpoint_w, now) == 0
            && !state.recharging
            && !state.boosting
            && !reserving
            && !override_active
            && ext.is_none()
            && cfg.mode == "optimize";
        let meter_mode = cfg.sleep.daylight == "meter";
        let charge = state.export_wake.step(
            &cfg,
            &st,
            now,
            sleeping,
            latched_w,
            meter_mode
                && store_export
                && idle_now
                && sun_up
                && !wake_soon
                && !self.src.ev_uses_surplus(),
        );
        let gate = state.pv_gate.decide(
            &cfg.sleep,
            &GateCtx {
                // No MPPT probes for AC-only sites. Keep ordinary idle doze.
                sun_up: sun_up && !meter_mode,
                planned_sleep: want_sleep,
                // Doze exits pre-wake for slots with non-zero admitted
                // work, not merely non-Sleep zero-watt Idle slots (#68).
                wake_soon: work_wake_soon,
                idle: idle_now && !(meter_mode && state.export_wake.since.is_some()),
            },
            st.pv.power_w,
            now,
        );
        match charge.map_or(gate, |_| Gate::Run("meter: sustained grid export".into())) {
            Gate::Run(why) => {
                balance = Balance::default();
                want_sleep = false;
                setpoint_w = charge.unwrap_or_else(|| wake_setpoint(&cfg, &st));
                reason = why;
            }
            Gate::Doze(why) => {
                want_sleep = ext.is_none();
                sleep_why = why;
            }
            Gate::Abstain => {}
        }
        // Return through the normal zero-write path before sleeping again.
        if meter_mode
            && want_sleep
            && !sleeping
            && control.writes_enabled
            && (state.last_sent.is_some_and(|w| w > 0) || latched_w != Some(0))
        {
            want_sleep = false;
            setpoint_w = 0;
            reason = "meter: awaiting zero before sleep".into();
        }
        // Sleeping replaces whatever the defence produced: a sleeping
        // battery loses nothing, so it needs no grid-paid hold — sleep
        // IS the absolute-min defence while it lasts.
        let (setpoint_w, reason) = if want_sleep {
            (0, format!("sleep: {sleep_why}"))
        } else {
            (setpoint_w, reason)
        };
        // Last word on the setpoint: the main fuses. Only ever lowers
        // charging; non-charging setpoints pass through unchanged.
        let wanted_w = setpoint_w;
        // With a per-phase split the guard limits each phase by itself.
        // Not while an external directive needs symmetric delivery, and not
        // with a silent inverter (the equal split over the answering ones),
        // and not while the battery exports beyond the house (pure sell:
        // the demand model would chase its own lagging writes).
        let split_on = cfg.phase_balance.enabled
            && ext.is_none()
            && !(1..3).contains(&st.inverters.len())
            && !export_stands_down_split(wanted_w, st.grid.net_w);
        let (setpoint_w, mut fuse) = state.fuse_guard.policy_limit_phases(
            &cfg,
            &st,
            wanted_w,
            now,
            split_on.then(|| state.phases.phase_w()),
        );
        state.phases.set_caps(state.fuse_guard.phase_caps());
        fuse.planning_charge_w = state.charge_room.planning_w();
        let reason = if setpoint_w < wanted_w {
            format!("fuse guard: {wanted_w} W held to {setpoint_w} W; {reason}")
        } else {
            reason
        };
        // Hard limits, after everything that can ask for power.
        let (setpoint_w, reason) = match limits {
            Some(limits) => {
                let soc = crate::hardlimits::usable_soc(&st, now);
                match limits.gate(setpoint_w, soc) {
                    (w, Some(why)) => (
                        w,
                        format!("hard limit ({why}): {setpoint_w} W held to {w} W; {reason}"),
                    ),
                    (w, None) => (w, reason),
                }
            }
            None => (setpoint_w, reason),
        };
        if let Some(sc) = &self.sleep {
            if let Some(d) = &ext {
                if d.inhibit_sleep {
                    sc.inhibit(&format!("{}: {}", d.source, d.reason));
                }
            }
            sc.set_desired(want_sleep, &reason);
        }
        let cs = self.act.status();
        let summary = plain_summary(&cfg, &st, setpoint_w, &reason, opt_now);
        // Anything that replaced the followed setpoint (forced charge,
        // external directive, sleep, fuse or hard limit) ends the zero aim
        // for this tick.
        if state.recharging
            || state.boosting
            || reserving
            || want_sleep
            || ext.is_some()
            || setpoint_w != followed_w
        {
            balance = Balance::default();
        }
        self.telem.update(|s| {
            s.policy.zero_aim = balance.aim;
            s.policy.slot_balance_w = balance.offset_w;
            s.policy.mode = cfg.mode.clone();
            s.policy.planner = cfg.optimizer.planner.clone();
            s.policy.setpoint_w = setpoint_w;
            s.policy.reason = reason.clone();
            s.policy.summary = summary;
            s.policy.self_consumption_w = bleed_ema;
            s.policy.bleed_settled = bleed_settled;
            s.policy.fuse = fuse;
            s.control.writes_enabled = cs.writes_enabled;
            s.control.write_count = cs.write_count;
            s.control.last_result = cs.last_result.clone();
            s.control.last_plain = cs.last_plain.clone();
            s.control.snapshot_taken = cs.snapshot_taken;
        });
        if !state.boosting
            && ext.is_none()
            && cfg.mode == "auto"
            && cfg.override_slots.is_empty()
            && cfg.override_default == 0x80
        {
            state.last_sent = None; // hands off; next non-auto tick writes fresh
            return;
        }
        if want_sleep {
            // No setpoint writes against powered-down inverters; the
            // cleared last_sent makes the first awake tick re-send.
            // Sleep is a decision too: beat the dead-man, or it zeroes
            // the setpoint latched before the sleep against inverters
            // that are off (a failing write every 2 s, all night).
            self.act.poke();
            state.last_sent = None;
            return;
        }
        let reg = setpoint_w;
        // What the fuse guard or a hard limit cut below the followed value
        // must not be integrated against: continue from the cut value.
        if reg != followed_w {
            state.follower.clamp_to(reg);
        }
        let reg_before_derate = reg;
        // Protection derating: temperature/cell-voltage/SOC limits are
        // applied to every setpoint that would actually be written.
        // Sleep and auto write nothing and skip this block.
        let verdict = policy_derate(&cfg, &st, reg, now);
        let applied = verdict.watts;
        self.telem.update(|s| {
            s.derate.enabled = cfg.derate.enabled;
            s.derate.level = verdict.level_percent();
            s.derate.charge_percent =
                (verdict.charge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
            s.derate.discharge_percent =
                (verdict.discharge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
            s.derate.charge_blocked = verdict.charge_blocked;
            s.derate.discharge_blocked = verdict.discharge_blocked;
            s.derate.requested_w = reg;
            s.derate.applied_w = applied;
            s.derate.limit = verdict.summary();
        });
        if verdict.clamped {
            self.telem.add_event(
                "warn",
                "derate",
                format!(
                    "setpoint derated {} -> {} W: {}",
                    reg,
                    applied,
                    verdict.summary()
                ),
            );
        }
        let reg = applied;
        // A derate factor is a gain on the setpoint: the loop's grid error
        // makes up for it. Feeding the scaled value back shrank the setpoint
        // by the factor again on every tick (seen live in Joel Agrell's
        // fork: a 2 % low-cell derate sawtoothed the discharge, +20 W per
        // tick and a -50 W jump every 3 s). Only blocks and absolute caps
        // are fed back.
        if derate_feeds_back(reg_before_derate, &verdict) {
            state.follower.clamp_to(reg);
        }
        // The decision itself is the liveness signal: a steady setpoint
        // sends no writes, but the caller is alive and the dead-man
        // must not zero it (keepalive_secs can exceed deadman_secs).
        self.act.poke();
        // Send on change; refresh every keepalive_secs as a keepalive;
        // and retry every ~10 s while writes are enabled but the last
        // attempt has not been verified (rate-limited, bus reconnect,
        // or externally changed hardware).
        let fast_ext = ext.as_ref().is_some_and(|d| d.fast);
        // A same-direction value within WRITE_DEADBAND_W of the confirmed
        // setpoint is intentionally held (see small_refinement below), not
        // an unverified write — otherwise `retry` would re-send it anyway.
        let verified = cs
            .confirmed_w
            .is_some_and(|c| c == reg || (!fast_ext && within_write_deadband(c, reg)));
        let retry_ticks = (5000 / state.period_ms.max(1)).max(2);
        let retry = control.writes_enabled && !verified && state.ticks_since_send >= retry_ticks;
        let keepalive_ticks =
            (control.keepalive_secs * 1000 / u64::from(state.period_ms.max(1))).max(1) as u32;
        // How the total is shared over the phases; None = equal thirds.
        // The map is configured in hardware.inverter_ports order; re-key
        // it onto the bus's attach order first — a port re-attached by
        // the re-probe lands last, and an unre-keyed map would drive the
        // phases apart until a restart.
        let mut split_cfg = cfg.phase_balance;
        // Balancing services require symmetric 3-phase delivery; house-load
        // phase balancing must not skew an external balancing setpoint. A
        // silent inverter has no phase of its own to steer: equal split
        // over the answering ones.
        if !split_on {
            split_cfg.enabled = false;
        }
        split_cfg.inverter_phases = self
            .act
            .resolve_phase_map(&cfg.phase_balance.inverter_phases);
        let split = state.phases.step(&split_cfg, &st.meter, reg, now);
        let split_moved = match (split, state.last_split) {
            (Some(a), Some(b)) => (0..3).any(|i| (a[i] - b[i]).abs() >= SPLIT_STEP_W),
            (None, None) => false,
            _ => true,
        };
        self.telem.update(|s| {
            s.policy.phase_setpoints_w = match split {
                Some(o) => o.iter().map(|o| reg / 3 + o).collect(),
                None => Vec::new(),
            };
        });
        // Hold tiny (< 10 W) same-direction refinements on non-fast loops:
        // pack-current-share derating follows the BMS's ~5 s quantized pack
        // currents and otherwise wobbles the setpoint by a few watts every
        // update, exhausting the planner write budget. Zero crossings, real
        // steps (≥ 10 W), fast FCR, retries and keepalives still write at once.
        let small_refinement = !fast_ext
            && state
                .last_sent
                .is_some_and(|last| within_write_deadband(last, reg));
        if (state.last_sent != Some(reg) && !small_refinement)
            || state.ticks_since_send >= keepalive_ticks
            || retry
            || split_moved
        {
            state.last_sent = Some(reg);
            state.last_split = split;
            state.ticks_since_send = 0;
            match split {
                Some(offsets) => {
                    self.act.apply_split(reg, offsets, &reason);
                    // Only a changed share needs time to show at the
                    // meter: a new total moves all phases alike, which
                    // the balancer does not look at.
                    if split_moved {
                        state.phases.wrote(now);
                    }
                }
                None if ext.as_ref().is_some_and(|d| d.fast) => self.act.apply_fast(reg, &reason),
                None => self.act.apply(reg, &reason),
            }
        }
    }

    /// Water-leak safety interlock tick (runs on alarm, pre-alarm wet hold and
    /// fail-closed startup water hold, even when `policy.enabled == false`).
    ///
    ///   * Never calls `act.poke()` (Controller::poke also refuses during water),
    ///     so a failed/rejected 0 W write can never keep the setpoint dead-man quiet.
    ///   * While physical switch-off is NOT verified (`can.water_switches_off`
    ///     false, which requires every `inverter_*` node to read back `0`), keeps
    ///     enforcing family-correct verified 0 W via `apply_safety(0)` regardless
    ///     of `sleep.sleeping`. Once switches ARE verified physically off, stops
    ///     spamming Modbus writes to powered-down inverters, but immediately
    ///     resumes 0 W enforcement if any switch stops reading `0`.
    ///   * Honours `writes_enabled`: read-only mode writes nothing and reports
    ///     that nothing was written (never claims battery stopped or switches off).
    fn water_tick(
        &self,
        state: &mut EngineState,
        st: &crate::telemetry::State,
        control: &crate::config::ControlConfig,
    ) {
        let alarm = st.can.water_since != 0;
        let act = self.act.status();
        let writes = control.writes_enabled && act.writes_enabled;
        let switches_off = st.can.water_switches_off;

        state.last_sent = None;
        state.ticks_since_send = 0;
        state.last_split = None;
        state.follower.reset();
        state.plan_cache = None;
        state.export_wake.reset();
        state.fuse_guard = Default::default();
        state.missing_bank = false;

        if let Some(sc) = &self.sleep {
            sc.set_desired(
                true,
                if alarm {
                    "water in the battery cabinet"
                } else {
                    "water protection hold"
                },
            );
        }

        if writes && !switches_off {
            const ZERO_RETRY_SECS: u64 = 2;
            const ZERO_REASSERT_SECS: u64 = 5;
            let now_mono = std::time::Instant::now();
            let confirmed_zero = act.confirmed_w == Some(0);
            let came_back_on = state.water_prev_switches_off && !switches_off;
            let due = match state.water_zero_sent_at {
                None => true,
                Some(last) if act.pending_power == 0 => {
                    let age = now_mono.saturating_duration_since(last).as_secs();
                    if !confirmed_zero {
                        age >= ZERO_RETRY_SECS
                    } else {
                        age >= ZERO_REASSERT_SECS
                    }
                }
                Some(_) => false,
            };
            let first = state.water_zero_sent_at.is_none();
            if first || (act.pending_power == 0 && (came_back_on || due)) {
                self.act.apply_safety(
                    0,
                    if alarm {
                        "watchdog: water in the battery cabinet"
                    } else {
                        "watchdog: cabinet water protection hold"
                    },
                );
                state.water_zero_sent_at = Some(now_mono);
            }
        }
        state.water_prev_switches_off = switches_off;

        let reason = if alarm {
            "water in the battery cabinet"
        } else {
            "cabinet water protection hold"
        };
        let summary = water_policy_summary(
            alarm,
            writes,
            switches_off,
            act.confirmed_w == Some(0),
            &st.can,
        );
        if !state.water_hold_logged {
            state.water_hold_logged = true;
            self.telem.add_event(
                if alarm { "error" } else { "warn" },
                "policy",
                summary.clone(),
            );
        }
        self.telem.update_no_ts(|s| {
            s.policy.mode = "watchdog".into();
            s.policy.setpoint_w = 0;
            s.policy.reason = reason.into();
            s.policy.summary = summary;
            s.policy.boost_until = 0;
            s.control.writes_enabled = act.writes_enabled;
        });
    }

    fn update_policy_state(&self, mode: &str, setpoint: i32) {
        self.telem.update(|s| {
            s.policy.mode = mode.into();
            s.policy.setpoint_w = setpoint;
        });
    }
}

/// Mutable per-run state of [`Engine::tick`], kept out of `Engine` so tests
/// can drive ticks synchronously with a fresh state.
struct EngineState {
    last_sent: Option<i32>,
    ticks_since_send: u32,
    /// Measured housekeeping bleed (W the battery loses at setpoint 0),
    /// EMA over ~20 ticks. Fed to the optimizer for hold decisions.
    bleed: BleedEstimator,
    /// Damped house-following for the slots that aim the grid at zero.
    follower: HouseFollower,
    /// Fork: which inverter count the house-following loop is tuned for.
    loop_level: LoopLevel,
    /// Current policy tick, ms (set by `loop_level`'s profile).
    period_ms: u32,
    /// Main fuse guard: last word on any positive setpoint (fuse.rs;
    /// ported from Hannes Westman's fork).
    fuse_guard: crate::fuse::FuseGuard,
    /// Recent fuse headroom the planner counts on (fuse.rs).
    charge_room: crate::fuse::ChargeRoom,
    /// Replan cache: the plan is recomputed only when its inputs move
    /// (slot boundary, new prices/forecast, SOC drift, config change),
    /// not on every 5 s tick — the per-tick recompute used to rewrite a
    /// slightly different setpoint every 30 s.
    plan_cache: Option<(PlanKey, crate::optimizer::Plan)>,
    missing_bank: bool,
    /// Last tick's balancing-window state, for the open/close events.
    bal_prev: bool,
    /// Daylight gate: the single PV-vs-overhead thermostat for the
    /// inverter switches (wakes a planned sleep onto strong PV, dozes an
    /// idle unit when PV sinks under the inverters' own overhead).
    pv_gate: DaylightGate,
    export_wake: ExportWake,
    /// Latched so a recharge runs to its target instead of stopping as
    /// soon as the SoC is back above the minimum.
    recharging: bool,
    /// Latched so the end of a manual charge writes a final 0 even when
    /// the normal path would not write at all (auto mode, policy off).
    boosting: bool,
    /// Whether the previous tick ran an external directive (used to stop a
    /// latched setpoint once the external owner releases control).
    external_active: bool,
    /// (Ported from Hannes Westman's fork.) Hysteresis around the reserve:
    /// let the pack sink a little, then bring it back at higher power.
    reserve_recharge: crate::reserve::ReserveRecharge,
    /// Per-phase split of the setpoint (phasebal.rs) and the split last
    /// written.
    phases: crate::phasebal::PhaseBalancer,
    last_split: Option<[i32; 3]>,
    /// Water interlock bookkeeping (monotonic last 0 W attempt and edge flags).
    water_zero_sent_at: Option<std::time::Instant>,
    water_prev_switches_off: bool,
    water_hold_logged: bool,
}

impl EngineState {
    fn new() -> Self {
        Self {
            last_sent: None,
            ticks_since_send: u32::MAX,
            bleed: BleedEstimator::default(),
            follower: HouseFollower::default(),
            fuse_guard: crate::fuse::FuseGuard::default(),
            charge_room: crate::fuse::ChargeRoom::default(),
            plan_cache: None,
            missing_bank: false,
            bal_prev: false,
            pv_gate: DaylightGate::default(),
            export_wake: ExportWake::default(),
            recharging: false,
            boosting: false,
            external_active: false,
            reserve_recharge: crate::reserve::ReserveRecharge::default(),
            phases: crate::phasebal::PhaseBalancer::default(),
            last_split: None,
            loop_level: LoopLevel::default(),
            period_ms: 5000,
            water_zero_sent_at: None,
            water_prev_switches_off: false,
            water_hold_logged: false,
        }
    }
}

/// Picks the inverter count the control loop is tuned for. A smaller bank is
/// taken at once; a larger one only after three ticks in a row, so a read
/// that drops an inverter for one cycle does not flip the loop speed.
#[derive(Default)]
struct LoopLevel {
    level: usize,
    streak: u32,
}

impl LoopLevel {
    const UP_AFTER_TICKS: u32 = 3;

    /// Returns the new level when it changed.
    fn step(&mut self, answering: usize) -> Option<usize> {
        let seen = answering.clamp(1, 3);
        let before = self.level;
        if self.level == 0 || seen <= self.level {
            self.level = seen;
            self.streak = 0;
        } else {
            self.streak += 1;
            if self.streak >= Self::UP_AFTER_TICKS {
                self.level = seen;
                self.streak = 0;
            }
        }
        (self.level != before).then_some(self.level)
    }
}

/// Cache key for the optimizer plan: replan only when an input that can
/// change the plan has moved. SOC is bucketed to 2 % so normal drift inside
/// a slot does not churn the setpoint; the per-tick reserve clamp in
/// `current_action` still protects the floor between replans.
/// Seconds the battery power is left out of the bleed estimate after the
/// inverters wake up: their own start-up draw reads as a 150-300 W loss for
/// the first ~10 s of telemetry (seen live), which is not the standing bleed.
const BLEED_SETTLE_WAKE_SECS: i64 = 60;
/// Seconds left out after the setpoint changes: the battery is still ramping
/// to the new setpoint, so its power is not the loss at that setpoint.
const BLEED_SETTLE_SETPOINT_SECS: i64 = 30;
/// Seconds from the first accepted sample before the estimate counts as
/// settled: only then does the DP planner plan on the measured bleed, and
/// until then `sleep.doze_pv_w` stays its awake-slot hurdle — one early
/// sample must not flip the micro-discharge economics. About a
/// quarter-hour of samples.
const BLEED_SETTLE_MIN_AGE_SECS: i64 = 900;

/// Measured housekeeping bleed: an EMA of what the battery loses while the
/// inverters are awake at setpoint 0 or at a small hold. Upward corrections
/// weigh more so an undersized hold heals fast. The estimate is `settled()`
/// once its first sample has aged past `BLEED_SETTLE_MIN_AGE_SECS`; the DP
/// planner is only fed the measured value then.
#[derive(Default)]
struct BleedEstimator {
    ema: f64,
    /// Unix time the current estimate's first sample was taken (`None`
    /// until one exists): the age of the estimate, not of the latest one.
    since: Option<i64>,
    /// No sample is taken before this time (settling).
    settle_until: i64,
    /// Last tick's state, to see a wake-up or a setpoint change. `None` on
    /// the first tick, which counts as a wake-up.
    prev: Option<(bool, Option<i32>)>,
}

impl BleedEstimator {
    /// One policy tick. `off` = no usable battery reading (inverters asleep
    /// or no modules): a powered-down inverter loses nothing, and 0-samples
    /// would drag the EMA toward zero.
    fn tick(&mut self, now: i64, off: bool, last_sent: Option<i32>, battery_w: f64) {
        let prev = self.prev.replace((off, last_sent));
        let woke = !off && prev.is_none_or(|(was_off, _)| was_off);
        if woke {
            self.settle_until = self.settle_until.max(now + BLEED_SETTLE_WAKE_SECS);
        }
        // A hold follows the EMA by a few watts per sample; only a real
        // step counts.
        let stepped = |a: Option<i32>, b: Option<i32>| match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() > 100,
            (None, None) => false,
            _ => true,
        };
        if prev.is_some_and(|(_, sent)| stepped(sent, last_sent)) {
            self.settle_until = self.settle_until.max(now + BLEED_SETTLE_SETPOINT_SECS);
        }
        if off || now < self.settle_until {
            return;
        }
        // setpoint 0: whatever the battery loses is the bleed; a hold
        // (0 < h <= 600 W): the setpoint that would zero the battery.
        let sample = match last_sent {
            Some(0) => -battery_w,
            Some(h) if h > 0 && h <= 600 => h as f64 - battery_w,
            _ => return,
        };
        if (0.0..1500.0).contains(&sample) {
            if self.since.is_none() {
                self.since = Some(now);
            }
            self.ema = if self.ema <= 0.0 {
                sample
            } else if sample > self.ema {
                self.ema * 0.7 + sample * 0.3
            } else {
                self.ema * 0.95 + sample * 0.05
            };
        }
    }

    /// True when the estimate is measured and has aged past
    /// `BLEED_SETTLE_MIN_AGE_SECS` since its first sample: the DP planner
    /// may plan on it instead of `sleep.doze_pv_w` (see `PlanKey`). Before
    /// that, a single early sample must not replace the configured hurdle.
    fn settled(&self, now: i64) -> bool {
        self.since
            .is_some_and(|t0| now - t0 >= BLEED_SETTLE_MIN_AGE_SECS)
    }
}

#[derive(Clone, Copy, PartialEq)]
struct PlanKey {
    slot: i64,
    prices_at: u64,
    solar_at: u64,
    soc_bucket: i32,
    charge_limit_w: i32,
    discharge_limit_w: i32,
    reserve_milli: i32,
    sleep_min: u32,
    /// The DP plans on the measured bleed only once it has settled (a
    /// fixed override always counts): replan when that flips, so the plan
    /// does not keep the `idle_cost_w` hurdle past the settle moment.
    bleed_settled: bool,
    balancing: bool,
    /// Fingerprint of reserved grid-balancing windows (task set / powers).
    gr_fingerprint: u64,
    /// Outdoor-temperature term of the load forecast: its settings and the
    /// age of the temperature forecast.
    load_temp: (bool, i64, i64, u64),
    history_revision: u64,
    ac_topology: u64,
}

impl PlanKey {
    fn new(
        cfg: &crate::config::PolicyConfig,
        st: &crate::telemetry::State,
        now: u64,
        gr_fingerprint: u64,
    ) -> PlanKey {
        PlanKey {
            history_revision: crate::history::learning_revision(),
            ac_topology: crate::acsolar::revision(),
            gr_fingerprint,
            slot: now as i64 / 900,
            prices_at: st.prices.updated_at,
            solar_at: st.solar.updated_at,
            soc_bucket: (st.battery.soc_percent / 2.0) as i32,
            // Replan when the room under the fuses changes, too.
            charge_limit_w: planning_charge_limit_w(cfg, st),
            discharge_limit_w: cfg.discharge_limit_w,
            reserve_milli: (cfg.reserve_percent * 1000.0) as i32,
            sleep_min: if cfg.sleep.enabled {
                cfg.sleep.min_slots
            } else {
                0
            },
            bleed_settled: cfg.optimizer.self_consumption_w > 0.0 || st.policy.bleed_settled,
            balancing: full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            )
            .0,
            load_temp: {
                let t = &cfg.optimizer.load_temp;
                (
                    t.enabled,
                    (t.w_per_degree * 10.0) as i64,
                    (t.below_c * 10.0) as i64,
                    if t.enabled {
                        crate::outtemp::updated_at()
                    } else {
                        0
                    },
                )
            },
        }
    }
}

/// The SOC floor no discharge may cross: the user reserve, but never
/// below the absolute minimum.
fn discharge_floor(p: &crate::config::PolicyConfig) -> f64 {
    p.reserve_percent.max(p.absolute_min_percent)
}

/// Local quarter-hour index (0..95) of a unix timestamp. The schedule
/// table is local time and repeats daily.
fn local_quarter_index(t: i64) -> usize {
    unsafe {
        let tt = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tt, &mut tm);
        ((tm.tm_hour * 60 + tm.tm_min) / 15) as usize
    }
}

/// Balancing-charge window (the vendor's `full_charge_interval`): every
/// `interval_days` a 24 h window opens in which the optimizer's charge cap
/// rises to 100%, so the BMS can balance near the top of the pack — under a
/// permanent 95% cap balancing would never run. The raw SOC stalling just
/// below 100% (charge taper) ends the window early via the soc target.
/// Returns (active, mark): `mark` asks the caller to persist `last = now` —
/// on the first-ever tick (start counting), when the target is reached, or
/// when the window has run its 24 h.
fn full_charge_window(interval_days: u32, last: i64, now: i64, soc: f64) -> (bool, bool) {
    if interval_days == 0 {
        return (false, false);
    }
    if last == 0 {
        return (false, true);
    }
    let start = last + interval_days as i64 * 86_400;
    if now < start {
        return (false, false);
    }
    if now >= start + 86_400 || soc >= 99.0 {
        return (false, true);
    }
    (true, false)
}

/// The schedule override active at `t`, if any (0x80 = no override;
/// empty table = no schedule). A one-shot table (`!override_repeat`)
/// only applies before its `override_until` deadline.
fn schedule_slot(p: &crate::config::PolicyConfig, t: i64) -> Option<u8> {
    if p.override_slots.is_empty() {
        return None;
    }
    if !p.override_repeat && p.override_until != 0 && t >= p.override_until as i64 {
        return None;
    }
    let v = *p.override_slots.get(local_quarter_index(t))?;
    if v == 0x80 {
        None
    } else {
        Some(v)
    }
}

/// Setpoint for an override slot (e2e semantics, PROTOCOL.md §8):
/// 0 = idle, 1..=100 = charge to N%, 129..=255 = discharge to (256-N)%.
/// None for the invalid 101..=127 range (the caller keeps its own
/// action). The discharge side honours the same floor as every other
/// discharge; the absolute-min defence wraps the result afterwards.
fn override_setpoint(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    slot: u8,
) -> Option<(i32, String)> {
    let soc = st.battery.soc_percent;
    match slot {
        0x00 => Some((0, "schedule override: idle".into())),
        1..=100 => {
            let n = slot as f64;
            if soc < n {
                Some((
                    p.charge_limit(),
                    format!("schedule override: charge to {n:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((
                    0,
                    format!("schedule override: charge target {n:.0}% reached (soc {soc:.0}%)"),
                ))
            }
        }
        101..=127 => None,
        _ => {
            let target = (256 - slot as u32) as f64;
            if soc > target && soc > discharge_floor(p) {
                Some((
                    -p.discharge_limit(),
                    format!("schedule override: discharge to {target:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((
                    0,
                    format!("schedule override: discharge target {target:.0}% (soc {soc:.0}%)"),
                ))
            }
        }
    }
}

/// Absolute-minimum defence: at/below `absolute_min_percent` the battery
/// must not lose another watt, whatever the mode or plan produced. The
/// bleed is not register-controllable, so the only way to stop the drain
/// is a hold setpoint that buys it from the grid — any non-charging
/// setpoint is therefore raised to +bleed (measured EMA, config override,
/// or a conservative 200 W while unmeasured). Called for every mode
/// except "auto" (hands off); the watchdog wins before this is reached.
fn defend_absolute_min(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let floor = p.absolute_min_percent;
    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
    if floor <= 0.0 || !have_battery || st.battery.soc_percent > floor || w > 0 {
        return (w, reason);
    }
    let hold = hold_power_w(p, bleed_ema);
    (
        hold,
        format!(
            "absolute-min defence: soc={:.1}% <= {floor:.0}%, hold +{hold}W (was: {reason})",
            st.battery.soc_percent
        ),
    )
}

/// Charge power that only offsets the housekeeping bleed.
fn hold_power_w(p: &crate::config::PolicyConfig, bleed_ema: f64) -> i32 {
    let bleed = if p.optimizer.self_consumption_w > 0.0 {
        p.optimizer.self_consumption_w
    } else {
        bleed_ema
    };
    (if bleed > 0.0 {
        bleed.ceil() as i32
    } else {
        200
    })
    .max(50)
}

/// SoC an emergency recharge runs up to.
fn recharge_target_percent(p: &crate::config::PolicyConfig) -> f64 {
    (p.absolute_min_percent + p.emergency_charge_margin_percent.max(0.0))
        .min(p.optimizer.max_soc_percent)
}

/// Whether the opt-in emergency recharge runs on this tick: it starts at or
/// below the absolute minimum and, once `active`, lasts until the target.
/// (Fixes ported from Hannes Westman's fork: latch to the target, keep a
/// larger planned charge, add the bleed to the step.)
fn recharge_wanted(
    active: bool,
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> bool {
    let floor = p.absolute_min_percent;
    let soc = st.battery.soc_percent;
    p.emergency_charge_enabled
        && floor > 0.0
        && st.battery.capacity_wh > 0.0
        && soc < recharge_target_percent(p)
        && (active || soc <= floor)
}

/// Charge towards the target at any price. A larger charge that the mode or
/// plan already asks for is kept.
fn emergency_recharge(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let soc = st.battery.soc_percent;
    let target = recharge_target_percent(p);
    let need_wh = (target - soc).max(0.0) / 100.0 * st.battery.capacity_wh;
    let cap_w = p.charge_limit();
    // Close the gap within one 0.25 h slot, on top of the bleed: without it
    // the last steps would be smaller than the drain and never arrive.
    let step_w = ((need_wh * 4.0).ceil() as i32)
        .saturating_add(hold_power_w(p, bleed_ema))
        .min(cap_w);
    if w >= step_w {
        return (w, reason);
    }
    (
        step_w,
        format!(
            "absolute-min emergency recharge: soc={soc:.1}%, charging +{step_w}W to {target:.1}% (was: {reason})"
        ),
    )
}

/// One-sentence, plain-language explanation of what the battery is doing and
/// why. The web UI shows this; the technical `reason` string stays available
/// for the logs, MQTT and the UI's advanced view. `opt_now` is the optimize
/// plan's current-slot intent and price (None in the other modes).
fn plain_summary(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    setpoint_w: i32,
    reason: &str,
    opt_now: Option<(crate::optimizer::Intent, f64)>,
) -> String {
    use crate::optimizer::Intent;
    let soc = st.battery.soc_percent;
    let power = |w: i32| {
        let a = (w.abs() as f64) / 1000.0;
        if w.abs() >= 1000 {
            format!("{a:.1} kW")
        } else {
            format!("{} W", w.abs())
        }
    };
    let price_note = |p: f64| {
        if p > 0.0 {
            format!(" ({p:.2} EUR/kWh)")
        } else {
            String::new()
        }
    };

    if reason.starts_with("watchdog") {
        return "Safety stop: no fresh data from the battery, so its power is held at 0.".into();
    }
    if reason.starts_with("sleep:") {
        return "Sleeping: the inverters are switched off, so the battery loses no energy at all. It wakes for the next planned slot.".into();
    }
    // [gridrewards] seam
    if let Some(detail) = reason.strip_prefix("gridrewards: ") {
        let verb = if setpoint_w > 0 {
            format!("charging at {}", power(setpoint_w))
        } else if setpoint_w < 0 {
            format!("discharging at {}", power(setpoint_w))
        } else {
            "holding at 0 W".to_string()
        };
        return format!("Grid rewards ({detail}): battery is {verb} (now {soc:.0}%).");
    }
    if reason.starts_with("wake: hourly") {
        return "The plan sleeps here, but the sun is up: the inverters are awake for a moment to check the PV.".into();
    }
    if reason.starts_with("wake: sun up") {
        return "The plan sleeps here, but the sun is up, so the inverters stay on to store any PV.".into();
    }
    if reason.starts_with("wake: PV") {
        return format!(
            "The plan expected no sun, but the PV is producing: the inverters stay on and store the surplus ({}).",
            power(setpoint_w)
        );
    }
    if reason.starts_with("absolute-min emergency recharge") {
        return format!(
            "The battery fell to its protected minimum (now {soc:.0}%): charging at {}, whatever the price, up to {:.0}%.",
            power(setpoint_w),
            recharge_target_percent(cfg)
        );
    }
    if reason.starts_with("manual charge") {
        return if setpoint_w > 0 {
            format!(
                "Emergency charge: charging at {} until the time is up, then back to normal.",
                power(setpoint_w)
            )
        } else {
            "Emergency charge: the battery is not taking more right now; it rests until the time is up.".into()
        };
    }
    if reason.starts_with("absolute-min defence") {
        return format!(
            "The battery is at its protected minimum ({soc:.0}%). It is held there with {} from the grid so it cannot drain any further.",
            power(setpoint_w)
        );
    }
    if let Some(rest) = reason.strip_prefix("schedule override: ") {
        if rest == "idle" {
            return "Your schedule says: keep the battery idle in this quarter-hour.".into();
        }
        if let Some(n) = rest
            .strip_prefix("charge to ")
            .and_then(|r| r.split('%').next())
        {
            return if setpoint_w > 0 {
                format!("Your schedule says: charge the battery to {n}% (now at {soc:.0}%), charging at {}.", power(setpoint_w))
            } else {
                format!(
                    "Your schedule's charge target ({n}%) is already reached — the battery rests."
                )
            };
        }
        if let Some(n) = rest
            .strip_prefix("discharge to ")
            .and_then(|r| r.split('%').next())
        {
            return if setpoint_w < 0 {
                format!("Your schedule says: use stored energy until the battery reaches {n}% (now at {soc:.0}%).")
            } else {
                format!("Your schedule's discharge target ({n}%) is already reached — the battery rests.")
            };
        }
        if rest.starts_with("charge target") || rest.starts_with("discharge target") {
            return "Your schedule's target for this quarter-hour is already reached — the battery rests.".into();
        }
    }
    match cfg.mode.as_str() {
        "auto" => "Auto mode: this software is not steering the battery; it follows its own built-in behaviour.".into(),
        "idle" => "Idle: the battery is held at 0 W — neither charging nor discharging.".into(),
        "charge" => {
            if setpoint_w > 0 {
                format!("Charging at {} (manual mode) until the battery reaches {}%.", power(setpoint_w), cfg.override_high)
            } else {
                format!("Charge target ({}%) reached — the battery rests.", cfg.override_high)
            }
        }
        "discharge" => {
            if setpoint_w < 0 {
                format!("Discharging at {} (manual mode) down to the {}% reserve.", power(setpoint_w), cfg.reserve_percent)
            } else {
                format!("The battery is at its {}% reserve — discharging is paused.", cfg.reserve_percent.max(cfg.absolute_min_percent))
            }
        }
        "optimize" => match opt_now {
            Some((Intent::Charge, p)) => {
                if setpoint_w > 0 {
                    format!("Cost optimizer: charging at {} — electricity is cheap right now{}.", power(setpoint_w), price_note(p))
                } else {
                    "Cost optimizer: the battery is full enough for now — resting this quarter-hour.".into()
                }
            }
            Some((Intent::Discharge, p)) => {
                if setpoint_w < 0 {
                    format!("Cost optimizer: powering the home from the battery — electricity is expensive right now{}.", price_note(p))
                } else {
                    format!("Cost optimizer: discharging is planned, but paused — the battery is at its {}% floor.", cfg.reserve_percent.max(cfg.absolute_min_percent))
                }
            }
            Some((Intent::Hold, _)) => {
                "Cost optimizer: buying the battery's small standby drain from the grid — cheaper than letting it drain and recharging later.".into()
            }
            Some((Intent::SelfUse, _)) => {
                "Cost optimizer: no slot worth charging or discharging in right now; the battery rests.".into()
            }
            _ => "Cost optimizer: the battery rests this quarter-hour; charging and discharging are planned for when prices are better.".into(),
        },
        _ => reason.to_string(),
    }
}

/// Battery discharge (W, positive number) to cover a grid-import spike during
/// EV charging so house + EV stays under the one main fuse guard's limit. Zero
/// unless the assist is on, the car is charging, import exceeds the budget and
/// the SOC is above the discharge floor. Bounded by `discharge_limit_w`.
fn ev_fuse_assist(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    let fg = &policy.fuse_guard;
    if !policy.ev_fuse_assist || !fg.enabled || fg.main_fuse_a == 0 || st.ev.charging_w <= 200.0 {
        return 0;
    }
    if st.battery.soc_percent <= discharge_floor(policy) {
        return 0;
    }
    let v = if st.meter.voltage_v[0] > 180.0 {
        st.meter.voltage_v[0]
    } else {
        230.0
    };
    let budget_w = fg.limit_a() * 3.0 * v;
    let excess_w = st.grid.net_w - budget_w;
    if excess_w <= 0.0 {
        return 0;
    }
    (excess_w.round() as i32).min(policy.discharge_limit())
}

/// The cached plan's action for the current slot, with the reserve clamp
/// applied fresh every tick (SOC may have crossed the floor since the plan
/// was computed).
fn current_action(
    plan: &crate::optimizer::Plan,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    follower: &mut HouseFollower,
) -> (i32, String, Balance) {
    let now = crate::telemetry::now_unix() as i64;
    let cur = plan
        .slots
        .iter()
        .find(|s| s.start <= now && s.start + 900 > now);
    let Some(slot) = cur else {
        // Fail safe: never execute a future or stale slot's planned action when
        // no plan slot covers "now" (e.g. a missing price file at local
        // midnight or a cache gap). Rest at 0 W rather than following the house
        // or running plan.now_power_w / slots[0] early.
        follower.reset();
        return (
            0,
            format!("{} (no current slot: holding 0 W)", plan.reason),
            Balance::default(),
        );
    };
    let (w, intent, sell_w) = (slot.power_w as i32, slot.intent, slot.sell_w);
    let range = zero_aim_range(intent, w, sell_w, policy, st);
    let mut w = follow_house(intent, w, sell_w, policy, st);
    // Where the slot follows the house, approach it in damped steps.
    match range {
        Some((lo, hi)) => w = follower.step(now, w, control_grid_w(st), lo, hi),
        None => follower.reset(),
    }
    // Within-slot balancing, only where the slot follows the house.
    let mut balance = Balance::default();
    if let Some((lo, hi)) = range {
        balance.aim = true;
        let corrected =
            (w + slot_balance_w(&policy.slot_balance, &st.meter, now as u64)).clamp(lo, hi);
        balance.offset_w = corrected - w;
        w = corrected;
    }
    // EV transient fuse assist: cover a spike from the battery so the house
    // stays under the main fuse while the EV ramps down.
    let assist = ev_fuse_assist(policy, st);
    if assist > 0 {
        w = w.min(-assist);
        balance = Balance::default();
    }
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    (w, plan.reason.clone(), balance)
}

#[cfg(test)]
mod current_slot_tests {
    use super::*;

    fn slot_at(
        start: i64,
        power_w: f64,
        intent: crate::optimizer::Intent,
    ) -> crate::optimizer::PlanSlot {
        crate::optimizer::PlanSlot {
            start,
            price: 0.1,
            pv_w: 0.0,
            intent,
            power_w,
            estimated: false,
            sell_w: None,
            soc_end: None,
            reserved_up_w: None,
            reserved_down_w: None,
            balancing_revenue_eur: 0.0,
        }
    }

    #[test]
    fn no_slot_covering_now_holds_zero_instead_of_future_or_stale_slot() {
        let now = crate::telemetry::now_unix() as i64;
        let mut policy = crate::config::PolicyConfig::default();
        policy.optimizer.sell_from_battery = true;
        let mut st = crate::telemetry::State::default();
        st.grid.net_w = 2500.0; // would invite house-following if not held at 0
        st.meter.available = true;
        st.meter.updated_at = crate::telemetry::now_unix();

        // Future first slot (the FI 00:10 -> 01:00 failure mode).
        let future = crate::optimizer::Plan {
            slots: vec![slot_at(
                now + 600,
                -2279.0,
                crate::optimizer::Intent::Discharge,
            )],
            now_power_w: -2279,
            now_intent: crate::optimizer::Intent::Discharge,
            reason: "test plan".into(),
            ..Default::default()
        };
        let mut follower = HouseFollower::default();
        let (w, why, bal) = current_action(&future, &policy, &st, &mut follower);
        assert_eq!(w, 0);
        assert!(why.contains("no current slot"), "{why}");
        assert!(!bal.aim);

        // Stale plan whose last slot already ended, also holds 0.
        let stale = crate::optimizer::Plan {
            slots: vec![slot_at(
                now - 3600,
                -1800.0,
                crate::optimizer::Intent::Discharge,
            )],
            now_power_w: -1800,
            now_intent: crate::optimizer::Intent::Discharge,
            reason: "stale".into(),
            ..Default::default()
        };
        assert_eq!(current_action(&stale, &policy, &st, &mut follower).0, 0);

        // Empty plan slots likewise hold 0.
        let empty = crate::optimizer::Plan {
            now_power_w: 2000,
            reason: "empty".into(),
            ..Default::default()
        };
        assert_eq!(current_action(&empty, &policy, &st, &mut follower).0, 0);
    }

    #[test]
    fn slot_covering_now_still_uses_that_slot() {
        let now = crate::telemetry::now_unix() as i64;
        let start = now - (now % 900);
        let plan = crate::optimizer::Plan {
            slots: vec![
                slot_at(start - 900, 1500.0, crate::optimizer::Intent::Charge),
                slot_at(start, 800.0, crate::optimizer::Intent::Charge),
            ],
            now_power_w: 1500,
            reason: "ok".into(),
            ..Default::default()
        };
        let mut follower = HouseFollower::default();
        let (w, _, _) = current_action(
            &plan,
            &crate::config::PolicyConfig::default(),
            &crate::telemetry::State::default(),
            &mut follower,
        );
        assert_eq!(w, 800);
    }
}

/// What the within-slot balancing did to a setpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Balance {
    /// The setpoint follows the house (grid steered toward zero).
    pub aim: bool,
    /// Offset the balancing added, W (+ = charge more / discharge less).
    pub offset_w: i32,
}

/// Within-slot balancing (`SlotBalanceConfig`): the setpoint offset that
/// spreads the running slot's net grid energy over the time left in it.
/// A positive net (bought so far) gives a negative offset: discharge more, or store
/// less, so the slot sells the same amount back before it ends. 0 outside
/// the window, without a fresh meter, or when the table is not on this slot.
fn slot_balance_w(
    cfg: &crate::config::SlotBalanceConfig,
    meter: &crate::telemetry::MeterState,
    now: u64,
) -> i32 {
    if !cfg.enabled || !meter.available || now.saturating_sub(meter.updated_at) > 30 {
        return 0;
    }
    let start = crate::slotnet::slot_start(now as i64);
    if meter.slot_start != start {
        return 0;
    }
    let elapsed = now as i64 - start;
    let left = crate::slotnet::SLOT_SECS - elapsed;
    if elapsed < cfg.start_after_secs as i64 || left <= cfg.stop_before_secs as i64 || left <= 0 {
        return 0;
    }
    let max = cfg.max_correction_w as f64;
    let w = -meter.slot_net_wh * 3600.0 / left as f64;
    w.clamp(-max, max).round() as i32
}

/// The setpoint range the balancing may use in a slot that follows the house
/// (`follow_house`), or None where the slot's setpoint is not aimed at zero
/// grid: planned charging, selling, idle, hold.
fn zero_aim_range(
    intent: crate::optimizer::Intent,
    w: i32,
    sell_w: Option<f64>,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> Option<(i32, i32)> {
    use crate::optimizer::Intent;
    match intent {
        // Covering the house: more or less discharge, never charging.
        Intent::Discharge if w < 0 && covers_house(sell_w, policy) => {
            if st.battery.soc_percent <= discharge_floor(policy) {
                return None;
            }
            Some((-policy.discharge_limit(), 0))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => None,
        // Storing the surplus: more or less charging, never discharging.
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return None;
            }
            Some((0, policy.charge_limit()))
        }
        _ => None,
    }
}

/// The sell-or-keep comparison of a plan's current slot, for display.
fn sell_advice(slot: i64, plan: &crate::optimizer::Plan) -> crate::telemetry::SellAdvice {
    let (sell, keep) = (plan.sell_eur_kwh, plan.keep_eur_kwh);
    if keep <= 0.0 {
        // The planner gave no figures (not the DP planner).
        return crate::telemetry::SellAdvice {
            slot,
            ..Default::default()
        };
    }
    let good = sell > keep;
    let text = if good {
        format!(
            "Selling pays this quarter: a kWh sold earns {:.1} c, kept it is worth {:.1} c.",
            sell * 100.0,
            keep * 100.0
        )
    } else {
        format!(
            "Keeping pays this quarter: a kWh sold earns {:.1} c, kept it is worth {:.1} c.",
            sell * 100.0,
            keep * 100.0
        )
    };
    crate::telemetry::SellAdvice {
        slot,
        sell_eur_kwh: sell,
        keep_eur_kwh: keep,
        good,
        text,
    }
}

/// A planned discharge covers the house (and so follows the measured house
/// load) when selling is off, or when the planner marked the slot as sized
/// to the house (`PlanSlot::sell_w` = Some(0)). With selling on, only a slot
/// the planner marked as a sale keeps its planned power: a house-sized slot
/// held at the forecast power exported whatever the house did not use
/// (seen live: 1.6-2.3 kW sold at spot in quarters planned to cover the
/// house). A planner that does not mark its slots keeps the old rule.
fn covers_house(sell_w: Option<f64>, policy: &crate::config::PolicyConfig) -> bool {
    !policy.optimizer.sell_from_battery || sell_w.is_some_and(|w| w <= 0.0)
}

/// Execute the current slot against what the house does now, not only the
/// forecast the plan was built on (house = grid.net_w - battery.power_w, as
/// in the `selfuse` override):
///   * Discharge with selling off: cover the house, up to the discharge
///     limit. A fixed setpoint exports when the house draws less than
///     forecast, which `sell_from_battery = false` forbids, and imports when
///     it draws more. Not capped at the planned power: capping delivers
///     min(actual, forecast), less than the plan on a spiky load, and the
///     next replan sees the real SOC anyway.
///   * SelfUse: store the measured PV surplus, up to the charge limit and
///     below `max_soc_percent`. Never discharges and never imports: when the
///     sun falls short of the forecast, the slot stores less than planned
///     rather than buying the rest (a planned grid top-up is a Charge). With
///     `pv_routing` on, a SelfUse slot planned at 0 W is a planned PV export
///     and keeps 0 W.
/// Other intents keep the planned setpoint.
#[allow(clippy::doc_lazy_continuation)]
fn follow_house(
    intent: crate::optimizer::Intent,
    w: i32,
    sell_w: Option<f64>,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> i32 {
    use crate::optimizer::Intent;
    let house = st.grid.net_w - st.battery.power_w;
    match intent {
        Intent::Discharge if w < 0 && covers_house(sell_w, policy) => {
            -((house.max(0.0).round() as i32).min(policy.discharge_limit()))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => 0,
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return 0;
            }
            let surplus = (-house).max(0.0).round() as i32;
            surplus.min(policy.charge_limit())
        }
        _ => w,
    }
}

/// Share of the measured grid power a following slot corrects per tick.
/// Below 1 on purpose: the setpoint takes one or more ticks to show in the
/// meter (inverter ramp, write interval, reading age), and a full correction
/// on every tick then overshoots both ways. 0.3 stays stable with up to four
/// ticks of delay (an integrator with n ticks of delay is stable below
/// 2*sin(pi / (2*(2n+1))): 0.35 at n = 4).
const FOLLOW_GAIN: f64 = 0.3;

/// The grid power the follower steers on. While the grid meter is fresh: its
/// own short average (`net_w_avg`: median-of-3 against single glitches, but a
/// step over 180 W passes at once). The shared `grid.net_w` goes through a
/// slower filter that holds a real step back for a sample. Without a fresh
/// meter: the shared reading.
fn control_grid_w(st: &crate::telemetry::State) -> f64 {
    let fresh = st.meter.available
        && crate::telemetry::now_unix().saturating_sub(st.meter.updated_at) <= 3
        && st.meter.net_w_avg.is_finite();
    if fresh {
        st.meter.net_w_avg
    } else {
        st.grid.net_w
    }
}
/// A following slot that has not stepped for this long starts over from the
/// direct estimate (the slot before was not a following one).
const FOLLOW_STALE_SECS: i64 = 20;

/// Grid export (W, negative = export) beyond which the per-phase split
/// stands down while discharging. The split covers the house phase by
/// phase; when the battery exports well beyond the house (selling at full
/// power) the meter's phase readings are dominated by the export itself
/// and the demand model chases its own lagging writes — seen live on
/// 2026-12-22: at gain 1.0 two phases banged between 0 and ~15 A export.
/// The equal split is stable at any power, so it is used there.
const SPLIT_EXPORT_STANDDOWN_W: f64 = 500.0;

/// True when a discharging setpoint plus the grid state say the battery is
/// exporting beyond the house: the per-phase split stands down (see
/// `SPLIT_EXPORT_STANDDOWN_W`).
fn export_stands_down_split(wanted_w: i32, grid_net_w: f64) -> bool {
    wanted_w < 0 && grid_net_w < -SPLIT_EXPORT_STANDDOWN_W
}

/// Damped house-following. `follow_house` gives the direct estimate
/// (house = grid - battery reading), which is exact only when both readings
/// are of the same moment and the battery reading is AC power. Neither holds
/// on the unit: the battery reading is DC and trails the meter, so setting
/// the estimate outright on every tick swung the grid between 1.7 kW import
/// and 3.7 kW export (seen live). The estimate is used once, as the starting
/// point; after that each tick moves the last setpoint by a share of what
/// the meter still shows, which also ends at zero grid instead of the
/// estimate's DC/AC offset.
#[derive(Default)]
struct HouseFollower {
    /// Last setpoint this follower asked for, W (+ = charge).
    cmd: Option<f64>,
    at: i64,
    /// Time of the last step that moved the setpoint (fork loop only).
    moved_at: i64,
    /// Size of that step, W (the prediction discounts its undelivered part).
    last_delta: f64,
    /// Fork loop parameters; None = the plain damped loop (`FOLLOW_GAIN`).
    params: Option<LoopParams>,
}

/// Fork house-following loop: sample and hold. After a step the loop waits
/// `settle_secs` for the inverters to deliver it (dead time, ramp), then
/// corrects `gain` of the grid error that is left. With a short dead time a
/// gain near 1 is stable and the grid is back at zero after a couple of
/// seconds; a bank with silent inverters answers slower and gets a lower
/// gain and a longer wait (`FollowProfile`). (Ported from Joel Agrell's
/// fork.)
#[derive(Clone, Copy, Debug)]
struct LoopParams {
    gain: f64,
    settle_secs: i64,
    /// Shorter wait while the grid error is above `LOOP_FAST_W` (0 = none).
    fast_settle_secs: i64,
    /// Plant dead time and time constant, s (0 = no prediction).
    lag_delay_s: f64,
    lag_tau_s: f64,
}

impl LoopParams {
    /// Share of a step made `secs` ago that the plant has delivered.
    fn delivered(&self, secs: i64) -> f64 {
        if self.lag_tau_s <= 0.0 {
            return 1.0;
        }
        let x = secs as f64 - self.lag_delay_s;
        if x <= 0.0 {
            0.0
        } else {
            1.0 - (-x / self.lag_tau_s).exp()
        }
    }
}
/// Grid error (W) below which the fork loop leaves the setpoint alone.
const LOOP_DEADBAND_W: f64 = 7.0;
/// Grid error (W) above which the shorter wait applies.
const LOOP_FAST_W: f64 = 300.0;
/// The starting estimate is taken at this share: the battery reading is DC,
/// so the house estimate is high by the inverter losses and an exact start
/// exports for a few seconds.
const LOOP_START_SHARE: f64 = 0.88;

impl HouseFollower {
    fn reset(&mut self) {
        self.cmd = None;
    }

    /// Something downstream (derate, fuse guard, hard limit) cut the setpoint
    /// to `w`: continue from there, so the loop does not wind up behind it.
    fn clamp_to(&mut self, w: i32) {
        if let Some(cmd) = self.cmd {
            let w = f64::from(w);
            if (cmd < 0.0 && w > cmd) || (cmd > 0.0 && w < cmd) {
                self.cmd = Some(w);
            }
        }
    }

    /// One tick: `estimate` = the direct `follow_house` setpoint, `grid_w` =
    /// measured net grid power (+ = import), `lo..=hi` = the slot's range.
    fn step(&mut self, now: i64, estimate: i32, grid_w: f64, lo: i32, hi: i32) -> i32 {
        match self.params {
            Some(p) => self.track(p, now, estimate, grid_w, lo, hi),
            None => self.step_with(FOLLOW_GAIN, now, estimate, grid_w, lo, hi),
        }
    }

    fn track(
        &mut self,
        p: LoopParams,
        now: i64,
        estimate: i32,
        grid_w: f64,
        lo: i32,
        hi: i32,
    ) -> i32 {
        let (lo, hi) = (f64::from(lo), f64::from(hi));
        let next = match self.cmd {
            Some(cmd) if now - self.at <= FOLLOW_STALE_SECS => {
                let wait = if p.fast_settle_secs > 0 && grid_w.abs() > LOOP_FAST_W {
                    p.fast_settle_secs
                } else {
                    p.settle_secs
                };
                if now - self.moved_at < wait || grid_w.abs() <= LOOP_DEADBAND_W {
                    cmd
                } else {
                    // The grid still shows the part of the last step the
                    // plant has not delivered; count it as already done.
                    let err = grid_w + self.last_delta * (1.0 - p.delivered(now - self.moved_at));
                    self.moved_at = now;
                    cmd - p.gain * err
                }
            }
            _ => {
                self.moved_at = now;
                self.last_delta = 0.0;
                f64::from(estimate) * LOOP_START_SHARE
            }
        }
        .clamp(lo, hi);
        if let Some(cmd) = self.cmd {
            if now == self.moved_at && next != cmd {
                self.last_delta = next - cmd;
            }
        }
        self.cmd = Some(next);
        self.at = now;
        next.round() as i32
    }

    fn step_with(
        &mut self,
        gain: f64,
        now: i64,
        estimate: i32,
        grid_w: f64,
        lo: i32,
        hi: i32,
    ) -> i32 {
        let (lo, hi) = (f64::from(lo), f64::from(hi));
        let next = match self.cmd {
            Some(cmd) if now - self.at <= FOLLOW_STALE_SECS => cmd - gain * grid_w,
            _ => f64::from(estimate),
        }
        .clamp(lo, hi);
        self.cmd = Some(next);
        self.at = now;
        next.round() as i32
    }
}

/// A per-phase split is rewritten when a phase moved at least this far, W.
const SPLIT_STEP_W: i32 = 25;
/// Minimum same-direction setpoint change (W) that triggers an immediate
/// non-fast write; smaller refinements wait for keepalive or a real step.
const WRITE_DEADBAND_W: i32 = 10;

fn within_write_deadband(a: i32, b: i32) -> bool {
    a != 0 && b != 0 && a.signum() == b.signum() && (a - b).abs() < WRITE_DEADBAND_W
}

/// Whether the follower should continue from the derated setpoint: after a
/// block (0 W) or an absolute cap yes, so it does not wind up behind it; after
/// a derate factor no, because the factor is a gain on the setpoint that the
/// loop's grid error makes up for, and feeding the scaled value back shrinks
/// it by the factor again on every tick.
fn derate_feeds_back(requested: i32, v: &crate::derate::Verdict) -> bool {
    if v.watts == requested {
        return false;
    }
    let factor = if requested < 0 {
        v.discharge_factor
    } else {
        v.charge_factor
    };
    factor >= 0.999 || v.watts == 0
}

// Use the very same protection calculation for the estimate and final order.
fn policy_derate(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    reg: i32,
    now: u64,
) -> crate::derate::Verdict {
    let verdict = crate::derate::apply(
        &cfg.derate,
        reg,
        st.battery.soc_percent,
        st.battery.temp_min_c,
        st.battery.temp_max_c,
        st.battery.cell_min_mv,
        st.battery.charge_blocked,
        &crate::derate::DerateSource::Policy,
    );
    crate::derate::apply_current_caps(&cfg.derate, verdict, st, now)
}

/// Effective non-sleep order used to judge doze idleness: applies pure
/// previews of the hard-limit, fuse-headroom and derate clamps so a
/// requested charge that is held to 0 W counts as idle (#68).
fn doze_idle_watts(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    limits: Option<&crate::hardlimits::LimitStore>,
    wanted_w: i32,
    now: u64,
) -> i32 {
    let mut w = wanted_w;
    if let Some(l) = limits {
        let soc = crate::hardlimits::usable_soc(st, now);
        w = l.gate(w, soc).0;
    }
    if w > 0 {
        if let Some(h) = crate::fuse::headroom_w(&cfg.fuse_guard, st, now) {
            w = w.min(h.max(0));
        }
    }
    if w != 0 {
        w = policy_derate(cfg, st, w, now).watts;
    }
    w
}

fn plan_prewake(
    cfg: &crate::config::PolicyConfig,
    plan: &crate::optimizer::Plan,
    now_i: i64,
) -> bool {
    plan.slots.iter().any(|s| {
        s.intent != crate::optimizer::Intent::Sleep
            && s.start >= now_i
            && (cfg.sleep.daylight != "meter"
                || (s.start > now_i && !can_store_export(&cfg.optimizer, plan, s)))
            && s.start - now_i <= cfg.sleep.prewake_secs as i64
    })
}

/// Work pre-wake for DaylightGate doze exits: unlike `plan_prewake` (which
/// boots a planned Sleep run before *any* non-Sleep slot, including
/// zero-watt Idle slots), dynamic doze only pre-wakes before a slot whose
/// planned power survives hard limits as non-zero. Waking for a zero-watt
/// Idle slot would reset `armed_since` every 15 minutes and cycle the
/// inverters ~3x/hour on PV-less days (#68).
fn plan_work_prewake(
    cfg: &crate::config::PolicyConfig,
    plan: &crate::optimizer::Plan,
    st: &crate::telemetry::State,
    limits: Option<&crate::hardlimits::LimitStore>,
    now_i: i64,
) -> bool {
    let soc = crate::hardlimits::usable_soc(st, now_i as u64);
    plan.slots.iter().any(|s| {
        let w = s.power_w.round() as i32;
        let admitted = limits.map_or(w, |l| l.gate(w, soc).0);
        s.intent != crate::optimizer::Intent::Sleep
            && admitted != 0
            && s.start >= now_i
            && (cfg.sleep.daylight != "meter"
                || (s.start > now_i && !can_store_export(&cfg.optimizer, plan, s)))
            && s.start - now_i <= cfg.sleep.prewake_secs as i64
    })
}

// Only unexpected surplus. Never replace a scheduled action, a sale
// or a zero SelfUse (PV routing may deliberately export).
fn can_store_export(
    o: &crate::config::OptimizerConfig,
    plan: &crate::optimizer::Plan,
    slot: &crate::optimizer::PlanSlot,
) -> bool {
    use crate::optimizer::Intent;
    // Invert dp's sell-vs-keep conversion and price a new charge.
    let wear = o.wear_eur_per_kwh.max(0.0);
    let value = (plan.keep_eur_kwh - wear) * o.round_trip_eff.clamp(0.5, 1.0);
    o.planner.eq_ignore_ascii_case("dp")
        && matches!(slot.intent, Intent::Sleep | Intent::Idle)
        && slot.power_w == 0.0
        && slot.sell_w == Some(0.0)
        && !slot.estimated
        && plan.keep_eur_kwh > 0.0
        && value > plan.sell_eur_kwh + wear + o.min_spread_eur_kwh.max(0.0)
}

#[derive(Default)]
struct ExportWake {
    last: u64,
    since: Option<u64>,
    active: bool,
    weak: Option<u64>,
    request: f64,
    retry_at: u64,
    pending: std::collections::VecDeque<(u64, i32)>,
    previous_grid: Option<f64>,
    expected: Option<i32>,
    untrimmed: Option<(f64, i32)>,
}

impl ExportWake {
    // Drop qualification and feedback without shortening a pending retry.
    fn reset(&mut self) {
        *self = Self {
            retry_at: self.retry_at,
            ..Default::default()
        };
    }

    // Time distinct samples, not ticks over a cached meter value.
    fn step(
        &mut self,
        cfg: &crate::config::PolicyConfig,
        st: &crate::telemetry::State,
        now: u64,
        sleeping: bool,
        confirmed: Option<i32>,
        eligible: bool,
    ) -> Option<i32> {
        let m = &st.meter;
        let t = m.updated_at;
        let sc = &cfg.sleep;
        // Do not race another surplus controller for the same export.
        // Fixed metered loads are already included in the net reading.
        let ev = &cfg.ocpp_charger;
        if !eligible
            || (ev.enabled
                && (ev.charge_mode == crate::ev_control::OcppChargeMode::PvExcess
                    || !ev.in_grid_meter))
            || (st.ev.enabled && st.ev.mode == "pv_excess")
            || (sleeping && !sc.enabled)
            || !m.available
            || !m.net_w.is_finite()
            || t == 0
            || t > now
            || now - t > 10
            || st.battery.modules == 0
            || st.battery.charge_blocked
            || !st.battery.soc_percent.is_finite()
            || st.battery.soc_percent >= cfg.optimizer.max_soc_percent
            || (cfg.derate.enabled && st.battery.soc_percent >= cfg.derate.soc_hard_stop_percent)
            || cfg.charge_limit() <= 0
        {
            self.reset();
            return None;
        }
        if self.last != 0 && (t < self.last || t - self.last > 10) {
            self.reset();
        }
        let repeated = t == self.last;
        self.last = t;
        // Estimate steady-state DC after taper and housekeeping. Do not
        // inflate the order to compensate for protection limits.
        let preview =
            |w: f64| policy_derate(cfg, st, (w.round() as i32).min(cfg.charge_limit()), now).watts;
        let net_positive = |w: f64| {
            let efficiency = cfg.optimizer.round_trip_eff.clamp(0.5, 1.0).sqrt();
            let bleed = f64::from(hold_power_w(cfg, st.policy.self_consumption_w));
            // Budget one prewake interval over one doze window. Awake
            // inverters incur no boot cost. This is an estimate only.
            let boot = if sleeping {
                sc.prewake_secs as f64 / sc.doze_delay_secs.max(1) as f64
            } else {
                0.0
            };
            f64::from(preview(w)) * efficiency > bleed * (1.0 + boot)
        };
        if !self.active {
            if t < self.retry_at
                || -m.net_w < sc.wake_pv_w.max(1.0)
                || (!sleeping && confirmed.is_some_and(|w| w != 0))
                || !net_positive(-m.net_w)
            {
                self.since = None;
                return None;
            }
            if t - *self.since.get_or_insert(t) < 60 {
                return None;
            }
            self.active = true;
        }
        // Wake at zero. Use net AC feedback around the confirmed order,
        // never DC pack power or gross per-phase export.
        if sleeping {
            self.request = 0.0;
            return Some(0);
        }
        let base = f64::from(confirmed.unwrap_or(0).max(0));
        // Acknowledgement can precede physical AC delivery. Reserve increases
        // for the ten-second response window before spending export again.
        self.pending.retain(|&(at, _)| t < at.saturating_add(10));
        let base_w = base as i32;
        let reserved: i32 = self.pending.iter().map(|&(_, w)| w).sum();
        let extra = if repeated || (confirmed.is_none() && self.request > 0.0) {
            0
        } else {
            ((-m.net_w).floor() as i32).saturating_sub(reserved).max(0)
        };
        let budget = base_w.saturating_add(extra);
        // Reduce only. Keep the pre-taper demand if its protected output
        // already fits. Feeding the protected watts back would taper twice.
        let trim = |input: f64| {
            if preview(input) <= budget {
                return input;
            }
            let mut lo = 0;
            let mut hi = input.round() as i32;
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if preview(f64::from(mid)) <= budget {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            f64::from(lo)
        };
        if repeated {
            self.request = trim(self.request);
            self.expected = Some(preview(self.request));
            return Some(self.request.round() as i32);
        }
        // A confirmed tapered order is already protected. Use the signed
        // grid residual to trim its input, never to undo the taper.
        let raw = (base - m.net_w).clamp(0.0, f64::from(cfg.charge_limit()));
        let prior = self.expected.unwrap_or_else(|| preview(self.request));
        let mut reference = 0.0;
        let available =
            if prior > 0 && Some(prior) == confirmed && self.request.round() > base && raw > 0.0 {
                // Only recover previous grid-driven reductions, and only while
                // protection still predicts the acknowledged output.
                let ceiling = self
                    .untrimmed
                    .filter(|&(w, v)| preview(w) == v && preview(self.request) == prior)
                    .map_or(self.request, |(w, _)| w.max(self.request));
                reference = ceiling;
                let error = self
                    .previous_grid
                    .replace(m.net_w)
                    .map_or(0.0, |prev| (prev + m.net_w) * 0.5);
                let target = (self.request - error).clamp(0.0, ceiling);
                // Fade retained demand to zero on rapid loss of surplus.
                // Never use the taper factor as an inverse gain.
                let keep = target.min(ceiling * (2.0 * raw / base).min(1.0));
                raw.max(keep).min(f64::from(cfg.charge_limit()))
            } else {
                self.previous_grid = None;
                raw
            };
        if !net_positive(available)
            || available < sc.doze_pv_w.max(1.0)
            || !st.battery.power_w.is_finite()
            || st.battery.power_w <= 0.0
        {
            if t - *self.weak.get_or_insert(t) >= sc.doze_delay_secs {
                *self = Self::default();
                self.retry_at = t.saturating_add(sc.doze_delay_secs);
                return None;
            }
        } else {
            self.weak = None;
        }
        // Filter increases only. Do not feed a derated command back as
        // the next request or count another increase on the same sample.
        self.request += FOLLOW_GAIN * (available - self.request);
        self.request = trim(self.request.min(available));
        let output = preview(self.request);
        if output > base_w {
            self.pending.push_back((now, output - base_w));
        }
        self.expected = Some(output);
        self.untrimmed = (reference > self.request).then(|| (reference, preview(reference)));
        Some(self.request.round() as i32)
    }
}

/// What a tick knows about the world, for the daylight gate.
#[derive(Debug, Clone, Copy)]
struct GateCtx {
    /// Sun above ~5° at the site's location. After dark the gate pins PV at
    /// zero and applies the same doze logic (no probes — nothing to
    /// measure at night).
    sun_up: bool,
    /// The plan (plus overrides) wants the inverters off right now.
    planned_sleep: bool,
    /// A non-sleep slot starts within the pre-wake window.
    wake_soon: bool,
    /// Nothing else to do: no plan activity, no forced charge, no override.
    idle: bool,
}

/// The gate's verdict.
#[derive(Debug)]
enum Gate {
    /// The inverters must run; the caller keeps the unit awake and stores
    /// the measured surplus (`wake_setpoint`).
    Run(String),
    /// The inverters should be off for this tick (PV-underrun doze).
    Doze(String),
    /// The gate has no opinion; the plan's decision stands.
    Abstain,
}

/// One thermostat for the inverter switches. Above `wake_pv_w` the PV is
/// worth running the inverters for; below `doze_pv_w` an idle unit only pays
/// the inverters' own ~170 W overhead for nothing. In between the gate keeps
/// its current state (hysteresis), so clouds and the dawn/dusk edges do not
/// flap the contactors. PV can only be measured while the inverters are on
/// (the MPPTs live in them), so while they are off the gate samples hourly
/// probes; a probe at `wake_pv_w` or above latches awake ("storing the
/// surplus"), and the latch releases below `doze_pv_w`.
///
/// After dark the same logic runs with PV pinned at zero — an idle, awake
/// unit at night only burns the standby draw, so it dozes the same way;
/// probing is skipped (nothing to harvest until dawn, and a work tick or
/// the pre-wake window boots the unit anyway). Work, forced charge and
/// schedule overrides always take the unit back: the gate only ever decides
/// "nothing to do, inverters off", never what the setpoint is.
///
/// This replaces the two mirrored halves this used to be: waking a planned
/// sleep onto strong PV, and dozing an idle unit when PV sinks under the
/// overhead, are the same decision seen from the two states.
#[derive(Debug, Default)]
struct DaylightGate {
    /// Inverters off by this gate (a planned sleep it let pass, or a doze).
    off: bool,
    /// Awake-on-PV latch (set at >= wake_pv_w, released below doze_pv_w).
    on_pv: bool,
    /// First tick the doze conditions all held (idle, PV under doze_pv_w).
    armed_since: Option<u64>,
    /// Awake probing until this instant, re-measuring PV.
    probe_until: u64,
    /// Wall-clock (UTC) hour of the last probe.
    probe_hour: u64,
}

impl DaylightGate {
    fn decide(
        &mut self,
        sc: &crate::config::SleepConfig,
        ctx: &GateCtx,
        pv_w: f64,
        now: u64,
    ) -> Gate {
        if !sc.enabled {
            *self = Self::default();
            return Gate::Abstain;
        }
        // After dark the PV is zero by definition: pin the reading so the
        // doze logic below applies unchanged (idle at night burns the
        // inverters' standby draw for nothing). Probes are skipped in the
        // off-state — nothing to measure until dawn.
        let pv_w = if ctx.sun_up { pv_w } else { 0.0 };
        if self.off {
            // Inverters off: only a probe can find new PV. Work to do (or a
            // slot about to start) boots them and hands back to the plan.
            if !ctx.idle || ctx.wake_soon {
                *self = Self::default();
                return Gate::Abstain;
            }
            if !ctx.sun_up {
                return self.quiet(ctx, pv_w);
            }
            if now < self.probe_until {
                return Gate::Run("probe: measuring PV".into());
            }
            if self.probe_until > 0 {
                // Probe over: the PV reading is from the probe window (the
                // switches go off again with this decision).
                self.probe_until = 0;
                if pv_w >= sc.wake_pv_w {
                    self.off = false;
                    self.on_pv = true;
                    return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
                }
                return self.quiet(ctx, pv_w);
            }
            if now / 3600 != self.probe_hour {
                self.probe_hour = now / 3600;
                self.probe_until = now + sc.probe_secs;
                return Gate::Run("probe: measuring PV".into());
            }
            return self.quiet(ctx, pv_w);
        }
        // Inverters on.
        if !ctx.idle || ctx.wake_soon {
            // Work to do: the plan owns the setpoint.
            self.on_pv = false;
            self.armed_since = None;
            return Gate::Abstain;
        }
        if self.on_pv {
            if pv_w >= sc.doze_pv_w {
                return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
            }
            // Released below the band: sleep on until the next probe finds PV.
            self.on_pv = false;
            self.probe_until = 0;
        }
        if ctx.planned_sleep {
            // After dark the plan's sleep needs no PV watch: nothing to
            // harvest until dawn, and the pre-wake window boots the unit
            // for its next slot.
            if !ctx.sun_up {
                return Gate::Abstain;
            }
            // The plan wants sleep while the sun is up: probe hourly for
            // harvestable PV, unless the daylight mode has already decided.
            match sc.daylight.as_str() {
                "awake" => return Gate::Run("wake: sun up, sleep only after dark".into()),
                "sleep" => return Gate::Abstain,
                _ => {}
            }
            if now / 3600 != self.probe_hour {
                self.probe_hour = now / 3600;
                self.probe_until = now + sc.probe_secs;
            }
            if now < self.probe_until {
                if pv_w >= sc.wake_pv_w {
                    self.on_pv = true;
                    return Gate::Run(format!("wake: PV {pv_w:.0} W, storing the surplus"));
                }
                return Gate::Run("probe: measuring PV".into());
            }
            return Gate::Abstain;
        }
        // Normal awake operation: doze an idle unit whose PV stays under
        // the inverters' overhead. `daylight = "awake"` forbids that while
        // the sun is up; after dark the unit sleeps in every mode.
        if sc.daylight == "awake" && ctx.sun_up {
            return Gate::Run("wake: sun up, sleep only after dark".into());
        }
        if pv_w < sc.doze_pv_w {
            let since = *self.armed_since.get_or_insert(now);
            if now >= since + sc.doze_delay_secs {
                self.off = true;
                self.probe_hour = now / 3600;
                let why = if ctx.sun_up {
                    format!("doze: PV {pv_w:.0} W under the inverters' overhead")
                } else {
                    "doze: night idle, inverters off until there is work".to_string()
                };
                return Gate::Doze(why);
            }
            return Gate::Abstain;
        }
        self.armed_since = None;
        Gate::Abstain
    }

    /// Off-state, no probe running: stay dozing if the gate put the unit
    /// down, otherwise let the planned sleep proceed silently.
    fn quiet(&self, ctx: &GateCtx, pv_w: f64) -> Gate {
        if ctx.planned_sleep {
            Gate::Abstain
        } else {
            Gate::Doze(format!(
                "doze: PV {pv_w:.0} W under the inverters' overhead"
            ))
        }
    }
}
fn wake_setpoint(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
        return 0;
    }
    let house = st.grid.net_w - st.battery.power_w;
    ((-house).max(0.0).round() as i32).min(policy.charge_limit())
}

/// Run the cost-aware optimizer and return (setpoint W, reason, plan).
pub fn compute_optimized(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String, crate::optimizer::Plan) {
    compute_optimized_with_load(policy, st, None, None, &PlannerContext::default())
}

/// Like `compute_optimized` but with optional learned inputs for the DP
/// planner: a house-load forecast and a PV forecast calibration (greedy
/// ignores both — it uses the current load and the raw PV forecast).
pub fn compute_optimized_with_load(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    compute_plan(policy, st, forecast, solar_cal, None, ctx)
}

/// Compute a plan for a specific planner ("greedy" | "dp"), ignoring the one in
/// config. Used by the Plan page preview so the user can see what each model
/// would do *before* applying it. Returns None when no plan can be built.
/// `forecast`/`solar_cal` are the learned inputs the live engine would use.
pub fn preview_plan_with_inputs(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    planner: &str,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> Option<crate::optimizer::Plan> {
    let (_, _reason, plan) = compute_plan(policy, st, forecast, solar_cal, Some(planner), ctx);
    if plan.slots.is_empty() {
        return None;
    }
    Some(plan)
}

/// The charge power a plan may count on: the configured limit, or less when
/// the main fuses have not been leaving that much room.
fn planning_charge_limit_w(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> i32 {
    let configured = policy.charge_limit();
    match st.policy.fuse.planning_charge_w {
        Some(room) if policy.fuse_guard.enabled => configured.min(room),
        _ => configured,
    }
}

/// The house load right now, which planners hold flat until a profile has
/// been learned from the history.
fn planning_load_w(st: &crate::telemetry::State) -> f64 {
    if st.load.net_w > 0.0 {
        st.load.net_w
    } else if st.meter.available {
        st.meter.import_w
    } else {
        0.0
    }
}

fn compute_plan(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    planner_override: Option<&str>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    let o = &policy.optimizer;
    let planner = planner_override.unwrap_or(o.planner.as_str());
    let now = crate::telemetry::now_unix() as i64;
    // A balancing window raises the cap to 100% so the BMS balances at the
    // top; the phantom-charge fix keeps the unreachable last percent from
    // gluing a token charge onto the current slot.
    let (balancing, _) = full_charge_window(
        o.full_charge_interval_days,
        o.full_charge_last,
        now,
        st.battery.soc_percent,
    );
    // The planner reasons over the price the house actually pays to import a
    // kWh (spot + tariff + VAT) when the tariff model is enabled; otherwise
    // this is the raw spot. Export pricing is handled where sales are planned.
    // An hourly grid tariff (e.g. from Energi Data Service) applies by local
    // hour when configured.
    let prices: Vec<(i64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                s.start as i64,
                o.tariff
                    .import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
            )
        })
        .collect();
    // Import/export triples for the DP planner, with a flag per slot for
    // "estimated" (day-ahead not yet published — today's curve mirrored).
    let (base_triples, estimated_flags): (Vec<(i64, f64, f64)>, Vec<bool>) = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                (
                    s.start as i64,
                    o.tariff
                        .import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
                    o.tariff.export_price(s.eur_kwh),
                ),
                s.estimated,
            )
        })
        .unzip();
    // Price-profile planning: unpublished quarters are filled from the median
    // spot profile of the last N complete published days (instead of today's
    // curve repeated), and the horizon is extended past the last known price
    // so the planner can hold a charge for a cheaper day after tomorrow.
    // Validated in a shadow comparison over 48 winter days against a
    // planning model built around exactly this longer price horizon.
    let profile: &[f64] = if o.price_profile_days > 0 {
        &st.prices.price_profile
    } else {
        &[]
    };
    // The rolling day-after profile is used only by Optimal (dp) and Quick
    // (greedy); Simple/Patient and external planners keep the previous
    // shift-adjusted horizon extension.
    let day_after: &[f64] = if o.price_profile_days > 0 && st.prices.price_day_after.len() == 96 {
        &st.prices.price_day_after
    } else {
        &[]
    };
    // An optional price forecast (`prices.forecast`) replaces both for the
    // quarters it covers. Empty when off, not fetched yet or too old.
    let price_forecast: &[(i64, f64)] = &st.prices.price_forecast;
    let extend_slots = o.price_extend_hours.min(48) as usize * 4;
    let (price_triples, profile_estimated_from) = profile_price_triples(
        base_triples.clone(),
        &estimated_flags,
        profile,
        &[],
        price_forecast,
        &o.tariff,
        extend_slots,
        local_quarter,
    );
    let (planner_triples, _planner_estimated_from) = profile_price_triples(
        base_triples,
        &estimated_flags,
        profile,
        day_after,
        price_forecast,
        &o.tariff,
        extend_slots,
        local_quarter,
    );
    // Quick (greedy) reasons on the import price of the same series the
    // Optimal planner uses, so its estimated tomorrow matches Optimal's.
    let greedy_prices: Vec<(i64, f64)> = planner_triples.iter().map(|(s, i, _)| (*s, *i)).collect();
    let mut pv_raw: Vec<(i64, f64)> = st
        .solar
        .next_hours
        .iter()
        .map(|s| {
            let demo = std::env::var("EMALDO_DEV_PV_AT")
                .ok()
                .and_then(|v| v.parse::<i64>().ok());
            let w = match demo {
                Some(t) if (s.start as i64 - t).abs() < 450 => 6000.0,
                Some(_) => 0.0,
                None => s.power_w,
            };
            (s.start as i64, w)
        })
        .collect();
    // Learned correction of the raw physics forecast, when available.
    let mut pv: Vec<(i64, f64)> = pv_raw
        .iter()
        .map(|&(t, w)| (t, solar_cal.map(|c| c.apply(t, w)).unwrap_or(w)))
        .collect();
    let ac_active = forecast.is_some_and(|f| f.ac.is_some());
    let mut load_w = if ac_active {
        st.load.net_w
    } else {
        planning_load_w(st)
    };
    // Plan for more load than forecast (`load_margin_percent`).
    let load_scale = 1.0 + o.load_margin_percent.max(0.0) / 100.0;
    let capacity_wh = if o.capacity_wh > 0.0 {
        o.capacity_wh
    } else if st.battery.capacity_wh > 0.0 {
        st.battery.capacity_wh
    } else {
        15000.0
    };
    let forced_idle: Vec<i64> = prices
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| schedule_slot(policy, *s) == Some(0x00))
        .collect();
    // Charge-to / discharge-to overrides: the host runs them whatever the
    // plan says, so planners that can should plan around them.
    let forced_actions: Vec<(i64, u8)> = prices
        .iter()
        .filter_map(|(s, _)| match schedule_slot(policy, *s) {
            Some(c @ (1..=100 | 129..=255)) => Some((*s, c)),
            _ => None,
        })
        .collect();
    // The reserve the planners plan against. Their discharge floor sits
    // `reserve_margin` below it. With the reserve recharge enabled, dipping
    // below the user reserve only triggers a recharge back up (pure churn:
    // the planner sells the energy below the reserve and the reserve buys
    // it again), so the margin is folded into the planner reserve instead
    // and the plan may not cross below the user reserve at all.
    let floor_percent = if policy.reserve_recharge.enabled {
        policy.reserve_percent + o.reserve_margin_percent
    } else {
        policy.reserve_percent
    }
    .max(policy.absolute_min_percent - o.reserve_margin_percent);
    let max_soc_percent = if balancing { 100.0 } else { o.max_soc_percent };
    let charge_limit_w = f64::from(planning_charge_limit_w(policy, st));
    let discharge_limit_w = f64::from(policy.discharge_limit());
    let self_consumption_w = if o.self_consumption_w > 0.0 {
        o.self_consumption_w
    } else {
        st.policy.self_consumption_w
    };
    // The DP's standby input. While the bleed measurement is still settling
    // (a first sample must not replace the configured hurdle) it is
    // withheld, so the DP keeps `idle_cost_w` as its awake-slot hurdle; a
    // fixed override counts as settled. Greedy and external planners keep
    // the raw value, as before.
    let dp_self_consumption_w = if o.self_consumption_w > 0.0 || st.policy.bleed_settled {
        self_consumption_w
    } else {
        0.0
    };
    let estimated_from = st
        .prices
        .next_slots
        .iter()
        .find(|s| s.estimated)
        .map(|s| s.start as i64)
        .or(profile_estimated_from);
    // Reserved balancing windows (empty unless a provider such as grid
    // rewards is enabled).
    let balancing_windows = ctx.balancing.clone();

    // Only trust a forecast that actually learned something from the
    // history; otherwise both planners fall back to the current load.
    let mut load_series: Vec<(i64, f64)> = match forecast {
        Some(f) if f.learned => prices
            .iter()
            .map(|(s, _)| (*s, f.at(*s) * load_scale))
            .collect(),
        _ => Vec::new(),
    };
    let times: Vec<_> = price_triples
        .iter()
        .chain(&planner_triples)
        .map(|(t, _, _)| *t)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if ac_active {
        if let Some((loads, solar)) = crate::loadforecast::ac_series(
            forecast,
            &times,
            st.load.net_w,
            st.load.net_w - st.pv.power_w,
            load_scale,
            &pv,
        ) {
            load_series = loads;
            pv = solar;
            // Third-party models must not regenerate PV from site/raw weather
            // when a bucket has intentionally selected measured-net fallback.
            pv_raw = pv.clone();
            load_w = load_series
                .iter()
                .find(|(t, _)| *t <= now && now < *t + 900)
                .map(|(_, w)| *w / load_scale)
                .unwrap_or(load_w.max(0.0));
        }
    }

    // DP planner when selected; any failure falls back to greedy, which is
    // always safe to run.
    //
    // External planners (third-party models registered behind a cargo feature,
    // see `planners.rs` and docs/PLANNER_PLUGINS.md): if the configured id is
    // registered but not one of the built-ins, dispatch through the contract.
    // The built-ins keep their inline paths below so behaviour is unchanged.
    if !planner.eq_ignore_ascii_case("greedy")
        && !planner.eq_ignore_ascii_case("dp")
        && (crate::planners::is_registered(planner) || crate::planners::is_sidecar(planner))
    {
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let pin = lce_planner_api::PlannerInput {
            prices: price_triples.clone(),
            pv: pv.clone(),
            load: load_series.clone(),
            // Scaled like the forecast and like the built-ins' load_w, so
            // a plugin gets the load margin on the current load too.
            load_now_w: load_w * load_scale,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w,
            sell_from_battery: o.sell_from_battery,
            pv_routing: o.pv_routing,
            forced_idle: forced_idle.clone(),
            forced: forced_actions.clone(),
            ev_slots,
            balancing: balancing_windows.clone(),
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled {
                policy.sleep.min_slots
            } else {
                0
            },
            idle_cost_w: policy.sleep.doze_pv_w,
            history: ctx
                .history_dir
                .as_deref()
                .map(planner_history)
                .unwrap_or_default(),
            estimated_from,
            pv_raw: pv_raw.clone(),
            site: if ac_active { None } else { ctx.site.clone() },
            state_dir: ctx
                .history_dir
                .as_deref()
                .and_then(|d| planner_state_dir(d, planner)),
            settings: lce_planner_api::resolve_settings(
                &crate::planners::settings_for(planner),
                o.planner_settings.get(planner),
            ),
        };
        let (mut plan, used) = crate::planners::run(planner, &pin);
        overlay_forced(
            &mut plan,
            &forced_actions,
            charge_limit_w,
            discharge_limit_w,
        );
        if !plan.slots.is_empty() {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            let reason = format!("[{}] {}", used, plan.reason);
            return (w, reason, plan);
        }
        // Empty result → fall through to greedy below.
    }
    if planner.eq_ignore_ascii_case("dp") {
        // The car's charge draw is only known live, so only the current slot
        // is marked when it is drawing a meaningful EV load.
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let dp_in = crate::dp::Inputs {
            prices: &planner_triples,
            pv: &pv,
            load: &load_series,
            load_w: load_w * load_scale,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w: dp_self_consumption_w,
            forced_idle: &forced_idle,
            forced: &forced_actions,
            ev_slots: &ev_slots,
            balancing: &balancing_windows,
            sell_from_battery: o.sell_from_battery,
            estimated_from,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled {
                policy.sleep.min_slots
            } else {
                0
            },
            idle_cost_w: policy.sleep.doze_pv_w,
            running_w: ctx.running_w,
        };
        if let Some(plan) = crate::dp::plan(&dp_in) {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            return (w, plan.reason.clone(), plan);
        }
    }

    let inputs = crate::optimizer::Inputs {
        prices: &greedy_prices,
        pv: &pv,
        load: &load_series,
        load_w: load_w * load_scale,
        soc: st.battery.soc_percent,
        capacity_wh, // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses.
        // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses. With the reserve recharge
        // enabled the margin is folded in (see floor_percent above) so the
        // plan never dips below the user reserve.
        reserve_percent: if policy.reserve_recharge.enabled {
            policy.reserve_percent + o.reserve_margin_percent
        } else {
            policy.reserve_percent
        }
        .max(policy.absolute_min_percent - o.reserve_margin_percent),
        reserve_margin_percent: o.reserve_margin_percent,
        max_soc_percent: if balancing { 100.0 } else { o.max_soc_percent },
        charge_limit_w,
        discharge_limit_w: f64::from(policy.discharge_limit()),
        round_trip_eff: o.round_trip_eff,
        min_spread: o.min_spread_eur_kwh,
        self_consumption_w: if o.self_consumption_w > 0.0 {
            o.self_consumption_w
        } else {
            st.policy.self_consumption_w
        },
        // Schedule slots forced to idle are hard constraints: the planner
        // must not spend energy there (charge-to/discharge-to overrides
        // are enforced live per tick instead — they depend on the SOC at
        // the time, which the plan cannot know).
        forced_idle: &forced_idle,
        forced: &forced_actions,
        balancing: &balancing_windows,
        estimated_from,
        sell_from_battery: o.sell_from_battery,
        sleep_min_slots: if policy.sleep.enabled {
            policy.sleep.min_slots
        } else {
            0
        },
        now,
        slot_secs: 900,
    };
    let plan = crate::optimizer::plan(&inputs);
    let mut w = plan.now_power_w;
    // Reserve clamp always wins.
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    (w, plan.reason.clone(), plan)
}

/// The built-in planners simulate the charge-to / discharge-to override
/// slots (`PlannerInput::forced`), and a plugin may. A plugin that ignores them plans
/// its own action there; where that action goes the wrong way, show what the
/// host will really do (full power towards the target). An idle slot is left
/// alone: it is also what a planner shows for a target already reached.
fn overlay_forced(
    plan: &mut crate::optimizer::Plan,
    forced: &[(i64, u8)],
    charge_w: f64,
    discharge_w: f64,
) {
    use crate::optimizer::Intent;
    for s in plan.slots.iter_mut() {
        if let Some((_, c)) = forced.iter().find(|(t, _)| *t == s.start) {
            let up = (1..=100).contains(c);
            let agrees = match s.intent {
                Intent::Idle => true,
                Intent::Charge | Intent::SelfUse => up,
                Intent::Discharge => !up,
                _ => false,
            };
            if agrees {
                continue;
            }
            if up {
                s.intent = crate::optimizer::Intent::Charge;
                s.power_w = charge_w;
            } else {
                s.intent = crate::optimizer::Intent::Discharge;
                s.power_w = -discharge_w;
            }
        }
    }
}

/// Map an override slot code to the action string for `compute_setpoint`.
/// Shared by the table lookup and the `override_default` fallback so both
/// interpret 0x00 / 1..=100 / 101 / 129..=255 identically.
fn action_for_slot(p: &crate::config::PolicyConfig, slot: u8, soc: f64) -> String {
    match slot {
        0x80 => p.mode.clone(), // no override: keep the static mode
        0x00 => "idle".into(),
        1..=100 => if soc < slot as f64 { "charge" } else { "idle" }.into(),
        101 => "selfuse".into(),
        102..=127 => p.mode.clone(), // invalid per spec
        _ => {
            let target = 256 - slot as u32;
            if soc > target as f64 {
                "discharge"
            } else {
                "idle"
            }
            .into()
        }
    }
}

/// Compute the desired battery power setpoint in watts (+ = charge).
/// Returns (setpoint, human-readable reason).
#[cfg(test)]
pub fn compute_setpoint(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String) {
    let (w, reason, _) = compute_setpoint_balanced(p, st, 0, None);
    (w, reason)
}

/// `compute_setpoint` with the within-slot balancing applied to the
/// cover-the-house action. `now = 0` leaves the balancing out.
/// `compute_setpoint` with the within-slot balancing applied to the
/// cover-the-house action. `now = 0` leaves the balancing out. With a
/// `follower`, the house-following actions (discharge while selling is off,
/// cover the house) approach the house in the follower's steps instead of
/// setting the direct estimate — so a replan inside a slot does not jump the
/// setpoint.
fn compute_setpoint_balanced(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now: u64,
    mut follower: Option<&mut HouseFollower>,
) -> (i32, String, Balance) {
    let soc = st.battery.soc_percent;
    let mut balance = Balance::default();

    // Resolve the effective action: override slot beats the static mode.
    let mut action = p.mode.clone();
    let mut slot_note = String::new();
    if !p.override_slots.is_empty() {
        let (h, m) = local_hour_min();
        let idx = ((h * 60 + m) / 15) as usize;
        if idx < p.override_slots.len() {
            let slot = p.override_slots[idx];
            slot_note = format!(" slot[{idx}]={slot:#04x};");
            match slot {
                // 0x80 = "no override". In auto mode this falls back to the
                // configured override_default (idle or cover-the-house);
                // otherwise the static mode decides.
                0x80 => {
                    if p.mode == "auto" && p.override_default != 0x80 {
                        action = action_for_slot(p, p.override_default, soc);
                    }
                }
                0x00 => action = "idle".into(),
                1..=100 => {
                    action = if soc < slot as f64 {
                        "charge".into()
                    } else {
                        "idle".into()
                    };
                }
                // 101 = "cover the house" (local extension, outside the
                // vendor's 1..=100/129..=255 space): discharge what the
                // house imports, store a PV export — grid net toward 0.
                101 => action = "selfuse".into(),
                102..=127 => {} // invalid per spec: keep mode
                _ => {
                    let target = 256 - slot as u32;
                    action = if soc > target as f64 {
                        "discharge".into()
                    } else {
                        "idle".into()
                    };
                }
            }
        }
    } else if p.mode == "auto" && p.override_default != 0x80 {
        // Empty table in auto: the configured default (e.g. cover the house)
        // instead of idling. This is what lets a controller hand back to
        // "cover the house" without a daily 96-slot table.
        action = action_for_slot(p, p.override_default, soc);
    }

    // An action that does not follow the house ends the following run.
    if !matches!(action.as_str(), "discharge" | "selfuse") {
        if let Some(f) = follower.as_deref_mut() {
            f.reset();
        }
    }
    let mut w: i32 = match action.as_str() {
        "charge" => {
            if soc >= p.override_high as f64 {
                0
            } else {
                p.charge_limit()
            }
        }
        "discharge" => {
            if soc <= discharge_floor(p) {
                if let Some(f) = follower.as_deref_mut() {
                    f.reset();
                }
                0
            } else if let Some(f) = follower.as_deref_mut().filter(|_| covers_house(None, p)) {
                // A following discharge: approach the house in the
                // follower's steps instead of firing the full limit (which
                // exports, since the house is what the DP planned to cover).
                let est = follow_house(crate::optimizer::Intent::Discharge, 0, None, p, st).min(0);
                let w = f.step(
                    crate::telemetry::now_unix() as i64,
                    est,
                    control_grid_w(st),
                    -p.discharge_limit(),
                    0,
                );
                balance.aim = true;
                w
            } else {
                -p.discharge_limit()
            }
        }
        "selfuse" => {
            // Cover only the house's own demand. grid.net_w already includes
            // the battery's current power, so subtracting battery.power_w
            // gives the house load independent of what the battery is doing —
            // otherwise the setpoint feeds back on itself and oscillates
            // (swinging between −limit and 0, or sitting near half).
            //   house = grid.net_w − battery.power_w   (+ = import)
            // To reach 0 W at the grid the battery must supply `house`:
            //   battery_power = −house = battery.power_w − grid.net_w
            let house = st.grid.net_w - st.battery.power_w;
            let want = -house.round() as i32;
            let (lo, hi) = (-p.discharge_limit(), p.charge_limit());
            let plain = match follower {
                Some(f) => f.step(
                    crate::telemetry::now_unix() as i64,
                    want.clamp(lo, hi),
                    control_grid_w(st),
                    lo,
                    hi,
                ),
                None => want.clamp(lo, hi),
            };
            let offset = if now > 0 {
                slot_balance_w(&p.slot_balance, &st.meter, now)
            } else {
                0
            };
            let w = (plain + offset).clamp(lo, hi);
            balance = Balance {
                aim: true,
                offset_w: w - plain,
            };
            w
        }
        "idle" => 0,
        _ => 0, // auto handled by caller
    };

    let before_clamps = w;
    // Reserve clamp applies to any discharge.
    if w < 0 && soc <= discharge_floor(p) {
        w = 0;
    }
    // The high-SOC clamp applies to any charging action.
    if w > 0 && soc >= p.override_high as f64 {
        w = 0;
    }
    // Basic anti-reflux: exporting more than grid_limit while discharging
    // -> reduce discharge by the excess.
    if w < 0 && p.grid_limit_w > 0 {
        let export = st.grid.export_w;
        if export > p.grid_limit_w as f64 {
            let excess = (export - p.grid_limit_w as f64) as i32;
            w = (w + excess).min(0);
        }
    }
    if w != before_clamps {
        balance = Balance::default();
    }
    (
        w,
        format!("mode={action};{slot_note} soc={soc:.1}%"),
        balance,
    )
}

pub(crate) fn local_hour_min() -> (u32, u32) {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour as u32, tm.tm_min as u32)
    }
}

/// Local hour (0..23) of a UNIX timestamp, for hourly grid tariffs.
pub fn local_hour(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour.clamp(0, 23) as usize
    }
}

/// Local quarter of day (0..95) of a UNIX timestamp, on the same clock as
/// `local_hour` (so a profile hour and its tariff hour agree).
pub fn local_quarter(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour.clamp(0, 23) as usize) * 4 + (tm.tm_min as usize) / 15
    }
}

/// Price-profile planning for the DP horizon (`profile` is the median spot
/// price in EUR/kWh per local quarter, 96 entries).
///
/// 1. Unpublished quarters of the horizon (the mirrored-curve tail) get the
///    profile's value for their quarter of the day, instead of repeating
///    today's curve. A median of recent days tracks the usual daily shape;
///    the mirror repeats whatever today happened to do.
/// 2. Up to `extend_slots` quarters beyond the last known price are planned
///    from the same profile, shifted so the extension's mean price equals the
///    known horizon's mean. The DP can then hold a charge for a cheaper day
///    after tomorrow: its end-of-horizon credit still values stored energy at
///    the mean import price, but the shape of the extension decides *when*
///    that energy is bought.
///
/// 3. With a price forecast (`forecast`: hour start and spot EUR/kWh, from
///    `prices.forecast`, off by default) every unpublished quarter it covers
///    takes the forecast's price instead, in the horizon and in the
///    extension; the profiles fill what it does not cover.
///
/// `quarter_of` maps a slot start to its local quarter (injected so tests can
/// pin the clock). Returns the triples and the first extension slot's start —
/// its prices are estimates and must be flagged as such.
#[allow(clippy::too_many_arguments)]
fn profile_price_triples(
    mut triples: Vec<(i64, f64, f64)>,
    estimated: &[bool],
    profile: &[f64],
    day_after: &[f64],
    forecast: &[(i64, f64)],
    tariff: &crate::tariff::TariffConfig,
    extend_slots: usize,
    quarter_of: impl Fn(i64) -> usize,
) -> (Vec<(i64, f64, f64)>, Option<i64>) {
    let has_profile = profile.len() == 96;
    if (!has_profile && forecast.is_empty()) || triples.is_empty() {
        return (triples, None);
    }
    // A price forecast (`prices.forecast`, off by default) comes first for
    // every unpublished quarter it covers; the profiles fill the rest.
    let forecast_at = |start: i64| crate::price_forecast::spot_at(forecast, start);
    let priced = |spot: f64, q: usize| {
        (
            tariff.import_price_at(spot, Some(q / 4)),
            tariff.export_price(spot),
        )
    };
    for (k, (start, imp, exp)) in triples.iter_mut().enumerate() {
        if !estimated.get(k).copied().unwrap_or(false) {
            continue;
        }
        let q = quarter_of(*start);
        if q >= 96 {
            continue;
        }
        let Some(spot) = forecast_at(*start).or(has_profile.then(|| profile[q])) else {
            continue;
        };
        (*imp, *exp) = priced(spot, q);
    }
    let first_ext = match triples.last() {
        Some(&(start, ..)) => start + 900,
        None => return (triples, None),
    };
    if extend_slots > 0 {
        // Optimal (dp) and Quick (greedy) extend the horizon with the rolling
        // day-after profile, so a far day stays near the recent median. When
        // it is not present (too few cached days, or a planner we leave as it
        // was) fall back to the level-adjusted profile: mean(known horizon) -
        // mean(raw profile), applied to both price directions, so the
        // extension neither inflates nor deflates carried energy.
        if day_after.len() == 96 {
            // Only calculate up to 2 days into the future. The first
            // extension slot lands on the day after tomorrow, so the
            // rolling day-after fills at most the rest of that local day —
            // a configured longer `price_extend_hours` does not push the
            // estimate into a third day. A forecast is not a guess from the
            // past, so where it reaches further the extension follows it,
            // up to `extend_slots`.
            let first_q = quarter_of(first_ext).min(95);
            let cap = 96 - first_q;
            for k in 0..extend_slots {
                let start = first_ext + k as i64 * 900;
                let q = quarter_of(start).min(95);
                let spot = match forecast_at(start) {
                    Some(spot) => spot,
                    None if k < cap => day_after[q],
                    None => break,
                };
                let (imp, exp) = priced(spot, q);
                triples.push((start, imp, exp));
            }
            return (triples, Some(first_ext));
        }
        if !has_profile {
            // Forecast only (too few cached days for a profile): extend as
            // far as it reaches.
            let before = triples.len();
            for k in 0..extend_slots {
                let start = first_ext + k as i64 * 900;
                let Some(spot) = forecast_at(start) else {
                    break;
                };
                let (imp, exp) = priced(spot, quarter_of(start).min(95));
                triples.push((start, imp, exp));
            }
            let extended = triples.len() > before;
            return (triples, extended.then_some(first_ext));
        }
        let n = triples.len() as f64;
        let mean_imp = triples.iter().map(|(_, i, _)| i).sum::<f64>() / n;
        let mean_exp = triples.iter().map(|(_, _, e)| e).sum::<f64>() / n;
        let prof_imp = profile.iter().sum::<f64>() / 96.0;
        let shift_imp = mean_imp - prof_imp;
        let shift_exp = mean_exp - prof_imp;
        for k in 0..extend_slots {
            let start = first_ext + k as i64 * 900;
            let q = quarter_of(start).min(95);
            if let Some(spot) = forecast_at(start) {
                let (imp, exp) = priced(spot, q);
                triples.push((start, imp, exp));
                continue;
            }
            let spot = profile[q];
            triples.push((
                start,
                tariff.import_price_at(spot + shift_imp, Some(q / 4)),
                tariff.export_price(spot + shift_exp),
            ));
        }
        return (triples, Some(first_ext));
    }
    (triples, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::State;

    #[test]
    fn the_split_stands_down_only_while_exporting_beyond_the_house() {
        // Charging and grid-near-zero discharges keep the split.
        assert!(!export_stands_down_split(3000, 150.0));
        assert!(!export_stands_down_split(-300, 80.0), "covering the house");
        assert!(
            !export_stands_down_split(-300, -120.0),
            "meter noise at the zero"
        );
        // Selling at full power: the battery exports far beyond the house.
        assert!(export_stands_down_split(-10000, -7800.0));
        assert!(export_stands_down_split(-500, -600.0));
        // Importing again brings it back.
        assert!(!export_stands_down_split(-10000, 400.0));
    }

    fn cfg_with(mode: &str) -> PolicyConfig {
        PolicyConfig {
            mode: mode.into(),
            charge_limit_w: 2000,
            discharge_limit_w: 1500,
            reserve_percent: 20.0,
            ..Default::default()
        }
    }

    fn state_with_soc(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s
    }

    #[test]
    fn profile_fills_unpublished_quarters_and_extends_the_horizon() {
        let tariff = crate::tariff::TariffConfig::default();
        // A whole number of days: quarter k of the local day has index k.
        let day = 86_400 * 19_000;
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        // 16 published quarters, then 8 the day-ahead has not published yet.
        let triples: Vec<(i64, f64, f64)> = (0..24)
            .map(|k| (day + k * 900, 0.10 + k as f64 * 0.01, 0.05))
            .collect();
        let estimated: Vec<bool> = (0..24).map(|k| k >= 16).collect();
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();

        let (out, first_ext) =
            profile_price_triples(triples, &estimated, &profile, &[], &[], &tariff, 8, q_of);
        assert_eq!(out.len(), 32);
        assert_eq!(first_ext, Some(day + 24 * 900));
        // Published quarters keep their prices.
        assert_eq!(out[0], (day, 0.10, 0.05));
        assert_eq!(out[15], (day + 15 * 900, 0.10 + 15.0 * 0.01, 0.05));
        // Unpublished quarters take the profile's price for their quarter.
        for (k, row) in out.iter().enumerate().take(24).skip(16) {
            let q = q_of(day + k as i64 * 900);
            assert_eq!(
                row,
                &(day + k as i64 * 900, 0.01 * q as f64, 0.01 * q as f64)
            );
        }
        // The extension is the level-adjusted profile: its mean equals the
        // known horizon's mean *after* the substitution above, so the
        // end-of-horizon value of stored energy is unchanged and only the
        // extension's shape moves the plan.
        let known_mean = ((0..16).map(|k| 0.10 + k as f64 * 0.01).sum::<f64>()
            + (16..24).map(|k| 0.01 * k as f64).sum::<f64>())
            / 24.0;
        let prof_mean = (0..96).map(|q| 0.01 * q as f64).sum::<f64>() / 96.0;
        let shift_imp = known_mean - prof_mean;
        // The substitution replaced the estimated quarters' export prices with
        // profile-derived ones too, so the export mean accounts for them.
        let known_mean_exp = (16.0 * 0.05 + (16..24).map(|k| 0.01 * k as f64).sum::<f64>()) / 24.0;
        let shift_exp = known_mean_exp - prof_mean;
        for k in 0..8 {
            let q = q_of(day + (24 + k) as i64 * 900);
            let (imp, exp) = (out[24 + k].1, out[24 + k].2);
            assert!(
                (imp - (0.01 * q as f64 + shift_imp)).abs() < 1e-9,
                "imp {imp}"
            );
            assert!(
                (exp - (0.01 * q as f64 + shift_exp)).abs() < 1e-9,
                "exp {exp}"
            );
        }
    }

    #[test]
    fn profile_off_means_unchanged_triples() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let triples = vec![(1000, 0.10, 0.05), (1900, 0.20, 0.05)];
        let estimated = vec![false, true];
        // Wrong profile length (feature off or not warmed up) → untouched.
        let (out, ext) = profile_price_triples(
            triples.clone(),
            &estimated,
            &[0.1; 10],
            &[],
            &[],
            &tariff,
            8,
            q_of,
        );
        assert_eq!(out, triples);
        assert_eq!(ext, None);
        // Substitution without extension leaves the length alone too.
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();
        let (out, ext) =
            profile_price_triples(triples, &estimated, &profile, &[], &[], &tariff, 0, q_of);
        assert_eq!(out.len(), 2);
        assert_eq!(ext, None);
        assert_eq!(out[1].1, profile[q_of(1900)]);
    }

    #[test]
    fn day_after_extension_uses_the_rolling_profile() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 100 * 86_400;
        // One real slot then one estimated (tomorrow) slot.
        let triples = vec![(day, 0.10, 0.05), (day + 900, 0.30, 0.05)];
        let estimated = vec![false, true];
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();
        // A day-after profile clearly distinct from the median profile.
        let day_after: Vec<f64> = (0..96).map(|q| 0.02 * q as f64).collect();
        let (out, ext) = profile_price_triples(
            triples,
            &estimated,
            &profile,
            &day_after,
            &[],
            &tariff,
            4,
            q_of,
        );
        // Estimated tomorrow quarter is still the raw median profile (rule 1
        // is untouched); only the far extension switches to the rolling shape.
        assert!(
            (out[1].1 - profile[q_of(day + 900)]).abs() < 1e-9,
            "{}",
            out[1].1
        );
        assert_eq!(ext, Some(day + 2 * 900));
        // The four extension slots use day_after[q] with NO horizon-mean shift.
        for k in 0..4 {
            let q = q_of(day + (2 + k) as i64 * 900);
            assert!(
                (out[2 + k].1 - day_after[q]).abs() < 1e-9,
                "imp {}",
                out[2 + k].1
            );
            assert!(
                (out[2 + k].2 - day_after[q]).abs() < 1e-9,
                "exp {}",
                out[2 + k].2
            );
        }
    }

    #[test]
    fn day_after_extension_capped_at_the_end_of_the_far_day() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 300 * 86_400;
        // The last known slot sits mid-local-day, so the first extension
        // slot is at local quarter 41 and the two-days-ahead cap is 96-41.
        let triples = vec![(day + 39 * 900, 0.10, 0.05), (day + 40 * 900, 0.30, 0.05)];
        let estimated = vec![false, true];
        let profile: Vec<f64> = vec![0.1; 96];
        let day_after: Vec<f64> = vec![0.2; 96];
        let (out, ext) = profile_price_triples(
            triples,
            &estimated,
            &profile,
            &day_after,
            &[],
            &tariff,
            200,
            q_of,
        );
        assert_eq!(ext, Some(day + 41 * 900));
        // Stops at the end of that local day (quarters 41..=95), not 200.
        assert_eq!(out.len(), 2 + (96 - 41));
        assert_eq!(q_of(out[out.len() - 1].0), 95);
    }

    #[test]
    fn a_price_forecast_replaces_the_profiles_where_it_reaches() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 300 * 86_400;
        // Known until local quarter 40; the last two quarters are the
        // mirrored (estimated) tail. The forecast covers the hour of
        // quarters 40..=43 and all of the next day, but not the hours
        // between.
        let triples = vec![
            (day + 38 * 900, 0.10, 0.05),
            (day + 39 * 900, 0.30, 0.05),
            (day + 40 * 900, 0.30, 0.05),
        ];
        let estimated = vec![false, true, true];
        let profile: Vec<f64> = vec![0.10; 96];
        let day_after: Vec<f64> = vec![0.20; 96];
        let mut forecast: Vec<(i64, f64)> = vec![(day + 10 * 3600, 0.50)];
        forecast.extend((0..24).map(|h| (day + 86_400 + h * 3600, 0.70)));
        let (out, ext) = profile_price_triples(
            triples, &estimated, &profile, &day_after, &forecast, &tariff, 300, q_of,
        );
        let spot = |want: f64| tariff.export_price(want);
        // Published quarter untouched; an estimated quarter outside the
        // forecast keeps the profile; one inside it takes the forecast.
        assert_eq!(out[0], (day + 38 * 900, 0.10, 0.05));
        assert!((out[1].2 - spot(0.10)).abs() < 1e-9, "{:?}", out[1]);
        assert!((out[2].2 - spot(0.50)).abs() < 1e-9, "{:?}", out[2]);
        assert_eq!(ext, Some(day + 41 * 900));
        // Extension: the rest of the forecast hour, then the day-after
        // profile to the end of that day, then the forecast again for the
        // whole next day, which the profile alone would not reach.
        let at = |start: i64| out.iter().find(|t| t.0 == start).map(|t| t.2);
        assert_eq!(at(day + 43 * 900), Some(spot(0.50)));
        assert_eq!(at(day + 44 * 900), Some(spot(0.20)));
        assert_eq!(at(day + 95 * 900), Some(spot(0.20)));
        assert_eq!(at(day + 96 * 900), Some(spot(0.70)));
        assert_eq!(at(day + 191 * 900), Some(spot(0.70)));
        // It ends where the forecast does, not at `extend_slots`.
        assert_eq!(out.last().unwrap().0, day + 191 * 900);
        assert_eq!(out.len(), 3 + (192 - 41));
        // The import side goes through the tariff like any other spot price.
        assert!(
            (out[2].1 - tariff.import_price_at(0.50, Some(10))).abs() < 1e-9,
            "{:?}",
            out[2]
        );
    }

    #[test]
    fn a_price_forecast_works_without_a_profile_and_empty_changes_nothing() {
        let tariff = crate::tariff::TariffConfig::default();
        let q_of = |ts: i64| (ts.rem_euclid(86_400) / 900) as usize;
        let day = 300 * 86_400;
        let triples = vec![(day, 0.10, 0.05), (day + 900, 0.30, 0.05)];
        let estimated = vec![false, true];
        // A new unit: no cached days yet, so no profile, but a forecast.
        let forecast: Vec<(i64, f64)> = (0..3).map(|h| (day + h * 3600, 0.40)).collect();
        let (out, ext) = profile_price_triples(
            triples.clone(),
            &estimated,
            &[],
            &[],
            &forecast,
            &tariff,
            96,
            q_of,
        );
        assert_eq!(out[0], triples[0]);
        assert!((out[1].2 - tariff.export_price(0.40)).abs() < 1e-9);
        assert_eq!(ext, Some(day + 2 * 900));
        assert_eq!(
            out.last().unwrap().0,
            day + 11 * 900,
            "three forecast hours"
        );
        // No forecast for the tail and no profile: the tail stays as it was
        // and nothing is appended.
        let late: Vec<(i64, f64)> = vec![(day + 86_400, 0.40)];
        let (out, ext) = profile_price_triples(
            triples.clone(),
            &estimated,
            &[],
            &[],
            &late,
            &tariff,
            96,
            q_of,
        );
        assert_eq!(out, triples);
        assert_eq!(ext, None);
        // Off (the default): exactly the result without the argument.
        let profile: Vec<f64> = (0..96).map(|q| 0.01 * q as f64).collect();
        let day_after: Vec<f64> = vec![0.2; 96];
        let with_empty = profile_price_triples(
            triples.clone(),
            &estimated,
            &profile,
            &day_after,
            &[],
            &tariff,
            200,
            q_of,
        );
        assert_eq!(with_empty.0.len(), 2 + (96 - 2));
        assert!((with_empty.0[1].2 - tariff.export_price(profile[1])).abs() < 1e-9);
    }

    #[test]
    fn planner_history_and_state_dir_come_from_the_history_dir() {
        let _guard = crate::acsolar::test_guard();
        let dir = std::env::temp_dir().join(format!("lce-planner-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!(
                "{{\"t\":{},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}\n",
                t
            ),
        )
        .unwrap();
        let h = planner_history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].load, 400.0);
        let sd = planner_state_dir(&dir, "http://127.0.0.1:8099").unwrap();
        assert!(sd.ends_with("http___127_0_0_1_8099"), "{sd}");
        assert!(std::path::Path::new(&sd).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn site_is_only_offered_with_pv_configured() {
        let mut s = crate::config::SolarConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(site_of(&s).is_none());
        s.enabled = true;
        let site = site_of(&s).unwrap();
        assert_eq!(site.latitude, s.latitude);
        assert_eq!(
            site.pv_strings.len(),
            s.strings.iter().filter(|x| x.kwp() > 0.0).count()
        );
    }

    #[test]
    fn plain_summary_translates_the_reason() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        let s = state_with_battery(50.0);
        // optimize intents
        let sum = plain_summary(
            &c,
            &s,
            2000,
            "optimize: soc=50% ...",
            Some((Intent::Charge, 0.05)),
        );
        assert!(
            sum.contains("charging") && sum.contains("cheap") && sum.contains("0.05"),
            "{sum}"
        );
        let sum = plain_summary(
            &c,
            &s,
            -1500,
            "optimize: ...",
            Some((Intent::Discharge, 0.42)),
        );
        assert!(sum.contains("expensive") && sum.contains("0.42"), "{sum}");
        let sum = plain_summary(&c, &s, 200, "optimize: ...", Some((Intent::Hold, 0.10)));
        assert!(sum.contains("standby drain"), "{sum}");
        // discharge planned but clamped at the floor
        let sum = plain_summary(&c, &s, 0, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("paused"), "{sum}");
        // schedule override beats the mode
        let sum = plain_summary(
            &c,
            &s,
            2000,
            "schedule override: charge to 80% (soc 50%)",
            None,
        );
        assert!(sum.contains("schedule") && sum.contains("80%"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "schedule override: idle", None);
        assert!(sum.contains("idle"), "{sum}");
        // absolute-min defence and watchdog
        let sum = plain_summary(
            &c,
            &s,
            200,
            "absolute-min defence: soc=19.0% <= 20%, hold +200W (was: idle)",
            None,
        );
        assert!(sum.contains("protected minimum"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "watchdog: stale telemetry", None);
        assert!(sum.contains("Safety stop"), "{sum}");
        // plain modes
        c.mode = "auto".into();
        assert!(plain_summary(&c, &s, 0, "mode=auto; soc=50.0%", None).contains("not steering"));
        c.mode = "idle".into();
        assert!(plain_summary(&c, &s, 0, "mode=idle; soc=50.0%", None)
            .contains("neither charging nor discharging"));
        c.mode = "charge".into();
        assert!(plain_summary(&c, &s, 2000, "mode=charge; soc=50.0%", None).contains("72%"));
    }

    #[test]
    fn modes() {
        assert_eq!(
            compute_setpoint(&cfg_with("idle"), &state_with_soc(50.0)).0,
            0
        );
        assert_eq!(
            compute_setpoint(&cfg_with("charge"), &state_with_soc(50.0)).0,
            2000
        );
        assert_eq!(
            compute_setpoint(&cfg_with("discharge"), &state_with_soc(50.0)).0,
            -1500
        );
    }

    #[test]
    fn reserve_and_high_clamps() {
        assert_eq!(
            compute_setpoint(&cfg_with("discharge"), &state_with_soc(15.0)).0,
            0
        );
        assert_eq!(
            compute_setpoint(&cfg_with("charge"), &state_with_soc(80.0)).0,
            0
        ); // high=72
    }

    #[test]
    fn override_slots() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![0x80; 96];
        // force slot 0 by testing the slot logic via a full-day table:
        c.override_slots[0] = 60; // charge when soc < 60
                                  // slot index depends on local time; test all slots instead:
        c.override_slots = vec![60; 96];
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 2000);
        assert_eq!(compute_setpoint(&c, &state_with_soc(70.0)).0, 0);
        c.override_slots = vec![(256u16 - 30) as u8; 96]; // discharge when soc > 30
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, -1500);
        assert_eq!(compute_setpoint(&c, &state_with_soc(25.0)).0, 0);
        c.override_slots = vec![0x00; 96]; // idle
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 0);
    }

    #[test]
    fn anti_reflux() {
        let mut c = cfg_with("discharge");
        c.grid_limit_w = 500;
        let mut s = state_with_soc(50.0);
        s.grid.export_w = 1200.0;
        // excess 700 reduces discharge 1500 -> 800
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        s.grid.export_w = 200.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
    }

    fn state_with_battery(soc: f64) -> State {
        let mut s = state_with_soc(soc);
        s.battery.modules = 3;
        s.battery.capacity_wh = 15000.0;
        s
    }

    #[test]
    fn absolute_min_defends_with_hold() {
        let c = cfg_with("idle"); // absolute_min defaults to 10
                                  // Below the floor an idle setpoint becomes a hold at the measured bleed.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 0, "idle".into());
        assert_eq!(w, 170);
        assert!(r.contains("absolute-min defence"), "{r}");
        // A discharge setpoint is raised too (clamp zeroes it, defence holds).
        let (w, _) = defend_absolute_min(
            &c,
            &state_with_battery(8.0),
            170.0,
            -1500,
            "discharge".into(),
        );
        assert_eq!(w, 170);
        // Between absolute min (10) and the reserve (15) only the reserve
        // applies: no defence hold.
        assert_eq!(
            defend_absolute_min(&c, &state_with_battery(12.0), 170.0, 0, "idle".into()).0,
            0
        );
        // Bleed not yet measured: conservative fallback.
        assert_eq!(
            defend_absolute_min(&c, &state_with_battery(8.0), 0.0, 0, "idle".into()).0,
            200
        );
        // Config override beats the EMA.
        let mut c2 = cfg_with("idle");
        c2.optimizer.self_consumption_w = 250.0;
        assert_eq!(
            defend_absolute_min(&c2, &state_with_battery(8.0), 170.0, 0, "idle".into()).0,
            250
        );
    }

    /// absolute_min 10, margin 1, charge cap 2000, 15 kWh.
    fn recharge_cfg() -> PolicyConfig {
        PolicyConfig {
            emergency_charge_enabled: true,
            ..cfg_with("idle")
        }
    }

    #[test]
    fn emergency_recharge_starts_at_the_floor_and_runs_to_the_target() {
        let c = recharge_cfg();
        assert!(!recharge_wanted(false, &c, &state_with_battery(10.5)));
        assert!(!recharge_wanted(false, &c, &state_with_battery(11.0)));
        assert!(recharge_wanted(false, &c, &state_with_battery(10.0)));
        assert!(recharge_wanted(true, &c, &state_with_battery(10.5)));
        assert!(!recharge_wanted(true, &c, &state_with_battery(11.0)));
    }

    #[test]
    fn emergency_recharge_is_opt_in_and_needs_battery_data() {
        let off = cfg_with("idle");
        assert!(!recharge_wanted(true, &off, &state_with_battery(6.0)));
        assert!(!recharge_wanted(
            false,
            &recharge_cfg(),
            &state_with_soc(0.0)
        ));
        let no_floor = PolicyConfig {
            absolute_min_percent: 0.0,
            ..recharge_cfg()
        };
        assert!(!recharge_wanted(false, &no_floor, &state_with_battery(0.0)));
    }

    #[test]
    fn emergency_recharge_raises_small_setpoints_and_keeps_larger_ones() {
        let c = recharge_cfg();
        let low = state_with_battery(6.0);
        for wanted in [-1500, 0, 900] {
            let (w, r) = emergency_recharge(&c, &low, 170.0, wanted, "plan".into());
            assert_eq!(w, c.charge_limit_w);
            assert!(r.starts_with("absolute-min emergency recharge"), "{r}");
        }
        let (w, r) = emergency_recharge(&c, &low, 170.0, 3500, "charge".into());
        assert_eq!((w, r.as_str()), (3500, "charge"));
    }

    #[test]
    fn emergency_recharge_step_always_exceeds_the_bleed() {
        // 0.1 % of 15 kWh = 15 Wh = 60 W over a slot, plus the 170 W bleed.
        let (w, _) = emergency_recharge(
            &recharge_cfg(),
            &state_with_battery(10.9),
            170.0,
            0,
            "idle".into(),
        );
        assert!((230..=231).contains(&w), "w={w}");
    }

    #[test]
    fn absolute_min_leaves_charge_and_above_floor_alone() {
        let c = cfg_with("idle");
        // Charging setpoints pass through untouched.
        let (w, r) =
            defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 3000, "charge".into());
        assert_eq!((w, r.as_str()), (3000, "charge"));
        // Above the floor nothing changes.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(50.0), 170.0, 0, "idle".into());
        assert_eq!((w, r.as_str()), (0, "idle"));
        // No battery data: never invent a hold.
        let (w, _) = defend_absolute_min(&c, &state_with_soc(0.0), 170.0, 0, "idle".into());
        assert_eq!(w, 0);
        // Floor 0 disables the defence.
        let mut c3 = cfg_with("idle");
        c3.absolute_min_percent = 0.0;
        assert_eq!(
            defend_absolute_min(&c3, &state_with_battery(0.0), 170.0, 0, "idle".into()).0,
            0
        );
    }

    #[test]
    fn discharge_floor_is_the_higher_of_reserve_and_absolute_min() {
        let mut c = cfg_with("discharge");
        c.reserve_percent = 5.0; // absolute_min stays 10 -> floor 10
        assert_eq!(compute_setpoint(&c, &state_with_soc(8.0)).0, 0);
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, -1500);
        c.reserve_percent = 20.0; // reserve above absolute_min still wins
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, 0);
    }

    #[test]
    fn schedule_slot_lookup() {
        let p = |slots: Vec<u8>| {
            let mut c = cfg_with("optimize");
            c.override_slots = slots;
            c
        };
        assert_eq!(schedule_slot(&p(vec![]), 1_000_000), None);
        assert_eq!(schedule_slot(&p(vec![0x80; 96]), 1_000_000), None);
        // All-idle table matches at any time of day.
        assert_eq!(schedule_slot(&p(vec![0x00; 96]), 1_000_000), Some(0x00));
        assert_eq!(schedule_slot(&p(vec![60u8; 96]), 1_000_000), Some(60));
    }

    #[test]
    fn one_shot_override_expires() {
        let mut c = cfg_with("optimize");
        c.override_slots = vec![60u8; 96];
        c.override_until = 2_000_000;
        // Before the deadline the table applies ...
        assert_eq!(schedule_slot(&c, 1_999_999), Some(60));
        // ... at and after it the table is inert ...
        assert_eq!(schedule_slot(&c, 2_000_000), None);
        assert_eq!(schedule_slot(&c, 3_000_000), None);
        // ... unless it is marked repeating, which ignores the deadline.
        c.override_repeat = true;
        assert_eq!(schedule_slot(&c, 3_000_000), Some(60));
    }

    #[test]
    fn full_charge_window_cycle() {
        let day = 86_400i64;
        // Disabled: never active, never stamps.
        assert_eq!(full_charge_window(0, 0, 1_000_000, 50.0), (false, false));
        // First ever tick: stamp "now" so counting starts, no balancing yet.
        assert_eq!(full_charge_window(14, 0, 1_000_000, 50.0), (false, true));
        let last = 1_000_000;
        // Before the interval is over: idle.
        assert_eq!(
            full_charge_window(14, last, last + 13 * day, 50.0),
            (false, false)
        );
        // Window open: active, no stamp.
        assert_eq!(
            full_charge_window(14, last, last + 14 * day, 96.0),
            (true, false)
        );
        assert_eq!(
            full_charge_window(14, last, last + 14 * day + day - 1, 96.0),
            (true, false)
        );
        // Target reached inside the window: close and stamp.
        assert_eq!(
            full_charge_window(14, last, last + 14 * day + 3600, 99.0),
            (false, true)
        );
        // 24 h over without reaching the target: close and stamp anyway.
        assert_eq!(
            full_charge_window(14, last, last + 15 * day, 97.5),
            (false, true)
        );
        // After the stamp the cycle restarts from the new last.
        assert_eq!(
            full_charge_window(14, last + 15 * day, last + 15 * day + day, 96.0),
            (false, false)
        );
    }

    #[test]
    fn selfuse_slot_covers_the_house() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(50.0);
        // Importing: discharge what the house draws.
        s.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        // Exporting (PV surplus): store it.
        s.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &s).0, 600);
        // Clamped by the discharge limit ...
        s.grid.net_w = 5000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
        // ... by the reserve ...
        let mut low = state_with_soc(15.0);
        low.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &low).0, 0);
        // ... and by the high-SOC clamp (default override_high = 72).
        let mut full = state_with_soc(80.0);
        full.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &full).0, 0);
        // 102 stays invalid per spec: the mode (auto) is kept, w = 0 here.
        c.override_slots = vec![102u8; 96];
        let mut s2 = state_with_soc(50.0);
        s2.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s2).0, 0);
    }

    #[test]
    fn ev_fuse_assist_covers_spikes_during_charging() {
        let mut c = cfg_with("optimize");
        c.ev_fuse_assist = true;
        c.fuse_guard.enabled = true;
        c.fuse_guard.main_fuse_a = 16;
        c.fuse_guard.limit_percent = 80;
        c.discharge_limit_w = 10000;
        let mut s = state_with_soc(60.0);
        s.meter.voltage_v = [230.0, 230.0, 230.0];
        s.ev.charging_w = 8000.0;
        // Budget = 16 A * 80 % * 3 * 230 V = 8832 W. Grid 12000 -> excess 3168 W.
        s.grid.net_w = 12000.0;
        assert_eq!(ev_fuse_assist(&c, &s), 3168);
        // Under budget -> no assist.
        s.grid.net_w = 8000.0;
        assert_eq!(ev_fuse_assist(&c, &s), 0);
        // Not charging -> no assist even over budget.
        s.grid.net_w = 12000.0;
        s.ev.charging_w = 0.0;
        assert_eq!(ev_fuse_assist(&c, &s), 0);
    }

    fn balance_cfg() -> crate::config::SlotBalanceConfig {
        crate::config::SlotBalanceConfig {
            enabled: true,
            ..Default::default()
        }
    }

    /// Meter state `elapsed` seconds into a slot with `net_wh` so far.
    fn meter_in_slot(elapsed: u64, net_wh: f64) -> (crate::telemetry::MeterState, u64) {
        let start = 1_800_000_000u64;
        let now = start + elapsed;
        let m = crate::telemetry::MeterState {
            available: true,
            updated_at: now,
            slot_start: start as i64,
            slot_net_wh: net_wh,
            ..Default::default()
        };
        (m, now)
    }

    #[test]
    fn slot_balance_spreads_the_net_over_the_time_left() {
        let c = balance_cfg();
        // 50 Wh bought, 7.5 min left: 400 W more discharge.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -400);
        // 20 Wh sold, 10 min left: 120 W less discharge.
        let (m, now) = meter_in_slot(300, -20.0);
        assert_eq!(slot_balance_w(&c, &m, now), 120);
        // Capped.
        let (m, now) = meter_in_slot(840, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -1000);
        let (m, now) = meter_in_slot(840, -50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 1000);
    }

    #[test]
    fn slot_balance_keeps_to_its_window_and_needs_fresh_data() {
        let c = balance_cfg();
        // Before 5 min into the slot, and in the last 30 s: nothing.
        let (m, now) = meter_in_slot(299, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(870, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(869, 50.0);
        assert_ne!(slot_balance_w(&c, &m, now), 0);
        // Off, stale meter, or a table still on the previous slot.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(
            slot_balance_w(&crate::config::SlotBalanceConfig::default(), &m, now),
            0
        );
        let mut stale = m.clone();
        stale.updated_at = now - 31;
        assert_eq!(slot_balance_w(&c, &stale, now), 0);
        let mut old = m.clone();
        old.slot_start -= 900;
        assert_eq!(slot_balance_w(&c, &old, now), 0);
        let mut gone = m.clone();
        gone.available = false;
        assert_eq!(slot_balance_w(&c, &gone, now), 0);
    }

    #[test]
    fn zero_aim_only_where_the_slot_follows_the_house() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        let s = state_with_battery(50.0);
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, None, &c, &s),
            Some((-3000, 0))
        );
        assert_eq!(
            zero_aim_range(Intent::SelfUse, 0, None, &c, &s),
            Some((0, 2000))
        );
        assert_eq!(zero_aim_range(Intent::Charge, 2000, None, &c, &s), None);
        assert_eq!(zero_aim_range(Intent::Idle, 0, None, &c, &s), None);
        // Selling keeps the planned power; at the floor nothing discharges.
        let mut sell = c.clone();
        sell.optimizer.sell_from_battery = true;
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, None, &sell, &s),
            None
        );
        let low = state_with_battery(discharge_floor(&c));
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, None, &c, &low),
            None
        );
        let mut routing = c.clone();
        routing.optimizer.pv_routing = true;
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, None, &routing, &s), None);
    }

    #[test]
    fn cover_the_house_mode_gets_the_slot_offset() {
        let mut c = cfg_with("selfuse");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        c.slot_balance = balance_cfg();
        let mut s = state_with_battery(50.0);
        let (m, now) = meter_in_slot(450, 50.0);
        s.meter = m;
        s.grid.net_w = 800.0; // house 800 W, battery idle
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now, None);
        assert_eq!(w, -1200);
        assert_eq!(
            b,
            Balance {
                aim: true,
                offset_w: -400
            }
        );
        // The discharge limit still holds.
        s.grid.net_w = 2900.0;
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now, None);
        assert_eq!(w, -3000);
        assert_eq!(b.offset_w, -100);
        // Without a time the plain setpoint comes back.
        assert_eq!(compute_setpoint(&c, &s).0, -2900);
    }

    #[test]
    fn follow_house_discharge_covers_the_house_only() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // selling off by default
        let mut s = state_with_soc(60.0);
        // Planned -1200 W, the house draws 400 W (battery idle): cover 400.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -400);
        // Already discharging 400 W, grid at 0: stays at -400 (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = -400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -400);
        // The house draws more than planned: covered, up to the limit (1500).
        s.grid.net_w = 1400.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -1400);
        s.grid.net_w = 2500.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -1500);
        // PV covers the house: nothing to discharge.
        s.grid.net_w = -300.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), 0);
        // Selling on: the planned setpoint stands.
        let mut sell = cfg_with("optimize");
        sell.optimizer.sell_from_battery = true;
        s.grid.net_w = 400.0;
        assert_eq!(
            follow_house(Intent::Discharge, -1200, None, &sell, &s),
            -1200
        );
    }

    #[test]
    fn bleed_estimate_ignores_the_wake_up_and_setpoint_ramps() {
        // Seen live: 78 W estimate, inverters wake, the battery reads -311,
        // -215, -160 W for a few seconds and the estimate went to 150 W.
        let mut b = BleedEstimator::default();
        let mut t = 1_000_000;
        // Awake and settled at setpoint 0, losing 80 W.
        for _ in 0..40 {
            b.tick(t, false, Some(0), -80.0);
            t += 5;
        }
        assert!((b.ema - 80.0).abs() < 1.0, "{}", b.ema);
        // Asleep: nothing is sampled, the estimate stays.
        for _ in 0..100 {
            b.tick(t, true, Some(0), 0.0);
            t += 5;
        }
        assert!((b.ema - 80.0).abs() < 1.0);
        // Wake-up transient.
        for w in [-311.0, -215.0, -160.0, -120.0] {
            b.tick(t, false, Some(0), w);
            t += 5;
        }
        assert!(
            (b.ema - 80.0).abs() < 1.0,
            "wake transient ignored: {}",
            b.ema
        );
        // After the settle time the samples count again.
        t += BLEED_SETTLE_WAKE_SECS;
        for _ in 0..40 {
            b.tick(t, false, Some(0), -120.0);
            t += 5;
        }
        assert!(b.ema > 110.0, "{}", b.ema);

        // A discharge ends: the battery ramps down through the sample range
        // while the setpoint is already 0.
        let before = b.ema;
        b.tick(t, false, Some(-4000), -4000.0);
        t += 5;
        for w in [-1400.0, -900.0, -400.0] {
            b.tick(t, false, Some(0), w);
            t += 5;
        }
        assert_eq!(b.ema, before, "ramp ignored");

        // A hold that follows the estimate by a few watts keeps sampling.
        let mut b = BleedEstimator::default();
        let mut t = 2_000_000;
        b.tick(t, false, Some(150), 0.0);
        t += BLEED_SETTLE_WAKE_SECS;
        for h in [150, 152, 155, 157, 160] {
            b.tick(t, false, Some(h), -40.0);
            t += 5;
        }
        assert!(b.ema > 150.0, "hold samples taken: {}", b.ema);
    }

    #[test]
    fn bleed_estimate_settles_a_quarter_hour_after_its_first_sample() {
        // The DP planner may plan on the measured bleed only once the
        // estimate is settled; a single early sample must not replace the
        // configured hurdle (dp::Inputs::idle_cost_w).
        let mut b = BleedEstimator::default();
        let mut t = 1_000_000;
        // The first tick counts as a wake-up, so the wake-settle window
        // passes before the first sample is taken.
        assert!(!b.settled(t), "nothing measured yet");
        for _ in 0..40 {
            b.tick(t, false, Some(0), -80.0);
            t += 5;
        }
        assert!((b.ema - 80.0).abs() < 1.0, "{}", b.ema);
        let since = b.since.expect("a sample was taken");
        assert_eq!(since, 1_000_000 + BLEED_SETTLE_WAKE_SECS);
        // A minute of samples is not settled yet; the estimate settles one
        // minimum age after its first sample, not at the first sample.
        assert!(
            !b.settled(t),
            "settled {} s after the first sample",
            t - since
        );
        assert!(!b.settled(since + BLEED_SETTLE_MIN_AGE_SECS - 1));
        assert!(b.settled(since + BLEED_SETTLE_MIN_AGE_SECS));
        // And without any sample the estimate never settles, however long
        // the engine runs (inverters asleep or battery charging).
        assert!(!BleedEstimator::default().settled(t + 10 * BLEED_SETTLE_MIN_AGE_SECS));
    }

    #[test]
    fn with_selling_on_only_a_planned_sale_keeps_its_power() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 10000;
        c.optimizer.sell_from_battery = true;
        let mut s = state_with_soc(60.0);
        // The house draws 1.5 kW; the slot was planned at 4.2 kW on forecast.
        s.grid.net_w = 1500.0;
        s.battery.power_w = 0.0;
        // Sized to the house by the planner: follow the house, do not
        // export the other 2.7 kW.
        assert_eq!(
            follow_house(Intent::Discharge, -4200, Some(0.0), &c, &s),
            -1500
        );
        assert_eq!(
            zero_aim_range(Intent::Discharge, -4200, Some(0.0), &c, &s),
            Some((-10000, 0))
        );
        // A planned sale: the planned power stands.
        assert_eq!(
            follow_house(Intent::Discharge, -10000, Some(5800.0), &c, &s),
            -10000
        );
        assert_eq!(
            zero_aim_range(Intent::Discharge, -10000, Some(5800.0), &c, &s),
            None
        );
        // A planner that does not mark its slots: as before.
        assert_eq!(follow_house(Intent::Discharge, -4200, None, &c, &s), -4200);
        // Selling off: always the house.
        c.optimizer.sell_from_battery = false;
        assert_eq!(follow_house(Intent::Discharge, -4200, None, &c, &s), -1500);
        assert_eq!(
            follow_house(Intent::Discharge, -4200, Some(5800.0), &c, &s),
            -1500
        );
    }

    #[test]
    fn sell_advice_states_the_comparison() {
        let mut p = crate::optimizer::Plan {
            sell_eur_kwh: 0.36,
            keep_eur_kwh: 0.45,
            ..Default::default()
        };
        let a = sell_advice(900, &p);
        assert!(!a.good && a.slot == 900);
        assert_eq!(
            a.text,
            "Keeping pays this quarter: a kWh sold earns 36.0 c, kept it is worth 45.0 c."
        );
        p.keep_eur_kwh = 0.22;
        assert!(sell_advice(900, &p).good);
        // No figures from the planner: no advice, no claim.
        p.keep_eur_kwh = 0.0;
        let a = sell_advice(900, &p);
        assert!(!a.good && a.text.is_empty());
    }

    #[test]
    fn a_zero_power_limit_means_no_limit_in_both_directions() {
        // 0 is the default and "no limit". Without hard limits (bridge role)
        // nothing rewrote it, the planners read it as 3000 W and the code
        // that runs a slot read it as 0 W: a planned discharge delivered
        // nothing and a SelfUse slot stored nothing.
        use crate::optimizer::Intent;
        let max = crate::config::MAX_BATTERY_POWER_W;
        let mut c = cfg_with("optimize");
        c.charge_limit_w = 0;
        c.discharge_limit_w = 0;
        assert_eq!(c.charge_limit(), max);
        assert_eq!(c.discharge_limit(), max);
        let mut s = state_with_soc(60.0);
        // Discharge slot: the house is covered, up to the hardware maximum.
        s.grid.net_w = 2500.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -2500);
        s.grid.net_w = 25_000.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -max);
        assert_eq!(
            zero_aim_range(Intent::Discharge, -1200, None, &c, &s),
            Some((-max, 0))
        );
        // SelfUse slot: the surplus is stored.
        s.grid.net_w = -1800.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 1800);
        assert_eq!(
            zero_aim_range(Intent::SelfUse, 0, None, &c, &s),
            Some((0, max))
        );
        // The planner plans with the same figure.
        assert_eq!(planning_charge_limit_w(&c, &s), max);
        // A set limit is used as it is.
        c.charge_limit_w = 2000;
        c.discharge_limit_w = 1500;
        assert_eq!((c.charge_limit(), c.discharge_limit()), (2000, 1500));
    }

    // Daylight gate: one thermostat for the inverter switches. The contexts
    // below cover both halves it replaced — waking a planned sleep onto
    // strong PV, and dozing an idle unit when PV sinks under the overhead.
    const T0: u64 = 1_780_000_000 - 1_780_000_000 % 3600; // top of an hour

    fn asleep_ctx() -> GateCtx {
        GateCtx {
            sun_up: true,
            planned_sleep: true,
            wake_soon: false,
            idle: true,
        }
    }

    #[test]
    fn gate_probes_hourly_in_a_planned_sleep_and_stays_on_pv() {
        let cfg = crate::config::SleepConfig::default(); // probe, 300 W, 120 s
        let mut g = DaylightGate::default();
        let t = T0;
        let ctx = asleep_ctx();
        // Night: no gate opinion.
        let night = GateCtx {
            sun_up: false,
            ..asleep_ctx()
        };
        assert!(
            matches!(g.decide(&cfg, &night, 0.0, t), Gate::Abstain),
            "night"
        );
        // Daylight sleep: the hour's probe wakes for probe_secs, then sleeps.
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t), Gate::Run(_)),
            "probe starts"
        );
        assert!(
            matches!(g.decide(&cfg, &ctx, 100.0, t + 60), Gate::Run(_)),
            "probing"
        );
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t + 125), Gate::Abstain),
            "probe over"
        );
        assert!(matches!(g.decide(&cfg, &ctx, 0.0, t + 1800), Gate::Abstain));
        // Next hour: PV found during the probe keeps it awake past the probe.
        let t2 = t + 3600;
        assert!(
            matches!(g.decide(&cfg, &ctx, 0.0, t2), Gate::Run(_)),
            "next probe"
        );
        match g.decide(&cfg, &ctx, 800.0, t2 + 30) {
            Gate::Run(why) => assert!(why.contains("PV 800 W"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        // Still above the release threshold (150 W): stays awake.
        assert!(
            matches!(g.decide(&cfg, &ctx, 200.0, t2 + 900), Gate::Run(_)),
            "latched"
        );
        // Below the release threshold: back to sleep until the next probe.
        assert!(
            matches!(g.decide(&cfg, &ctx, 100.0, t2 + 1200), Gate::Abstain),
            "released"
        );
        assert!(matches!(
            g.decide(&cfg, &ctx, 0.0, t2 + 1300),
            Gate::Abstain
        ));
    }

    #[test]
    fn gate_daylight_modes() {
        let mut cfg = crate::config::SleepConfig::default();
        let mut g = DaylightGate::default();
        let ctx = asleep_ctx();
        cfg.daylight = "awake".into();
        match g.decide(&cfg, &ctx, 0.0, T0 + 1800) {
            Gate::Run(why) => assert!(why.contains("sun up"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        assert!(matches!(g.decide(&cfg, &ctx, 0.0, T0 + 1900), Gate::Run(_)));
        cfg.daylight = "sleep".into();
        assert!(
            matches!(g.decide(&cfg, &ctx, 5000.0, T0), Gate::Abstain),
            "daylight sleep"
        );
        // "awake" also forbids the doze on the idle side.
        let mut g2 = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        cfg.daylight = "awake".into();
        assert!(
            matches!(g2.decide(&cfg, &idle, 0.0, T0), Gate::Run(_)),
            "no doze when awake mode"
        );
    }

    #[test]
    fn gate_doze_only_when_idle_and_sun_up() {
        let cfg = crate::config::SleepConfig::default(); // 150 W doze, 300 s
        let t = T0;
        // Night, upcoming slot, or work to do: no doze. (A fresh gate on a
        // planned sleep probes once — that path has its own test.)
        for ctx in [
            GateCtx {
                sun_up: false,
                ..asleep_ctx()
            },
            GateCtx {
                wake_soon: true,
                ..asleep_ctx()
            },
            GateCtx {
                idle: false,
                ..asleep_ctx()
            },
        ] {
            let mut g = DaylightGate::default();
            assert!(
                matches!(g.decide(&cfg, &ctx, 0.0, t + 3730), Gate::Abstain),
                "{ctx:?}"
            );
        }
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        // PV above the doze threshold: no arming.
        assert!(matches!(g.decide(&cfg, &idle, 200.0, t), Gate::Abstain));
        // Below the threshold but not for long enough: still awake.
        assert!(matches!(g.decide(&cfg, &idle, 100.0, t), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 100.0, t + 299),
            Gate::Abstain
        ));
        // Five minutes of underrun: doze.
        match g.decide(&cfg, &idle, 100.0, t + 300) {
            Gate::Doze(why) => assert!(why.contains("doze"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        assert!(
            matches!(g.decide(&cfg, &idle, 0.0, t + 360), Gate::Doze(_)),
            "keeps dozing"
        );
        // A job appears: wake and disarm; arming then restarts from scratch.
        let busy = GateCtx {
            idle: false,
            ..asleep_ctx()
        };
        assert!(matches!(g.decide(&cfg, &busy, 0.0, t + 400), Gate::Abstain));
        assert!(matches!(g.decide(&cfg, &idle, 0.0, t + 401), Gate::Abstain));
    }

    #[test]
    fn gate_dozes_an_idle_awake_unit_after_dark() {
        // The night half of the thermostat: an awake unit with nothing to do
        // only burns the inverters' standby draw, so it dozes exactly like a
        // PV-underrun doze during the day — but without ever probing.
        let cfg = crate::config::SleepConfig::default(); // 150 W doze, 300 s
        let mut g = DaylightGate::default();
        let night_idle = GateCtx {
            sun_up: false,
            planned_sleep: false,
            wake_soon: false,
            idle: true,
        };
        let t = T0;
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t), Gate::Abstain),
            "arming"
        );
        assert!(matches!(
            g.decide(&cfg, &night_idle, 0.0, t + 299),
            Gate::Abstain
        ));
        match g.decide(&cfg, &night_idle, 0.0, t + 300) {
            Gate::Doze(why) => assert!(why.contains("night idle"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        // An hour boundary at night is not a probe: it keeps dozing.
        assert!(matches!(
            g.decide(&cfg, &night_idle, 0.0, t + 900),
            Gate::Doze(_)
        ));
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 3700), Gate::Doze(_)),
            "no night probe"
        );
        // Work appears (e.g. a reserve-recharge quarter starts): hand back
        // to the plan and re-arm from scratch once it is over.
        let busy = GateCtx {
            idle: false,
            ..night_idle
        };
        assert!(
            matches!(g.decide(&cfg, &busy, 0.0, t + 3800), Gate::Abstain),
            "work wakes it"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 3801), Gate::Abstain),
            "re-arming"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, t + 4101), Gate::Doze(_)),
            "dozes again"
        );
    }

    #[test]
    fn gate_awake_mode_still_dozes_after_dark() {
        // `daylight = "awake"` only forbids daytime dozing — the mode's own
        // promise is "sleep only after dark".
        let cfg = crate::config::SleepConfig {
            daylight: "awake".into(),
            ..Default::default()
        };
        let mut g = DaylightGate::default();
        let night_idle = GateCtx {
            sun_up: false,
            planned_sleep: false,
            wake_soon: false,
            idle: true,
        };
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, T0), Gate::Abstain),
            "arming"
        );
        assert!(
            matches!(g.decide(&cfg, &night_idle, 0.0, T0 + 300), Gate::Doze(_)),
            "night doze"
        );
        // By day the same mode still refuses the doze.
        let mut g2 = DaylightGate::default();
        let day_idle = GateCtx {
            sun_up: true,
            ..night_idle
        };
        match g2.decide(&cfg, &day_idle, 0.0, T0) {
            Gate::Run(why) => assert!(why.contains("sun up"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn gate_probes_hourly_in_a_doze_and_wakes_on_recovery() {
        let cfg = crate::config::SleepConfig::default(); // probe 120 s
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        let t = T0;
        assert!(matches!(g.decide(&cfg, &idle, 100.0, t), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 100.0, t + 300),
            Gate::Doze(_)
        ));
        // Steady doze until the next hour's probe.
        assert!(matches!(g.decide(&cfg, &idle, 0.0, t + 900), Gate::Doze(_)));
        // Next hour: wake for the probe window.
        let t2 = t + 3600;
        assert!(
            matches!(g.decide(&cfg, &idle, 0.0, t2), Gate::Run(_)),
            "probe wake"
        );
        assert!(
            matches!(g.decide(&cfg, &idle, 400.0, t2 + 60), Gate::Run(_)),
            "measuring"
        );
        // Probe ends with PV at/above the wake threshold: stay awake on the latch.
        match g.decide(&cfg, &idle, 400.0, t2 + 125) {
            Gate::Run(why) => assert!(why.contains("PV 400 W"), "{why}"),
            other => panic!("expected Run, got {other:?}"),
        }
        assert!(
            matches!(g.decide(&cfg, &idle, 400.0, t2 + 200), Gate::Run(_)),
            "harvesting"
        );
        // Re-arm a doze: probe ends still dark: back to sleep.
        let mut g2 = DaylightGate::default();
        assert!(matches!(g2.decide(&cfg, &idle, 50.0, t2), Gate::Abstain));
        assert!(matches!(
            g2.decide(&cfg, &idle, 50.0, t2 + 300),
            Gate::Doze(_)
        ));
        let t3 = t2 + 3600;
        assert!(
            matches!(g2.decide(&cfg, &idle, 0.0, t3), Gate::Run(_)),
            "probe wake"
        );
        match g2.decide(&cfg, &idle, 180.0, t3 + 125) {
            Gate::Doze(why) => assert!(why.contains("doze"), "{why}"),
            other => panic!("expected Doze, got {other:?}"),
        }
        assert!(matches!(
            g2.decide(&cfg, &idle, 0.0, t3 + 200),
            Gate::Doze(_)
        ));
    }

    #[test]
    fn gate_doze_disabled_by_master_switch() {
        let cfg = crate::config::SleepConfig {
            enabled: false,
            ..Default::default()
        };
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        assert!(matches!(g.decide(&cfg, &idle, 0.0, T0), Gate::Abstain));
        assert!(matches!(
            g.decide(&cfg, &idle, 0.0, T0 + 3600),
            Gate::Abstain
        ));
    }

    #[test]
    fn gate_hands_back_to_the_plan_at_a_planned_sleep_boundary() {
        let cfg = crate::config::SleepConfig::default();
        let mut g = DaylightGate::default();
        let idle = GateCtx {
            planned_sleep: false,
            ..asleep_ctx()
        };
        let t = T0;
        // Doze by day...
        assert!(
            matches!(g.decide(&cfg, &idle, 50.0, t), Gate::Abstain),
            "arming"
        );
        assert!(matches!(
            g.decide(&cfg, &idle, 50.0, t + 300),
            Gate::Doze(_)
        ));
        // ...the night's planned sleep takes over seamlessly (no state flip).
        let asleep = asleep_ctx();
        assert!(
            matches!(g.decide(&cfg, &asleep, 0.0, t + 3600), Gate::Run(_)),
            "probe continues"
        );
        assert!(
            matches!(g.decide(&cfg, &asleep, 0.0, t + 3800), Gate::Abstain),
            "planned sleep owns it"
        );
    }

    #[test]
    fn wake_setpoint_stores_the_measured_surplus_only() {
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &s), 900);
        s.grid.net_w = 400.0;
        assert_eq!(wake_setpoint(&c, &s), 0);
        s.grid.net_w = -5000.0;
        assert_eq!(wake_setpoint(&c, &s), 2000);
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &full), 0);
    }

    /// A small model of the unit around a following slot, one step per 5 s
    /// policy tick: the inverters ramp toward the setpoint, the meter and the
    /// battery reading arrive late, and the battery reading is DC power
    /// (about 10 % above the AC output when discharging).
    struct FollowSim {
        /// AC battery output now, W (+ = charge).
        ac_w: f64,
        /// Inverter ramp, W per tick.
        ramp_w: f64,
        /// Age of the meter / battery readings, in ticks.
        meter_lag: usize,
        battery_lag: usize,
        grid_hist: Vec<f64>,
        batt_hist: Vec<f64>,
    }

    impl FollowSim {
        fn new(ramp_w: f64, meter_lag: usize, battery_lag: usize) -> Self {
            FollowSim {
                ac_w: 0.0,
                ramp_w,
                meter_lag,
                battery_lag,
                grid_hist: vec![],
                batt_hist: vec![],
            }
        }

        /// Apply `setpoint` for one tick against `house` W; returns the true
        /// grid power at the end of it.
        fn tick(&mut self, setpoint: i32, house: f64) -> f64 {
            let d = (f64::from(setpoint) - self.ac_w).clamp(-self.ramp_w, self.ramp_w);
            self.ac_w += d;
            let grid = house + self.ac_w;
            self.grid_hist.push(grid);
            self.batt_hist.push(if self.ac_w < 0.0 {
                self.ac_w / 0.9
            } else {
                self.ac_w * 0.9
            });
            grid
        }

        /// What the driver reads: (grid, battery), each as old as its lag.
        fn readings(&self) -> (f64, f64) {
            let old = |h: &Vec<f64>, lag: usize| {
                if h.len() > lag {
                    h[h.len() - 1 - lag]
                } else {
                    h.first().copied().unwrap_or(0.0)
                }
            };
            (
                old(&self.grid_hist, self.meter_lag),
                old(&self.batt_hist, self.battery_lag),
            )
        }
    }

    /// Run a following Discharge slot for `ticks` on a house load that steps
    /// 1.5 kW -> 4 kW -> 800 W. `damped` = with the HouseFollower, else the
    /// direct estimate on every tick (the old behaviour). Returns the true
    /// grid power per tick.
    fn run_follow(sim: &mut FollowSim, damped: bool, ticks: usize) -> Vec<f64> {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 10000;
        let mut st = state_with_soc(60.0);
        let mut f = HouseFollower::default();
        let mut out = Vec::new();
        for n in 0..ticks {
            let house = match n {
                0..=39 => 1500.0,
                40..=79 => 4000.0,
                _ => 800.0,
            };
            let (grid, batt) = if n == 0 { (house, 0.0) } else { sim.readings() };
            st.grid.net_w = grid;
            st.battery.power_w = batt;
            let est = follow_house(Intent::Discharge, -1000, None, &c, &st);
            let w = if damped {
                f.step(n as i64 * 5, est, grid, -10000, 0)
            } else {
                est
            };
            out.push(sim.tick(w, house));
        }
        out
    }

    /// Three-phase model of the unit for a following Discharge slot: one
    /// inverter per phase (3.6 kW each, ramping), the real phase balancer
    /// sharing the follower's total, a meter that reads each phase. `house`
    /// gives the load per phase for a tick. Returns the true grid power per
    /// phase for every tick.
    fn run_phases(
        gain: f64,
        ramp_w: f64,
        meter_lag: usize,
        ticks: usize,
        house: &dyn Fn(usize) -> [f64; 3],
    ) -> Vec<[f64; 3]> {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 10000;
        let pb_cfg = crate::config::PhaseBalanceConfig {
            enabled: true,
            inverter_phases: [0, 1, 2],
            gain: 0.7,
        };
        let mut pb = crate::phasebal::PhaseBalancer::default();
        let mut st = state_with_soc(60.0);
        let mut f = HouseFollower::default();
        let mut ac = [0.0_f64; 3];
        let mut batt_hist: Vec<f64> = vec![0.0];
        let mut grid = house(0);
        let mut out: Vec<[f64; 3]> = Vec::new();
        for n in 0..ticks {
            let now = 1_000_000 + n as u64 * 5;
            // Readings: the meter is a second old plus `meter_lag` ticks,
            // the battery reading is a tick old and is DC power.
            let seen = if out.len() > meter_lag {
                out[out.len() - 1 - meter_lag]
            } else {
                house(0)
            };
            st.grid.net_w = seen.iter().sum();
            st.meter.available = true;
            st.meter.updated_at = now - 1 - 5 * meter_lag as u64;
            st.meter.power_w = [seen[0] as i32, seen[1] as i32, seen[2] as i32];
            st.battery.power_w = batt_hist[batt_hist.len().saturating_sub(2)];
            let est = follow_house(Intent::Discharge, -1000, None, &c, &st);
            let total = f.step_with(gain, now as i64, est, st.grid.net_w, -10000, 0);
            let offsets = pb.step(&pb_cfg, &st.meter, total, now).unwrap_or([0; 3]);
            pb.wrote(now);
            let h = house(n);
            for i in 0..3 {
                let sp = f64::from(total / 3 + offsets[i]).clamp(-3600.0, 0.0);
                ac[i] += (sp - ac[i]).clamp(-ramp_w, ramp_w);
                grid[i] = h[i] + ac[i];
            }
            batt_hist.push(ac.iter().sum::<f64>() / 0.9);
            out.push(grid);
        }
        out
    }

    /// Energy bought and sold over a run, Wh, summed per phase (what a
    /// meter that counts each phase by itself would bill).
    fn exchanged_wh(grid: &[[f64; 3]]) -> (f64, f64) {
        let mut imp = 0.0;
        let mut exp = 0.0;
        for g in grid {
            for v in g {
                if *v > 0.0 {
                    imp += v * 5.0 / 3600.0;
                } else {
                    exp += -v * 5.0 / 3600.0;
                }
            }
        }
        (imp, exp)
    }

    fn car(n: usize) -> [f64; 3] {
        // 3 x 3 A, then +1 A per phase every 5 s up to 3 x 16 A, on the
        // same base; back to nothing at tick 60.
        let amps = if !(12..60).contains(&n) {
            0.0
        } else {
            (3.0 + (n - 12) as f64).min(16.0)
        };
        [
            500.0 + amps * 230.0,
            400.0 + amps * 230.0,
            300.0 + amps * 230.0,
        ]
    }

    /// 3 kW on L1 switching every `half` ticks, on a 1.2 kW base.
    fn cycling(half: usize) -> impl Fn(usize) -> [f64; 3] {
        move |n| {
            let on = n >= 12 && ((n - 12) / half).is_multiple_of(2);
            [500.0 + if on { 3000.0 } else { 0.0 }, 400.0, 300.0]
        }
    }

    #[test]
    #[ignore]
    fn report_follow_gains() {
        for gain in [0.3, 0.4, 0.5, 0.7, 1.0] {
            for lag in 0..=2 {
                let mut line = format!("gain {gain} meter lag {lag}:");
                for half in [1, 2, 3, 6, 12, 24] {
                    let g = run_phases(gain, 1500.0, lag, 156, &cycling(half));
                    let tot: Vec<f64> = g.iter().map(|p| p.iter().sum::<f64>()).collect();
                    let early = tot[12..60].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                    let late = tot[108..156].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                    line += &format!("  half {half}: {early:.0}/{late:.0}");
                }
                let g = run_phases(gain, 1500.0, lag, 96, &car);
                let tot: Vec<f64> = g.iter().map(|p| p.iter().sum::<f64>()).collect();
                let ramp = tot[12..26].iter().fold(0.0_f64, |m, v| m.max(*v));
                let over = tot[12..60].iter().fold(0.0_f64, |m, v| m.max(-*v));
                let after = tot[72..96].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                let (imp, exp) = exchanged_wh(&g);
                println!("{line}  | car ramp import {ramp:.0} W, export while on {over:.0} W, 60 s after stop {after:.0} W, {imp:.0}/{exp:.0} Wh");
            }
        }
    }

    #[test]
    fn house_following_does_not_resonate_with_a_cycling_load() {
        // A 3 kW element on one phase switching on and off (toaster, oven
        // thermostat), at every period from 5 s to 2 min, with the meter up
        // to two ticks late. The follower lags a fast load, which is fine;
        // what it must not do is add to it or build up.
        for lag in 0..=2 {
            for half in [1, 2, 3, 6, 12, 24] {
                let g = run_phases(FOLLOW_GAIN, 1500.0, lag, 156, &cycling(half));
                let tot: Vec<f64> = g.iter().map(|p| p.iter().sum::<f64>()).collect();
                let early = tot[12..60].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                let late = tot[108..156].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                let what = format!("meter lag {lag}, switching every {} s", half * 5);
                assert!(
                    late <= early + 50.0,
                    "{what}: builds up, {early:.0} -> {late:.0} W"
                );
                // Never more on the grid than the load step itself; with
                // a 10 s old meter the worst period adds a third.
                let bound = if lag < 2 { 3000.0 * 1.05 } else { 3000.0 * 1.4 };
                assert!(
                    early.max(late) <= bound,
                    "{what}: {:.0} W on the grid",
                    early.max(late)
                );
            }
        }
    }

    #[test]
    fn house_following_tracks_a_car_ramp_without_overshoot() {
        // A car on the house side: 3 x 3 A, +1 A per phase every 5 s up to
        // 3 x 16 A (11 kW, more than the 10 kW the battery gives), then off.
        for lag in 0..=2 {
            let g = run_phases(FOLLOW_GAIN, 1500.0, lag, 96, &car);
            let tot: Vec<f64> = g.iter().map(|p| p.iter().sum::<f64>()).collect();
            let what = format!("meter lag {lag}");
            // Behind the ramp, never ahead of it: no export while the car
            // is on, and the import stays bounded.
            let export_on = tot[12..60].iter().fold(0.0_f64, |m, v| m.max(-*v));
            assert!(
                export_on < 50.0,
                "{what}: exports {export_on:.0} W into the ramp"
            );
            let import_ramp = tot[12..26].iter().fold(0.0_f64, |m, v| m.max(*v));
            assert!(
                import_ramp < 3600.0,
                "{what}: {import_ramp:.0} W behind the ramp"
            );
            // At 16 A the battery is at its limit and the rest is bought.
            assert!(
                (tot[55] - 2240.0).abs() < 100.0,
                "{what}: {:.0} W at full charge",
                tot[55]
            );
            // The car stops: back at zero grid within a minute.
            let after = tot[72..96].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
            assert!(
                after < 350.0,
                "{what}: {after:.0} W a minute after the car stopped"
            );
        }
    }

    #[test]
    fn house_following_settles_with_late_readings_and_slow_inverters() {
        // Seen live with selling off: setpoints -2651, 0, -3626, 0, -3880 W on
        // successive ticks, the grid swinging between import and export.
        for ramp in [20_000.0, 5_000.0, 1_500.0] {
            for meter_lag in 0..=2 {
                for battery_lag in 0..=3 {
                    let mut sim = FollowSim::new(ramp, meter_lag, battery_lag);
                    let grid = run_follow(&mut sim, true, 120);
                    let what = format!(
                        "ramp {ramp} W/tick, meter lag {meter_lag}, battery lag {battery_lag}"
                    );
                    // Each load level lasts 40 ticks (200 s): the last 10 of
                    // each are at zero grid, within 60 W.
                    for end in [40, 80, 120] {
                        let worst = grid[end - 10..end]
                            .iter()
                            .fold(0.0_f64, |m, g| m.max(g.abs()));
                        assert!(
                            worst < 60.0,
                            "{what}: not settled before tick {end}: {worst:.0} W"
                        );
                    }
                    // And it gets there without swinging: after a load step
                    // the grid error changes sign at most twice by more than
                    // 300 W.
                    for start in [0, 40, 80] {
                        let seg: Vec<f64> = grid[start..start + 40]
                            .iter()
                            .copied()
                            .filter(|g| g.abs() > 300.0)
                            .collect();
                        let flips = seg
                            .windows(2)
                            .filter(|w| w[0].signum() != w[1].signum())
                            .count();
                        assert!(
                            flips <= 2,
                            "{what}: {flips} swings after tick {start}: {:?}",
                            &grid[start..start + 12]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_direct_estimate_swings_in_the_same_model() {
        // The model reproduces the live fault: with the battery reading one
        // tick behind the meter, setting the direct estimate on every tick
        // never settles after a load step.
        let mut sim = FollowSim::new(20_000.0, 0, 1);
        let grid = run_follow(&mut sim, false, 120);
        let swing = grid[60..80].iter().fold(0.0_f64, |m, g| m.max(g.abs()));
        assert!(
            swing > 500.0,
            "expected a standing swing, got {swing:.0} W: {:?}",
            &grid[60..80]
        );
        // With same-moment readings it only keeps the DC/AC offset: a steady
        // export of about a tenth of the load.
        let mut sim = FollowSim::new(20_000.0, 0, 0);
        let grid = run_follow(&mut sim, false, 120);
        assert!(grid[75] < -300.0 && grid[75] > -700.0, "{}", grid[75]);
    }

    #[test]
    fn loop_speed_follows_the_number_of_answering_inverters() {
        let mut l = LoopLevel::default();
        // The first reading is taken as it is.
        assert_eq!(l.step(3), Some(3));
        let mut l = LoopLevel::default();
        // No inverter answering (asleep): the slow setting, up after 3 ticks.
        assert_eq!(l.step(0), Some(1));
        assert_eq!(l.step(3), None);
        assert_eq!(l.step(3), None);
        assert_eq!(l.step(3), Some(3));
        // A dropped inverter slows the loop at once; one glitch tick up is ignored.
        assert_eq!(l.step(2), Some(2));
        assert_eq!(l.step(3), None);
        assert_eq!(l.step(2), None);
        assert_eq!(l.step(3), None);
        assert_eq!(l.step(3), None);
        assert_eq!(l.step(3), Some(3));
        let c = crate::config::FollowConfig::default();
        assert!(c.enabled);
        assert!(c.profile(3).gain > c.profile(2).gain);
        assert!(c.profile(2).gain > c.profile(1).gain);
        assert!(c.profile(3).settle_ms < c.profile(2).settle_ms);
        assert!(c.profile(2).settle_ms < c.profile(1).settle_ms);
    }

    #[test]
    fn the_fork_loop_holds_while_the_inverters_deliver_and_then_corrects() {
        let mut f = HouseFollower {
            params: Some(LoopParams {
                gain: 0.85,
                settle_secs: 3,
                fast_settle_secs: 0,
                lag_delay_s: 0.0,
                lag_tau_s: 0.0,
            }),
            ..Default::default()
        };
        // Starts at 88 % of the estimate, then waits for the inverters.
        assert_eq!(f.step(100, -1000, 1000.0, -10_000, 0), -880);
        assert_eq!(f.step(101, -1000, 800.0, -10_000, 0), -880);
        assert_eq!(f.step(102, -1000, 800.0, -10_000, 0), -880);
        // Then it takes 85 % of the error that is left.
        assert_eq!(f.step(103, -1000, 100.0, -10_000, 0), -965);
        // Inside the dead band nothing moves, however long it lasts.
        assert_eq!(f.step(107, -1000, 5.0, -10_000, 0), -965);
        // A cut made downstream (derate, fuse guard) is the new starting point.
        f.clamp_to(-300);
        assert_eq!(f.step(110, -1000, 100.0, -10_000, 0), -385);
        // Without params the previous damped loop runs: the direct
        // estimate first, then the damped correction from the grid reading.
        let mut f = HouseFollower::default();
        assert_eq!(f.step(100, -1000, 1000.0, -10_000, 0), -1000);
        assert_eq!(f.step(105, -1000, 100.0, -10_000, 0), -1030);
    }

    #[test]
    fn the_plant_model_discounts_the_part_of_the_last_step_not_yet_delivered() {
        let run = |delay: f64, tau: f64| {
            let mut f = HouseFollower {
                params: Some(LoopParams {
                    gain: 0.85,
                    settle_secs: 3,
                    fast_settle_secs: 0,
                    lag_delay_s: delay,
                    lag_tau_s: tau,
                }),
                ..Default::default()
            };
            f.step(100, -1000, 1000.0, -10_000, 0);
            f.step(103, -1000, 100.0, -10_000, 0); // a step of -85 W
            f.step(106, -1000, 50.0, -10_000, 0)
        };
        let plain = run(0.0, 0.0);
        let modelled = run(1.0, 1.0);
        assert!(
            modelled > plain,
            "less extra discharge when part of the last step is still on its way: {modelled} vs {plain}"
        );
        // A slower plant discounts more.
        assert!(run(2.0, 2.0) > modelled);
    }

    #[test]
    fn a_derate_factor_does_not_shrink_the_follower_setpoint_every_tick() {
        // Live 2026-12-21 (Joel Agrell's install): 3292 mV against
        // `cell_derate_high_mv` 3300 derated the discharge by 2 %. Feeding
        // the derated value back into the loop shrank the setpoint by 2 %
        // on every tick (a sawtooth with a -50 W jump every 3 s). With the
        // factor left to the loop, the grid settles and the setpoint holds.
        let cfg = crate::config::DerateConfig {
            enabled: true,
            cell_derate_high_mv: 3300,
            cell_empty_mv: 2900,
            ..Default::default()
        };
        let house = 1000.0;
        let mut f = HouseFollower {
            params: Some(LoopParams {
                gain: 0.85,
                settle_secs: 3,
                fast_settle_secs: 0,
                lag_delay_s: 0.0,
                lag_tau_s: 0.0,
            }),
            ..Default::default()
        };
        let (mut applied, mut last) = (0, Vec::new());
        for t in 0..60 {
            let grid = house + f64::from(applied);
            let reg = f.step(
                1000 + t,
                -1000,
                if t == 0 { 1000.0 } else { grid },
                -10_800,
                0,
            );
            let v = crate::derate::apply(
                &cfg,
                reg,
                70.0,
                15.0,
                20.0,
                3292,
                false,
                &crate::derate::DerateSource::Policy,
            );
            assert!(v.watts > reg, "the test needs an active derate");
            if derate_feeds_back(reg, &v) {
                f.clamp_to(v.watts);
            }
            applied = v.watts;
            last.push((reg, applied, grid));
        }
        let (reg, applied, grid) = *last.last().unwrap();
        assert!(
            grid.abs() < 30.0,
            "grid {grid} W, setpoint {reg} -> {applied}"
        );
        let tail: Vec<i32> = last[40..].iter().map(|(r, _, _)| *r).collect();
        assert!(
            tail.windows(2).all(|w| (w[0] - w[1]).abs() <= 25),
            "setpoint wanders: {tail:?}"
        );
        // A block (0 W) or an absolute cap is still fed back.
        let blocked = crate::derate::Verdict {
            watts: 0,
            charge_factor: 1.0,
            discharge_factor: 0.0,
            charge_blocked: false,
            discharge_blocked: true,
            reasons: Vec::new(),
            clamped: true,
        };
        assert!(derate_feeds_back(-900, &blocked));
        let capped = crate::derate::Verdict {
            watts: -500,
            discharge_factor: 1.0,
            ..blocked.clone()
        };
        assert!(derate_feeds_back(-900, &capped));
    }

    #[test]
    fn house_follower_starts_over_after_a_gap_and_respects_the_range() {
        let mut f = HouseFollower::default();
        // First tick: the direct estimate.
        assert_eq!(f.step(1000, -2000, 2000.0, -10000, 0), -2000);
        // Importing 1000 W: a share of it more.
        assert_eq!(f.step(1005, -3000, 1000.0, -10000, 0), -2300);
        // Exporting: less, never past the range (no charging in a discharge).
        assert_eq!(f.step(1010, 0, -9000.0, -10000, 0), 0);
        // A gap (another kind of slot ran): start from the estimate again.
        assert_eq!(f.step(1100, -1500, 0.0, -10000, 0), -1500);
        f.reset();
        assert_eq!(f.step(1105, -700, 5000.0, -10000, 0), -700);
    }

    #[test]
    fn follow_house_selfuse_stores_the_measured_surplus() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        // Exporting 900 W with the battery idle: store it, even at 0 W planned.
        s.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 900);
        // Already storing 900 W, grid at 0: stays (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = 900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 900);
        // Less sun than planned: store what there is, never import the rest.
        assert_eq!(follow_house(Intent::SelfUse, 1500, None, &c, &s), 900);
        // More sun than the charge limit: capped.
        s.grid.net_w = -3000.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 2000);
        // Importing: SelfUse never discharges.
        s.grid.net_w = 700.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 0);
        // At the SOC cap: nothing.
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &full), 0);
        assert_eq!(follow_house(Intent::SelfUse, 800, None, &c, &full), 0);
        // Other intents are untouched.
        assert_eq!(follow_house(Intent::Charge, 2000, None, &c, &s), 2000);
        assert_eq!(follow_house(Intent::Idle, 0, None, &c, &s), 0);
    }

    #[test]
    fn follow_house_pv_routing_exports_where_the_plan_stores_nothing() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.optimizer.pv_routing = true;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        // Planned 0 W: the plan keeps the room for later PV; export now.
        assert_eq!(follow_house(Intent::SelfUse, 0, None, &c, &s), 0);
        // Planned to store: follow the measured surplus as before.
        assert_eq!(follow_house(Intent::SelfUse, 500, None, &c, &s), 900);
        // Discharge still covers the house.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, None, &c, &s), -400);
    }

    #[test]
    fn selfuse_uses_house_load_not_raw_grid() {
        // The setpoint must target the house demand, excluding the battery's
        // own contribution — otherwise it oscillates. House = grid − battery.
        // Here the battery is already discharging 800 W and the house draws
        // 1000 W, so the grid reads 200 W import: the target is still −1000
        // (the house), not −200 (which would starve the house), and it is
        // stable if fed back (grid → 0 with battery at −1000).
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 200.0;
        s.battery.power_w = -800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
        // Feeding the result back (battery −1000, house 1000) yields grid 0,
        // and the target stays −1000 — no oscillation.
        s.grid.net_w = 0.0;
        s.battery.power_w = -1000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
    }

    #[test]
    fn override_default_cover_house_in_auto() {
        // Empty table + auto + override_default=101 → cover the house, not idle.
        let mut c = cfg_with("auto");
        c.override_default = 101;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 700.0;
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // 0x80 slot in auto also falls back to the default.
        c.override_slots = vec![0x80u8; 96];
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // Default 0x80 keeps the old hands-off (idle) behaviour: w = 0.
        c.override_default = 0x80;
        c.override_slots.clear();
        assert_eq!(compute_setpoint(&c, &s).0, 0);
    }

    #[test]
    fn override_setpoint_semantics() {
        let c = cfg_with("optimize"); // charge 2000, discharge 1500, reserve 20
        let s = |soc| state_with_soc(soc);
        // idle
        assert_eq!(override_setpoint(&c, &s(50.0), 0x00).unwrap().0, 0);
        // charge to 80%
        assert_eq!(override_setpoint(&c, &s(50.0), 80).unwrap().0, 2000);
        assert_eq!(override_setpoint(&c, &s(85.0), 80).unwrap().0, 0);
        // discharge to 30% (256-30 = 226)
        assert_eq!(override_setpoint(&c, &s(50.0), 226).unwrap().0, -1500);
        assert_eq!(override_setpoint(&c, &s(25.0), 226).unwrap().0, 0);
        // ... and never through the reserve/absolute-min floor
        assert_eq!(override_setpoint(&c, &s(19.0), 226).unwrap().0, 0);
        // invalid range keeps the caller's action
        assert!(override_setpoint(&c, &s(50.0), 110).is_none());
    }
}

#[cfg(test)]
mod opt_tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::{PriceSlot, State};

    fn st_with(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        let now = crate::telemetry::now_unix() as i64;
        // 96 slots: cheap first 8h, expensive next 8h.
        s.prices.next_slots = (0..96)
            .map(|i| PriceSlot {
                start: (now + i * 900) as u64,
                local_hhmm: String::new(),
                eur_kwh: if i < 32 {
                    0.10
                } else if i < 64 {
                    0.35
                } else {
                    0.12
                },
                estimated: false,
            })
            .collect();
        s
    }

    fn cfg_opt() -> PolicyConfig {
        PolicyConfig {
            enabled: true,
            mode: "optimize".into(),
            reserve_percent: 20.0,
            charge_limit_w: 3000,
            discharge_limit_w: 3000,
            ..Default::default()
        }
    }

    #[test]
    fn a_planner_gets_its_stored_settings_checked() {
        let _guard = crate::acsolar::test_guard();
        let s = st_with(50.0);
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        let plan =
            preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(
            plan.reason, "terminal_value=Some(Number(1.0))",
            "default when nothing is stored"
        );
        let stored: lce_planner_api::Settings =
            serde_json::from_str(r#"{"terminal_value": 5}"#).unwrap();
        c.optimizer
            .planner_settings
            .insert("test-settings".into(), stored);
        let plan =
            preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(
            plan.reason, "terminal_value=Some(Number(2.0))",
            "clamped to the declared max"
        );
    }

    #[test]
    fn sidecar_receives_history_estimates_raw_pv_site_and_state_dir() {
        let _guard = crate::acsolar::test_guard();
        use std::io::{BufRead, Read, Write};
        let dir = std::env::temp_dir().join(format!("lce-sidecar-input-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!("{{\"t\":{t},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}
"),
        )
        .unwrap();
        let mut s = st_with(50.0);
        for p in s.prices.next_slots.iter_mut().skip(48) {
            p.estimated = true;
        }
        let est = s.prices.next_slots[48].start as i64;
        let pv_t = s.prices.next_slots[0].start;
        s.solar.next_hours = vec![crate::telemetry::SolarSlot {
            start: pv_t,
            local_hhmm: String::new(),
            power_w: 2000.0,
        }];
        let site = lce_planner_api::Site {
            latitude: 55.3,
            longitude: 10.3,
            pv_strings: vec![lce_planner_api::PvString {
                kwp: 8.75,
                tilt_deg: 27.0,
                azimuth_deg: 173.0,
            }],
        };

        // A stub sidecar: capture the request body, answer 500 so the host
        // falls back to greedy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/plan", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (c, _) = listener.accept().unwrap();
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(20)));
            let mut r = std::io::BufReader::new(c);
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).unwrap();
            let _ = r.get_mut().write_all(
                b"HTTP/1.1 500 stub
Content-Length: 0
Connection: close

",
            );
            String::from_utf8(body).unwrap()
        });
        let ctx = PlannerContext {
            history_dir: Some(dir.clone()),
            site: Some(site.clone()),
            running_w: None,
            balancing: Vec::new(),
        };
        let plan = preview_plan_with_inputs(&cfg_opt(), &s, &url, None, None, &ctx);
        assert!(plan.is_some(), "the greedy fallback still plans");
        let body = server.join().unwrap();
        let pin: lce_planner_api::PlannerInput =
            serde_json::from_str(&body).expect("PlannerInput json");
        assert_eq!(pin.history.len(), 1);
        assert_eq!(pin.history[0].load, 400.0);
        assert_eq!(pin.estimated_from, Some(est));
        assert_eq!(pin.pv_raw, vec![(pv_t as i64, 2000.0)]);
        assert_eq!(pin.site, Some(site));
        let sd = pin.state_dir.expect("state_dir");
        assert!(
            std::path::Path::new(&sd).is_dir() && sd.contains("planners"),
            "{sd}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optimizer_emits_nonzero_setpoint_when_price_spread() {
        // At 50% with cheap/expensive slots we expect a plan; the current
        // slot may be charge/discharge/idle depending on time, but the plan
        // must contain both a charge and a discharge and a nonzero magnitude.
        let c = cfg_opt();
        let s = st_with(50.0);
        let (w, reason, plan) = compute_optimized(&c, &s);
        assert!(!plan.slots.is_empty(), "plan empty: {reason}");
        let has_charge = plan
            .slots
            .iter()
            .any(|x| x.intent == crate::optimizer::Intent::Charge);
        let has_discharge = plan
            .slots
            .iter()
            .any(|x| x.intent == crate::optimizer::Intent::Discharge);
        assert!(
            has_charge && has_discharge,
            "charge={has_charge} discharge={has_discharge}"
        );
        // reason mentions optimize
        assert!(reason.contains("optimize"));
        let _ = w;
    }

    #[test]
    fn optimizer_never_plans_through_the_reserve() {
        let c = cfg_opt();
        // Floor = max(reserve 20, absolute_min 10 − margin 0) = 20%. Start
        // midway between the floor and 100% so there is room to sell down to
        // it; discharges are power-clamped per slot and stop at the floor.
        let floor = 0.20;
        let s = st_with(floor * 100.0 + 45.0);
        let (_w, _r, plan) = compute_optimized(&c, &s);
        let mut wh = 15000.0 * s.battery.soc_percent / 100.0;
        for slot in &plan.slots {
            wh += slot.power_w * 0.25;
            assert!(wh >= 15000.0 * floor - 1.0, "floor crossed at {:?}", slot);
        }
    }

    /// Invariant under both planners: whenever the pack is below the
    /// optimizer cap and there are cheap non-solar slots inside the sale
    /// blocks' window, the plan must CHARGE — not just sleep. Sleep is for
    /// slots that need no energy flow; waking up to buy a cheap night block
    /// is the whole point of the cost optimizer.
    #[test]
    fn both_planners_charge_on_cheap_non_solar_slots() {
        let _guard = crate::acsolar::test_guard();
        let mut c = cfg_opt();
        c.sleep.enabled = true; // default on: sleep is allowed in the test
        let mut s = st_with(40.0); // room below the 95% cap
        s.pv.power_w = 0.0; // no solar in the forecast
        for planner in ["greedy", "dp"] {
            let plan =
                preview_plan_with_inputs(&c, &s, planner, None, None, &PlannerContext::default())
                    .unwrap_or_else(|| panic!("{planner}: no plan"));
            let charge: f64 = plan
                .slots
                .iter()
                .filter(|x| {
                    matches!(
                        x.intent,
                        crate::optimizer::Intent::Charge | crate::optimizer::Intent::SelfUse
                    )
                })
                .map(|x| x.power_w.max(0.0) * 0.25)
                .sum();
            assert!(
                charge > 100.0,
                "{planner}: only {charge:.0} Wh planned to charge; slots={:?}",
                plan.slots
                    .iter()
                    .map(|x| (x.price, x.intent))
                    .take(40)
                    .collect::<Vec<_>>()
            );
            // And charging is not swallowed by the sleep pass: the plan must
            // contain a charge slot, not only idle/hold/sleep (what a user
            // reads as "it never charges, it only sleeps").
            let kinds: Vec<&str> = plan
                .slots
                .iter()
                .map(|x| match x.intent {
                    crate::optimizer::Intent::Charge => "charge",
                    crate::optimizer::Intent::SelfUse => "selfuse",
                    crate::optimizer::Intent::Discharge => "discharge",
                    crate::optimizer::Intent::Hold => "hold",
                    crate::optimizer::Intent::Sleep => "sleep",
                    crate::optimizer::Intent::Idle => "idle",
                })
                .collect();
            assert!(
                kinds.iter().any(|k| *k == "charge" || *k == "selfuse"),
                "{planner}: plan has no charge slot at all ({:?})",
                kinds.iter().take(96).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn preview_returns_a_plan_for_greedy_and_dp() {
        let _guard = crate::acsolar::test_guard();
        // The Plan-page preview must produce a plan for both models without
        // applying anything (config is untouched).
        let c = cfg_opt();
        let s = st_with(50.0);
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default())
            .expect("greedy plan");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
            .expect("dp plan");
        assert!(!g.slots.is_empty() && !d.slots.is_empty());
        assert!(g.reason.contains("optimize"), "greedy reason: {}", g.reason);
        assert!(d.reason.starts_with("dp"), "dp reason: {}", d.reason);
    }

    #[test]
    fn preview_greedy_and_dp_differ_on_a_spread() {
        let _guard = crate::acsolar::test_guard();
        // The whole point of the Plan-page model switch: the two models must
        // produce different schedules on the same input. Use a day with two
        // peaks and a cheap night so the DP's global optimum differs from the
        // greedy bars.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 60.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..192)
            .map(|i| {
                let p = match i {
                    0..=23 => 0.08,    // cheap night
                    24..=39 => 0.55,   // morning peak
                    40..=151 => 0.20,  // flat day
                    152..=167 => 0.70, // evening peak (best)
                    _ => 0.30,
                };
                PriceSlot {
                    start: (now + i * 900) as u64,
                    local_hhmm: String::new(),
                    eur_kwh: p,
                    estimated: false,
                }
            })
            .collect();
        let c = cfg_opt();
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default())
            .expect("greedy");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
            .expect("dp");
        let sig = |p: &crate::optimizer::Plan| -> Vec<(i64, i32)> {
            p.slots
                .iter()
                .map(|s| (s.start, s.power_w as i32))
                .collect()
        };
        assert_ne!(sig(&g), sig(&d), "greedy and dp produced identical plans");
    }

    #[test]
    fn dp_standby_hurdle_holds_until_the_bleed_estimate_settles() {
        let _guard = crate::acsolar::test_guard();
        // A marginal discharge into one dear quarter breaks a sleep run.
        // While the bleed measurement is still settling (one fresh sample),
        // `sleep.doze_pv_w` stays the DP's standby hurdle and blocks it;
        // once settled, the measured draw replaces the hurdle and the
        // discharge — which pays for itself — is planned. That is the
        // coverage idle_cost_w loses during settled measured-bleed
        // operation.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 50.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 100.0;
        s.prices.next_slots = (0..96)
            .map(|i| {
                let p = if i == 48 { 0.45 } else { 0.20 };
                PriceSlot {
                    start: (now + i * 900) as u64,
                    local_hhmm: String::new(),
                    eur_kwh: p,
                    estimated: false,
                }
            })
            .collect();
        // A measured bleed well under the ~150 W doze threshold (a fresh
        // estimate at 60 W).
        s.policy.self_consumption_w = 60.0;
        let c = cfg_opt();
        let mut plan_at = |settled: bool| {
            s.policy.bleed_settled = settled;
            preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
                .expect("dp plan")
        };
        let early = plan_at(false);
        assert_eq!(
            early.slots[48].intent,
            crate::optimizer::Intent::Sleep,
            "unsettled: the standby hurdle keeps the sleep run ({})",
            early.reason
        );
        let settled = plan_at(true);
        assert_eq!(
            settled.slots[48].intent,
            crate::optimizer::Intent::Discharge,
            "settled: the measured bleed frees the discharge ({})",
            settled.reason
        );
        // Neither state churns the pack: no marginal charge/discharge
        // cycling beyond the one house-sized discharge at the peak.
        for (name, p) in [("unsettled", &early), ("settled", &settled)] {
            assert!(
                p.slots
                    .iter()
                    .all(|s| s.intent != crate::optimizer::Intent::Charge),
                "{name}: the plan charges for nothing ({})",
                p.reason
            );
            assert!(
                p.slots
                    .iter()
                    .filter(|s| s.intent == crate::optimizer::Intent::Discharge)
                    .count()
                    <= 1,
                "{name}: more than one discharge slot ({})",
                p.reason
            );
        }
    }

    #[test]
    fn load_margin_plans_for_more_house_load() {
        let _guard = crate::acsolar::test_guard();
        // With selling off a DP discharge is sized to the house, so a 50 %
        // load margin must show as 50 % larger discharges in the peak.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 80.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..96)
            .map(|i| {
                let p = if (40..56).contains(&i) { 0.60 } else { 0.10 };
                PriceSlot {
                    start: (now + i * 900) as u64,
                    local_hhmm: String::new(),
                    eur_kwh: p,
                    estimated: false,
                }
            })
            .collect();
        let max_dis = |margin: f64| -> f64 {
            let mut c = cfg_opt();
            c.optimizer.load_margin_percent = margin;
            let p = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default())
                .expect("dp");
            p.slots.iter().map(|s| -s.power_w).fold(0.0, f64::max)
        };
        let (base, more) = (max_dis(0.0), max_dis(50.0));
        assert!(base > 400.0 && base < 600.0, "base discharge {base}");
        assert!(
            more > base * 1.35,
            "margin did not raise the discharge: {base} -> {more}"
        );
    }

    #[test]
    fn plugin_planner_gets_the_load_margin_and_pv_routing() {
        let _guard = crate::acsolar::test_guard();
        // Like the built-ins, a registered plugin must see the current load
        // scaled by `load_margin_percent` in `load_now_w` (it used to get the
        // raw load while greedy/dp planned for the margined one).
        let mut s = st_with(50.0);
        s.load.net_w = 2000.0;
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        c.optimizer.load_margin_percent = 0.0;
        preview_plan_with_inputs(&c, &s, "test-recorder", None, None, &ctx).expect("plan");
        let rec = crate::planners::take_recorded_plugin_input().expect("plugin was called");
        assert_eq!(rec.load_now_w, 2000.0);
        assert!(
            rec.load.is_empty(),
            "no learned forecast: the current load is the load input"
        );
        c.optimizer.load_margin_percent = 20.0;
        preview_plan_with_inputs(&c, &s, "test-recorder", None, None, &ctx).expect("plan");
        let rec = crate::planners::take_recorded_plugin_input().expect("plugin was called");
        assert_eq!(
            rec.load_now_w, 2400.0,
            "20 % load margin on the plugin's load_now_w"
        );
        // Same test: the recorder is shared, so a second one would race it.
        for on in [false, true] {
            c.optimizer.pv_routing = on;
            let p = preview_plan_with_inputs(&c, &s, "test-recorder", None, None, &ctx);
            let rec = crate::planners::take_recorded_plugin_input().expect("plugin was called");
            assert!(p.is_some());
            assert_eq!(rec.pv_routing, on);
        }
    }

    #[cfg(feature = "pendulum")]
    #[test]
    fn pendulum_plans_what_the_schedule_runs() {
        let _guard = crate::acsolar::test_guard();
        use crate::optimizer::Intent;
        // 4 kW of sun over a 500 W house, all day.
        let mut s = st_with(50.0);
        s.solar.next_hours = (0..30)
            .map(|h| crate::telemetry::SolarSlot {
                start: s.prices.next_slots[0].start + h * 3600,
                local_hhmm: String::new(),
                power_w: 4000.0,
            })
            .collect();
        let mut c = cfg_opt();
        let plan = |c: &PolicyConfig| {
            preview_plan_with_inputs(c, &s, "pendulum", None, None, &PlannerContext::default())
                .expect("plan")
        };
        let p = plan(&c);
        assert!(p.reason.contains("pendulum"), "{}", p.reason);
        assert!(p.slots.iter().any(|s| s.power_w > 0.0), "{}", p.reason);
        // Idle, and a charge target the pack has passed: the host runs 0 W, so
        // the surplus must not be planned into the pack.
        for code in [0x00, 20] {
            c.override_slots = vec![code; 96];
            for s in plan(&c).slots {
                assert_eq!((s.intent, s.power_w), (Intent::Idle, 0.0), "{code}");
            }
        }
    }
}

#[cfg(test)]
mod bank_tests {
    use super::*;
    use crate::config::{ControlConfig, FuseGuardConfig, PolicyConfig, Store as ConfigStore};
    use crate::control::Applied;
    use crate::telemetry::{CanBattery, Store as TelemStore};
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct StaticSource {
        policy: std::sync::RwLock<PolicyConfig>,
        control: ControlConfig,
        ext: std::sync::RwLock<Option<ExternalDirective>>,
    }

    impl PolicySource for StaticSource {
        fn policy(&self) -> PolicyConfig {
            self.policy.read().unwrap().clone()
        }

        fn site(&self) -> Option<lce_planner_api::Site> {
            // Equatorial noon, independent of the test clock.
            let seconds = crate::telemetry::now_unix() % 86400;
            Some(lce_planner_api::Site {
                latitude: 0.0,
                longitude: 180.0 - seconds as f64 / 240.0,
                pv_strings: vec![],
            })
        }

        fn control(&self) -> ControlConfig {
            self.control.clone()
        }

        fn external_directive(&self, _now: u64) -> Option<ExternalDirective> {
            self.ext.read().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct RecordingState {
        confirmed_w: Option<i32>,
        last_result: String,
        /// (watts, reason, was_safety)
        calls: Vec<(i32, String, bool)>,
        pokes: usize,
    }

    struct RecordingActuator {
        writes_enabled: bool,
        state: Mutex<RecordingState>,
    }

    impl RecordingActuator {
        fn new(writes_enabled: bool) -> Arc<Self> {
            Arc::new(Self {
                writes_enabled,
                state: Mutex::new(RecordingState::default()),
            })
        }

        fn record(&self, watts: i32, reason: &str, safety: bool) {
            let mut st = self.state.lock().unwrap();
            st.calls.push((watts, reason.to_string(), safety));
            st.confirmed_w = Some(watts);
            st.last_result = format!("{watts} W -> written+verified");
        }
    }

    impl Actuator for RecordingActuator {
        fn apply(&self, watts: i32, reason: &str) {
            self.record(watts, reason, false);
        }

        fn apply_safety(&self, watts: i32, reason: &str) {
            self.record(watts, reason, true);
        }

        fn poke(&self) {
            self.state.lock().unwrap().pokes += 1;
        }

        fn status(&self) -> Applied {
            let st = self.state.lock().unwrap();
            Applied {
                writes_enabled: self.writes_enabled,
                write_count: st.calls.len() as u64,
                last_result: st.last_result.clone(),
                confirmed_w: st.confirmed_w,
                ..Default::default()
            }
        }
    }

    struct Fixture {
        dir: PathBuf,
        mcu: PathBuf,
        telem: Arc<TelemStore>,
        act: Arc<RecordingActuator>,
        sleep: Arc<crate::sleep::SleepController>,
        src: Arc<StaticSource>,
        engine: Engine,
        run: EngineState,
    }

    impl Fixture {
        fn new(tag: &str, writes_enabled: bool) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("emaldo-policy-bank-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let mcu = dir.join("mcu");
            std::fs::create_dir_all(&mcu).unwrap();
            for n in ["inverter_0", "inverter_1", "inverter_2"] {
                std::fs::write(mcu.join(n), "1").unwrap();
            }
            let cfg_path = dir.join("config.json");
            std::fs::write(
                &cfg_path,
                format!(
                    r#"{{"driver": {{"control": {{"writes_enabled": {writes_enabled}}}, "policy": {{"sleep": {{"mcu_dir": "{}"}}}}}}}}"#,
                    mcu.display()
                ),
            )
            .unwrap();
            let cfg = ConfigStore::load(&cfg_path).unwrap();
            // These tests do sleep/wake transitions in compressed time;
            // the anti-pendling cooldown (default 30 s) would block the
            // wakes, so it is off here. The cooldown itself has its own
            // sleep-side tests.
            {
                let mut c = cfg.get();
                c.policy.sleep.min_toggle_cooldown_secs = 0;
                cfg.save(&c).unwrap();
            }
            let telem = TelemStore::new();
            set_bank(&telem, true);

            let policy = PolicyConfig {
                enabled: true,
                mode: "charge".into(),
                charge_limit_w: 1500,
                reserve_percent: 20.0,
                sleep: cfg.get().policy.sleep,
                derate: crate::config::DerateConfig {
                    enabled: false,
                    ..Default::default()
                },
                fuse_guard: FuseGuardConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            };
            let control = ControlConfig {
                writes_enabled,
                min_write_interval_ms: 0,
                ..Default::default()
            };
            let act = RecordingActuator::new(writes_enabled);
            let sleep = crate::sleep::SleepController::new_detached(cfg, telem.clone());
            let src = Arc::new(StaticSource {
                policy: std::sync::RwLock::new(policy),
                control,
                ext: std::sync::RwLock::new(None),
            });
            // Construct without Engine::new so no 5 s background thread runs.
            let engine =
                Engine::new_detached(src.clone(), telem.clone(), act.clone(), Some(sleep.clone()));
            Self {
                dir,
                mcu,
                telem,
                act,
                sleep,
                src,
                engine,
                run: EngineState::new(),
            }
        }

        fn tick(&mut self) {
            // Keep the shared timestamp fresh via a non-CAN update, as a live
            // meter or UI poll would.
            self.telem.update(|_| {});
            self.engine.tick(&mut self.run);
        }

        fn switch_states(&self) -> Vec<String> {
            ["inverter_0", "inverter_1", "inverter_2"]
                .iter()
                .map(|n| std::fs::read_to_string(self.mcu.join(n)).unwrap())
                .collect()
        }

        fn cleanup(self) {
            let _ = std::fs::remove_dir_all(self.dir);
        }
    }

    /// Two expected seats. `ready = false` leaves seat 2 silent (31 s old)
    /// while seat 1 keeps answering.
    fn set_bank(telem: &TelemStore, ready: bool) {
        let now = crate::telemetry::now_unix();
        telem.update(|s| {
            s.can.enabled = true;
            s.can.active_poll = true;
            s.can.expected_seats = vec![(1, 1), (1, 2)];
            s.can.batteries = (1..=2)
                .map(|position| CanBattery {
                    cabinet: 1,
                    position,
                    last_seen: if ready || position == 1 {
                        now
                    } else {
                        now - 31
                    },
                    ..Default::default()
                })
                .collect();
            s.battery.modules = 2;
            s.battery.soc_percent = 50.0;
        });
    }

    fn meter_fixture() -> (PolicyConfig, crate::telemetry::State) {
        let mut c = PolicyConfig::default();
        c.sleep.daylight = "meter".into();
        c.sleep.prewake_secs = 60;
        c.optimizer.max_soc_percent = 100.0;
        c.optimizer.self_consumption_w = 200.0;
        c.derate.enabled = true;
        c.derate.soc_full_percent = 99.5;
        let mut s = crate::telemetry::State::default();
        s.battery.modules = 3;
        s.battery.soc_percent = 98.0;
        s.battery.temp_min_c = 22.0;
        s.battery.temp_max_c = 25.0;
        s.battery.power_w = 65.0;
        s.meter.available = true;
        s.meter.net_w = -900.0;
        (c, s)
    }

    #[test]
    fn meter_yields_to_ev_surplus_and_tracks_competing_load() {
        let (mut c, mut s) = meter_fixture();
        s.battery.soc_percent = 50.;
        s.meter.updated_at = 100;
        let active = || ExportWake {
            active: true,
            request: 500.,
            ..Default::default()
        };
        c.ocpp_charger.enabled = true;
        c.ocpp_charger.in_grid_meter = true;
        c.ocpp_charger.charge_mode = crate::ev_control::OcppChargeMode::PvExcess;
        let mut w = active();
        assert_eq!(w.step(&c, &s, 100, false, Some(500), true), None);
        assert!(!w.active);
        c.ocpp_charger.charge_mode = crate::ev_control::OcppChargeMode::Manual;
        c.ocpp_charger.in_grid_meter = false;
        assert_eq!(active().step(&c, &s, 100, false, Some(500), true), None);
        c.ocpp_charger.in_grid_meter = true;
        s.ev.enabled = true;
        s.ev.mode = "pv_excess".into();
        assert_eq!(active().step(&c, &s, 100, false, Some(500), true), None);
        s.ev.mode = "manual".into();
        s.vehicle_w = 1400.;
        s.meter.net_w = 500.;
        assert_eq!(active().step(&c, &s, 100, false, Some(500), true), Some(0));
        s.meter.net_w = 200.;
        assert_eq!(
            active().step(&c, &s, 100, false, Some(500), true),
            Some(300)
        );
    }

    #[test]
    fn meter_invalid_samples_clear_active_charge() {
        let (c, mut s) = meter_fixture();
        for (t, net) in [
            (0, -900.),
            (89, -900.),
            (101, -900.),
            (100, f64::NAN),
            (100, f64::NEG_INFINITY),
        ] {
            let mut w = ExportWake {
                active: true,
                request: 500.,
                ..Default::default()
            };
            s.meter.updated_at = t;
            s.meter.net_w = net;
            assert_eq!(w.step(&c, &s, 100, false, Some(500), true), None);
            assert!(!w.active);
        }
    }

    #[test]
    fn meter_cold_start_and_ev_config_before_first_poll() {
        let (c, mut s) = meter_fixture();
        let mut w = ExportWake::default();
        for t in (100..=160).step_by(5) {
            s.meter.updated_at = t;
            assert_eq!(w.step(&c, &s, t, false, Some(0), true).is_some(), t == 160);
        }
        let f = Fixture::new("meter-ev-start", true);
        let store = ConfigStore::load(&f.dir.join("config.json")).unwrap();
        let mut cfg = store.get();
        cfg.hardware.ev_enabled = true;
        cfg.hardware.ev_charge_mode = "pv_excess".into();
        store.set_runtime(cfg);
        assert!(store.ev_uses_surplus());
    }

    #[test]
    fn meter_reg_noise() {
        let (c, mut s) = meter_fixture();
        for amplitude in [1, 5, 20, 49, 50, 51, 75, 100] {
            let mut w = ExportWake {
                active: true,
                request: 900.,
                ..Default::default()
            };
            let mut cmd = 300;
            for k in 0..144 {
                let t = 100 + k * 5;
                s.meter.updated_at = t;
                s.meter.net_w =
                    (cmd - 300 + if k % 2 == 0 { amplitude } else { -amplitude }) as f64;
                let req = w
                    .step(&c, &s, t, false, Some(cmd), true)
                    .unwrap_or_default();
                cmd = policy_derate(&c, &s, req, t).watts;
                if k == 0 {
                    println!("noise +/-{amplitude} W, first order {cmd} W");
                }
                assert_eq!(cmd, 300);
            }
            // A persistent import must still reduce charging.
            s.meter.net_w = 50.;
            for t in [820, 825] {
                s.meter.updated_at = t;
                let req = w
                    .step(&c, &s, t, false, Some(cmd), true)
                    .unwrap_or_default();
                cmd = policy_derate(&c, &s, req, t).watts;
            }
            assert!(cmd < 300);
        }
    }

    #[test]
    fn meter_release_needs_fresh_export() {
        let (c, mut s) = meter_fixture();
        let mut w = ExportWake {
            active: true,
            request: 900.,
            ..Default::default()
        };
        let mut tick = |t, sample, soc, net, ack| {
            s.meter.updated_at = sample;
            s.meter.net_w = net;
            s.battery.soc_percent = soc;
            let req = w.step(&c, &s, t, false, Some(ack), true).unwrap();
            policy_derate(&c, &s, req, t).watts
        };
        assert_eq!(tick(100, 100, 98., -600., 300), 300);
        assert_eq!(tick(105, 100, 95., -600., 300), 300);
        assert_eq!(tick(110, 110, 95., 0., 300), 300);
        let inc = tick(115, 115, 95., -100., 300);
        assert!(inc > 300 && inc <= 400);
        assert!(tick(120, 120, 95., -100., inc) <= 400);
    }

    #[test]
    fn meter_reg_duplicate() {
        let (c, mut s) = meter_fixture();
        s.battery.soc_percent = 50.;
        s.meter.updated_at = 100;
        s.meter.net_w = 100.;
        let mut w = ExportWake {
            active: true,
            request: 900.,
            ..Default::default()
        };
        assert_eq!(w.step(&c, &s, 100, false, Some(900), true), Some(800));
        assert_eq!(w.step(&c, &s, 105, false, Some(800), true), Some(800));
        assert_eq!(w.step(&c, &s, 111, false, Some(800), true), None);
    }

    #[test]
    fn meter_reg_quarters() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let (mut c, mut s) = meter_fixture();
        c.optimizer.planner = "dp".into();
        let mut plan = Plan {
            keep_eur_kwh: 1.,
            ..Default::default()
        };
        for start in [0, 900, 1800] {
            plan.slots.push(PlanSlot {
                start,
                intent: Intent::Idle,
                sell_w: Some(0.),
                ..Default::default()
            });
        }
        let mut w = ExportWake::default();
        let mut cmd = 0;
        for t in (750..=1860).step_by(5) {
            s.meter.updated_at = t;
            s.meter.net_w = (cmd - 900) as f64;
            let ok = !plan_prewake(&c, &plan, t as i64);
            let req = w.step(&c, &s, t, false, Some(cmd), ok);
            assert_eq!(req.is_some(), t >= 810, "t={t}");
            cmd = policy_derate(&c, &s, req.unwrap_or_default(), t).watts;
        }
        plan.slots[2].sell_w = Some(500.);
        assert!(plan_prewake(&c, &plan, 1750));
    }

    #[test]
    fn meter_reg_retry() {
        let (c, mut s) = meter_fixture();
        let mut w = ExportWake {
            active: true,
            weak: Some(580),
            ..Default::default()
        };
        s.meter.updated_at = 880;
        s.meter.net_w = 200.;
        assert_eq!(w.step(&c, &s, 880, false, Some(0), true), None);
        assert_eq!(w.retry_at, 1180);
        s.meter.net_w = -900.;
        for t in (885..=1240).step_by(5) {
            s.meter.updated_at = t;
            let req = w.step(&c, &s, t, false, Some(0), t != 900);
            assert_eq!(req.is_some(), t == 1240, "t={t}");
        }
    }

    #[test]
    fn meter_wake_requires_continuous_export_and_holds_through_clouds() {
        let mut cfg = PolicyConfig::default();
        cfg.sleep.doze_delay_secs = 30;
        cfg.sleep.prewake_secs = 6; // scale both windows together
        let mut wake = ExportWake::default();
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 1;
        st.battery.soc_percent = 50.0;
        st.meter.available = true;
        st.battery.temp_min_c = 22.0;
        st.meter.net_w = -500.0;
        for t in (100..=150).step_by(5) {
            st.meter.updated_at = t;
            assert_eq!(wake.step(&cfg, &st, t, true, None, true), None);
        }
        assert_eq!(wake.step(&cfg, &st, 161, true, None, true), None);
        for t in (165..225).step_by(5) {
            st.meter.updated_at = t;
            assert_eq!(wake.step(&cfg, &st, t, true, None, true), None);
        }
        st.meter.updated_at = 225;
        assert_eq!(wake.step(&cfg, &st, 225, true, None, true), Some(0));
        for t in (230..=275).step_by(5) {
            st.meter.updated_at = t;
            st.battery.power_w = if t == 240 { 50.0 } else { 0.0 };
            st.meter.net_w = if t == 240 { -500.0 } else { 200.0 };
            let expected = match t {
                240 => Some(150),
                275 => None,
                _ => Some(0),
            };
            assert_eq!(wake.step(&cfg, &st, t, false, Some(0), true), expected);
        }
    }

    #[test]
    fn meter_wake_respects_charge_blocks_and_limits() {
        let cfg = PolicyConfig::default();
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 1;
        st.meter.available = true;
        st.meter.net_w = -500.0;
        st.meter.updated_at = 100;
        let mut w = ExportWake {
            last: 95,
            active: true,
            ..Default::default()
        };
        st.battery.soc_percent = cfg.optimizer.max_soc_percent;
        assert_eq!(w.step(&cfg, &st, 100, false, Some(100), true), None);
        w.active = true;
        w.last = 95;
        st.battery.soc_percent = 50.0;
        st.battery.charge_blocked = true;
        assert_eq!(w.step(&cfg, &st, 100, false, Some(100), true), None);
    }

    #[test]
    fn meter_wake_prices_taper_and_boot_before_starting() {
        let mut cfg = PolicyConfig::default();
        cfg.derate.enabled = true;
        cfg.derate.soc_full_percent = 99.5;
        cfg.optimizer.max_soc_percent = 100.0;
        cfg.optimizer.self_consumption_w = 200.0;
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 1;
        st.battery.soc_percent = 98.0;
        st.battery.temp_min_c = 22.0;
        st.battery.temp_max_c = 25.0;
        st.meter.available = true;
        for (export, asleep, start) in [
            (500.0, false, false),
            (750.0, false, true),
            (750.0, true, false),
            (900.0, true, true),
        ] {
            let mut w = ExportWake::default();
            st.meter.net_w = -export;
            for t in (100..=160).step_by(5) {
                st.meter.updated_at = t;
                let req = w.step(&cfg, &st, t, asleep, Some(0), true);
                assert_eq!(req.is_some(), start && t == 160);
            }
        }
    }

    #[test]
    fn meter_wake_respects_planned_export() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let o = crate::config::OptimizerConfig {
            planner: "dp".into(),
            ..Default::default()
        };
        let mut plan = Plan {
            keep_eur_kwh: 1.0,
            ..Default::default()
        };
        let mut slot = PlanSlot {
            intent: Intent::Sleep,
            sell_w: Some(0.0),
            ..Default::default()
        };
        assert!(can_store_export(&o, &plan, &slot));
        plan.sell_eur_kwh = 0.99;
        assert!(!can_store_export(&o, &plan, &slot));
        plan.sell_eur_kwh = 0.0;
        slot.sell_w = Some(500.0);
        assert!(!can_store_export(&o, &plan, &slot));
        slot.intent = Intent::SelfUse;
        slot.sell_w = Some(0.0);
        assert!(!can_store_export(&o, &plan, &slot));
    }

    #[test]
    fn meter_wake_charges_then_stops_on_meter_loss() {
        meter_charge(true);
    }

    #[test]
    fn meter_wake_idle_without_sleep_controller() {
        meter_charge(false);
    }

    fn meter_charge(sleep: bool) {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let mut f = Fixture::new(if sleep { "meter-wake" } else { "meter-idle" }, true);
        let mut policy = f.engine.src.policy();
        policy.mode = "optimize".into();
        policy.optimizer.planner = "dp".into();
        policy.sleep.daylight = "meter".into();
        policy.sleep.enabled = sleep;
        policy.sleep.prewake_secs = 0;
        if !sleep {
            f.engine.sleep = None;
        }
        let control = f.engine.src.control();
        f.engine.src = Arc::new(StaticSource {
            policy: std::sync::RwLock::new(policy.clone()),
            control,
            ext: std::sync::RwLock::new(None),
        });
        f.sleep.set_desired(sleep, "test");
        f.sleep.tick_for_test();
        assert_eq!(f.sleep.sleeping(), sleep);
        let now = crate::telemetry::now_unix();
        f.telem.update(|s| {
            s.meter.available = true;
            s.meter.net_w = -500.0;
            s.battery.temp_min_c = 22.0;
            s.meter.updated_at = now - 5;
        });
        let plan = Plan {
            slots: vec![PlanSlot {
                start: (now / 900 * 900) as i64,
                intent: if sleep { Intent::Sleep } else { Intent::Idle },
                sell_w: Some(0.0),
                ..Default::default()
            }],
            keep_eur_kwh: 1.0,
            ..Default::default()
        };
        f.run.plan_cache = Some((
            PlanKey::new(&policy, &f.telem.current(), now, balancing_fingerprint(&[])),
            plan,
        ));
        f.run.export_wake.since = Some(now - 65);
        f.run.export_wake.last = now - 10;
        f.tick();
        f.sleep.tick_for_test();
        assert!(!f.sleep.sleeping());
        assert_eq!(
            f.act.status().confirmed_w,
            Some(if sleep { 0 } else { 150 })
        );
        f.telem.update(|s| {
            s.meter.updated_at = now;
            if !sleep {
                s.meter.net_w = -350.0;
            }
        });
        f.tick();
        assert_eq!(
            f.act.status().confirmed_w,
            Some(if sleep { 150 } else { 255 })
        );
        f.telem.update(|s| s.meter.available = false);
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(0));
        // A pending or failed zero cannot authorize Sleep.
        f.act.state.lock().unwrap().confirmed_w = None;
        f.tick();
        f.sleep.tick_for_test();
        assert!(!f.sleep.sleeping());
        f.act.state.lock().unwrap().confirmed_w = Some(0);
        f.tick();
        f.sleep.tick_for_test();
        assert_eq!(f.sleep.sleeping(), sleep);
    }

    fn bank_events(telem: &TelemStore) -> Vec<String> {
        telem
            .events()
            .into_iter()
            .filter(|e| e.source == "policy" && e.message.contains("BAK bank"))
            .map(|e| format!("{}: {}", e.level, e.message))
            .collect()
    }

    #[test]
    fn bank_loss_holds_zero_retries_stop_keeps_sleep_heartbeat_and_recovers() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("cycle", true);

        // Healthy bank: normal 1500 W charge command reaches the actuator.
        f.tick();
        {
            let st = f.act.state.lock().unwrap();
            assert_eq!(st.calls.len(), 1);
            assert_eq!((st.calls[0].0, st.calls[0].2), (1500, false));
        }
        assert!(!f.run.missing_bank);

        // One seat goes stale while the shared clock stays fresh: hold 0 W.
        set_bank(&f.telem, false);
        f.tick();
        {
            let st = f.act.state.lock().unwrap();
            assert_eq!(st.calls.len(), 2);
            assert_eq!(st.calls[1].0, 0);
            assert!(st.calls[1].2, "must go through the safety path");
            assert_eq!(st.calls[1].1, "watchdog: incomplete BAK bank");
        }
        assert!(f.run.missing_bank);
        assert!(f.run.last_sent.is_none());
        assert!(f.run.plan_cache.is_none());
        let ps = f.telem.current().policy;
        assert_eq!((ps.mode.as_str(), ps.setpoint_w), ("watchdog", 0));
        assert_eq!(
            bank_events(&f.telem),
            ["error: BAK bank incomplete or stale; holding zero"]
        );

        // An unverified stop is retried on the next tick, even though the
        // bank is still missing and missing_bank is already latched.
        {
            let mut st = f.act.state.lock().unwrap();
            st.confirmed_w = None;
            st.last_result = "timeout".into();
        }
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 3);

        // Once 0 W is verified, further ticks do not spam the bus or re-alarm.
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 3);
        assert_eq!(bank_events(&f.telem).len(), 1);

        // Asleep during CAN loss: the policy keeps beating the sleep
        // controller's heartbeat so the MCU's auto-revert is re-asserted
        // instead of the 30 s dead-man waking the inverters.
        f.sleep.set_desired(true, "planned slot");
        f.sleep.tick_for_test();
        assert_eq!(f.switch_states(), ["0", "0", "0"]);
        f.telem.update(|s| s.sleep.sleeping = true);
        std::fs::write(f.mcu.join("inverter_0"), "1").unwrap();
        f.sleep.force_reassert_due_for_test();
        let pokes_before = f.act.state.lock().unwrap().pokes;

        f.tick();
        f.sleep.tick_for_test();
        assert_eq!(f.switch_states(), ["0", "0", "0"]);
        assert!(f.sleep.sleeping());
        assert!(f.act.state.lock().unwrap().pokes > pokes_before);
        assert_eq!(
            f.act.state.lock().unwrap().calls.len(),
            3,
            "no setpoint writes against sleeping inverters"
        );

        // Every seat reports again: recovery event and normal charging resume.
        set_bank(&f.telem, true);
        f.sleep.set_desired(false, "slot ended");
        f.sleep.tick_for_test();
        assert_eq!(f.switch_states(), ["1", "1", "1"]);
        f.tick();
        assert!(!f.run.missing_bank);
        assert_eq!(
            bank_events(&f.telem),
            [
                "error: BAK bank incomplete or stale; holding zero",
                "info: BAK bank reporting again",
            ]
        );
        let st = f.act.state.lock().unwrap();
        assert_eq!(st.calls.last().unwrap().0, 1500);
        assert!(!st.calls.last().unwrap().2);
        drop(st);
        f.cleanup();
    }

    #[test]
    fn water_in_the_cabinet_stops_the_battery_until_the_alarm_ends() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("water", true);
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls[0].0, 1500);

        let pokes_before_water = f.act.state.lock().unwrap().pokes;
        f.telem
            .set_water_alarm_for_test(true, Some(std::time::Instant::now()));
        f.tick();
        {
            let st = f.act.state.lock().unwrap();
            assert_eq!(st.calls.len(), 2);
            assert_eq!((st.calls[1].0, st.calls[1].2), (0, true));
            assert_eq!(st.calls[1].1, "watchdog: water in the battery cabinet");
        }
        let ps = f.telem.current().policy;
        assert_eq!((ps.mode.as_str(), ps.setpoint_w), ("watchdog", 0));
        assert!(ps.summary.starts_with("WATER"), "{}", ps.summary);
        assert!(bank_events(&f.telem).is_empty(), "the bank itself is fine");
        f.sleep.tick_for_test();
        assert_eq!(f.switch_states(), ["0", "0", "0"]);

        assert_eq!(
            f.act.state.lock().unwrap().pokes,
            pokes_before_water,
            "water path never pokes the setpoint dead-man"
        );
        f.telem.set_water_alarm_for_test(false, None);
        f.sleep.set_desired(false, "alarm over");
        f.sleep.tick_for_test();
        assert_eq!(f.switch_states(), ["1", "1", "1"]);
        f.tick();
        assert_eq!(
            f.act.state.lock().unwrap().calls.last().unwrap().0,
            1500,
            "charging goes on"
        );
        f.cleanup();
    }

    #[test]
    fn solar0407_strong_export_keeps_controller_bank_loss_and_recovery() {
        let _g = crate::acsolar::test_guard();
        let mut f = Fixture::new("solar0407-bank", true);
        crate::acsolar::configure(&crate::config::ExternalPvConfig {
            enabled: true,
            host: "offline.invalid".into(),
            planning: crate::config::AcPlanning::Net,
            topology_confirmed: true,
            external_limit_w: 24500,
            ..Default::default()
        });
        let c = crate::acsolar::current_config().unwrap();
        crate::acsolar::publish_checked(&c, Some(3000.0), false);
        f.telem.update(|s| {
            s.load.derived = true;
            s.load.net_w = 600.0;
            s.grid.net_w = -2400.0;
            s.grid.updated_at = crate::telemetry::now_unix();
            crate::telemetry::derive_load(s);
        });
        assert_eq!(f.telem.current().load.net_w, -2400.0);
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(1500));
        set_bank(&f.telem, false);
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(0));
        set_bank(&f.telem, true);
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(1500));
        // Losing optional PV cannot strand manual autonomous operation.
        crate::acsolar::publish_checked(&c, None, true);
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(1500));
        f.src.policy.write().unwrap().mode = "discharge".into();
        f.tick();
        // Selling is disabled: a following discharge correctly stands down
        // while PV already covers the house. Import then permits discharge.
        assert_eq!(f.act.status().confirmed_w, Some(0));
        f.telem.update(|s| {
            s.grid.net_w = 3000.0;
            s.grid.updated_at = crate::telemetry::now_unix();
            crate::telemetry::derive_load(s);
        });
        // Advance only the detached fixture's settle clock; the production
        // follower correctly refuses an immediate response to a new sample.
        f.run.follower.moved_at -= 60;
        f.tick();
        assert!(f.act.status().confirmed_w.unwrap() < 0);
        f.src.policy.write().unwrap().mode = "idle".into();
        f.tick();
        assert_eq!(f.act.status().confirmed_w, Some(0));
        f.cleanup();
    }

    #[test]
    fn bank_startup_without_first_report_holds_zero() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("startup", true);
        f.telem.update(|s| {
            s.can.batteries.clear();
            s.battery.modules = 0;
        });
        f.tick();
        let st = f.act.state.lock().unwrap();
        assert_eq!(st.calls.len(), 1);
        assert_eq!(st.calls[0].0, 0);
        assert!(st.calls[0].2);
        assert_eq!(f.telem.current().policy.setpoint_w, 0);
        drop(st);
        f.cleanup();
    }

    #[test]
    fn bank_loss_read_only_alarms_without_writing() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("ro", false);
        set_bank(&f.telem, false);
        f.tick();
        assert!(f.act.state.lock().unwrap().calls.is_empty());
        assert_eq!(f.telem.current().policy.mode, "watchdog");
        assert_eq!(
            bank_events(&f.telem),
            ["error: BAK bank incomplete or stale; holding zero"]
        );
        f.cleanup();
    }

    #[test]
    fn external_directive_drives_auto_mode_wakes_inverters_and_stops_on_release() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("ext-auto", true);
        f.src.policy.write().unwrap().mode = "auto".into();
        // Hands-off auto: no writes on tick.
        f.tick();
        assert!(f.act.state.lock().unwrap().calls.is_empty());

        // Active balancing directive in hands-off auto writes its setpoint
        // and keeps the inverters awake even when sleep was requested.
        f.sleep.set_desired(true, "planned sleep");
        f.sleep.tick_for_test();
        assert!(f.sleep.sleeping());
        *f.src.ext.write().unwrap() = Some(ExternalDirective {
            source: "gridrewards".into(),
            watts: -2000,
            reason: "m1 mfrr-up: -2000 W".into(),
            inhibit_sleep: true,
            updated_unix: crate::telemetry::now_unix(),
            fast: false,
        });
        f.tick();
        f.sleep.tick_for_test();
        {
            let st = f.act.state.lock().unwrap();
            assert_eq!(st.calls.len(), 1);
            assert_eq!(st.calls[0].0, -2000);
            assert!(st.calls[0].1.contains("gridrewards"));
        }
        assert!(!f.sleep.sleeping(), "inhibit wakes sleeping inverters");
        assert_eq!(f.switch_states(), ["1", "1", "1"]);
        // Steady directive: no duplicate writes.
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 1);

        // Directive ends (task finished): one safety 0 W write stops the
        // latched setpoint in hands-off auto mode, then silence again.
        *f.src.ext.write().unwrap() = None;
        f.tick();
        f.tick();
        {
            let st = f.act.state.lock().unwrap();
            assert_eq!(st.calls.len(), 2);
            assert_eq!(st.calls[1].0, 0);
            assert!(st.calls[1].2, "release uses the safety path");
            assert!(st.calls[1].1.contains("external override ended"));
        }
        f.cleanup();
    }

    #[test]
    fn small_nonfast_refinements_wait_for_keepalive_but_real_steps_write() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("ext-deadband", true);
        f.src.policy.write().unwrap().mode = "auto".into();
        let set_ext = |slot: &std::sync::RwLock<Option<ExternalDirective>>, w: i32| {
            *slot.write().unwrap() = Some(ExternalDirective {
                source: "gridrewards".into(),
                watts: w,
                reason: "m1 mfrr-up".into(),
                inhibit_sleep: true,
                updated_unix: crate::telemetry::now_unix(),
                fast: false,
            });
        };
        set_ext(&f.src.ext, -1000);
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 1);
        for w in [-995, -1004, -998, -1002] {
            set_ext(&f.src.ext, w);
            f.tick();
        }
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 1);
        // A real 15 W step from last_sent (-1000) writes immediately.
        set_ext(&f.src.ext, -985);
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 2);
        assert_eq!(f.act.state.lock().unwrap().calls[1].0, -985);
        // Zero always writes immediately.
        set_ext(&f.src.ext, 0);
        f.tick();
        assert_eq!(f.act.state.lock().unwrap().calls.len(), 3);
        assert_eq!(f.act.state.lock().unwrap().calls[2].0, 0);
        f.cleanup();
    }

    #[test]
    fn stale_external_directive_is_ignored_and_bak_loss_still_wins() {
        let _guard = crate::acsolar::test_guard();
        let mut f = Fixture::new("ext-stale", true);
        f.src.policy.write().unwrap().mode = "auto".into();
        // 60 s old directive: ignored.
        *f.src.ext.write().unwrap() = Some(ExternalDirective {
            source: "gridrewards".into(),
            watts: -2000,
            reason: "stale".into(),
            inhibit_sleep: true,
            updated_unix: crate::telemetry::now_unix() - 60,
            fast: false,
        });
        f.tick();
        assert!(f.act.state.lock().unwrap().calls.is_empty());

        // Fresh directive while a BAK seat goes stale: the bank watchdog
        // still holds 0 W through the safety path.
        *f.src.ext.write().unwrap() = Some(ExternalDirective {
            source: "gridrewards".into(),
            watts: -2000,
            reason: "live".into(),
            inhibit_sleep: true,
            updated_unix: crate::telemetry::now_unix(),
            fast: false,
        });
        set_bank(&f.telem, false);
        f.tick();
        let st = f.act.state.lock().unwrap();
        assert_eq!(st.calls.len(), 1);
        assert_eq!(st.calls[0].0, 0);
        assert!(st.calls[0].2);
        drop(st);
        f.cleanup();
    }

    #[test]
    fn doze_idle_watts_counts_hard_limit_held_charge_as_idle() {
        let dir = std::env::temp_dir().join(format!("emaldo-idlew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let limits = crate::hardlimits::LimitStore::load(&dir);
        let mut cfg = PolicyConfig::default();
        cfg.derate.enabled = false;
        cfg.fuse_guard.enabled = false;

        let now = crate::telemetry::now_unix();
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 3;
        st.battery.soc_percent = 96.0; // above default 95% hard-limit cap
        st.updated_at = now;

        assert_eq!(
            doze_idle_watts(&cfg, &st, Some(&limits), 170, now),
            0,
            "170 W charge held to 0 W by SOC cap is idle for doze"
        );
        st.battery.soc_percent = 50.0;
        assert_eq!(doze_idle_watts(&cfg, &st, Some(&limits), 170, now), 170);
        st.battery.soc_percent = 96.0;
        assert_eq!(doze_idle_watts(&cfg, &st, None, 170, now), 170);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_work_prewake_ignores_idle_and_clamped_slots() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let mut cfg = PolicyConfig::default();
        cfg.sleep.prewake_secs = 60;
        let dir = std::env::temp_dir().join(format!("emaldo-wpw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let limits = crate::hardlimits::LimitStore::load(&dir);

        let t0 = 1_780_000_000u64 - 1_780_000_000u64 % 3600;
        let now_i = (t0 + 900) as i64;
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 3;
        st.battery.soc_percent = 50.0;
        st.updated_at = now_i as u64;

        let mut plan = Plan {
            slots: vec![PlanSlot {
                start: now_i + 30,
                intent: Intent::Idle,
                power_w: 0.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            plan_prewake(&cfg, &plan, now_i),
            "broad prewake sees non-Sleep Idle"
        );
        assert!(
            !plan_work_prewake(&cfg, &plan, &st, Some(&limits), now_i),
            "zero-watt Idle slot must not pre-wake doze"
        );

        plan.slots.push(PlanSlot {
            start: now_i + 45,
            intent: Intent::Charge,
            power_w: 500.0,
            ..Default::default()
        });
        assert!(plan_work_prewake(&cfg, &plan, &st, Some(&limits), now_i));

        st.battery.soc_percent = 96.0;
        assert!(
            !plan_work_prewake(&cfg, &plan, &st, Some(&limits), now_i),
            "charge clamped to 0 by hard limits must not pre-wake doze"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doze_holds_through_zero_power_idle_slot_boundaries() {
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let pol_cfg = PolicyConfig::default();
        let sc = &pol_cfg.sleep;
        let t = 1_780_000_000u64 - 1_780_000_000u64 % 3600; // top of an hour
        let mut g = DaylightGate::default();
        let idle_ctx = GateCtx {
            sun_up: true,
            planned_sleep: false,
            wake_soon: false,
            idle: true,
        };
        assert!(matches!(g.decide(sc, &idle_ctx, 0.0, t), Gate::Abstain));
        assert!(matches!(
            g.decide(sc, &idle_ctx, 0.0, t + 300),
            Gate::Doze(_)
        ));

        // Plan consisting only of zero-watt non-Sleep Idle slots across the
        // next 50 minutes (within this hour -> no hourly PV probe).
        let mut plan = Plan::default();
        for k in 0..=14i64 {
            plan.slots.push(PlanSlot {
                start: t as i64 + k * 900,
                intent: Intent::Idle,
                power_w: 0.0,
                ..Default::default()
            });
        }
        let mut st = crate::telemetry::State::default();
        st.battery.modules = 3;
        st.battery.soc_percent = 50.0;

        let mut broad_prewake_hits = 0;
        for now in (t + 300..=t + 3300).step_by(15) {
            st.updated_at = now;
            let broad = plan_prewake(&pol_cfg, &plan, now as i64);
            if broad {
                broad_prewake_hits += 1;
            }
            let ws = plan_work_prewake(&pol_cfg, &plan, &st, None, now as i64);
            assert!(
                matches!(
                    g.decide(
                        sc,
                        &GateCtx {
                            wake_soon: ws,
                            ..idle_ctx
                        },
                        0.0,
                        now
                    ),
                    Gate::Doze(_)
                ),
                "doze broke at {now}"
            );
        }
        assert!(
            broad_prewake_hits >= 12,
            "test window crossed multiple zero-watt Idle prewake boundaries ({broad_prewake_hits} ticks)"
        );

        // Real upcoming work within prewake window still wakes the doze.
        plan.slots = vec![PlanSlot {
            start: (t + 3315) as i64,
            intent: Intent::Charge,
            power_w: 600.0,
            ..Default::default()
        }];
        st.updated_at = t + 3300;
        assert!(plan_work_prewake(
            &pol_cfg,
            &plan,
            &st,
            None,
            (t + 3300) as i64
        ));
        assert!(matches!(
            g.decide(
                sc,
                &GateCtx {
                    wake_soon: true,
                    ..idle_ctx
                },
                0.0,
                t + 3300
            ),
            Gate::Abstain
        ));
    }

    #[test]
    fn engine_doze_holds_through_idle_prewake_but_prewakes_real_work() {
        let _guard = crate::acsolar::test_guard();
        use crate::optimizer::{Intent, Plan, PlanSlot};
        let mut f = Fixture::new("doze-engine-prewake", true);
        let mut pol = f.src.policy.read().unwrap().clone();
        pol.mode = "optimize".into();
        pol.optimizer.planner = "dp".into();
        pol.sleep.enabled = true;
        pol.sleep.daylight = "probe".into();
        pol.derate.enabled = false;
        pol.fuse_guard.enabled = false;
        *f.src.policy.write().unwrap() = pol.clone();
        f.telem.update(|s| s.pv.power_w = 0.0);

        // Already dozed: switches held off and gate in its off state.
        f.sleep.set_desired(true, "doze: test");
        f.sleep.tick_for_test();
        assert!(f.sleep.sleeping());
        f.run.pv_gate.off = true;
        f.run.pv_gate.probe_hour = crate::telemetry::now_unix() / 3600;
        f.run.pv_gate.probe_until = 0;
        f.run.pv_gate.armed_since = Some(crate::telemetry::now_unix().saturating_sub(400));

        // Current slot idle (0 W); an upcoming zero-watt Idle slot starts in
        // 30 s (inside the 60 s prewake window for non-Sleep slots).
        let now = crate::telemetry::now_unix();
        let now_i = now as i64;
        let mut plan = Plan {
            slots: vec![
                PlanSlot {
                    start: now_i - 60,
                    intent: Intent::Idle,
                    power_w: 0.0,
                    ..Default::default()
                },
                PlanSlot {
                    start: now_i + 30,
                    intent: Intent::Idle,
                    power_w: 0.0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let key = PlanKey::new(
            &pol,
            &f.telem.current(),
            now,
            balancing_fingerprint(&f.engine.src.balancing_windows(now as i64)),
        );
        f.run.plan_cache = Some((key, plan.clone()));

        f.tick();
        f.sleep.tick_for_test();
        assert!(
            f.sleep.sleeping(),
            "engine must keep doze through a zero-watt Idle slot prewake"
        );
        assert!(f.act.state.lock().unwrap().calls.is_empty());

        // Now make that upcoming slot real work (600 W charge) within the
        // same 60 s prewake window while current slot is still idle: doze
        // must pre-wake now so the work slot has live inverters.
        let now2 = crate::telemetry::now_unix();
        plan.slots[0].start = now2 as i64 - 60;
        plan.slots[1].start = now2 as i64 + 30;
        plan.slots[1].intent = Intent::Charge;
        plan.slots[1].power_w = 600.0;
        let key2 = PlanKey::new(
            &pol,
            &f.telem.current(),
            now2,
            balancing_fingerprint(&f.engine.src.balancing_windows(now2 as i64)),
        );
        f.run.plan_cache = Some((key2, plan));
        f.tick();
        f.sleep.tick_for_test();
        assert!(
            !f.sleep.sleeping(),
            "doze must pre-wake before an upcoming non-zero work slot"
        );
        assert!(
            f.telem
                .events()
                .iter()
                .all(|e| e.message != "inverters on (slot ended)"),
            "no generic slot-ended label on doze work wake"
        );

        f.cleanup();
    }
}

#[cfg(test)]
#[path = "solar039_tests.rs"]
mod solar039_tests;
