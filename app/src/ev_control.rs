// SPDX-License-Identifier: GPL-3.0-only
//
// Decides what the car charger should do this control tick: start, stop, hold
// or change the current. Pure logic: no I/O, no clock. The caller reads the
// meters and sends the resulting OCPP commands.
//
// Rules, in the order they are checked:
//   1. Off, paused, or no charge point connected: stop.
//   2. The fuse watch: a phase over its limit stops charging at once.
//   3. The battery is discharging and "charge EV from battery" is not ticked:
//      stop, so the battery does not feed the car (default).
//   4. Otherwise the car gets the grid room left under the main fuse limit.
//      With priority "battery", the battery's grid charging is served first;
//      with priority "EV", the car is served first and the fuse guard cuts the
//      battery back to what is left.
//   5. Below the standard minimum of 6 A the car is not charged.

/// Lowest current a car is charged at (IEC 61851 / OCPP practice), A.
pub const MIN_CURRENT_A: u32 = 6;
/// Highest current the settings allow, A (single-phase or 3 x 32 A wallboxes).
pub const MAX_CURRENT_A: u32 = 32;
/// Battery discharge below this, W, counts as discharging.
const DISCHARGE_W: f64 = -50.0;
/// Nominal phase voltage, V (the fuse guard uses the same 230 V).
const NOMINAL_VOLTS: f64 = 230.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    /// The battery's grid charging is served first; the car gets the rest.
    Battery,
    /// The car is served first; the battery's charging is cut to make room.
    Ev,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Leave the charge point as it is.
    Hold,
    /// Start a charge at `current_a`.
    Start { current_a: u32 },
    /// Change the limit of a running charge to `current_a`.
    SetCurrent { current_a: u32 },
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
    NoRoom,
    Charging,
    Idle,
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
            Reason::NoRoom => "Not enough room under the main fuse for the car",
            Reason::Charging => "Charging",
            Reason::Idle => "Waiting for room under the main fuse",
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
        if inputs.fuse_exceeded {
            return stop(Reason::FuseExceeded);
        }
        if inputs.battery_w < DISCHARGE_W && !settings.charge_from_battery_discharge {
            return if inputs.charging {
                stop(Reason::BatteryDischarging)
            } else {
                hold(Reason::BatteryDischarging)
            };
        }

        let budget_w = room_for_car(settings, inputs);
        let full_w = f64::from(settings.max_current_a) * f64::from(settings.phases) * NOMINAL_VOLTS;
        let target_w = budget_w.min(full_w).max(0.0);
        let target_a = (target_w / (f64::from(settings.phases) * NOMINAL_VOLTS)).floor() as u32;

        if target_a < MIN_CURRENT_A {
            return if inputs.charging {
                stop(Reason::NoRoom)
            } else {
                hold(Reason::NoRoom)
            };
        }
        if !inputs.charging {
            return Decision {
                action: Action::Start {
                    current_a: target_a,
                },
                reason: Reason::Idle,
            };
        }
        // Only send a new limit when it differs from the one in force.
        let action = if inputs.offered_a == Some(target_a) {
            Action::Hold
        } else {
            Action::SetCurrent {
                current_a: target_a,
            }
        };
        Decision {
            action,
            reason: Reason::Charging,
        }
    }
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
        }
    }

    fn on() -> EvSettings {
        EvSettings {
            enabled: true,
            ..EvSettings::default()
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
        assert_eq!(ctl.decide(&on(), &running).action, Action::Stop);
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
}
