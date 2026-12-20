// SPDX-License-Identifier: GPL-3.0-only
//
// Runs the car charger: starts the OCPP central system, then every few seconds
// reads the meters and the charge point, asks `ev_control` what to do and sends
// the OCPP commands. The web UI reads the latest status from here.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::config::{FuseGuardConfig, OcppChargerConfig, PolicyConfig, Store as ConfigStore};
use crate::ev_control::{
    self, Action, Decision, EvController, EvSettings, Inputs, OcppChargeMode, Reason,
    BATTERY_IDLE_W, CAR_IDLE_W, RESTART_DWELL_S,
};
use crate::ev_schedule::{self, Level, Schedule};
use crate::fuse;
use crate::ocpp::{self, ChargePoint};
use crate::ocpp_server::{self, logt, Link, ServerConfig, SharedLink};
use crate::policy::{local_hour, local_hour_min};
use crate::telemetry::{now_unix, State, Store as TelemStore};

/// Length of one settlement slot, s: the price slots are quarter-hours.
const SLOT_SECS: u64 = 900;
/// The price levels look this far ahead, s.
const PRICE_HORIZON_SECS: u64 = 24 * 60 * 60;
/// How often the decision is made.
const TICK: Duration = Duration::from_secs(5);
/// Nominal phase voltage used to turn the fuse rating into power, V.
const NOMINAL_VOLTS: f64 = 230.0;
/// The main fuses are per phase; the car's room is the sum over three phases.
const FUSE_PHASES: f64 = 3.0;
/// After a start command, wait this long before sending another while the car
/// has not begun a transaction. A charge point that refuses is not flooded.
const START_RETRY: Duration = Duration::from_secs(60);
/// Same courtesy for stops: a charge point that acknowledges but does not
/// end the transaction is not stopped again each tick (once a minute).
const STOP_RETRY: Duration = Duration::from_secs(60);
/// Authorization tag used for remote starts. The central system accepts any tag,
/// so this only labels the session.
const ID_TAG: &str = "lce-local";
/// Connector of the single charge point.
const CONNECTOR: u32 = 1;
/// Profile id of the charge limit this system installs.
const PROFILE_ID: i32 = 1;
/// The car must stay suspended with almost no draw this long before the charge
/// counts as finished. A moment's pause, such as the charge point changing its
/// limit, is not the end of a charge.
const FINISHED_AFTER: Duration = Duration::from_secs(60);
/// The decision is logged at least this often, s, even when nothing changed.
const LOG_EVERY_S: u64 = 60;
/// A stalled session is restarted this many times in a row; after that once an hour.
const STALL_TRIES: u32 = 3;
const STALL_RETRY_EVERY: Duration = Duration::from_secs(3600);
/// A fuse overload is described in the log at most this often, s.
const OVERLOAD_LOG_EVERY_S: u64 = 10;
/// A phase carries the car when the charge point reports at least this much current on it, A.
const CAR_PHASE_MIN_A: f64 = 1.0;
/// Grace period for a 0 A pause to take effect before checking whether the
/// charge point kept offering or delivering current anyway.
const PAUSE_VERIFY_S: u64 = 10;

/// Latest decision and charge-point readings, for the web UI.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct EvStatus {
    pub reason: String,
    pub action: String,
    /// Current last sent to the charge point, A (0 when none).
    pub sent_current_a: u32,
    pub updated_at: u64,
    pub connected: bool,
    pub charging: bool,
    pub connector_status: String,
    pub offered_current_a: u32,
    pub min_current_a: u32,
    pub max_current_a: u32,
    pub power_w: f64,
    pub energy_kwh: f64,
    pub window_active: bool,
    pub schedule_allowed: bool,
    pub price_level: String,
    pub price_eur_kwh: Option<f64>,
    pub charge_now_left_s: u64,
}

/// Shared between the control thread, the OCPP server and the web UI.
pub struct EvHub {
    pub link: SharedLink,
    /// The port the listener is on; 0 when it could not be bound.
    pub listen_port: u16,
    status: Mutex<EvStatus>,
    /// Operator-requested Start in `manual` mode (per-phase amps).
    manual_start: Mutex<Option<u32>>,
}

impl EvHub {
    /// Start the charge point listener and the control thread. A port that
    /// cannot be bound is reported as an event; the rest of the driver goes on.
    pub fn start(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<EvHub> {
        let ev = cfg.get().policy.ocpp_charger;
        let server = ServerConfig {
            port: ev.ocpp_port,
            password: (!ev.ocpp_password.is_empty()).then(|| ev.ocpp_password.clone()),
        };
        // The transaction state is kept beside the config, so a driver restart
        // neither forgets an open transaction nor repeats a transaction id.
        let link: SharedLink = Arc::new(Mutex::new(Link::with_state_dir(cfg.dir())));
        // Not listening while the charger is off: an open port on the LAN would
        // accept a charge point with nothing to say about it. Turning it on takes
        // a driver restart, which the web UI reports.
        let listen_port = if !ev.enabled {
            0
        } else {
            let log_telem = Arc::clone(&telem);
            let events: ocpp_server::Events = Arc::new(move |level: &str, message: &str| {
                log_telem.add_event(level, "ocpp", message)
            });
            match ocpp_server::spawn(server, Arc::clone(&link), events) {
                Ok(port) => {
                    telem.add_event(
                        "info",
                        "ocpp",
                        format!("charge point listener on port {port}"),
                    );
                    port
                }
                Err(e) => {
                    telem.add_event(
                        "error",
                        "ocpp",
                        format!("charge point port {} unavailable: {e}", ev.ocpp_port),
                    );
                    0
                }
            }
        };
        let hub = Arc::new(EvHub {
            link,
            listen_port,
            status: Mutex::new(EvStatus::default()),
            manual_start: Mutex::new(None),
        });
        let worker = Arc::clone(&hub);
        let loop_telem = Arc::clone(&telem);
        let spawned = thread::Builder::new()
            .name("ev-control".into())
            .spawn(move || {
                let mut memory = Memory::default();
                loop {
                    worker.tick(&cfg, &loop_telem, &mut memory);
                    thread::sleep(TICK);
                }
            });
        if let Err(e) = spawned {
            telem.add_event("error", "ocpp", format!("control thread not started: {e}"));
        }
        hub
    }

    pub fn status(&self) -> EvStatus {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_status(&self, status: EvStatus) {
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = status;
    }

    /// Operator pressed Start in `manual` mode.
    pub fn start_manual(&self, amps: u32) {
        *self.manual_start.lock().unwrap_or_else(|p| p.into_inner()) = Some(amps);
    }

    /// Operator pressed Stop/Pause, or the charger left `manual` mode.
    pub fn clear_manual(&self) {
        *self.manual_start.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub fn manual_start_a(&self) -> Option<u32> {
        *self.manual_start.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn link(&self) -> MutexGuard<'_, Link> {
        ocpp_server::lock(&self.link)
    }

    fn tick(&self, cfg: &ConfigStore, telem: &TelemStore, memory: &mut Memory) {
        let config = cfg.get();
        let now = now_unix();
        let st = telem.current();
        let ev = &config.policy.ocpp_charger;
        let settings = settings_from(ev);
        let clock = Clock::read(&config.policy, &st, now);
        let charge_now_left_s = cfg
            .charge_now()
            .active_until(now, u64::from(ev.charge_now_hours) * 3600)
            .map_or(0, |until| until - now);
        let manual_start_a = if settings.mode == OcppChargeMode::Manual && !ev.paused {
            *self.manual_start.lock().unwrap_or_else(|p| p.into_inner())
        } else {
            self.clear_manual();
            None
        };
        let hw = &config.hardware;
        let other_charger_active = hw.ev_enabled
            && !hw.ev_allow_both
            && (matches!(st.ev.session.as_str(), "waking" | "starting" | "charging")
                || st.ev.charging_w > 50.0);
        let (decision, readings, overload, ignored_pause) = {
            let mut link = self.link();
            track_finished(memory, now, &mut link);
            track_stalled(memory, now, &link);
            track_stop(memory, now, link.point().transaction_id);
            // A charge point may answer "Accepted" to a 0 A TxDefaultProfile
            // and still keep offering/delivering the old limit (Zaptec). Once
            // the pause has had time to act, treat it as a refusal so the
            // controller ends the session instead of holding at 0 A on paper
            // while the car keeps loading an overloaded phase.
            let ignored_pause = memory.sent_current_a == Some(0)
                && !link.pause_refused()
                && memory
                    .last_sent_at
                    .is_some_and(|at| now.saturating_sub(at) >= PAUSE_VERIFY_S)
                && link.point().transaction_id.is_some()
                && (link
                    .point()
                    .meter
                    .current_offered_a
                    .is_some_and(|a| a >= 0.5)
                    || link.point().meter.power_w.is_some_and(|w| w >= CAR_IDLE_W));
            if ignored_pause {
                link.mark_pause_refused();
            }
            let ctx = TickContext {
                clock: &clock,
                charge_now: charge_now_left_s > 0,
                other_charger_active,
                other_charger_manual: st.ev.manual,
                manual_start_a,
                memory,
            };
            let inputs = inputs_from(&config.policy, &st, now, &link, &ctx);
            let decision = EvController.decide(&settings, &inputs);
            let overload = overload_note(
                &st,
                &link,
                &inputs,
                &decision,
                config.policy.fuse_guard.limit_a(),
            );
            (decision, Readings::of(&link), overload, ignored_pause)
        };
        if ignored_pause {
            telem.add_event(
                "warn",
                "ocpp",
                "charge point accepted a 0 A limit but kept delivering current: stopping the session instead",
            );
            logt!("ocpp: the 0 A pause did not take effect; stopping the session instead");
        }
        if let Some(note) = overload {
            if now.saturating_sub(memory.overload_logged_at) >= OVERLOAD_LOG_EVERY_S {
                memory.overload_logged_at = now;
                logt!("ocpp: {note}");
            }
        }
        if decision.action == Action::Stop {
            self.clear_manual();
        }
        // Writes switched off (also the read-only trial) means no command
        // reaches the charge point either: the car is hardware.
        let writes = config.control.writes_enabled;
        let phases = ev.phases;
        let commands = {
            let mut link = self.link();
            let mut commands = if writes {
                link.startup_commands()
            } else {
                Vec::new()
            };
            commands.extend(commands_for(decision, &link, memory, now, phases));
            commands
        };
        if writes {
            let mut link = self.link();
            for command in commands {
                if !link.command(command) {
                    break;
                }
            }
            // While the car draws, ask for a fresh meter reading each tick:
            // the fuse watch on an unmetered charger depends on the charge
            // point's own current, and charge points do not all sample alone.
            // Reuse `link`: `self.link()` here would lock the same non-reentrant
            // mutex a second time while the guard above is still alive.
            if readings.charging {
                link.command(ocpp::trigger_message(CONNECTOR, "MeterValues"));
            }
        } else {
            for (action, _) in &commands {
                logt!("ocpp: writes are off, not sent to the charge point: {action}");
            }
        }
        let state = EvStatus {
            updated_at: now,
            connected: readings.connected,
            charging: readings.charging,
            reason: shown_reason(
                decision.reason.text(),
                decision.action,
                readings.start_refused,
            ),
            connector_status: readings.connector_status.clone(),
            action: action_name(decision.action).into(),
            sent_current_a: memory.sent_current_a.unwrap_or(0),
            offered_current_a: readings.offered_a.unwrap_or(0),
            min_current_a: settings.min_current_a,
            max_current_a: settings.max_current_a,
            power_w: readings.power_w,
            energy_kwh: readings.energy_kwh,
            window_active: ev_schedule::in_window(
                clock.minute,
                settings.schedule.start_min,
                settings.schedule.end_min,
            ),
            schedule_allowed: charge_now_left_s > 0
                || ev_schedule::gate(&settings.schedule, clock.minute, clock.level).allowed(),
            price_level: level_name(clock.level).into(),
            price_eur_kwh: clock.price_eur_kwh,
            charge_now_left_s,
        };
        let before = self.status();
        if state.reason != before.reason {
            telem.add_event("info", "ocpp", format!("car charger: {}", state.reason));
        }
        if state.connector_status != before.connector_status && !state.connector_status.is_empty() {
            telem.add_event(
                "info",
                "ocpp",
                format!("charger connector: {}", state.connector_status),
            );
        }
        log_decision(memory, now, &state, &clock, &settings);
        telem.update(|s| {
            s.ocpp_ev = crate::telemetry::OcppEvState {
                enabled: ev.enabled,
                connected: state.connected,
                charging: state.charging,
                power_w: state.power_w,
                charge_now_left_s: state.charge_now_left_s,
                reason: state.reason.clone(),
                unmetered: !ev.in_grid_meter,
                phase_a: readings.phase_a,
                phases,
            };
        });
        self.set_status(state);
    }
}

/// The reason shown for the car. A start the charger refused is shown as such:
/// the decision alone would still say "Charging" while nothing charges.
fn shown_reason(decided: &str, action: Action, start_refused: bool) -> String {
    match action {
        Action::Start { .. } if start_refused => "start refused by the charger".into(),
        _ => decided.into(),
    }
}

/// Writes one line to the driver log with the decision and its inputs. A line
/// is written when the action, reason or connector status changes, and at least
/// once a minute, so the log shows why the car did or did not charge.
fn log_decision(
    memory: &mut Memory,
    now: u64,
    state: &EvStatus,
    clock: &Clock,
    settings: &EvSettings,
) {
    let text = format!(
        "action={} reason=\"{}\" connector={} connected={} charging={} sent={}A offered={}A power={:.0}W \
         window={} schedule_allowed={} price={}{} charge_now_left={}s min={}A max={}A",
        state.action,
        state.reason,
        state.connector_status,
        state.connected,
        state.charging,
        state.sent_current_a,
        state.offered_current_a,
        state.power_w,
        state.window_active,
        state.schedule_allowed,
        state.price_level,
        state
            .price_eur_kwh
            .map_or(String::new(), |p| format!(" {p:.3}EUR/kWh")),
        state.charge_now_left_s,
        state.min_current_a,
        state.max_current_a,
    );
    let changed =
        text.split(" charge_now_left").next() != memory.logged.split(" charge_now_left").next();
    if !changed && now.saturating_sub(memory.logged_at) < LOG_EVERY_S {
        return;
    }
    memory.logged_at = now;
    memory.logged = text.clone();
    logt!(
        "ocpp: {text} local_minute={} window={}-{} mode={:?}/{:?}",
        clock.minute,
        settings.schedule.start_min,
        settings.schedule.end_min,
        settings.schedule.mode,
        settings.schedule.outside
    );
}

/// What the car and charge point report this tick, copied out of the link.
struct Readings {
    connector_status: String,
    start_refused: bool,
    connected: bool,
    charging: bool,
    offered_a: Option<u32>,
    power_w: f64,
    energy_kwh: f64,
    phase_a: [Option<f64>; 3],
}

impl Readings {
    fn of(link: &Link) -> Readings {
        let point = link.point();
        Readings {
            connector_status: point.connector_status.clone(),
            start_refused: link.start_refused(),
            connected: link.connected(),
            charging: point.transaction_id.is_some(),
            offered_a: point.meter.current_offered_a.map(|a| a.round() as u32),
            power_w: point.meter.power_w.unwrap_or(0.0),
            energy_kwh: point.meter.energy_kwh.unwrap_or(0.0),
            phase_a: point.meter.current_a,
        }
    }
}

/// The local clock and the price level now, read once per tick.
struct Clock {
    /// Local minute of the day, 0..1439.
    minute: u32,
    level: Level,
    /// Import price now, EUR/kWh with VAT, when a price is known.
    price_eur_kwh: Option<f64>,
    /// The tariff-adjusted price slots ahead, for the `cheapest` mode.
    slots: Vec<crate::telemetry::PriceSlot>,
}

impl Clock {
    /// The price levels come from the next 24 h of import prices: the cheapest
    /// 30 % are low, the dearest 20 % high (see `ev_schedule`).
    fn read(policy: &PolicyConfig, st: &State, now: u64) -> Clock {
        let (hour, minute) = local_hour_min();
        let upcoming: Vec<(u64, f64)> = st
            .prices
            .next_slots
            .iter()
            .filter(|s| s.start + SLOT_SECS > now && s.start < now + PRICE_HORIZON_SECS)
            .map(|s| {
                (
                    s.start,
                    policy
                        .optimizer
                        .tariff
                        .import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
                )
            })
            .collect();
        let prices: Vec<f64> = upcoming.iter().map(|(_, p)| *p).collect();
        let cutoffs = ev_schedule::cutoffs(&prices);
        let price_now = upcoming
            .iter()
            .find(|(start, _)| *start <= now && now < *start + SLOT_SECS)
            .map(|(_, p)| *p);
        let slots = upcoming
            .iter()
            .map(|&(start, eur_kwh)| crate::telemetry::PriceSlot {
                start,
                local_hhmm: String::new(),
                eur_kwh,
                estimated: false,
            })
            .collect();
        Clock {
            minute: hour * 60 + minute,
            level: price_now.map_or(Level::Unknown, |p| ev_schedule::level(p, cutoffs)),
            price_eur_kwh: price_now,
            slots,
        }
    }
}

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Low => "low",
        Level::Normal => "normal",
        Level::High => "high",
        Level::Unknown => "unknown",
    }
}

/// What the control thread remembers between ticks.
#[derive(Debug, Default)]
struct Memory {
    /// Current last sent in a charging profile, A.
    sent_current_a: Option<u32>,
    /// When the last start was sent.
    last_start: Option<u64>,
    /// When the last stop was sent, and for which transaction.
    last_stop: Option<u64>,
    last_stop_tx: Option<i64>,
    /// The open transaction seen last tick, to spot any ended transaction.
    seen_open_tx: Option<i64>,
    /// Since when the car has been suspended with almost no draw in the open
    /// charge (see `track_finished`).
    suspended_since: Option<u64>,
    /// When the decision was last written to the log, and its text.
    logged_at: u64,
    logged: String,
    /// When a charging profile (a current, or a pause) was last sent.
    last_sent_at: Option<u64>,
    /// Since when the charge point has offered no current in the open charge
    /// (see `track_stalled`).
    stalled_since: Option<u64>,
    /// The restart of this stall was counted (counted once, however often the
    /// stop has to be repeated).
    stall_counted: bool,
    /// Restarts of stalled sessions since the car last drew power, and the
    /// time of the latest.
    stall_tries: u32,
    last_stall_restart: Option<u64>,
    /// Phases the charge point has reported current on; none seen means all
    /// three are assumed.
    car_phases: [bool; 3],
    /// When a fuse overload was last described in the log.
    overload_logged_at: u64,
}

fn settings_from(ev: &OcppChargerConfig) -> EvSettings {
    EvSettings {
        enabled: ev.enabled,
        paused: ev.paused,
        max_current_a: ev.max_current_a,
        phases: ev.phases,
        priority: ev.priority,
        charge_from_battery_discharge: ev.charge_from_battery_discharge,
        min_current_a: ev.min_current_a,
        schedule: schedule_from(ev),
        mode: ev.charge_mode,
        ready_by: ev.ready_by.clone(),
        target_kwh: ev.target_kwh,
    }
}

/// The night window in minutes. The config was checked on load, so the
/// defaults only cover a value that somehow did not parse.
fn schedule_from(ev: &OcppChargerConfig) -> Schedule {
    Schedule {
        start_min: ev_schedule::parse_hhmm(&ev.night_start).unwrap_or(23 * 60),
        end_min: ev_schedule::parse_hhmm(&ev.night_end).unwrap_or(6 * 60),
        mode: ev.schedule_mode,
        outside: ev.outside_mode,
    }
}

/// Per-tick control context that does not come from the meters or the link.
struct TickContext<'a> {
    clock: &'a Clock,
    charge_now: bool,
    other_charger_active: bool,
    other_charger_manual: bool,
    manual_start_a: Option<u32>,
    memory: &'a Memory,
}

fn inputs_from(
    policy: &PolicyConfig,
    st: &State,
    now: u64,
    link: &Link,
    ctx: &TickContext<'_>,
) -> Inputs {
    let point = link.point();
    let memory = ctx.memory;
    let sent_current_a = memory.sent_current_a;
    let fuse_cfg = &policy.fuse_guard;
    let in_grid_meter = policy.ocpp_charger.in_grid_meter;
    // What each phase the car uses has left, given the house load on it.
    // Without the fuse watch there is no limit to cap against.
    let phase_cap_a = if fuse_cfg.enabled && fuse::meter_usable(st, now) {
        ev_control::phase_cap_a(
            fuse_cfg.limit_a(),
            st.meter.current_a,
            st.meter.power_w,
            point.meter.current_a,
            memory.car_phases,
            point.transaction_id.is_some(),
            in_grid_meter,
        )
    } else {
        None
    };
    // Without the fuse watch the room is unlimited; the rest of the logic still applies.
    let fuse_room_w = if fuse_cfg.enabled {
        fuse_cfg.limit_a() * FUSE_PHASES * NOMINAL_VOLTS
    } else {
        f64::INFINITY
    };
    let offered_a = point
        .meter
        .current_offered_a
        .map(|a| a.round() as u32)
        .or(sent_current_a);
    // A charge point that reports no car (Available, Faulted, ...) blocks
    // the start; one that has not reported any state yet is trusted as of old.
    let ev_connected = matches!(
        point.connector_status.as_str(),
        "" | "Preparing" | "Charging" | "SuspendedEV" | "SuspendedEVSE" | "Finishing"
    );
    let ev_w = point.meter.power_w.unwrap_or(0.0);
    // Export surplus available to `pv_excess` mode: add the car's own draw
    // back when the meter sees it, so the car does not count against itself.
    let surplus_w = if in_grid_meter {
        (-st.grid.net_w + ev_w).max(0.0)
    } else {
        (-st.grid.net_w).max(0.0)
    };
    Inputs {
        connected: link.connected(),
        ev_connected,
        charging: point.transaction_id.is_some(),
        offered_a,
        ev_w,
        grid_w: st.grid.net_w,
        battery_w: st.battery.power_w,
        battery_grid_w: battery_grid_w(st),
        fuse_room_w,
        fuse_exceeded: if in_grid_meter {
            fuse::overloaded(fuse_cfg, st, now)
        } else {
            overloaded_with_external_car(fuse_cfg, st, now, point)
        },
        meter_includes_ev: in_grid_meter,
        meter_ok: fuse::meter_usable(st, now),
        minute: ctx.clock.minute,
        price_level: ctx.clock.level,
        now_unix: now,
        prices: ctx.clock.slots.clone(),
        charge_now: ctx.charge_now,
        finished: point.session_finished,
        surplus_w,
        other_charger_active: ctx.other_charger_active,
        other_charger_manual: ctx.other_charger_manual,
        manual_start_a: ctx.manual_start_a,
        phase_cap_a,
        sent_a: sent_current_a,
        since_sent_s: now.saturating_sub(memory.last_sent_at.unwrap_or(0)),
        settling: memory
            .last_stop
            .is_some_and(|at| now.saturating_sub(at) < RESTART_DWELL_S),
        stalled_s: memory
            .stalled_since
            .map_or(0, |since| now.saturating_sub(since)),
        stall_restart_ok: stall_restart_due(memory, now),
    }
}

/// A stalled session may be restarted: the first `STALL_TRIES` times at once,
/// then once an hour. (Ported from @klaparp.)
fn stall_restart_due(memory: &Memory, now: u64) -> bool {
    memory.stall_tries < STALL_TRIES
        || memory
            .last_stall_restart
            .is_none_or(|at| now.saturating_sub(at) >= STALL_RETRY_EVERY.as_secs())
}

/// Battery charging taken from the grid, W. Inside the idle band the battery
/// is neither charging nor discharging, so that counts as nothing.
fn battery_grid_w(st: &State) -> f64 {
    if st.battery.power_w <= BATTERY_IDLE_W {
        return 0.0;
    }
    (st.battery.power_w - st.pv.power_w).max(0.0)
}

/// The fuse watch for a charger the grid meter cannot see: the meter shows
/// the house, the charge point reports its own current, and the sum must
/// stay under the limit. Where the charge point reports no per-phase
/// current, the metered check still applies and the configured maximum
/// current is the only guard on the car's share.
fn overloaded_with_external_car(
    fuse_cfg: &FuseGuardConfig,
    st: &State,
    now: u64,
    point: &ChargePoint,
) -> bool {
    fuse::overloaded(fuse_cfg, st, now)
        || (fuse_cfg.enabled
            && fuse::meter_usable(st, now)
            && st
                .meter
                .current_a
                .iter()
                .zip(point.meter.current_a)
                .any(|(meter_a, car_a)| car_a.is_some_and(|a| meter_a + a > fuse_cfg.limit_a())))
}

/// The OCPP commands for a decision. Start and stop act on the transaction the
/// charge point reports; nothing is sent when the charge point is not connected.
fn commands_for(
    decision: Decision,
    link: &Link,
    memory: &mut Memory,
    now: u64,
    phases: u32,
) -> Vec<(String, serde_json::Value)> {
    match decision.action {
        Action::Hold => Vec::new(),
        Action::SetCurrent { current_a } => {
            if !link.connected() {
                return Vec::new();
            }
            memory.sent_current_a = Some(current_a);
            memory.last_sent_at = Some(now);
            vec![ocpp::set_charging_profile(
                CONNECTOR,
                current_a,
                phases,
                PROFILE_ID,
                &start_time(now),
            )]
        }
        Action::Pause => {
            // A limit of 0 A holds the car while the session stays open, so it
            // continues when there is room, with no new start. A charge point
            // that refused such a limit has only the old way left: end the
            // session; it is started again (after the dwell) when there is room.
            if link.pause_refused() {
                return stop_commands(decision.reason, link, memory, now);
            }
            if !link.connected() {
                return Vec::new();
            }
            memory.sent_current_a = Some(0);
            memory.last_sent_at = Some(now);
            vec![ocpp::set_charging_profile(
                CONNECTOR,
                0,
                phases,
                PROFILE_ID,
                &start_time(now),
            )]
        }
        Action::Start { current_a } => {
            // A session is already open (the state changed since the decision
            // was made): the next decision sets its limit. Never a second start.
            if link.point().transaction_id.is_some() {
                return Vec::new();
            }
            let retry_due = memory
                .last_start
                .is_none_or(|at| now.saturating_sub(at) >= START_RETRY.as_secs());
            if !retry_due {
                return Vec::new();
            }
            memory.last_start = Some(now);
            memory.last_sent_at = Some(now);
            memory.sent_current_a = Some(current_a);
            vec![
                ocpp::set_charging_profile(
                    CONNECTOR,
                    current_a,
                    phases,
                    PROFILE_ID,
                    &start_time(now),
                ),
                ocpp::remote_start(CONNECTOR, ID_TAG),
            ]
        }
        Action::Stop => stop_commands(decision.reason, link, memory, now),
    }
}

/// Ends the open transaction. One stop per transaction is repeated only after
/// `STOP_RETRY`. A stop for a stalled session is counted as one restart however
/// often it has to be repeated. (Ported from @klaparp.)
fn stop_commands(
    reason: Reason,
    link: &Link,
    memory: &mut Memory,
    now: u64,
) -> Vec<(String, serde_json::Value)> {
    memory.last_start = None;
    memory.sent_current_a = None;
    let Some(id) = link.point().transaction_id else {
        return Vec::new();
    };
    if !link.connected() {
        // Nothing was sent while disconnected: do not arm STOP_RETRY, or the
        // actual stop would be suppressed for a full minute after a reconnect.
        return Vec::new();
    }
    let repeat_due = memory.last_stop_tx != Some(id)
        || memory
            .last_stop
            .is_none_or(|at| now.saturating_sub(at) >= STOP_RETRY.as_secs());
    if !repeat_due {
        return Vec::new();
    }
    memory.last_stop = Some(now);
    memory.last_stop_tx = Some(id);
    if reason == Reason::Stalled && !memory.stall_counted {
        memory.stall_counted = true;
        memory.stall_tries += 1;
        memory.last_stall_restart = Some(now);
        logt!(
            "ocpp: restarting a stalled session (try {})",
            memory.stall_tries
        );
    }
    vec![ocpp::remote_stop(id)]
}

/// Follows how long the charge point has offered no current in the open charge,
/// and which phases the car draws on. "No current" is the connector suspended by
/// the charge point (`SuspendedEVSE`) or an offered current of 0 A, with the car
/// drawing almost nothing, while a current was sent: a charge paused on purpose
/// (limit 0) and one the car has finished (`SuspendedEV`) are not stalled.
/// Anything that draws power ends the stall. (Ported from @klaparp.)
fn track_stalled(memory: &mut Memory, now: u64, link: &Link) {
    let point = link.point();
    for (used, amps) in memory.car_phases.iter_mut().zip(point.meter.current_a) {
        if amps.is_some_and(|a| a >= CAR_PHASE_MIN_A) {
            *used = true;
        }
    }
    let drawing = point.meter.power_w.is_some_and(|w| w >= CAR_IDLE_W);
    if drawing {
        // Healthy again: the next stall starts with fresh tries.
        memory.stall_tries = 0;
        memory.last_stall_restart = None;
    }
    if point.connector_status == "Available" {
        // Unplugged: the next car may use other phases.
        memory.car_phases = [false; 3];
    }
    let offers_nothing = point.connector_status == "SuspendedEVSE"
        || point.meter.current_offered_a.is_some_and(|a| a < 0.5);
    let stalled = point.transaction_id.is_some()
        && !point.session_finished
        && !drawing
        && offers_nothing
        && memory.sent_current_a.is_some_and(|a| a > 0);
    if stalled {
        memory.stalled_since.get_or_insert(now);
    } else {
        memory.stalled_since = None;
        memory.stall_counted = false;
    }
}

/// A line for the log when a phase is over its fuse limit: what the grid meter
/// and the charge point report, the cap that follows and what is decided, so
/// the next overload can be read. (Ported from @klaparp.)
fn overload_note(
    st: &State,
    link: &Link,
    inputs: &Inputs,
    decision: &Decision,
    limit_a: f64,
) -> Option<String> {
    if !inputs.fuse_exceeded {
        return None;
    }
    let car = link.point().meter.current_a;
    let car_text: Vec<String> = car
        .iter()
        .map(|a| a.map_or("?".into(), |v| format!("{v:.1}")))
        .collect();
    let grid = st.meter.current_a;
    Some(format!(
        "fuse overload: grid L1/L2/L3 {:.1}/{:.1}/{:.1} A, limit {:.1} A, car {} A, phase cap {}, decision {} ({})",
        grid[0],
        grid[1],
        grid[2],
        limit_a,
        car_text.join("/"),
        inputs
            .phase_cap_a
            .map_or("unknown".into(), |a| format!("{a} A")),
        action_name(decision.action),
        decision.reason.text(),
    ))
}

/// Starts the restart dwell when an open transaction ends, however it ended:
/// a web Stop, a schedule/stall stop from `stop_commands`, or the car
/// unplugging. Clears the last start and sent limit so the next start after
/// the dwell is not delayed again by `START_RETRY` or reported as still sent.
fn track_stop(memory: &mut Memory, now: u64, open_tx: Option<i64>) {
    if memory.seen_open_tx.is_some() && open_tx.is_none() {
        memory.last_stop = Some(now);
        memory.last_start = None;
        memory.sent_current_a = None;
    }
    memory.seen_open_tx = open_tx;
}

/// Marks the open charge as finished once the car has stayed suspended with
/// almost no draw for `FINISHED_AFTER`. The mark is kept by the charge point's
/// state until the transaction ends, so the wait survives a restart.
fn track_finished(memory: &mut Memory, now: u64, link: &mut Link) {
    let point = link.point();
    let suspended = point.transaction_id.is_some()
        && point.connector_status == "SuspendedEV"
        && point.meter.power_w.is_some_and(|w| w < CAR_IDLE_W);
    if !suspended {
        memory.suspended_since = None;
        return;
    }
    let since = *memory.suspended_since.get_or_insert(now);
    let due = now.saturating_sub(since) >= FINISHED_AFTER.as_secs();
    if due && !point.session_finished {
        link.mark_session_finished();
        logt!("ocpp: the car has finished its charge; the session stays open for it");
    }
}

/// When a charging profile starts: now, in UTC, as the charge point expects it.
fn start_time(now: u64) -> String {
    crate::timectl::rfc3339_utc(now as i64)
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Hold => "hold",
        Action::Start { .. } => "start",
        Action::SetCurrent { .. } => "set_current",
        Action::Pause => "pause",
        Action::Stop => "stop",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocpp::TransactionState;

    #[test]
    fn a_refused_start_is_shown_instead_of_charging() {
        let start = Action::Start { current_a: 10 };
        assert_eq!(
            shown_reason("Charging", start, true),
            "start refused by the charger"
        );
        assert_eq!(shown_reason("Charging", start, false), "Charging");
    }

    #[test]
    fn other_actions_keep_their_reason_even_after_a_refusal() {
        assert_eq!(shown_reason("Charging", Action::Hold, true), "Charging");
        assert_eq!(
            shown_reason("waiting for room", Action::Stop, true),
            "waiting for room"
        );
    }

    #[test]
    fn a_start_never_opens_a_second_transaction() {
        let link = Link::restored(TransactionState {
            last_issued: 1,
            open: Some(1),
            finished: false,
        });
        let mut memory = Memory::default();
        let start = decision(Action::Start { current_a: 10 }, Reason::Charging);
        assert!(commands_for(start, &link, &mut memory, 0, 3).is_empty());
        assert!(commands_for(start, &link, &mut memory, 3600, 3).is_empty());
    }

    fn decision(action: Action, reason: Reason) -> Decision {
        Decision { action, reason }
    }

    fn open_link() -> Link {
        let mut link = Link::restored(TransactionState {
            last_issued: 7,
            open: Some(7),
            finished: false,
        });
        link.connect_for_test();
        link
    }

    fn names(commands: &[(String, serde_json::Value)]) -> Vec<&str> {
        commands.iter().map(|(action, _)| action.as_str()).collect()
    }

    fn ctx_for<'a>(clock: &'a Clock, memory: &'a Memory) -> TickContext<'a> {
        TickContext {
            clock,
            charge_now: false,
            other_charger_active: false,
            other_charger_manual: false,
            manual_start_a: None,
            memory,
        }
    }

    /// A tick while a transaction is open and writes are enabled sends both the
    /// decided commands and `TriggerMessage(MeterValues)` under one link lock.
    /// Locking `self.link()` again for the trigger used to self-deadlock here.
    #[test]
    fn a_charging_tick_sends_meter_trigger_without_deadlocking() {
        let dir = std::env::temp_dir().join(format!("lce-ev-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let mut conf = cfg.get();
        conf.control.writes_enabled = true;
        conf.policy.ocpp_charger.enabled = true;
        conf.policy.ocpp_charger.charge_mode = OcppChargeMode::Manual;
        cfg.save(&conf).unwrap();

        let telem = TelemStore::new();
        telem.update(|s| {
            s.meter.available = true;
            s.meter.updated_at = now_unix();
            s.meter.voltage_v = [230.0; 3];
        });
        let link: SharedLink = Arc::new(Mutex::new(Link::restored(TransactionState {
            last_issued: 1,
            open: Some(1),
            finished: false,
        })));
        let rx = link.lock().unwrap().connect_for_test_rx();
        let hub = Arc::new(EvHub {
            link,
            listen_port: 8887,
            status: Mutex::new(EvStatus::default()),
            manual_start: Mutex::new(Some(6)),
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = {
            let hub = Arc::clone(&hub);
            let cfg = Arc::clone(&cfg);
            let telem = Arc::clone(&telem);
            std::thread::spawn(move || {
                let mut memory = Memory::default();
                hub.tick(&cfg, &telem, &mut memory);
                let _ = done_tx.send(());
            })
        };
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("tick deadlocked while charging with writes enabled");
        worker.join().unwrap();

        let sent: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|f| f.contains("\"TriggerMessage\"") && f.contains("\"MeterValues\"")),
            "expected a MeterValues trigger, got {sent:?}"
        );
        assert!(
            sent.iter().any(|f| f.contains("\"SetChargingProfile\"")),
            "expected the manual 6 A profile, got {sent:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_is_not_repeated_every_tick() {
        let link = open_link();
        let mut memory = Memory::default();
        let stop = decision(Action::Stop, Reason::Schedule(ev_schedule::Gate::HighPrice));
        assert_eq!(
            names(&commands_for(stop, &link, &mut memory, 1000, 3)),
            ["RemoteStopTransaction"]
        );
        assert!(commands_for(stop, &link, &mut memory, 1005, 3).is_empty());
        assert!(commands_for(stop, &link, &mut memory, 1059, 3).is_empty());
        assert_eq!(
            names(&commands_for(stop, &link, &mut memory, 1060, 3)),
            ["RemoteStopTransaction"]
        );
    }

    #[test]
    fn a_stalled_session_counts_as_one_restart_however_often_its_stop_is_sent() {
        let link = open_link();
        let mut memory = Memory::default();
        let stalled = decision(Action::Stop, Reason::Stalled);
        commands_for(stalled, &link, &mut memory, 1000, 3);
        commands_for(stalled, &link, &mut memory, 1060, 3);
        commands_for(stalled, &link, &mut memory, 1120, 3);
        assert_eq!(memory.stall_tries, 1);
        memory.stall_counted = false;
        commands_for(stalled, &link, &mut memory, 2000, 3);
        assert_eq!(memory.stall_tries, 2);
    }

    #[test]
    fn restarts_of_a_stalled_session_are_three_in_a_row_then_one_an_hour() {
        let mut memory = Memory::default();
        assert!(stall_restart_due(&memory, 1000));
        memory.stall_tries = 2;
        assert!(stall_restart_due(&memory, 1000));
        memory.stall_tries = 3;
        memory.last_stall_restart = Some(1000);
        assert!(!stall_restart_due(&memory, 1000 + 3599));
        assert!(stall_restart_due(&memory, 1000 + 3600));
    }

    #[test]
    fn a_pause_sends_a_zero_limit_and_keeps_the_session() {
        let link = open_link();
        let mut memory = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let commands = commands_for(
            decision(Action::Pause, Reason::NoRoom),
            &link,
            &mut memory,
            1000,
            3,
        );
        assert_eq!(
            names(&commands),
            ["SetChargingProfile"],
            "no RemoteStop: the session stays open"
        );
        assert_eq!(ocpp::profile_limit(&commands[0].0, &commands[0].1), Some(0));
        assert_eq!(memory.sent_current_a, Some(0));
        assert_eq!(memory.last_sent_at, Some(1000));
        assert_eq!(
            memory.last_stop, None,
            "a pause does not make the next start wait"
        );
    }

    #[test]
    fn a_charger_that_refused_a_zero_limit_gets_the_old_stop() {
        let mut link = open_link();
        link.mark_pause_refused();
        let mut memory = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let commands = commands_for(
            decision(Action::Pause, Reason::NoRoom),
            &link,
            &mut memory,
            1000,
            3,
        );
        assert_eq!(names(&commands), ["RemoteStopTransaction"]);
        assert_eq!(memory.sent_current_a, None);
    }

    #[test]
    fn a_new_current_is_remembered_with_the_time_it_was_sent() {
        let link = open_link();
        let mut memory = Memory::default();
        commands_for(
            decision(Action::SetCurrent { current_a: 9 }, Reason::Charging),
            &link,
            &mut memory,
            500,
            3,
        );
        assert_eq!(
            (memory.sent_current_a, memory.last_sent_at),
            (Some(9), Some(500))
        );
    }

    fn stalled_link() -> Link {
        let mut link = open_link();
        link.point_mut().connector_status = "SuspendedEVSE".into();
        link.point_mut().meter.power_w = Some(0.0);
        link
    }

    #[test]
    fn a_charger_that_offers_nothing_is_stalled_from_the_first_tick_it_does() {
        let mut memory = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let mut link = stalled_link();
        track_stalled(&mut memory, 100, &link);
        track_stalled(&mut memory, 700, &link);
        assert_eq!(memory.stalled_since, Some(100));
        memory.stall_tries = 2;
        link.point_mut().connector_status = "Charging".into();
        link.point_mut().meter.power_w = Some(1500.0);
        track_stalled(&mut memory, 710, &link);
        assert_eq!(memory.stalled_since, None);
        assert_eq!(memory.stall_tries, 0);
    }

    #[test]
    fn an_offered_current_of_zero_counts_when_the_status_says_nothing() {
        let mut memory = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let mut link = open_link();
        link.point_mut().meter.power_w = Some(0.0);
        link.point_mut().meter.current_offered_a = Some(0.0);
        track_stalled(&mut memory, 100, &link);
        assert_eq!(memory.stalled_since, Some(100));
        link.point_mut().meter.current_offered_a = Some(12.0);
        track_stalled(&mut memory, 110, &link);
        assert_eq!(memory.stalled_since, None);
    }

    #[test]
    fn a_pause_a_finished_car_and_a_missing_session_are_not_stalls() {
        let link = stalled_link();
        let mut paused = Memory {
            sent_current_a: Some(0),
            ..Memory::default()
        };
        track_stalled(&mut paused, 100, &link);
        assert_eq!(paused.stalled_since, None, "limit 0 is a pause on purpose");
        let mut nothing_sent = Memory::default();
        track_stalled(&mut nothing_sent, 100, &link);
        assert_eq!(
            nothing_sent.stalled_since, None,
            "no current has been sent yet"
        );
        let mut car_side = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let mut suspended_by_car = stalled_link();
        suspended_by_car.point_mut().connector_status = "SuspendedEV".into();
        track_stalled(&mut car_side, 100, &suspended_by_car);
        assert_eq!(
            car_side.stalled_since, None,
            "SuspendedEV is the car, not the charger"
        );
        let mut no_session = Memory {
            sent_current_a: Some(12),
            ..Memory::default()
        };
        let mut idle = Link::default();
        idle.point_mut().connector_status = "SuspendedEVSE".into();
        idle.point_mut().meter.power_w = Some(0.0);
        track_stalled(&mut no_session, 100, &idle);
        assert_eq!(no_session.stalled_since, None);
    }

    #[test]
    fn the_phases_the_car_uses_are_learned_and_forgotten_when_it_is_unplugged() {
        let mut memory = Memory::default();
        let mut link = open_link();
        link.point_mut().meter.current_a = [Some(6.9), Some(0.0), None];
        track_stalled(&mut memory, 100, &link);
        assert_eq!(memory.car_phases, [true, false, false]);
        link.point_mut().connector_status = "Available".into();
        track_stalled(&mut memory, 200, &link);
        assert_eq!(memory.car_phases, [false; 3]);
    }

    fn state_with_grid(amps: [f64; 3], now: u64) -> State {
        let mut st = State::default();
        st.meter.available = true;
        st.meter.updated_at = now;
        st.meter.voltage_v = [230.0; 3];
        st.meter.current_a = amps;
        st.meter.power_w = [
            (amps[0] * 230.0) as i32,
            (amps[1] * 230.0) as i32,
            (amps[2] * 230.0) as i32,
        ];
        st.meter.net_w = f64::from(st.meter.power_w.iter().sum::<i32>());
        st.grid.net_w = st.meter.net_w;
        st
    }

    fn clock_now() -> Clock {
        Clock {
            minute: 2 * 60,
            level: Level::Low,
            price_eur_kwh: Some(0.2),
            slots: Vec::new(),
        }
    }

    #[test]
    fn a_one_tick_overload_cuts_the_current_and_never_stops_or_restarts() {
        let now = 1_797_727_891;
        let mut policy = PolicyConfig::default();
        policy.ocpp_charger.enabled = true;
        policy.ocpp_charger.in_grid_meter = true;
        policy.fuse_guard.enabled = true;
        policy.fuse_guard.main_fuse_a = 20; // limit 16 A at 80 %
        let settings = EvSettings {
            enabled: true,
            ..EvSettings::default()
        };
        let st = state_with_grid([17.5, 4.0, 3.0], now);
        let mut link = open_link();
        link.connect_for_test();
        link.point_mut().connector_status = "Charging".into();
        link.point_mut().meter.power_w = Some(1717.0);
        link.point_mut().meter.current_a = [Some(7.5), Some(0.0), Some(0.0)];
        link.point_mut().meter.current_offered_a = Some(13.0);
        let mut memory = Memory {
            sent_current_a: Some(13),
            last_sent_at: Some(now - 30),
            car_phases: [true, false, false],
            ..Memory::default()
        };
        let clock = clock_now();
        let inputs = inputs_from(&policy, &st, now, &link, &ctx_for(&clock, &memory));
        assert!(inputs.fuse_exceeded);
        assert_eq!(inputs.phase_cap_a, Some(6));
        let decided = EvController.decide(&settings, &inputs);
        assert_eq!(decided.action, Action::SetCurrent { current_a: 6 });
        let commands = commands_for(decided, &link, &mut memory, now, 3);
        assert_eq!(names(&commands), ["SetChargingProfile"]);
        assert_eq!(ocpp::profile_limit(&commands[0].0, &commands[0].1), Some(6));
        assert_eq!(
            memory.last_stop, None,
            "nothing was stopped, so nothing has to settle"
        );
    }

    #[test]
    fn a_start_waits_two_minutes_after_a_stop() {
        let now = 5000;
        let mut policy = PolicyConfig::default();
        policy.ocpp_charger.enabled = true;
        policy.ocpp_charger.in_grid_meter = true;
        let st = state_with_grid([5.0, 5.0, 5.0], now);
        let link = Link::default();
        let clock = clock_now();
        let mut memory = Memory {
            last_stop: Some(now - 119),
            ..Memory::default()
        };
        assert!(inputs_from(&policy, &st, now, &link, &ctx_for(&clock, &memory)).settling);
        memory.last_stop = Some(now - 120);
        assert!(!inputs_from(&policy, &st, now, &link, &ctx_for(&clock, &memory)).settling);
    }

    #[test]
    fn a_stop_while_disconnected_is_sent_immediately_on_reconnect() {
        let mut link = Link::restored(TransactionState {
            last_issued: 4,
            open: Some(4),
            finished: false,
        });
        let mut memory = Memory::default();
        let stop = decision(Action::Stop, Reason::Paused);
        assert!(commands_for(stop, &link, &mut memory, 1000, 3).is_empty());
        assert_eq!(memory.last_stop, None, "nothing was sent while offline");
        link.connect_for_test();
        assert_eq!(
            names(&commands_for(stop, &link, &mut memory, 1005, 3)),
            ["RemoteStopTransaction"]
        );
    }

    /// Reproduces the 2026-12-20 live Zaptec behaviour: the wallbox answers
    /// "Accepted" to a 0 A TxDefaultProfile yet keeps Current.Offered at 10 A
    /// and keeps drawing ~6.5 kW. Once the grace period expires, the tick must
    /// mark the pause refused and send RemoteStopTransaction instead of holding.
    #[test]
    fn a_zero_pause_ignored_by_the_wallbox_stops_the_session() {
        let dir = std::env::temp_dir().join(format!("lce-ev-pause-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let mut conf = cfg.get();
        conf.control.writes_enabled = true;
        conf.policy.ocpp_charger.enabled = true;
        conf.policy.ocpp_charger.charge_mode = OcppChargeMode::Schedule;
        conf.policy.ocpp_charger.in_grid_meter = false;
        conf.policy.fuse_guard.enabled = true;
        conf.policy.fuse_guard.main_fuse_a = 16;
        conf.policy.fuse_guard.limit_percent = 80;
        cfg.save(&conf).unwrap();

        let now = now_unix();
        let telem = TelemStore::new();
        telem.update(|s| *s = state_with_grid([2.0, 1.0, 8.7], now));
        let link: SharedLink = Arc::new(Mutex::new(Link::restored(TransactionState {
            last_issued: 4,
            open: Some(4),
            finished: false,
        })));
        let rx = link.lock().unwrap().connect_for_test_rx();
        {
            let mut g = link.lock().unwrap();
            g.point_mut().connector_status = "Charging".into();
            g.point_mut().meter.current_offered_a = Some(10.0);
            g.point_mut().meter.power_w = Some(6500.0);
            g.point_mut().meter.current_a = [Some(9.5), Some(9.3), Some(9.5)];
        }
        let hub = Arc::new(EvHub {
            link: Arc::clone(&link),
            listen_port: 8887,
            status: Mutex::new(EvStatus::default()),
            manual_start: Mutex::new(None),
        });
        let mut memory = Memory {
            sent_current_a: Some(0),
            last_sent_at: Some(now - PAUSE_VERIFY_S - 1),
            ..Memory::default()
        };
        hub.tick(&cfg, &telem, &mut memory);

        assert!(link.lock().unwrap().pause_refused());
        let sent: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|f| f.contains("\"RemoteStopTransaction\"")
                    && f.contains("\"transactionId\":4")),
            "expected RemoteStopTransaction for ignored pause, got {sent:?}"
        );
        assert!(
            !sent.iter().any(|f| f.contains("\"SetChargingProfile\"")),
            "must not re-send a 0 A pause the wallbox ignores: {sent:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn any_ended_transaction_starts_the_restart_dwell() {
        let mut memory = Memory {
            last_start: Some(4900),
            sent_current_a: Some(10),
            ..Memory::default()
        };
        track_stop(&mut memory, 4990, Some(3));
        assert_eq!(memory.last_stop, None, "still open: no dwell yet");
        // A web Stop or unplug ends transaction 3 without stop_commands().
        track_stop(&mut memory, 5000, None);
        assert_eq!(memory.last_stop, Some(5000));
        assert_eq!(memory.last_start, None);
        assert_eq!(memory.sent_current_a, None);
        // Restoring an already-open transaction on startup is not a stop.
        let mut restored = Memory::default();
        track_stop(&mut restored, 6000, Some(7));
        track_stop(&mut restored, 6005, Some(7));
        assert_eq!(restored.last_stop, None);
    }

    #[test]
    fn an_overload_is_described_for_the_log() {
        let now = 1_797_727_891;
        let mut policy = PolicyConfig::default();
        policy.ocpp_charger.enabled = true;
        policy.ocpp_charger.in_grid_meter = true;
        policy.fuse_guard.enabled = true;
        policy.fuse_guard.main_fuse_a = 20;
        let st = state_with_grid([17.5, 4.0, 3.0], now);
        let mut link = open_link();
        link.point_mut().meter.current_a = [Some(7.5), None, None];
        let memory = Memory {
            car_phases: [true, false, false],
            ..Memory::default()
        };
        let clock = clock_now();
        let inputs = inputs_from(&policy, &st, now, &link, &ctx_for(&clock, &memory));
        let decided = decision(Action::SetCurrent { current_a: 6 }, Reason::Charging);
        let note = overload_note(&st, &link, &inputs, &decided, 16.0).expect("an overload");
        assert!(
            note.contains("17.5/4.0/3.0")
                && note.contains("7.5/?/?")
                && note.contains("phase cap 6 A"),
            "{note}"
        );
        let calm = state_with_grid([5.0, 4.0, 3.0], now);
        let quiet = inputs_from(&policy, &calm, now, &link, &ctx_for(&clock, &memory));
        assert!(overload_note(&calm, &link, &quiet, &decided, 16.0).is_none());
    }

    #[test]
    fn a_car_suspended_with_no_draw_for_a_minute_finishes_the_charge() {
        let mut link = Link::restored(TransactionState {
            last_issued: 1,
            open: Some(1),
            finished: false,
        });
        link.point_mut().connector_status = "SuspendedEV".into();
        link.point_mut().meter.power_w = Some(0.0);
        let mut memory = Memory::default();
        track_finished(&mut memory, 100, &mut link);
        track_finished(&mut memory, 150, &mut link);
        assert!(!link.point().session_finished, "a minute is not over yet");
        track_finished(&mut memory, 160, &mut link);
        assert!(
            link.point().session_finished,
            "suspended for a minute: finished"
        );
    }

    #[test]
    fn a_moment_of_suspension_does_not_finish_the_charge() {
        let mut link = Link::restored(TransactionState {
            last_issued: 1,
            open: Some(1),
            finished: false,
        });
        link.point_mut().meter.power_w = Some(0.0);
        let mut memory = Memory::default();
        link.point_mut().connector_status = "SuspendedEV".into();
        track_finished(&mut memory, 100, &mut link);
        link.point_mut().connector_status = "Charging".into();
        track_finished(&mut memory, 130, &mut link);
        link.point_mut().connector_status = "SuspendedEV".into();
        track_finished(&mut memory, 140, &mut link);
        track_finished(&mut memory, 180, &mut link);
        assert!(
            !link.point().session_finished,
            "the wait began again at 140"
        );
    }

    #[test]
    fn a_car_drawing_power_or_no_open_charge_is_not_finished() {
        let mut memory = Memory::default();
        let mut drawing = Link::restored(TransactionState {
            last_issued: 1,
            open: Some(1),
            finished: false,
        });
        drawing.point_mut().connector_status = "Charging".into();
        drawing.point_mut().meter.power_w = Some(1400.0);
        track_finished(&mut memory, 100, &mut drawing);
        track_finished(&mut memory, 300, &mut drawing);
        assert!(
            !drawing.point().session_finished,
            "a car drawing power is charging"
        );
        let mut none = Link::default();
        none.point_mut().connector_status = "SuspendedEV".into();
        none.point_mut().meter.power_w = Some(0.0);
        track_finished(&mut memory, 100, &mut none);
        track_finished(&mut memory, 300, &mut none);
        assert!(!none.point().session_finished, "no open charge to finish");
    }

    #[test]
    fn battery_idle_band_ignores_small_grid_charging() {
        let mut st = State::default();
        st.battery.power_w = 100.0;
        st.pv.power_w = 0.0;
        assert_eq!(battery_grid_w(&st), 0.0);
        st.battery.power_w = 500.0;
        assert_eq!(battery_grid_w(&st), 500.0);
    }
}
