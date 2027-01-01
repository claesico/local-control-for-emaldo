// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Live device state, an event ring, and fan-out to subscribers (MQTT
// publisher, web SSE). Field semantics follow the hermes/Modbus map
// (docs/REGISTERS.md); unvalidated registers stay at their zero value and
// are additionally exposed raw under `raw` for the web UI.

use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Default, Serialize)]
pub struct PowerReading {
    pub import_w: f64,
    pub export_w: f64,
    /// + = importing
    pub net_w: f64,
    /// True when `net_w` was computed by `derive_load` (energy balance), not
    /// read directly. Derived values are recomputed on every update; direct
    /// readings are kept.
    #[serde(default)]
    pub derived: bool,
    /// Who produced this value: "mcu" (inverter/MCU power path), "meter"
    /// (b-sensor mirror), "sim". The meter only mirrors into `grid` while no
    /// fresher MCU/inverter reading exists (meter.rs).
    #[serde(default)]
    pub source: String,
    /// When `source` last wrote this value (UNIX s; 0 = never).
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BatteryState {
    pub soc_percent: f64,
    /// + = charging
    pub power_w: f64,
    pub voltage_v: f64,
    pub current_a: f64,
    pub temp_c: f64,
    pub soh_percent: f64,
    pub cycle_count: u32,
    pub remaining_wh: f64,
    pub capacity_wh: f64,
    pub modules: u32,
    /// Any pack reports its charge MOS open (BAK state block 6): the bank
    /// accepts no charge current until the MOS is re-asserted closed.
    pub charge_blocked: bool,
    /// Coldest of the six per-pack temperature channels (BAK block 5).
    #[serde(default)]
    pub temp_min_c: f64,
    /// Hottest per-pack channel.
    #[serde(default)]
    pub temp_max_c: f64,
    /// Lowest cell voltage of any pack (mV; 0 = unknown).
    #[serde(default)]
    pub cell_min_mv: u16,
    /// Highest cell voltage of any pack (mV; 0 = unknown).
    #[serde(default)]
    pub cell_max_mv: u16,
    /// The packs' proactive current-limiting mode is on (20 A pack cap).
    #[serde(default)]
    pub current_limiting: bool,
    /// Any pack's heat film is actively warming the cells (BAK state block 6).
    #[serde(default)]
    pub heat_film_active: bool,
    /// The heat-film controller's current mode/command: "auto" (temperature
    /// guard, idle unless `policy.heat_film.battery_outdoors`), "on" or "off"
    /// (manual), or "" when the CAN poller is not running. Mirrors what the
    /// driver last commanded.
    #[serde(default)]
    pub heat_film_mode: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct InverterState {
    pub index: u32,
    pub running: bool,
    pub mode: String,
    pub power_w: f64,
    pub frequency_hz: f64,
    /// High-resolution grid frequency from the vendor's balancing register
    /// (HiSolar `0x0FB2` in mHz, BST `0xFE13`), Hz; 0 = not available.
    /// Useful for grid monitoring and frequency-responsive control.
    #[serde(default)]
    pub balancing_freq_hz: f64,
    pub dc_temp_c: f64,
    /// Phase (AC) voltage the inverter sees, V. HiSolar does not report it
    /// in the read block; BST does (0xFE11 x0.1, live Store captures).
    /// 0 = not read / not available for this family.
    #[serde(default)]
    pub voltage_v: f64,
    pub faults: Vec<String>,
    /// Raw fan status byte the inverter reports ("Fans Pack 01-03" in the
    /// vendor app): HiSolar register 0x0FC9 low byte (vendor
    /// `parseSlowFromCache`), or the MCU InverterInfo fan byte.
    /// 0 = stopped, 1 = running; None = not read yet.
    #[serde(default)]
    pub fan_raw: Option<u8>,
}

impl InverterState {
    /// The fan runs, as the vendor app shows it (raw 1 = RUNNING; any other
    /// value is shown as not running, a fan fault arrives as an error).
    /// Read by the discovery tests; the MQTT fan state uses `fan_raw` until
    /// a consumer for the derived flag lands.
    #[cfg(test)]
    pub fn fan_on(&self) -> Option<bool> {
        self.fan_raw.map(|r| r == 1)
    }
}

/// Housekeeping-MCU sysfs snapshot (/sys/class/mcu/mcu1/*). Values are the
/// raw file contents; the encoding is vendor-specific and still being
/// validated (docs/REGISTERS.md).
#[derive(Clone, Debug, Default, Serialize)]
pub struct McuState {
    pub present: bool,
    pub inverter: Vec<String>,
    pub mcu_status: String,
    pub con_power: String,
    /// Additional read-only nodes (temperature, mcu_version, ...).
    pub extra: std::collections::BTreeMap<String, String>,
}

/// What the main fuse guard (fuse.rs) sees and does.
#[derive(Clone, Debug, Default, Serialize)]
pub struct FuseStatus {
    pub enabled: bool,
    /// False when there is no fresh, plausible meter sample.
    pub meter_ok: bool,
    /// Charging is currently held below what the policy asked for.
    pub limiting: bool,
    pub limit_a: f64,
    pub phase_a: [f64; 3],
    /// Charge power the planner counts on, from recent fuse headroom.
    #[serde(default)]
    pub planning_charge_w: Option<i32>,
}

/// The house consumption the current plan counts on.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LoadForecastInfo {
    /// False until the recorded history is long enough for a profile; the
    /// figures are then the current load held flat.
    pub learned: bool,
    /// The outdoor-temperature term is part of the figures.
    pub temp_adjusted: bool,
    /// Forecast consumption from now to local midnight (kWh).
    pub today_rest_kwh: f64,
    /// Forecast consumption of the next local day (kWh).
    pub tomorrow_kwh: f64,
    /// Mean forecast outdoor temperature of the same two periods (°C), when
    /// the temperature term is in use.
    pub today_rest_temp_c: Option<f64>,
    pub tomorrow_temp_c: Option<f64>,
    pub w_per_degree: f64,
    pub below_c: f64,
}

/// Sell or keep, for the running quarter: fixed when the quarter's first
/// plan is made, so it does not flicker with every replan.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SellAdvice {
    /// Start of the quarter the figures are for (UNIX s); 0 = none yet.
    pub slot: i64,
    /// What a kWh sold from the battery earns in this quarter, EUR/kWh.
    pub sell_eur_kwh: f64,
    /// The export price above which selling beats keeping: what the plan
    /// otherwise gets out of that kWh later, plus wear, EUR/kWh.
    pub keep_eur_kwh: f64,
    /// Selling a kWh now earns more than keeping it.
    pub good: bool,
    /// The same in a sentence.
    pub text: String,
}

/// Phase-2 policy engine state (updated each policy tick).
#[derive(Clone, Debug, Default, Serialize)]
pub struct PolicyInfo {
    /// Sell-or-keep comparison of the running quarter (DP planner).
    #[serde(default)]
    pub sell: SellAdvice,
    /// House consumption the plan counts on (optimize mode).
    #[serde(default)]
    pub load_forecast: LoadForecastInfo,
    /// What the main fuse guard sees and does.
    #[serde(default)]
    pub fuse: FuseStatus,
    /// End of a running manual charge (unix seconds), 0 when none.
    #[serde(default)]
    pub boost_until: u64,
    /// Setpoint per inverter port while the per-phase split is in use, W
    /// (they sum to `setpoint_w`). Empty with the equal split.
    #[serde(default)]
    pub phase_setpoints_w: Vec<i32>,
    /// The policy is steering the grid toward zero right now (covering the
    /// house or storing the PV surplus). The slot table counts these seconds.
    #[serde(default)]
    pub zero_aim: bool,
    /// Within-slot balancing offset in the current setpoint, W (+ = charge
    /// more / discharge less). 0 when off or outside its window.
    #[serde(default)]
    pub slot_balance_w: i32,
    pub mode: String,
    /// Current computed setpoint in watts (+ = charge).
    pub setpoint_w: i32,
    pub reason: String,
    /// Plain-language version of `reason` for the web UI ("Charging —
    /// electricity is cheap right now"). Generated in policy.rs.
    #[serde(default)]
    pub summary: String,
    /// Measured housekeeping bleed (W the battery loses at setpoint 0,
    /// EMA). Feeds the optimizer's hold decisions; see policy.rs.
    #[serde(default)]
    pub self_consumption_w: f64,
    /// Whether `self_consumption_w` has settled (its first sample is
    /// `BLEED_SETTLE_MIN_AGE_SECS` old): only then does the DP planner plan
    /// on it; before that `sleep.doze_pv_w` stays its awake-slot hurdle.
    #[serde(default)]
    pub bleed_settled: bool,
    /// Cost-aware plan (present when mode = "optimize").
    pub plan: crate::optimizer::Plan,
    /// Active planner id ("greedy" | "dp" | a third-party id), from the
    /// config. Lets consumers tell "quick" from "optimal" when mode is
    /// optimize.
    #[serde(default)]
    pub planner: String,
}

/// Battery-protection derating state (derate.rs): the level actually applied
/// to the last setpoint and why. `level` is the binding 0..100 factor
/// (100 = unconstrained), `limit` is the reason summary.
#[derive(Clone, Debug, Default, Serialize)]
pub struct DerateInfo {
    pub enabled: bool,
    /// 0..100, the weaker of the charge/discharge factors.
    pub level: i32,
    pub charge_percent: i32,
    pub discharge_percent: i32,
    pub charge_blocked: bool,
    pub discharge_blocked: bool,
    /// Requested setpoint before derating (W, + = charge).
    pub requested_w: i32,
    /// Applied setpoint after derating.
    pub applied_w: i32,
    /// Human-readable limit reasons (empty = no limit).
    pub limit: String,
}

/// Inverter sleep state (sleep.rs), driven by the optimizer's sleep slots.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SleepInfo {
    pub enabled: bool,
    /// Inverters are currently asserted off.
    pub sleeping: bool,
    pub reason: String,
    pub since: u64,
}

/// Phase-2 write controller status.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ControlInfo {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` for the web UI.
    #[serde(default)]
    pub last_plain: String,
    pub snapshot_taken: bool,
    /// Duration of the most recent setpoint write across all inverters, ms.
    #[serde(default)]
    pub last_write_ms: Option<f64>,
    /// Sample the grid meter at 1 s instead of 5 s (on its own UART) while a
    /// real-time controller needs fast AC feedback (e.g. prequalification).
    #[serde(default)]
    pub fast_meter_poll: bool,
}

/// Read-only SocketCAN view of the DIN cabinet/BMS bus. Filled by the
/// listener in can.rs; battery entries are reassembled type-7 reports.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CanState {
    #[serde(skip)]
    pub active_poll: bool,
    #[serde(skip)]
    pub expected_seats: Vec<(u8, u8)>,
    pub enabled: bool,
    pub iface: String,
    pub frames: u64,
    pub messages: u64,
    pub batteries: Vec<CanBattery>,
    /// Last status answer of each cabinet (CAN type 9).
    #[serde(default)]
    pub cabinets: Vec<CabinetStatus>,
    /// Water alarm: since when (unix) the driver treats a cabinet as wet, 0
    /// when dry. While it is set the bank counts as unusable and the sleep
    /// controller keeps the inverters off (`can_poll::WaterWatch`).
    #[serde(default)]
    pub water_since: u64,
    /// Pre-alarm wet hold: a non-ignored expected cabinet's last type-9 answer
    /// said water (< 620), even before the 5 s alarm confirmation. Blocks EV
    /// rail enable and inverter switch wake immediately (`can_poll::WaterWatch`).
    #[serde(default)]
    pub water_wet_hold: bool,
    /// Fail-closed startup hold: cabinet water status on a `can_poll` unit has
    /// not yet been confirmed fresh-dry from every expected cabinet. Blocks
    /// waking switches that are off and blocks non-zero setpoints.
    #[serde(default)]
    pub water_startup_hold: bool,
    /// Physical inverter switch-off during water, verified by reading back
    /// every `inverter_*` node as `0` (maintained by `SleepController`). False
    /// while switch-off is pending, unconfirmed, read-only with switches on,
    /// or unavailable on this unit (e.g. no MCU switches on Power Store/BST).
    #[serde(default)]
    pub water_switches_off: bool,
    /// Human-readable, honest water-protection action/coverage detail from
    /// `SleepController` (switch-off verified / pending / failed / read-only /
    /// no MCU switch nodes). Shown on the web page and published to HA.
    #[serde(default)]
    pub water_status: String,
    /// Monotonic instant when the post-alarm switch-off grace (10 s) expires.
    /// Never wall-clock: NTP/RTC jumps cannot skip or restart the delay.
    /// None when no alarm is active (or not set by `WaterWatch`).
    #[serde(skip)]
    pub water_switch_after: Option<std::time::Instant>,
    /// Set once startup water boot state was initialised (`can_poll::init_water_boot`).
    #[serde(skip)]
    pub water_boot_init: bool,
    /// Seats discovery enumerated (present on the bus) but which have reported
    /// no basic data for several consecutive cycles — the "addressable but
    /// stuck" state the vendor treats with a module reset (`battery-restart`).
    #[serde(default)]
    pub stuck: Vec<(u8, u8)>,
}

/// A cabinet's own status answer (CAN type 9).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CabinetStatus {
    pub cabinet: u8,
    /// Raw water sensor reading: about 720 when dry, falling when wet.
    pub water_raw: u16,
    pub last_seen: u64,
}

impl CabinetStatus {
    /// Below this the vendor app raises error 0400, water in the cabinet
    /// (`Cabinet.ProcessWaterSensorStatus`).
    pub const WATER_BELOW: u16 = 620;

    pub fn water(&self) -> bool {
        self.water_raw < Self::WATER_BELOW
    }
}

impl CanState {
    /// A cabinet's last answer said water (used by unit tests; production
    /// interlock reads `water_wet_hold` maintained by `WaterWatch`).
    #[cfg(test)]
    pub fn last_answer_wet(&self) -> bool {
        self.cabinets.iter().any(CabinetStatus::water)
    }

    /// Any water-leak interlock currently active: confirmed water alarm,
    /// pre-alarm wet hold, or fail-closed startup water-status hold.
    /// Single predicate shared by policy, Controller gates, sleep switch
    /// control, EV charger control, MCU poller and software-update guard.
    pub fn water_hold(&self) -> bool {
        self.water_since != 0 || self.water_wet_hold || self.water_startup_hold
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CanBattery {
    #[serde(skip)]
    pub mos_clear: bool,
    #[serde(skip)]
    pub reassert_data: bool,
    /// Every cell's voltage and every temperature sensor, in pack order.
    #[serde(default)]
    pub cells_mv: Vec<u16>,
    #[serde(default)]
    pub temps_c: Vec<f64>,
    pub cabinet: u8,
    pub position: u8,
    pub cell_count: u8,
    pub cell_min_mv: u16,
    pub cell_max_mv: u16,
    pub cell_avg_mv: u16,
    /// Decoded from the vendor BAK TLV (bak.parseBatteryBasicData).
    pub voltage_mv: u16,
    pub current_ma: i32,
    pub soc_percent: u16,
    /// Keep the BAK resolution internally without changing the pack API or MQTT keys.
    #[serde(skip)]
    pub soc_hundredths: Option<u16>,
    /// BAK state block 6 byte[2] (switch/MOS status bits). `None` when the
    /// report had no state block (or it was shorter than 3 bytes), in which
    /// case switch positions are unknown — never assumed closed.
    #[serde(skip)]
    pub state_byte2: Option<u8>,
    pub full_charge: u16,
    pub discharges: u16,
    pub health_percent: u16,
    pub temp_min_c: f64,
    pub temp_max_c: f64,
    /// BAK state block 6: charge MOS open — the pack refuses all charge
    /// current (discharge unaffected). Set by the packs after a power
    /// cycle until the vendor app / our poller re-asserts it closed.
    #[serde(default)]
    pub charge_mos_open: bool,
    /// BAK state block 6: discharge MOS off, the pack gives no current.
    #[serde(default)]
    pub discharge_mos_open: bool,
    /// BAK state block 6: pack is currently taking charge current.
    #[serde(default)]
    pub charging: bool,
    /// BAK state block 6 byte[3]: proactive current-limiting mode on (20 A
    /// cap). `None` when the pack did not report its state block.
    #[serde(default)]
    pub current_limiting: bool,
    /// BAK state block 6 byte[5] 0x10: the pack's heat film is actively
    /// warming the cells (`HeatedFilmStatusHeatingUp`). Reported by the pack;
    /// the driver commands it via `7E E3 01/02` (see `policy.heat_film`).
    #[serde(default)]
    pub heat_film_heating: bool,
    pub last_seen: u64,
}

/// Day-ahead price summary (Nordpool). Cached slots live in the price file;
/// this is the compact view for the UI / MQTT.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PricesState {
    pub enabled: bool,
    pub area: String,
    pub currency: String,
    pub today: String,
    pub tomorrow: Option<String>,
    pub updated_at: u64,
    pub today_mean_eur_mwh: Option<f64>,
    pub tomorrow_mean_eur_mwh: Option<f64>,
    pub slots: usize,
    /// Quarter-hour slots for the next 48 h. While tomorrow's day-ahead is
    /// unpublished, the tail is today's curve shifted +24 h, flagged
    /// `estimated`.
    pub next_slots: Vec<PriceSlot>,
    /// Median spot price per quarter of the local day (96 entries, index =
    /// local quarter 0..95, EUR/kWh) over the last N complete published
    /// delivery days. The planner uses it for unpublished quarters and to
    /// extend the price horizon past the last known slot. Empty when too
    /// few days are cached.
    pub price_profile: Vec<f64>,
    /// Per-quarter median spot profile (EUR/kWh, 96 entries) for the day
    /// after the estimated day, built with the window rolled one day
    /// forward: the estimated tomorrow (the median profile) as one day plus
    /// the N-1 most recent real days. The Optimal/Quick planners extend the
    /// horizon with this instead of pulling a far day toward the current
    /// horizon mean. Empty when too few days are cached.
    pub price_day_after: Vec<f64>,
    /// How many complete days the profile was built from (0 = none).
    pub price_profile_days: u32,
    /// Price forecast in use for unpublished quarters ("" = none, the
    /// median profile above is used), when it was fetched and how many
    /// hours from now it still covers.
    pub forecast_source: String,
    pub forecast_updated_at: u64,
    pub forecast_hours_ahead: u32,
    /// The forecast itself: (hour start UNIX s, spot EUR/kWh). Empty when
    /// off, never fetched, or too old to trust. Kept out of the published
    /// state: the plan already carries the prices it was built on.
    #[serde(skip)]
    pub price_forecast: Vec<(i64, f64)>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct PriceSlot {
    pub start: u64,
    pub local_hhmm: String,
    pub eur_kwh: f64,
    /// Extrapolated from today (day-ahead not yet published), not confirmed.
    pub estimated: bool,
}

/// Own-model PV forecast summary.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SolarState {
    pub enabled: bool,
    pub latitude: f64,
    pub longitude: f64,
    pub kwp: f64,
    pub updated_at: u64,
    pub current_w: f64,
    pub peak_w: f64,
    pub today_kwh: f64,
    pub next_hours: Vec<SolarSlot>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SolarSlot {
    pub start: u64,
    pub local_hhmm: String,
    pub power_w: f64,
}

/// Grid/load energy meter (b-sensor) state and daily counters.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MeterState {
    pub available: bool,
    pub updated_at: u64,
    pub voltage_v: [f64; 3],
    pub current_a: [f64; 3],
    /// Active power per phase at the meter, W (+ = import).
    #[serde(default)]
    pub power_w: [i32; 3],
    /// Grid import/export at the meter, W.
    pub import_w: f64,
    pub export_w: f64,
    /// Signed net (+ = import).
    pub net_w: f64,
    /// Smoothed signed net over the last few 2 s samples (+ = import), with a
    /// fast reset on large real steps. Use this for control decisions; the raw
    /// `net_w` is kept for fast spike detection. (Smoothing from Joel Agrell's
    /// fork.)
    pub net_w_avg: f64,
    pub freq_hz: f64,
    /// Local day the counters cover.
    pub day: String,
    pub import_kwh: f64,
    pub export_kwh: f64,
    /// The running settlement slot (quarter-hour): start (unix seconds, 0
    /// while unknown) and the energy so far.
    #[serde(default)]
    pub slot_start: i64,
    #[serde(default)]
    pub slot_import_wh: f64,
    #[serde(default)]
    pub slot_export_wh: f64,
    /// import - export of the running slot: what it would settle as now.
    #[serde(default)]
    pub slot_net_wh: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct EvState {
    pub available: bool,
    pub updated_at: u64,
    pub online: bool,
    pub state: u8,
    /// The gun reports its ready/active state (`0x02`), i.e. a session can run.
    /// Idle with no car reports `0x00`.
    pub ready: bool,
    /// Charging power measured by the gun (Σ phase V·I), 0 when not charging.
    pub charging_w: f64,
    /// Amperes the main-fuse limiter allows right now (house load already
    /// subtracted), independent of mode. `None`/0 when no fuse is configured.
    pub fuse_headroom_a: u8,
    pub max_current_a: u8,
    pub serial: String,
    pub version: String,
    pub last_error: String,
    pub session: String,
    pub target_current_a: u8,
    pub desired_current_a: u8,
    /// Unix time until which the unmet part of `target_current_a` is reserved
    /// by the fuse guard. Armed when the gun reports the car active (or the
    /// target is raised meanwhile); never by a start command alone.
    #[serde(skip)]
    pub ramp_until: u64,
    /// Amperes the gun measures per phase (L1..L3), 0 when unknown.
    #[serde(default)]
    pub current_a: [f64; 3],
    pub blocked_reason: String,
    pub auto: bool,
    /// True while a manually started (button/web) session is running.
    #[serde(default)]
    pub manual: bool,
    /// Seconds left of a timed "Charge now" session on the built-in gun.
    #[serde(default)]
    pub charge_now_left_s: u64,
    /// Charge mode: manual | pv_excess | cheapest | scheduled.
    pub mode: String,
    pub session_started_at: u64,
    /// `hardware.ev_enabled`: whether the driver polls an EV gun at all.
    /// Lets the UI hide the EV tab when no charger is configured.
    pub enabled: bool,
    /// At least one gun poll has completed (its result is in `available` /
    /// `last_error`). Distinguishes "not polled yet" from "polled, absent".
    pub probed: bool,
    /// The gun answered its identity query, i.e. a charger is physically
    /// present on the RS485 link. Drives hiding the EV tab when there is none.
    pub present: bool,
}

/// External OCPP wallbox state shared with the built-in gun controller (for
/// single-charger-at-a-time coordination) and the status snapshot.
#[derive(Clone, Debug, Default, Serialize)]
pub struct OcppEvState {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub charging: bool,
    #[serde(default)]
    pub power_w: f64,
    #[serde(default)]
    pub charge_now_left_s: u64,
    #[serde(default)]
    pub reason: String,
    /// The wallbox is wired in front of the grid meter
    /// (`in_grid_meter = false`): the meter's grid reading does not
    /// contain the car, so display figures add its draw as if it were
    /// behind the meter. Raw `grid`/`load` stay untouched for control.
    #[serde(default)]
    pub unmetered: bool,
    /// Measured per-phase car current reported by the wallbox (L1–L3), A.
    #[serde(default)]
    pub phase_a: [Option<f64>; 3],
    /// Configured car phases (1 or 3); 0 = unknown.
    #[serde(default)]
    pub phases: u32,
}

/// The wallbox draw the grid meter cannot see (front-of-meter wiring): the
/// amount display figures add to the shown grid and household consumption.
/// Zero unless the car is actually drawing; an open but finished
/// transaction adds nothing.
pub fn display_car_w(st: &State) -> f64 {
    if st.ocpp_ev.unmetered && st.ocpp_ev.charging && st.ocpp_ev.power_w > 50.0 {
        st.ocpp_ev.power_w
    } else {
        0.0
    }
}

/// Per-phase AC amps equivalent of a 3-phase flow at 230 V.
const AC_PHASE_VA: f64 = 230.0 * 3.0;

/// The car's current per phase, A, for the "ampere" flow unit. Prefer the
/// wallbox's measured per-phase currents; otherwise spread `vehicle_w` over
/// the active charger's phases. Dividing 3-phase watts by 230 V alone reads
/// as 3x the real per-phase current (18 A shown for a 6 A 3-phase charge).
pub fn vehicle_amps(st: &State, gun_phases: u32) -> Option<f64> {
    if st.vehicle_w.abs() <= 50.0 {
        return None;
    }
    Some(
        vehicle_phase_a(st, gun_phases)
            .into_iter()
            .fold(0.0_f64, f64::max),
    )
}

/// The car's draw per phase (L1–L3), A; `[0.0; 3]` while idle.
fn vehicle_phase_a(st: &State, gun_phases: u32) -> [f64; 3] {
    if st.vehicle_w <= 50.0 {
        return [0.0; 3];
    }
    let ocpp_only = st.ocpp_ev.charging && st.ev.charging_w <= 50.0;
    if ocpp_only {
        if let Some(car) = ocpp_car_phase_a(st) {
            return car;
        }
    }
    let phases = if ocpp_only && st.ocpp_ev.phases > 0 {
        st.ocpp_ev.phases
    } else {
        gun_phases.max(1)
    };
    let a = st.vehicle_w / (230.0 * f64::from(phases));
    if phases == 1 {
        [a, 0.0, 0.0]
    } else {
        [a, a, a]
    }
}

/// Measured car current per phase (L1–L3), A, while an OCPP wallbox is
/// charging; a phase without a reading falls back to `power_w / (230 * phases)`.
fn ocpp_car_phase_a(st: &State) -> Option<[f64; 3]> {
    if !st.ocpp_ev.charging || st.ocpp_ev.power_w <= 50.0 {
        return None;
    }
    let phases = f64::from(st.ocpp_ev.phases.max(1));
    let est = st.ocpp_ev.power_w / (230.0 * phases);
    Some(std::array::from_fn(|i| {
        st.ocpp_ev.phase_a[i].filter(|a| *a >= 0.5).unwrap_or(est)
    }))
}

/// Signed per-phase current at the grid connection (+ import, - export), A.
/// A front-of-meter wallbox's draw is added because the meter cannot see it;
/// behind the meter the reading already includes the car. None without a meter.
pub fn connection_phase_a(st: &State) -> Option<[f64; 3]> {
    if !st.meter.available {
        return None;
    }
    let car = if st.ocpp_ev.unmetered {
        ocpp_car_phase_a(st)
    } else {
        None
    };
    Some(std::array::from_fn(|i| {
        let m = if st.meter.power_w[i] < 0 {
            -st.meter.current_a[i]
        } else {
            st.meter.current_a[i]
        };
        m + car.map_or(0.0, |c| c[i])
    }))
}

/// Current on the busiest phase at the grid connection, A, in the direction
/// of `grid_display_w` (import by default, export when below -20 W).
pub fn grid_phase_amps(st: &State, grid_display_w: f64) -> Option<f64> {
    let p = connection_phase_a(st)?;
    let a = if grid_display_w < -20.0 {
        -p.iter().copied().fold(f64::INFINITY, f64::min)
    } else {
        p.iter().copied().fold(f64::NEG_INFINITY, f64::max)
    };
    Some(a.max(0.0))
}

/// Current on the busiest phase of the household load, A. This is what the
/// panel's "Addition" row shows in ampere mode.
///
/// At the house AC bus, `connection − car` only equals the household load
/// while solar and battery are idle: grid power charging the battery still
/// passes the meter, while solar and battery discharge feed the house
/// without passing it. Add both so a charging battery is not reported as
/// house load (and a solar/battery-powered house does not read 0 A).
pub fn house_phase_amps(st: &State, gun_phases: u32) -> Option<f64> {
    let conn = connection_phase_a(st)?;
    // `connection_phase_a` adds the car when front-of-meter and the meter
    // already includes it when behind, so subtract it either way.
    let car = vehicle_phase_a(st, gun_phases);
    let pv_a = st.pv.power_w.max(0.0) / AC_PHASE_VA;
    // +battery_w = charging (a sink on the house bus); − = discharging (a source).
    let bat_a = st.battery.power_w / AC_PHASE_VA;
    let max_a = (0..3)
        .map(|i| (conn[i] - car[i] + pv_a - bat_a).max(0.0))
        .fold(0.0_f64, f64::max);
    Some(max_a)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct State {
    pub updated_at: u64,
    pub grid: PowerReading,
    pub battery: BatteryState,
    pub inverters: Vec<InverterState>,
    pub pv: PvState,
    /// External solar inverter (Modbus TCP), separate from the unit's own PV.
    #[serde(default)]
    pub external_pv: ExternalPvState,
    pub load: PowerReading,
    /// Inverter register family the poller detected ("hisolar"/"bst"),
    /// empty until the auto-probe answered. An explicit
    /// `hardware.inverter_family` config pins it and this stays empty.
    #[serde(default)]
    pub inverter_family: String,
    /// Total inverter -> AC line output ("keep-on"/backup circuits), summed
    /// over all inverters. Vendor channel `KeepOn` = hermes
    /// `RetrieveOutputToLine`, register 0x0FBF of the 0x0FA0 block
    /// (docs/REGISTERS.md).
    #[serde(default)]
    pub keepon_w: f64,
    /// EV charging load. This unit has a built-in EV charger that has never
    /// been used while we have been connected: its serial port answers
    /// nothing (vendor logs report "ev gun is not connected"), so this
    /// stays 0 until it is used and observed with the vendor stack
    /// (docs/ISSUES.md #1).
    #[serde(default)]
    pub vehicle_w: f64,
    pub mcu: McuState,
    pub can: CanState,
    pub prices: PricesState,
    pub solar: SolarState,
    pub meter: MeterState,
    /// Best plausible grid frequency across the meter and inverters, Hz
    /// (0 = unknown), refreshed on every telemetry update.
    #[serde(default)]
    pub grid_freq_hz: f64,
    #[serde(default)]
    pub ev: EvState,
    /// External OCPP wallbox (separate from the built-in RS485 gun above).
    #[serde(default)]
    pub ocpp_ev: OcppEvState,
    // [gridrewards] seam: remove this field (and `mod gridrewards`) to drop
    // grid rewards entirely.
    #[serde(default)]
    pub gridrewards: crate::gridrewards::Status,
    pub faults: Vec<String>,
    pub policy: PolicyInfo,
    pub control: ControlInfo,
    #[serde(default)]
    pub sleep: SleepInfo,
    #[serde(default)]
    pub derate: DerateInfo,
    /// Raw register windows keyed by block name (e.g. "0x0fa0"),
    /// hex-encoded, for the web UI's raw-registers view and map validation.
    pub raw: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ExternalPvState {
    pub enabled: bool,
    pub connected: bool,
    /// Time of the last successful read.
    pub updated_at: u64,
    pub model: String,
    pub status: String,
    pub ac_power_w: f64,
    pub dc_power_w: f64,
    pub lifetime_kwh: f64,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PvState {
    pub power_w: f64,
    pub mppts: u32,
}

/// One event of the driver's log: time, level, source, message, plus the
/// sequence number and category the log viewer filters by (see `eventlog`).
pub use crate::eventlog::Entry as Event;

/// Fill `state.load` from the energy balance when there is no direct inverter
/// load reading (0): household consumption = PV + grid(net,+import) − battery
/// (+charge ⇒ subtract, discharging ⇒ add). Call after battery or grid
/// updates so both are current.
pub fn derive_load(st: &mut State) {
    // Recompute whenever load is not a direct inverter reading. A real
    // reading (derived=false and non-zero) is kept.
    if !st.load.derived && st.load.net_w != 0.0 {
        return;
    }
    let inv = st.pv.power_w + st.grid.net_w - st.battery.power_w;
    // A verified, fresh external AC group can explain strong negative net
    // demand. Without that evidence retain the original stale/glitch guard.
    if inv < -2000.0 {
        if let Some((external, 1.0)) = crate::acsolar::snapshot() {
            derive_load_with_external(st, external);
        }
        return;
    }
    // Sanity: the balance can go this wrong when one input is stale or
    // misdecoded (a frozen grid value plus an 8 kW charge spike produced
    // -7.6 kW "load" live). Keep the previous value instead of publishing
    // nonsense; the next consistent update recomputes.
    if !(-2000.0..=50000.0).contains(&inv) {
        return;
    }
    st.load.net_w = inv;
    st.load.derived = true;
}

/// Also used on a private candidate snapshot by the complete-group collector,
/// before its consistency check. This breaks the frozen-load rejection loop
/// without publishing any unvalidated watts or changing direct load readings.
pub(crate) fn derive_load_with_external(st: &mut State, external: f64) {
    if !st.load.derived && st.load.net_w != 0.0 {
        return;
    }
    if let Some(balance) = crate::acsolar::net_export_balance(st, external) {
        st.load.net_w = balance;
        st.load.derived = true;
    }
}

/// "Addition": the household load left over once the known sinks are
/// subtracted, per the owner's balance
/// Addition = Solar + Grid + Battery − (Vehicle + KeepOn) under this
/// driver's signs (+grid import, +battery charge ⇒ consumption terms move
/// load, charge is a sink): Addition = PV + Grid − Battery − Vehicle −
/// KeepOn. With `load` derived by `derive_load` this is
/// load − vehicle − keepon.
#[cfg(test)]
pub fn addition_w(st: &State) -> f64 {
    st.pv.power_w + st.grid.net_w - st.battery.power_w - st.vehicle_w - st.keepon_w
}

/// Plausible AC grid frequency window (Hz): 50 Hz (Europe) and 60 Hz
/// (North America) nominal bands with generous fault margins. Anything
/// outside it (0, register garbage, comms noise) is treated as unknown so
/// frequency-responsive control never reacts to a bad sample.
pub fn plausible_grid_freq_hz(hz: f64) -> bool {
    hz.is_finite() && (45.0..=65.0).contains(&hz)
}

impl State {
    /// Best plausible grid frequency reading, Hz: the grid meter first (when
    /// available), then an inverter's high-resolution balancing register
    /// (mHz on HiSolar `0x0FB2`), then the inverter's display frequency.
    pub fn best_grid_frequency_hz(&self) -> Option<f64> {
        if self.meter.available && plausible_grid_freq_hz(self.meter.freq_hz) {
            return Some(self.meter.freq_hz);
        }
        self.inverters
            .iter()
            .map(|i| i.balancing_freq_hz)
            .find(|&f| plausible_grid_freq_hz(f))
            .or_else(|| {
                self.inverters
                    .iter()
                    .map(|i| i.frequency_hz)
                    .find(|&f| plausible_grid_freq_hz(f))
            })
    }
}

pub fn now_unix() -> u64 {
    #[cfg(test)]
    if let Some(now) = solar0407_tests::test_now() {
        return now;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Small noise filter for a power signal: median-of-3 (drops a lone spike or
/// dropout) blended with a 3-sample moving average, with a fast reset when the
/// value steps by more than `STEP_W` so genuine load changes are not delayed.
/// Median-only mode (`mean=false`) avoids double-filtering lag on derived
/// signals. Ported from Joel Agrell's fork (`SignalFilter`) for the grid,
/// battery and PV readings.
#[derive(Clone, Debug)]
#[allow(dead_code)] // reusable; produced here, wired to signals incrementally
pub struct SignalFilter {
    window: std::collections::VecDeque<f64>,
    mean: bool,
}
impl Default for SignalFilter {
    fn default() -> Self {
        Self {
            window: std::collections::VecDeque::new(),
            mean: true,
        }
    }
}
#[allow(dead_code)] // reusable; wired to signals incrementally
impl SignalFilter {
    pub fn new(mean: bool) -> Self {
        Self {
            window: std::collections::VecDeque::new(),
            mean,
        }
    }
    pub fn push(&mut self, x: f64) -> f64 {
        const STEP_W: f64 = 400.0;
        // Confirm a big step with a 2nd agreeing sample before resetting, so a
        // single bad reading does not jump the output.
        if let Some(&last) = self.window.back() {
            if (x - last).abs() > STEP_W {
                // second big sample in a row -> real step, drop history
                if self.window.len() >= 2
                    && (self.window[self.window.len() - 2] - last).abs() > STEP_W
                {
                    self.window.clear();
                }
            }
        }
        self.window.push_back(x);
        while self.window.len() > 3 {
            self.window.pop_front();
        }
        let mut v: Vec<f64> = self.window.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = v[v.len() / 2];
        if !self.mean || v.len() < 3 {
            return median;
        }
        // Blend median with the mean only when the samples agree (no single
        // wild outlier); otherwise trust the median so one spike is rejected.
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        let spread = v[v.len() - 1] - v[0];
        if spread.abs() > 0.5 * mean.abs().max(400.0) {
            median
        } else {
            (median + mean) / 2.0
        }
    }
}

struct Inner {
    state: State,
    subs: Vec<SyncSender<State>>,
}

pub struct Store {
    inner: Mutex<Inner>,
    /// The event log has its own lock: OCPP lines are captured into it while
    /// the charge point link is locked, and the web UI reads it often.
    log: Arc<crate::eventlog::EventLog>,
}

impl Store {
    pub fn new() -> Arc<Store> {
        Arc::new(Store {
            inner: Mutex::new(Inner {
                state: State::default(),
                subs: Vec::new(),
            }),
            log: crate::eventlog::EventLog::new(),
        })
    }

    /// Apply `f` and hand the new state to the subscribers. The state is
    /// large (prices, plan), so it is only copied when someone listens, and
    /// not at all for the caller: this runs several times a second on a
    /// 1-core CPU. (Ported from Hannes Westman's fork.)
    pub fn update(&self, f: impl FnOnce(&mut State)) {
        let (st, subs) = {
            let mut g = self.inner.lock().unwrap();
            f(&mut g.state);
            g.state.updated_at = now_unix();
            g.state.grid_freq_hz = g.state.best_grid_frequency_hz().unwrap_or(0.0);
            if g.subs.is_empty() {
                return;
            }
            (g.state.clone(), g.subs.clone())
        };
        for s in subs {
            let _ = s.try_send(st.clone()); // slow consumer: drop, next update follows
        }
    }

    /// Record a diagnostic on a silent CAN cycle without dating old samples as new.
    pub(crate) fn set_stuck_seats(&self, seats: Vec<(u8, u8)>) {
        self.inner.lock().unwrap().state.can.stuck = seats;
    }

    /// Store the cabinets' status answers, limited to the currently requested
    /// roster `keep`; a silent but still-requested cabinet keeps its last one
    /// with its original `last_seen`. Not a bank measurement, so `updated_at`
    /// stays as it is.
    pub(crate) fn set_cabinets(
        &self,
        answers: Vec<CabinetStatus>,
        keep: &std::collections::BTreeSet<u8>,
    ) {
        let mut g = self.inner.lock().unwrap();
        let known = &mut g.state.can.cabinets;
        known.retain(|c| keep.contains(&c.cabinet));
        for a in answers {
            if !keep.contains(&a.cabinet) {
                continue;
            }
            match known.iter_mut().find(|c| c.cabinet == a.cabinet) {
                Some(old) => *old = a,
                None => known.push(a),
            }
        }
        known.sort_by_key(|c| c.cabinet);
    }

    // Discovery is not a measurement. Do not refresh updated_at here.
    pub(crate) fn track_seats(&self, seats: &[(u8, u8)]) {
        let mut g = self.inner.lock().unwrap();
        let can = &mut g.state.can;
        can.active_poll = true;
        for seat in seats {
            if !can.expected_seats.contains(seat) {
                can.expected_seats.push(*seat);
            }
        }
    }

    /// Raise (unix time) or end (0) the water alarm in tests.
    #[cfg(test)]
    pub(crate) fn set_water_since(&self, since: u64) {
        self.inner.lock().unwrap().state.can.water_since = since;
    }

    /// Update state fields without dating old battery samples as new
    /// (`updated_at` stays as it is). Subscribers are notified so MQTT/web
    /// consumers see alarm/switch-status transitions promptly.
    pub(crate) fn update_no_ts(&self, f: impl FnOnce(&mut State)) {
        let (st, subs) = {
            let mut g = self.inner.lock().unwrap();
            f(&mut g.state);
            if g.subs.is_empty() {
                return;
            }
            (g.state.clone(), g.subs.clone())
        };
        for s in subs {
            let _ = s.try_send(st.clone());
        }
    }

    /// Like [`Self::update_no_ts`], restricted to `can` fields.
    pub(crate) fn update_can(&self, f: impl FnOnce(&mut CanState)) {
        self.update_no_ts(|s| f(&mut s.can));
    }

    /// Test helper: set a realistic active water alarm with an explicit
    /// monotonic switch-off due instant (never `water_since = 1` in 1970).
    #[cfg(test)]
    pub(crate) fn set_water_alarm_for_test(
        &self,
        active: bool,
        switch_after: Option<std::time::Instant>,
    ) {
        self.update_can(|c| {
            c.water_since = if active {
                crate::telemetry::now_unix().max(1)
            } else {
                0
            };
            c.water_switch_after = switch_after;
        });
    }

    pub(crate) fn bank_ready(&self, active: bool) -> bool {
        let g = self.inner.lock().unwrap();
        let can = &g.state.can;
        (!active || can.active_poll) && crate::can_poll::bank_ready(can, now_unix())
    }

    pub fn current(&self) -> State {
        self.inner.lock().unwrap().state.clone()
    }

    /// Time of the newest grid-meter sample, without copying the state.
    pub fn meter_updated_at(&self) -> u64 {
        self.inner.lock().unwrap().state.meter.updated_at
    }

    /// Buffered(1) subscription; the channel disconnects when the receiver
    /// is dropped.
    pub fn subscribe(&self) -> Receiver<State> {
        let (tx, rx) = sync_channel(1);
        self.inner.lock().unwrap().subs.push(tx);
        rx
    }

    /// Append to the in-memory ring AND to stderr. The systemd unit sends
    /// stderr to `driver-stderr.log`, so every event is readable with
    /// `journalctl`-style tailing (and by anyone with SSH) without the web
    /// login — the ring alone made live debugging blind.
    pub fn add_event(&self, level: &str, source: &str, msg: impl Into<String>) {
        let msg = msg.into();
        eprintln!("{level} [{}] {msg}", source);
        crate::logship::emit(level, source, &msg);
        self.log.push(level, source, &msg);
    }

    /// The last 200 events that are not debug lines, oldest first.
    pub fn events(&self) -> Vec<Event> {
        self.log.recent(crate::eventlog::RECENT)
    }

    /// The whole log, for `GET /api/v1/log` and for the OCPP capture sink.
    pub fn log(&self) -> &Arc<crate::eventlog::EventLog> {
        &self.log
    }
}

#[cfg(test)]
mod derive_load_tests {
    use super::*;

    #[test]
    fn best_grid_frequency_prefers_meter_then_mhz_then_display() {
        let mut st = State::default();
        assert_eq!(st.best_grid_frequency_hz(), None);
        st.inverters.push(InverterState {
            frequency_hz: 50.01,
            balancing_freq_hz: 50.042,
            ..Default::default()
        });
        assert_eq!(st.best_grid_frequency_hz(), Some(50.042));
        st.inverters[0].balancing_freq_hz = 0.0; // missing mHz register
        assert_eq!(st.best_grid_frequency_hz(), Some(50.01));
        st.meter.available = true;
        st.meter.freq_hz = 49.98;
        assert_eq!(st.best_grid_frequency_hz(), Some(49.98));
        // Implausible register junk is rejected in favour of a sane fallback.
        st.meter.freq_hz = 50000.0;
        assert_eq!(st.best_grid_frequency_hz(), Some(50.01));
    }

    #[test]
    fn display_car_addition_follows_the_setting_and_the_draw() {
        let mut st = State::default();
        // Behind the meter: the grid reading already contains the car —
        // nothing is added.
        st.ocpp_ev.unmetered = false;
        st.ocpp_ev.charging = true;
        st.ocpp_ev.power_w = 5500.0;
        assert_eq!(display_car_w(&st), 0.0);
        // In front of the meter: the draw is added while the car draws.
        st.ocpp_ev.unmetered = true;
        assert_eq!(display_car_w(&st), 5500.0);
        // An open but finished transaction (no draw) adds nothing.
        st.ocpp_ev.power_w = 0.0;
        assert_eq!(display_car_w(&st), 0.0);
        // Idle-level noise does not either.
        st.ocpp_ev.charging = true;
        st.ocpp_ev.power_w = 20.0;
        assert_eq!(display_car_w(&st), 0.0);
    }

    #[test]
    fn load_accounts_for_battery_disregarding_order() {
        let mut st = State::default();
        // Meter/grid updates first, battery not yet known (0).
        st.grid.net_w = 579.0;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 579.0); // grid only, so far
                                          // Battery arrives later (discharging -163.65 W). Derived load must
                                          // RECOMPUTE (this was the bug: it stayed 579).
        st.battery.power_w = -163.65;
        derive_load(&mut st);
        assert!(
            (st.load.net_w - (579.0 + 163.65)).abs() < 0.01,
            "load {}",
            st.load.net_w
        );
    }

    #[test]
    fn direct_reading_is_kept() {
        let mut st = State::default();
        st.load.net_w = 500.0;
        st.load.derived = false; // direct inverter reading
        st.grid.net_w = 1000.0;
        st.battery.power_w = -200.0;
        derive_load(&mut st);
        assert_eq!(st.load.net_w, 500.0); // not overwritten
    }

    #[test]
    fn charging_battery_is_subtracted() {
        let mut st = State::default();
        st.grid.net_w = 1000.0;
        st.battery.power_w = 400.0; // charging from grid
        derive_load(&mut st);
        assert!((st.load.net_w - 600.0).abs() < 0.01, "{}", st.load.net_w);
    }

    #[test]
    fn addition_is_the_balance_residual() {
        // Live-like window: grid import 2021 W, battery charging 1222 W,
        // no PV, no keep-on, no EV => addition = household 799 W.
        let mut st = State::default();
        st.grid.net_w = 2021.0;
        st.battery.power_w = 1222.0;
        assert!(
            (addition_w(&st) - 799.0).abs() < 0.01,
            "{}",
            addition_w(&st)
        );
        // Keep-on and vehicle sinks subtract out.
        st.keepon_w = 150.0;
        st.vehicle_w = 3600.0;
        assert!((addition_w(&st) - (799.0 - 150.0 - 3600.0)).abs() < 0.01);
        // With PV producing, addition grows.
        st.keepon_w = 0.0;
        st.vehicle_w = 0.0;
        st.pv.power_w = 800.0;
        st.grid.net_w = -100.0; // exporting
        assert!((addition_w(&st) - (800.0 - 100.0 - 1222.0)).abs() < 0.01);
    }

    #[test]
    fn signal_filter_drops_a_single_spike() {
        let mut f = SignalFilter::default();
        assert!((f.push(1000.0) - 1000.0).abs() < 1.0);
        assert!((f.push(1000.0) - 1000.0).abs() < 1.0);
        // one wild spike is filtered out by the median
        let out = f.push(9000.0);
        assert!(out < 2000.0, "single spike should be damped: {out}");
    }

    #[test]
    fn signal_filter_reacts_to_a_sustained_step() {
        let mut f = SignalFilter::default();
        f.push(1000.0);
        f.push(1000.0);
        f.push(1000.0);
        // two big samples in a row -> real step, window resets, output follows
        f.push(5000.0);
        let out = f.push(5000.0);
        assert!(out > 4000.0, "sustained step should be followed: {out}");
    }
}

#[cfg(test)]
mod flow_ampere_tests {
    use super::*;

    fn metered(current_a: [f64; 3], power_w: [i32; 3]) -> State {
        State {
            meter: MeterState {
                available: true,
                current_a,
                power_w,
                net_w: power_w.iter().map(|&w| f64::from(w)).sum(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn battery_charging_from_grid_is_not_counted_as_house_load() {
        // Live 2026-12-21: 1066 W import, 168 W into the battery, no PV/EV.
        // Before the fix, house_phase_amps returned the meter's 2.74 A — the
        // exact same figure as grid_phase_amps, so the flow never balanced.
        let mut st = metered([2.74, 2.23, 2.27], [403, 349, 312]);
        st.grid.net_w = 1066.0;
        st.battery.power_w = 168.16;
        st.load.net_w = 1066.0 - 168.16;
        st.load.derived = true;

        let grid_a = grid_phase_amps(&st, st.grid.net_w).unwrap();
        let house_a = house_phase_amps(&st, 3).unwrap();
        let bat_a = st.battery.power_w / AC_PHASE_VA;
        assert!((grid_a - 2.74).abs() < 1e-9, "grid {grid_a}");
        assert!((house_a - (2.74 - bat_a)).abs() < 1e-9, "house {house_a}");
        assert!((house_a + bat_a - grid_a).abs() < 1e-9);
    }

    #[test]
    fn solar_and_battery_discharge_feed_the_house_without_grid_import() {
        // 2070 W of solar on a quiet 3-phase house, grid at 0 W: the house
        // draws 3 A per phase even though the grid connection carries nothing.
        let mut st = metered([0.0, 0.0, 0.0], [0, 0, 0]);
        st.pv.power_w = 2070.0;
        st.load.net_w = 2070.0;
        st.load.derived = true;
        let house_a = house_phase_amps(&st, 3).unwrap();
        assert!((house_a - 3.0).abs() < 1e-9, "solar house {house_a}");

        // 1380 W from the battery (discharging), no PV, no grid import: 2 A/phase.
        st.pv.power_w = 0.0;
        st.battery.power_w = -1380.0;
        st.load.net_w = 1380.0;
        let house_a = house_phase_amps(&st, 3).unwrap();
        assert!((house_a - 2.0).abs() < 1e-9, "battery house {house_a}");
    }

    #[test]
    fn exporting_solar_still_leaves_the_house_consumption_on_the_bus() {
        // 3000 W PV, 2000 W house load, 1000 W exported: meter power is
        // negative on every phase (current registers stay magnitudes), so
        // connection − car alone clamped to 0 A.
        let mut st = metered([1.45, 1.45, 1.45], [-333, -333, -333]);
        st.pv.power_w = 3000.0;
        st.load.net_w = 2000.0;
        st.load.derived = true;
        let house_a = house_phase_amps(&st, 3).unwrap();
        let expected = 3000.0 / AC_PHASE_VA - 1.45;
        assert!((house_a - expected).abs() < 1e-9, "export house {house_a}");
    }

    #[test]
    fn built_in_gun_behind_the_meter_is_subtracted_from_house_load() {
        // Built-in 3-phase gun at 6 A/phase (4140 W) plus 500 W of house load:
        // the meter sees ~8.17 A/phase, of which 6 A/phase is the car.
        let mut st = metered([8.17, 8.17, 8.17], [1876, 1876, 1876]);
        st.ev.enabled = true;
        st.ev.charging_w = 4140.0;
        st.vehicle_w = 4140.0;
        st.load.net_w = 500.0 + 4140.0;
        st.load.derived = true;
        let house_a = house_phase_amps(&st, 3).unwrap();
        assert!((house_a - (8.17 - 6.0)).abs() < 1e-9, "house {house_a}");
    }

    #[test]
    fn front_of_meter_charger_solar_and_battery_charge_balance_together() {
        // Front-of-meter wallbox at 6 A/phase, 1000 W PV, 690 W into the
        // battery, 500 W house load: meter imports the 190 W net shortfall.
        let mut st = metered([0.28, 0.28, 0.28], [63, 63, 63]);
        st.pv.power_w = 1000.0;
        st.battery.power_w = 690.0;
        st.ocpp_ev.enabled = true;
        st.ocpp_ev.unmetered = true;
        st.ocpp_ev.charging = true;
        st.ocpp_ev.phases = 3;
        st.ocpp_ev.power_w = 4140.0;
        st.ocpp_ev.phase_a = [Some(6.0), Some(6.0), Some(6.0)];
        st.vehicle_w = 4140.0;
        st.load.net_w = 500.0;
        st.load.derived = true;

        let grid_a = grid_phase_amps(&st, 4330.0).unwrap();
        let house_a = house_phase_amps(&st, 3).unwrap();
        let car_a = vehicle_amps(&st, 3).unwrap();
        let pv_a = st.pv.power_w / AC_PHASE_VA;
        let bat_a = st.battery.power_w / AC_PHASE_VA;
        // grid_phase_amps sums front-of-meter car + meter draw on the busiest
        // phase (0.28 + 6.0); check the total against PV + behind-meter import.
        assert!((grid_a - (6.0 + 0.28)).abs() < 1e-9, "grid {grid_a}");
        assert!(
            (house_a - 500.0 / AC_PHASE_VA).abs() < 0.01,
            "house {house_a}"
        );
        // Within the meter's 0.01 A current-register resolution.
        assert!(
            (house_a + car_a + bat_a - (pv_a + grid_a)).abs() < 0.01,
            "balance: {house_a} + {car_a} + {bat_a} != {pv_a} + {grid_a}"
        );
    }
}

#[cfg(test)]
#[path = "solar0407_tests.rs"]
pub(crate) mod solar0407_tests;
