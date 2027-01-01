// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm

use crate::config::Store as ConfigStore;
use crate::control::{self, WriteRecord};
use crate::ev::{self, EvError, EvGun};
use crate::telemetry::{self, Store as TelemStore};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const WATCHDOG_MISSES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Start,
    Stop,
    SetCurrent,
    /// Start a manual session that ends after `hardware.ev_charge_now_hours`.
    ChargeNow,
}

pub struct EvCmd {
    pub action: Action,
    pub amps: u8,
    pub source: String,
    pub reply: Sender<Result<String, String>>,
}

#[derive(Clone)]
pub struct Hub {
    tx: Arc<Mutex<Sender<EvCmd>>>,
}

impl Hub {
    pub fn new() -> (Hub, Receiver<EvCmd>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            Hub {
                tx: Arc::new(Mutex::new(tx)),
            },
            rx,
        )
    }

    pub fn request(
        &self,
        action: Action,
        amps: u8,
        source: &str,
        wait: Duration,
    ) -> Result<String, String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let cmd = EvCmd {
            action,
            amps,
            source: source.to_string(),
            reply: reply_tx,
        };
        self.tx
            .lock()
            .unwrap()
            .send(cmd)
            .map_err(|_| "ev controller is not running".to_string())?;
        reply_rx
            .recv_timeout(wait)
            .unwrap_or_else(|_| Err("ev controller did not answer in time".into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    /// Waiting for the inverters (EV gun rail) to power up after releasing
    /// sleep. Counts as active so the rail stays up and the session is not
    /// abandoned while the inverters auto-wake (~20 s).
    Waking,
    Starting,
    Charging,
    Stopping,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Waking => "waking",
            Phase::Starting => "starting",
            Phase::Charging => "charging",
            Phase::Stopping => "stopping",
        }
    }
    fn active(self) -> bool {
        matches!(self, Phase::Waking | Phase::Starting | Phase::Charging)
    }
}

struct Session {
    phase: Phase,
    /// The current actually sent to the gun (after fuse/limit clamping).
    target_amps: u8,
    /// The current the user asked for (manual sessions). The fuse limiter may
    /// run below this and returns to it when headroom recovers.
    requested_amps: u8,
    manual: bool,
    started_at: u64,
    low_surplus_streak: u32,
    /// Consecutive ticks where we commanded current but the car drew ~none —
    /// the car finished its charge (or stopped accepting) and drops CP.
    no_draw_streak: u32,
    /// This session was adopted from a gun that was already charging (driver
    /// restart), not started by us. Only affects bookkeeping/logging.
    adopted: bool,
    /// Started by the front-panel IoT button. A button press may have been
    /// accidental, so a session that finds no car (gun never ready) is reverted
    /// sooner than a deliberate web/MQTT start.
    from_button: bool,
    /// Timed "Charge now" end time (unix seconds), if any.
    deadline: Option<u64>,
    /// Monotonic instant we entered `Phase::Stopping` (lazily set in `tick`),
    /// so a gun powered off (e.g. by water switch-off) cannot stay in
    /// `"stopping"` — and keep the EV rail hold — forever.
    stopping_since: Option<Instant>,
}

impl Session {
    fn new(phase: Phase, target_amps: u8, manual: bool) -> Session {
        Session {
            phase,
            target_amps,
            requested_amps: target_amps,
            manual,
            started_at: telemetry::now_unix(),
            low_surplus_streak: 0,
            no_draw_streak: 0,
            adopted: false,
            from_button: false,
            deadline: None,
            stopping_since: None,
        }
    }
}

/// Lowest current configured for the built-in gun (6..=16 A).
fn min_amps(hw: &crate::config::HardwareConfig) -> u8 {
    hw.ev_min_current_a.clamp(6, 16) as u8
}

/// A car stops accepting current when it reaches its own charge limit (SOC or
/// kWh target), which it keeps to itself — the gun only shows current fall to
/// ~0. Two ticks of that while we commanded current — after a grace period for
/// the start ramp — end the session.
const COMPLETION_MISSES: u32 = 2;
const START_GRACE_SECS: u64 = 30;
/// After switching the inverter rail + EV LEDs on (vendor sysfs sequence),
/// the gun controller needs a few seconds before it answers on serial.
const WAKING_SETTLE_SECS: u64 = 5;

pub fn watts_per_amp(hw: &crate::config::HardwareConfig) -> f64 {
    (hw.ev_voltage_v.max(1) * hw.ev_phases.max(1)) as f64
}

/// Amperes the EV may draw (a *total*, not an increment) so that house load
/// plus EV stays under the main fuse. The household load is total consumption
/// minus the EV's own draw; the EV may draw up to the rest of the fuse budget.
/// The result is capped at `fuse − reserve` and the charger maximum. Returns
/// `None` when no fuse limit is configured.
pub fn fuse_headroom_amps(
    fuse: &crate::config::FuseGuardConfig,
    hw: &crate::config::HardwareConfig,
    st: &telemetry::State,
) -> Option<u8> {
    if fuse.main_fuse_a == 0 {
        return None;
    }
    // One main-fuse guard for battery charging and both chargers: the usable
    // current is the configured share (`limit_percent`) of the main fuse.
    let usable = fuse.limit_a().min(ev::MAX_CURRENT_A as f64);
    if usable <= 0.0 {
        return Some(0);
    }
    let fuse_w = usable * watts_per_amp(hw);
    // The household load is total consumption minus the EV's own draw. Use the
    // derived `load` (PV + grid − battery), NOT `grid − ev`: when the battery
    // discharges, grid import drops below the EV's draw and `grid − ev` goes
    // negative, which would wrongly look like free headroom. `load` includes
    // the EV, so subtracting the EV gives the rest of the house.
    //
    // When the B-sensor is fresh use its smoothed `net_w_avg` as the grid term
    // (less jitter -> steadier current; the 300 W step reset keeps real jumps
    // sharp). Falls back to the raw derived load.
    let total = if st.load.derived {
        st.load.net_w
    } else {
        st.grid.net_w
    };
    let total = if st.meter.available && st.meter.net_w_avg != 0.0 {
        // meter.net_w_avg is the grid term; rebuild the load total around it.
        let other = total - st.grid.net_w;
        st.meter.net_w_avg + other
    } else {
        total
    };
    let house_w = (total - st.ev.charging_w).max(0.0);
    let headroom_w = fuse_w - house_w;
    if headroom_w <= 0.0 {
        return Some(0);
    }
    let amps = (headroom_w / watts_per_amp(hw)).floor();
    Some(amps.clamp(0.0, usable) as u8)
}

/// The user's absolute current cap (`ev_max_current_a`, 0 = no cap), never
/// below the minimum current the car can charge at. (Ported from Joel
/// Agrell's fork.)
fn user_cap_amps(hw: &crate::config::HardwareConfig) -> Option<u8> {
    (hw.ev_max_current_a > 0).then(|| (hw.ev_max_current_a.min(16) as u8).max(min_amps(hw)))
}

/// Everything that limits the car's current: the fuse headroom and the user's
/// cap. `None` when neither applies.
pub fn amps_ceiling(
    fuse: &crate::config::FuseGuardConfig,
    hw: &crate::config::HardwareConfig,
    st: &telemetry::State,
) -> Option<u8> {
    match (fuse_headroom_amps(fuse, hw, st), user_cap_amps(hw)) {
        (Some(head), Some(cap)) => Some(head.min(cap)),
        (head, cap) => head.or(cap),
    }
}

/// Auto-mode current: charge from PV/grid surplus, then cap to the fuse
/// headroom so house + EV never exceeds the main fuse. If the house alone is
/// already near the fuse, this returns 0 (the caller stops the session).
pub fn desired_amps(
    fuse: &crate::config::FuseGuardConfig,
    hw: &crate::config::HardwareConfig,
    st: &telemetry::State,
) -> u8 {
    let surplus = -st.grid.net_w;
    let from_surplus = if surplus <= 0.0 {
        0
    } else {
        ((surplus / watts_per_amp(hw)).floor() as u8).min(ev::MAX_CURRENT_A)
    };
    match amps_ceiling(fuse, hw, st) {
        Some(head) => from_surplus.min(head),
        None => from_surplus,
    }
}

pub fn window_allows(window: &str, tz_offset_secs: i32, now: u64) -> Result<bool, String> {
    let w = window.trim();
    if w.is_empty() {
        return Ok(true);
    }
    let (start, end) = w
        .split_once('-')
        .ok_or_else(|| format!("bad ev_window {window:?} (want HH:MM-HH:MM)"))?;
    let parse = |s: &str| -> Result<u32, String> {
        let (h, m) = s
            .trim()
            .split_once(':')
            .ok_or_else(|| format!("bad time {s:?}"))?;
        let h: u32 = h.trim().parse().map_err(|_| format!("bad hour in {s:?}"))?;
        let m: u32 = m
            .trim()
            .parse()
            .map_err(|_| format!("bad minute in {s:?}"))?;
        if h > 23 || m > 59 {
            return Err(format!("time out of range in {s:?}"));
        }
        Ok(h * 60 + m)
    };
    let (start, end) = (parse(start)?, parse(end)?);
    let local = (now as i64 + tz_offset_secs as i64).rem_euclid(86_400) as u32;
    let mins = (local / 60) % 1440;
    Ok(if start <= end {
        mins >= start && mins < end
    } else {
        mins >= start || mins < end
    })
}

fn inverters_healthy(st: &telemetry::State, expected: usize) -> bool {
    if expected == 0 {
        return true;
    }
    st.inverters.len() >= expected
        && st
            .inverters
            .iter()
            .all(|i| i.running && i.faults.is_empty())
}

fn gate(
    fuse: &crate::config::FuseGuardConfig,
    hw: &crate::config::HardwareConfig,
    tz_offset_secs: i32,
    st: &telemetry::State,
    vendor_app: bool,
    for_auto_start: bool,
) -> Result<(), String> {
    if vendor_app {
        return Err("vendor app running, hardware is not ours".into());
    }
    if st.can.water_hold() {
        return Err(if st.can.water_since != 0 {
            "water in the battery cabinet".into()
        } else {
            "cabinet water protection hold (wet sensor or unconfirmed dry status)".into()
        });
    }
    // [gridrewards] seam: auto EV charging yields while balancing is active
    // so the car's draw does not distort grid-meter balancing delivery.
    if for_auto_start && st.gridrewards.preempt_ev {
        return Err("grid rewards: balancing task active".into());
    }
    if hw.ev_require_inverters && !inverters_healthy(st, hw.inverter_ports.len()) {
        return Err("inverters not healthy".into());
    }
    if hw.ev_max_grid_import_w > 0 {
        if !st.meter.available {
            return Err("no grid meter reading".into());
        }
        if st.grid.net_w > hw.ev_max_grid_import_w as f64 {
            return Err(format!(
                "grid import {:.0} W over limit {} W",
                st.grid.net_w, hw.ev_max_grid_import_w
            ));
        }
    }
    // Main-fuse protection: if the house alone (total load minus the EV's own
    // draw) is already at or over the fuse, no EV current is safe — refuse to
    // start and stop an active session. Use the derived `load`, not
    // `grid − ev` (the battery discharge makes grid < ev otherwise).
    if fuse.main_fuse_a > 0 {
        if !st.meter.available {
            return Err("no grid meter reading".into());
        }
        let total = if st.load.derived {
            st.load.net_w
        } else {
            st.grid.net_w
        };
        let house_w = total - st.ev.charging_w;
        let limit_a = fuse.limit_a();
        let fuse_w = limit_a * watts_per_amp(hw);
        if house_w >= fuse_w {
            return Err(format!(
                "house load {:.0} W already at the {:.1} A fuse limit ({:.0} W)",
                house_w, limit_a, fuse_w
            ));
        }
    }
    if for_auto_start && !window_allows(&hw.ev_window, tz_offset_secs, telemetry::now_unix())? {
        return Err("outside ev_window".into());
    }
    Ok(())
}

/// Single-charger-at-a-time check, applied only when *starting* a new
/// session — an already-running built-in session is never stopped by OCPP.
fn check_other_charger(
    hw: &crate::config::HardwareConfig,
    st: &telemetry::State,
) -> Result<(), String> {
    if !hw.ev_allow_both && st.ocpp_ev.charging {
        return Err("external OCPP charger is charging".into());
    }
    Ok(())
}

struct Ctx {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    state_dir: PathBuf,
    bus: Option<Arc<crate::bus::Bus>>,
    /// Current the user asked for while nothing is charging. The web current
    /// slider and the IoT button set this without starting; the next Start
    /// (button or web) uses it (0 = the charger's default). Changing the
    /// slider with no session must NOT start charging.
    idle_amps: Arc<std::sync::atomic::AtomicU8>,
    /// Water-stop serial rate limit and once-per-hold bookkeeping so a command
    /// flood or 200 ms loop slices never spam stop frames or event logs.
    last_water_stop: Mutex<Option<Instant>>,
    water_hold_noted: Mutex<bool>,
}

struct View {
    session: &'static str,
    target_current_a: u8,
    desired_current_a: u8,
    blocked_reason: String,
    auto: bool,
    manual: bool,
    charge_now_left_s: u64,
    mode: String,
    session_started_at: u64,
}

impl Ctx {
    fn hw(&self) -> crate::config::HardwareConfig {
        self.cfg.get().hardware.clone()
    }

    fn fuse(&self) -> crate::config::FuseGuardConfig {
        self.cfg.get().policy.fuse_guard
    }

    fn tz(&self) -> i32 {
        self.cfg.get().prices.tz_offset_now() as i32
    }

    fn vendor_app(&self) -> bool {
        crate::vendor_app_running()
    }

    fn journal(&self, name: &str, amps: i32, source: &str, result: &str, reason: &str) {
        control::append_write_record(
            &self.state_dir,
            &WriteRecord {
                ts: telemetry::now_unix(),
                source: source.to_string(),
                register: "ev:gun".to_string(),
                name: name.to_string(),
                value: amps,
                result: result.to_string(),
                reason: reason.to_string(),
            },
        );
    }

    fn publish_control(&self, view: &View) {
        self.telem.update(|st| {
            st.ev.session = view.session.to_string();
            st.ev.target_current_a = view.target_current_a;
            st.ev.desired_current_a = view.desired_current_a;
            st.ev.blocked_reason = view.blocked_reason.clone();
            st.ev.auto = view.auto;
            st.ev.manual = view.manual;
            st.ev.charge_now_left_s = view.charge_now_left_s;
            st.ev.session_started_at = view.session_started_at;
        });
    }

    fn publish_reading(&self, view: &View, reading: &ev::Reading) {
        let charging_w = reading
            .status
            .as_ref()
            .and_then(|g| g.power_w())
            .unwrap_or(0.0);
        let app_cfg = self.cfg.get();
        let hw = app_cfg.hardware.clone();
        let fuse = app_cfg.policy.fuse_guard;
        self.telem.update(|st| {
            let id = reading.identity.clone().unwrap_or_default();
            let status = reading.status.clone().unwrap_or_default();
            // Presence: the gun controller answers its identity query. The
            // gun is powered from the inverter rail, so during sleep (rail off)
            // a timeout is expected, not "no charger": keep the last known
            // presence while asleep instead of flipping it to absent nightly.
            let identity_present = reading.identity.is_some();
            let present = if identity_present {
                true
            } else if st.sleep.sleeping {
                st.ev.present
            } else {
                false
            };
            let (_, ev_phase_a) = status.phase_vi();
            let now = telemetry::now_unix();
            // The fuse guard holds back the car's unmet current for a short
            // window after a start or a raised target (the meter lags the
            // ramp). Armed only when the gun reports the car active: a full
            // or unplugged car reserves nothing.
            let ramp_until = if !status.is_ready() {
                0
            } else if !st.ev.ready || view.target_current_a > st.ev.target_current_a {
                now + u64::from(hw.ev_ramp_reserve_secs)
            } else {
                st.ev.ramp_until
            };
            st.ev = telemetry::EvState {
                available: true,
                updated_at: reading.at,
                online: reading.error.is_none(),
                state: status.state,
                ready: status.is_ready(),
                charging_w,
                fuse_headroom_a: 0,
                max_current_a: status.max_current_a().unwrap_or(0),
                serial: id.serial,
                version: id.version,
                last_error: reading.error.clone().unwrap_or_default(),
                session: view.session.to_string(),
                target_current_a: view.target_current_a,
                desired_current_a: view.desired_current_a,
                ramp_until,
                current_a: ev_phase_a,
                blocked_reason: view.blocked_reason.clone(),
                auto: view.auto,
                manual: view.manual,
                charge_now_left_s: view.charge_now_left_s,
                mode: view.mode.clone(),
                session_started_at: view.session_started_at,
                enabled: hw.ev_enabled,
                // "probed & absent" is only meaningful while awake; during
                // sleep an unanswered gun does not mean there is no charger.
                probed: present || !st.sleep.sleeping,
                present,
            };
            // The gun measures the car's draw directly. While EV is enabled it
            // is the source of the vehicle sink, so the load/display/planner
            // see the charge instead of a permanent 0. Below a few watts treat
            // it as idle to avoid noise driving the `ev_no_discharge` gate.
            // The car's draw is the two chargers together: behind the meter
            // (`in_grid_meter`) the wallbox's draw is already inside the grid
            // reading; in front of it the display figures add it instead
            // (see `display_car_w`).
            if hw.ev_enabled {
                st.vehicle_w = vehicle_draw_w(charging_w, st.ocpp_ev.charging, st.ocpp_ev.power_w);
                // Surface the main-fuse headroom in every mode so the operator
                // (and the UI) can see how much the fuse allows right now, not
                // just in auto mode via `desired_current_a`.
                st.ev.fuse_headroom_a = fuse_headroom_amps(&fuse, &hw, st).unwrap_or(0);
            }
        });
    }

    fn view(
        &self,
        hw: &crate::config::HardwareConfig,
        session: Option<&Session>,
        blocked: Option<&str>,
        desired: u8,
    ) -> View {
        let idle = self.idle_amps.load(std::sync::atomic::Ordering::SeqCst);
        let (session_label, target, started_at) = match session {
            Some(s) => (s.phase.label(), s.target_amps, s.started_at),
            // Idle: show the current the slider set for the next start.
            None => ("idle", idle, 0),
        };
        let now = telemetry::now_unix();
        let (manual, charge_now_left_s) = match session {
            Some(s) if s.phase.active() => {
                (s.manual, s.deadline.map_or(0, |d| d.saturating_sub(now)))
            }
            _ => (false, 0),
        };
        View {
            session: session_label,
            target_current_a: target,
            desired_current_a: desired,
            blocked_reason: blocked.unwrap_or("").to_string(),
            auto: hw.ev_charge_mode != "manual",
            manual,
            charge_now_left_s,
            mode: hw.ev_charge_mode.clone(),
            session_started_at: started_at,
        }
    }

    fn with_gun<T>(
        &self,
        hw: &crate::config::HardwareConfig,
        f: impl FnOnce(&mut EvGun) -> Result<T, EvError>,
    ) -> Result<T, String> {
        self.with_gun_timed(
            hw,
            Duration::from_secs(10),
            Duration::from_millis(hw.ev_timeout_ms.max(100)),
            f,
        )
    }

    /// `with_gun` with explicit port-lock wait and serial response timeout so
    /// an emergency water stop has a strictly bounded worst-case latency even
    /// if the user configured a huge `ev_timeout_ms` or the port lock is held.
    fn with_gun_timed<T>(
        &self,
        hw: &crate::config::HardwareConfig,
        lock_wait: Duration,
        io_timeout: Duration,
        f: impl FnOnce(&mut EvGun) -> Result<T, EvError>,
    ) -> Result<T, String> {
        let _lock = ev::PortLock::acquire(&self.state_dir, lock_wait)?;
        let mut gun = EvGun::open(&hw.ev_port, hw.ev_baud, io_timeout)?;
        f(&mut gun).map_err(|e| e.to_string())
    }

    fn send_start(&self, hw: &crate::config::HardwareConfig, amps: u8) -> Result<(), String> {
        self.with_gun(hw, |gun| {
            gun.set_max_current(amps)?;
            gun.start_charging()?;
            Ok(())
        })
    }

    fn send_stop(&self, hw: &crate::config::HardwareConfig) -> Result<(), String> {
        self.with_gun(hw, |gun| gun.stop_charging().map(|_| ()))
    }

    /// Bounded emergency stop for water holds: <= 800 ms port-lock wait and
    /// <= 800 ms serial response timeout (default 400 ms), so water stop
    /// latency cannot be stretched by serial stalls.
    fn send_water_stop(&self, hw: &crate::config::HardwareConfig) -> Result<(), String> {
        if hw.ev_port.is_empty() {
            return Err("ev_port not configured".into());
        }
        self.with_gun_timed(
            hw,
            Duration::from_millis(800),
            Duration::from_millis(hw.ev_timeout_ms.clamp(100, 800)),
            |gun| gun.stop_charging().map(|_| ()),
        )
    }

    fn send_current(&self, hw: &crate::config::HardwareConfig, amps: u8) -> Result<(), String> {
        self.with_gun(hw, |gun| gun.set_max_current(amps).map(|_| ()))
    }

    /// Bring the EV gun up the way the vendor app does — purely through the
    /// MCU sysfs, no serial/MCU frames: switch the three inverters on, then the
    /// EV LEDs on. The gun controller is powered from the inverter rail and
    /// needs a few seconds after that before it answers on its serial port, so
    /// the caller must wait ~5 s afterwards before talking to it.
    fn ev_enable_sysfs(&self, hw: &crate::config::HardwareConfig) -> Result<(), String> {
        // Water interlock FIRST: never write inverter switches `1` during a
        // water alarm, pre-alarm wet hold or fail-closed startup water hold.
        if self.telem.current().can.water_hold() {
            return Err("water protection hold: refusing to energize EV rail".into());
        }
        if !self.cfg.get().control.writes_enabled {
            return Ok(());
        }
        let base = std::path::Path::new(&hw.mcu_sysfs);
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            if self.telem.current().can.water_hold() {
                return Err("water protection hold started during EV rail enable".into());
            }
            let _ = std::fs::write(base.join(n), b"1");
        }
        // EV LEDs (light mode): both on, as the vendor's `echo 1` does.
        for n in ["ev_green", "ev_red"] {
            let _ = std::fs::write(base.join(n), b"1");
        }
        // Power the EV-gun board: enable the inverter AC output with Modbus
        // FC16 0x0FD3 = 1 on HiSolar inverters (never on BST, where 0x0FD3 is
        // not a writable register). Re-check water immediately before this
        // direct bus write, which bypasses Controller's queue.
        if self.telem.current().can.water_hold() {
            return Err("water protection hold started before AC output enable".into());
        }
        let is_bst = if hw.inverter_family != "auto" {
            hw.inverter_family == "bst"
        } else {
            self.telem.current().inverter_family == "bst"
        };
        if !is_bst {
            if let Some(bus) = &self.bus {
                if bus.is_connected() && !self.telem.current().can.water_hold() {
                    let timeout = std::time::Duration::from_millis(
                        self.cfg.get().control.inverter_timeout_ms.clamp(200, 1500),
                    );
                    let (ok, _errs) = bus.enable_ac_output_all(hw.inverter_slave_id, timeout);
                    if ok > 0 {
                        self.telem.add_event(
                            "info",
                            "evgun",
                            format!("enabled inverter AC output (0x0FD3=1) on {ok} inverter(s)"),
                        );
                    }
                }
            }
        }
        if self.telem.current().can.water_hold() {
            return Err("water protection hold active".into());
        }
        Ok(())
    }
}

fn journal_send(
    ctx: &Ctx,
    name: &str,
    amps: i32,
    source: &str,
    sent: &Result<(), String>,
    reason: &str,
) {
    let result = match sent {
        Ok(()) => "written".to_string(),
        Err(e) => format!("error: {e}"),
    };
    ctx.journal(name, amps, source, &result, reason);
}

fn default_amps(st: &telemetry::State) -> u8 {
    match st.ev.max_current_a {
        a if (ev::MIN_CURRENT_A..=ev::MAX_CURRENT_A).contains(&a) => a,
        _ => ev::MAX_CURRENT_A,
    }
}

fn handle_command(
    ctx: &Ctx,
    session: &mut Option<Session>,
    action: Action,
    amps: u8,
    source: &str,
) -> Result<String, String> {
    let hw = ctx.hw();
    let fuse = ctx.fuse();
    if !hw.ev_enabled {
        return Err("ev disabled (hardware.ev_enabled is false)".into());
    }
    let st = ctx.telem.current();
    match action {
        Action::Stop => {
            let active = session.as_ref().is_some_and(|s| s.phase.active());
            // Send the stop frame if we think a session runs, or if the gun is
            // physically drawing power (covers a restart-orphaned session that
            // has not been re-adopted yet). A stop is always safe to send.
            let drawing = st.ev.charging_w > 200.0 || st.ev.state != 0;
            if active || drawing {
                let sent = if st.can.water_hold() {
                    ctx.send_water_stop(&hw)
                } else {
                    ctx.send_stop(&hw)
                };
                journal_send(ctx, "ev_gun_stop", 0, source, &sent, "user request");
                if let Some(s) = session.as_mut() {
                    s.phase = Phase::Stopping;
                    s.target_amps = 0;
                }
                return match sent {
                    Ok(()) => Ok("stop sent".to_string()),
                    Err(e) => Err(format!("stop failed: {e}")),
                };
            }
            Ok("not charging".to_string())
        }
        Action::SetCurrent if !session.as_ref().is_some_and(|s| s.phase.active()) => {
            // No active session: the slider just records the current to use
            // when a session next starts. It must NOT start charging.
            let amps = if amps != 0 { amps } else { default_amps(&st) };
            if !(ev::MIN_CURRENT_A..=ev::MAX_CURRENT_A).contains(&amps) {
                return Err(format!(
                    "current {amps} A outside {}..{} A",
                    ev::MIN_CURRENT_A,
                    ev::MAX_CURRENT_A
                ));
            }
            ctx.idle_amps
                .store(amps, std::sync::atomic::Ordering::SeqCst);
            Ok(format!(
                "current set to {amps} A for the next charge (not started)"
            ))
        }
        Action::Start | Action::SetCurrent | Action::ChargeNow => {
            // Gate every start AND every active-session current change on the
            // water/wet/startup hold (previously active-session SetCurrent and
            // ChargeNow bypassed `gate` completely).
            if st.can.water_hold() {
                let why = if st.can.water_since != 0 {
                    "water in the battery cabinet"
                } else {
                    "cabinet water protection hold"
                };
                ctx.journal("ev_gun_command", amps as i32, source, "rejected", why);
                return Err(format!("refused: {why}"));
            }
            // Start, or change the current of an already-running session.
            // For a fresh Start, prefer the current the user set while idle.
            let idle = ctx.idle_amps.load(std::sync::atomic::Ordering::SeqCst);
            let req = if amps != 0 {
                amps
            } else if idle != 0 {
                idle
            } else {
                0
            };
            let amps = if req != 0 { req } else { default_amps(&st) };
            if !(ev::MIN_CURRENT_A..=ev::MAX_CURRENT_A).contains(&amps) {
                return Err(format!(
                    "current {amps} A outside {}..{} A",
                    ev::MIN_CURRENT_A,
                    ev::MAX_CURRENT_A
                ));
            }
            if let Some(s) = session.as_mut() {
                if s.phase.active() {
                    // Remember what the user asked for; send min(requested,
                    // fuse headroom) now, and the tick keeps it in step.
                    s.requested_amps = amps;
                    s.manual = true;
                    if action == Action::ChargeNow {
                        s.deadline =
                            Some(telemetry::now_unix() + u64::from(hw.ev_charge_now_hours) * 3600);
                    }
                    let send_amps = match amps_ceiling(&fuse, &hw, &st) {
                        Some(head) => amps.min(head).max(min_amps(&hw)),
                        None => amps,
                    };
                    // Re-check water immediately before talking to the gun.
                    let live_st = ctx.telem.current();
                    if live_st.can.water_hold() {
                        let sent = ctx.send_water_stop(&hw);
                        journal_send(
                            ctx,
                            "ev_gun_stop",
                            0,
                            "watchdog",
                            &sent,
                            "water hold during current command",
                        );
                        s.phase = Phase::Stopping;
                        s.stopping_since = Some(Instant::now());
                        s.target_amps = 0;
                        return Err("refused: water protection hold started".into());
                    }
                    let sent = ctx.send_current(&hw, send_amps);
                    journal_send(
                        ctx,
                        "ev_gun_max_current",
                        send_amps as i32,
                        source,
                        &sent,
                        "user request",
                    );
                    return match sent {
                        Ok(()) => {
                            s.target_amps = send_amps;
                            Ok(format!("current set to {amps} A"))
                        }
                        Err(e) => Err(format!("set current failed: {e}")),
                    };
                }
            }
            if let Err(reason) = check_other_charger(&hw, &st)
                .and_then(|_| gate(&fuse, &hw, ctx.tz(), &st, ctx.vendor_app(), false))
            {
                // Inverters asleep is expected: the gun is powered from the
                // inverter rail and starting EV should wake it. Register the
                // session in the Waking phase (which keeps the rail up and
                // stops sleep), and let the tick start the gun once the
                // inverters have auto-woken. Every other gate failure (grid
                // import, fuse, no meter, vendor app, other charger) refuses.
                if reason == "inverters not healthy" && hw.ev_require_inverters {
                    ctx.journal("ev_gun_start", amps as i32, source, "waking", &reason);
                    let mut s = Session::new(Phase::Waking, amps, true);
                    s.requested_amps = amps;
                    *session = Some(s);
                    return Ok("waking inverters, then charging".to_string());
                }
                ctx.journal("ev_gun_start", amps as i32, source, "rejected", &reason);
                return Err(format!("refused: {reason}"));
            }
            // Always bring the rail + LEDs up the vendor way (sysfs) and give
            // the gun a few seconds before the first serial exchange — this is
            // the "activate the inverters, wait, then charge" sequence. The
            // Waking phase does that and starts the gun once the inverters are
            // healthy (fuse-clamped at that point from `requested_amps`).
            if let Err(e) = ctx.ev_enable_sysfs(&hw) {
                ctx.journal("ev_gun_start", amps as i32, source, "rejected", &e);
                return Err(format!("refused: {e}"));
            }
            let mut s = Session::new(Phase::Waking, amps, true);
            s.requested_amps = amps;
            if action == Action::ChargeNow {
                s.deadline = Some(telemetry::now_unix() + u64::from(hw.ev_charge_now_hours) * 3600);
            }
            *session = Some(s);
            journal_send(
                ctx,
                "ev_gun_start",
                amps as i32,
                source,
                &Ok(()),
                "waking rail (sysfs inverters+LED), then start",
            );
            Ok("waking inverters, then charging".to_string())
        }
    }
}

/// Decide, for the configured mode, whether to charge right now and at what
/// current (already fuse-capped). `manual` never auto-charges.
fn auto_target(
    fuse: &crate::config::FuseGuardConfig,
    hw: &crate::config::HardwareConfig,
    tz: i32,
    st: &telemetry::State,
) -> (bool, u8) {
    let floor = min_amps(hw);
    // Fuse headroom and the user's absolute current cap, whichever is lower.
    let cap = amps_ceiling(fuse, hw, st).unwrap_or(ev::MAX_CURRENT_A);
    match hw.ev_charge_mode.as_str() {
        "pv_excess" => {
            // Only PV surplus; never import for the car. The surplus-based
            // desired current already returns 0 when importing.
            let amps = desired_amps(fuse, hw, st).min(cap);
            (amps >= floor, amps)
        }
        "cheapest" => {
            let watts = watts_per_amp(hw);
            let change = crate::ev_schedule::cheapest_should_charge(
                telemetry::now_unix(),
                (telemetry::now_unix() as i64 + tz as i64).rem_euclid(86_400) as u32,
                &hw.ev_ready_by,
                hw.ev_target_kwh,
                cap.max(floor),
                &st.prices.next_slots,
                watts,
            );
            (change && cap >= floor, cap)
        }
        "scheduled" => {
            // Same rules as the external OCPP charger's Scheduled mode: charge
            // inside the window per the price rule, outside per the outside
            // rule. No window set: the inside rule applies all day.
            let minute =
                ((telemetry::now_unix() as i64 + tz as i64).rem_euclid(86_400) / 60) as u32;
            let window = parse_window(&hw.ev_window);
            let mode = crate::ev_schedule::parse_schedule_mode(&hw.ev_sched_mode)
                .unwrap_or(crate::ev_schedule::ScheduleMode::FollowSchedule);
            let outside = crate::ev_schedule::parse_outside_mode(&hw.ev_outside_mode)
                .unwrap_or(crate::ev_schedule::OutsideMode::NotHigh);
            let gate = crate::ev_schedule::scheduled_gate(
                window,
                mode,
                outside,
                minute,
                telemetry::now_unix(),
                &st.prices.next_slots,
            );
            (gate.allowed() && cap >= floor, cap)
        }
        _ => (false, 0), // manual
    }
}

/// "HH:MM-HH:MM" into minutes of day; empty or malformed = no window (all day).
fn parse_window(window: &str) -> Option<(u32, u32)> {
    let (start, end) = window.trim().split_once('-')?;
    let (start, end) = (
        crate::ev_schedule::parse_hhmm(start.trim())?,
        crate::ev_schedule::parse_hhmm(end.trim())?,
    );
    Some((start, end))
}

/// The car's total draw: the two chargers together (with
/// single-charger-at-a-time only one is nonzero, so that one *is* the car's
/// draw). A charger below the idle threshold counts as 0 so meter noise does
/// not drive the `ev_no_discharge` gate.
fn vehicle_draw_w(gun_w: f64, ocpp_charging: bool, ocpp_w: f64) -> f64 {
    let gun = if gun_w > 50.0 { gun_w } else { 0.0 };
    let ocpp = if ocpp_charging && ocpp_w > 50.0 {
        ocpp_w
    } else {
        0.0
    };
    gun + ocpp
}

fn auto_step(
    ctx: &Ctx,
    session: &mut Option<Session>,
    st: &telemetry::State,
    desired: u8,
    mode: &str,
) -> Option<String> {
    let hw = ctx.hw();
    let fuse = ctx.fuse();
    if mode == "manual" {
        return None;
    }
    match session.as_mut() {
        Some(s) if s.phase == Phase::Charging && !s.manual => {
            if let Err(reason) = gate(&fuse, &hw, ctx.tz(), st, ctx.vendor_app(), true) {
                let sent = ctx.send_stop(&hw);
                journal_send(ctx, "ev_gun_stop", 0, "policy", &sent, &reason);
                s.phase = Phase::Stopping;
                s.target_amps = 0;
                return Some(format!("auto session stopped: {reason}"));
            }
            if desired < min_amps(&hw) {
                s.low_surplus_streak += 1;
                if s.low_surplus_streak >= 2 {
                    let sent = ctx.send_stop(&hw);
                    journal_send(ctx, "ev_gun_stop", 0, "policy", &sent, "no surplus");
                    s.phase = Phase::Stopping;
                    s.target_amps = 0;
                    return Some("auto session stopped: no surplus".to_string());
                }
            } else {
                s.low_surplus_streak = 0;
                if desired != s.target_amps {
                    let sent = ctx.send_current(&hw, desired);
                    journal_send(
                        ctx,
                        "ev_gun_max_current",
                        desired as i32,
                        "policy",
                        &sent,
                        "auto tracking",
                    );
                    if sent.is_ok() {
                        s.target_amps = desired;
                    }
                }
            }
            None
        }
        Some(_) => None,
        None => {
            if desired < min_amps(&hw) {
                return None;
            }
            if !hw.ev_auto_start {
                return None;
            }
            if let Err(reason) = check_other_charger(&hw, st)
                .and_then(|_| gate(&fuse, &hw, ctx.tz(), st, ctx.vendor_app(), true))
            {
                return Some(reason);
            }
            let sent = ctx.send_start(&hw, desired);
            journal_send(
                ctx,
                "ev_gun_start",
                desired as i32,
                "policy",
                &sent,
                if mode == "cheapest" {
                    "cheapest-hours charging"
                } else if mode == "scheduled" {
                    "scheduled charging"
                } else {
                    "PV-excess charging"
                },
            );
            match sent {
                Ok(()) => {
                    *session = Some(Session::new(Phase::Starting, desired, false));
                    None
                }
                Err(e) => Some(format!("auto start failed: {e}")),
            }
        }
    }
}

fn watchdog_stop(ctx: &Ctx, session: &mut Session, reason: &str, source: &str) -> String {
    let hw = ctx.hw();
    let water = ctx.telem.current().can.water_hold();
    let sent = if water {
        ctx.send_water_stop(&hw)
    } else {
        ctx.send_stop(&hw)
    };
    journal_send(ctx, "ev_gun_stop", 0, source, &sent, reason);
    session.phase = Phase::Stopping;
    session.stopping_since = Some(Instant::now());
    session.target_amps = 0;
    reason.to_string()
}

/// Water-leak EV safety gate: called before serial `read_once`, before
/// draining non-urgent commands, during startup `settle_until`, and on every
/// command-loop slice. Returns true when water/wet/startup hold is active (in
/// which case no rail enable, start, current change or normal poll may run).
///
/// Stops an active session or a physically drawing gun with a bounded
/// `send_water_stop` (throttled to at most once per 2 s, plus once on entry to
/// catch a restart-orphaned gun before telemetry shows draw), clears the
/// session immediately so `Waking` can never keep energizing the rail, and
/// publishes the block reason only when it changes (no event/telemetry spam).
fn water_safety_gate(ctx: &Ctx, session: &mut Option<Session>) -> bool {
    let st = ctx.telem.current();
    if !st.can.water_hold() {
        *ctx.water_hold_noted.lock().unwrap() = false;
        return false;
    }
    let hw = ctx.hw();
    let reason = if st.can.water_since != 0 {
        "water in the battery cabinet".to_string()
    } else {
        "water protection hold (wet sensor or cabinet dry status unconfirmed)".to_string()
    };
    let first = {
        let mut noted = ctx.water_hold_noted.lock().unwrap();
        let f = !*noted;
        *noted = true;
        f
    };
    if first {
        ctx.telem.add_event(
            "warn",
            "evgun",
            format!("EV charging blocked/stopped by {reason}"),
        );
    }

    let active = session.as_ref().is_some_and(|s| s.phase.active());
    let drawing = st.ev.charging_w > 200.0 || st.ev.state != 0;
    let due = ctx
        .last_water_stop
        .lock()
        .unwrap()
        .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
    if hw.ev_enabled && due && (first || active || drawing || session.is_some()) {
        *ctx.last_water_stop.lock().unwrap() = Some(Instant::now());
        let sent = ctx.send_water_stop(&hw);
        journal_send(ctx, "ev_gun_stop", 0, "watchdog", &sent, &reason);
    }
    // Abort Waking / active session immediately (never leave `Waking` around
    // to call `ev_enable_sysfs` or start the gun).
    *session = None;
    let view = ctx.view(&hw, None, Some(&reason), 0);
    let needs_pub = {
        let cur = &ctx.telem.current().ev;
        cur.session != view.session
            || cur.blocked_reason != view.blocked_reason
            || cur.desired_current_a != 0
            || cur.target_current_a != view.target_current_a
            || cur.charge_now_left_s != 0
    };
    if needs_pub {
        ctx.publish_control(&view);
    }
    true
}

fn tick(ctx: &Ctx, session: &mut Option<Session>, error_streak: &mut u32) {
    // Water check BEFORE serial `read_once`: an unanswered/slow gun must not
    // delay the stop or keep charging load flowing while water is detected.
    if water_safety_gate(ctx, session) {
        return;
    }
    let hw = ctx.hw();
    let fuse = ctx.fuse();
    let reading = ev::read_once(
        &hw.ev_port,
        hw.ev_baud,
        Duration::from_millis(hw.ev_timeout_ms.max(100)),
    );
    let st = ctx.telem.current();
    let mode = hw.ev_charge_mode.clone();
    let (auto_charge, auto_amps) = auto_target(&fuse, &hw, ctx.tz(), &st);
    // `desired` is what the UI shows as the target the policy wants. In auto
    // modes it is the mode's current; in manual it is the surplus view.
    let desired = if mode == "manual" {
        desired_amps(&fuse, &hw, &st)
    } else if auto_charge {
        auto_amps
    } else {
        0
    };
    let mut blocked: Option<String> = None;
    // Re-adopt a session that is already running but unknown to us — e.g. the
    // driver was restarted while the gun kept charging, or the previous
    // process was stopped. Without this the fuse throttle, watchdog and stop
    // all no-op because `session` is None while the car keeps drawing power.
    if session.is_none() && reading.error.is_none() {
        let charging_w = reading
            .status
            .as_ref()
            .and_then(|g| g.power_w())
            .unwrap_or(0.0);
        let ready = reading.status.as_ref().is_some_and(|g| g.is_ready());
        if ready && charging_w > 200.0 {
            let amps = ((charging_w / watts_per_amp(&hw)).round() as u8)
                .clamp(ev::MIN_CURRENT_A, ev::MAX_CURRENT_A);
            let mut s = Session::new(Phase::Charging, amps, true);
            s.adopted = true;
            *session = Some(s);
            ctx.telem.add_event(
                "info",
                "evgun",
                format!("adopted a running session at {amps} A"),
            );
        }
    }
    if reading.error.is_some() {
        *error_streak += 1;
        // A gun switched off (or silent after water) cannot answer to confirm
        // Stopping: release the session after 30 s so it cannot hold the EV
        // inverter rail forever.
        if let Some(s) = session.as_ref() {
            if s.phase == Phase::Stopping
                && s.stopping_since
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
            {
                *session = None;
            }
        }
    } else {
        *error_streak = 0;
        if let Some(s) = session.as_mut() {
            if s.phase == Phase::Starting {
                s.phase = Phase::Charging;
            }
            if s.phase == Phase::Stopping {
                s.phase = Phase::Idle;
                *session = None;
            }
        }
    }
    if let Some(s) = session.as_mut() {
        if s.phase.active() {
            let now = telemetry::now_unix();
            // Timed "Charge now" session reached its end time.
            if s.deadline.is_some_and(|d| now >= d) {
                blocked = Some(watchdog_stop(ctx, s, "Charge now finished", "policy"));
            // Single-charger-at-a-time: an explicit OCPP "Charge now" pauses a
            // built-in *auto* session (never a manual one).
            } else if !hw.ev_allow_both && !s.manual && st.ocpp_ev.charge_now_left_s > 0 {
                blocked = Some(watchdog_stop(
                    ctx,
                    s,
                    "yielding to external charger Charge now",
                    "policy",
                ));
            // [gridrewards] seam: pause built-in *auto* sessions during active
            // balancing (manual sessions remain under the driver's control).
            } else if st.gridrewards.preempt_ev && !s.manual && s.phase != Phase::Waking {
                blocked = Some(watchdog_stop(
                    ctx,
                    s,
                    "yielding to grid-rewards balancing",
                    "policy",
                ));
            } else if s.phase == Phase::Waking {
                // Never write switches 1 or 0x0FD3=1 during water/wet hold, and
                // abort `Waking` IMMEDIATELY on water gate failure (never just
                // skip `send_start` while continuing to energize the rail).
                if st.can.water_hold() {
                    blocked = Some(watchdog_stop(
                        ctx,
                        s,
                        "water in the battery cabinet",
                        "watchdog",
                    ));
                } else if telemetry::now_unix().saturating_sub(s.started_at) > 60 {
                    s.phase = Phase::Stopping;
                    s.stopping_since = Some(Instant::now());
                    s.target_amps = 0;
                    blocked = Some("gave up waiting for inverters to power the EV gun".to_string());
                } else if let Err(e) = ctx.ev_enable_sysfs(&hw) {
                    blocked = Some(watchdog_stop(ctx, s, &e, "watchdog"));
                } else {
                    // Once the rail was brought up, start the gun when
                    // inverters are healthy and all gates pass (~5 s settle).
                    let settled =
                        telemetry::now_unix().saturating_sub(s.started_at) >= WAKING_SETTLE_SECS;
                    if settled && gate(&fuse, &hw, ctx.tz(), &st, ctx.vendor_app(), false).is_ok() {
                        let start_amps = match amps_ceiling(&fuse, &hw, &st) {
                            Some(head) => s.requested_amps.min(head.max(ev::MIN_CURRENT_A)),
                            None => s.requested_amps,
                        };
                        let sent = ctx.send_start(&hw, start_amps);
                        journal_send(
                            ctx,
                            "ev_gun_start",
                            start_amps as i32,
                            "policy",
                            &sent,
                            "inverters awake",
                        );
                        if sent.is_ok() {
                            s.phase = Phase::Starting;
                            s.target_amps = start_amps;
                            s.started_at = telemetry::now_unix();
                        } else if let Err(e) = sent {
                            blocked = Some(format!("start after wake failed: {e}"));
                        }
                    }
                }
            } else if *error_streak >= WATCHDOG_MISSES {
                blocked = Some(watchdog_stop(ctx, s, "gun stopped answering", "watchdog"));
            } else if let Err(reason) = gate(&fuse, &hw, ctx.tz(), &st, ctx.vendor_app(), false) {
                blocked = Some(watchdog_stop(ctx, s, &reason, "watchdog"));
            } else if s.manual && s.phase == Phase::Charging {
                // Manual sessions hold the current the user asked for, but must
                // always respect the main fuse: each tick set the current to
                // min(requested, fuse headroom). This moves *both* ways — down
                // when the house load rises, back up to the requested current
                // when it drops — and stops only when no room is left. (Auto
                // sessions are handled in auto_step, tracking surplus/headroom.)
                if let Some(head) = amps_ceiling(&fuse, &hw, &st) {
                    if head < min_amps(&hw) {
                        let sent = ctx.send_stop(&hw);
                        journal_send(
                            ctx,
                            "ev_gun_stop",
                            0,
                            "policy",
                            &sent,
                            "fuse headroom exhausted",
                        );
                        s.phase = Phase::Stopping;
                        s.target_amps = 0;
                        blocked = Some("stopped: house load at the main fuse".to_string());
                    } else {
                        let want = s.requested_amps.min(head).max(min_amps(&hw));
                        if want != s.target_amps {
                            let sent = ctx.send_current(&hw, want);
                            journal_send(
                                ctx,
                                "ev_gun_max_current",
                                want as i32,
                                "policy",
                                &sent,
                                if want < s.requested_amps {
                                    "current limit (fuse headroom or max cap)"
                                } else {
                                    "back to requested current"
                                },
                            );
                            if sent.is_ok() {
                                s.target_amps = want;
                            }
                        }
                    }
                }
            }
            // Charge-complete detection: the car owns its SOC/kWh target and
            // does not expose it; when it is reached the car stops accepting
            // current and the gun reports ~0 W even though we asked for more.
            // After a start-ramp grace, a couple of such ticks end the session.
            if blocked.is_none() {
                let drew_w = reading
                    .status
                    .as_ref()
                    .and_then(|g| g.power_w())
                    .unwrap_or(0.0);
                let car_ready = reading.status.as_ref().is_some_and(|g| g.is_ready());
                let elapsed = telemetry::now_unix().saturating_sub(s.started_at);
                // A button-started session that finds no car (gun never ready)
                // is reverted after a shorter grace, so an accidental press does
                // not keep the rail up for long.
                let grace = if s.from_button { 20 } else { START_GRACE_SECS };
                let no_car = drew_w < 200.0 || (s.from_button && !car_ready);
                if s.phase == Phase::Charging && s.target_amps >= ev::MIN_CURRENT_A {
                    if elapsed >= grace && no_car {
                        s.no_draw_streak += 1;
                        if s.no_draw_streak >= COMPLETION_MISSES {
                            let sent = ctx.send_stop(&hw);
                            journal_send(ctx, "ev_gun_stop", 0, "policy", &sent, "car draw ended");
                            s.phase = Phase::Stopping;
                            s.target_amps = 0;
                            blocked = Some(if s.from_button && !car_ready {
                                "no car on the charger; reverting button start".to_string()
                            } else {
                                "session ended: the car stopped drawing (charge complete)"
                                    .to_string()
                            });
                        }
                    } else {
                        s.no_draw_streak = 0;
                    }
                }
            }
        }
    }
    if blocked.is_none() {
        blocked = auto_step(ctx, session, &st, desired, &mode);
    }
    let view = ctx.view(&hw, session.as_ref(), blocked.as_deref(), desired);
    ctx.publish_reading(&view, &reading);
    if let Some(reason) = &blocked {
        if !reason.is_empty() && !reason.starts_with("outside") {
            ctx.telem.add_event("info", "evgun", reason.clone());
        }
    }
}

pub fn start(
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    state_dir: PathBuf,
    bus: Option<Arc<crate::bus::Bus>>,
    rx: Receiver<EvCmd>,
) {
    std::thread::Builder::new()
        .name("evctrl".into())
        .spawn(move || {
            let ctx = Ctx {
                cfg,
                telem,
                state_dir,
                bus,
                idle_amps: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                last_water_stop: Mutex::new(None),
                water_hold_noted: Mutex::new(false),
            };
            let mut session: Option<Session> = None;
            let mut error_streak = 0u32;
            // The EV gun is powered from the inverter rail. Sleep is a *held*
            // signal: the inverters auto-wake ~15-20 s after the last
            // "stay asleep" write, and sleep.rs stops re-asserting it while an
            // EV session is active (see SleepController). Skip polling until
            // that auto-wake window has passed so we don't log timeouts against
            // a still-asleep rail — but keep servicing commands meanwhile.
            let settle_until = if ctx.hw().ev_enabled {
                Instant::now() + Duration::from_secs(20)
            } else {
                Instant::now()
            };
            loop {
                // ---- Water hold active: highest priority on this thread ----
                // Runs regardless of `ev_poll_interval_secs`, command floods or
                // the 20 s startup `settle_until` skip.
                if water_safety_gate(&ctx, &mut session) {
                    // Drain queued commands in bounded batches (32 per 10 ms),
                    // checking water between batches. Non-urgent commands are
                    // refused immediately WITHOUT serial I/O or disk journaling
                    // so even a 10,000-command flood cannot delay water stop or
                    // fill `writes.log`. User `Stop` is always honoured with
                    // the bounded water stop.
                    'drain: for _ in 0..32 {
                        match rx.try_recv() {
                            Ok(cmd) => {
                                if cmd.action == Action::Stop {
                                    let res = handle_command(
                                        &ctx,
                                        &mut session,
                                        cmd.action,
                                        cmd.amps,
                                        &cmd.source,
                                    );
                                    if let Err(e) = &res {
                                        ctx.telem.add_event("warn", "evctrl", e.clone());
                                    }
                                    let _ = cmd.reply.send(res);
                                } else {
                                    let res: Result<String, String> =
                                        Err("refused: water protection hold".into());
                                    let _ = cmd.reply.send(res);
                                }
                            }
                            Err(_) => break 'drain,
                        }
                    }
                    water_safety_gate(&ctx, &mut session);
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }

                let interval = Duration::from_secs(ctx.hw().ev_poll_interval_secs.clamp(1, 30));
                let deadline = Instant::now() + interval;
                let mut water_now = false;
                // Wake at least every 200 ms (and before EVERY command) to
                // check water, so non-urgent command floods cannot starve the
                // water watchdog between scheduled poll intervals.
                while Instant::now() < deadline {
                    if water_safety_gate(&ctx, &mut session) {
                        water_now = true;
                        break;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    let slice = left.min(Duration::from_millis(200));
                    match rx.recv_timeout(slice) {
                        Ok(cmd) => {
                            if water_safety_gate(&ctx, &mut session) {
                                water_now = true;
                                break;
                            }
                            let res = handle_command(
                                &ctx,
                                &mut session,
                                cmd.action,
                                cmd.amps,
                                &cmd.source,
                            );
                            if let Err(e) = &res {
                                ctx.telem.add_event("warn", "evctrl", e.clone());
                            }
                            let _ = cmd.reply.send(res);
                            let view = ctx.view(
                                &ctx.hw(),
                                session.as_ref(),
                                None,
                                desired_amps(&ctx.fuse(), &ctx.hw(), &ctx.telem.current()),
                            );
                            ctx.publish_control(&view);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                if water_now || water_safety_gate(&ctx, &mut session) {
                    continue;
                }
                // Off in the settings: no polling, and the UI drops the car at
                // once. A session still running when it was switched off keeps
                // its watchdog and stop until it ends. The OCPP wallbox's own
                // draw (it may be charging with the gun switched off) is kept.
                if !ctx.hw().ev_enabled && session.is_none() {
                    ctx.telem.update(|st| {
                        st.ev.enabled = false;
                        st.vehicle_w = vehicle_draw_w(0.0, st.ocpp_ev.charging, st.ocpp_ev.power_w);
                    });
                    continue;
                }
                if Instant::now() >= settle_until {
                    tick(&ctx, &mut session, &mut error_streak);
                }
                // Before `settle_until` we skip normal gun polling but the loop
                // still checks water every <=200 ms via `water_safety_gate`.
            }
        })
        .expect("spawn evctrl");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::EvState;

    fn hw() -> crate::config::HardwareConfig {
        crate::config::HardwareConfig::default()
    }

    fn fuse(main_a: u32, limit_percent: u32) -> crate::config::FuseGuardConfig {
        crate::config::FuseGuardConfig {
            enabled: main_a > 0,
            main_fuse_a: main_a,
            limit_percent,
        }
    }

    fn st() -> telemetry::State {
        telemetry::State {
            ev: EvState {
                available: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn window_parses_local_time_ranges() {
        assert!(window_allows("", 0, 0).unwrap());
        assert!(window_allows(" 00:00-23:59 ", 0, 0).unwrap());
        assert!(window_allows("01:00-02:00", 0, 3_600 + 61).unwrap());
        assert!(window_allows("01:00-02:00", 0, 5_000).unwrap());
        assert!(!window_allows("01:00-02:00", 0, 7_200).unwrap());
        assert!(window_allows("22:00-06:00", 0, 23 * 3600 + 30 * 60).unwrap());
        assert!(window_allows("22:00-06:00", 0, 3 * 3600).unwrap());
        assert!(!window_allows("22:00-06:00", 0, 12 * 3600).unwrap());
        assert!(window_allows("bad", 0, 0).is_err());
        assert!(window_allows("25:00-06:00", 0, 0).is_err());
    }

    #[test]
    fn surplus_maps_to_amperes_and_is_capped() {
        let mut h = hw();
        let f = fuse(0, 100);
        let mut s = st();
        s.grid.net_w = -230.0 * 10.0;
        assert_eq!(desired_amps(&f, &h, &s), 10);
        s.grid.net_w = -230.0 * 40.0;
        assert_eq!(desired_amps(&f, &h, &s), 16);
        s.grid.net_w = 100.0;
        assert_eq!(desired_amps(&f, &h, &s), 0);
        h.ev_phases = 3;
        s.grid.net_w = -690.0;
        assert_eq!(desired_amps(&f, &h, &s), 1);
    }

    #[test]
    fn the_max_current_cap_limits_every_ceiling_even_without_a_fuse() {
        let mut h = hw();
        let none = fuse(0, 100);
        let s = st();
        assert_eq!(amps_ceiling(&none, &h, &s), None);
        h.ev_max_current_a = 10;
        assert_eq!(amps_ceiling(&none, &h, &s), Some(10));
        h.ev_max_current_a = 3; // below the minimum current: never below it
        assert_eq!(amps_ceiling(&none, &h, &s), Some(6));
        h.ev_max_current_a = 10;
        let f = fuse(16, 100);
        let mut s = st();
        s.grid.net_w = -4600.0;
        assert_eq!(desired_amps(&f, &h, &s), 10);
    }

    #[test]
    fn fuse_headroom_caps_ev_so_house_plus_ev_stay_under_the_fuse() {
        // 1-phase 230 V, 16 A fuse = 3680 W. max_current default is 16.
        let h = hw();
        let f = fuse(16, 100);
        let mut s = st();
        // House drawing 10 A (2300 W), EV idle: 6 A of headroom.
        s.grid.net_w = 2300.0;
        s.ev.charging_w = 0.0;
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(6));
        // Same house load, EV already drawing 5 A (1150 W): grid would be 10+5=15 A,
        // house-only = 3450-1150=2300 W -> still 6 A headroom.
        s.grid.net_w = 3450.0;
        s.ev.charging_w = 1150.0;
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(6));
        // House alone at the fuse: no headroom, EV must not add current.
        s.grid.net_w = 3680.0;
        s.ev.charging_w = 0.0;
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(0));
        // Auto desired is the min of surplus and fuse headroom.
        s.grid.net_w = -4600.0; // 20 A export surplus, but 16 A fuse
        s.ev.charging_w = 0.0;
        assert_eq!(desired_amps(&f, &h, &s), 16);
        // No fuse configured -> not limited.
        let none = fuse(0, 100);
        assert_eq!(fuse_headroom_amps(&none, &h, &s), None);
    }

    #[test]
    fn headroom_uses_load_not_grid_when_the_battery_discharges() {
        // Night scenario (2026-12-08): no PV, battery discharges ~3.35 kW while
        // the EV draws ~9.4 kW, so grid import (7.26 kW) is LESS than the EV —
        // `grid − ev` goes negative and would look like free headroom. The real
        // house load is load − ev = (0 + 7255 + 3350) − 9447 = 1158 W.
        let mut h = hw();
        h.ev_phases = 3;
        h.ev_voltage_v = 230;
        let f = fuse(16, 88);
        let mut s = st();
        s.meter.available = true;
        s.grid.net_w = 7255.0;
        s.battery.power_w = -3350.0; // discharging
        s.load.derived = true;
        s.load.net_w = 7255.0 + 3350.0; // PV 0 + grid − battery(discharge)
        s.ev.charging_w = 9447.0;
        // 16 A * 88 % = 14.08 A usable -> floor 12 A (NOT 14 from the grid bug).
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(12));
    }

    #[test]
    fn fuse_headroom_on_a_live_three_phase_session() {
        // Live 2026-12-08: 3-phase, 16 A fuse, house ~2919 W, EV drawing 4042 W,
        // grid net 6961 W. With the 2 A default reserve the budget is 14 A:
        // (14*690-2919)/690 = 9.77 -> 9 A.
        let mut h = hw();
        h.ev_phases = 3;
        h.ev_voltage_v = 230;
        let mut s = st();
        s.grid.net_w = 6961.0;
        s.ev.charging_w = 4042.0;
        assert_eq!(fuse_headroom_amps(&fuse(16, 88), &h, &s), Some(9));
        assert_eq!(fuse_headroom_amps(&fuse(16, 94), &h, &s), Some(10));
        assert_eq!(fuse_headroom_amps(&fuse(16, 100), &h, &s), Some(11));
    }

    #[test]
    fn headroom_never_exceeds_the_fuse_even_when_exporting() {
        // 12 A fuse, 3-phase, PV exporting hard while the EV draws 7500 W.
        let mut h = hw();
        h.ev_phases = 3;
        h.ev_voltage_v = 230;
        let f = fuse(12, 92);
        let mut s = st();
        // Net exporting -3.2 A/phase with the EV drawing 11 A: house is
        // net-negative, so the EV may use the whole usable budget.
        s.grid.net_w = -2200.0;
        s.ev.charging_w = 7500.0;
        // usable = 12 * 92 % = 11.04 A; never more than the usable budget.
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(11));
        // Light house load (~1 A) -> floor(11.04 - 0.97) = 10 A.
        s.grid.net_w = 670.0;
        s.ev.charging_w = 0.0;
        assert_eq!(fuse_headroom_amps(&f, &h, &s), Some(10));
    }

    #[test]
    fn vehicle_draw_is_the_two_chargers_together() {
        // Neither charging.
        assert_eq!(vehicle_draw_w(0.0, false, 0.0), 0.0);
        // Gun only.
        assert_eq!(vehicle_draw_w(4200.0, false, 0.0), 4200.0);
        // OCPP wallbox only (the usual single-charger case).
        assert_eq!(vehicle_draw_w(0.0, true, 5500.0), 5500.0);
        // Both at once (allow-both mode): the sum is the car's draw.
        assert_eq!(vehicle_draw_w(4200.0, true, 5500.0), 9700.0);
        // Below the idle threshold a charger counts as nothing.
        assert_eq!(vehicle_draw_w(30.0, false, 0.0), 0.0);
        assert_eq!(vehicle_draw_w(0.0, true, 20.0), 0.0);
    }

    #[test]
    fn gate_refuses_when_house_alone_is_at_the_fuse() {
        let mut h = hw();
        h.ev_require_inverters = false;
        let f = fuse(16, 100);
        let mut s = st();
        s.meter.available = true;
        s.grid.net_w = 2000.0;
        s.ev.charging_w = 0.0;
        assert!(gate(&f, &h, 0, &s, false, false).is_ok());
        s.grid.net_w = 3700.0; // house alone over 3680 W
        assert!(gate(&f, &h, 0, &s, false, false)
            .unwrap_err()
            .contains("fuse"));
    }

    #[test]
    fn gate_blocks_on_water_in_the_cabinet() {
        let mut h = hw();
        h.ev_require_inverters = false;
        let mut s = st();
        assert!(gate(&fuse(0, 100), &h, 0, &s, false, false).is_ok());
        s.can.water_since = crate::telemetry::now_unix();
        let err = gate(&fuse(0, 100), &h, 0, &s, false, false).unwrap_err();
        assert_eq!(err, "water in the battery cabinet");
    }

    #[test]
    fn gate_blocks_on_unhealthy_inverters_and_import() {
        let mut h = hw();
        h.ev_require_inverters = true;
        h.ev_max_grid_import_w = 10_000;
        let f = fuse(0, 100);
        let mut s = st();
        s.inverters = Vec::new();
        let err = gate(&f, &h, 0, &s, false, false).unwrap_err();
        assert_eq!(err, "inverters not healthy");
        s.inverters = (0..3)
            .map(|i| telemetry::InverterState {
                index: i,
                running: true,
                faults: vec![],
                ..Default::default()
            })
            .collect();
        s.meter.available = true;
        assert!(gate(&f, &h, 0, &s, false, false).is_ok());
        s.inverters[1].faults.push("hot".into());
        assert_eq!(
            gate(&f, &h, 0, &s, false, false).unwrap_err(),
            "inverters not healthy"
        );
        s.inverters[1].faults.clear();
        s.grid.net_w = 12_000.0;
        assert!(gate(&f, &h, 0, &s, false, false)
            .unwrap_err()
            .contains("over limit"));
        assert!(gate(&f, &h, 0, &s, true, false)
            .unwrap_err()
            .contains("vendor app"));
    }

    #[test]
    fn grid_limit_without_meter_blocks_auto_and_manual() {
        let mut h = hw();
        h.ev_max_grid_import_w = 5_000;
        let f = fuse(0, 100);
        let s = st();
        assert!(gate(&f, &h, 0, &s, false, false).is_err());
        assert!(gate(&f, &h, 0, &s, false, true).is_err());
    }

    /// A Ctx with a temp-dir config/state; `mcu_sysfs` points into the temp
    /// dir so an enabled start can "bring the rail up" without hardware.
    fn cmd_ctx(tag: &str, ev_enabled: bool) -> (PathBuf, Ctx) {
        let dir = std::env::temp_dir().join(format!("emaldo-evctl-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mcu = dir.join("mcu");
        std::fs::create_dir_all(&mcu).unwrap();
        let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
        let mut c = cfg.get();
        c.hardware.ev_enabled = ev_enabled;
        c.hardware.mcu_sysfs = mcu.display().to_string();
        // The command-path tests use no grid meter; disable the fuse cap so
        // they exercise start/stop/session bookkeeping, not the fuse guard.
        c.policy.fuse_guard.main_fuse_a = 0;
        cfg.set_runtime(c);
        let ctx = Ctx {
            cfg,
            telem: TelemStore::new(),
            state_dir: dir.clone(),
            bus: None,
            idle_amps: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            last_water_stop: Mutex::new(None),
            water_hold_noted: Mutex::new(false),
        };
        (dir, ctx)
    }

    #[test]
    fn idle_set_current_zero_stores_default_without_starting_and_1_to_5_fail() {
        let (dir, ctx) = cmd_ctx("idle-current-zero", true);
        ctx.telem.update(|st| st.ev.max_current_a = 12);
        let mut session = None;
        let msg = handle_command(&ctx, &mut session, Action::SetCurrent, 0, "test").unwrap();
        assert!(msg.contains("not started"), "{msg}");
        assert!(session.is_none());
        assert_eq!(ctx.idle_amps.load(std::sync::atomic::Ordering::SeqCst), 12);

        for amps in 1..=5 {
            let err =
                handle_command(&ctx, &mut session, Action::SetCurrent, amps, "test").unwrap_err();
            assert!(err.contains("outside 6..16 A"), "{err}");
            assert!(session.is_none());
            assert_eq!(ctx.idle_amps.load(std::sync::atomic::Ordering::SeqCst), 12);
        }

        // Unknown max_current_a falls back to the gun maximum (16 A).
        ctx.telem.update(|st| st.ev.max_current_a = 0);
        handle_command(&ctx, &mut session, Action::SetCurrent, 0, "test").unwrap();
        assert_eq!(ctx.idle_amps.load(std::sync::atomic::Ordering::SeqCst), 16);
        assert!(session.is_none());
        // The gun rail was never switched on: no start happened.
        let mcu = ctx.cfg.get().hardware.mcu_sysfs;
        assert!(!std::path::Path::new(&mcu).join("inverter_0").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_ev_refuses_every_command_without_touching_the_gun() {
        // The EV thread runs from boot; while ev_enabled is off every
        // command is refused before anything reaches the gun.
        let (dir, ctx) = cmd_ctx("off", false);
        let mut session = None;
        for action in [Action::Start, Action::Stop, Action::SetCurrent] {
            let res = handle_command(&ctx, &mut session, action, 10, "test");
            assert_eq!(
                res.unwrap_err(),
                "ev disabled (hardware.ev_enabled is false)"
            );
            assert!(session.is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enabling_ev_lets_the_same_start_proceed_live() {
        // The flag flip (settings UI) takes effect without a restart: the
        // command the inert state refused now registers a session and
        // brings the rail up.
        let (dir, ctx) = cmd_ctx("on", true);
        // Three healthy inverters, as the profile's inverter_ports expect.
        ctx.telem.update(|st| {
            st.inverters = (0..3)
                .map(|i| crate::telemetry::InverterState {
                    index: i,
                    running: true,
                    faults: vec![],
                    ..Default::default()
                })
                .collect();
        });
        let mut session = None;
        let res = handle_command(&ctx, &mut session, Action::Start, 10, "test");
        assert_eq!(res.unwrap(), "waking inverters, then charging");
        let s = session.as_ref().expect("session registered");
        assert!(
            s.phase.active(),
            "waking counts as active (keeps the rail up)"
        );
        let sysfs = ctx.cfg.get().hardware.mcu_sysfs;
        for n in [
            "inverter_0",
            "inverter_1",
            "inverter_2",
            "ev_green",
            "ev_red",
        ] {
            let v = std::fs::read_to_string(std::path::Path::new(&sysfs).join(n))
                .unwrap_or_else(|e| panic!("sysfs {n}: {e}"));
            assert_eq!(v, "1", "rail node {n}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn charge_now_sets_a_deadline_and_respects_other_charger() {
        let (dir, ctx) = cmd_ctx("charge-now", true);
        ctx.telem.update(|st| {
            st.inverters = (0..3)
                .map(|i| crate::telemetry::InverterState {
                    index: i,
                    running: true,
                    faults: vec![],
                    ..Default::default()
                })
                .collect();
        });
        // While OCPP is charging and simultaneous charging is off, refuse.
        ctx.telem.update(|st| st.ocpp_ev.charging = true);
        let mut session = None;
        let err = handle_command(&ctx, &mut session, Action::ChargeNow, 10, "test").unwrap_err();
        assert!(err.contains("external OCPP charger is charging"), "{err}");
        assert!(session.is_none());

        // Allow both: Charge now registers a manual session with a deadline.
        ctx.telem.update(|st| {
            st.ocpp_ev.charging = false;
            let mut c = ctx.cfg.get();
            c.hardware.ev_allow_both = true;
            ctx.cfg.set_runtime(c);
        });
        let before = telemetry::now_unix();
        handle_command(&ctx, &mut session, Action::ChargeNow, 10, "test").unwrap();
        let s = session.as_ref().expect("session");
        let deadline = s.deadline.expect("Charge now sets a deadline");
        assert!((before + 4 * 3600..=before + 4 * 3600 + 2).contains(&deadline));
        let v = ctx.view(&ctx.hw(), Some(s), None, 10);
        assert!(v.manual);
        assert!(v.charge_now_left_s > 4 * 3600 - 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn min_amps_defaults_to_six_and_clamps_to_hardware_range() {
        let mut h = hw();
        assert_eq!(min_amps(&h), 6);
        h.ev_min_current_a = 10;
        assert_eq!(min_amps(&h), 10);
        h.ev_min_current_a = 2;
        assert_eq!(min_amps(&h), 6);
        h.ev_min_current_a = 32;
        assert_eq!(min_amps(&h), 16);
    }

    /// Fake gun on PTY: keeps one slave fd open so `EvGun::open` per transaction
    /// never sees PTY hangup, answers write frames with valid replies, and
    /// counts stop vs non-stop traffic (plus forbidden non-stop during water).
    struct FakeGunServer {
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        non_stop_reqs: Arc<std::sync::atomic::AtomicUsize>,
        forbidden_in_water: Arc<std::sync::atomic::AtomicUsize>,
        water_window: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for FakeGunServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn spawn_fake_gun() -> (FakeGunServer, String) {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::Ordering::SeqCst;
        let (mut master, path) = crate::ptytest::open_pty();
        let keepalive = crate::serial::SerialPort::open(&path, 9600).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let non_stop_reqs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forbidden_in_water = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let water_window = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s_s, s_n, s_f, s_w, s_t) = (
            stops.clone(),
            non_stop_reqs.clone(),
            forbidden_in_water.clone(),
            water_window.clone(),
            stop.clone(),
        );
        let handle = std::thread::spawn(move || {
            let _keepalive = keepalive;
            while !s_t.load(SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
                if rc <= 0 || pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let mut h = [0u8; 6];
                if master.read_exact(&mut h).is_err() {
                    break;
                }
                let mut req = h.to_vec();
                // Read-input (0x04) requests are 6 bytes total; write / other requests 8 bytes.
                if h[1] != 0x04 {
                    let mut crc = [0u8; 2];
                    if master.read_exact(&mut crc).is_err() {
                        break;
                    }
                    req.extend_from_slice(&crc);
                }
                let stop_req = crate::ev::stop_charging();
                let is_stop = req.len() >= 6 && req[..6] == stop_req[..6];
                if is_stop {
                    s_s.fetch_add(1, SeqCst);
                } else {
                    s_n.fetch_add(1, SeqCst);
                    if s_w.load(SeqCst) {
                        s_f.fetch_add(1, SeqCst);
                    }
                }
                let is_write = req[1] == 0x10 || (req[1] == 0x03 && req.get(4) == Some(&1));
                let mut body = if is_write {
                    req[..6].to_vec()
                } else {
                    vec![req[0], req[1] | 0x80, 0x02]
                };
                body.extend_from_slice(&crate::ev::crc_hi_first(&body));
                if master.write_all(&body).is_err() {
                    break;
                }
            }
        });
        (
            FakeGunServer {
                stop,
                handle: Some(handle),
                stops,
                non_stop_reqs,
                forbidden_in_water,
                water_window,
            },
            path,
        )
    }

    fn water_cmd_ctx(tag: &str, ev_port: &str, mcu_dir: &std::path::Path) -> (PathBuf, Ctx) {
        let dir =
            std::env::temp_dir().join(format!("emaldo-ev-water-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
        let mut c = cfg.get();
        c.hardware.ev_enabled = true;
        c.hardware.ev_port = ev_port.to_string();
        c.hardware.ev_baud = 9600;
        c.hardware.ev_timeout_ms = 3000; // deliberately slow user serial timeout
        c.hardware.ev_poll_interval_secs = 30;
        c.hardware.mcu_sysfs = mcu_dir.to_string_lossy().into_owned();
        c.hardware.ev_require_inverters = false;
        c.policy.fuse_guard.main_fuse_a = 0;
        c.control.writes_enabled = true;
        cfg.set_runtime(c);
        let ctx = Ctx {
            cfg,
            telem: TelemStore::new(),
            state_dir: dir.clone(),
            bus: None,
            idle_amps: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            last_water_stop: Mutex::new(None),
            water_hold_noted: Mutex::new(false),
        };
        (dir, ctx)
    }

    #[test]
    fn ev_poll_interval_and_water_hold_gate_bounds() {
        let mut h = crate::config::HardwareConfig {
            ev_poll_interval_secs: 999,
            ..Default::default()
        };
        h.resolve();
        assert_eq!(h.ev_poll_interval_secs, 30, "poll interval bounded above");
        h.ev_poll_interval_secs = 0;
        h.resolve();
        assert_eq!(h.ev_poll_interval_secs, 1, "poll interval bounded below");

        // `gate` blocks on all three water-hold layers, not only confirmed alarm.
        let mut hw = hw();
        hw.ev_require_inverters = false;
        let f = fuse(0, 100);
        for kind in 0..3 {
            let mut s = st();
            match kind {
                0 => s.can.water_since = telemetry::now_unix(),
                1 => s.can.water_wet_hold = true,
                _ => s.can.water_startup_hold = true,
            }
            assert!(s.can.water_hold());
            assert!(
                gate(&f, &hw, 0, &s, false, false).is_err(),
                "gate blocks kind {kind}"
            );
        }
    }

    #[test]
    fn waking_aborts_immediately_on_water_without_writing_switches_or_ac() {
        for kind in 0..3 {
            let dir_base = std::env::temp_dir().join(format!(
                "emaldo-ev-wake-sys-{}-{kind}-{}",
                std::process::id(),
                telemetry::now_unix()
            ));
            let _ = std::fs::create_dir_all(&dir_base);
            let mcu = dir_base.join("mcu");
            std::fs::create_dir_all(&mcu).unwrap();
            for n in ["inverter_0", "inverter_1", "inverter_2"] {
                std::fs::write(mcu.join(n), b"0").unwrap();
            }
            // Nonexistent EV port with 3000 ms timeout: if `tick` called `read_once`
            // before water it would waste open/timeouts; it must skip it and return fast.
            let missing_port = dir_base.join("no-ev-port").to_string_lossy().into_owned();
            let (_dir, ctx) = water_cmd_ctx(&format!("wake-{kind}"), &missing_port, &mcu);
            let mut session = Some(Session::new(Phase::Waking, 10, true));
            ctx.telem.update_can(|c| match kind {
                0 => c.water_since = telemetry::now_unix(),
                1 => c.water_wet_hold = true,
                _ => c.water_startup_hold = true,
            });
            let t0 = std::time::Instant::now();
            let mut err_streak = 0;
            tick(&ctx, &mut session, &mut err_streak);
            assert!(
                t0.elapsed() < Duration::from_secs(1),
                "water check ran before serial read"
            );
            assert!(
                session.is_none(),
                "Waking session aborted immediately, kind {kind}"
            );
            let ev = ctx.telem.current().ev;
            assert_eq!(
                ev.desired_current_a, 0,
                "EV desired current zeroed so sleep rail hold not kept"
            );
            assert!(
                ev.blocked_reason.contains("water"),
                "blocked_reason: {}",
                ev.blocked_reason
            );
            for n in ["inverter_0", "inverter_1", "inverter_2"] {
                assert_eq!(
                    std::fs::read_to_string(mcu.join(n)).unwrap(),
                    "0",
                    "{n} never written 1"
                );
            }
            assert!(ctx.ev_enable_sysfs(&ctx.hw()).is_err());
            let _ = std::fs::remove_dir_all(&dir_base);
            let _ = std::fs::remove_dir_all(&_dir);
        }
    }

    #[test]
    fn active_session_commands_gated_on_water_and_prehold_with_fake_gun() {
        use std::sync::atomic::Ordering::SeqCst;
        let (gun_srv, gun_path) = spawn_fake_gun();
        let mcu_dir =
            std::env::temp_dir().join(format!("emaldo-ev-cmd-mcu-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&mcu_dir);
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu_dir.join(n), b"0").unwrap();
        }
        let (_dir, ctx) = water_cmd_ctx("cmd-gate", &gun_path, &mcu_dir);
        let mut session = Some(Session::new(Phase::Charging, 10, true));
        session.as_mut().unwrap().target_amps = 10;

        for kind in 0..3 {
            ctx.telem.update_can(|c| {
                c.water_since = 0;
                c.water_wet_hold = false;
                c.water_startup_hold = false;
            });
            ctx.telem.update_can(|c| match kind {
                0 => c.water_since = telemetry::now_unix(),
                1 => c.water_wet_hold = true,
                _ => c.water_startup_hold = true,
            });
            let ns0 = gun_srv.non_stop_reqs.load(SeqCst);
            for action in [Action::Start, Action::SetCurrent, Action::ChargeNow] {
                let err = handle_command(&ctx, &mut session, action, 14, "test").unwrap_err();
                assert!(
                    err.contains("water"),
                    "kind {kind} action {action:?}: {err}"
                );
            }
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(
                gun_srv.non_stop_reqs.load(SeqCst),
                ns0,
                "zero start/current serial frames reached gun during water hold kind {kind}"
            );
        }

        // User Stop is still accepted during water and reaches gun as a stop frame.
        let stops0 = gun_srv.stops.load(SeqCst);
        ctx.telem.update(|s| {
            s.ev.charging_w = 2500.0; // gun physically drawing
            s.ev.state = 2;
        });
        let res = handle_command(&ctx, &mut session, Action::Stop, 0, "test").unwrap();
        assert_eq!(res, "stop sent");
        assert!(
            gun_srv.stops.load(SeqCst) > stops0,
            "stop frame reached gun"
        );
        assert_eq!(gun_srv.forbidden_in_water.load(SeqCst), 0);

        drop(gun_srv);
        let _ = std::fs::remove_dir_all(&mcu_dir);
        let _ = std::fs::remove_dir_all(&_dir);
    }

    #[test]
    fn water_stop_survives_command_flood_startup_settle_and_long_poll_interval() {
        use std::sync::atomic::Ordering::SeqCst;
        let (gun_srv, gun_path) = spawn_fake_gun();
        let dir = std::env::temp_dir().join(format!("emaldo-ev-flood-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mcu = dir.join("mcu");
        std::fs::create_dir_all(&mcu).unwrap();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), b"1").unwrap();
        }
        let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
        {
            let mut c = cfg.get();
            c.hardware.ev_enabled = true;
            c.hardware.ev_port = gun_path.clone();
            c.hardware.ev_baud = 9600;
            c.hardware.ev_timeout_ms = 2000;
            c.hardware.ev_poll_interval_secs = 30; // 30 s configured poll interval
            c.hardware.mcu_sysfs = mcu.to_string_lossy().into_owned();
            c.control.writes_enabled = true;
            cfg.set_runtime(c);
        }
        let telem = TelemStore::new();
        telem.update(|s| {
            s.ev.available = true;
            s.ev.charging_w = 2500.0;
            s.ev.state = 2;
        });
        let (tx, rx) = std::sync::mpsc::channel::<EvCmd>();
        start(cfg, telem.clone(), dir.clone(), None, rx);

        // Flood non-urgent SetCurrent/Start commands from a producer thread.
        let flood_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flood_stop2 = flood_stop.clone();
        let tx_flood = tx.clone();
        let producer = std::thread::spawn(move || {
            while !flood_stop2.load(SeqCst) {
                for action in [Action::SetCurrent, Action::Start] {
                    let (rtx, rrx) = std::sync::mpsc::channel();
                    if tx_flood
                        .send(EvCmd {
                            action,
                            amps: 15,
                            source: "flood".into(),
                            reply: rtx,
                        })
                        .is_err()
                    {
                        return;
                    }
                    // Bounded in-flight wait so the producer also exercises replies.
                    let _ = rrx.recv_timeout(Duration::from_millis(50));
                }
            }
        });

        std::thread::sleep(Duration::from_millis(150));
        // Trigger water immediately — EV thread is still inside its 20 s `settle_until`
        // window and configured with 30 s poll interval and 2 s serial timeout.
        let water_at = std::time::Instant::now();
        gun_srv.water_window.store(true, SeqCst);
        telem.update_can(|c| c.water_since = telemetry::now_unix());

        assert!(
            wait_until_ev(Duration::from_secs(5), || gun_srv.stops.load(SeqCst) > 0),
            "EV water stop sent promptly despite flood, settle_until and long timeouts"
        );
        let elapsed = water_at.elapsed();
        assert!(
            elapsed < Duration::from_secs(4),
            "water EV stop took {elapsed:?} — must be well under the 10 s switch-off delay"
        );

        // While water holds: direct command requests are refused and never hit gun non-stop.
        let forb0 = gun_srv.forbidden_in_water.load(SeqCst);
        for action in [Action::Start, Action::SetCurrent, Action::ChargeNow] {
            for _ in 0..20 {
                let (rtx, rrx) = std::sync::mpsc::channel();
                tx.send(EvCmd {
                    action,
                    amps: 14,
                    source: "test".into(),
                    reply: rtx,
                })
                .unwrap();
                let res = rrx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("prompt reply during water flood");
                assert!(
                    res.is_err(),
                    "non-Stop command refused during water: {res:?}"
                );
            }
        }
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            gun_srv.forbidden_in_water.load(SeqCst),
            forb0,
            "zero non-stop gun frames sent while water hold active"
        );
        // User Stop commands also answered during flood.
        {
            let (rtx, rrx) = std::sync::mpsc::channel();
            tx.send(EvCmd {
                action: Action::Stop,
                amps: 0,
                source: "user".into(),
                reply: rtx,
            })
            .unwrap();
            assert!(rrx.recv_timeout(Duration::from_secs(2)).is_ok());
        }

        // Cleanup: stop flood producer, clear water so normal loop exits on disconnect, drop tx.
        flood_stop.store(true, SeqCst);
        let _ = producer.join();
        telem.update_can(|c| {
            c.water_since = 0;
            c.water_wet_hold = false;
        });
        drop(tx);
        std::thread::sleep(Duration::from_millis(150));
        drop(gun_srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_until_ev(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
        let end = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    #[test]
    fn ev_enable_sysfs_never_sends_0fd3_during_water_or_on_bst_with_live_bus() {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::Ordering::SeqCst;

        let (mut master, slave_path) = crate::ptytest::open_pty();
        let bus = crate::bus::Bus::new();
        bus.attach(crate::serial::SerialPort::open(&slave_path, 9600).unwrap());
        assert!(bus.is_connected());

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ac_writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stop_t, ac_t) = (stop.clone(), ac_writes.clone());
        let srv = std::thread::spawn(move || {
            while !stop_t.load(SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
                if rc <= 0 || pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let mut h = [0u8; 6];
                if master.read_exact(&mut h).is_err() {
                    break;
                }
                let mut req = h.to_vec();
                if h[1] == 0x10 {
                    let mut rest = [0u8; 5]; // bc(1) + 2 data bytes(2) + crc(2) for count=1
                    if master.read_exact(&mut rest).is_err() {
                        break;
                    }
                    req.extend_from_slice(&rest);
                    let addr = u16::from_be_bytes([req[2], req[3]]);
                    if addr == 0x0FD3 {
                        ac_t.fetch_add(1, SeqCst);
                    }
                    let mut body = req[..6].to_vec();
                    body.extend(crate::modbus::crc16(&body));
                    if master.write_all(&body).is_err() {
                        break;
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("emaldo-ev-ac-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mcu = dir.join("mcu");
        std::fs::create_dir_all(&mcu).unwrap();
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), b"0").unwrap();
        }
        let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
        let ctx = Ctx {
            cfg: cfg.clone(),
            telem: TelemStore::new(),
            state_dir: dir.clone(),
            bus: Some(bus.clone()),
            idle_amps: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            last_water_stop: Mutex::new(None),
            water_hold_noted: Mutex::new(false),
        };
        let mut hw = cfg.get().hardware;
        hw.mcu_sysfs = mcu.to_string_lossy().into_owned();
        hw.inverter_family = "hisolar".into();
        hw.inverter_slave_id = 1;
        {
            let mut c = cfg.get();
            c.control.writes_enabled = true;
            c.control.inverter_timeout_ms = 400;
            c.hardware = hw.clone();
            cfg.set_runtime(c);
        }

        // Dry, writes enabled, HiSolar: normal vendor sequence sends 0x0FD3=1 and switches on.
        assert!(ctx.ev_enable_sysfs(&hw).is_ok());
        assert_eq!(
            ac_writes.load(SeqCst),
            1,
            "dry HiSolar enable sent one 0x0FD3=1"
        );
        assert_eq!(
            std::fs::read_to_string(mcu.join("inverter_0")).unwrap(),
            "1"
        );

        // Pre-alarm wet hold: refuses and sends NO 0x0FD3, leaves switches at 0.
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            std::fs::write(mcu.join(n), b"0").unwrap();
        }
        let ac0 = ac_writes.load(SeqCst);
        ctx.telem.update_can(|c| c.water_wet_hold = true);
        assert!(ctx.ev_enable_sysfs(&hw).is_err());
        assert_eq!(
            ac_writes.load(SeqCst),
            ac0,
            "wet hold sent zero 0x0FD3 writes"
        );
        assert_eq!(
            std::fs::read_to_string(mcu.join("inverter_0")).unwrap(),
            "0"
        );

        // Confirmed alarm: same.
        ctx.telem.update_can(|c| {
            c.water_wet_hold = false;
            c.water_since = telemetry::now_unix();
        });
        assert!(ctx.ev_enable_sysfs(&hw).is_err());
        assert_eq!(ac_writes.load(SeqCst), ac0);
        assert_eq!(
            std::fs::read_to_string(mcu.join("inverter_0")).unwrap(),
            "0"
        );

        // BST family even when DRY: never sends 0x0FD3 on bus.
        ctx.telem.update_can(|c| c.water_since = 0);
        hw.inverter_family = "bst".into();
        ctx.telem.update_no_ts(|s| s.inverter_family = "bst".into());
        assert!(ctx.ev_enable_sysfs(&hw).is_ok());
        assert_eq!(
            ac_writes.load(SeqCst),
            ac0,
            "BST never receives 0x0FD3=1 from EV enable"
        );

        bus.detach();
        stop.store(true, SeqCst);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
