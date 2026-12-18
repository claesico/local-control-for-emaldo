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
use crate::ev_control::{Action, EvController, EvSettings, Inputs};
use crate::fuse;
use crate::ocpp::{self, ChargePoint};
use crate::ocpp_server::{self, Link, ServerConfig, SharedLink};
use crate::telemetry::{now_unix, State, Store as TelemStore};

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

/// Latest decision, for the web UI.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct EvStatus {
    pub reason: String,
    pub action: String,
    /// Current last sent to the charge point, A (0 when none).
    pub sent_current_a: u32,
    pub updated_at: u64,
}

/// Shared between the control thread, the OCPP server and the web UI.
pub struct EvHub {
    pub link: SharedLink,
    /// The port the listener is on; 0 when it could not be bound.
    pub listen_port: u16,
    status: Mutex<EvStatus>,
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
        let link: SharedLink = Arc::new(Mutex::new(Link::default()));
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

    fn link(&self) -> MutexGuard<'_, Link> {
        ocpp_server::lock(&self.link)
    }

    fn tick(&self, cfg: &ConfigStore, telem: &TelemStore, memory: &mut Memory) {
        let config = cfg.get();
        let now = now_unix();
        let st = telem.current();
        let settings = settings_from(&config.policy.ocpp_charger);
        let decision = {
            let link = self.link();
            let inputs = inputs_from(&config.policy, &st, now, &link, memory.sent_current_a);
            EvController.decide(&settings, &inputs)
        };
        let label = format!(
            "{} ({})",
            action_name(decision.action),
            decision.reason.text()
        );
        if memory.last_label.as_deref() != Some(label.as_str()) {
            eprintln!(
                "{} ocpp: decision changed: {label}",
                ocpp_server::now_rfc3339()
            );
            memory.last_label = Some(label);
        }
        let commands = {
            let link = self.link();
            commands_for(
                decision.action,
                &link,
                memory,
                now,
                config.policy.ocpp_charger.phases,
            )
        };
        if !commands.is_empty() {
            let mut link = self.link();
            for command in commands {
                if !link.command(command) {
                    break;
                }
            }
        }
        // While the car draws, ask for a fresh meter reading each tick: the
        // fuse watch on an unmetered charger depends on the charge point's
        // own current, and charge points do not all sample by themselves.
        if self.link().point().transaction_id.is_some() {
            self.link()
                .command(ocpp::trigger_message(CONNECTOR, "MeterValues"));
        }
        self.set_status(EvStatus {
            reason: decision.reason.text().into(),
            action: action_name(decision.action).into(),
            sent_current_a: memory.sent_current_a.unwrap_or(0),
            updated_at: now,
        });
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
    /// The last decision logged, so a change is visible in the log.
    last_label: Option<String>,
}

fn settings_from(ev: &OcppChargerConfig) -> EvSettings {
    EvSettings {
        enabled: ev.enabled,
        paused: ev.paused,
        max_current_a: ev.max_current_a,
        phases: ev.phases,
        priority: ev.priority,
        charge_from_battery_discharge: ev.charge_from_battery_discharge,
    }
}

fn inputs_from(
    policy: &PolicyConfig,
    st: &State,
    now: u64,
    link: &Link,
    sent_current_a: Option<u32>,
) -> Inputs {
    let point = link.point();
    let fuse_cfg = &policy.fuse_guard;
    // Without the fuse watch the room is unlimited; the rest of the logic still applies.
    let fuse_room_w = if fuse_cfg.enabled {
        fuse_cfg.limit_a() * FUSE_PHASES * NOMINAL_VOLTS
    } else {
        f64::INFINITY
    };
    // The car is inside the grid import, so the house load is what remains.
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
    Inputs {
        connected: link.connected(),
        ev_connected,
        charging: point.transaction_id.is_some(),
        offered_a,
        ev_w: point.meter.power_w.unwrap_or(0.0),
        grid_w: st.grid.net_w,
        battery_w: st.battery.power_w,
        battery_grid_w: (st.battery.power_w - st.pv.power_w).max(0.0),
        fuse_room_w,
        fuse_exceeded: if policy.ocpp_charger.in_grid_meter {
            fuse::overloaded(fuse_cfg, st, now)
        } else {
            overloaded_with_external_car(fuse_cfg, st, now, point)
        },
        meter_includes_ev: policy.ocpp_charger.in_grid_meter,
        meter_ok: fuse::meter_usable(st, now),
    }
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
                CONNECTOR, current_a, phases, PROFILE_ID,
            )]
        }
        Action::Start { current_a } => {
            let retry_due = memory
                .last_start
                .is_none_or(|at| now.saturating_sub(at) >= START_RETRY.as_secs());
            if !retry_due || link.point().transaction_id.is_some() {
                return Vec::new();
            }
            memory.last_start = Some(now);
            memory.sent_current_a = Some(current_a);
            vec![
                ocpp::set_charging_profile(CONNECTOR, current_a, phases, PROFILE_ID),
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

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Hold => "hold",
        Action::Start { .. } => "start",
        Action::SetCurrent { .. } => "set_current",
        Action::Stop => "stop",
    }
}
