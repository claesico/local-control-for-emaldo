// SPDX-License-Identifier: GPL-3.0-only
//
// Decides what the car charger should do this control tick: start, stop, hold
// or change the current. Pure logic: no I/O, no clock. The caller reads the
// meters and sends the resulting OCPP commands.
//
// Rules, in the order they are checked:
//   1. Off, paused, or no charge point connected: stop or hold.
//   2. No car connected (reported by the charge point): hold instead of
//      retrying a remote start the charge point cannot fulfil.
//   3. No fresh meter reading, or a phase over its fuse limit while the car's
//      own phase currents are unknown: stop at once. These are safeguards: no
//      later rule overrides them. With the car's phase currents known, an
//      overload is handled by rule 7: the car is cut back by what the phase is over.
//   4. A charge the car has finished stays open, and rules 5 and 6 are skipped.
//      The car gets power whenever it asks (a preheat, say), regardless of
//      price and battery. Rules 3 and 7 still apply.
//   5. The battery is discharging (beyond the 0.2 A idle band) and "charge EV
//      from battery" is not ticked: stop, so the battery does not feed the car.
//   6. "Charge now" is not running and the night schedule does not allow
//      charging at this time and price: stop or wait (see `ev_schedule`).
//      "Charge now" skips this rule, not the ones above.
//   7. Otherwise the car gets the grid room left under the main fuse limit,
//      capped at the maximal current and at the room on each phase the car uses
//      (the "phase cap"). With priority "battery", the battery's grid charging
//      is served first; with priority "EV", the car is served first and the fuse
//      guard cuts the battery back to what is left. Below the minimal current
//      the charge is paused (limit 0, the session stays open) and continues
//      when room returns.
//   8. A charge point that has offered no current for a long time while a
//      charge is wanted is restarted (the caller limits how often).
//
// A new current: lower at once, higher only by `RAISE_STEP_A` and not more often
// than `RAISE_EVERY_S`. Every change makes the charger flicker, so a swing of
// the house load or a passing cloud must not become a stream of commands. A
// start waits `RESTART_DWELL_S` after a stop. (Ported from @klaparp.)

use crate::ev_schedule::{self, Gate, Level, OutsideMode, Schedule, ScheduleMode};

/// Lowest current a car is charged at (IEC 61851 / OCPP practice), A.
pub const MIN_CURRENT_A: u32 = 6;
/// Highest current the settings allow, A (single-phase or 3 x 32 A wallboxes).
pub const MAX_CURRENT_A: u32 = 32;
/// Battery power inside this band, W either way, is idle: neither charging nor
/// discharging. It is 0.2 A on the scale the screens use (690 W per A, 3 x 230 V).
/// The battery idles at about 70 W, which is inside the band, so a small drain
/// must not stop the car.
pub const BATTERY_IDLE_W: f64 = 0.2 * 690.0;
/// A car drawing less than this, W, has stopped taking power. A charge the car
/// has finished is recognised by this together with the charge point's status.
pub const CAR_IDLE_W: f64 = 100.0;
/// Nominal phase voltage, V (the fuse guard uses the same 230 V).
const NOMINAL_VOLTS: f64 = 230.0;
/// A start waits this long, s, after a stop was sent. A stop and a start four
/// seconds apart (after a one-tick fuse overload) can leave a charger offering
/// no current for hours; a car and charger need a moment to settle after a stop.
pub const RESTART_DWELL_S: u64 = 120;
/// A higher current is sent only when it is at least this much, A, above the one in force.
pub const RAISE_STEP_A: u32 = 2;
/// A higher current is sent at most this often, s. Lowering is never held back.
pub const RAISE_EVERY_S: u64 = 60;
/// A charge point that offers no current this long, s, while a charge is wanted
/// counts as stalled (one slow start took 9 min 14 s to begin drawing).
pub const STALL_AFTER_S: u64 = 15 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// The battery's grid charging is served first; the car gets the rest.
    Battery,
    /// The car is served first; the battery's charging is cut to make room.
    Ev,
}

/// When the external OCPP charger starts on its own (matching the built-in
/// gun's manual / pv_excess / cheapest / scheduled modes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcppChargeMode {
    /// Night window and 24 h price-level rules (`ev_schedule`).
    #[default]
    Schedule,
    /// Only from export surplus, never buying grid power for the car.
    PvExcess,
    /// The cheapest hours before the ready-by time cover the energy target.
    Cheapest,
    /// Charge whenever a car is plugged in, whatever the price: the charge
    /// point announces the plug-in (OCPP StatusNotification) and the driver
    /// remote-starts on its next tick.
    Direct,
    /// Only when started by hand (Start button or Charge now).
    Manual,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EvSettings {
    /// The charger is used at all.
    pub enabled: bool,
    /// Paused by the user: the car is held at zero until resumed.
    pub paused: bool,
    /// Highest current the car may draw ("charge speed"), A.
    pub max_current_a: u32,
    /// Phases the car charges on (1 or 3).
    pub phases: u32,
    pub priority: Priority,
    /// Allow the car to charge while the battery is discharging.
    pub charge_from_battery_discharge: bool,
    /// Lowest current the car is charged at, A; below it the car waits.
    pub min_current_a: u32,
    /// The night window and the price rules (see `ev_schedule`).
    pub schedule: Schedule,
    /// When to start automatically.
    pub mode: OcppChargeMode,
    /// `cheapest` mode: be ready (target delivered) by this local time,
    /// "HH:MM". Empty = no deadline (charge the cheapest hours greedily).
    pub ready_by: String,
    /// `cheapest` mode: kWh to deliver to the car by `ready_by`; 0 = none.
    pub target_kwh: f64,
}

impl Default for EvSettings {
    fn default() -> Self {
        EvSettings {
            enabled: false,
            paused: false,
            max_current_a: 16,
            phases: 3,
            priority: Priority::Battery,
            charge_from_battery_discharge: false,
            min_current_a: MIN_CURRENT_A,
            schedule: Schedule {
                start_min: 23 * 60,
                end_min: 6 * 60,
                mode: ScheduleMode::FollowSchedule,
                outside: OutsideMode::NotHigh,
            },
            mode: OcppChargeMode::Schedule,
            ready_by: String::new(),
            target_kwh: 0.0,
        }
    }
}

/// What the controller sees this tick.
#[derive(Clone, Debug, PartialEq)]
pub struct Inputs {
    pub connected: bool,
    /// The charge point reports a state a car can charge in — or has not
    /// reported any state yet. An explicit "no car" state (Available,
    /// Faulted, Unavailable, Unknown) blocks remote starts: retrying a start
    /// the charge point cannot fulfil only makes it signal every retry.
    pub ev_connected: bool,
    /// The car is charging (a transaction is running).
    pub charging: bool,
    /// Current limit the charge point reports it is offering, A (None if unknown).
    pub offered_a: Option<u32>,
    /// Car power measured now, W.
    pub ev_w: f64,
    /// True when the grid meter sees the car (the car is wired behind it).
    /// False for a charger on a separate metering point: the meter reading
    /// then does not contain the car's power, and removing it would make
    /// the house look smaller than it is.
    pub meter_includes_ev: bool,
    /// Grid import as measured at the main meter, all phases, W (negative = export).
    pub grid_w: f64,
    /// Battery power, W: positive = charging, negative = discharging.
    pub battery_w: f64,
    /// Battery charging taken from the grid, W (PV charging does not count).
    pub battery_grid_w: f64,
    /// Grid import the main fuses allow in total, W.
    pub fuse_room_w: f64,
    /// A phase is over its fuse limit right now.
    pub fuse_exceeded: bool,
    /// The main meter reading is fresh and usable. Without it, no charging.
    pub meter_ok: bool,
    /// Local minute of the day, 0..1439.
    pub minute: u32,
    /// Price level of the current quarter-hour.
    pub price_level: Level,
    /// Now (unix, s) and the tariff-adjusted price slots ahead, for the
    /// `cheapest` mode's target plan.
    pub now_unix: u64,
    pub prices: Vec<crate::telemetry::PriceSlot>,
    /// "Charge now" is running: the schedule and prices are not checked.
    pub charge_now: bool,
    /// The car has finished its charge in the open transaction: it stopped
    /// drawing and the charge stays open for it (see rule 4 in the module comment).
    pub finished: bool,
    /// Export surplus available to the car in `pv_excess` mode, W (the car's
    /// own draw already added back so it does not count against itself).
    pub surplus_w: f64,
    /// The built-in gun is running and `hardware.ev_allow_both` is off.
    pub other_charger_active: bool,
    /// That built-in session was started manually (not an auto mode).
    pub other_charger_manual: bool,
    /// Operator pressed Start in `manual` mode, with this per-phase limit, A.
    pub manual_start_a: Option<u32>,
    /// Highest car current, A, that keeps every phase the car uses under the
    /// fuse limit given the house load on it now (see `phase_cap_a`). None
    /// when it cannot be known.
    pub phase_cap_a: Option<u32>,
    /// Current last sent to the charge point, A; None when none is in force.
    pub sent_a: Option<u32>,
    /// Seconds since a charging profile was last sent.
    pub since_sent_s: u64,
    /// A stop was sent less than `RESTART_DWELL_S` ago.
    pub settling: bool,
    /// Seconds the charge point has offered no current while a charge is open
    /// and a current was sent; 0 when it does offer current.
    pub stalled_s: u64,
    /// A stalled session may be restarted now (the caller limits the tries).
    pub stall_restart_ok: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Leave the charge point as it is.
    Hold,
    /// Start a charge at `current_a`.
    Start { current_a: u32 },
    /// Change the limit of a running charge to `current_a`.
    SetCurrent { current_a: u32 },
    /// Pause the running charge: limit 0, the session stays open. The charge
    /// continues with a new limit when there is room. Unlike `Stop`, no new
    /// start is needed.
    Pause,
    /// End the running charge.
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decision {
    pub action: Action,
    /// Why, for the user interface.
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Disabled,
    Paused,
    NotConnected,
    NoCar,
    NoMeter,
    FuseExceeded,
    BatteryDischarging,
    /// The night schedule or the price rule does not allow charging now.
    Schedule(Gate),
    /// `cheapest` mode: the current slot is not among the cheapest that
    /// cover the target before the ready-by time.
    CheapestWait,
    /// Less room under the main fuse than the minimal current needs.
    NoRoom,
    /// Charging, with the current set by the room under the main fuse.
    Charging,
    /// "Charge now" is running.
    ChargeNow,
    /// The car has finished its charge; the session is kept open for it.
    Finished,
    /// The car is drawing power in a finished charge: it is delivered regardless of
    /// the schedule, the price and the battery.
    CarRequest,
    /// `manual` mode: waiting for the operator to press Start or Charge now.
    Manual,
    /// `pv_excess` mode: waiting for enough export surplus.
    PvSurplusWait,
    /// The built-in charger is running and simultaneous charging is off.
    OtherChargerActive,
    /// A stop was sent a moment ago: the start waits (see `RESTART_DWELL_S`).
    Settling,
    /// The charge point has offered no current for too long: the session is restarted.
    Stalled,
    /// The charge point offers no current and no restart is due now.
    NotDelivering,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Reason::Disabled => "Charger is off",
            Reason::Paused => "Charging is paused",
            Reason::NotConnected => "No charger connected",
            Reason::NoCar => "No car connected",
            Reason::NoMeter => "No fresh grid meter reading: charging stopped",
            Reason::FuseExceeded => "Main fuse limit reached: charging stopped",
            Reason::BatteryDischarging => "Battery is supplying the house: charging waits",
            Reason::Schedule(gate) => gate.text(),
            Reason::CheapestWait => {
                "Cheapest hours: waiting for one of the cheap slots before the ready-by time"
            }
            Reason::NoRoom => "Not enough room under the main fuse for the minimal car current",
            Reason::Charging => "Charging",
            Reason::ChargeNow => "Charge now: charging, ignoring schedule and prices",
            Reason::Finished => "Charge complete: waiting for the car to draw power",
            Reason::CarRequest => {
                "The car is drawing power: charging regardless of price and battery"
            }
            Reason::Manual => "Manual mode: press Start or Charge now",
            Reason::PvSurplusWait => "Waiting for enough solar/export surplus",
            Reason::OtherChargerActive => "Built-in EV charger is charging: waiting",
            Reason::Settling => "Waiting a moment after a stop before starting again",
            Reason::Stalled => "The charger offers no current: restarting the session",
            Reason::NotDelivering => "The charger offers no current: the car is not charging",
        }
    }
}

/// The decision is a pure function of the settings and this tick's inputs;
/// the state a charge needs (whether it runs) comes in through `Inputs`.
#[derive(Debug, Default)]
pub struct EvController;

impl EvController {
    pub fn decide(&self, settings: &EvSettings, inputs: &Inputs) -> Decision {
        let stop = |reason| Decision {
            action: Action::Stop,
            reason,
        };
        let hold = |reason| Decision {
            action: Action::Hold,
            reason,
        };

        if !settings.enabled {
            return if inputs.charging {
                stop(Reason::Disabled)
            } else {
                hold(Reason::Disabled)
            };
        }
        if settings.paused {
            return if inputs.charging {
                stop(Reason::Paused)
            } else {
                hold(Reason::Paused)
            };
        }
        if !inputs.connected {
            return hold(Reason::NotConnected);
        }
        if !inputs.ev_connected {
            // The charge point says no car can charge right now. Holding beats
            // retrying a start it cannot fulfil every START_RETRY.
            return if inputs.charging {
                hold(Reason::Charging)
            } else {
                hold(Reason::NoCar)
            };
        }
        if !inputs.meter_ok {
            return if inputs.charging {
                stop(Reason::NoMeter)
            } else {
                hold(Reason::NoMeter)
            };
        }
        // Without the car's own phase currents the car cannot be cut back by
        // what the phase is over, so the safe answer is to stop. With them,
        // the phase cap below lowers the current (or pauses the charge); a
        // phase the car does not use caps nothing.
        if inputs.fuse_exceeded && inputs.phase_cap_a.is_none() {
            return stop(Reason::FuseExceeded);
        }
        // Single-charger-at-a-time: an active built-in session blocks the OCPP
        // charger, except when OCPP "Charge now" preempts a built-in auto session.
        if inputs.other_charger_active && !(inputs.charge_now && !inputs.other_charger_manual) {
            let reason = Reason::OtherChargerActive;
            return if inputs.charging {
                stop(reason)
            } else {
                hold(reason)
            };
        }
        let phases_w = f64::from(settings.phases) * NOMINAL_VOLTS;
        let floor_a = settings.min_current_a.max(MIN_CURRENT_A);
        // A finished charge is kept open, so the schedule, the price and the
        // battery rules must not end it: a car that asks for power later gets it.
        let reason = if inputs.charging && inputs.finished {
            if inputs.ev_w >= CAR_IDLE_W {
                Reason::CarRequest
            } else {
                Reason::Finished
            }
        } else {
            if inputs.battery_w < -BATTERY_IDLE_W && !settings.charge_from_battery_discharge {
                return if inputs.charging {
                    stop(Reason::BatteryDischarging)
                } else {
                    hold(Reason::BatteryDischarging)
                };
            }
            // "Charge now" lifts the mode's start rule, schedule and price rule.
            if inputs.charge_now {
                Reason::ChargeNow
            } else {
                match settings.mode {
                    OcppChargeMode::Schedule => {
                        let gate = ev_schedule::gate(
                            &settings.schedule,
                            inputs.minute,
                            inputs.price_level,
                        );
                        if !gate.allowed() {
                            let reason = Reason::Schedule(gate);
                            return if inputs.charging {
                                stop(reason)
                            } else {
                                hold(reason)
                            };
                        }
                        Reason::Charging
                    }
                    OcppChargeMode::Cheapest => {
                        // Same plan as the built-in gun's cheapest mode: the
                        // cheapest slots before the ready-by time must cover
                        // the target, and only a slot at or below the price
                        // threshold charges now.
                        let watts_per_amp = phases_w;
                        let amps = settings.max_current_a.max(floor_a);
                        let allowed = ev_schedule::cheapest_should_charge(
                            inputs.now_unix,
                            inputs.minute * 60,
                            &settings.ready_by,
                            settings.target_kwh,
                            amps as u8,
                            &inputs.prices,
                            watts_per_amp,
                        );
                        if !allowed {
                            let reason = Reason::CheapestWait;
                            return if inputs.charging {
                                stop(reason)
                            } else {
                                hold(reason)
                            };
                        }
                        Reason::Charging
                    }
                    OcppChargeMode::Direct => {
                        // No condition of its own: the plug-in push is the
                        // start trigger. The fuse, meter and battery rules
                        // above still apply.
                        Reason::Charging
                    }
                    OcppChargeMode::Manual => {
                        if inputs.manual_start_a.is_none() && !inputs.charging {
                            return hold(Reason::Manual);
                        }
                        Reason::Charging
                    }
                    OcppChargeMode::PvExcess => {
                        let surplus_a = (inputs.surplus_w / phases_w).floor() as u32;
                        if surplus_a < floor_a {
                            if !inputs.charging {
                                return hold(Reason::PvSurplusWait);
                            }
                            // Pause rather than stop on a passing cloud: a stop
                            // and immediate restart can wedge a charger at 0 A.
                            let paused = inputs.sent_a.or(inputs.offered_a) == Some(0);
                            return Decision {
                                action: if paused { Action::Hold } else { Action::Pause },
                                reason: Reason::PvSurplusWait,
                            };
                        }
                        Reason::Charging
                    }
                }
            }
        };

        let budget_w = room_for_car(settings, inputs);
        let mut cap_w = f64::from(settings.max_current_a) * phases_w;
        if settings.mode == OcppChargeMode::Manual && !inputs.charge_now {
            if let Some(a) = inputs.manual_start_a {
                cap_w = cap_w.min(f64::from(a) * phases_w);
            }
        }
        let room_a = (budget_w.min(cap_w).max(0.0) / phases_w).floor() as u32;
        // The room is counted in total watts; the fuses are per phase, so a
        // car on the busiest phase is also held to what that phase has left.
        let mut target_a = inputs.phase_cap_a.map_or(room_a, |cap| room_a.min(cap));
        if settings.mode == OcppChargeMode::PvExcess
            && !inputs.charge_now
            && !(inputs.charging && inputs.finished)
        {
            target_a = target_a.min((inputs.surplus_w / phases_w).floor() as u32);
        }

        // The limit in force: what was sent, else what the charge point reports.
        // A remembered 0 A pause only counts while the charge point actually
        // offers 0 A and draws no power: Zaptec answers "Accepted" to a 0 A
        // TxDefaultProfile yet restores the previous limit within a second.
        let in_force = match (inputs.sent_a, inputs.offered_a) {
            (Some(0), Some(offered)) if offered > 0 => Some(offered),
            (Some(0), None) if inputs.ev_w >= CAR_IDLE_W => None,
            (sent, offered) => sent.or(offered),
        };
        if target_a < floor_a {
            let reason = if settings.mode == OcppChargeMode::PvExcess && !inputs.charge_now {
                Reason::PvSurplusWait
            } else {
                Reason::NoRoom
            };
            if !inputs.charging {
                return hold(reason);
            }
            // Pause, do not end the session: a stop and a start in quick
            // succession is what left chargers stuck at 0 A offered.
            let paused = in_force == Some(0);
            return Decision {
                action: if paused { Action::Hold } else { Action::Pause },
                reason,
            };
        }
        if inputs.charging && !inputs.finished && inputs.stalled_s >= STALL_AFTER_S {
            return if inputs.stall_restart_ok {
                stop(Reason::Stalled)
            } else {
                hold(Reason::NotDelivering)
            };
        }
        if !inputs.charging {
            if inputs.settling {
                return hold(Reason::Settling);
            }
            return Decision {
                action: Action::Start {
                    current_a: target_a,
                },
                reason,
            };
        }
        let action = match in_force {
            Some(now_a) if target_a == now_a => Action::Hold,
            // Lower at once: this is what keeps a phase under its fuse limit.
            Some(now_a) if target_a < now_a => Action::SetCurrent {
                current_a: target_a,
            },
            // Higher only by a clear step and not too often, so swings of the
            // house load or PV are not sent on to the charger. A paused charge
            // (limit 0) resumes this way too.
            Some(now_a) => {
                if target_a >= now_a + RAISE_STEP_A && inputs.since_sent_s >= RAISE_EVERY_S {
                    Action::SetCurrent {
                        current_a: target_a,
                    }
                } else {
                    Action::Hold
                }
            }
            None => Action::SetCurrent {
                current_a: target_a,
            },
        };
        Decision { action, reason }
    }
}

/// The highest car current, A, that keeps every phase the car uses under
/// `limit_a`, given the house load on it now. When `meter_includes_ev` is
/// true, the house current on a phase is the grid meter's current there minus
/// the car's own (a phase that exports carries no house load); when the
/// charger is in front of the meter, the meter never sees the car, so its
/// reading is already the house load. A phase the car does not use caps
/// nothing. None when the car draws power behind the meter without reporting
/// its own phase currents (its own current would count as house load).
///
/// An overload is cut back by exactly what the phase is over: the cap is the
/// car's current minus the excess. (Ported from @klaparp, with front-of-meter
/// wiring support.)
pub fn phase_cap_a(
    limit_a: f64,
    grid_a: [f64; 3],
    grid_w: [i32; 3],
    car_a: [Option<f64>; 3],
    car_phases: [bool; 3],
    car_charging: bool,
    meter_includes_ev: bool,
) -> Option<u32> {
    if meter_includes_ev && car_charging && car_a.iter().all(Option::is_none) {
        return None;
    }
    // No phase seen yet: assume the car may use all three.
    let uses = |i: usize| car_phases[i] || car_phases.iter().all(|used| !used);
    let room = (0..3)
        .filter(|i| uses(*i))
        .map(|i| {
            let house = if grid_w[i] <= 0 {
                // Exporting (or zero) on this phase: no house import to count.
                0.0
            } else if !meter_includes_ev {
                grid_a[i].max(0.0)
            } else {
                (grid_a[i] - car_a[i].unwrap_or(0.0)).max(0.0)
            };
            limit_a - house
        })
        .fold(f64::INFINITY, f64::min);
    Some(room.floor().max(0.0) as u32)
}

/// Grid power left for the car, W. The car's own draw is taken out of the
/// grid import first, so the car does not count against itself.
fn room_for_car(settings: &EvSettings, inputs: &Inputs) -> f64 {
    // The car's own draw is taken out of the grid import first, but only
    // when the meter actually sees the car: with the charger on a separate
    // metering point the import already excludes it.
    let house_w = if inputs.meter_includes_ev {
        inputs.grid_w - inputs.ev_w
    } else {
        inputs.grid_w
    };
    let room = match settings.priority {
        Priority::Battery => inputs.fuse_room_w - house_w - inputs.battery_grid_w,
        Priority::Ev => inputs.fuse_room_w - house_w,
    };
    room.max(0.0)
}

/// Warn when both chargers may run at once on a household fuse that is unset
/// or smaller than the two chargers' combined maximum per-phase current.
pub fn dual_charger_warning(cfg: &crate::config::Config) -> Option<String> {
    let hw = &cfg.hardware;
    let oc = &cfg.policy.ocpp_charger;
    if !(hw.ev_enabled && oc.enabled && hw.ev_allow_both) {
        return None;
    }
    let gun_max = if hw.ev_max_current_a > 0 {
        hw.ev_max_current_a.min(16)
    } else {
        16
    };
    let ocpp_max = oc.max_current_a;
    let sum = gun_max + ocpp_max;
    let gun_fuse = hw.ev_grid_fuse_a;
    let sys_fuse = cfg.policy.fuse_guard.main_fuse_a;
    if gun_fuse == 0 && sys_fuse == 0 {
        return Some(
            "Both chargers may run at the same time, but no household main fuse is set. \
             Set your main fuse (A) in EV charger settings so both chargers are limited safely."
                .into(),
        );
    }
    let fuse = if gun_fuse > 0 { gun_fuse } else { sys_fuse };
    if fuse < sum {
        return Some(format!(
            "Both chargers may draw up to {sum} A per phase together (built-in {gun_max} A + OCPP {ocpp_max} A), \
             which is above your {fuse} A household fuse. The fuse guard will throttle or pause them when household load is high."
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> Inputs {
        Inputs {
            connected: true,
            ev_connected: true,
            charging: false,
            offered_a: None,
            ev_w: 0.0,
            meter_includes_ev: true,
            grid_w: 2000.0,
            battery_w: 0.0,
            battery_grid_w: 0.0,
            fuse_room_w: 11040.0, // 16 A x 3 x 230 V
            fuse_exceeded: false,
            meter_ok: true,
            minute: 12 * 60,
            price_level: Level::Normal,
            now_unix: 0,
            prices: Vec::new(),
            charge_now: false,
            finished: false,
            surplus_w: 0.0,
            other_charger_active: false,
            other_charger_manual: false,
            manual_start_a: None,
            phase_cap_a: None,
            sent_a: None,
            since_sent_s: 3600,
            settling: false,
            stalled_s: 0,
            stall_restart_ok: true,
        }
    }

    fn on() -> EvSettings {
        EvSettings {
            enabled: true,
            ..EvSettings::default()
        }
    }

    #[test]
    fn a_zero_pause_ignored_by_the_charger_is_not_held() {
        let mut i = inputs();
        i.charging = true;
        i.sent_a = Some(0);
        i.offered_a = Some(10);
        i.phase_cap_a = Some(4);
        i.ev_w = 6500.0;
        assert_eq!(
            EvController.decide(&on(), &i).action,
            Action::Pause,
            "wallbox still offers 10 A and draws 6.5 kW: must not hold as if paused"
        );
        // Once the wallbox actually offers 0 A and draws nothing, hold.
        i.offered_a = Some(0);
        i.ev_w = 0.0;
        assert_eq!(EvController.decide(&on(), &i).action, Action::Hold);
    }

    /// Settings with a night window 23:00-06:00 and the given rules.
    fn scheduled(mode: ScheduleMode, outside: OutsideMode) -> EvSettings {
        EvSettings {
            schedule: Schedule {
                start_min: 23 * 60,
                end_min: 6 * 60,
                mode,
                outside,
            },
            ..on()
        }
    }

    fn at_night(price_level: Level) -> Inputs {
        Inputs {
            minute: 2 * 60,
            price_level,
            ..inputs()
        }
    }

    fn by_day(price_level: Level) -> Inputs {
        Inputs {
            minute: 14 * 60,
            price_level,
            ..inputs()
        }
    }

    #[test]
    fn off_stops_a_running_charge_and_holds_an_idle_one() {
        let ctl = EvController;
        let running = Inputs {
            charging: true,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&EvSettings::default(), &running).action,
            Action::Stop
        );
        assert_eq!(
            ctl.decide(&EvSettings::default(), &inputs()).action,
            Action::Hold
        );
    }

    #[test]
    fn pause_stops_the_car_until_resumed() {
        let ctl = EvController;
        let paused = EvSettings {
            paused: true,
            ..on()
        };
        let running = Inputs {
            charging: true,
            ..inputs()
        };
        let d = ctl.decide(&paused, &running);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::Paused);
        // Paused and idle: nothing to send, and no start.
        assert_eq!(ctl.decide(&paused, &inputs()).action, Action::Hold);
        // Resumed: the same room starts the charge again.
        let d = ctl.decide(&on(), &inputs());
        assert!(matches!(d.action, Action::Start { .. }));
    }

    #[test]
    fn no_charge_point_means_no_commands() {
        let ctl = EvController;
        let gone = Inputs {
            connected: false,
            charging: true,
            ..inputs()
        };
        assert_eq!(ctl.decide(&on(), &gone).action, Action::Hold);
    }

    #[test]
    fn a_charge_point_without_a_car_is_not_asked_to_start() {
        let ctl = EvController;
        // Room is plenty, but the charge point reports no car: holding beats
        // a remote start it cannot fulfil — and the signal it makes per retry.
        let no_car = Inputs {
            ev_connected: false,
            ..inputs()
        };
        let d = ctl.decide(&on(), &no_car);
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::NoCar);
        // A transaction that runs regardless of the reported state is left be.
        let running = Inputs {
            ev_connected: false,
            charging: true,
            offered_a: Some(13),
            ..inputs()
        };
        assert_eq!(ctl.decide(&on(), &running).action, Action::Hold);
        // With a car the same inputs start the charge.
        assert!(matches!(
            ctl.decide(&on(), &inputs()).action,
            Action::Start { .. }
        ));
    }

    #[test]
    fn a_stale_meter_stops_the_car() {
        let ctl = EvController;
        let blind = Inputs {
            charging: true,
            meter_ok: false,
            ..inputs()
        };
        let d = ctl.decide(&on(), &blind);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::NoMeter);
    }

    #[test]
    fn fuse_limit_stops_at_once() {
        let ctl = EvController;
        let over = Inputs {
            charging: true,
            fuse_exceeded: true,
            ..inputs()
        };
        let d = ctl.decide(&on(), &over);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::FuseExceeded);
    }

    #[test]
    fn a_small_battery_drain_is_idle_not_discharging() {
        let ctl = EvController;
        // The battery idles at about 70 W: inside the 0.2 A band, so the car charges.
        let idle = Inputs {
            battery_w: -70.0,
            ..inputs()
        };
        assert!(matches!(
            ctl.decide(&on(), &idle).action,
            Action::Start { .. }
        ));
        // Just outside the band (0.2 A = 138 W) the battery counts as discharging.
        let outside = Inputs {
            battery_w: -BATTERY_IDLE_W - 1.0,
            charging: true,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&on(), &outside).reason,
            Reason::BatteryDischarging
        );
    }

    #[test]
    fn battery_discharge_pauses_the_car_unless_allowed() {
        let ctl = EvController;
        let discharging = Inputs {
            battery_w: -800.0,
            charging: true,
            ..inputs()
        };
        let d = ctl.decide(&on(), &discharging);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::BatteryDischarging);
        let allowed = EvSettings {
            charge_from_battery_discharge: true,
            ..on()
        };
        assert!(!matches!(
            ctl.decide(&allowed, &discharging).action,
            Action::Stop
        ));
    }

    #[test]
    fn cheap_only_at_night_waits_for_a_low_price() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        let d = ctl.decide(&s, &at_night(Level::Normal));
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::Schedule(Gate::NotCheap));
        let d = ctl.decide(&s, &at_night(Level::Low));
        assert!(matches!(d.action, Action::Start { .. }));
    }

    #[test]
    fn a_running_charge_stops_when_the_price_rule_closes() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::AvoidHigh, OutsideMode::Off);
        let running = Inputs {
            charging: true,
            offered_a: Some(16),
            ..at_night(Level::High)
        };
        let d = ctl.decide(&s, &running);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::Schedule(Gate::HighPrice));
    }

    #[test]
    fn outside_the_window_the_outside_rule_applies() {
        let ctl = EvController;
        let off = scheduled(ScheduleMode::FollowSchedule, OutsideMode::Off);
        assert_eq!(ctl.decide(&off, &by_day(Level::Low)).action, Action::Hold);
        let low = scheduled(ScheduleMode::FollowSchedule, OutsideMode::Low);
        assert_eq!(
            ctl.decide(&low, &by_day(Level::Normal)).reason,
            Reason::Schedule(Gate::OutsideNotLow)
        );
        assert!(matches!(
            ctl.decide(&low, &by_day(Level::Low)).action,
            Action::Start { .. }
        ));
    }

    #[test]
    fn charge_now_skips_the_schedule_and_the_price_rule() {
        let ctl = EvController;
        let off = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        let now = Inputs {
            charge_now: true,
            ..by_day(Level::High)
        };
        let d = ctl.decide(&off, &now);
        assert!(matches!(d.action, Action::Start { .. }));
        assert_eq!(d.reason, Reason::ChargeNow);
    }

    #[test]
    fn charge_now_keeps_the_fuse_meter_and_discharge_rules() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        let over = Inputs {
            charge_now: true,
            charging: true,
            fuse_exceeded: true,
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &over).action, Action::Stop);
        let blind = Inputs {
            charge_now: true,
            charging: true,
            meter_ok: false,
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &blind).reason, Reason::NoMeter);
        let discharging = Inputs {
            charge_now: true,
            battery_w: -800.0,
            ..by_day(Level::High)
        };
        assert_eq!(
            ctl.decide(&s, &discharging).reason,
            Reason::BatteryDischarging
        );
    }

    #[test]
    fn the_car_is_charged_between_the_minimal_and_maximal_current() {
        let ctl = EvController;
        // Room 6040 W is 8 A: above the minimal 6 A, so it is used as it is.
        let min6 = EvSettings {
            min_current_a: 6,
            ..on()
        };
        let busy = Inputs {
            battery_grid_w: 3000.0,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&min6, &busy).action,
            Action::Start { current_a: 8 }
        );
        // The same room is below a minimal 10 A: the car waits.
        let min10 = EvSettings {
            min_current_a: 10,
            ..on()
        };
        let d = ctl.decide(&min10, &busy);
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::NoRoom);
        // A room above the maximal 12 A is held to 12 A.
        let max12 = EvSettings {
            max_current_a: 12,
            min_current_a: 10,
            ..on()
        };
        assert_eq!(
            ctl.decide(&max12, &inputs()).action,
            Action::Start { current_a: 12 }
        );
    }

    #[test]
    fn a_running_charge_is_paused_when_the_room_falls_below_the_minimum() {
        let ctl = EvController;
        let min10 = EvSettings {
            min_current_a: 10,
            ..on()
        };
        let squeezed = Inputs {
            charging: true,
            offered_a: Some(12),
            battery_grid_w: 3000.0,
            ..inputs()
        };
        let d = ctl.decide(&min10, &squeezed);
        assert_eq!(
            d.action,
            Action::Pause,
            "the session stays open; a stop and a restart is what stalled it"
        );
        assert_eq!(d.reason, Reason::NoRoom);
        // Already paused (wallbox also reports 0 A offered): nothing more is sent.
        let paused = Inputs {
            sent_a: Some(0),
            offered_a: Some(0),
            ..squeezed
        };
        assert_eq!(ctl.decide(&min10, &paused).action, Action::Hold);
    }

    #[test]
    fn a_finished_charge_is_kept_open_when_the_schedule_closes() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        let finished = Inputs {
            charging: true,
            finished: true,
            offered_a: Some(13),
            ..by_day(Level::High)
        };
        let d = ctl.decide(&s, &finished);
        assert_eq!(
            d.action,
            Action::Hold,
            "no stop: the session stays open for the car"
        );
        assert_eq!(d.reason, Reason::Finished);
    }

    #[test]
    fn a_finished_charge_ignores_the_price_and_the_battery_discharge() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::AvoidHigh, OutsideMode::Off);
        let finished = Inputs {
            charging: true,
            finished: true,
            offered_a: Some(13),
            battery_w: -800.0,
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &finished).action, Action::Hold);
        assert_eq!(ctl.decide(&s, &finished).reason, Reason::Finished);
    }

    #[test]
    fn a_car_that_draws_in_a_finished_charge_gets_the_room_current() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        // The car asks for a preheat (1.4 kW) while the limit is 6 A; the room is 13 A.
        let asking = Inputs {
            charging: true,
            finished: true,
            offered_a: Some(6),
            ev_w: 1400.0,
            grid_w: 3400.0,
            ..by_day(Level::High)
        };
        let d = ctl.decide(&s, &asking);
        assert_eq!(d.action, Action::SetCurrent { current_a: 13 });
        assert_eq!(d.reason, Reason::CarRequest);
    }

    #[test]
    fn the_fuse_meter_and_room_rules_still_apply_to_a_finished_charge() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::FollowSchedule, OutsideMode::NotHigh);
        let finished = Inputs {
            charging: true,
            finished: true,
            ..by_day(Level::Low)
        };
        let over = Inputs {
            fuse_exceeded: true,
            ..finished.clone()
        };
        assert_eq!(ctl.decide(&s, &over).reason, Reason::FuseExceeded);
        let blind = Inputs {
            meter_ok: false,
            ..finished.clone()
        };
        assert_eq!(ctl.decide(&s, &blind).reason, Reason::NoMeter);
        // 2 kW of house load on a 16 A main fuse leaves no room for the minimal 6 A.
        let tight = Inputs {
            fuse_room_w: 2000.0,
            ..finished.clone()
        };
        let d = ctl.decide(&s, &tight);
        assert_eq!(d.action, Action::Pause);
        assert_eq!(d.reason, Reason::NoRoom);
    }

    #[test]
    fn pause_and_off_still_stop_a_finished_charge() {
        let ctl = EvController;
        let finished = Inputs {
            charging: true,
            finished: true,
            ..by_day(Level::Low)
        };
        let paused = EvSettings {
            paused: true,
            ..on()
        };
        assert_eq!(ctl.decide(&paused, &finished).action, Action::Stop);
        let off = EvSettings {
            enabled: false,
            ..on()
        };
        assert_eq!(ctl.decide(&off, &finished).action, Action::Stop);
    }

    #[test]
    fn an_unfinished_charge_still_stops_when_the_schedule_closes() {
        let ctl = EvController;
        let s = scheduled(ScheduleMode::CheapOnly, OutsideMode::Off);
        let running = Inputs {
            charging: true,
            finished: false,
            offered_a: Some(13),
            ..by_day(Level::High)
        };
        let d = ctl.decide(&s, &running);
        assert_eq!(d.action, Action::Stop);
        assert!(matches!(d.reason, Reason::Schedule(_)));
    }

    #[test]
    fn battery_priority_gives_the_car_what_the_battery_leaves() {
        let ctl = EvController;
        // Room 11040 W, house 2000 W, battery charging from the grid 3000 W:
        // 6040 W left, which is 8 A on 3 x 230 V.
        let busy = Inputs {
            battery_grid_w: 3000.0,
            ..inputs()
        };
        let d = ctl.decide(&on(), &busy);
        assert_eq!(d.action, Action::Start { current_a: 8 });
    }

    #[test]
    fn ev_priority_takes_room_first_and_reserves_it() {
        let ctl = EvController;
        let ev_first = EvSettings {
            priority: Priority::Ev,
            ..on()
        };
        let busy = Inputs {
            battery_grid_w: 3000.0,
            ..inputs()
        };
        let d = ctl.decide(&ev_first, &busy);
        // Room 9040 W: 13 A. The battery's share is cut by the fuse guard once
        // the car draws, since the guard measures the car on the main meter.
        assert_eq!(d.action, Action::Start { current_a: 13 });
    }

    #[test]
    fn a_car_outside_the_grid_meter_does_not_make_the_house_negative() {
        let ctl = EvController;
        // The meter sees only the house (2000 W); the car (3000 W) is on a
        // separate metering point. Room is 11040 - 2000 = 9040 W: 13 A. The
        // metered wiring would wrongly see a house of -1000 W and grant the
        // car its full configured speed (16 A).
        let outside = Inputs {
            ev_w: 3000.0,
            meter_includes_ev: false,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&on(), &outside).action,
            Action::Start { current_a: 13 }
        );
        let inside = Inputs {
            ev_w: 3000.0,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&on(), &inside).action,
            Action::Start { current_a: 16 }
        );
    }

    #[test]
    fn charge_speed_caps_the_current() {
        let ctl = EvController;
        let slow = EvSettings {
            max_current_a: 10,
            ..on()
        };
        let d = ctl.decide(&slow, &inputs());
        assert_eq!(d.action, Action::Start { current_a: 10 });
    }

    #[test]
    fn below_six_amps_there_is_no_charge() {
        let ctl = EvController;
        let tight = Inputs {
            grid_w: 9500.0,
            ..inputs()
        }; // 1540 W room, 2 A
        assert_eq!(ctl.decide(&on(), &tight).action, Action::Hold);
        let running = Inputs {
            charging: true,
            ..tight
        };
        assert_eq!(ctl.decide(&on(), &running).action, Action::Pause);
    }

    #[test]
    fn current_is_sent_only_when_it_changes() {
        let ctl = EvController;
        // Room 9040 W gives 13 A; the charge point already offers 13 A.
        let running = Inputs {
            charging: true,
            offered_a: Some(13),
            ..inputs()
        };
        assert_eq!(ctl.decide(&on(), &running).action, Action::Hold);
        // More house load: room 6040 W gives 8 A, so the limit is lowered.
        let squeezed = Inputs {
            charging: true,
            offered_a: Some(13),
            grid_w: 5000.0,
            ..inputs()
        };
        assert_eq!(
            ctl.decide(&on(), &squeezed).action,
            Action::SetCurrent { current_a: 8 }
        );
    }

    #[test]
    fn the_car_does_not_count_against_itself() {
        // 4 kW of car power is part of the grid import; the house draws 2 kW.
        let ctl = EvController;
        let charging = Inputs {
            charging: true,
            offered_a: Some(13),
            ev_w: 4000.0,
            grid_w: 6000.0,
            ..inputs()
        };
        let d = ctl.decide(&on(), &charging);
        assert_eq!(
            d.action,
            Action::Hold,
            "room is 9040 W, car already holds 4000 W of it"
        );
    }

    #[test]
    fn pv_excess_mode_charges_only_from_export_surplus() {
        let ctl = EvController;
        let s = EvSettings {
            mode: OcppChargeMode::PvExcess,
            ..on()
        };
        // No export: waits even though the schedule would allow it.
        let d = ctl.decide(&s, &by_day(Level::Low));
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::PvSurplusWait);
        // 4.6 kW export on 3 phases = 6 A: starts at 6 A.
        let export = Inputs {
            surplus_w: 4600.0,
            ..by_day(Level::High)
        };
        assert_eq!(
            ctl.decide(&s, &export).action,
            Action::Start { current_a: 6 }
        );
        // 9.2 kW export = 13 A.
        let big = Inputs {
            surplus_w: 9200.0,
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &big).action, Action::Start { current_a: 13 });
        // Charge now overrides pv_excess too.
        let now = Inputs {
            charge_now: true,
            ..by_day(Level::High)
        };
        assert!(matches!(ctl.decide(&s, &now).action, Action::Start { .. }));
        // A passing cloud pauses a running charge instead of ending the session.
        let cloud = Inputs {
            charging: true,
            sent_a: Some(6),
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &cloud).action, Action::Pause);
        let cloud_paused = Inputs {
            sent_a: Some(0),
            ..cloud
        };
        assert_eq!(ctl.decide(&s, &cloud_paused).action, Action::Hold);
    }

    /// A running charge with `sent` amps in force and a phase cap of `cap` amps.
    fn running(sent: u32, cap: Option<u32>) -> Inputs {
        Inputs {
            charging: true,
            sent_a: Some(sent),
            offered_a: Some(sent),
            phase_cap_a: cap,
            ..inputs()
        }
    }

    #[test]
    fn the_phase_cap_is_the_cars_current_minus_what_the_phase_is_over() {
        // L1 carried the house (10 A) and the car (7.5 A) = 17.5 A on a 16 A limit.
        let cap = phase_cap_a(
            16.0,
            [17.5, 4.0, 3.0],
            [4000, 900, 700],
            [Some(7.5), Some(0.0), Some(0.0)],
            [true, false, false],
            true,
            true,
        );
        assert_eq!(
            cap,
            Some(6),
            "7.5 A minus the 1.5 A it is over, rounded down"
        );
    }

    #[test]
    fn a_phase_the_car_does_not_use_caps_nothing() {
        let grid_a = [10.0, 20.0, 3.0]; // L2 is over the limit, the car is on L1
        let watts = [2300, 4600, 700];
        let car = [Some(7.0), Some(0.0), Some(0.0)];
        assert_eq!(
            phase_cap_a(16.0, grid_a, watts, car, [true, false, false], true, true),
            Some(13)
        );
        // Before the car's phase is known all three count, and L2 leaves no room.
        assert_eq!(
            phase_cap_a(16.0, grid_a, watts, car, [false, false, false], true, true),
            Some(0)
        );
    }

    #[test]
    fn an_exporting_phase_has_no_house_load_and_unknown_car_currents_give_no_cap() {
        let car = [Some(0.0), None, None];
        assert_eq!(
            phase_cap_a(
                16.0,
                [6.0, 0.0, 0.0],
                [-1400, 0, 0],
                car,
                [true, false, false],
                false,
                true
            ),
            Some(16)
        );
        assert_eq!(
            phase_cap_a(
                16.0,
                [9.0, 1.0, 1.0],
                [2000, 200, 200],
                [None; 3],
                [true, true, true],
                true,
                true
            ),
            None
        );
        assert_eq!(
            phase_cap_a(
                16.0,
                [9.0, 1.0, 1.0],
                [2000, 200, 200],
                [None; 3],
                [true, true, true],
                false,
                true
            ),
            Some(7)
        );
    }

    #[test]
    fn a_front_of_meter_charger_does_not_subtract_its_current_from_the_meter() {
        // The grid meter sees only the house (9 A on L1); the car (7 A on L1)
        // is on a separate feed. House load is 9 A, so 7 A remain up to 16 A.
        let cap = phase_cap_a(
            16.0,
            [9.0, 1.0, 1.0],
            [2070, 230, 230],
            [Some(7.0), Some(0.0), Some(0.0)],
            [true, false, false],
            true,
            false,
        );
        assert_eq!(cap, Some(7));
        // Unknown car phase currents still give a cap when the meter excludes the car.
        assert_eq!(
            phase_cap_a(
                16.0,
                [9.0, 1.0, 1.0],
                [2070, 230, 230],
                [None; 3],
                [false; 3],
                true,
                false
            ),
            Some(7)
        );
    }

    #[test]
    fn an_overload_lowers_the_current_instead_of_ending_the_session() {
        let ctl = EvController;
        let over = Inputs {
            fuse_exceeded: true,
            ..running(13, Some(6))
        };
        let d = ctl.decide(&on(), &over);
        assert_eq!(d.action, Action::SetCurrent { current_a: 6 });
        // The charger has not followed yet and the grid still reads over: nothing more is sent.
        let still_over = Inputs {
            fuse_exceeded: true,
            since_sent_s: 5,
            ..running(6, Some(6))
        };
        assert_eq!(ctl.decide(&on(), &still_over).action, Action::Hold);
    }

    #[test]
    fn an_overload_that_needs_less_than_the_minimum_pauses_and_the_charge_continues_with_room() {
        let ctl = EvController;
        let over = Inputs {
            fuse_exceeded: true,
            ..running(12, Some(4))
        };
        let d = ctl.decide(&on(), &over);
        assert_eq!(d.action, Action::Pause);
        assert_eq!(d.reason, Reason::NoRoom);
        let waiting = Inputs {
            since_sent_s: 600,
            ..running(0, Some(4))
        };
        assert_eq!(ctl.decide(&on(), &waiting).action, Action::Hold);
        let soon = Inputs {
            since_sent_s: 30,
            ..running(0, Some(10))
        };
        assert_eq!(ctl.decide(&on(), &soon).action, Action::Hold);
        let later = Inputs {
            since_sent_s: 60,
            ..running(0, Some(10))
        };
        assert_eq!(
            ctl.decide(&on(), &later).action,
            Action::SetCurrent { current_a: 10 }
        );
    }

    #[test]
    fn an_overload_night_never_stops_or_restarts_the_session() {
        let ctl = EvController;
        let mut sent = 13;
        let mut since = 30;
        let cap = phase_cap_a(
            16.0,
            [17.5, 4.0, 3.0],
            [4000, 900, 700],
            [Some(7.5), Some(0.0), Some(0.0)],
            [true, false, false],
            true,
            true,
        );
        let d = ctl.decide(
            &on(),
            &Inputs {
                fuse_exceeded: true,
                since_sent_s: since,
                ..running(sent, cap)
            },
        );
        assert_eq!(d.action, Action::SetCurrent { current_a: 6 });
        sent = 6;
        since = 0;
        let cap = phase_cap_a(
            16.0,
            [16.0, 4.0, 3.0],
            [3700, 900, 700],
            [Some(6.0), Some(0.0), Some(0.0)],
            [true, false, false],
            true,
            true,
        );
        assert_eq!(cap, Some(6));
        assert_eq!(
            ctl.decide(
                &on(),
                &Inputs {
                    since_sent_s: since,
                    ..running(sent, cap)
                }
            )
            .action,
            Action::Hold
        );
        let cap = phase_cap_a(
            16.0,
            [13.0, 4.0, 3.0],
            [3000, 900, 700],
            [Some(6.0), Some(0.0), Some(0.0)],
            [true, false, false],
            true,
            true,
        );
        assert_eq!(cap, Some(9));
        assert_eq!(
            ctl.decide(
                &on(),
                &Inputs {
                    since_sent_s: 20,
                    ..running(sent, cap)
                }
            )
            .action,
            Action::Hold
        );
        let d = ctl.decide(
            &on(),
            &Inputs {
                since_sent_s: 60,
                ..running(sent, cap)
            },
        );
        assert_eq!(d.action, Action::SetCurrent { current_a: 9 });
    }

    #[test]
    fn a_small_swing_or_a_lagging_charger_does_not_make_a_new_command() {
        let ctl = EvController;
        // 11 A in force and 12 A possible: one amp is not worth an interruption.
        assert_eq!(
            ctl.decide(&on(), &running(11, Some(12))).action,
            Action::Hold
        );
        let soon = Inputs {
            since_sent_s: 59,
            ..running(11, Some(13))
        };
        assert_eq!(ctl.decide(&on(), &soon).action, Action::Hold);
        let due = Inputs {
            since_sent_s: 60,
            ..running(11, Some(13))
        };
        assert_eq!(
            ctl.decide(&on(), &due).action,
            Action::SetCurrent { current_a: 13 }
        );
        // The charger still reports 0 A offered, but 12 A was sent and is the target: do not resend.
        let lagging = Inputs {
            offered_a: Some(0),
            ..running(12, Some(12))
        };
        assert_eq!(ctl.decide(&on(), &lagging).action, Action::Hold);
        // A cut is never held back.
        let cut = Inputs {
            since_sent_s: 1,
            ..running(13, Some(9))
        };
        assert_eq!(
            ctl.decide(&on(), &cut).action,
            Action::SetCurrent { current_a: 9 }
        );
    }

    #[test]
    fn a_start_waits_after_a_stop_but_a_stop_never_waits() {
        let ctl = EvController;
        let settling = Inputs {
            settling: true,
            ..inputs()
        };
        let d = ctl.decide(&on(), &settling);
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::Settling);
        assert!(matches!(
            ctl.decide(&on(), &inputs()).action,
            Action::Start { .. }
        ));
        let blind = Inputs {
            settling: true,
            charging: true,
            meter_ok: false,
            ..inputs()
        };
        assert_eq!(ctl.decide(&on(), &blind).action, Action::Stop);
    }

    #[test]
    fn a_charger_that_offers_no_current_is_restarted_then_left_alone() {
        let ctl = EvController;
        let stalled = Inputs {
            stalled_s: STALL_AFTER_S,
            offered_a: Some(0),
            ..running(13, None)
        };
        let d = ctl.decide(&on(), &stalled);
        assert_eq!(d.action, Action::Stop);
        assert_eq!(d.reason, Reason::Stalled);
        let waiting = Inputs {
            stall_restart_ok: false,
            ..stalled.clone()
        };
        let d = ctl.decide(&on(), &waiting);
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::NotDelivering);
        // A slow start (the longest seen took 9 min 14 s) is not a stall.
        let slow = Inputs {
            stalled_s: 9 * 60 + 14,
            ..stalled
        };
        assert_eq!(ctl.decide(&on(), &slow).reason, Reason::Charging);
    }

    #[test]
    fn a_deliberate_pause_or_a_finished_charge_is_not_a_stall() {
        let ctl = EvController;
        let paused = Inputs {
            stalled_s: STALL_AFTER_S,
            ..running(0, Some(3))
        };
        assert_eq!(ctl.decide(&on(), &paused).reason, Reason::NoRoom);
        let s = scheduled(ScheduleMode::FollowSchedule, OutsideMode::NotHigh);
        let finished = Inputs {
            stalled_s: STALL_AFTER_S,
            finished: true,
            ..running(6, None)
        };
        assert_eq!(
            ctl.decide(
                &s,
                &Inputs {
                    minute: 2 * 60,
                    ..finished
                }
            )
            .reason,
            Reason::Finished
        );
    }

    #[test]
    fn manual_mode_waits_for_start_and_charge_now_overrides_it() {
        let ctl = EvController;
        let s = EvSettings {
            mode: OcppChargeMode::Manual,
            ..on()
        };
        let d = ctl.decide(&s, &by_day(Level::Low));
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::Manual);
        // Operator pressed Start at 10 A.
        let started = Inputs {
            manual_start_a: Some(10),
            ..by_day(Level::High)
        };
        assert_eq!(
            ctl.decide(&s, &started).action,
            Action::Start { current_a: 10 }
        );
        let now = Inputs {
            charge_now: true,
            ..by_day(Level::High)
        };
        assert_eq!(ctl.decide(&s, &now).reason, Reason::ChargeNow);
    }

    #[test]
    fn an_active_internal_charger_blocks_ocpp_unless_charge_now_preempts_auto() {
        let ctl = EvController;
        let blocked = Inputs {
            other_charger_active: true,
            other_charger_manual: true,
            charge_now: true,
            ..by_day(Level::Low)
        };
        let d = ctl.decide(&on(), &blocked);
        assert_eq!(d.action, Action::Hold);
        assert_eq!(d.reason, Reason::OtherChargerActive);
        // Internal auto session + OCPP Charge now: OCPP goes ahead (internal yields).
        let preempt = Inputs {
            other_charger_active: true,
            other_charger_manual: false,
            charge_now: true,
            ..by_day(Level::Low)
        };
        assert!(matches!(
            ctl.decide(&on(), &preempt).action,
            Action::Start { .. }
        ));
        // Without Charge now, OCPP waits for an internal auto session too.
        let wait = Inputs {
            other_charger_active: true,
            other_charger_manual: false,
            ..by_day(Level::Low)
        };
        assert_eq!(ctl.decide(&on(), &wait).reason, Reason::OtherChargerActive);
    }

    #[test]
    fn dual_charger_warning_flags_unset_or_small_household_fuse() {
        let mut cfg = crate::config::Config::default();
        cfg.hardware.ev_enabled = true;
        cfg.policy.ocpp_charger.enabled = true;
        // Prohibited simultaneous charging: no warning.
        assert_eq!(dual_charger_warning(&cfg), None);
        cfg.hardware.ev_allow_both = true;
        // Default 16 A system fuse < 16 A + 16 A.
        let w = dual_charger_warning(&cfg).expect("16 A fuse is small for two chargers");
        assert!(w.contains("32 A"), "{w}");
        assert!(w.contains("16 A household fuse"), "{w}");
        // Larger household fuse (40 A): no warning.
        cfg.policy.fuse_guard.main_fuse_a = 40;
        assert_eq!(dual_charger_warning(&cfg), None);
        // Explicitly unset both fuses: warns about missing fuse limit.
        cfg.hardware.ev_grid_fuse_a = 0;
        cfg.policy.fuse_guard.main_fuse_a = 0;
        let w = dual_charger_warning(&cfg).expect("unset fuse warns");
        assert!(w.contains("no household main fuse is set"), "{w}");
        // Turning one charger off silences it.
        cfg.hardware.ev_enabled = false;
        assert_eq!(dual_charger_warning(&cfg), None);
    }

    /// Cheapest-hours settings: 12 kWh by 07:00, 16 A cap.
    fn cheapest() -> EvSettings {
        EvSettings {
            mode: OcppChargeMode::Cheapest,
            ready_by: "07:00".into(),
            target_kwh: 12.0,
            max_current_a: 16,
            ..on()
        }
    }

    /// Price slots over two days: 0.10 before noon, 0.50 after, with
    /// `now_price` in the slot containing `now` (unix day 0).
    fn slots(now: u64, now_price: f64) -> Vec<crate::telemetry::PriceSlot> {
        let day0 = now - (now % 86_400);
        let mut out = Vec::new();
        for i in 0..192usize {
            let start = day0 + (i as u64) * 900;
            let cheap = i % 96 < 48;
            let price = if start == day0 + (now % 86_400) {
                now_price
            } else if cheap {
                0.10
            } else {
                0.50
            };
            out.push(crate::telemetry::PriceSlot {
                start,
                local_hhmm: String::new(),
                eur_kwh: price,
                estimated: false,
            });
        }
        out
    }

    #[test]
    fn cheapest_mode_charges_in_a_cheap_slot_and_waits_outside_them() {
        let ctl = EvController;
        // 07:00 local (minute 420), current slot cheap (0.10) and among the
        // cheapest slots reserved for the target.
        let mut inp = inputs();
        inp.minute = 7 * 60;
        inp.now_unix = 7 * 3600;
        inp.prices = slots(inp.now_unix, 0.10);
        assert!(matches!(
            ctl.decide(&cheapest(), &inp).action,
            Action::Start { .. }
        ));
        // The same minute but a dear current slot: it does not rank among the
        // cheapest needed slots, so the car waits.
        inp.prices = slots(inp.now_unix, 0.50);
        assert_eq!(ctl.decide(&cheapest(), &inp).reason, Reason::CheapestWait);
        // Charging stops for a dear slot, too.
        inp.charging = true;
        inp.offered_a = Some(16);
        assert_eq!(
            ctl.decide(&cheapest(), &inp).action,
            Action::Stop,
            "a dear slot must not keep the charge running"
        );
    }

    #[test]
    fn cheapest_mode_finishes_when_the_deadline_leaves_no_room() {
        let ctl = EvController;
        // One hour before the deadline with 2 kWh still to go: charge
        // regardless of the price.
        let mut inp = inputs();
        inp.minute = 6 * 60;
        inp.now_unix = 6 * 3600;
        inp.prices = slots(inp.now_unix, 0.50);
        assert!(matches!(
            ctl.decide(&cheapest(), &inp).action,
            Action::Start { .. }
        ));
    }

    #[test]
    fn charge_now_overrides_the_cheapest_plan() {
        let ctl = EvController;
        let mut inp = inputs();
        inp.minute = 12 * 60;
        inp.now_unix = 12 * 3600;
        inp.prices = slots(inp.now_unix, 0.50);
        assert_eq!(ctl.decide(&cheapest(), &inp).reason, Reason::CheapestWait);
        inp.charge_now = true;
        assert_eq!(ctl.decide(&cheapest(), &inp).reason, Reason::ChargeNow);
    }

    #[test]
    fn direct_mode_charges_whenever_a_car_is_connected() {
        let ctl = EvController;
        let settings = EvSettings {
            mode: OcppChargeMode::Direct,
            ..on()
        };
        // Midnight, dearest slot of the day, dear half of the day: still a
        // start — the plug-in is the only trigger, not the price.
        let mut inp = inputs();
        inp.minute = 0;
        inp.now_unix = 0;
        inp.prices = slots(0, 0.50);
        inp.price_level = Level::High;
        assert!(matches!(
            ctl.decide(&settings, &inp).action,
            Action::Start { .. }
        ));
        // An open direct charge keeps running; the current simply tracks the
        // fuse room (11 040 W room − 2 000 W house → 13 A here).
        inp.charging = true;
        inp.offered_a = Some(13);
        assert_eq!(ctl.decide(&settings, &inp).action, Action::Hold);
        // The battery rule still binds in direct mode: while the battery
        // feeds the house the car waits.
        inp.battery_w = -3000.0;
        assert_eq!(
            ctl.decide(&settings, &inp).reason,
            Reason::BatteryDischarging
        );
    }
}
