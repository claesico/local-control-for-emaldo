// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Housekeeping-MCU / LoRa-IO sidecar sysfs reader. The vendor kernel driver
// exposes /sys/class/mcu/mcu1/*; reading it is independent of the Modbus UART,
// so this is the safe telemetry source on the live battery while the vendor
// app owns /dev/ttymxc2.
//
// Live module on the reference unit: /root/bin/mcu_driver.ko version 1.0.4
// (loaded by /etc/rc.local, binds fsl,lora-uart on UART2 serial@21e8000; the
// name `mcu1` comes from DT serial alias `serial1`, while its char minor is
// allocated separately). Emaldo's published GPL source package contains
// mcu_driver 1.0.5 (GPL-2.0-only in din.c/mcu_drv.c — do not paste into this
// GPL-3.0-only crate).
//
// Nodes seen on live hardware (2026-11-25): inverter_0..2 (inverter 1..3 IOs
// 0xBC..0xBE), mcu_status (from 1.0.5 source: THREE integers `charge dc_input
// pwr_status` — backup-battery charge state, DC input present, MCU power
// state — NOT inverter switch state; never WRITE to it: strings starting
// `power_of` trigger Din_poweroff 0xF5!), con_power (0xC7, gates pack-side
// comms/AUX — dangerous), temperature ("-999.00" sentinel when unpopulated),
// hardware_version, mcu_version, inverter_factory, mcu_mode, updata_mode
// (READ is side-effect-free; writing '1' sends Din_updata_mode 0xF3 into MCU
// OTA mode), ev_green, ev_red, network_4g_power (0xC9 4G modem power rail).
// `mcu_rst` is write-only (not open-gated; pulses reset GPIO high 100-500 ms)
// and never touched. Values are kept as raw strings (docs/DRIVER_OPERATION.md
// "The MCU link (sidecar)" for the full source cross-check).

use crate::telemetry::McuState;
use std::fs;
use std::path::Path;

/// Static/identification nodes. They do not change while running (and
/// `temperature` is the firmware's `-999.00` "unpopulated" sentinel on this
/// unit), so they are read only at startup (`read_mcu(path, true)`), never on
/// the per-tick path. Anything writable that could change hardware state
/// (mcu_rst, ev_*, network_4g_power, con_power, updata_mode) is either
/// read-only here or skipped entirely.
const EXTRA_NODES: &[&str] = &[
    "temperature",
    "hardware_version",
    "mcu_version",
    "inverter_factory",
    "mcu_mode",
];

/// Read the MCU sysfs state.
///
/// `full = true` also reads the static identification nodes (`EXTRA_NODES`)
/// — do that once at startup. The per-tick reader passes `false`: it only
/// touches the live signals (`inverter_0..2`, `mcu_status` and `con_power`
/// — note `mcu_status` is the 3-value power-status string, read-only here),
/// which is all the sleep/switch logic needs and avoids re-reading dead
/// data every few seconds. All reads here are pure sysfs show callbacks
/// (show_mcu_status runs `Din_get_status` when users>0 but never powers off;
/// only its store callback handles `power_off`).
pub fn read_mcu(sysfs: &str, full: bool) -> McuState {
    let base = Path::new(sysfs);
    let mut st = McuState {
        present: base.is_dir(),
        ..Default::default()
    };
    if !st.present {
        return st;
    }
    let read = |name: &str| -> String {
        fs::read_to_string(base.join(name))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    for i in 0..3 {
        let v = read(&format!("inverter_{i}"));
        if !v.is_empty() {
            st.inverter.push(v);
        }
    }
    st.mcu_status = read("mcu_status");
    st.con_power = read("con_power");
    if full {
        for name in EXTRA_NODES {
            let v = read(name);
            if !v.is_empty() {
                st.extra.insert(name.to_string(), v);
            }
        }
    }
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_tree_is_absent() {
        let st = read_mcu("/nonexistent/mcu1", true);
        assert!(!st.present);
        assert!(st.inverter.is_empty());
    }

    #[test]
    fn reads_files() {
        let dir = std::env::temp_dir().join(format!("mcu-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("inverter_0"), "1\n").unwrap();
        fs::write(dir.join("mcu_status"), "ok\n").unwrap();
        fs::write(dir.join("con_power"), "0\n").unwrap();
        fs::write(dir.join("mcu_version"), "1.0.4\n").unwrap();
        let st = read_mcu(dir.to_str().unwrap(), true);
        assert!(st.present);
        assert_eq!(st.inverter, vec!["1"]);
        assert_eq!(st.mcu_status, "ok");
        assert_eq!(st.extra.get("mcu_version").unwrap(), "1.0.4");
        // Light (per-tick) read skips the static nodes but keeps the switches.
        let light = read_mcu(dir.to_str().unwrap(), false);
        assert_eq!(light.inverter, vec!["1"]);
        assert!(
            light.extra.is_empty(),
            "per-tick read must not touch EXTRA_NODES"
        );
        fs::remove_dir_all(&dir).ok();
    }
}

/// Re-assert that all three inverter outputs are switched on, by writing
/// `1` to `/sys/class/mcu/mcu1/inverter_0..2` (plain sysfs files per PR #2;
/// the vendor app does the same ~6 s after start and holds them). This is
/// the only sysfs write the driver performs; it does NOT touch mcu_rst,
/// con_power, ev_*, network_4g_power or updata_mode.
///
/// Gated by `hardware.inverter_switches` in config. Returns the number of
/// switches confirmed on.
pub fn assert_inverters_on(sysfs: &str) -> Result<usize, String> {
    use std::io::Write;
    let base = Path::new(sysfs);
    if !base.is_dir() {
        return Err(format!("{} missing", base.display()));
    }
    let mut on = 0usize;
    for i in 0..3 {
        let p = base.join(format!("inverter_{i}"));
        let cur = fs::read_to_string(&p).unwrap_or_default();
        if cur.trim() == "1" {
            on += 1;
            continue;
        }
        match fs::OpenOptions::new().write(true).open(&p) {
            Ok(mut f) => {
                if f.write_all(b"1").is_ok() {
                    let after = fs::read_to_string(&p).unwrap_or_default();
                    if after.trim() == "1" {
                        on += 1;
                    }
                }
            }
            Err(e) => return Err(format!("open {}: {e}", p.display())),
        }
    }
    Ok(on)
}

#[cfg(test)]
mod switch_tests {
    #[test]
    fn assert_inverters_on_missing_dir_errors() {
        assert!(super::assert_inverters_on("/nonexistent/mcu").is_err());
    }
}
