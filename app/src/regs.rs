// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Register map constants.
//
// RECOVERED FROM THE VENDOR BINARY (2026-11-25, Ghidra/pclntab analysis of
// emaldo_iot_fw v2.35.x — see docs/REGISTERS.md for the full evidence):
// the vendor ships TWO inverter drivers. Our unit (sysfs
// inverter_factory=HS) uses the **HiSolar** driver; the 0x3600 block from
// the original handover belongs to the INVT driver (other models).
//
// HiSolar (our unit):
//   slow/full block : input registers 0x0FA0 (4000), 0x2B (43) registers
//   fast/power block: input registers 0x0FAF (4015), 0x12 (18) registers
//   values are big-endian u16/s16 per Modbus wire order (CONCAT11 in the
//   vendor parser); several power fields are scaled x100.
//   control (holding) registers — all validated writes in the vendor code:
//     0x0FD3 (4051) AC on/off (0/1)              [ToggleAlternatingCurrent]
//     0x0FD8 (4056) max power, s16, +-3600       [SetMaximumPower]
//     0x0FD9 (4057) MPPT max power               [SetMPPTMaximumPower]
//     0x0FDA (4058) battery charging voltage     [UpdateBatteryChargingVoltage]
//     0x0FDD (4061) battery max power, s16 +-3600 [SetBatteryMaximumPower]
//     0x0FE0 (4064) battery charging voltage (2) [UpdateBatteryChargingVoltage]
//     0x0FF6 (4086) boost on/off (model HS_1_5)  [ToggleBoost]
//
// INVT (other models, reference only):
//   telemetry block 0x3600, 0x61 registers; control 0x3018/0x3021/0x3631.
//
// BST (Power Store PS1-BAK10-HS10 — RECOVERED FROM THE VENDOR BINARY
// 2026-12-13, inverters/bst package disassembly; see docs/REGISTERS.md
// "BST" for the per-function evidence):
//   telemetry block : holding registers 0xFE06 (RegisterStartAddress),
//                     24 registers (RegisterDataMaxLength is an instance
//                     field; 24 answer on the live Store)
//   setpoint        : 0xFE1D, s16 +-3600 W per phase, FC06 single-register
//                     write — and SIGN-INVERTED against our (+ = charge)
//                     convention: the vendor's SetMaximumPower writes -p
//                     (rsb before the write) and its ReadControlData
//                     negates the read-back. The vendor re-writes 0 to
//                     0xFE1D on idle (live Store captures agree).
//   not implemented by the vendor driver (error stubs): SetMPPTMaximum-
//   Power, SetBatteryMaximumPower, ToggleAlternatingCurrent.
//   AC unit (vendor flag --inv-bst-ac-addr, USB7 slave 0x10): 0xDF52 x6 =
//   V1..V3 + frequency, no active power register known; the vendor also
//   polls 0xDF58/0xDF5A and commands 0xA1/0xA2 on 0xDF5A (bst.(*AC).Toggle).
//
// Offsets INSIDE the HiSolar blocks (which offset is grid/PV/battery/SOC)
// are still TODO(validate) — field-level mapping happens against live
// telemetry in the Phase-2 window (docs/RUST_DRIVER_PHASE2.md §8).

/// HiSolar slow/full read block.
pub const HS_BLOCK_ADDR: u16 = 0x0FA0;
pub const HS_BLOCK_COUNT: u16 = 0x2B;
/// HiSolar fast/power read block.
pub const HS_FAST_ADDR: u16 = 0x0FAF;
pub const HS_FAST_COUNT: u16 = 0x12;

/// HiSolar balancing grid-frequency register (`0x0FB2`, mHz), readable on
/// its own during fast-FCR windows.
pub const HS_BALANCING_FREQ_REG: u16 = 0x0FB2;

/// Byte offsets inside the HiSolar `0x0FA0` block (big-endian u16/s16).
pub mod hs_field {
    /// `0x0FB2` (byte 0x24): grid frequency in mHz (u16 × 0.001 Hz; 50000 =
    /// 50.000 Hz). This is the register the vendor's FCR/balancing path reads
    /// (`hisolar.ReadBalancingData` @ 0xc5b1ac in iot v2.35.x), unlike 0x0FBD
    /// (byte 0x3A, ×0.01 Hz) used for display telemetry. As a signed s16,
    /// 50000 reads as -15536 — the old "≈ -1550, purpose unknown" entry.
    pub const BALANCING_FREQ: usize = 0x24;
}

/// HiSolar control (holding) registers — PHASE 2 ONLY, never written in
/// Phase 1. Units/semantics per the vendor functions named above.
#[allow(dead_code)] // consumed by the Phase-2 control module
pub mod hs_control {
    pub const AC_ON_OFF: u16 = 0x0FD3;
    pub const MAX_POWER: u16 = 0x0FD8; // s16 +-3600; live-verified steering register (+ = charge)
    pub const MPPT_MAX_POWER: u16 = 0x0FD9;
    pub const BAT_CHARGE_VOLTAGE: u16 = 0x0FDA;
    pub const BAT_MAX_POWER: u16 = 0x0FDD; // s16 +-3600; limit only, does not command flow
    pub const BAT_CHARGE_VOLTAGE2: u16 = 0x0FE0;
    pub const BOOST_ON_OFF: u16 = 0x0FF6; // HS_1_5 only
    /// Vendor-side write validation: value + 3600 must be <= 7200 (u16).
    pub const POWER_LIMIT_ABS_MAX: i32 = 3600;
}

/// BST (Power Store) read block and control registers. Semantics per the
/// module header above; the setpoint helpers below hide the sign inversion.
#[allow(dead_code)] // steering surface for the Store window
pub const BST_BLOCK_ADDR: u16 = 0xFE06;
#[allow(dead_code)]
pub const BST_BLOCK_COUNT: u16 = 24;

/// Field indices INSIDE the 0xFE06 x24 read block (index = 0xFE06 + n),
/// mapped against live Store captures (2026-12-14: idle + under a latched
/// ±1000 W/phase setpoint on 0xFE1D). See docs/REGISTERS.md "BST".
#[allow(dead_code)] // decoded in poll::read_once_bst
pub mod bst_field {
    /// Phase (AC) voltage, x0.1 V (2234 -> 223.4 V).
    pub const V_PHASE: usize = 11; // 0xFE11
    /// Grid frequency, x0.01 Hz (4994 -> 49.94 Hz).
    pub const GRID_FREQ: usize = 13; // 0xFE13
    /// Battery power/current, s16, + = discharge. On discharge this tracked
    /// the COMMAND, not the measured pack: ~+999 register while the pack
    /// actually moved ~-7.98 A (~415 W) on CAN (live Store, 2026-12-14).
    /// Treat as a commanded/target value, NOT measured battery W — pack
    /// truth is the CAN BMS current. Not decoded into `power_w`.
    pub const BAT_POWER_DIS: usize = 14; // 0xFE14
    /// Same quantity, opposite sign (+ = charge). See BAT_POWER_DIS note.
    pub const BAT_POWER_CHG: usize = 15; // 0xFE15
    /// Second voltage-like field, x0.1 V.
    pub const V_PHASE2: usize = 16; // 0xFE16
    /// Tracks power (+ = discharge); 0xFE1B reached +1075 on discharge.
    pub const POWER_C: usize = 20; // 0xFE1A
    pub const POWER_D: usize = 21; // 0xFE1B
    /// Setpoint echo, s16, + = discharge = the raw value written to 0xFE1D
    /// (confirmed). bst_decode_setpoint gives our (+ = charge) convention.
    pub const SETPOINT_ECHO: usize = 23; // 0xFE1D
}

#[allow(dead_code)] // steering surface for the Store window
pub mod bst_control {
    /// s16 +-3600 W per phase, register holds the sign-inverted value
    /// (encode_setpoint/decode_setpoint below own that).
    pub const MAX_POWER: u16 = 0xFE1D;
    pub const POWER_LIMIT_ABS_MAX: i32 = 3600;
    /// BST AC unit block (V1..V3 + frequency; no active power known).
    pub const AC_BLOCK_ADDR: u16 = 0xDF52;
    pub const AC_BLOCK_COUNT: u16 = 6;
}

/// Encode our (+ = charge) per-phase setpoint for the BST `0xFE1D`
/// register: bounded like the vendor's own check and sign-inverted like
/// the vendor's write.
pub fn bst_encode_setpoint(w: i32) -> Result<u16, String> {
    if !(-3600..=3600).contains(&w) {
        return Err(format!("out of range -3600..3600 W: {w}"));
    }
    Ok(((-w) as i64 & 0xFFFF) as u16)
}

/// Decode a `0xFE1D` read-back into our (+ = charge) convention.
pub fn bst_decode_setpoint(raw: u16) -> i32 {
    -(raw as i16 as i32)
}

/// INVT telemetry block (other models; kept for reference/bench).
#[allow(dead_code)]
pub const INV_BLOCK_ADDR: u16 = 0x3600;
#[allow(dead_code)]
pub const INV_BLOCK_COUNT: u16 = 0x60;
/// INVT control/status registers (vendor: cloudr.setInvtInverterType).
#[allow(dead_code)]
pub const REG_0X3018: u16 = 0x3018;
#[allow(dead_code)]
pub const REG_0X3021: u16 = 0x3021;

/// Secondary read block ("invS.GetData 4090/4062 err", INVT-side).
#[allow(dead_code)]
pub const SECONDARY_ADDR: u16 = 4090;
#[allow(dead_code)]
pub const SECONDARY_COUNT: u16 = 28;

/// Default slave ids (config overrides; TODO(validate) by walking
/// 1..10 and 240..250 on live hardware).
#[allow(dead_code)] // defaults live in config::HardwareConfig
pub const DEFAULT_INVERTER_SLAVE: u8 = 1;
#[allow(dead_code)]
pub const DEFAULT_BMS_SLAVE: u8 = 247;

/// b-sensor grid meter (the live grid CT on the meter port). Block and slave
/// confirmed on a live Store (2026-12-14: USB1 slave 1, per-phase power). Read
/// FC03. Used by the general dump mode and the meter poll.
#[allow(dead_code)] // consumed by dump mode / meter path
pub const METER_BLOCK_ADDR: u16 = 0x0061;
#[allow(dead_code)]
pub const METER_BLOCK_COUNT: u16 = 23;

/// Model-agnostic family probe: the requests that distinguish a HiSolar (Core)
/// phase inverter from a BST (Store) one, on a configured slave. Mirrors
/// poll::probe_port so discovery and the running poller agree. Returns
/// (slave, fc, addr, count); the first reply selects the family + slave.
pub fn probe_table(cfg_slave: u8) -> Vec<(u8, u8, u16, u16)> {
    vec![
        (cfg_slave, 0x03, hs_control::MAX_POWER, 6), // hisolar answers here
        (cfg_slave, 0x03, BST_BLOCK_ADDR, 2),        // bst on the configured slave
        (0xFF, 0x03, BST_BLOCK_ADDR, 2),             // bst broadcast slave (default)
    ]
}

/// The standard read catalog for a family: enough to reconstruct telemetry and
/// the setpoint echo, identical for every unit of that family so owner dumps
/// line up. Unknown/auto reads both dialects so the answers reveal the family.
/// Each entry is (fc, addr, count).
pub fn inverter_catalog(family: &str) -> Vec<(u8, u16, u16)> {
    match family {
        "hisolar" => vec![
            (0x03, HS_BLOCK_ADDR, HS_BLOCK_COUNT),
            (0x03, HS_FAST_ADDR, HS_FAST_COUNT),
            (0x03, hs_control::MAX_POWER, 6),
        ],
        "bst" => vec![(0x03, BST_BLOCK_ADDR, BST_BLOCK_COUNT)],
        _ => vec![
            (0x03, HS_BLOCK_ADDR, HS_BLOCK_COUNT),
            (0x03, HS_FAST_ADDR, HS_FAST_COUNT),
            (0x03, hs_control::MAX_POWER, 6),
            (0x03, BST_BLOCK_ADDR, BST_BLOCK_COUNT),
        ],
    }
}

/// The grid-meter read catalog (one block; family-independent).
pub fn meter_catalog() -> Vec<(u8, u16, u16)> {
    vec![(0x03, METER_BLOCK_ADDR, METER_BLOCK_COUNT)]
}

/// Given the probe-table replies for one port, pick the family and the slave
/// that answered. HiSolar is decided by a reply on the setpoint block; BST by a
/// reply on its telemetry block. Returns None when the port is silent.
pub fn pick_family(probed: &[(u8, u16, bool)]) -> Option<(&'static str, u8)> {
    // probed: (slave, addr, ok). First hisolar-style answer wins, then BST.
    if let Some((slave, _, _)) = probed
        .iter()
        .find(|(_, addr, ok)| *ok && *addr == hs_control::MAX_POWER)
    {
        return Some(("hisolar", *slave));
    }
    if let Some((slave, _, _)) = probed
        .iter()
        .find(|(_, addr, ok)| *ok && *addr == BST_BLOCK_ADDR)
    {
        return Some(("bst", *slave));
    }
    None
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn probe_table_covers_both_families_on_cfg_and_broadcast_slave() {
        let t = probe_table(7);
        assert_eq!(t[0], (7, 0x03, hs_control::MAX_POWER, 6));
        assert_eq!(t[1], (7, 0x03, BST_BLOCK_ADDR, 2));
        assert_eq!(t[2], (0xFF, 0x03, BST_BLOCK_ADDR, 2));
    }

    #[test]
    fn family_catalogs_are_stable_and_known() {
        assert_eq!(
            inverter_catalog("bst"),
            vec![(0x03, BST_BLOCK_ADDR, BST_BLOCK_COUNT)]
        );
        assert_eq!(inverter_catalog("hisolar").len(), 3);
        // unknown/auto is the union so the reply identifies the family.
        assert!(inverter_catalog("auto").len() >= 4);
        assert_eq!(
            meter_catalog(),
            vec![(0x03, METER_BLOCK_ADDR, METER_BLOCK_COUNT)]
        );
    }

    #[test]
    fn pick_family_reads_the_answering_slave() {
        // A Store on the broadcast slave.
        let p = [
            (7, hs_control::MAX_POWER, false),
            (7, BST_BLOCK_ADDR, false),
            (0xFF, BST_BLOCK_ADDR, true),
        ];
        assert_eq!(pick_family(&p), Some(("bst", 0xFF)));
        // A Core on the configured slave.
        let p = [(1, hs_control::MAX_POWER, true)];
        assert_eq!(pick_family(&p), Some(("hisolar", 1)));
        // Silent port: no family.
        let p = [
            (1, hs_control::MAX_POWER, false),
            (0xFF, BST_BLOCK_ADDR, false),
        ];
        assert_eq!(pick_family(&p), None);
    }
}

#[cfg(test)]
mod bst_tests {
    use super::*;

    #[test]
    fn bst_setpoint_encoding_is_sign_inverted_and_bounded() {
        assert_eq!(bst_encode_setpoint(0).unwrap(), 0);
        assert_eq!(bst_encode_setpoint(1500).unwrap(), 1500u16.wrapping_neg());
        assert_eq!(bst_encode_setpoint(-1500).unwrap(), 1500);
        assert_eq!(bst_decode_setpoint(1500u16.wrapping_neg()), 1500);
        assert_eq!(bst_decode_setpoint(1500), -1500);
        // round-trip: ours -> register -> ours
        for w in [-3600, -1234, -1, 0, 1, 999, 3600] {
            assert_eq!(bst_decode_setpoint(bst_encode_setpoint(w).unwrap()), w);
        }
        assert!(bst_encode_setpoint(3601).is_err());
        assert!(bst_encode_setpoint(-3601).is_err());
    }
}
