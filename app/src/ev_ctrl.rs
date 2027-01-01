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
        let _lock = ev::PortLock::acquire(&self.state_dir, Duration::from_secs(10))?;
        let mut gun = EvGun::open(
            &hw.ev_port,
            hw.ev_baud,
            Duration::from_millis(hw.ev_timeout_ms.max(100)),
        )?;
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

    fn send_current(&self, hw: &crate::config::HardwareConfig, amps: u8) -> Result<(), String> {
        self.with_gun(hw, |gun| gun.set_max_current(amps).map(|_| ()))
    }

    /// Bring the EV gun up the way the vendor app does — purely through the
    /// MCU sysfs, no serial/MCU frames: switch the three inverters on, then the
    /// EV LEDs on. The gun controller is powered from the inverter rail and
    /// needs a few seconds after that before it answers on its serial port, so
    /// the caller must wait ~5 s afterwards before talking to it.
    fn ev_enable_sysfs(&self, hw: &crate::config::HardwareConfig) {
        if !self.cfg.get().control.writes_enabled {
            return;
        }
        let base = std::path::Path::new(&hw.mcu_sysfs);
        for n in ["inverter_0", "inverter_1", "inverter_2"] {
            let _ = std::fs::write(base.join(n), b"1");
        }
        // EV LEDs (light mode): both on, as the vendor's `echo 1` does.
        for n in ["ev_green", "ev_red"] {
            let _ = std::fs::write(base.join(n), b"1");
        }
        // Power the EV-gun board: enable the inverter AC output with Modbus
        // FC16 0x0FD3 = 1 (ToggleAlternatingCurrent) on every inverter (Joel's
        // fork `enable_ac_output_all`). Without this the gun board has no AC
        // and never answers serial, even with the inverters "on" in sysfs.
        if let Some(bus) = &self.bus {
            if bus.is_connected() {
                let timeout = std::time::Duration::from_millis(
                    self.cfg.get().control.inverter_timeout_ms.max(400),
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
                let sent = ctx.send_stop(&hw);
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
            ctx.ev_enable_sysfs(&hw);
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
    let sent = ctx.send_stop(&hw);
    journal_send(ctx, "ev_gun_stop", 0, source, &sent, reason);
    session.phase = Phase::Stopping;
    session.target_amps = 0;
    reason.to_string()
}

fn tick(ctx: &Ctx, session: &mut Option<Session>, error_streak: &mut u32) {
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
                // Bring the rail + EV LEDs up the vendor way (sysfs) and keep
                // re-asserting it (sleep may still be dropping it until the
                // EV-busy signal is seen). Once the inverters are healthy,
                // start the gun. Give up after a minute.
                ctx.ev_enable_sysfs(&hw);
                let settled =
                    telemetry::now_unix().saturating_sub(s.started_at) >= WAKING_SETTLE_SECS;
                if telemetry::now_unix().saturating_sub(s.started_at) > 60 {
                    s.phase = Phase::Stopping;
                    s.target_amps = 0;
                    blocked = Some("gave up waiting for inverters to power the EV gun".to_string());
                } else if settled
                    && gate(&fuse, &hw, ctx.tz(), &st, ctx.vendor_app(), false).is_ok()
                {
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
                let interval = Duration::from_secs(ctx.hw().ev_poll_interval_secs.max(1));
                let deadline = Instant::now() + interval;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(left) {
                        Ok(cmd) => {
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
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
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
}
