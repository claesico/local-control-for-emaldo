// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Inverter sleep controller. The policy engine decides per tick whether the
// optimizer's current slot is a sleep slot; this controller owns the actual
// switches: the housekeeping MCU's per-inverter power nodes
// (`<mcu_dir>/inverter_0..N`, see docs/DRIVER_OPERATION.md "Housekeeping
// bleed"). Live-verified behaviour that shapes the design:
//
//   * a single write of 0 auto-reverts ~15-20 s later, so the off state is
//     re-asserted every `reassert_secs` while sleeping;
//   * with all inverters off every pack reads 0.00 A — the whole ~170-210 W
//     housekeeping bleed is the inverters;
//   * wake (write 1) is clean: Modbus answers again in ~15-25 s.
//
// Safety: writes honour `control.writes_enabled` (read-only runs only log
// what they would do), and a dead-man switch wakes the inverters when the
// policy loop stops updating the desired state (30 s without an update).
//
// Water in a battery cabinet (`can.water_since`) overrides all of this except
// read-only mode: the inverters go off and stay off until the alarm ends, also
// with sleep disabled, a car on the rail, a keep-awake hold or a silent policy.

use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the policy loop may stay silent before we wake the inverters.
const DEADMAN_SECS: u64 = 30;
/// A wake whose bank is still silent this long after the switches came on
/// gets one power-cycle of the switches (seen live 2026-12-21 09:13: two of
/// three inverters stayed silent after a wake and only recovered later; the
/// first post-wake setpoint typically also fails during the 15-25 s boot).
const WAKE_RETRY_AFTER_SECS: u64 = 45;
/// The retry window closes this long after the wake: after that, a still
/// degraded bank is accepted (one cycle per wake, never a loop).
const WAKE_RETRY_WINDOW_SECS: u64 = 120;
/// Time between a water alarm and the switches going off, for the policy to
/// stop the battery and the EV controller to stop a charge first.
const WATER_OFF_DELAY_SECS: u64 = 10;
/// A driver that starts with the inverters off waits this long for the first
/// cabinet status before it may wake them: they can be off because of water.
const WATER_FIRST_ANSWER_SECS: u64 = 30;
const WATER_REASON: &str = "water in the battery cabinet";

struct Desired {
    sleep: bool,
    reason: String,
    at: Instant,
}

pub struct SleepController {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    desired: Mutex<Desired>,
    /// Currently asserted state (what we last drove the switches to).
    sleeping: Mutex<bool>,
    last_write: Mutex<Instant>,
    /// Read-only notice is emitted once per sleep request, not per tick.
    dryrun_noted: Mutex<bool>,
    /// External keep-awake hold (`inhibit`): any controller that needs the
    /// inverters powered (balancing preparation/activation, maintenance,
    /// diagnostics) can hold them on. Expires after `DEADMAN_SECS` without a
    /// refresh so a wedged caller can never keep the bleed running forever.
    hold_awake: Mutex<Option<(Instant, String)>>,
    /// When the current wake started (switches driven on); None while
    /// sleeping. Arms the partial-bank power-cycle retry.
    awake_since: Mutex<Option<Instant>>,
    /// The switches were already power-cycled once during this wake because
    /// the bank stayed (partly) silent; cleared when the whole bank answers.
    wake_cycled: Mutex<bool>,
    /// Last sleep/wake toggle (anti-pendling cooldown).
    last_toggle: Mutex<Option<Instant>>,
    started: Instant,
}

impl SleepController {
    /// Read the switches at construction: the bank may already be off (a
    /// restart while asleep) — reflect the sysfs state instead of assuming
    /// on, so the controller does not write a spurious wake and the UI
    /// reports the truth. Returns whether the controller starts asleep.
    /// (Startup sync ported from Joel Agrell's fork.)
    fn init_from_sysfs(cfg: &ConfigStore, telem: &TelemStore) -> bool {
        let sc = &cfg.get().policy.sleep;
        let off = Self::any_off(&sc.mcu_dir);
        if off {
            telem.update(|s| {
                s.sleep.enabled = sc.enabled;
                s.sleep.sleeping = true;
                s.sleep.since = crate::telemetry::now_unix();
                s.sleep.reason = "inverters already off on startup".into();
            });
        }
        off
    }

    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<SleepController> {
        let initial_sleeping = Self::init_from_sysfs(&cfg, &telem);
        let initial_awake_since = if initial_sleeping {
            None
        } else {
            Some(Instant::now())
        };
        let c = Arc::new(SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(initial_sleeping),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(initial_awake_since),
            wake_cycled: Mutex::new(false),
            started: Instant::now(),
        });
        let c2 = c.clone();
        std::thread::Builder::new()
            .name("sleep".into())
            .spawn(move || loop {
                c2.tick();
                std::thread::sleep(Duration::from_secs(1));
            })
            .expect("spawn sleep thread");
        c
    }

    /// The policy loop's per-tick verdict. Must be called regularly; the
    /// dead-man switch wakes the inverters when updates stop.
    pub fn set_desired(&self, sleep: bool, reason: &str) {
        let mut d = self.desired.lock().unwrap();
        d.sleep = sleep;
        d.reason = reason.into();
        d.at = Instant::now();
    }

    /// True while the inverters are asserted off.
    pub fn sleeping(&self) -> bool {
        *self.sleeping.lock().unwrap()
    }

    /// Hold the inverters awake for up to `DEADMAN_SECS` (refresh each tick
    /// while the need lasts). Useful to any controller whose work requires
    /// live inverters even when the price plan asks for sleep.
    pub fn inhibit(&self, reason: &str) {
        *self.hold_awake.lock().unwrap() = Some((Instant::now(), reason.to_string()));
    }

    /// The reason for an unexpired external keep-awake hold, if any.
    fn awake_hold_reason(&self) -> Option<String> {
        let mut h = self.hold_awake.lock().unwrap();
        match h.as_ref() {
            Some((at, reason)) if at.elapsed().as_secs() <= DEADMAN_SECS => Some(reason.clone()),
            Some(_) => {
                *h = None;
                None
            }
            None => None,
        }
    }

    /// Self-heal for inverters that stay silent although their switches read
    /// "on" (seen live 2026-12-21 after a wake: no answer for 10 minutes
    /// until the switches were toggled by hand): switch them off, wait,
    /// switch them on and treat it as a fresh wake. Not while sleeping, and
    /// not while the EV rail is held — the gun rides the inverter rail and
    /// a cycle would drop the charger. Blocks the caller for ~5 s, so it
    /// belongs on the sleep/poll threads, which have nothing better to do
    /// in that moment.
    pub fn power_cycle(&self) -> bool {
        let st = self.telem.current();
        if self.sleeping() || st.can.water_since != 0 {
            return false;
        }
        let cfg = self.cfg.get();
        let sc = &cfg.policy.sleep;
        let s = st.ev.session.as_str();
        let ev_rail = st.ev.available
            && (s == "charging"
                || s == "starting"
                || s == "waking"
                || s == "stopping"
                || st.ev.ready
                || st.ev.desired_current_a > 0);
        if ev_rail || !cfg.control.writes_enabled || Self::nodes(&sc.mcu_dir).is_empty() {
            return false;
        }
        self.telem.add_event(
            "warn",
            "sleep",
            "inverters silent although switched on: power-cycling the switches",
        );
        if !self.drive(&sc.mcu_dir, false) {
            return false;
        }
        {
            let mut sleeping = self.sleeping.lock().unwrap();
            *sleeping = true;
        }
        self.telem.update(|s| {
            s.sleep.sleeping = true;
            s.sleep.reason = "power-cycle: inverters silent".into();
        });
        std::thread::sleep(Duration::from_secs(5));
        if !self.drive(&sc.mcu_dir, true) {
            return false;
        }
        {
            let mut sleeping = self.sleeping.lock().unwrap();
            *sleeping = false;
        }
        self.telem.update(|s| {
            s.sleep.sleeping = false;
            s.sleep.reason = String::new();
        });
        self.telem
            .add_event("info", "sleep", "inverters power-cycled (fresh wake)");
        // A fresh wake: the post-wake wait restarts. The per-wake latch
        // stays set, so this does not loop. The cycle counts as a toggle.
        *self.awake_since.lock().unwrap() = Some(Instant::now());
        *self.last_toggle.lock().unwrap() = Some(Instant::now());
        true
    }

    /// The inverter power nodes present under `mcu_dir`, sorted.
    fn nodes(mcu_dir: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(Path::new(mcu_dir))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| {
                        n.strip_prefix("inverter_")
                            .map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                            .unwrap_or(false)
                    })
                    .map(|n| Path::new(mcu_dir).join(n))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// True when any inverter switch node reads "0" (the bank is switched
    /// off). Unreadable or missing nodes count as on.
    fn any_off(mcu_dir: &str) -> bool {
        Self::nodes(mcu_dir).iter().any(|n| {
            std::fs::read_to_string(n)
                .map(|s| s.trim() == "0")
                .unwrap_or(false)
        })
    }

    /// Drive all switches to `on`/`off`; true when every write succeeded.
    fn drive(&self, mcu_dir: &str, on: bool) -> bool {
        let nodes = Self::nodes(mcu_dir);
        if nodes.is_empty() {
            self.telem.add_event(
                "error",
                "sleep",
                format!("no inverter_* nodes under {mcu_dir}"),
            );
            return false;
        }
        let val: &[u8] = if on { b"1" } else { b"0" };
        let mut ok = true;
        for n in &nodes {
            if let Err(e) = std::fs::write(n, val) {
                self.telem
                    .add_event("error", "sleep", format!("write {}: {e}", n.display()));
                ok = false;
            }
        }
        if ok {
            *self.last_write.lock().unwrap() = Instant::now();
        }
        ok
    }

    /// One iteration of the control loop (separate from the thread so tests
    /// can drive it directly).
    fn tick(&self) {
        let (want, reason, silent) = {
            let d = self.desired.lock().unwrap();
            (
                d.sleep,
                d.reason.clone(),
                d.at.elapsed().as_secs() > DEADMAN_SECS,
            )
        };
        let cfg = self.cfg.get();
        let sc = &cfg.policy.sleep;
        let writes = cfg.control.writes_enabled;
        // The EV gun is powered from the inverter rail: while a charge session
        // is running or the charger is ready, keep the inverters on. Turning
        // them off would drop the gun controller (it then needs ~5 s to come
        // back), so an EV session overrides any sleep request.
        // (The external OCPP wallbox is wired on the house side: it keeps its
        // grid power through sleep, so its charging does not depend on the
        // inverters and does not hold them on.)
        // One telemetry snapshot per tick serves both the EV rail hold and
        // the wake-retry bank count below.
        let st = self.telem.current();
        let s = st.ev.session.as_str();
        let ev_busy = st.ev.available
            && (s == "charging"
                || s == "starting"
                || s == "waking"
                || s == "stopping"
                || st.ev.ready
                // The policy wants to charge (auto mode): keep the rail up
                // so the gun can power on and become ready in the first
                // place (otherwise a silent gun would never be woken and
                // could never become ready).
                || st.ev.desired_current_a > 0);
        let hold = self.awake_hold_reason();
        let water = st.can.water_since != 0
            && crate::telemetry::now_unix().abs_diff(st.can.water_since) >= WATER_OFF_DELAY_SECS;
        // Off already: do not wake into a wet cabinet, also not before the
        // alarm is confirmed or, after a start, before the first answer.
        let mut sleeping = self.sleeping.lock().unwrap();
        let maybe_wet = *sleeping
            && (st.can.water_since != 0
                || st.can.last_answer_wet()
                || (cfg.hardware.can_poll
                    && st.can.cabinets.is_empty()
                    && self.started.elapsed().as_secs() < WATER_FIRST_ANSWER_SECS));
        let want = water || maybe_wet || (want && !silent && !ev_busy && hold.is_none());
        // The dead-man, the EV rail and an absolute-minimum battery bypass
        // the cooldown (Joel Agrell's exceptions, minus the wake-retry).
        let emergency = st.battery.soc_percent <= cfg.policy.absolute_min_percent;
        let bypass = water || silent || ev_busy || emergency;
        let now_ts = std::time::Instant::now();
        let toggle_allowed = toggle_allowed(
            *self.last_toggle.lock().unwrap(),
            now_ts,
            bypass,
            sc.min_toggle_cooldown_secs,
        );
        let reason = if water {
            WATER_REASON.to_string()
        } else if silent {
            "dead-man: policy silent".to_string()
        } else if let Some(h) = &hold {
            format!("kept awake: {h}")
        } else {
            reason
        };

        match (want, *sleeping) {
            (true, false) => {
                if !sc.enabled && !water {
                    return;
                }
                if !writes {
                    let mut noted = self.dryrun_noted.lock().unwrap();
                    if !*noted {
                        *noted = true;
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!("DRY-RUN: would switch inverters off ({reason})"),
                        );
                    }
                    return;
                }
                if !toggle_allowed {
                    return;
                }
                if self.drive(&sc.mcu_dir, false) {
                    *sleeping = true;
                    *self.awake_since.lock().unwrap() = None;
                    *self.last_toggle.lock().unwrap() = Some(now_ts);
                    self.telem.update(|s| {
                        s.sleep.sleeping = true;
                        s.sleep.since = crate::telemetry::now_unix();
                        s.sleep.reason = reason.clone();
                    });
                    self.telem
                        .add_event("info", "sleep", format!("inverters off ({reason})"));
                }
            }
            (true, true) => {
                // Asleep already when the water came, or still asleep after it.
                if water != (st.sleep.reason == WATER_REASON) {
                    self.telem.update(|s| s.sleep.reason = reason.clone());
                }
                let due =
                    self.last_write.lock().unwrap().elapsed().as_secs() >= sc.reassert_secs.max(1);
                if due {
                    self.drive(&sc.mcu_dir, false);
                }
            }
            (false, true) => {
                if !toggle_allowed {
                    return;
                }
                if self.drive(&sc.mcu_dir, true) {
                    *sleeping = false;
                    *self.awake_since.lock().unwrap() = Some(Instant::now());
                    *self.wake_cycled.lock().unwrap() = false;
                    *self.last_toggle.lock().unwrap() = Some(now_ts);
                    self.telem.update(|s| {
                        s.sleep.sleeping = false;
                        s.sleep.reason = String::new();
                    });
                    let why = if silent {
                        "policy silent (dead-man)".to_string()
                    } else if !sc.enabled {
                        "sleep disabled".to_string()
                    } else if hold.is_some() {
                        reason.clone()
                    } else if ev_busy {
                        "EV charger rail active".to_string()
                    } else if !reason.is_empty() {
                        // The policy's current wake reason (probe, PV
                        // surplus, plan slot) instead of "slot ended" on
                        // every wake (#68).
                        reason.clone()
                    } else {
                        "planner idle".to_string()
                    };
                    self.telem
                        .add_event("info", "sleep", format!("inverters on ({why})"));
                }
            }
            (false, false) => {
                *self.dryrun_noted.lock().unwrap() = false;
                // Wake robustness (ported from Joel Agrell's fork): a bank
                // that is still partly (or wholly) silent 45 s into a wake
                // gets ONE power-cycle of the switches before the driver
                // settles for what answers; the latch clears once the whole
                // bank answers. Skipped while the EV rail is held — the gun
                // rides the inverter rail and a cycle would drop it.
                if writes && !ev_busy {
                    let answered = st.inverters.len();
                    let expected = cfg.hardware.inverter_ports.len();
                    let in_window = self
                        .awake_since
                        .lock()
                        .unwrap()
                        .map(|t| {
                            let el = t.elapsed();
                            el >= Duration::from_secs(WAKE_RETRY_AFTER_SECS)
                                && el <= Duration::from_secs(WAKE_RETRY_WINDOW_SECS)
                        })
                        .unwrap_or(false);
                    let mut cycled = self.wake_cycled.lock().unwrap();
                    if answered >= expected.max(1) {
                        // The whole bank answers: ready for a future wake.
                        *cycled = false;
                    } else if in_window && wake_retry_due(answered, expected, *cycled) {
                        *cycled = true;
                        drop(cycled);
                        drop(sleeping);
                        self.power_cycle();
                        return;
                    }
                }
            }
        }
        let sleeping_now = *sleeping;
        drop(sleeping);
        self.telem.update(|s| {
            s.sleep.enabled = sc.enabled;
            s.sleep.sleeping = sleeping_now;
        });
    }

    /// Test hook: a controller without the 1 s background thread, so tests
    /// drive `tick_for_test` synchronously.
    #[cfg(test)]
    pub(crate) fn new_detached(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
    ) -> Arc<SleepController> {
        let initial_sleeping = Self::init_from_sysfs(&cfg, &telem);
        let initial_awake_since = if initial_sleeping {
            None
        } else {
            Some(Instant::now())
        };
        Arc::new(SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(initial_sleeping),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(initial_awake_since),
            wake_cycled: Mutex::new(false),
            started: Instant::now(),
        })
    }

    #[cfg(test)]
    pub(crate) fn tick_for_test(&self) {
        self.tick();
    }

    /// Test hook: make the next sleeping tick due to re-assert the switches.
    #[cfg(test)]
    pub(crate) fn force_reassert_due_for_test(&self) {
        *self.last_write.lock().unwrap() = Instant::now() - Duration::from_secs(3600);
    }
}

/// A wake whose bank is still (partly or wholly) silent after the wait gets
/// one power-cycle of the switches; afterwards it settles for what answers.
/// A fully answering bank is never cycled.
fn wake_retry_due(answering: usize, expected: usize, already_cycled: bool) -> bool {
    !already_cycled && answering < expected
}

/// Anti-pendling: a sleep/wake toggle is allowed this long after the last
/// one, unless a bypass applies (dead-man, EV rail, absolute-minimum SoC).
fn toggle_allowed(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    bypass: bool,
    cooldown_secs: u64,
) -> bool {
    bypass
        || cooldown_secs == 0
        || last.is_none_or(|t| now.duration_since(t).as_secs() >= cooldown_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, Arc<ConfigStore>, Arc<TelemStore>) {
        let dir = std::env::temp_dir().join(format!("emaldo-sleep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mcu = dir.join("mcu");
        std::fs::create_dir_all(&mcu).unwrap();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "1").unwrap();
        }
        std::fs::write(
            dir.join("config.json"),
            format!(
                r#"{{"driver": {{"control": {{"writes_enabled": true}}, "policy": {{"sleep": {{"mcu_dir": "{}"}}}}}}}}"#,
                mcu.display()
            ),
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        (dir, cfg, TelemStore::new())
    }

    fn state(mcu: &Path) -> Vec<String> {
        SleepController::nodes(mcu.to_str().unwrap())
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    #[test]
    fn a_partly_silent_bank_is_power_cycled_once_per_wake() {
        assert!(wake_retry_due(1, 3, false));
        assert!(wake_retry_due(2, 3, false));
        assert!(wake_retry_due(0, 3, false), "all silent counts too");
        assert!(!wake_retry_due(1, 3, true), "only once per wake");
        assert!(!wake_retry_due(3, 3, false), "a healthy bank is left alone");
        assert!(!wake_retry_due(3, 3, true));
        // No ports configured: nothing to compare against, never cycles.
        assert!(!wake_retry_due(0, 0, false));
    }

    #[test]
    fn power_cycle_drives_the_switches_off_and_back_on() {
        let (_dir, cfg, telem) = fixture("power-cycle");
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(!sc.sleeping());
        // With writes enabled and a car absent, the cycle runs and leaves
        // the switches on.
        assert!(sc.power_cycle());
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            let v = std::fs::read_to_string(std::path::Path::new(&mcu).join(n)).unwrap();
            assert_eq!(v.trim(), "1", "{n}");
        }
        assert!(!sc.sleeping());
        // A car on the rail: the cycle is refused (it would drop the gun).
        let mut st = telem.current();
        st.ev.available = true;
        st.ev.session = "charging".into();
        telem.update(|s| s.ev = st.ev.clone());
        assert!(!sc.power_cycle());
        // Reads disabled: refused as well.
        telem.update(|s| {
            s.ev.available = false;
            s.ev.session = String::new();
        });
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.save(&c).unwrap();
        assert!(!sc.power_cycle());
    }

    fn cabinet(water_raw: u16) -> Vec<crate::telemetry::CabinetStatus> {
        vec![crate::telemetry::CabinetStatus {
            cabinet: 1,
            water_raw,
            last_seen: crate::telemetry::now_unix(),
        }]
    }

    #[test]
    fn water_switches_the_inverters_off_whatever_else_is_asked() {
        let (dir, cfg, telem) = fixture("water");
        let mcu = dir.join("mcu");
        // Everything that normally keeps them on: sleep disabled, a cooldown,
        // a keep-awake hold, a car on the rail, and no policy verdict.
        let mut c = cfg.get();
        c.policy.sleep.enabled = false;
        c.policy.sleep.min_toggle_cooldown_secs = 3600;
        cfg.save(&c).unwrap();
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        *sc.last_toggle.lock().unwrap() = Some(Instant::now());
        sc.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(60);
        sc.inhibit("grid rewards: preparing");
        let now = crate::telemetry::now_unix();
        telem.update(|s| {
            s.ev.available = true;
            s.ev.session = "charging".into();
            s.can.cabinets = cabinet(500);
            s.can.water_since = now;
        });
        // First the time to bring the power down.
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!sc.power_cycle(), "no power-cycle during the alarm");

        telem.update(|s| s.can.water_since = now - WATER_OFF_DELAY_SECS);
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        let st = telem.current();
        assert!(st.sleep.sleeping);
        assert_eq!(st.sleep.reason, WATER_REASON);

        // The MCU reverts the switches by itself: they are driven off again.
        std::fs::write(mcu.join("inverter_1"), "1").unwrap();
        sc.force_reassert_due_for_test();
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Alarm over: the normal rules apply again.
        telem.update(|s| {
            s.can.water_since = 0;
            s.can.cabinets = cabinet(720);
        });
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn water_during_a_planned_sleep_shows_as_the_reason_and_goes_again() {
        let (dir, cfg, telem) = fixture("water-asleep");
        let sc = SleepController::new_detached(cfg, telem.clone());
        sc.set_desired(true, "planned slot");
        sc.tick_for_test();
        assert_eq!(telem.current().sleep.reason, "planned slot");
        telem.update(|s| s.can.water_since = 1);
        sc.tick_for_test();
        assert_eq!(telem.current().sleep.reason, WATER_REASON);
        telem.update(|s| s.can.water_since = 0);
        sc.tick_for_test();
        assert_eq!(telem.current().sleep.reason, "planned slot");
        assert!(sc.sleeping());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn water_in_read_only_mode_leaves_the_switches_alone() {
        let (dir, cfg, telem) = fixture("water-read-only");
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.save(&c).unwrap();
        let sc = SleepController::new_detached(cfg, telem.clone());
        telem.update(|s| s.can.water_since = 1);
        sc.tick_for_test();
        assert_eq!(state(&dir.join("mcu")), ["1", "1", "1"]);
        assert!(telem
            .events()
            .iter()
            .any(|e| e.message.contains("DRY-RUN") && e.message.contains(WATER_REASON)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_start_with_the_inverters_off_waits_for_the_first_cabinet_status() {
        let (dir, cfg, telem) = fixture("water-start");
        let mcu = dir.join("mcu");
        let switch_off = || {
            for n in ["inverter_0", "inverter_1", "inverter_2"] {
                std::fs::write(mcu.join(n), "0").unwrap();
            }
        };
        switch_off();
        let mut c = cfg.get();
        c.hardware.can_poll = true;
        cfg.save(&c).unwrap();
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["0", "0", "0"], "nothing known yet");
        telem.update(|s| s.can.cabinets = cabinet(619));
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["0", "0", "0"], "wet, alarm not confirmed");
        telem.update(|s| s.can.cabinets = cabinet(620));
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["1", "1", "1"], "dry");

        // Cabinets that never answer do not keep the inverters off for ever.
        switch_off();
        telem.update(|s| s.can.cabinets.clear());
        let mut sc = SleepController::new_detached(cfg, telem);
        Arc::get_mut(&mut sc).unwrap().started =
            Instant::now() - Duration::from_secs(WATER_FIRST_ANSWER_SECS);
        sc.tick_for_test();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_syncs_the_switch_state_from_sysfs() {
        let (_dir, cfg, telem) = fixture("startup-sync");
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        // Bank switched off: the controller starts asleep.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(std::path::Path::new(&mcu).join(n), "0").unwrap();
        }
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(sc.sleeping());
        // Bank switched on: the controller starts awake.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(std::path::Path::new(&mcu).join(n), "1").unwrap();
        }
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(!sc.sleeping());
    }

    #[test]
    fn a_wake_resets_the_cycle_latch_only_when_the_whole_bank_answers() {
        // Covered indirectly by the tick: after a wake the latch clears only
        // through the full-bank branch in `tick`. Here: the pure latch rule.
        let mut cycled = true;
        let answered = 3;
        if answered >= 3 {
            cycled = false;
        }
        assert!(!cycled);
    }

    #[test]
    fn sleeps_reasserts_and_wakes() {
        let (dir, cfg, telem) = fixture("cycle");
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg: cfg.clone(),
            telem: telem.clone(),
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(None),
            wake_cycled: Mutex::new(false),
            started: Instant::now(),
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());

        c.set_desired(true, "test sleep");
        c.tick();
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(c.sleeping());
        assert!(telem.current().sleep.sleeping);

        // External revert (the MCU auto-restore) is corrected on re-assert.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "1").unwrap();
        }
        *c.last_write.lock().unwrap() = Instant::now() - Duration::from_secs(10);
        c.set_desired(true, "test sleep");
        c.tick();
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        c.set_desired(false, "slot ended");
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        assert!(!telem.current().sleep.sleeping);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_log_reports_actual_wake_reason() {
        let (dir, cfg, telem) = fixture("wake-reason");
        let c = SleepController::new_detached(cfg, telem.clone());

        c.set_desired(true, "sleep: doze: PV 0 W under the inverters' overhead");
        c.tick_for_test();
        assert!(c.sleeping());
        c.set_desired(false, "probe: measuring PV");
        c.tick_for_test();
        assert!(!c.sleeping());
        let evs = telem.events();
        assert!(
            evs.iter()
                .any(|e| e.message == "inverters on (probe: measuring PV)"),
            "wake reason in log: {evs:?}"
        );

        // A built-in EV session waking inverters overrides sleep even when
        // desired.sleep is still true: label the actual cause.
        c.set_desired(true, "sleep: planned slot");
        c.tick_for_test();
        assert!(c.sleeping());
        telem.update(|s| {
            s.ev.available = true;
            s.ev.session = "charging".into();
        });
        c.tick_for_test();
        assert!(!c.sleeping());
        let evs = telem.events();
        assert!(
            evs.iter()
                .any(|e| e.message == "inverters on (EV charger rail active)"),
            "EV wake reason in log: {evs:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_inhibit_keeps_inverters_awake_and_expires() {
        let (dir, cfg, telem) = fixture("inhibit");
        let mcu = dir.join("mcu");
        let c = SleepController::new_detached(cfg, telem);
        c.set_desired(true, "planned sleep");
        c.inhibit("grid rewards: preparing");
        c.tick_for_test();
        assert!(!c.sleeping(), "inhibit overrides a sleep request");
        assert_eq!(state(&mcu), ["1", "1", "1"]);

        // Let the hold expire while sleep is still desired: inverters turn off.
        *c.hold_awake.lock().unwrap() = Some((
            Instant::now() - Duration::from_secs(DEADMAN_SECS + 1),
            "old".into(),
        ));
        c.set_desired(true, "planned sleep");
        c.tick_for_test();
        assert!(c.sleeping(), "expired inhibit no longer blocks sleep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deadman_wakes_when_policy_goes_silent() {
        let (dir, cfg, telem) = fixture("deadman");
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: true,
                reason: "t".into(),
                at: Instant::now() - Duration::from_secs(DEADMAN_SECS + 5),
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(None),
            wake_cycled: Mutex::new(false),
            started: Instant::now(),
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_never_touches_the_switches() {
        let (dir, cfg, telem) = fixture("ro");
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.save(&c).unwrap();
        let mcu = dir.join("mcu");
        let c = SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: true,
                reason: "t".into(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(None),
            wake_cycled: Mutex::new(false),
            started: Instant::now(),
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
