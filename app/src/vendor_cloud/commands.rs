// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Vendor command policy and response payloads for the vendor_cloud leg.
//
// Two command planes reach the driver over the e2e relay (docs/PROTOCOL.md
// §5b): app-shaped UserConn frames (`F1` proxy) and cloud-shaped CloudConn
// frames (`A0 = "SERVER"`, JSON body, the vendor `cloudr` router).
//
// The policy here is deliberately narrow and *pure*: everything that is
// decided offline (may we answer this? which verb runs?) lives in this file
// and is unit-tested; the UDP loop in `mod.rs` only decrypts, dispatches and
// encrypts.
//
// Rail recap (the module doc in mod.rs has the long form):
//   * destructive vendor commands (reboot/reset family) and the vendor
//     remote-access channel (`dc_act`) are NEVER answered;
//   * OTA/upgrade commands are ACKed as installed without anything being
//     installed (`ack_ota`; no firmware is ever downloaded or flashed);
//   * vendor control writes only run behind `control = true` (default off)
//     and land in the driver's own command funnel — the same gated path the
//     web UI, MQTT and HA use — never a second control loop;
//   * response payloads are built from the driver's own telemetry state, in
//     the exact wire layouts the vendor clients parse (verified by
//     round-tripping through the lce-proto decoders in the tests).

use lce_proto::cmds;

use crate::telemetry::State;

/// What the leg is allowed to do with vendor commands. Defaults live in
/// `VendorCloudConfig::default`.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Answer diagnostic/state reads (battery, cabinet, inverter, power
    /// flow, override/reserve/reward state) from the driver's telemetry.
    pub diagnostics: bool,
    /// Accept vendor control writes: the 96-slot override table (0x1A) and
    /// the vendor grid-reward schedule verbs (set_fcr_schedule family).
    /// Everything lands in the driver's own command funnel.
    pub control: bool,
    /// ACK OTA/upgrade commands as installed without installing anything.
    pub ack_ota: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            diagnostics: true,
            control: false,
            ack_ota: true,
        }
    }
}

/// What to do with one incoming command.
#[derive(Debug, PartialEq)]
pub enum Decision {
    /// Build the response payload from state and send it as a data reply.
    Read,
    /// A `0x1A` override write: decrypt and feed the driver's
    /// `set_override` funnel (control gate applies).
    OverrideWrite,
    /// A `0x01` emergency-charge write: start/stop the driver's manual
    /// `boost` window (control gate applies). Disabling returns to whatever
    /// planner/mode was active before.
    EmergencyChargeWrite,
    /// A reserve-mode selection write (`0x19` / clustering `0x68`): record
    /// the vendor app's display choice (Scheduled Mode vs Emaldo AI) without
    /// changing the driver's own planner/mode.
    ReserveModeWrite,
    /// Accepted write we only record (VPP on/off, selling protection):
    /// send a bare ack, never actuate hardware.
    RecordOnly(&'static str),
    /// Send a bare vendor-style response ack.
    Ack,
    /// Run a JSON verb through the driver command dispatcher and reply with
    /// a `{"cmd":…,"code":…}` JSON body (vendor grid-reward schedule verbs).
    Dispatch,
    /// Drop, with the reason for the (rate-limited) log.
    Ignore(&'static str),
}

/// App-shaped (UserConn) command decision. `mode 0xA0` entries are
/// subscribes whose answer the relay holds; `mode 0x10` are direct reads.
pub fn user_decision(cmd: [u8; 2], p: &Policy) -> Decision {
    const D: &str = "diagnostics disabled";
    const C: &str = "control disabled";
    match cmd {
        // -- diagnostics reads (real data from telemetry) --
        [0x30, 0xA0]
        | [0x02, 0xA0]
        | [0x65, 0xA0]
        | [0x00, 0x10]
        | [0x01, 0x10]
        | [0x02, 0x10]
        | [0x05, 0x10]
        | [0x06, 0x10]
        | [0x04, 0x10]
        | [0x07, 0xA0]
        | [0x0C, 0x10]
        | [0x0D, 0x10]
        | [0x0E, 0x10]
        | [0x10, 0xA0]
        | [0x11, 0xA0]
        | [0x16, 0xA0]
        | [0x71, 0xA0]
        | [0x17, 0xA0]
        | [0x93, 0xA0]
        | [0x1B, 0xA0]
        | [0x92, 0xA0]
        | [0x46, 0xA0]
        | [0x20, 0xA0]
        | [0x25, 0xA0]
        | [0x33, 0xA0]
        | [0x43, 0xA0]
        | [0x47, 0xA0]
        | [0x52, 0xA0] => {
            if p.diagnostics {
                Decision::Read
            } else {
                Decision::Ignore(D)
            }
        }
        // -- reward/balance state reads --
        [0x45, 0xA0]
        | [0x06, 0xA0]
        | [0x5F, 0xA0]
        | [0x81, 0xA0]
        | [0x5B, 0xA0]
        | [0x18, 0xA0]
        | [0x67, 0xA0]
        | [0x5C, 0xA0] => {
            if p.diagnostics {
                Decision::Read
            } else {
                Decision::Ignore(D)
            }
        }
        // -- control writes, gated --
        [0x1A, 0xA0] | [0x91, 0xA0] => {
            if p.control {
                Decision::OverrideWrite
            } else {
                Decision::Ignore(C)
            }
        }
        [0x01, 0xA0] | [0x64, 0xA0] => {
            if p.control {
                Decision::EmergencyChargeWrite
            } else {
                Decision::Ignore(C)
            }
        }
        [0x19, 0xA0] | [0x68, 0xA0] => {
            if p.control {
                Decision::ReserveModeWrite
            } else {
                Decision::Ignore(C)
            }
        }
        [0x05, 0xA0] => {
            if p.control {
                Decision::RecordOnly("vpp")
            } else {
                Decision::Ignore(C)
            }
        }
        [0x5E, 0xA0] => {
            if p.control {
                Decision::RecordOnly("selling protection")
            } else {
                Decision::Ignore(C)
            }
        }
        // EV / peak writes: not mapped, ignored even with control on — they
        // have no safe driver equivalent yet.
        _ => Decision::Ignore(UNKNOWN_DIRECTIVE),
    }
}

/// The catch-all ignore reason for opcodes outside the answer catalogue —
/// these are captured verbatim (`plan::log_directive`) so new vendor
/// directives surface instead of vanishing.
pub const UNKNOWN_DIRECTIVE: &str = "not in the answer catalogue";

/// Cloud (CloudConn) command decision by the JSON `cmd` name.
pub fn server_decision(name: &str, p: &Policy) -> Decision {
    let n = name.to_ascii_lowercase();
    if n.is_empty() {
        return Decision::Ignore("server frame without a cmd name");
    }
    // The vendor remote-support channel: never, under any flag.
    if n.contains("dc_act") || n.contains("diag") {
        return Decision::Ignore("remote-access channel is never answered");
    }
    // Destructive actions: ignored loudly. Rebooting or resetting hardware
    // under driver control must never happen from the vendor side.
    if n.contains("reboot") || n.contains("reset") || n.contains("restart") {
        return Decision::Ignore("destructive vendor command ignored");
    }
    // OTA: acknowledge as installed, install nothing.
    if n.contains("upgrade") || n.contains("ota") || n.contains("firmware") {
        return if p.ack_ota {
            Decision::Ack
        } else {
            Decision::Ignore("ack_ota disabled")
        };
    }
    // Grid-reward schedules: the vendor's MQTT verbs, which the driver's
    // gridrewards engine natively implements. Routed through the same
    // command funnel as MQTT.
    if matches!(
        n.as_str(),
        "set_fcr_schedule"
            | "set_complex_fcr_schedule"
            | "set_fcr_complex_schedule"
            | "set_mfrr_schedule"
            | "set_mfrr_eam_schedule"
            | "del_fcr_tasks"
    ) {
        return if p.control {
            Decision::Dispatch
        } else {
            Decision::Ignore("control disabled")
        };
    }
    Decision::Ignore("unknown server verb")
}

// ---------------------------------------------------------------------------
// Response payload builders — exact inverse of the lce-proto decoders.
// ---------------------------------------------------------------------------

fn p16(v: i32) -> [u8; 2] {
    (v.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes()
}
fn u16le(v: u32) -> [u8; 2] {
    (v as u16).to_le_bytes()
}
fn celsius_to_dkelvin(c: f64) -> u16 {
    ((c + 273.15) * 10.0).clamp(0.0, 65535.0) as u16
}

/// `0x30` power flow (22 bytes, powers in ×100 W; the loads are derived the
/// same way the e-ink panel does). The vendor counts what flows into the
/// house as positive: grid import, solar and battery DISCHARGE are positive,
/// the loads and the EV are negative, and together they add up to zero. Our
/// own battery figure is positive while charging, so it is negated here.
#[allow(clippy::too_many_arguments)]
pub fn power_flow_payload(
    battery_w: f64,
    solar_w: f64,
    grid_w: f64,
    house_load_w: f64,
    vehicle_w: f64,
    keepon_w: f64,
    thirdparty_pv_on: bool,
    grid_valid: bool,
    bsensor_valid: bool,
) -> Vec<u8> {
    let w = |v: f64| p16(v as i32 / 100);
    // Balance residual: what the house circuits take beyond battery, EV and
    // keep-on (the e-ink panel's "Addition" row).
    let addition = (solar_w + grid_w - battery_w - vehicle_w - keepon_w).max(0.0);
    let other = (house_load_w - addition).max(0.0);
    let mut p = Vec::with_capacity(22);
    p.extend_from_slice(&w(-battery_w));
    p.extend_from_slice(&w(solar_w));
    p.extend_from_slice(&w(grid_w));
    p.extend_from_slice(&w(-addition));
    p.extend_from_slice(&w(-other));
    p.extend_from_slice(&w(-vehicle_w));
    p.extend_from_slice(&u16le(0)); // ip2
    p.extend_from_slice(&u16le(0)); // op2
    p.push(u8::from(grid_valid));
    p.push(u8::from(bsensor_valid));
    p.push(0); // solar_efficiency
    p.push(u8::from(thirdparty_pv_on));
    // dual_power: a real unit repeats the additional load here.
    p.extend_from_slice(&w(-addition));
    p
}

fn lp_string(s: &str) -> Vec<u8> {
    let mut v = vec![s.len() as u8];
    v.extend_from_slice(s.as_bytes());
    v
}

/// Live CAN packs, in the vendor app's stable pack order. The CAN layer
/// seats are `(cabinet, position)` with positions starting at 1; the app
/// indexes cabinets from 0 and its main cabinet has three slots (positions
/// 0–2), so the reply builder maps them down when answering app reads.
/// Only fresh, clock-sane samples count (`0 < last_seen <= now` and age at
/// most `PACK_STALE_SECS`) with meaningful pack telemetry — stale packs from
/// a removed cabinet or a future-dated sample after an NTP step must not be
/// presented to the app as live modules.
fn live_packs(st: &State, now: u64) -> Vec<&crate::telemetry::CanBattery> {
    let mut v: Vec<&crate::telemetry::CanBattery> = st
        .can
        .batteries
        .iter()
        .filter(|p| {
            p.last_seen > 0
                && p.last_seen <= now
                && now.saturating_sub(p.last_seen) <= crate::can_poll::PACK_STALE_SECS
                && (p.voltage_mv > 0 || p.soc_percent > 0)
        })
        .collect();
    v.sort_by_key(|p| (p.cabinet, p.position));
    v
}

/// Per-pack usable capacity in Wh (same weight as `can::apply_bank`).
fn pack_capacity_wh(p: &crate::telemetry::CanBattery) -> u16 {
    let mv = if p.voltage_mv > 0 {
        f64::from(p.voltage_mv)
    } else {
        51_200.0
    };
    (f64::from(p.full_charge) * mv / 100_000.0)
        .round()
        .clamp(0.0, u16::MAX as f64) as u16
}

/// `0x05` mode `0x10` battery-all-info record (29 bytes), the command behind
/// the official app main screen's battery charge percentage. Decoder layout
/// (app `module_bmt/cmd/b.java`, `GET_BATTERY_ALLINFO`):
///   0 highVolt(u16), 2 lowVolt(u16), 4 totalVolt(u16), 6 bmsLowTemp(u16),
///   8 bmsHighTemp(u16), 10 electrodeLowTemp(u16), 12 electrodeHighTemp(u16),
///   14 soc(u16, %), 16 ampere(i32), 20 curPower(u16), 22 fullPower(u16),
///   24 remainTime(u16), 26 chargeTime(u16), 28 count(u8).
/// Temperatures are deci-Kelvin (`convertTempK` divides by 10, the app's
/// `getTemperature` then converts K→°C).
pub fn battery_allinfo_payload(st: &State, now: u64) -> Vec<u8> {
    let packs = live_packs(st, now);
    let b = &st.battery;
    let high_mv = packs
        .iter()
        .map(|p| p.cell_max_mv)
        .filter(|&v| v > 0)
        .max()
        .unwrap_or(b.cell_max_mv);
    let low_mv = packs
        .iter()
        .map(|p| p.cell_min_mv)
        .filter(|&v| v > 0)
        .min()
        .unwrap_or(b.cell_min_mv);
    // The packs sit in parallel: the bank voltage is one pack's voltage (the
    // same average `can::apply_bank` uses), never the sum of pack voltages.
    let avg_mv = {
        let mut sum = 0u64;
        let mut n = 0u64;
        for p in &packs {
            if p.voltage_mv > 0 {
                sum += u64::from(p.voltage_mv);
                n += 1;
            }
        }
        if n > 0 {
            sum as f64 / n as f64
        } else {
            (b.voltage_v * 1000.0).max(0.0)
        }
    };
    let voltage_v = avg_mv / 1000.0;
    let total_mv = avg_mv.round() as u32;
    let temps: Vec<f64> = packs
        .iter()
        .flat_map(|p| p.temps_c.iter().copied().filter(|t| t.is_finite()))
        .collect();
    let (temp_low, temp_high) = if !temps.is_empty() {
        (
            temps.iter().cloned().fold(f64::INFINITY, f64::min),
            temps.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
        )
    } else if packs.is_empty() {
        (b.temp_min_c, b.temp_max_c)
    } else {
        (
            packs.iter().map(|p| p.temp_min_c).fold(b.temp_c, f64::min),
            packs.iter().map(|p| p.temp_max_c).fold(b.temp_c, f64::max),
        )
    };
    let dk = |c: f64| -> u16 {
        if c.is_finite() {
            celsius_to_dkelvin(c)
        } else {
            0
        }
    };
    let soc = b.soc_percent.round().clamp(0.0, 100.0) as u32;
    let full_wh = if b.capacity_wh > 0.0 {
        b.capacity_wh.round() as u32
    } else {
        packs
            .iter()
            .map(|p| u32::from(pack_capacity_wh(p)))
            .sum::<u32>()
    };
    let remain_wh = if b.remaining_wh > 0.0 {
        b.remaining_wh
    } else {
        full_wh as f64 * soc as f64 / 100.0
    };
    let (remain_min, charge_min): (u32, u32) = if b.power_w < -10.0 {
        ((remain_wh / -b.power_w * 60.0).round().max(0.0) as u32, 0)
    } else if b.power_w > 10.0 {
        (
            0,
            (((full_wh as f64 - remain_wh).max(0.0) / b.power_w * 60.0)
                .round()
                .max(0.0) as u32),
        )
    } else {
        (0, 0)
    };
    // The app multiplies `totalVolt/1000 * curPower/1000` to show Battery
    // Balance (kWh), so these two 16-bit fields are charge in Ah (remaining
    // and full), not watts.
    let cur_ah = if voltage_v > 0.0 {
        (remain_wh / voltage_v).round().clamp(0.0, u16::MAX as f64) as u32
    } else {
        0
    };
    let full_ah = if voltage_v > 0.0 {
        (full_wh as f64 / voltage_v)
            .round()
            .clamp(0.0, u16::MAX as f64) as u32
    } else {
        0
    };
    let count = if packs.is_empty() {
        0
    } else {
        packs.len().min(255) as u8
    };
    let mut p = Vec::with_capacity(29);
    p.extend_from_slice(&u16le(high_mv.into()));
    p.extend_from_slice(&u16le(low_mv.into()));
    p.extend_from_slice(&u16le(total_mv));
    p.extend_from_slice(&u16le(dk(temp_low).into()));
    p.extend_from_slice(&u16le(dk(temp_high).into()));
    p.extend_from_slice(&u16le(dk(temp_low).into()));
    p.extend_from_slice(&u16le(dk(temp_high).into()));
    p.extend_from_slice(&u16le(soc));
    p.extend_from_slice(&((b.current_a * 1000.0) as i32).to_le_bytes());
    p.extend_from_slice(&u16le(cur_ah));
    p.extend_from_slice(&u16le(full_ah));
    p.extend_from_slice(&u16le(remain_min));
    p.extend_from_slice(&u16le(charge_min));
    p.push(count);
    p
}

/// `0x06` mode `0x10` battery record, matching the app's `get_battery_info`
/// decoder (`module_bmt/cmd/b.java`): fixed header through `soh`, three
/// length-prefixed strings (`idInfo`, `version`, `barcode`), then the
/// trailing app fields `cabinetIndex`, `cabinetPositionIndex`, `index` and
/// `capacity` (u16 LE, Wh). The trailing five bytes are required — without
/// them the app decoder throws and marks every pack “Unknown”.
///
/// The first two bits say whether the pack's discharge and charge switches are
/// on (`dischargeSwitchOn`, `chargeSwitchOn`), not which way current flows: a
/// pack with both switches closed sends 3 (`03 00`, the common healthy header
/// signature), and stock also emits 1, 2 or 0 when BAK reports an open MOS.
/// We never fake `03 00` on an open switch; see `docs/PROTOCOL.md` §7.3 for how
/// external `ha-emaldo` treats non-`03 00` records. `cur_charge` and
/// `full_charge` are in 0.01 Ah (the app divides by 100).
#[allow(clippy::too_many_arguments)]
pub fn battery_payload(
    voltage_mv: u32,
    current_ma: i32,
    soc_percent: u32,
    cur_charge: u32,
    full_charge: u32,
    cycles: u32,
    soh: u32,
    [bms_c, electrode_a_c, electrode_b_c]: [f64; 3],
    charge_on: bool,
    discharge_on: bool,
    label: &str,
    cabinet_index: u8,
    position_index: u8,
    index: u8,
    capacity_wh: u16,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(64);
    let flags: u16 = u16::from(discharge_on) | (u16::from(charge_on) << 1);
    p.extend_from_slice(&flags.to_le_bytes());
    for t in [bms_c, electrode_a_c, electrode_b_c] {
        p.extend_from_slice(&celsius_to_dkelvin(t).to_le_bytes());
    }
    p.extend_from_slice(&u16le(voltage_mv));
    p.extend_from_slice(&current_ma.to_le_bytes());
    p.extend_from_slice(&u16le(soc_percent));
    p.extend_from_slice(&u16le(cur_charge));
    p.extend_from_slice(&u16le(full_charge));
    p.extend_from_slice(&u16le(cycles));
    p.extend_from_slice(&u16le(soh));
    p.extend_from_slice(&lp_string("lce"));
    p.extend_from_slice(&lp_string(&format!("lce {}", crate::VERSION)));
    p.extend_from_slice(&lp_string(label));
    p.push(cabinet_index);
    p.push(position_index);
    p.push(index);
    p.extend_from_slice(&capacity_wh.to_le_bytes());
    p
}

/// Per-pack battery-info record for the cabinet overview. All fields come
/// from the CAN pack telemetry; `cabinet_index`/`position_index`/`index`
/// are the app's 0-based coordinates/count, not the CAN seat bytes.
/// The barcode field carries the seat ("1-2"), not the pack's serial number:
/// readers tell packs apart by it and drop repeats, so it cannot be empty.
pub fn battery_info_payload(
    p: &crate::telemetry::CanBattery,
    cabinet_index: u8,
    position_index: u8,
    index: u8,
) -> Vec<u8> {
    let capacity_wh = pack_capacity_wh(p);
    let soc = u32::from(p.soc_percent.min(100));
    let soc_hundredths = p
        .soc_hundredths
        .map_or(soc * 100, |v| u32::from(v.min(10_000)));
    let full_charge = u32::from(p.full_charge);
    let temps: Vec<f64> = p
        .temps_c
        .iter()
        .copied()
        .filter(|t| t.is_finite())
        .collect();
    let temp_c = if !temps.is_empty() {
        temps.iter().sum::<f64>() / temps.len() as f64
    } else {
        (p.temp_min_c + p.temp_max_c) / 2.0
    };
    // Switch state comes from BAK state block 6 byte[2]: 0x10 = charge MOS
    // open, 0x20 = discharge MOS open. When byte 2 was not reported we do
    // not know the switches are closed, so never assert both on (flags 3).
    let (charge_on, discharge_on) = p
        .state_byte2
        .map_or((false, false), |b| (b & 0x10 == 0, b & 0x20 == 0));
    // The vendor app reports the pack's fifth sensor as the BMS and the first
    // two as electrodes A and B (checked with six different temperatures).
    let sensor = |i: usize| p.temps_c.get(i).copied().filter(|t| t.is_finite());
    battery_payload(
        u32::from(p.voltage_mv),
        p.current_ma,
        soc,
        full_charge * soc_hundredths / 10_000,
        full_charge,
        u32::from(p.discharges),
        u32::from(p.health_percent.min(100)),
        [4, 0, 1].map(|i| sensor(i).unwrap_or(temp_c)),
        charge_on,
        discharge_on,
        &format!("{}-{}", p.cabinet, p.position),
        cabinet_index,
        position_index,
        index,
        capacity_wh,
    )
}

/// `0x0E` mode `0x10` cabinet-all-info: the app's cabinet page takes byte 0
/// as the number of cabinets and builds that many pages (main cabinet has 3
/// pack slots, expansion cabinets 5). Byte 0 keeps its pre-existing clamp to
/// at least 1; `0x0D` never uses that clamped byte to bound presence.
pub fn cabinet_allinfo_payload(st: &State, now: u64) -> Vec<u8> {
    vec![fresh_cabinets(st, now).len().clamp(1, 255) as u8]
}

/// `0x0C` mode `0x10` battery accessory state: `[availability, index]`,
/// where availability 1 = heat available (off), 2 = heating.
pub fn battery_accessory_payload(index: u8, heating: bool) -> Vec<u8> {
    vec![if heating { 2 } else { 1 }, index]
}

/// A cabinet status answer older than this no longer counts as a reading.
const CABINET_STATUS_MAX_AGE_S: u64 = 120;

/// Canonical fresh cabinet roster: sorted, deduplicated physical cabinet IDs
/// that have either a fresh CAN type-9 status (`0 < last_seen <= now` and age
/// `<= 120` s) or a live (fresh, clock-sane) BAK pack. Shared by the `0x0E`
/// count, `0x0D` dense lookup and `0x06` `cabinet_index` mapping so a cabinet
/// with fresh water status (wet or dry) but silent BAK packs still reports
/// water, and removed/stale packs do not keep ghost cabinets forever.
fn fresh_cabinets(st: &State, now: u64) -> Vec<u8> {
    let mut cabs: Vec<u8> = st
        .can
        .cabinets
        .iter()
        .filter(|c| {
            c.cabinet != 0
                && c.last_seen > 0
                && c.last_seen <= now
                && now.saturating_sub(c.last_seen) <= CABINET_STATUS_MAX_AGE_S
        })
        .map(|c| c.cabinet)
        .chain(live_packs(st, now).iter().map(|p| p.cabinet))
        .filter(|cab| *cab != 0)
        .collect();
    cabs.sort_unstable();
    cabs.dedup();
    cabs
}

/// Whether the cabinet's sensor sees water, or `None` without a recent,
/// clock-sane reading (future `last_seen` after a backward clock step is
/// unknown, never age 0).
fn cabinet_water(st: &State, index: u8, now: u64) -> Option<bool> {
    let cabinet = *fresh_cabinets(st, now).get(usize::from(index))?;
    st.can
        .cabinets
        .iter()
        .find(|c| c.cabinet == cabinet)
        .filter(|c| {
            c.last_seen > 0
                && c.last_seen <= now
                && now.saturating_sub(c.last_seen) <= CABINET_STATUS_MAX_AGE_S
        })
        .map(crate::telemetry::CabinetStatus::water)
}

/// `0x0D` cabinet state with our own firmware string. The water byte is 0 for
/// dry and 1 for water. Without a reading it is 0xFF, which the app decodes as
/// unknown (-1): never report an unread sensor as dry.
pub fn cabinet_state_payload(index: u8, water: Option<bool>) -> Vec<u8> {
    let version = format!("lce {}", crate::VERSION);
    let mut p = vec![water.map_or(0xFF, u8::from), 0, 0, 0]; // water, smoke, fan, exceptions
    p.extend_from_slice(&lp_string(&version));
    p.push(index);
    p
}

/// Stock-shaped phantom reply for an absent `0x0D` cabinet index: stock sends
/// NUL-version replies for absent indices rather than staying silent
/// (`docs/PROTOCOL.md` §14 phantom guard). Header bytes `00 00 00 00` pass
/// client water/smoke/fan validators (`p[0]` water = 0 safe), while the
/// non-zero-length all-NUL firmware version is rejected immediately by
/// `lce-proto::parse_cabinet_state`, `e2e.py` and `ha-emaldo` phantom guards —
/// avoiding the ~2 s timeout per absent index a bare silence costs.
fn absent_cabinet_state_payload(index: u8) -> Vec<u8> {
    let n = format!("lce {}", crate::VERSION).len();
    let mut p = vec![0u8, 0, 0, 0];
    p.extend_from_slice(&lp_string(&"\0".repeat(n)));
    p.push(index);
    p
}

/// `0x04` inverter info (no exceptions, running and fan state from telemetry).
/// Fan byte: `Some(0)` -> 0 (stopped), `Some(1)` -> 1 (running); `None` or any
/// other raw value -> `0xFF` unknown (`-1` / `"unknown"` in app, Python and
/// ha-emaldo), never inventing "stopped" when the fan state is unknown.
pub fn inverter_payload(index: u8, running: bool, fan_raw: Option<u8>) -> Vec<u8> {
    let fan = match fan_raw {
        Some(0) => 0,
        Some(1) => 1,
        _ => 0xFF,
    };
    let mut p = vec![u8::from(running)];
    for _ in 0..7 {
        p.extend_from_slice(&0u16.to_le_bytes()); // exception words
    }
    p.extend_from_slice(&lp_string(""));
    p.extend_from_slice(&lp_string(&format!("lce {}", crate::VERSION)));
    p.push(fan);
    p.push(index);
    p
}

/// `0x1B` override state — the relay's own read framing of a 0x1A write.
#[allow(dead_code)]
pub fn override_state_payload(high: u8, low: u8, enabled: u8, slots: &[u8]) -> Vec<u8> {
    cmds::override_write_to_read(&cmds::encode_override_write(high, low, enabled, slots))
}

/// `0x45` FCR/mFRR state: state word + healthy error flag.
pub fn fcr_payload(state: u16) -> Vec<u8> {
    let mut p = state.to_le_bytes().to_vec();
    p.extend_from_slice(&1u16.to_le_bytes());
    p
}

/// `0x06` mode `0xA0` sell-back (VPP) state.
pub fn vpp_payload(on: bool) -> Vec<u8> {
    vec![u8::from(on)]
}

/// `0x5F` selling protection state.
pub fn selling_protection_payload(on: bool, threshold_kwh: u32) -> Vec<u8> {
    let mut p = vec![0u8, u8::from(on)];
    p.extend_from_slice(&threshold_kwh.to_le_bytes());
    p
}

/// `0x81` manual selling state (never used through this leg).
pub fn manual_selling_payload() -> Vec<u8> {
    let mut p = vec![1u8, 0]; // first_use, disabled
    p.extend_from_slice(&0u32.to_le_bytes());
    p.extend_from_slice(&0u32.to_le_bytes());
    p
}

/// `0x02` mode `0xA0` emergency-charge state (9 bytes): on, start u32,
/// end u32 (unix seconds). Mirrors the driver's manual boost window.
pub fn emergency_charge_payload(on: bool, start: u32, end: u32) -> Vec<u8> {
    let mut p = vec![u8::from(on)];
    p.extend_from_slice(&start.to_le_bytes());
    p.extend_from_slice(&end.to_le_bytes());
    p
}

/// `0x16` mode `0xA0` current reserve mode: `[wire_mode, price_tracking_ok]`.
/// The app's `GET_CURRENT_RESERVE_MODE` decoder maps wire 1 -> scheduled
/// (code 2), wire 2 -> AI adapter (code 3), and treats wire 0 as its default
/// AI adapter; scheduled (wire 1) is the mode we can faithfully answer with
/// `0x18` and `0x17` from the driver policy.
pub fn reserve_mode_payload(wire_mode: u8, price_tracking_supported: bool) -> Vec<u8> {
    vec![wire_mode, u8::from(price_tracking_supported)]
}

/// `0x17` mode `0xA0` price-track reserve thresholds, 11 bytes as decoded by
/// the app (`smart`, `emergency`, `lowpowerAlert`, `batteryProtect`,
/// c1..c3/s1..s2, `fullyReserve`, `plentyReserve`).
pub fn price_track_payload(smart_pct: u8, emergency_pct: u8) -> Vec<u8> {
    let lowpower_alert = 5u8.min(emergency_pct);
    let battery_protect = 2u8.min(emergency_pct);
    let mut p = vec![smart_pct, emergency_pct, lowpower_alert, battery_protect];
    p.extend_from_slice(&[0u8; 5]); // c1, c2, c3, s1, s2
    p.push(100); // fullyReserve
    p.push(98); // plentyReserve
    p
}

/// `0x5B` reserve-mode configuration.
pub fn reserve_config_payload(full_wh: u32, emergency_pct: u8, smart_pct: u8, mode: u8) -> Vec<u8> {
    let mut p = vec![0u8; 20];
    p[7..11].copy_from_slice(&full_wh.to_le_bytes());
    p[15] = emergency_pct;
    p[17] = smart_pct;
    p[18] = mode;
    p[19] = 1;
    p
}

/// `0x18` scheduled-mode schedule (57 bytes; no hourly table — 0x80 = none).
pub fn reserve_schedule_payload(full_wh: u32, emergency_pct: u8, smart_pct: u8) -> Vec<u8> {
    let mut p = vec![smart_pct, emergency_pct, 0, 0];
    p.extend_from_slice(&[0x80u8; 24]);
    p.extend_from_slice(&[0x80u8; 24]);
    p.push(0); // sync
    p.extend_from_slice(&full_wh.to_le_bytes());
    p
}

/// `0x46` hourly custom schedule (58 bytes): the `0x18` layout plus an enable
/// byte. The phone app asks for this instead of `0x1B` when it does not know
/// the unit's firmware version, and in AI mode it draws the battery tile, with
/// the state of charge, only once this has been answered. Like a real unit we
/// report every hour as unset (0x80), which the app shows as plain AI.
pub fn custom_schedule_payload(full_wh: u32, emergency_pct: u8, smart_pct: u8) -> Vec<u8> {
    let mut p = reserve_schedule_payload(full_wh, emergency_pct, smart_pct);
    p[2] = 5u8.min(emergency_pct); // lowpowerAlert, as in `price_track_payload`
    p[3] = 2u8.min(emergency_pct); // batteryProtect
    p.push(1); // enable
    p
}

/// `0x5C` peak schedule (none configured).
pub fn peak_schedule_payload() -> Vec<u8> {
    vec![0u8; 14]
}

/// `0x20` EV charging mode (mode 1, no fixed target — this unit's gun is
/// not in use; the EV lane stays driver-owned).
pub fn ev_mode_payload() -> Vec<u8> {
    let mut p = vec![0u8]; // mode-1 → mode 1
    p.extend_from_slice(&0u16.to_le_bytes());
    p.extend_from_slice(&0u16.to_le_bytes());
    p.push(0);
    p
}

// ---------------------------------------------------------------------------
// State → payload dispatcher
// ---------------------------------------------------------------------------

/// Read-command inputs pulled out of `State` + the driver's policy config.
pub struct ReadCtx<'a> {
    pub state: &'a State,
    /// `policy` from the config store (override table + reserve settings).
    pub override_active: bool,
    pub override_slots: &'a [u8],
    pub reserve_percent: f64,
    pub absolute_min_percent: f64,
    /// Session state of the VPP toggle (recorded from 0x05 writes).
    pub vpp_on: bool,
    /// Session state of selling protection (recorded from 0x5E writes).
    pub selling: (bool, u32),
    /// Active/stored manual boost window `(start, end)` in unix seconds.
    pub boost_window: Option<(u64, u64)>,
    /// Recorded vendor app reserve-mode display value (`0` price tracking,
    /// `1` scheduled, `2` AI adapter). Display only; the battery always runs
    /// on the driver's own mode/planner.
    pub reserve_wire_mode: u8,
    /// Monotonic-ish unix time for freshness checks.
    pub now: u64,
}

/// Build the response payload for a read command, or None when we have no
/// meaningful answer (the caller then ignores the frame).
pub fn read_payload(cmd: [u8; 2], req: &[u8], ctx: &ReadCtx) -> Option<Vec<u8>> {
    let st = ctx.state;
    match cmd {
        [0x30, 0xA0] => {
            let meter_fresh =
                st.meter.updated_at > 0 && ctx.now.saturating_sub(st.meter.updated_at) < 120;
            let bsensor_valid = st.can.enabled && !st.can.batteries.is_empty();
            Some(power_flow_payload(
                st.battery.power_w,
                st.pv.power_w,
                st.grid.net_w,
                st.load.net_w,
                st.vehicle_w,
                st.keepon_w,
                st.external_pv.enabled,
                meter_fresh,
                bsensor_valid,
            ))
        }
        [0x02, 0xA0] | [0x65, 0xA0] => {
            let (on, start, end) = match ctx.boost_window {
                Some((start, end)) if end > ctx.now => (true, start as u32, end as u32),
                _ => (false, 0, 0),
            };
            Some(emergency_charge_payload(on, start, end))
        }
        [0x05, 0x10] => Some(battery_allinfo_payload(st, ctx.now)),
        [0x06, 0x10] => {
            let idx = req.first().copied().unwrap_or(0);
            let packs = live_packs(st, ctx.now);
            let cabs = fresh_cabinets(st, ctx.now);
            // Only answer from a fresh CAN pack for this slot. The old
            // bank-aggregate fallback minted a synthetic `03 00` "1-1" module
            // with whole-bank capacity/current that poisoned ha-emaldo's
            // initial discovery into one fake module; stay silent instead,
            // like stock for an empty pack slot.
            let p = packs.get(idx as usize)?;
            let cabinet_index = cabs.iter().position(|c| *c == p.cabinet).unwrap_or(0) as u8;
            let max_pos = if cabinet_index == 0 { 2 } else { 4 };
            let position_index = p.position.saturating_sub(1).min(max_pos);
            Some(battery_info_payload(p, cabinet_index, position_index, idx))
        }
        [0x04, 0x10] => {
            let idx = req.first().copied().unwrap_or(0);
            // Absent inverter indices stay silent like stock — fabricating a
            // ShutDown state-0 record would make clients parse a ghost entry.
            let inv = st.inverters.get(idx as usize)?;
            Some(inverter_payload(idx, inv.running, inv.fan_raw))
        }
        [0x0C, 0x10] => {
            let idx = req.first().copied().unwrap_or(0);
            let heating = live_packs(st, ctx.now)
                .get(idx as usize)
                .map(|p| p.heat_film_heating)
                .unwrap_or(false);
            Some(battery_accessory_payload(idx, heating))
        }
        [0x0D, 0x10] => {
            let idx = req.first().copied().unwrap_or(0);
            // Absent cabinet indices get stock's NUL-version phantom reply
            // (not the clamped 0x0E count byte), rejected at once by version
            // guards instead of timing out the probe. Never bare silence here.
            if usize::from(idx) >= fresh_cabinets(st, ctx.now).len() {
                Some(absent_cabinet_state_payload(idx))
            } else {
                Some(cabinet_state_payload(idx, cabinet_water(st, idx, ctx.now)))
            }
        }
        [0x0E, 0x10] => Some(cabinet_allinfo_payload(st, ctx.now)),
        [0x16, 0xA0] | [0x71, 0xA0] => Some(reserve_mode_payload(ctx.reserve_wire_mode, true)),
        [0x17, 0xA0] | [0x93, 0xA0] => Some(price_track_payload(
            ctx.reserve_percent.round().clamp(0.0, 100.0) as u8,
            ctx.absolute_min_percent.round().clamp(0.0, 100.0) as u8,
        )),
        [0x1B, 0xA0] | [0x92, 0xA0] => {
            // AI schedule read (`get_custom_schedulemode_ai` and clustering
            // twin): [smart, emergency, enable, full_energy u32, granularity,
            // length, slots...]. The app always sees AI enabled; the active
            // override table (or an all-0x80 table) is reported so the app's
            // AI/Manual Override editor opens and saves correctly.
            let (enabled, slots): (u8, Vec<u8>) =
                if ctx.override_active && ctx.override_slots.len() >= 96 {
                    (1, ctx.override_slots.to_vec())
                } else {
                    (1, vec![0x80; 96])
                };
            let mut p = vec![
                ctx.reserve_percent.round().clamp(0.0, 100.0) as u8,
                ctx.absolute_min_percent.round().clamp(0.0, 100.0) as u8,
                enabled,
            ];
            p.extend_from_slice(&(st.battery.capacity_wh as u32).to_le_bytes());
            p.push(15);
            p.push(slots.len().min(255) as u8);
            p.extend_from_slice(&slots[..slots.len().min(255)]);
            Some(p)
        }
        [0x45, 0xA0] => Some(fcr_payload(st.gridrewards.e2e_state.unwrap_or(0))),
        [0x06, 0xA0] => Some(vpp_payload(ctx.vpp_on)),
        [0x5F, 0xA0] => Some(selling_protection_payload(ctx.selling.0, ctx.selling.1)),
        [0x81, 0xA0] => Some(manual_selling_payload()),
        [0x5B, 0xA0] => {
            let app_mode = match ctx.reserve_wire_mode {
                0 => 1,
                1 => 2,
                _ => 3,
            };
            Some(reserve_config_payload(
                st.battery.capacity_wh as u32,
                ctx.absolute_min_percent.clamp(0.0, 100.0) as u8,
                ctx.reserve_percent.clamp(0.0, 100.0) as u8,
                app_mode,
            ))
        }
        [0x18, 0xA0] | [0x67, 0xA0] => Some(reserve_schedule_payload(
            st.battery.capacity_wh as u32,
            ctx.absolute_min_percent.clamp(0.0, 100.0) as u8,
            ctx.reserve_percent.clamp(0.0, 100.0) as u8,
        )),
        [0x46, 0xA0] => Some(custom_schedule_payload(
            st.battery.capacity_wh as u32,
            ctx.absolute_min_percent.clamp(0.0, 100.0) as u8,
            ctx.reserve_percent.clamp(0.0, 100.0) as u8,
        )),
        [0x5C, 0xA0] => Some(peak_schedule_payload()),
        [0x20, 0xA0] => Some(ev_mode_payload()),
        [0x00, 0x10] | [0x33, 0xA0] => {
            // Global / view exception bitmaps: no exception flags (26 bytes).
            Some(vec![0u8; 26])
        }
        [0x01, 0x10] | [0x02, 0x10] => {
            // Inverter output / input info: 24-byte neutral snapshot.
            Some(vec![0u8; 24])
        }
        [0x07, 0xA0] => {
            // Communication signal: report strong wifi/cellular and a valid
            // ethernet link, so the app does not try to walk the user through
            // reconnecting the unit.
            Some(vec![3, 3, 60, 60, 1])
        }
        [0x10, 0xA0] => {
            // get_advance_info: empty success payload (app falls back safely).
            Some(Vec::new())
        }
        [0x11, 0xA0] => {
            // get_chips_status: uptodate. (Same opcode is used for the app's
            // reboot_inverter request; answering this read never reboots or
            // actuates anything.)
            Some(vec![0u8])
        }
        [0x25, 0xA0] => {
            // Current EV advance status: off.
            Some(vec![0u8])
        }
        [0x43, 0xA0] => {
            // get_mode_v2: mode 1, policy 1, flag 0 (valid neutral enum values).
            Some(vec![1, 0, 0])
        }
        [0x47, 0xA0] => {
            // get_pv_dist: follow Emaldo AI for both preferences.
            Some(vec![1, 1])
        }
        [0x52, 0xA0] => {
            // get_all_support_features: PV customization supported, peak
            // shaving unsupported (driver has no vendor peak-shaving path).
            Some(vec![1, 0])
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Vendor override write → driver set_override arguments
// ---------------------------------------------------------------------------

/// Map a decrypted `0x1A` payload to `set_override` arguments.
/// Payload: `[high, low, range_override, slot_count, slots...]` (§4.7).
/// `range_override == 0` means "hands off to AI" → a clear.
pub fn override_write_args(payload: &[u8]) -> Option<(Vec<u8>, u8, u8, bool)> {
    if payload.len() < 4 {
        return None;
    }
    let high = payload[0];
    let low = payload[1];
    let range = payload[2];
    let count = payload[3] as usize;
    let slots = payload[4..].to_vec();
    let valid_count = count == 96 || count == 192;
    if range == 0 {
        // The app uses byte 2 as the AI-setting enable flag. A payload with a
        // real 96/192-slot table and at least one non-0x80 entry is an override
        // table even when that flag is 0; an empty/all-0x80 table is the clear
        // / "AI range" write.
        let has_actions =
            valid_count && slots.len() >= count && slots[..count].iter().any(|&b| b != 0x80);
        if !has_actions {
            return Some((Vec::new(), high, low, true));
        }
        return Some((slots[..count].to_vec(), high, low, false));
    }
    if slots.len() < count || !valid_count {
        return None;
    }
    Some((slots[..count].to_vec(), high, low, false))
}

/// What a `0x01 0xA0` (set_emergency_charge) write asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum EmergencyChargeCmd {
    /// Start/continue charging over `[start, end]` (unix seconds).
    On { start: u64, end: u64 },
    /// Cancel the emergency charge and return to the selected planner/mode.
    Off,
}

/// Map a decrypted `0x01 0xA0` payload (`[on u8, start u32le, end u32le]`)
/// to a boost-window command. Zeroed start/end or `on != 1` means cancel.
pub fn emergency_charge_args(payload: &[u8]) -> Option<EmergencyChargeCmd> {
    if payload.len() < 9 {
        return None;
    }
    let on = payload[0];
    let start = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]) as u64;
    let end = u32::from_le_bytes([payload[5], payload[6], payload[7], payload[8]]) as u64;
    if start == 0 && end == 0 {
        return Some(EmergencyChargeCmd::Off);
    }
    if on != 1 {
        return Some(EmergencyChargeCmd::Off);
    }
    Some(EmergencyChargeCmd::On { start, end })
}

/// Map a reserve-mode selection payload (`0x19` / clustering `0x68`, 54
/// bytes) to the wire display value the reads answer with. App payload byte 0
/// is `reserveMode - 1`: 0 = price tracking, 1 = scheduled, 2 = AI adapter.
/// The driver only distinguishes the two visible cards (Scheduled vs Emaldo
/// AI); both keep running the driver's own planner unchanged.
pub fn reserve_mode_args(payload: &[u8]) -> Option<u8> {
    let first = *payload.first()?;
    match first {
        0 => Some(0),
        1 => Some(1),
        2 => Some(2),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lce_proto::cmds::{
        parse_battery_info, parse_cabinet_state, parse_ev_mode, parse_fcr_state,
        parse_inverter_info, parse_manual_selling, parse_override_state, parse_peak_schedule,
        parse_power_flow, parse_reserve_config, parse_reserve_schedule, parse_selling_protection,
        parse_vpp_state,
    };

    fn policy() -> Policy {
        Policy::default()
    }

    fn tail_offset(p: &[u8]) -> usize {
        let mut i = 24usize;
        for _ in 0..3 {
            let n = p[i] as usize;
            i += 1 + n;
        }
        i
    }

    fn read_ctx(st: &State, now: u64) -> ReadCtx<'_> {
        ReadCtx {
            state: st,
            override_active: false,
            override_slots: &[],
            reserve_percent: 20.0,
            absolute_min_percent: 10.0,
            vpp_on: false,
            selling: (false, 0),
            boost_window: None,
            reserve_wire_mode: 2,
            now,
        }
    }

    fn can_pack(cabinet: u8, position: u8, last_seen: u64) -> crate::telemetry::CanBattery {
        crate::telemetry::CanBattery {
            cabinet,
            position,
            voltage_mv: 52_000,
            soc_percent: 50,
            full_charge: 9855,
            health_percent: 98,
            state_byte2: Some(0),
            last_seen,
            ..Default::default()
        }
    }

    #[test]
    fn power_flow_roundtrips_through_the_vendor_parser() {
        let p = power_flow_payload(2500.0, 1200.0, -800.0, 900.0, 0.0, 110.0, true, true, true);
        let pf = parse_power_flow(&p).expect("vendor client must parse our answer");
        assert_eq!(pf.battery_w, -2500, "charging is negative on the wire");
        assert_eq!(pf.solar_w, 1200);
        assert_eq!(pf.grid_w, -800);
        assert!(pf.thirdparty_pv_on);
        assert!(pf.grid_valid && pf.bsensor_valid);
        // Balance residual: 1200 + (-800) - 2500 - 0 - 110 = -2210 → addition 0,
        // other load = house 900.
        assert_eq!(pf.addition_load_w, 0);
        assert_eq!(pf.other_load_w, -900);
        // And a positive-residual case: battery discharging (−3000) ADDS to
        // the balance residual available for the house circuits.
        let p2 = power_flow_payload(
            -3000.0, 4000.0, 500.0, 2200.0, 700.0, 100.0, false, true, true,
        );
        let pf2 = parse_power_flow(&p2).unwrap();
        assert_eq!(pf2.battery_w, 3000);
        assert_eq!(pf2.ev_w, -700);
        assert_eq!(pf2.addition_load_w, -(4000 + 500 + 3000 - 700 - 100));
        assert_eq!(pf2.dual_power_w, Some(pf2.addition_load_w));
    }

    /// The frame a real unit sent while exporting 3.1 kW (docs/API.md).
    #[test]
    fn power_flow_matches_a_real_unit() {
        let real = [
            0x00, 0x00, 0x30, 0x00, 0xe1, 0xff, 0xef, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 3, 0,
            0xef, 0xff,
        ];
        let mut ours =
            power_flow_payload(0.0, 4800.0, -3100.0, 1700.0, 0.0, 0.0, false, true, true);
        ours[18] = 3; // solar efficiency, which we do not know
        assert_eq!(ours, real);
    }

    /// The app reads bytes 0..=57 and needs one unset hour to show plain AI.
    #[test]
    fn custom_schedule_has_the_layout_the_app_decodes() {
        let p = custom_schedule_payload(14_500, 4, 7);
        assert_eq!(p.len(), 58);
        assert_eq!(p[..4], [7, 4, 4, 2]);
        assert!(p[4..52].iter().all(|&b| b == 0x80));
        assert_eq!(p[52], 0);
        assert_eq!(p[53..57], 14_500u32.to_le_bytes());
        assert_eq!(p[57], 1);
    }

    #[test]
    fn battery_allinfo_carries_the_soc_for_the_main_screen() {
        let mut st = State::default();
        st.battery.soc_percent = 13.9;
        st.battery.voltage_v = 52.4;
        st.battery.capacity_wh = 10_000.0;
        st.battery.power_w = -170.0;
        st.can.batteries = vec![crate::telemetry::CanBattery {
            voltage_mv: 52_000,
            soc_percent: 14,
            last_seen: 1_000,
            cell_min_mv: 3310,
            cell_max_mv: 3340,
            temps_c: vec![18.0, 22.0],
            ..Default::default()
        }];
        let p = battery_allinfo_payload(&st, 1_000);
        assert_eq!(p.len(), 29);
        let u16_at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]) as u32;
        assert_eq!(u16_at(0), 3340);
        assert_eq!(u16_at(2), 3310);
        assert_eq!(u16_at(4), 52_000);
        // Temperatures are deci-Kelvin on the wire; the app subtracts 273.1.
        assert!((i64::from(u16_at(6)) - 2911).abs() <= 2);
        assert!((i64::from(u16_at(8)) - 2951).abs() <= 2);
        assert_eq!(u16_at(14), 14);
        // `curPower`/`fullPower` in this record are charge in Ah; the app
        // computes Battery Balance = totalVolt(V) * curPower(Ah) / 1000.
        assert_eq!(u16_at(20), 27);
        assert_eq!(u16_at(22), 192);
        assert_eq!(p[28], 1);
        let p = user_decision([0x05, 0x10], &Policy::default());
        assert_eq!(p, Decision::Read);
    }

    #[test]
    fn battery_record_roundtrips_and_passes_the_plausibility_gate() {
        let pack = crate::telemetry::CanBattery {
            voltage_mv: 52400,
            current_ma: -4200,
            soc_percent: 61,
            full_charge: 9855,
            discharges: 213,
            health_percent: 98,
            temp_min_c: 17.0,
            temp_max_c: 23.0,
            charging: false,
            state_byte2: Some(0),
            ..Default::default()
        };
        let p = battery_info_payload(&pack, 2, 1, 1);
        let b = parse_battery_info(&p).expect("a plausible pack record");
        assert_eq!(b.soc, 61);
        assert_eq!(b.soh, 98);
        assert_eq!(b.full_energy_wh, 5164);
        assert_eq!(b.current_energy_wh, 3150);
        assert_eq!(b.cycle_count, 213);
        assert_eq!(b.voltage_mv, 52400);
        assert_eq!(b.current_ma, -4200);
        assert!(b.discharge_switch_on && b.charge_switch_on);
        // Both switches are on in a healthy pack, whatever the current does.
        assert_eq!(p[..2], [3, 0]);
        // Raw tail bytes after barcode: cabinet_index, position_index, index,
        // capacity_wh LE.
        let tail = tail_offset(&p);
        assert_eq!(p.len(), tail + 5);
        assert_eq!(&p[tail..tail + 3], &[2, 1, 1]);
        assert_eq!(
            u16::from_le_bytes([p[tail + 3], p[tail + 4]]),
            pack_capacity_wh(&pack)
        );
        // Stock order of the six sensors.
        let warm = crate::telemetry::CanBattery {
            temps_c: vec![10.0, 20.0, 30.0, 40.0, 50.0, 60.0],
            ..pack.clone()
        };
        let w = parse_battery_info(&battery_info_payload(&warm, 0, 1, 1)).unwrap();
        for (got, want) in [
            (w.bms_temp_c, 50.0),
            (w.electrode_a_temp_c, 10.0),
            (w.electrode_b_temp_c, 20.0),
        ] {
            assert!((got - want).abs() < 0.2, "{got} != {want}");
        }
        // 0.01 Ah on the wire.
        assert_eq!(u16::from_le_bytes([p[18], p[19]]), 9855);
        assert_eq!(u16::from_le_bytes([p[16], p[17]]), 6011);
        let open = crate::telemetry::CanBattery {
            charge_mos_open: true,
            state_byte2: Some(0x10),
            ..pack.clone()
        };
        assert_eq!(battery_info_payload(&open, 0, 1, 1)[0], 1);
        let open = crate::telemetry::CanBattery {
            discharge_mos_open: true,
            state_byte2: Some(0x20),
            ..pack.clone()
        };
        assert_eq!(battery_info_payload(&open, 0, 1, 1)[0], 2);
        // SOH clamped to <= 100 so `lce-proto` plausibility gate keeps it.
        let hi_soh = crate::telemetry::CanBattery {
            health_percent: 137,
            ..pack.clone()
        };
        let hp = battery_info_payload(&hi_soh, 0, 1, 1);
        assert_eq!(u16::from_le_bytes([hp[22], hp[23]]), 100);
        assert_eq!(parse_battery_info(&hp).unwrap().soh, 100);
        // Missing state byte 2: switches unknown -> flags 0, never 3.
        let unknown_sw = crate::telemetry::CanBattery {
            state_byte2: None,
            ..pack
        };
        let up = battery_info_payload(&unknown_sw, 0, 1, 1);
        assert_eq!(up[..2], [0, 0]);
        let ub = parse_battery_info(&up).unwrap();
        assert!(!ub.discharge_switch_on && !ub.charge_switch_on);
        // 20 degC in deci-Kelvin round-trip.
        assert!((b.bms_temp_c - 20.0).abs() < 0.2);
    }

    #[test]
    fn cabinet_overview_answers_match_the_app_decoders() {
        let pack = |position, soc: u16, heating| crate::telemetry::CanBattery {
            cabinet: 1,
            position,
            voltage_mv: 52_000,
            current_ma: -1000,
            soc_percent: soc,
            full_charge: 9855,
            discharges: 7,
            health_percent: 97,
            temp_min_c: 18.0,
            temp_max_c: 22.0,
            last_seen: 1_000,
            heat_film_heating: heating,
            state_byte2: Some(0),
            ..Default::default()
        };
        let mut st = State::default();
        st.can.batteries = vec![pack(1, 22, false), pack(2, 27, true), pack(3, 14, false)];
        let ctx = read_ctx(&st, 1_000);
        // Cabinet count: one main cabinet holding the three packs.
        assert_eq!(cabinet_allinfo_payload(&st, 1_000), vec![1u8]);
        // Pack count from 0x05 must match the number of 0x06 indexes.
        assert_eq!(battery_allinfo_payload(&st, 1_000)[28], 3);
        assert!(read_payload([0x06, 0x10], &[3], &ctx).is_none());
        // GET_BATTERY_INFO index 1 -> middle pack, app coordinates (0, 1, 1).
        let reply = read_payload([0x06, 0x10], &[1], &ctx).expect("pack 1 answered");
        let b = parse_battery_info(&reply).expect("pack record parses");
        assert_eq!(b.soc, 27);
        let mut i = 24usize;
        for _ in 0..3 {
            let n = reply[i] as usize;
            i += 1 + n;
        }
        assert_eq!(reply[i], 0, "cabinetIndex");
        assert_eq!(reply[i + 1], 1, "cabinetPositionIndex");
        assert_eq!(reply[i + 2], 1, "index");
        let cap = u16::from_le_bytes([reply[i + 3], reply[i + 4]]);
        assert_eq!(cap, 5125, "pack capacity Wh");
        // GET_BATTERY_ACCESSORYSTATE reflects heat-film state of pack 1.
        let acc = read_payload([0x0C, 0x10], &[1], &ctx).unwrap();
        assert_eq!(acc, vec![2u8, 1]);
        assert_eq!(user_decision([0x0C, 0x10], &policy()), Decision::Read);
        assert_eq!(user_decision([0x0E, 0x10], &policy()), Decision::Read);
        assert_eq!(user_decision([0x02, 0xA0], &policy()), Decision::Read);
        assert_eq!(user_decision([0x16, 0xA0], &policy()), Decision::Read);
        assert_eq!(user_decision([0x17, 0xA0], &policy()), Decision::Read);
        let pt = read_payload([0x17, 0xA0], &[], &ctx).unwrap();
        assert_eq!((pt[0], pt[1]), (20, 10));
        assert_eq!(read_payload([0x16, 0xA0], &[], &ctx).unwrap(), vec![2, 1]);
        assert_eq!(user_decision([0x46, 0xA0], &policy()), Decision::Read);
        assert_eq!(read_payload([0x46, 0xA0], &[], &ctx).unwrap().len(), 58);
        assert_eq!(read_payload([0x02, 0xA0], &[], &ctx).unwrap().len(), 9);
    }

    #[test]
    fn modules_and_cabinets_report_what_the_bus_said() {
        let pack = |cabinet, position| crate::telemetry::CanBattery {
            cabinet,
            position,
            voltage_mv: 51_890,
            soc_percent: 12,
            soc_hundredths: Some(1284),
            full_charge: 9724,
            last_seen: 1000,
            state_byte2: Some(0),
            ..Default::default()
        };
        let mut st = State::default();
        st.can.batteries = vec![pack(1, 1), pack(1, 2), pack(2, 1)];
        st.can.cabinets = [(1, 720), (2, 400)]
            .map(|(cabinet, water_raw)| crate::telemetry::CabinetStatus {
                cabinet,
                water_raw,
                last_seen: 1000,
            })
            .to_vec();
        let ask = |st: &State, cmd: [u8; 2], idx: u8, now: u64| {
            read_payload(cmd, &[idx], &read_ctx(st, now))
        };
        // Readers drop a pack whose label they have already seen.
        let labels: Vec<String> = (0..3)
            .map(|i| {
                parse_battery_info(&ask(&st, [0x06, 0x10], i, 1000).unwrap())
                    .unwrap()
                    .barcode
            })
            .collect();
        assert_eq!(labels, ["1-1", "1-2", "2-1"]);
        // 12.84 % of 97.24 Ah.
        let p = ask(&st, [0x06, 0x10], 0, 1000).unwrap();
        assert_eq!(u16::from_le_bytes([p[16], p[17]]), 1248);

        let water = |st: &State, idx, now| ask(st, [0x0D, 0x10], idx, now).map(|p| p[0]);
        assert_eq!(water(&st, 0, 1000), Some(0), "dry");
        assert_eq!(water(&st, 1, 1000), Some(1), "water");
        // Age 120 s is still valid, 121 s is unknown (packs keep both cabinets
        // in fresh_cabinets at age 120/121 s by giving them fresh last_seen).
        st.can.cabinets[0].last_seen = 1000 - 120;
        assert_eq!(water(&st, 0, 1000), Some(0), "age 120 still valid");
        st.can.cabinets[0].last_seen = 1000 - 121;
        assert_eq!(
            water(&st, 0, 1000),
            Some(0xFF),
            "age 121 unknown, never dry"
        );
        st.can.cabinets[0].last_seen = 1000 + 5; // future last_seen (NTP step)
        assert_eq!(water(&st, 0, 1000), Some(0xFF), "future last_seen unknown");
        // Absent third cabinet index answers with stock's NUL-version phantom
        // reply (p[0] = 0 safe byte, all-zero version -> parse_cabinet_state None).
        let phantom = ask(&st, [0x0D, 0x10], 2, 1000).expect("NUL-version phantom reply");
        assert_eq!(phantom[0], 0);
        assert!(
            parse_cabinet_state(&phantom).is_none(),
            "phantom rejected by version guard"
        );
    }

    #[test]
    fn cabinet_inverter_override_roundtrip() {
        let cab = cabinet_state_payload(0, Some(false));
        let cs = parse_cabinet_state(&cab).expect("cabinet parses");
        assert_eq!(cs.water_state, 0);
        assert!(cs.firmware_version.starts_with("lce "));

        let inv = inverter_payload(1, true, Some(0));
        assert_eq!(inv[inv.len() - 2], 0, "fan stopped");
        let inv = inverter_payload(1, true, Some(1));
        assert_eq!(inv[inv.len() - 2], 1, "fan running");
        let ii = parse_inverter_info(&inv).expect("inverter parses");
        assert_eq!(ii.state, 1);
        assert_eq!(ii.index, 1);
        assert_eq!(ii.battery_exceptions, 0);

        let ov = override_state_payload(72, 20, 1, &[0x10u8; 96]);
        let os = parse_override_state(&ov).expect("override state parses");
        assert_eq!(os.high_marker, 72);
        assert_eq!(os.enabled, 1);
        assert_eq!(os.slot_count, 96);
        assert_eq!(os.slots.len(), 96);
    }

    #[test]
    fn live_packs_and_0x06_respect_freshness_and_clock_guards() {
        let now = 10_000u64;
        let max_age = crate::can_poll::PACK_STALE_SECS;
        let mut st = State::default();
        st.can.batteries = vec![
            can_pack(2, 1, now),               // fresh, sorted after cab 1
            can_pack(1, 1, now - max_age),     // exact boundary age 30 s: fresh
            can_pack(1, 2, now - max_age - 1), // age 31 s: stale
            can_pack(1, 3, now + 1),           // future last_seen (clock step)
            can_pack(1, 4, 0),                 // never seen (last_seen == 0)
        ];
        // Meaningful-pack check: fresh timestamp but no voltage/SoC is skipped.
        st.can.batteries.push(crate::telemetry::CanBattery {
            cabinet: 3,
            position: 1,
            voltage_mv: 0,
            soc_percent: 0,
            last_seen: now,
            ..Default::default()
        });
        let live = live_packs(&st, now);
        assert_eq!(
            live.iter()
                .map(|p| (p.cabinet, p.position))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 1)]
        );
        let ctx = read_ctx(&st, now);
        assert_eq!(read_payload([0x05, 0x10], &[], &ctx).unwrap()[28], 2);
        let b0 = parse_battery_info(&read_payload([0x06, 0x10], &[0], &ctx).unwrap()).unwrap();
        assert_eq!(b0.barcode, "1-1");
        let b1 = parse_battery_info(&read_payload([0x06, 0x10], &[1], &ctx).unwrap()).unwrap();
        assert_eq!(b1.barcode, "2-1", "stale 1-2 skipped, not reported as live");
        assert!(read_payload([0x06, 0x10], &[2], &ctx).is_none());
    }

    #[test]
    fn no_pack_0x06_returns_none_instead_of_synthetic_module() {
        // Bank aggregate populated exactly like a running unit with no CAN
        // per-pack data. The old fallback minted a fake `03 00` "1-1" module
        // with whole-bank capacity/current here, which poisoned ha-emaldo's
        // initial discovery into a single fake module. Must stay silent.
        let mut st = State::default();
        st.battery.capacity_wh = 15_000.0;
        st.battery.voltage_v = 52.0;
        st.battery.soc_percent = 80.0;
        st.battery.power_w = 1200.0;
        st.battery.current_a = -20.0;
        st.battery.soh_percent = 99.0;
        st.battery.temp_c = 22.0;
        {
            let ctx = read_ctx(&st, 10_000);
            assert!(read_payload([0x06, 0x10], &[0], &ctx).is_none());
            assert!(read_payload([0x06, 0x10], &[1], &ctx).is_none());
            assert_eq!(read_payload([0x05, 0x10], &[], &ctx).unwrap()[28], 0);
        }
        // Stale packs (older than PACK_STALE_SECS) are no better than none.
        st.can.batteries = vec![can_pack(
            1,
            1,
            10_000 - crate::can_poll::PACK_STALE_SECS - 1,
        )];
        assert!(read_payload([0x06, 0x10], &[0], &read_ctx(&st, 10_000)).is_none());
    }

    #[test]
    fn fresh_cabinet_roster_drives_0x0e_0x0d_and_0x06_dense_indices() {
        let now = 5_000u64;
        let mut st = State::default();
        // Cabinet 2 has fresh BAK packs and dry water. Cabinet 5 has ONLY a
        // fresh wet water reading (its BAK pack is stale/silent). Cabinet 7
        // has only a stale pack and stale status -> ghost, must not appear.
        st.can.batteries = vec![
            can_pack(5, 1, now - crate::can_poll::PACK_STALE_SECS - 5), // stale cab 5 pack
            can_pack(2, 2, now),
            can_pack(7, 1, now - 90), // stale cab 7 pack
            can_pack(2, 1, now),
        ];
        st.can.cabinets = vec![
            crate::telemetry::CabinetStatus {
                cabinet: 5,
                water_raw: 300,
                last_seen: now,
            },
            crate::telemetry::CabinetStatus {
                cabinet: 2,
                water_raw: 700,
                last_seen: now,
            },
            // Duplicate cabinet 5 status entry must be deduped in roster.
            crate::telemetry::CabinetStatus {
                cabinet: 5,
                water_raw: 300,
                last_seen: now,
            },
            crate::telemetry::CabinetStatus {
                cabinet: 7,
                water_raw: 500,
                last_seen: now - 121,
            },
        ];
        assert_eq!(fresh_cabinets(&st, now), vec![2, 5]);
        let ctx = read_ctx(&st, now);
        assert_eq!(read_payload([0x0E, 0x10], &[], &ctx).unwrap(), vec![2u8]);

        // 0x0D dense index 0 -> physical cabinet 2 (dry), index 1 -> cabinet 5 (wet).
        let d0 = read_payload([0x0D, 0x10], &[0], &ctx).unwrap();
        assert_eq!(d0[0], 0);
        assert_eq!(parse_cabinet_state(&d0).unwrap().water_state, 0);
        let d1 = read_payload([0x0D, 0x10], &[1], &ctx).unwrap();
        assert_eq!(
            d1[0], 1,
            "fresh wet water on cab 5 reported without fresh BAK packs"
        );
        assert_eq!(parse_cabinet_state(&d1).unwrap().water_state, 1);
        // Absent index 2 -> NUL-version phantom, not cabinet 7 or ghost data.
        let d2 = read_payload([0x0D, 0x10], &[2], &ctx).unwrap();
        assert!(parse_cabinet_state(&d2).is_none());

        // 0x06 cabinet_index uses the same dense mapping [2 -> 0, 5 -> 1].
        // Only 2 packs are fresh (both in cabinet 2 -> cabinet_index 0).
        let p0 = read_payload([0x06, 0x10], &[0], &ctx).unwrap();
        let t0 = tail_offset(&p0);
        assert_eq!((p0[t0], p0[t0 + 1]), (0, 0));
        let p1 = read_payload([0x06, 0x10], &[1], &ctx).unwrap();
        assert_eq!(parse_battery_info(&p1).unwrap().barcode, "2-2");
        assert_eq!(p1[tail_offset(&p1)], 0);
        assert!(read_payload([0x06, 0x10], &[2], &ctx).is_none());

        // Now give cabinet 5 a fresh pack: it gets dense cabinet_index 1.
        st.can.batteries.push(can_pack(5, 2, now));
        let ctx = read_ctx(&st, now);
        let c5_pack = (0..3)
            .filter_map(|i| read_payload([0x06, 0x10], &[i], &ctx))
            .find(|p| parse_battery_info(p).unwrap().barcode == "5-2")
            .expect("cab 5 fresh pack answered");
        assert_eq!(
            c5_pack[tail_offset(&c5_pack)],
            1,
            "dense cabinet_index for physical cab 5"
        );
    }

    #[test]
    fn cabinet_water_threshold_and_clock_boundaries() {
        let now = 50_000u64;
        let mut st = State::default();
        // Fresh pack keeps cabinet 4 in fresh_cabinets even when its status
        // is stale or future-dated, isolating cabinet_water clock logic.
        st.can.batteries = vec![can_pack(4, 1, now)];
        for (raw, wire) in [(619u16, 1u8), (620, 0), (0, 1)] {
            st.can.cabinets = vec![crate::telemetry::CabinetStatus {
                cabinet: 4,
                water_raw: raw,
                last_seen: now,
            }];
            let p = read_payload([0x0D, 0x10], &[0], &read_ctx(&st, now)).unwrap();
            assert_eq!(p[0], wire, "raw {raw} water byte");
        }
        for (last_seen, wire_byte, want_water, label) in [
            (now - 120, 0u8, Some(false), "age 120 valid"),
            (now - 121, 0xFF, None, "age 121 unknown"),
            (now + 1, 0xFF, None, "future last_seen unknown"),
            (0u64, 0xFF, None, "never-seen status unknown"),
        ] {
            st.can.cabinets = vec![crate::telemetry::CabinetStatus {
                cabinet: 4,
                water_raw: 724, // dry when valid
                last_seen,
            }];
            assert_eq!(cabinet_water(&st, 0, now), want_water, "{label}");
            let p = read_payload([0x0D, 0x10], &[0], &read_ctx(&st, now)).unwrap();
            assert_eq!(p[0], wire_byte, "{label}");
            assert_eq!(parse_cabinet_state(&p).unwrap().water_state, wire_byte);
        }
    }

    #[test]
    fn absent_0x0d_indices_return_nul_version_phantom() {
        // No cabinets at all: 0x0E byte is clamped to 1, but 0x0D idx 0 must
        // still be the NUL-version phantom (not a fake cabinet 0 and not silent).
        let st = State::default();
        let ctx = read_ctx(&st, 1_000);
        assert_eq!(read_payload([0x0E, 0x10], &[], &ctx).unwrap(), vec![1]);
        for idx in [0u8, 1, 3, 255] {
            let p = read_payload([0x0D, 0x10], &[idx], &ctx)
                .expect("stock answers absent 0x0D with NUL-version phantom");
            assert_eq!(&p[..4], &[0, 0, 0, 0], "safe water/smoke/fan header bytes");
            let n = p[4] as usize;
            assert!(n > 0, "non-zero version length so NUL guard triggers");
            assert_eq!(p.len(), 5 + n + 1);
            assert!(
                p[5..5 + n].iter().all(|&b| b == 0),
                "all-zero version bytes"
            );
            assert_eq!(p[5 + n], idx, "echoes probed index");
            assert!(
                parse_cabinet_state(&p).is_none(),
                "lce-proto rejects phantom"
            );
        }

        // Present cabinet has non-NUL version; next index is phantom.
        let mut st = State::default();
        st.can.cabinets = vec![crate::telemetry::CabinetStatus {
            cabinet: 2,
            water_raw: 730,
            last_seen: 1_000,
        }];
        let ctx = read_ctx(&st, 1_000);
        let present = read_payload([0x0D, 0x10], &[0], &ctx).unwrap();
        let cs = parse_cabinet_state(&present).expect("present cabinet parses");
        assert!(!cs.firmware_version.is_empty());
        assert!(!cs.firmware_version.bytes().all(|b| b == 0));
        assert!(cs.firmware_version.starts_with("lce "));
        let absent = read_payload([0x0D, 0x10], &[1], &ctx).unwrap();
        assert!(parse_cabinet_state(&absent).is_none());
    }

    #[test]
    fn fan_byte_and_absent_inverter_are_honest_in_0x04() {
        for (raw, want) in [
            (None, 0xFFu8),
            (Some(2), 0xFF),
            (Some(255), 0xFF),
            (Some(0), 0),
            (Some(1), 1),
        ] {
            let p = inverter_payload(0, true, raw);
            assert_eq!(p[p.len() - 2], want, "fan_raw {raw:?}");
            assert_eq!(parse_inverter_info(&p).unwrap().fan_state, want);
        }

        let inv = |running, fan_raw| crate::telemetry::InverterState {
            running,
            fan_raw,
            ..Default::default()
        };
        let st = State {
            inverters: vec![
                inv(true, None),
                inv(true, Some(2)),
                inv(false, Some(0)),
                inv(true, Some(1)),
            ],
            ..Default::default()
        };
        let ctx = read_ctx(&st, 1_000);
        for (idx, want_fan) in [(0u8, 0xFFu8), (1, 0xFF), (2, 0), (3, 1)] {
            let parsed =
                read_payload([0x04, 0x10], &[idx], &ctx).and_then(|p| parse_inverter_info(&p));
            let ii = parsed.expect("present inverter answered and parsed");
            assert_eq!(ii.fan_state, want_fan, "inverter {idx}");
            assert_eq!(ii.index, idx);
        }
        // Absent inverter indices return None -> never produce a parsed entry.
        assert!(read_payload([0x04, 0x10], &[4], &ctx).is_none());
        assert!(read_payload([0x04, 0x10], &[4], &ctx)
            .and_then(|p| parse_inverter_info(&p))
            .is_none());
        let empty = State::default();
        assert!(read_payload([0x04, 0x10], &[0], &read_ctx(&empty, 1_000)).is_none());
    }

    fn hex_decode(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0);
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn hex_encode(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn battery_0x06_golden_vectors_match_shared_fixture() {
        // Shared fixture with Python tests/test_protocol_parity.py: header_hex
        // and tail_hex are fixed golden bytes, not produced by the encoder.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tests/fixtures/battery_0x06_vectors.json"
        )))
        .expect("valid fixture JSON");
        let vectors = fixture["vectors"].as_array().unwrap();
        assert!(vectors.len() >= 3, "at least 3 golden vectors");
        let mut seen_flags = std::collections::BTreeSet::new();
        for v in vectors {
            let name = v["name"].as_str().unwrap();
            let p = &v["pack"];
            let u = |k: &str| p[k].as_u64().unwrap();
            let b = |k: &str| p[k].as_bool().unwrap();
            let pack = crate::telemetry::CanBattery {
                cabinet: u("cabinet") as u8,
                position: u("position") as u8,
                voltage_mv: u("voltage_mv") as u16,
                current_ma: p["current_ma"].as_i64().unwrap() as i32,
                soc_percent: u("soc_percent") as u16,
                soc_hundredths: Some(u("soc_hundredths") as u16),
                full_charge: u("full_charge") as u16,
                discharges: u("discharges") as u16,
                health_percent: u("health_percent") as u16,
                temp_min_c: p["temp_min_c"].as_f64().unwrap(),
                temp_max_c: p["temp_max_c"].as_f64().unwrap(),
                temps_c: p["temps_c"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t.as_f64().unwrap())
                    .collect(),
                charge_mos_open: b("charge_mos_open"),
                discharge_mos_open: b("discharge_mos_open"),
                state_byte2: p["state_byte2"].as_u64().map(|x| x as u8),
                ..Default::default()
            };
            let cab_idx = v["cabinet_index"].as_u64().unwrap() as u8;
            let pos_idx = v["position_index"].as_u64().unwrap() as u8;
            let idx = v["index"].as_u64().unwrap() as u8;
            let got = battery_info_payload(&pack, cab_idx, pos_idx, idx);

            // Compare against fixed golden hex + exact strings independently.
            let exp = &v["expected"];
            let id_info = exp["id_info"].as_str().unwrap();
            let barcode = exp["barcode"].as_str().unwrap();
            let version = format!("lce {}", crate::VERSION);
            let mut want_bytes = hex_decode(v["header_hex"].as_str().unwrap());
            assert_eq!(want_bytes.len(), 24);
            for s in [id_info.to_string(), version.clone(), barcode.to_string()] {
                want_bytes.push(s.len() as u8);
                want_bytes.extend_from_slice(s.as_bytes());
            }
            want_bytes.extend_from_slice(&hex_decode(v["tail_hex"].as_str().unwrap()));

            assert_eq!(
                hex_encode(&got),
                hex_encode(&want_bytes),
                "encoder bytes differ from golden vector {name}"
            );
            assert_eq!(
                &got[24..25],
                &[id_info.len() as u8],
                "{name} non-empty id_info"
            );

            // lce-proto decoder parity on switch booleans, energy Wh and tail.
            let bi = parse_battery_info(&got).expect("plausible golden record");
            assert_eq!(
                u64::from(bi.state_flags),
                exp["switch_flags"].as_u64().unwrap()
            );
            assert_eq!(
                bi.discharge_switch_on,
                exp["discharge_switch_on"].as_bool().unwrap()
            );
            assert_eq!(
                bi.charge_switch_on,
                exp["charge_switch_on"].as_bool().unwrap()
            );
            assert_eq!(bi.soc, exp["soc"].as_u64().unwrap() as u32);
            assert_eq!(bi.soh, exp["soh"].as_u64().unwrap() as u32);
            assert_eq!(bi.voltage_mv, exp["voltage_mv"].as_u64().unwrap() as u32);
            assert_eq!(bi.current_ma, exp["current_ma"].as_i64().unwrap() as i32);
            assert_eq!(bi.cycle_count, exp["cycle_count"].as_u64().unwrap() as u32);
            assert_eq!(
                bi.current_energy_wh,
                exp["current_energy_wh"].as_u64().unwrap() as u32
            );
            assert_eq!(
                bi.full_energy_wh,
                exp["full_energy_wh"].as_u64().unwrap() as u32
            );
            assert_eq!(bi.faults, 0);
            assert_eq!(bi.id_info, id_info);
            assert_eq!(bi.version, version);
            assert_eq!(bi.barcode, barcode);
            assert_eq!(
                u16::from_le_bytes([got[2], got[3]]) as u64,
                exp["bms_temp_dk"].as_u64().unwrap()
            );
            assert_eq!(
                u16::from_le_bytes([got[4], got[5]]) as u64,
                exp["electrode_a_temp_dk"].as_u64().unwrap()
            );
            assert_eq!(
                u16::from_le_bytes([got[6], got[7]]) as u64,
                exp["electrode_b_temp_dk"].as_u64().unwrap()
            );
            let t = tail_offset(&got);
            assert_eq!(t + 5, got.len());
            assert_eq!(got[t], exp["cabinet_index"].as_u64().unwrap() as u8);
            assert_eq!(got[t + 1], exp["position_index"].as_u64().unwrap() as u8);
            assert_eq!(got[t + 2], exp["index"].as_u64().unwrap() as u8);
            assert_eq!(
                u16::from_le_bytes([got[t + 3], got[t + 4]]) as u64,
                exp["capacity_wh"].as_u64().unwrap()
            );
            seen_flags.insert(exp["switch_flags"].as_u64().unwrap());
        }
        assert_eq!(seen_flags, std::collections::BTreeSet::from([0, 1, 2, 3]));
    }

    #[test]
    fn reward_state_payloads_roundtrip() {
        let f = parse_fcr_state(&fcr_payload(6)).unwrap();
        assert_eq!(f.state, 6);
        assert_eq!(f.error_flag, Some(1)); // healthy

        assert_eq!(parse_vpp_state(&vpp_payload(true)), Some(true));

        let sp = parse_selling_protection(&selling_protection_payload(false, 0)).unwrap();
        assert!(!sp.on && sp.threshold_kwh == 0);

        let ms = parse_manual_selling(&manual_selling_payload()).unwrap();
        assert!(ms.first_use && !ms.enabled);

        let rc = parse_reserve_config(&reserve_config_payload(9855, 10, 30, 1)).unwrap();
        assert_eq!(
            (
                rc.full_charge_wh,
                rc.emergency_pct,
                rc.smart_pct,
                rc.reserve_mode,
                rc.enabled
            ),
            (9855, 10, 30, 1, 1)
        );

        let rs = parse_reserve_schedule(&reserve_schedule_payload(9855, 10, 30)).unwrap();
        assert_eq!(rs.weekday_hours.len(), 24);
        assert_eq!(rs.full_charge_wh, 9855);
        assert_eq!(rs.smart_pct, 30);

        assert!(parse_peak_schedule(&peak_schedule_payload()).is_some());

        assert_eq!(parse_ev_mode(&ev_mode_payload()).unwrap().mode, 1);

        let ec = emergency_charge_payload(false, 0, 0);
        assert_eq!(ec.len(), 9);
        assert_eq!(ec[0], 0);
        // The app reads wire 1 from 0x16 as reserveMode 2 (scheduled).
        assert_eq!(reserve_mode_payload(1, true), vec![1u8, 1]);
        let pt = price_track_payload(30, 10);
        assert!(pt.len() >= 11);
        assert_eq!(&pt[..4], &[30, 10, 5, 2]);
        assert_eq!((pt[9], pt[10]), (100, 98));
    }

    #[test]
    fn user_policy_gates() {
        let p = policy();
        assert_eq!(user_decision([0x30, 0xA0], &p), Decision::Read);
        assert_eq!(user_decision([0x06, 0x10], &p), Decision::Read);
        assert_eq!(user_decision([0x45, 0xA0], &p), Decision::Read);
        // Writes need control.
        assert!(matches!(
            user_decision([0x1A, 0xA0], &p),
            Decision::Ignore("control disabled")
        ));
        assert!(matches!(
            user_decision([0x05, 0xA0], &p),
            Decision::Ignore("control disabled")
        ));
        let c = Policy {
            control: true,
            ..policy()
        };
        assert_eq!(user_decision([0x1A, 0xA0], &c), Decision::OverrideWrite);
        assert!(matches!(
            user_decision([0x05, 0xA0], &c),
            Decision::RecordOnly("vpp")
        ));
        assert!(matches!(
            user_decision([0x5E, 0xA0], &c),
            Decision::RecordOnly("selling protection")
        ));
        // EV writes stay unmapped even with control on.
        assert!(matches!(
            user_decision([0x29, 0xA0], &c),
            Decision::Ignore(UNKNOWN_DIRECTIVE)
        ));
        let d = Policy {
            diagnostics: false,
            ..policy()
        };
        assert_eq!(
            user_decision([0x30, 0xA0], &d),
            Decision::Ignore("diagnostics disabled")
        );
    }

    #[test]
    fn server_policy_rails() {
        let p = policy();
        // The rails hold under every flag combination.
        for flag in [
            Policy::default(),
            Policy {
                control: true,
                ..Policy::default()
            },
            Policy {
                ack_ota: false,
                ..Policy::default()
            },
            Policy {
                control: true,
                ack_ota: false,
                ..Policy::default()
            },
        ] {
            assert!(matches!(
                server_decision("dc_act", &flag),
                Decision::Ignore("remote-access channel is never answered")
            ));
            assert!(matches!(
                server_decision("diag_channel", &flag),
                Decision::Ignore("remote-access channel is never answered")
            ));
            assert!(matches!(
                server_decision("reboot_batteries", &flag),
                Decision::Ignore("destructive vendor command ignored")
            ));
            assert!(matches!(
                server_decision("reset_module", &flag),
                Decision::Ignore("destructive vendor command ignored")
            ));
        }
        // OTA: acknowledged as installed when ack_ota is on.
        assert_eq!(server_decision("upgrade_firmware", &p), Decision::Ack);
        assert_eq!(server_decision("device_ota", &p), Decision::Ack);
        assert!(matches!(
            server_decision(
                "upgrade_firmware",
                &Policy {
                    ack_ota: false,
                    ..Policy::default()
                }
            ),
            Decision::Ignore("ack_ota disabled")
        ));
        // Reward schedules dispatch only with control.
        assert!(matches!(
            server_decision("set_fcr_schedule", &p),
            Decision::Ignore("control disabled")
        ));
        assert_eq!(
            server_decision(
                "set_fcr_schedule",
                &Policy {
                    control: true,
                    ..Policy::default()
                }
            ),
            Decision::Dispatch
        );
        assert_eq!(
            server_decision(
                "set_mfrr_schedule",
                &Policy {
                    control: true,
                    ..Policy::default()
                }
            ),
            Decision::Dispatch
        );
        assert_eq!(
            server_decision(
                "del_fcr_tasks",
                &Policy {
                    control: true,
                    ..Policy::default()
                }
            ),
            Decision::Dispatch
        );
        for verb in ["set_mfrr_eam_schedule", "set_fcr_complex_schedule"] {
            assert_eq!(
                server_decision(
                    verb,
                    &Policy {
                        control: true,
                        ..Policy::default()
                    }
                ),
                Decision::Dispatch,
                "{verb}"
            );
            assert_eq!(
                server_decision(verb, &p),
                Decision::Ignore("control disabled"),
                "{verb}"
            );
        }
        // Unknown server verbs stay closed.
        assert!(matches!(
            server_decision("magic_get_pv_status", &p),
            Decision::Ignore("unknown server verb")
        ));
        assert!(matches!(server_decision("", &p), Decision::Ignore(_)));
    }

    #[test]
    fn override_write_maps_to_set_override() {
        let mut payload = vec![72u8, 20, 1, 96];
        payload.extend_from_slice(&[0x10u8; 96]);
        let (slots, high, low, clear) = override_write_args(&payload).unwrap();
        assert!(!clear);
        assert_eq!(slots.len(), 96);
        assert_eq!((high, low), (72, 20));

        // range 0 = hands off to AI → clear.
        let clear_payload = vec![0u8, 0, 0, 96, 0x80];
        let (slots, _, _, clear) = override_write_args(&clear_payload).unwrap();
        assert!(clear && slots.is_empty());

        // Bad count → refused.
        assert!(override_write_args(&[72, 20, 1, 5, 1, 2, 3]).is_none());
        assert!(override_write_args(&[72, 20, 1]).is_none());

        // range 0 with a real action table is an override table (the app's
        // enable byte can be 0 while editing), not a clear.
        let mut ai_payload = vec![72u8, 20, 0, 96];
        let mut slots = vec![0x80u8; 96];
        slots[76] = 100; // 19:00 charge to 100%
        ai_payload.extend_from_slice(&slots);
        let (got, _, _, clear) = override_write_args(&ai_payload).unwrap();
        assert!(!clear);
        assert_eq!(got.len(), 96);
        assert_eq!(got[76], 100);
        // ... but range 0 with an all-0x80 table is still a clear.
        let mut empty_ai = vec![72u8, 20, 0, 96];
        empty_ai.extend_from_slice(&[0x80u8; 96]);
        let (got, _, _, clear) = override_write_args(&empty_ai).unwrap();
        assert!(clear && got.is_empty());
    }

    #[test]
    fn reserve_mode_selection_is_display_only_and_gated() {
        let p = Policy::default();
        assert_eq!(
            user_decision([0x19, 0xA0], &p),
            Decision::Ignore("control disabled")
        );
        let c = Policy {
            control: true,
            ..Policy::default()
        };
        assert_eq!(user_decision([0x19, 0xA0], &c), Decision::ReserveModeWrite);
        assert_eq!(user_decision([0x68, 0xA0], &c), Decision::ReserveModeWrite);
        assert_eq!(reserve_mode_args(&[2]), Some(2));
        assert_eq!(reserve_mode_args(&[1]), Some(1));
        assert_eq!(reserve_mode_args(&[0]), Some(0));
        assert!(reserve_mode_args(&[3]).is_none());
        assert!(reserve_mode_args(&[]).is_none());
    }

    #[test]
    fn emergency_charge_write_is_gated_and_maps_to_boost_window() {
        let off = Policy::default();
        assert_eq!(
            user_decision([0x01, 0xA0], &off),
            Decision::Ignore("control disabled")
        );
        let on = Policy {
            control: true,
            ..Policy::default()
        };
        assert_eq!(
            user_decision([0x01, 0xA0], &on),
            Decision::EmergencyChargeWrite
        );
        // Clustering variants used by the master/multi-device screen.
        assert_eq!(
            user_decision([0x64, 0xA0], &on),
            Decision::EmergencyChargeWrite
        );
        assert_eq!(
            user_decision([0x64, 0xA0], &off),
            Decision::Ignore("control disabled")
        );
        // 0x02 and its clustering twin remain diagnostic reads.
        assert_eq!(user_decision([0x02, 0xA0], &off), Decision::Read);
        assert_eq!(user_decision([0x65, 0xA0], &off), Decision::Read);

        let payload = cmds::encode_emergency_charge(true, 1_800_000_000, 1_800_172_800);
        assert_eq!(
            emergency_charge_args(&payload),
            Some(EmergencyChargeCmd::On {
                start: 1_800_000_000,
                end: 1_800_172_800
            })
        );
        assert_eq!(
            emergency_charge_args(&[0u8; 9]),
            Some(EmergencyChargeCmd::Off)
        );
        // on=0 with a stale window also cancels.
        let mut cancel = payload.clone();
        cancel[0] = 0;
        assert_eq!(
            emergency_charge_args(&cancel),
            Some(EmergencyChargeCmd::Off)
        );
        assert!(emergency_charge_args(&[1, 2, 3]).is_none());
    }

    #[test]
    fn emergency_charge_read_reports_the_boost_window() {
        let st = State::default();
        let mut ctx = ReadCtx {
            state: &st,
            override_active: false,
            override_slots: &[],
            reserve_percent: 30.0,
            absolute_min_percent: 10.0,
            vpp_on: false,
            selling: (false, 0),
            boost_window: Some((1_000, 2_000)),
            reserve_wire_mode: 2,
            now: 1_500,
        };
        let p = read_payload([0x02, 0xA0], &[], &ctx).unwrap();
        assert_eq!(p[0], 1);
        assert_eq!(u32::from_le_bytes(p[1..5].try_into().unwrap()), 1_000);
        assert_eq!(u32::from_le_bytes(p[5..9].try_into().unwrap()), 2_000);
        // The multi-device/clustering screen reads the same state on 0x65.
        assert_eq!(read_payload([0x65, 0xA0], &[], &ctx).unwrap(), p);
        assert_eq!(
            read_payload([0x71, 0xA0], &[], &ctx).unwrap(),
            read_payload([0x16, 0xA0], &[], &ctx).unwrap()
        );
        // An expired window reads as off.
        ctx.now = 2_000;
        let p = read_payload([0x02, 0xA0], &[], &ctx).unwrap();
        assert_eq!(p, vec![0u8; 9]);
    }

    #[test]
    fn read_payloads_comes_from_state() {
        let mut st = State::default();
        st.battery.power_w = 1234.0;
        st.pv.power_w = 500.0;
        st.grid.net_w = 200.0;
        st.load.net_w = 600.0;
        st.meter.updated_at = 1_000;
        st.gridrewards.e2e_state = Some(2);
        let ctx = ReadCtx {
            state: &st,
            override_active: false,
            override_slots: &[],
            reserve_percent: 30.0,
            absolute_min_percent: 10.0,
            vpp_on: false,
            selling: (false, 0),
            boost_window: None,
            reserve_wire_mode: 2,
            now: 1_050,
        };
        let pf = parse_power_flow(&read_payload([0x30, 0xA0], &[], &ctx).unwrap()).unwrap();
        // The wire format carries ×100 W, so 1234 W truncates to 1200.
        assert_eq!(pf.battery_w, -1200);
        assert!(pf.grid_valid); // meter 50 s old
        assert!(!pf.bsensor_valid); // no packs in the synthetic state
        let f = parse_fcr_state(&read_payload([0x45, 0xA0], &[], &ctx).unwrap()).unwrap();
        assert_eq!(f.state, 2);
        let rc = parse_reserve_config(&read_payload([0x5B, 0xA0], &[], &ctx).unwrap()).unwrap();
        assert_eq!((rc.smart_pct, rc.emergency_pct), (30, 10));
        for (cmd, len) in [
            ([0x00, 0x10], 26),
            ([0x01, 0x10], 24),
            ([0x02, 0x10], 24),
            ([0x07, 0xA0], 5),
            ([0x10, 0xA0], 0),
            ([0x11, 0xA0], 1),
            ([0x25, 0xA0], 1),
            ([0x33, 0xA0], 26),
            ([0x43, 0xA0], 3),
            ([0x47, 0xA0], 2),
            ([0x52, 0xA0], 2),
        ] {
            let p = read_payload(cmd, &[], &ctx).expect("polling read answered");
            assert_eq!(p.len(), len, "cmd {cmd:02x?}");
        }
        assert_eq!(
            read_payload([0x07, 0xA0], &[], &ctx).unwrap(),
            vec![3, 3, 60, 60, 1]
        );
        let ai = read_payload([0x1B, 0xA0], &[], &ctx).unwrap();
        assert_eq!(ai, read_payload([0x92, 0xA0], &[], &ctx).unwrap());
        assert_eq!(ai[2], 1);
        assert_eq!(ai[7], 15);
        assert_eq!(ai[8], 96);
        assert_eq!(ai.len(), 105);
    }
}
