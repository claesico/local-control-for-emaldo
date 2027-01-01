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
//     re-asserted while sleeping — and during water at `reassert_secs` capped
//     to <= `WATER_REASSERT_MAX_SECS` (5 s), comfortably below auto-on;
//   * with all inverters off every pack reads 0.00 A — the whole ~170-210 W
//     housekeeping bleed is the inverters;
//   * wake (write 1) is clean: Modbus answers again in ~15-25 s.
//
// Safety:
//   * Switch writes honour `control.writes_enabled` (read-only never writes a
//     switch and never claims switches were turned off by us). `drive()`
//     verifies by read-back: kernel `mcu_driver` drops `inverter_*` writes with
//     a successful return when `/dev/mcu1` has no open user — a write that
//     still reads back `1` is NOT off and never sets `sleep.sleeping = true`.
//   * A dead-man switch wakes the inverters when the policy loop stops updating
//     the desired state (30 s without an update) — EXCEPT while a water hold is
//     active: water/wet/startup holds override `sleep.enabled`, cooldown,
//     keep-awake holds, the EV rail and the sleep dead-man. Switch wake is
//     fail-closed until every expected cabinet has reported fresh dry (or the
//     operator explicitly sets `policy.water.allow_unmonitored_wake`).

use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use std::io;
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
pub(crate) const WATER_OFF_DELAY_SECS: u64 = 10;
/// Upper cap on `reassert_secs` while holding switches off for water, so a
/// user-set 30/60 s sleep reassert can never exceed the MCU's ~15-20 s auto-on.
pub(crate) const WATER_REASSERT_MAX_SECS: u64 = 5;
/// Non-blocking power-cycle off duration before switches are driven back on.
const POWER_CYCLE_OFF_SECS: u64 = 5;
const WATER_REASON: &str = "water in the battery cabinet";
const WATER_PRE_HOLD_REASON: &str = "water hold: wet sensor or cabinet dry status unconfirmed";

fn read_node_fs(p: &Path) -> io::Result<String> {
    std::fs::read_to_string(p)
}

fn write_node_fs(p: &Path, data: &[u8]) -> io::Result<()> {
    std::fs::write(p, data)
}

struct Desired {
    sleep: bool,
    reason: String,
    at: Instant,
}

pub struct SleepController {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    desired: Mutex<Desired>,
    /// Currently asserted/verified off state (never set true by water logic
    /// unless every switch node read back `0`).
    sleeping: Mutex<bool>,
    last_write: Mutex<Instant>,
    /// Read-only notice is emitted once per sleep request, not per tick.
    dryrun_noted: Mutex<bool>,
    /// DRY-RUN notice for a water hold (once per hold).
    water_dryrun_noted: Mutex<bool>,
    /// Logged `"inverters off"` for the current verified-off stretch of water.
    water_off_logged: Mutex<bool>,
    /// Logged the summary "water switch-off NOT confirmed" error for this alarm.
    water_fail_noted: Mutex<bool>,
    /// Rate limiter for `drive` failure events: `(when, last message)`.
    last_drive_log: Mutex<Option<(Instant, String)>>,
    /// External keep-awake hold (`inhibit`), expires after `DEADMAN_SECS`.
    hold_awake: Mutex<Option<(Instant, String)>>,
    /// When the current wake started (switches driven on); None while sleeping.
    awake_since: Mutex<Option<Instant>>,
    /// The switches were already power-cycled once during this wake.
    wake_cycled: Mutex<bool>,
    /// Last sleep/wake toggle (anti-pendling cooldown).
    last_toggle: Mutex<Option<Instant>>,
    /// Non-blocking power-cycle in progress: switches driven off at this
    /// monotonic instant, due back on after `POWER_CYCLE_OFF_SECS` if no water
    /// hold (or EV rail / read-only) is active then.
    power_cycle_off_at: Mutex<Option<Instant>>,
    /// Switch-node I/O seam (`std::fs` in production; function pointers so
    /// tests can simulate silent kernel write drops without changing files).
    read_node: fn(&Path) -> io::Result<String>,
    write_node: fn(&Path, &[u8]) -> io::Result<()>,
}

impl SleepController {
    /// Read the switches at construction: the bank may already be off (a
    /// restart while asleep) — reflect the sysfs state instead of assuming
    /// on, so the controller does not write a spurious wake and the UI
    /// reports the truth. Returns whether the controller starts asleep.
    fn init_from_sysfs(cfg: &ConfigStore, telem: &TelemStore) -> bool {
        let sc = &cfg.get().policy.sleep;
        let off = Self::any_off(&sc.mcu_dir);
        if off {
            telem.update_no_ts(|s| {
                s.sleep.enabled = sc.enabled;
                s.sleep.sleeping = true;
                s.sleep.since = crate::telemetry::now_unix();
                s.sleep.reason = "inverters already off on startup".into();
            });
        }
        off
    }

    fn make(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        initial_sleeping: bool,
    ) -> SleepController {
        let initial_awake_since = if initial_sleeping {
            None
        } else {
            Some(Instant::now())
        };
        SleepController {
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
            water_dryrun_noted: Mutex::new(false),
            water_off_logged: Mutex::new(false),
            water_fail_noted: Mutex::new(false),
            last_drive_log: Mutex::new(None),
            hold_awake: Mutex::new(None),
            last_toggle: Mutex::new(None),
            awake_since: Mutex::new(initial_awake_since),
            wake_cycled: Mutex::new(false),
            power_cycle_off_at: Mutex::new(None),
            read_node: read_node_fs,
            write_node: write_node_fs,
        }
    }

    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<SleepController> {
        let initial_sleeping = Self::init_from_sysfs(&cfg, &telem);
        let c = Arc::new(Self::make(cfg, telem, initial_sleeping));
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

    /// Test constructor without the 1 s background thread, so tests drive
    /// `tick_for_test` / `tick_at_for_test` synchronously.
    #[cfg(test)]
    pub(crate) fn new_detached(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
    ) -> Arc<SleepController> {
        let initial_sleeping = Self::init_from_sysfs(&cfg, &telem);
        Arc::new(Self::make(cfg, telem, initial_sleeping))
    }

    /// The policy loop's per-tick verdict. Must be called regularly; the
    /// dead-man switch wakes the inverters when updates stop (never during water).
    pub fn set_desired(&self, sleep: bool, reason: &str) {
        let mut d = self.desired.lock().unwrap();
        d.sleep = sleep;
        d.reason = reason.into();
        d.at = Instant::now();
    }

    /// True while the inverters are held/switched off.
    pub fn sleeping(&self) -> bool {
        *self.sleeping.lock().unwrap()
    }

    /// Hold the inverters awake for up to `DEADMAN_SECS` (refresh each tick
    /// while the need lasts). Never overrides water protection.
    pub fn inhibit(&self, reason: &str) {
        *self.hold_awake.lock().unwrap() = Some((Instant::now(), reason.to_string()));
    }

    fn awake_hold_reason(&self, now: Instant) -> Option<String> {
        let mut h = self.hold_awake.lock().unwrap();
        match h.as_ref() {
            Some((at, reason)) if now.saturating_duration_since(*at).as_secs() <= DEADMAN_SECS => {
                Some(reason.clone())
            }
            Some(_) => {
                *h = None;
                None
            }
            None => None,
        }
    }

    fn ev_rail_busy(st: &crate::telemetry::State) -> bool {
        let s = st.ev.session.as_str();
        st.ev.available
            && (s == "charging"
                || s == "starting"
                || s == "waking"
                || s == "stopping"
                || st.ev.ready
                || st.ev.desired_current_a > 0)
    }

    /// Self-heal for inverters that stay silent although their switches read
    /// "on": switch them off now and schedule (non-blockingly) switch-on
    /// `POWER_CYCLE_OFF_SECS` later in `tick`. Never starts during water/wet/
    /// startup hold, EV rail use, sleep or read-only. Returns true when the
    /// off step started (the switch-on step is finished asynchronously by
    /// `tick` and re-checks water immediately before driving switches on).
    pub fn power_cycle(&self) -> bool {
        self.power_cycle_at(Instant::now())
    }

    fn power_cycle_at(&self, now: Instant) -> bool {
        let st = self.telem.current();
        if self.sleeping() || st.can.water_hold() {
            return false;
        }
        let cfg = self.cfg.get();
        if !cfg.control.writes_enabled {
            return false;
        }
        if Self::ev_rail_busy(&st) || Self::nodes(&cfg.policy.sleep.mcu_dir).is_empty() {
            return false;
        }
        if self.power_cycle_off_at.lock().unwrap().is_some() {
            return false;
        }
        let mcu_dir = cfg.policy.sleep.mcu_dir.clone();
        let mut sleeping = self.sleeping.lock().unwrap();
        if *sleeping || st.can.water_hold() {
            return false;
        }
        self.telem.add_event(
            "warn",
            "sleep",
            "inverters silent although switched on: power-cycling the switches",
        );
        if !self.drive(&mcu_dir, false, now) {
            *sleeping = self.all_off(&mcu_dir);
            return false;
        }
        *sleeping = true;
        *self.power_cycle_off_at.lock().unwrap() = Some(now);
        *self.awake_since.lock().unwrap() = None;
        self.telem.update_no_ts(|s| {
            s.sleep.sleeping = true;
            s.sleep.reason = "power-cycle: inverters silent".into();
        });
        true
    }

    /// The inverter power nodes present under `mcu_dir`, sorted.
    pub(crate) fn nodes(mcu_dir: &str) -> Vec<PathBuf> {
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

    /// True when any inverter switch node reads "0" (used only for the initial
    /// non-water sleep startup sync). Unreadable or missing nodes count as on.
    fn any_off(mcu_dir: &str) -> bool {
        Self::nodes(mcu_dir).iter().any(|n| {
            std::fs::read_to_string(n)
                .map(|s| s.trim() == "0")
                .unwrap_or(false)
        })
    }

    /// True when there is at least one switch node and EVERY switch node reads
    /// back "0". This is the physical-off proof for water switch-off.
    fn all_off(&self, mcu_dir: &str) -> bool {
        let nodes = Self::nodes(mcu_dir);
        !nodes.is_empty()
            && nodes.iter().all(|n| {
                (self.read_node)(n)
                    .map(|s| s.trim() == "0")
                    .unwrap_or(false)
            })
    }

    fn note_drive_error(&self, msg: String, now: Instant) {
        let mut last = self.last_drive_log.lock().unwrap();
        let due = last
            .as_ref()
            .map(|(t, prev)| {
                prev != &msg || now.saturating_duration_since(*t) >= Duration::from_secs(60)
            })
            .unwrap_or(true);
        if due {
            self.telem.add_event("error", "sleep", msg.clone());
            *last = Some((now, msg));
        }
    }

    /// Drive all switches to `on`/`off` and verify every node by read-back.
    /// True ONLY when every node read back the requested value afterwards.
    /// Never touches the switches when `control.writes_enabled` is false.
    fn drive(&self, mcu_dir: &str, on: bool, now: Instant) -> bool {
        if !self.cfg.get().control.writes_enabled {
            return false;
        }
        let nodes = Self::nodes(mcu_dir);
        if nodes.is_empty() {
            self.note_drive_error(format!("no inverter_* nodes under {mcu_dir}"), now);
            return false;
        }
        let val: &[u8] = if on { b"1" } else { b"0" };
        let want = if on { "1" } else { "0" };
        let mut fails: Vec<String> = Vec::new();
        for n in &nodes {
            if let Err(e) = (self.write_node)(n, val) {
                fails.push(format!("write {}: {e}", n.display()));
            }
        }
        // Read back after writes: a silent kernel drop returns Ok on write but
        // leaves the node at its previous value.
        for n in &nodes {
            match (self.read_node)(n) {
                Ok(v) if v.trim() == want => {}
                Ok(v) => fails.push(format!("{} reads {v:?}, wanted {want}", n.display())),
                Err(e) => fails.push(format!("read {}: {e}", n.display())),
            }
        }
        if !on {
            *self.last_write.lock().unwrap() = now;
        }
        if fails.is_empty() {
            true
        } else {
            let msg = format!(
                "switch {} failed verification on {} node(s): {}",
                if on { "ON" } else { "OFF" },
                fails.len(),
                fails.join("; ")
            );
            self.note_drive_error(msg, now);
            false
        }
    }

    fn water_reassert_secs(sc: &crate::config::SleepConfig) -> u64 {
        sc.reassert_secs.clamp(1, WATER_REASSERT_MAX_SECS)
    }

    fn tick(&self) {
        self.tick_at(Instant::now());
    }

    fn tick_at(&self, now: Instant) {
        let (want_req, reason, silent) = {
            let d = self.desired.lock().unwrap();
            (
                d.sleep,
                d.reason.clone(),
                now.saturating_duration_since(d.at).as_secs() > DEADMAN_SECS,
            )
        };
        let cfg = self.cfg.get();
        let sc = &cfg.policy.sleep;
        let writes = cfg.control.writes_enabled;
        let mcu_dir = sc.mcu_dir.as_str();
        let st = self.telem.current();
        let ev_busy = Self::ev_rail_busy(&st);
        let hold = self.awake_hold_reason(now);

        // ---- Non-blocking power-cycle continuation ----
        // Bind Option by value first: an `if let` scrutinee temporary would
        // hold the mutex guard for the entire block and deadlock our re-lock.
        let pc_off_at: Option<Instant> = { *self.power_cycle_off_at.lock().unwrap() };
        if let Some(off_at) = pc_off_at {
            let abort = st.can.water_hold() || !writes || ev_busy;
            if abort {
                *self.power_cycle_off_at.lock().unwrap() = None;
                if !st.can.water_hold() {
                    // EV rail or read-only: fall through to normal rules (which
                    // honour `writes` and wake for EV). If switches are still
                    // physically off, `sleeping` stays true so normal logic
                    // handles them consistently.
                    *self.sleeping.lock().unwrap() = self.all_off(mcu_dir);
                }
            } else if now.saturating_duration_since(off_at)
                < Duration::from_secs(POWER_CYCLE_OFF_SECS)
            {
                // Still inside the 5 s off pause — non-blocking return.
                let off_now = self.all_off(mcu_dir);
                *self.sleeping.lock().unwrap() = off_now;
                self.telem.update_no_ts(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = off_now;
                    s.sleep.reason = "power-cycle: inverters silent".into();
                });
                return;
            } else {
                *self.power_cycle_off_at.lock().unwrap() = None;
                // Re-check water on a FRESH telemetry read immediately before
                // driving switches back on.
                if self.telem.current().can.water_hold() {
                    // Fall through to water interlock below; never drive on.
                } else {
                    if writes
                        && !ev_busy
                        && self.drive(mcu_dir, true, now)
                        && !self.telem.current().can.water_hold()
                    {
                        *self.sleeping.lock().unwrap() = false;
                        *self.awake_since.lock().unwrap() = Some(now);
                        *self.last_toggle.lock().unwrap() = Some(now);
                        self.telem.update_no_ts(|s| {
                            s.sleep.enabled = sc.enabled;
                            s.sleep.sleeping = false;
                            s.sleep.reason = String::new();
                        });
                        self.telem.add_event(
                            "info",
                            "sleep",
                            "inverters power-cycled (fresh wake)",
                        );
                        return;
                    }
                    *self.sleeping.lock().unwrap() = self.all_off(mcu_dir);
                    if st.can.water_hold() {
                        // Fall through to water branch.
                    } else {
                        // `drive(true)` failed verification or water raced after
                        // it: publish actual state and let next tick retry via
                        // normal sleep rules.
                        let sleeping_now = self.sleeping();
                        self.telem.update_no_ts(|s| {
                            s.sleep.enabled = sc.enabled;
                            s.sleep.sleeping = sleeping_now;
                            s.sleep.reason = if sleeping_now {
                                "power-cycle wake unconfirmed".into()
                            } else {
                                String::new()
                            };
                        });
                        if !self.telem.current().can.water_hold() {
                            return;
                        }
                    }
                }
            }
        }

        let water_alarm = st.can.water_since != 0;
        let water_hold = st.can.water_hold();
        if water_hold {
            // Cancel any pending power-cycle wake — water owns the switches.
            *self.power_cycle_off_at.lock().unwrap() = None;
            *self.awake_since.lock().unwrap() = None;
            // Monotonic grace: `water_switch_after` is set by `WaterWatch`
            // (`now_mono + 10 s`, or `now_mono` on restored active alarm).
            let water_due = water_alarm && st.can.water_switch_after.is_none_or(|t| now >= t);
            let all_off_now = self.all_off(mcu_dir);
            let reassert = Duration::from_secs(Self::water_reassert_secs(sc));

            if !writes {
                // Read-only: never touch the switches and report honestly.
                *self.sleeping.lock().unwrap() = all_off_now;
                let mut noted = self.water_dryrun_noted.lock().unwrap();
                if !*noted {
                    *noted = true;
                    self.telem.add_event(
                        "info",
                        "sleep",
                        if water_alarm {
                            format!("DRY-RUN: would switch inverters off ({WATER_REASON})")
                        } else {
                            format!("DRY-RUN: would hold inverters off ({WATER_PRE_HOLD_REASON})")
                        },
                    );
                }
                drop(noted);
                self.telem.update_no_ts(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = all_off_now;
                    s.sleep.reason = if water_alarm {
                        format!("{WATER_REASON} (read-only: switches not driven)")
                    } else {
                        format!("{WATER_PRE_HOLD_REASON} (read-only)")
                    };
                    s.can.water_switches_off = all_off_now;
                    s.can.water_status = if all_off_now {
                        "read-only: switches read off physically; driver wrote nothing".into()
                    } else {
                        "read-only: switches NOT driven and 0 W not written by sleep controller"
                            .into()
                    };
                });
                return;
            }

            if water_due || all_off_now {
                // Switch-off due: drive off now if any switch is not verified 0
                // or re-assert interval elapsed. Also when `all_off_now` before
                // `water_due` (already off during grace/pre-alarm): keep off.
                // Units without MCU switch nodes (Power Store/BST) skip switch
                // writes entirely and use the family 0 W setpoint stop instead.
                let has_nodes = !Self::nodes(mcu_dir).is_empty();
                let due_reassert =
                    now.saturating_duration_since(*self.last_write.lock().unwrap()) >= reassert;
                if has_nodes && (!all_off_now || due_reassert) {
                    self.drive(mcu_dir, false, now);
                }
                let after_off = has_nodes && self.all_off(mcu_dir);
                let mut sleeping = self.sleeping.lock().unwrap();
                let was_sleeping = *sleeping;
                *sleeping = after_off;
                drop(sleeping);
                if after_off {
                    *self.awake_since.lock().unwrap() = None;
                    if !was_sleeping {
                        *self.last_toggle.lock().unwrap() = Some(now);
                    }
                }
                let reason_txt = if after_off {
                    WATER_REASON.to_string()
                } else {
                    format!("{WATER_REASON} (switch-off unconfirmed — retrying)")
                };
                self.telem.update_no_ts(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = after_off;
                    if after_off && !was_sleeping {
                        s.sleep.since = crate::telemetry::now_unix();
                    }
                    s.sleep.reason = reason_txt;
                    s.can.water_switches_off = after_off;
                    s.can.water_status = if after_off {
                        "inverters switched off (all switch nodes read back 0)".into()
                    } else if !has_nodes {
                        "no MCU inverter switch nodes on this unit — family 0 W setpoint stop only (not power isolation)".into()
                    } else {
                        "switch-off NOT confirmed by read-back — retrying off and holding 0 W".into()
                    };
                });
                if after_off {
                    let mut logged = self.water_off_logged.lock().unwrap();
                    if !*logged {
                        *logged = true;
                        *self.water_fail_noted.lock().unwrap() = false;
                        self.telem.add_event(
                            "info",
                            "sleep",
                            format!("inverters off ({WATER_REASON})"),
                        );
                    }
                } else {
                    *self.water_off_logged.lock().unwrap() = false;
                    if water_due || !has_nodes {
                        let mut noted = self.water_fail_noted.lock().unwrap();
                        if !*noted {
                            *noted = true;
                            if has_nodes {
                                self.telem.add_event(
                                    "error",
                                    "sleep",
                                    format!(
                                        "water switch-off NOT confirmed: inverters do not all read 0 \
                                         ({WATER_REASON}); holding 0 W setpoint and retrying switches"
                                    ),
                                );
                            } else {
                                self.telem.add_event(
                                    "warn",
                                    "sleep",
                                    format!(
                                        "water stop without MCU inverter switch nodes: holding family 0 W setpoint only ({WATER_REASON}) — not power isolation"
                                    ),
                                );
                            }
                        }
                    }
                }
                *self.water_dryrun_noted.lock().unwrap() = false;
                return;
            }

            // Pre-switch-off grace (10 s) or pre-alarm wet / startup hold with
            // switches currently ON: never drive ON, and report switches ON
            // honestly (sleep.sleeping = false, water_switches_off = false).
            *self.sleeping.lock().unwrap() = false;
            *self.water_off_logged.lock().unwrap() = false;
            self.telem.update_no_ts(|s| {
                s.sleep.enabled = sc.enabled;
                s.sleep.sleeping = false;
                s.sleep.reason = if water_alarm {
                    format!("{WATER_REASON} (0 W grace — switch-off due after {WATER_OFF_DELAY_SECS} s)")
                } else {
                    WATER_PRE_HOLD_REASON.to_string()
                };
                s.can.water_switches_off = false;
                s.can.water_status = if water_alarm {
                    format!("0 W stop enforced; switch-off after {WATER_OFF_DELAY_SECS} s grace")
                } else {
                    "water hold: switches not woken; enforcing 0 W until cabinets confirmed dry".into()
                };
            });
            return;
        }

        // No water interlock active.
        *self.water_dryrun_noted.lock().unwrap() = false;
        *self.water_off_logged.lock().unwrap() = false;
        *self.water_fail_noted.lock().unwrap() = false;
        if st.can.water_switches_off || !st.can.water_status.is_empty() {
            self.telem.update_can(|c| {
                c.water_switches_off = false;
                c.water_status = String::new();
            });
        }

        let hold = hold.filter(|_| !water_hold);
        let want = want_req && !silent && !ev_busy && hold.is_none();
        // The dead-man, the EV rail and an absolute-minimum battery bypass
        // the cooldown (Joel Agrell's exceptions, minus the wake-retry).
        let emergency = st.battery.soc_percent <= cfg.policy.absolute_min_percent;
        let bypass = silent || ev_busy || emergency;
        let toggle_allowed = toggle_allowed(
            *self.last_toggle.lock().unwrap(),
            now,
            bypass,
            sc.min_toggle_cooldown_secs,
        );
        let reason = if silent {
            "dead-man: policy silent".to_string()
        } else if let Some(h) = &hold {
            format!("kept awake: {h}")
        } else {
            reason
        };

        let mut sleeping = self.sleeping.lock().unwrap();
        match (want, *sleeping) {
            (true, false) => {
                if !sc.enabled || !toggle_allowed {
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
                if self.drive(mcu_dir, false, now) {
                    *sleeping = true;
                    *self.awake_since.lock().unwrap() = None;
                    *self.last_toggle.lock().unwrap() = Some(now);
                    self.telem.update_no_ts(|s| {
                        s.sleep.enabled = sc.enabled;
                        s.sleep.sleeping = true;
                        s.sleep.since = crate::telemetry::now_unix();
                        s.sleep.reason = reason.clone();
                    });
                    self.telem
                        .add_event("info", "sleep", format!("inverters off ({reason})"));
                }
            }
            (true, true) => {
                if !writes {
                    return;
                }
                let due = now
                    .saturating_duration_since(*self.last_write.lock().unwrap())
                    .as_secs()
                    >= sc.reassert_secs.max(1);
                if due {
                    self.drive(mcu_dir, false, now);
                }
                let sleeping_now = *sleeping;
                self.telem.update_no_ts(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = sleeping_now;
                    s.sleep.reason = reason.clone();
                });
            }
            (false, true) => {
                if !writes || !toggle_allowed {
                    return;
                }
                // Fresh read right before energizing: never wake into water.
                if self.telem.current().can.water_hold() {
                    return;
                }
                if self.drive(mcu_dir, true, now) {
                    *sleeping = false;
                    *self.awake_since.lock().unwrap() = Some(now);
                    *self.wake_cycled.lock().unwrap() = false;
                    *self.last_toggle.lock().unwrap() = Some(now);
                    self.telem.update_no_ts(|s| {
                        s.sleep.enabled = sc.enabled;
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
                // Wake robustness: non-blocking power-cycle for a bank that is
                // still (partly) silent 45..120 s into a wake. Never blocks the
                // sleep loop on `thread::sleep` and never cycles during water.
                if writes && !ev_busy {
                    let answered = st.inverters.len();
                    let expected = cfg.hardware.inverter_ports.len();
                    let in_window = self
                        .awake_since
                        .lock()
                        .unwrap()
                        .map(|t| {
                            let el = now.saturating_duration_since(t);
                            el >= Duration::from_secs(WAKE_RETRY_AFTER_SECS)
                                && el <= Duration::from_secs(WAKE_RETRY_WINDOW_SECS)
                        })
                        .unwrap_or(false);
                    let mut cycled = self.wake_cycled.lock().unwrap();
                    if answered >= expected.max(1) {
                        *cycled = false;
                    } else if in_window && wake_retry_due(answered, expected, *cycled) {
                        *cycled = true;
                        drop(cycled);
                        drop(sleeping);
                        // Non-blocking: starts off-step now, wake happens in a
                        // later tick after the 5 s pause (water re-checked).
                        self.power_cycle_at(now);
                        return;
                    }
                }
                let sleeping_now = *sleeping;
                self.telem.update_no_ts(|s| {
                    s.sleep.enabled = sc.enabled;
                    s.sleep.sleeping = sleeping_now;
                });
            }
        }
    }

    /// Test hook: synchronous tick with explicit monotonic timestamp.
    #[cfg(test)]
    pub(crate) fn tick_at_for_test(&self, now: Instant) {
        self.tick_at(now);
    }

    /// Test hook: synchronous tick at real monotonic now.
    #[cfg(test)]
    pub(crate) fn tick_for_test(&self) {
        self.tick();
    }

    /// Test hook: replace switch write function (simulate silent kernel drops).
    #[cfg(test)]
    pub(crate) fn set_switch_write_fn_for_test(&mut self, f: fn(&Path, &[u8]) -> io::Result<()>) {
        self.write_node = f;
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
        || last.is_none_or(|t| now.saturating_duration_since(t).as_secs() >= cooldown_secs)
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

    fn cabinet(water_raw: u16) -> Vec<crate::telemetry::CabinetStatus> {
        vec![crate::telemetry::CabinetStatus {
            cabinet: 1,
            water_raw,
            last_seen: crate::telemetry::now_unix(),
        }]
    }

    fn state(mcu: &Path) -> Vec<String> {
        SleepController::nodes(mcu.to_str().unwrap())
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    fn drop_writes(_: &Path, _: &[u8]) -> io::Result<()> {
        // Kernel `mcu_driver` behaviour with sport->users == 0: write() returns
        // Ok(len) and the node keeps its previous value.
        Ok(())
    }

    fn drop_inverter_1(p: &Path, v: &[u8]) -> io::Result<()> {
        if p.file_name().and_then(|s| s.to_str()) == Some("inverter_1") {
            Ok(())
        } else {
            std::fs::write(p, v)
        }
    }

    #[test]
    fn a_partly_silent_bank_is_power_cycled_once_per_wake() {
        assert!(wake_retry_due(1, 3, false));
        assert!(wake_retry_due(2, 3, false));
        assert!(wake_retry_due(0, 3, false), "all silent counts too");
        assert!(!wake_retry_due(1, 3, true), "only once per wake");
        assert!(!wake_retry_due(3, 3, false), "a healthy bank is left alone");
        assert!(!wake_retry_due(3, 3, true));
        assert!(!wake_retry_due(0, 0, false));
    }

    #[test]
    fn power_cycle_is_non_blocking_and_completes_after_five_seconds() {
        let (dir, cfg, telem) = fixture("power-cycle");
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(!sc.sleeping());
        let t0 = Instant::now();
        let started_wall = Instant::now();
        assert!(sc.power_cycle_at(t0));
        assert!(
            started_wall.elapsed() < Duration::from_secs(2),
            "power_cycle start must not block 5 s"
        );
        let mcu = dir.join("mcu");
        assert_eq!(state(&mcu), ["0", "0", "0"], "off step runs synchronously");
        assert!(sc.sleeping());

        // A tick inside the 5 s pause does not sleep and does not turn on.
        let tick_wall = Instant::now();
        sc.tick_at_for_test(t0 + Duration::from_millis(4900));
        assert!(tick_wall.elapsed() < Duration::from_millis(500));
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        sc.tick_at_for_test(t0 + Duration::from_secs(5));
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!sc.sleeping());

        // A car on the rail: refused.
        telem.update(|s| {
            s.ev.available = true;
            s.ev.session = "charging".into();
        });
        assert!(!sc.power_cycle_at(t0));
        telem.update(|s| {
            s.ev.available = false;
            s.ev.session = String::new();
        });
        // Read-only: refused.
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.set_runtime(c);
        assert!(!sc.power_cycle_at(t0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn power_cycle_aborts_wake_when_water_starts_during_wait() {
        let (dir, cfg, telem) = fixture("pc-water-overlap");
        let sc = SleepController::new_detached(cfg, telem.clone());
        let mcu = dir.join("mcu");
        let t0 = Instant::now();
        assert!(sc.power_cycle_at(t0));
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Water alarm starts at t0+2 s, still within its own 10 s switch-off
        // grace — power-cycle must still NOT turn switches back on at t0+5 s.
        telem.update_can(|c| {
            c.water_wet_hold = true;
        });
        telem.set_water_alarm_for_test(true, Some(t0 + Duration::from_secs(12)));
        sc.tick_at_for_test(t0 + Duration::from_millis(4900));
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        sc.tick_at_for_test(t0 + Duration::from_secs(5));
        assert_eq!(state(&mcu), ["0", "0", "0"], "never wake into water");
        assert!(sc.power_cycle_off_at.lock().unwrap().is_none());

        // Also verify overlap where water starts during the final check before
        // wake: after alarm clears and normal cycle runs, water present at t0+5
        // blocks drive(true) at the exact completion tick.
        telem.set_water_alarm_for_test(false, None);
        telem.update_can(|c| c.water_wet_hold = false);
        sc.tick_at_for_test(t0 + Duration::from_secs(10));
        assert_eq!(
            state(&mcu),
            ["1", "1", "1"],
            "dry again -> normal rules resume"
        );

        assert!(sc.power_cycle_at(t0 + Duration::from_secs(20)));
        telem.set_water_alarm_for_test(true, Some(t0 + Duration::from_secs(25)));
        sc.tick_at_for_test(t0 + Duration::from_secs(25));
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn water_switches_off_after_exact_monotonic_ten_seconds_and_holds_off() {
        let (dir, cfg, telem) = fixture("water-mono");
        let mcu = dir.join("mcu");
        let mut c = cfg.get();
        c.policy.sleep.enabled = false;
        c.policy.sleep.min_toggle_cooldown_secs = 3600;
        c.policy.sleep.reassert_secs = 60; // must be capped well below MCU auto-on
        cfg.set_runtime(c);
        assert_eq!(
            SleepController::water_reassert_secs(&cfg.get().policy.sleep),
            5
        );
        let sc = SleepController::new_detached(cfg, telem.clone());
        sc.inhibit("grid rewards: preparing");
        sc.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(60);
        telem.update(|s| {
            s.ev.available = true;
            s.ev.session = "charging".into();
            s.can.cabinets = cabinet(500);
        });
        let t0 = Instant::now();
        telem.set_water_alarm_for_test(true, Some(t0 + Duration::from_secs(10)));
        assert!(!sc.power_cycle_at(t0), "no power-cycle during water hold");

        sc.tick_at_for_test(t0);
        assert_eq!(
            state(&mcu),
            ["1", "1", "1"],
            "grace first for 0 W and EV stop"
        );
        assert!(!telem.current().sleep.sleeping);
        assert!(!telem.current().can.water_switches_off);

        sc.tick_at_for_test(t0 + Duration::from_millis(9900));
        assert_eq!(
            state(&mcu),
            ["1", "1", "1"],
            "9.9 s: still before monotonic delay"
        );

        // Wall clock jumps backwards by a day — monotonic timer unaffected.
        telem.update_no_ts(|s| s.can.water_since = 1_600_000_000); // wall clock jumped to 2020
        sc.tick_at_for_test(t0 + Duration::from_secs(10));
        assert_eq!(state(&mcu), ["0", "0", "0"], "10.0 s: switches off");
        let st = telem.current();
        assert!(st.sleep.sleeping);
        assert!(st.can.water_switches_off);
        assert_eq!(st.sleep.reason, WATER_REASON);

        // MCU auto-reverts a switch by itself: driven off again on next tick
        // (well before a 60 s reassert setting, and capped for due re-asserts).
        std::fs::write(mcu.join("inverter_1"), "1").unwrap();
        sc.tick_at_for_test(t0 + Duration::from_millis(10_500));
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(telem.current().can.water_switches_off);

        // Re-assert also happens periodically (capped at <= 5 s).
        *sc.last_write.lock().unwrap() = t0;
        sc.tick_at_for_test(t0 + Duration::from_secs(16));

        // Alarm over: normal rules apply again (cooldown bypassed via silent).
        telem.set_water_alarm_for_test(false, None);
        telem.update_can(|c| c.cabinets = cabinet(720));
        sc.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(60);
        sc.tick_at_for_test(Instant::now() + Duration::from_secs(3601));
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn silent_kernel_drop_is_never_reported_as_off_and_failure_is_throttled() {
        let (dir, cfg, telem) = fixture("water-drop");
        let mcu = dir.join("mcu");
        let mut sc_arc = SleepController::new_detached(cfg, telem.clone());
        Arc::get_mut(&mut sc_arc).unwrap().write_node = drop_writes;
        let sc = sc_arc;
        let t0 = Instant::now();
        telem.set_water_alarm_for_test(true, Some(t0)); // grace already over

        for k in 0..20 {
            sc.tick_at_for_test(t0 + Duration::from_secs(k));
        }
        assert_eq!(state(&mcu), ["1", "1", "1"], "kernel dropped every write");
        let st = telem.current();
        assert!(
            !sc.sleeping(),
            "sleeping() must not be true on dropped write"
        );
        assert!(!st.sleep.sleeping, "HA/UI sleep flag must not claim off");
        assert!(!st.can.water_switches_off);
        assert!(st.sleep.reason.contains("switch-off unconfirmed"));
        assert!(st.can.water_status.contains("NOT confirmed"));
        let evs = telem.events();
        let summary_errs = evs
            .iter()
            .filter(|e| e.message.contains("water switch-off NOT confirmed"))
            .count();
        assert_eq!(
            summary_errs, 1,
            "summary failure logged once per alarm: {evs:?}"
        );
        let drive_errs = evs
            .iter()
            .filter(|e| e.message.contains("switch OFF failed verification"))
            .count();
        assert!(
            drive_errs <= 2,
            "drive failure events throttled (message unchanged -> <= 1/min): {drive_errs}"
        );

        // Partial drop: only one node drops writes -> still NOT physically off.
        let mut sc_arc = sc;
        Arc::get_mut(&mut sc_arc).unwrap().write_node = drop_inverter_1;
        sc_arc.tick_at_for_test(t0 + Duration::from_secs(30));
        assert_eq!(state(&mcu), ["0", "1", "0"]);
        assert!(!telem.current().sleep.sleeping);
        assert!(!telem.current().can.water_switches_off);

        // Real writes working again -> verified off reported once.
        let mut sc_arc = sc_arc;
        Arc::get_mut(&mut sc_arc).unwrap().write_node = write_node_fs;
        sc_arc.tick_at_for_test(t0 + Duration::from_secs(31));
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(telem.current().sleep.sleeping);
        assert!(telem.current().can.water_switches_off);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn water_during_a_planned_sleep_shows_as_the_reason_and_goes_again() {
        let (dir, cfg, telem) = fixture("water-asleep");
        let sc = SleepController::new_detached(cfg, telem.clone());
        sc.set_desired(true, "planned slot");
        sc.tick_for_test();
        assert_eq!(telem.current().sleep.reason, "planned slot");
        let now = Instant::now();
        telem.set_water_alarm_for_test(true, Some(now + Duration::from_secs(10)));
        sc.tick_at_for_test(now);
        assert_eq!(telem.current().sleep.reason, WATER_REASON);
        assert!(telem.current().sleep.sleeping);
        telem.set_water_alarm_for_test(false, None);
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
        cfg.set_runtime(c);
        let sc = SleepController::new_detached(cfg, telem.clone());
        let t0 = Instant::now();
        telem.set_water_alarm_for_test(true, Some(t0));
        sc.tick_at_for_test(t0);
        assert_eq!(state(&dir.join("mcu")), ["1", "1", "1"]);
        let st = telem.current();
        assert!(!st.sleep.sleeping, "read-only never claims switched off");
        assert!(!st.can.water_switches_off);
        assert!(st.sleep.reason.contains("read-only"));
        assert!(telem
            .events()
            .iter()
            .any(|e| e.message.contains("DRY-RUN") && e.message.contains(WATER_REASON)));

        // Even starting physically off, read-only never drives switches on.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(dir.join("mcu").join(n), "0").unwrap();
        }
        telem.set_water_alarm_for_test(false, None);
        sc.set_desired(false, "planner idle");
        sc.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(60);
        sc.tick_for_test();
        assert_eq!(state(&dir.join("mcu")), ["0", "0", "0"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_with_switches_off_fails_closed_until_water_status_known() {
        let (dir, cfg, telem) = fixture("water-start");
        let mcu = dir.join("mcu");
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "0").unwrap();
        }
        let mut c = cfg.get();
        c.hardware.can_poll = true;
        cfg.set_runtime(c);
        telem.update_can(|c| c.water_startup_hold = true);

        let sc = SleepController::new_detached(cfg, telem.clone());
        let t0 = Instant::now();
        // 45 s with NO cabinet answers: must NOT auto-wake on a 30 s timeout.
        sc.tick_at_for_test(t0 + Duration::from_secs(45));
        assert_eq!(state(&mcu), ["0", "0", "0"], "fail closed on CAN silence");

        // One cabinet answering dry is NOT every expected cabinet: while
        // `water_startup_hold` remains set, switches stay off even though
        // `can.cabinets` is non-empty and `last_answer_wet()` is false.
        telem.update_no_ts(|s| {
            s.can.cabinets = cabinet(620);
            s.can.water_startup_hold = true;
        });
        assert!(!telem.current().can.last_answer_wet());
        sc.tick_at_for_test(t0 + Duration::from_secs(90));
        assert_eq!(
            state(&mcu),
            ["0", "0", "0"],
            "other cabinets still unconfirmed"
        );

        // Pre-alarm wet hold also blocks wake with no alarm latched yet.
        telem.update_can(|c| {
            c.water_startup_hold = false;
            c.water_wet_hold = true;
        });
        sc.tick_at_for_test(t0 + Duration::from_secs(95));
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        // Every expected cabinet confirmed fresh dry -> hold releases -> wake.
        telem.update_can(|c| {
            c.water_wet_hold = false;
            c.water_startup_hold = false;
        });
        sc.tick_at_for_test(t0 + Duration::from_secs(100));
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_mcu_auto_on_keeps_switches_on_honestly_and_never_pokes_wake() {
        let (dir, cfg, telem) = fixture("water-start-auto-on");
        let mcu = dir.join("mcu");
        let mut c = cfg.get();
        c.hardware.can_poll = true;
        c.policy.sleep.enabled = false;
        c.policy.sleep.min_toggle_cooldown_secs = 0;
        cfg.set_runtime(c);
        telem.update_can(|c| c.water_startup_hold = true);
        let sc = SleepController::new_detached(cfg, telem.clone());
        assert!(!sc.sleeping(), "switches read 1 at construction");
        let t0 = Instant::now();
        for s in [0u64, 5, 15, 60] {
            sc.tick_at_for_test(t0 + Duration::from_secs(s));
            assert_eq!(state(&mcu), ["1", "1", "1"]);
            assert!(!telem.current().sleep.sleeping);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn startup_syncs_the_switch_state_from_sysfs() {
        let (_dir, cfg, telem) = fixture("startup-sync");
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(std::path::Path::new(&mcu).join(n), "0").unwrap();
        }
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(sc.sleeping());
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(std::path::Path::new(&mcu).join(n), "1").unwrap();
        }
        let sc = SleepController::new_detached(cfg.clone(), telem.clone());
        assert!(!sc.sleeping());
    }

    #[test]
    fn sleeps_reasserts_and_wakes() {
        let (dir, cfg, telem) = fixture("cycle");
        let mcu = dir.join("mcu");
        let c = SleepController::make(cfg, telem.clone(), false);
        let t0 = Instant::now();
        c.tick_at(t0);
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());

        c.set_desired(true, "test sleep");
        c.tick_at(t0 + Duration::from_secs(1));
        assert_eq!(state(&mcu), ["0", "0", "0"]);
        assert!(c.sleeping());
        assert!(telem.current().sleep.sleeping);

        // External revert (the MCU auto-restore) is corrected on re-assert.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), "1").unwrap();
        }
        c.set_desired(true, "test sleep");
        c.tick_at(t0 + Duration::from_secs(5));
        assert_eq!(state(&mcu), ["0", "0", "0"]);

        c.set_desired(false, "slot ended");
        // Cooldown bypassed via silent? Use non-cooldown path: advance past
        // default 30 s cooldown.
        c.tick_at(t0 + Duration::from_secs(40));
        assert_eq!(state(&mcu), ["1", "1", "1"]);
        assert!(!c.sleeping());
        assert!(!telem.current().sleep.sleeping);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_log_reports_actual_wake_reason() {
        let (dir, cfg, telem) = fixture("wake-reason");
        let sc = SleepController::new_detached(cfg, telem.clone());

        sc.set_desired(true, "sleep: doze: PV 0 W under the inverters' overhead");
        sc.tick_for_test();
        assert!(sc.sleeping());
        sc.set_desired(false, "probe: measuring PV");
        sc.tick_for_test();
        assert!(!sc.sleeping());
        let evs = telem.events();
        assert!(
            evs.iter()
                .any(|e| e.message == "inverters on (probe: measuring PV)"),
            "wake reason in log: {evs:?}"
        );

        sc.set_desired(true, "sleep: planned slot");
        sc.tick_for_test();
        assert!(sc.sleeping());
        telem.update(|s| {
            s.ev.available = true;
            s.ev.session = "charging".into();
        });
        sc.tick_for_test();
        assert!(!sc.sleeping());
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
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        let c = SleepController::new_detached(cfg, telem);
        c.set_desired(true, "planned sleep");
        c.inhibit("grid rewards: preparing");
        c.tick_for_test();
        assert!(!c.sleeping(), "inhibit overrides a sleep request");
        assert_eq!(state(std::path::Path::new(&mcu)), ["1", "1", "1"]);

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
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        let c = SleepController::make(cfg, telem, false);
        c.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(DEADMAN_SECS + 5);
        c.tick_for_test();
        assert_eq!(state(std::path::Path::new(&mcu)), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_never_touches_the_switches() {
        let (dir, cfg, telem) = fixture("ro");
        let mut c = cfg.get();
        c.control.writes_enabled = false;
        cfg.set_runtime(c);
        let mcu = cfg.get().policy.sleep.mcu_dir.clone();
        let c = SleepController::make(cfg, telem, false);
        c.set_desired(true, "t");
        c.desired.lock().unwrap().at = Instant::now() - Duration::from_secs(DEADMAN_SECS + 5);
        c.tick_for_test();
        assert_eq!(state(std::path::Path::new(&mcu)), ["1", "1", "1"]);
        assert!(!c.sleeping());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
