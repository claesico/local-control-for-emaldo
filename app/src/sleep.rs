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

use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the policy loop may stay silent before we wake the inverters.
const DEADMAN_SECS: u64 = 30;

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
}

impl SleepController {
    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<SleepController> {
        let c = Arc::new(SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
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
        let ev_busy = {
            let st = self.telem.current();
            let s = st.ev.session.as_str();
            st.ev.available
                && (s == "charging"
                    || s == "starting"
                    || s == "waking"
                    || s == "stopping"
                    || st.ev.ready
                    // The policy wants to charge (auto mode): keep the rail up
                    // so the gun can power on and become ready in the first
                    // place (otherwise a silent gun would never be woken and
                    // could never become ready).
                    || st.ev.desired_current_a > 0)
        };
        let hold = self.awake_hold_reason();
        let want = want && !silent && !ev_busy && hold.is_none();
        let mut sleeping = self.sleeping.lock().unwrap();
        let reason = if silent {
            "dead-man: policy silent".to_string()
        } else if let Some(h) = &hold {
            format!("kept awake: {h}")
        } else {
            reason
        };

        match (want, *sleeping) {
            (true, false) => {
                if !sc.enabled {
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
                if self.drive(&sc.mcu_dir, false) {
                    *sleeping = true;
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
                let due =
                    self.last_write.lock().unwrap().elapsed().as_secs() >= sc.reassert_secs.max(1);
                if due {
                    self.drive(&sc.mcu_dir, false);
                }
            }
            (false, true) => {
                if self.drive(&sc.mcu_dir, true) {
                    *sleeping = false;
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
        Arc::new(SleepController {
            cfg,
            telem,
            desired: Mutex::new(Desired {
                sleep: false,
                reason: String::new(),
                at: Instant::now(),
            }),
            sleeping: Mutex::new(false),
            last_write: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            dryrun_noted: Mutex::new(false),
            hold_awake: Mutex::new(None),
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
        };
        c.tick();
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
