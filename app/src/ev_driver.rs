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
    Action, EvController, EvSettings, Inputs, OcppChargeMode, BATTERY_IDLE_W, CAR_IDLE_W,
};
use crate::ev_schedule::{self, Level, Schedule};
use crate::fuse;
use crate::ocpp::{self, ChargePoint};
use crate::ocpp_server::{self, Link, ServerConfig, SharedLink};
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
/// end the transaction is not stopped again each tick.
const STOP_RETRY: Duration = Duration::from_secs(30);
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
        let (decision, readings) = {
            let mut link = self.link();
            track_finished(memory, now, &mut link);
            let ctx = TickContext {
                clock: &clock,
                charge_now: charge_now_left_s > 0,
                other_charger_active,
                other_charger_manual: st.ev.manual,
                manual_start_a,
                sent_current_a: memory.sent_current_a,
            };
            let inputs = inputs_from(&config.policy, &st, now, &link, &ctx);
            (EvController.decide(&settings, &inputs), Readings::of(&link))
        };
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
            commands.extend(commands_for(decision.action, &link, memory, now, phases));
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
            if readings.charging {
                self.link()
                    .command(ocpp::trigger_message(CONNECTOR, "MeterValues"));
            }
        } else {
            for (action, _) in &commands {
                eprintln!(
                    "{} ocpp: writes are off, not sent to the charge point: {action}",
                    ocpp_server::now_rfc3339()
                );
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
    eprintln!(
        "{} ocpp: {text} local_minute={} window={}-{} mode={:?}/{:?}",
        ocpp_server::now_rfc3339(),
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
    /// Since when the car has been suspended with almost no draw in the open
    /// charge (see `track_finished`).
    suspended_since: Option<u64>,
    /// When the decision was last written to the log, and its text.
    logged_at: u64,
    logged: String,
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
    sent_current_a: Option<u32>,
}

fn inputs_from(
    policy: &PolicyConfig,
    st: &State,
    now: u64,
    link: &Link,
    ctx: &TickContext<'_>,
) -> Inputs {
    let point = link.point();
    let fuse_cfg = &policy.fuse_guard;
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
        .or(ctx.sent_current_a);
    // A charge point that reports no car (Available, Faulted, ...) blocks
    // the start; one that has not reported any state yet is trusted as of old.
    let ev_connected = matches!(
        point.connector_status.as_str(),
        "" | "Preparing" | "Charging" | "SuspendedEV" | "SuspendedEVSE" | "Finishing"
    );
    let ev_w = point.meter.power_w.unwrap_or(0.0);
    // Export surplus available to `pv_excess` mode: add the car's own draw
    // back when the meter sees it, so the car does not count against itself.
    let surplus_w = if policy.ocpp_charger.in_grid_meter {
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
        fuse_exceeded: if policy.ocpp_charger.in_grid_meter {
            fuse::overloaded(fuse_cfg, st, now)
        } else {
            overloaded_with_external_car(fuse_cfg, st, now, point)
        },
        meter_includes_ev: policy.ocpp_charger.in_grid_meter,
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
    }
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
    action: Action,
    link: &Link,
    memory: &mut Memory,
    now: u64,
    phases: u32,
) -> Vec<(String, serde_json::Value)> {
    match action {
        Action::Hold => Vec::new(),
        Action::SetCurrent { current_a } => {
            memory.sent_current_a = Some(current_a);
            vec![ocpp::set_charging_profile(
                CONNECTOR,
                current_a,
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
        Action::Stop => {
            memory.last_start = None;
            memory.sent_current_a = None;
            match link.point().transaction_id {
                Some(id) => {
                    // One stop per transaction until it is really over.
                    let repeat_due = memory.last_stop_tx != Some(id)
                        || memory
                            .last_stop
                            .is_none_or(|at| now.saturating_sub(at) >= STOP_RETRY.as_secs());
                    if !repeat_due {
                        return Vec::new();
                    }
                    memory.last_stop = Some(now);
                    memory.last_stop_tx = Some(id);
                    vec![ocpp::remote_stop(id)]
                }
                None => Vec::new(),
            }
        }
    }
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
        eprintln!(
            "{} ocpp: the car has finished its charge; the session stays open for it",
            ocpp_server::now_rfc3339()
        );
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
        let start = Action::Start { current_a: 10 };
        assert!(commands_for(start, &link, &mut memory, 0, 3).is_empty());
        assert!(commands_for(start, &link, &mut memory, 3600, 3).is_empty());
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
