// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// local-control-for-emaldo — lean Rust driver for the Emaldo Power Core 2.0 module.
//
// Phase 1: read-only hardware telemetry over Modbus RTU and the MCU
// sysfs, e-ink display, MQTT + Home Assistant discovery, authenticated
// TLS web UI.
// Phase 2: policy engine + control writes. ALL bus writes go through
// control.rs. They are ON by default in the driver role (it owns the bus);
// `--read-only` or control.writes_enabled=false makes them journaled
// WOULD-WRITEs. The bridge role keeps them off: the vendor app controls.
// No OTA, no vendor cloud, vendor app and identity files untouched.

mod accounts;
mod acsolar;
mod backlight;
mod backtest;
#[allow(dead_code)] // exercised once the BMS frame layout is captured (docs/REGISTERS.md)
mod bms;
mod boost;
#[cfg(feature = "bridge")]
mod bridge;
mod bus;
mod can;
mod can_poll;
mod commands;
mod config;
mod control;
mod derate;
mod discovery;
mod display;
mod dns;
mod dp;
mod eds;
mod ev;
mod ev_charge_now;
mod ev_control;
mod ev_ctrl;
mod ev_driver;
mod ev_schedule;
mod ev_transaction;
mod evtap;
mod extpv;
mod font;
mod fuse;
mod geo;
// [gridrewards] self-contained grid-rewards / FCR / mFRR module.
mod allowance;
mod eventlog;
mod gridrewards;
mod hardlimits;
mod hardware;
mod history;
mod https;
mod iot_button;
mod linrules;
mod loadforecast;
mod logship;
mod mcu;
mod mcu_proto;
mod mdns;
mod meter;
mod metno;
mod modbus;
mod mqtt;
mod mqtt_override;
mod mqtt_snapshot;
mod ocpp;
mod ocpp_server;
mod optimizer;
mod outtemp;
mod panel;
mod phasebal;
mod phone_planner;
mod planners;
mod policy;
mod poll;
mod powerfail;
mod price_forecast;
mod prices;
#[cfg(test)]
mod ptytest;
mod regs;
mod reserve;
mod rs485;
mod savings;
mod serial;
mod sim;
mod simple;
mod sleep;
mod slotnet;
mod solar;
mod solarcal;
mod tariff;
mod telemetry;
mod timectl;
mod tls;
mod update;
mod util;
// [vendor_cloud] seam: official-server leg (presence + diagnostics + gated
// control). Remove with the app/src/vendor_cloud/ directory.
mod vendor_cloud;
mod vendor_hysteresis;
mod vendor_planner;
mod vendor_prices;
mod vendor_protection;
#[cfg(test)]
mod water_tests;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// One version string for both roles: the crate version.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Which role the argv selects. The bridge keeps its own command words (they
/// are what the existing systemd unit and the operator docs already use), so
/// the unified binary recognises them and hands the whole command line over.
enum Role {
    #[cfg(feature = "bridge")]
    Bridge,
    Driver,
    /// No role word: decided at start-up (see [`detect_role`]).
    Auto,
}

#[cfg(feature = "bridge")]
const BRIDGE_COMMANDS: [&str; 8] = [
    "bridge",
    "run",
    "mode",
    "certs",
    "hash-password",
    "config",
    "lte",
    "version",
];

#[cfg(feature = "bridge")]
fn role_of(argv: &[String]) -> Role {
    // Global options may precede the command word (`lce --config X
    // mode status`), so the command is the first token that is neither an
    // option nor the value of one.
    const VALUE_OPTS: [&str; 2] = ["--config", "--state-dir"];
    let mut i = 0;
    while i < argv.len() {
        let w = argv[i].as_str();
        if VALUE_OPTS.contains(&w) {
            i += 2;
            continue;
        }
        // A driver switch (`--mcu-probe`) is not a command word; skip it.
        if w.starts_with('-') && !BRIDGE_COMMANDS.contains(&w) {
            i += 1;
            continue;
        }
        break;
    }
    match argv.get(i).map(String::as_str) {
        Some("driver") => Role::Driver,
        Some("auto") => Role::Auto,
        Some(w) if BRIDGE_COMMANDS.contains(&w) => Role::Bridge,
        _ => Role::Auto,
    }
}

#[cfg(not(feature = "bridge"))]
fn role_of(argv: &[String]) -> Role {
    // Release builds are driver-only; honour an explicit leading `driver`
    // even after global options, and otherwise let the driver parser decide.
    const VALUE_OPTS: [&str; 2] = ["--config", "--state-dir"];
    let mut i = 0;
    while i < argv.len() {
        let w = argv[i].as_str();
        if VALUE_OPTS.contains(&w) {
            i += 2;
            continue;
        }
        if w.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    match argv.get(i).map(String::as_str) {
        Some("driver") => Role::Driver,
        _ => Role::Auto,
    }
}

/// No command word: run whichever role the machine needs. With the bridge
/// developer feature compiled in, the vendor app's presence means the bridge
/// (stand in front of its cloud path); without it, every build is a driver.
#[cfg(feature = "bridge")]
fn detect_role(argv: &[String]) -> Role {
    let explicit = argv
        .iter()
        .any(|a| a == "bridge" || a == "run" || BRIDGE_COMMANDS.contains(&a.as_str()));
    if explicit {
        return Role::Bridge;
    }
    if vendor_app_running() {
        eprintln!("lce: vendor app running -> bridge role");
        Role::Bridge
    } else {
        eprintln!("lce: vendor app not running -> driver role");
        Role::Driver
    }
}

#[cfg(not(feature = "bridge"))]
fn detect_role(_argv: &[String]) -> Role {
    Role::Driver
}

/// `pgrep -f /root/bin/app`, the same check the mode switch uses.
pub(crate) fn vendor_app_running() -> bool {
    // Match the executable itself, not command-line text: `pgrep -f` also
    // matches shells/scripts that merely mention the path (our own probe
    // invocations did), flipping the role decision at random.
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(link) = std::fs::read_link(format!("/proc/{name}/exe")) {
            if link == std::path::Path::new("/root/bin/app") {
                return true;
            }
        }
    }
    false
}

/// Whether the vendor `canapp` cabinet bridge (`/root/bin/cabinet`) is
/// running. It polls `can0` (discovery/status) and owns `/run/cabinet`, so
/// direct CAN seat-control probes must not run alongside it.
pub(crate) fn cabinet_bridge_running() -> bool {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(link) = std::fs::read_link(format!("/proc/{name}/exe")) {
            if link == std::path::Path::new("/root/bin/cabinet") {
                return true;
            }
        }
    }
    false
}

/// The bridge's own argument list: everything except a leading `bridge` word.
/// Global options (`--config`, `--state-dir`) stay where the operator put them;
/// the bridge parser accepts them on either side of the command word.
#[cfg(feature = "bridge")]
fn bridge_args(argv: &[String]) -> &[String] {
    if argv.first().map(String::as_str) == Some("bridge") {
        &argv[1..]
    } else {
        argv
    }
}

const DRIVER_USAGE: &str = "\
local-control-for-emaldo (lce) — local driver for the Emaldo Power Core

usage: lce driver [options]
       lce [options]

driver options:
  --config PATH          config file (default /root/emaldo-local/config.json)
  --read-only            observe only: journal WOULD-WRITE instead of writing
  --rollback             restore the last setpoint snapshot and exit
  --zero-setpoint        write 0 to the battery setpoint(s) and exit
  --reset-web-password   clear the web admin password (service stopped)
  --help, -h             show this help
  --version              print the version

maintenance probes (manufacturing/debug; keep the driver stopped):
  probe mcu|mcu-reset|can|rs485|prices|solar|switches|state|dump|ev [opts]
  ev start|stop|probe|ac-enable|set-current N
  cmd <name> [json]      run one command through the local dispatcher
  backlight [N|on|off]   read or set the front-panel backlight

The bridge role is a developer-only build option and is not part of release
binaries. Build it explicitly with: cargo build --features bridge
";

/// Rewrite tidy subcommands into the legacy flag form so both work:
///   `probe <what>` -> the matching `--<what>-probe` flag
///   `ev <cmd>`     -> `--ev-<cmd>` (start/stop/probe/ac-enable),
///                     `ev set-current N` -> `--ev-set-current N`
fn normalize_args(mut a: Vec<String>) -> Vec<String> {
    let head = a.remove(0);
    let mut out = vec![head];
    let mut rest = a.into_iter();
    while let Some(tok) = rest.next() {
        match tok.as_str() {
            "probe" => match rest.next().as_deref() {
                Some("mcu") => out.push("--mcu-probe".into()),
                Some("mcu-reset") => {
                    out.push("--mcu-reset".into());
                    if let Some(t) = rest.next() {
                        out.push(t);
                    }
                }
                Some("can") => out.push("--can-probe".into()),
                Some("rs485") => out.push("--rs485-probe".into()),
                Some("prices") => out.push("--prices-probe".into()),
                Some("solar") => out.push("--solar-probe".into()),
                Some("switches") => out.push("--switches-probe".into()),
                Some("dump") => out.push("--probe-dump".into()),
                Some("can-poke") => {
                    out.push("--can-poke".into());
                    if let Some(c) = rest.next() {
                        out.push(c);
                    }
                    if let Some(s) = rest.next() {
                        out.push(s);
                    }
                }
                Some("can-reset") => {
                    out.push("--can-reset".into());
                    if let Some(c) = rest.next() {
                        out.push(c);
                    }
                    if let Some(s) = rest.next() {
                        out.push(s);
                    }
                }
                Some("heat-film") => {
                    out.push("--heat-film-test".into());
                    if let Some(c) = rest.next() {
                        out.push(c);
                    }
                    if let Some(s) = rest.next() {
                        out.push(s);
                    }
                }
                Some("ev") => out.push("--ev-probe".into()),
                Some("state") => out.push("--state-dump".into()),
                other => out.push(format!("--unknown-probe={}", other.unwrap_or(""))),
            },
            "ev" => match rest.next().as_deref() {
                Some("start") => out.push("--ev-start".into()),
                Some("stop") => out.push("--ev-stop".into()),
                Some("probe") => out.push("--ev-probe".into()),
                Some("ac-enable") => out.push("--ev-ac-enable".into()),
                Some("set-current") => {
                    out.push("--ev-set-current".into());
                    if let Some(n) = rest.next() {
                        out.push(n);
                    }
                }
                other => out.push(format!("--unknown-ev={}", other.unwrap_or(""))),
            },
            _ => out.push(tok),
        }
    }
    out
}

fn parse_num(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(h, 16).ok()
    } else {
        s.parse().ok()
    }
}

/// Parse a `probe mcu-reset` target: a 0-based battery pack index (`0..=255`,
/// decimal or `0x..`) or `mcu` for the housekeeping MCU itself.
/// Returns `(module, index)` for `bmtp.ResetModuleReq`.
fn parse_mcu_reset_target(s: &str) -> Option<(u8, u8)> {
    if s.trim().eq_ignore_ascii_case("mcu") {
        return Some((mcu_proto::RESET_MODULE_MCU, 0));
    }
    parse_num(s)
        .and_then(|v| u8::try_from(v).ok())
        .map(|idx| (mcu_proto::RESET_MODULE_BATTERY, idx))
}

/// Whether a systemd unit is currently active (false when systemd is absent
/// or the unit is inactive/failed).
fn unit_active(unit: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Zero the HiSolar setpoint block (0x0FD8) on one port with an FC16
/// read-modify-write, verified by read-back. Retries because the FC16 echo can
/// be late while the bus settles; the write itself lands. Returns a status line.
fn zero_hisolar_setpoint(p: &mut serial::SerialPort, slave: u8, to: std::time::Duration) -> String {
    let base = 0x0FD8u16;
    // The setpoint block read can time out once when it follows another
    // request (live observation): retry.
    let mut blk: Option<Vec<u16>> = None;
    for _ in 0..3 {
        if let Ok(d) = modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, base, 6, to) {
            if d.len() >= 12 {
                blk = Some(
                    d.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|x| u16::from_be_bytes([x[0], x[1]]))
                        .collect(),
                );
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let mut b = match blk {
        Some(b) => b,
        None => return "setpoint block unreadable, skipping".into(),
    };
    if b[0] == 0 {
        return "already 0".into();
    }
    b[0] = 0;
    let mut last = String::from("never attempted");
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        last = match modbus::write_multiple_registers(p, slave, base, &b, to) {
            Err(e) => format!("write failed: {e}"),
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(400));
                match modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, base, 6, to) {
                    Ok(d) if d.len() >= 2 => {
                        let got = u16::from_be_bytes([d[0], d[1]]) as i16;
                        if got == 0 {
                            return "written, verified 0".into();
                        }
                        format!("written, read {got}")
                    }
                    Ok(_) => "written, short verify read".into(),
                    Err(e) => format!("written, verify read failed: {e}"),
                }
            }
        };
    }
    last
}

/// Zero the BST setpoint register (0xFE1D) on one port with an FC06 single
/// write, verified by read-back. A latched 0xFE1D survives a stopped driver
/// (live Store, 2026-12-14), so the ExecStopPost fail-safe must clear it too.
/// Raw 0 is the no-command value in both sign conventions. Returns a status.
fn zero_bst_setpoint(p: &mut serial::SerialPort, slave: u8, to: std::time::Duration) -> String {
    let reg = crate::regs::bst_control::MAX_POWER;
    // count=1 FC03 is refused client-side; 0xFE1D is inside the readable
    // 0xFE06 x24 block, so read the aligned pair (0xFE1C, 0xFE1D).
    let (rbase, rcount) = modbus::pair_window(reg);
    let read_echo = |p: &mut serial::SerialPort| -> Option<u16> {
        for _ in 0..3 {
            if let Ok(d) =
                modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, rbase, rcount, to)
            {
                if let Some(w) = modbus::block_word(&d, rbase, reg) {
                    return Some(w);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        None
    };
    let cur = match read_echo(p) {
        Some(v) => v,
        None => return "setpoint unreadable, skipping".into(),
    };
    if cur == 0 {
        return "already 0".into();
    }
    let mut last = String::from("never attempted");
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        last = match modbus::write_single_register(p, slave, reg, 0, to) {
            Err(e) => format!("write failed: {e}"),
            Ok(()) => {
                std::thread::sleep(std::time::Duration::from_millis(400));
                match read_echo(p) {
                    Some(0) => return "written, verified 0".into(),
                    Some(v) => format!("written, read {v}"),
                    None => "written, verify read failed".into(),
                }
            }
        };
    }
    last
}

/// `lce backlight` prints the current level/power; `lce backlight N` sets the
/// level (0-100); `off`/`on` switch the front light without changing the level.
fn backlight_cli(args: &[String]) -> i32 {
    match backlight::Backlight::open(backlight::DEFAULT_ROOT) {
        Ok(b) => match args.first().map(String::as_str) {
            None => {
                println!("level {}% max {} on {}", b.level(), b.max(), b.is_on());
                0
            }
            Some("off") => match b.set_power(false) {
                Ok(()) => {
                    println!("backlight off");
                    0
                }
                Err(e) => {
                    eprintln!("backlight: {e}");
                    1
                }
            },
            Some("on") => match b.set_power(true) {
                Ok(()) => {
                    println!("backlight on at {}%", b.level());
                    0
                }
                Err(e) => {
                    eprintln!("backlight: {e}");
                    1
                }
            },
            Some(s) => match s
                .parse::<u8>()
                .map_err(|e| e.to_string())
                .and_then(|v| b.set_level(v).map_err(|e| e.to_string()))
            {
                Ok(v) => {
                    println!("backlight set to {v}%");
                    0
                }
                Err(e) => {
                    eprintln!("backlight: {e} (use 0-100, off or on)");
                    1
                }
            },
        },
        Err(e) => {
            eprintln!("backlight: {e}");
            1
        }
    }
}

/// `lce cmd`: load the config, build the same command context the roles use,
/// and dispatch once. Returns the process exit code.
fn cmd_cli(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("usage: lce cmd <name> [json-args]");
        return 2;
    };
    let cfg_path =
        std::env::var("LCE_CONFIG").unwrap_or_else(|_| "/root/emaldo-local/config.json".into());
    let store = match config::Store::load(std::path::Path::new(&cfg_path)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("config {cfg_path}: {e}");
            return 1;
        }
    };
    let arg = match args.get(1) {
        Some(j) => match serde_json::from_str::<serde_json::Value>(j) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("args: {e}");
                return 2;
            }
        },
        // A bare scalar as well: `lce cmd set_mode charge`
        None => serde_json::Value::Null,
    };
    let telem = telemetry::Store::new();
    let bus = bus::Bus::new();
    let state_dir = store.get().paths.state_dir.clone();
    let ctrl = control::Controller::new(
        store.clone(),
        telem.clone(),
        bus,
        std::path::PathBuf::from(state_dir),
    );
    let ctx = commands::CmdCtx {
        cfg: store.clone(),
        telem: telem.clone(),
        ev: None,
        source: "cli",
        ctrl: ctrl.clone(),
        walk: None,
    };
    match commands::dispatch(cmd, &arg, &ctx) {
        Ok(m) => {
            println!("{m}");
            save_and_report(&store);
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// Subscribe to the external topics of `mqtt.overrides`. The handler only
/// records the payload; the policy tick applies it (`mqtt_override.rs`).
/// (Ported from Hannes Westman's fork.)
fn subscribe_overrides(
    mc: &mqtt::Client,
    rules: &[config::MqttOverride],
    store: &std::sync::Arc<config::Store>,
    telem: &std::sync::Arc<telemetry::Store>,
) {
    let mut topics: Vec<&str> = rules.iter().map(|r| r.topic.as_str()).collect();
    topics.sort_unstable();
    topics.dedup();
    for topic in topics {
        if !mqtt_override::topic_is_valid(topic) {
            telem.add_event(
                "warn",
                "mqtt-override",
                format!("topic {topic:?} skipped: wildcards are not allowed"),
            );
            continue;
        }
        let store = store.clone();
        mc.subscribe(
            topic,
            std::sync::Arc::new(move |m: mqtt::Message| {
                store.external().note(&m.topic, &m.payload)
            }),
        );
    }
}

/// Persist the store (the command handlers update it via `ctx.cfg`).
fn save_and_report(store: &std::sync::Arc<crate::config::Store>) {
    let cfg = store.get();
    if let Err(e) = store.save(&cfg) {
        eprintln!("save: {e}");
    } else {
        println!("saved");
    }
}

fn main() {
    // Dispatch before any TLS provider is installed: each role installs the
    // crypto provider it is built and tested with.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(not(feature = "bridge"))]
    if let Some(w) = argv.first().map(String::as_str) {
        if matches!(
            w,
            "bridge" | "run" | "mode" | "certs" | "hash-password" | "config" | "lte"
        ) {
            eprintln!(
                "lce: the bridge role is a developer-only build option and is not included in this binary (build with --features bridge)"
            );
            std::process::exit(2);
        }
    }
    if argv.first().map(String::as_str) == Some("version") {
        println!("local-control-for-emaldo {VERSION}");
        return;
    }
    if argv.first().map(String::as_str) == Some("panel-probe") {
        std::process::exit(panel::probe());
    }
    // `lce cmd <name> [json]` — run one command through the same dispatcher
    // the web UI and MQTT use (local, root-only, no HTTP auth), e.g.
    //   lce cmd set_mode '{"mode":"charge"}'
    if argv.first().map(String::as_str) == Some("cmd") {
        std::process::exit(cmd_cli(&argv[1..]));
    }
    // `lce backlight` and `lce panel-probe` are handled before the role
    // dispatch, so each role's TLS provider is still unused here.
    if argv.first().map(String::as_str) == Some("backlight") {
        std::process::exit(backlight_cli(&argv[1..]));
    }
    // `lce evtap <link> [log]` — put a pty behind a (possibly absent) serial
    // device name and log every byte written to it, with timestamps. Used to
    // observe what the vendor app sends to the EV-gun UART, and to answer it
    // with a canned frame (`EVTAP_REPLY=<hex>`). Runs until killed.
    if argv.first().map(String::as_str) == Some("evtap") {
        std::process::exit(evtap::run(&argv[1..]));
    }
    #[cfg(feature = "bridge")]
    let role = match role_of(&argv) {
        Role::Auto => detect_role(&argv),
        r => r,
    };
    #[cfg(not(feature = "bridge"))]
    let _role = match role_of(&argv) {
        Role::Auto => detect_role(&argv),
        r => r,
    };
    #[cfg(feature = "bridge")]
    if let Role::Bridge = role {
        let code = bridge::run::cli(bridge_args(&argv));
        std::process::exit(if code == std::process::ExitCode::SUCCESS {
            0
        } else {
            1
        });
    }

    tls::init();

    // One config file for both roles, the path the bridge already uses.
    let mut cfg_path = PathBuf::from("/root/emaldo-local/config.json");
    let mut rollback_mode = false;
    let mut read_only = false;
    let mut mcu_probe = false;
    let mut mcu_port: Option<String> = None;
    let mut mcu_timeout_ms: Option<u64> = None;
    let mut no_mcu_registers = false;
    let mut mcu_send: Option<(u16, Vec<u8>)> = None;
    let mut mcu_reset: Option<(u8, u8)> = None;
    let mut can_probe = false;
    let mut probe_dump = false;
    let mut can_poke = false;
    let mut poke_cab: Option<u8> = None;
    let mut poke_seat: Option<u8> = None;
    let mut can_reset = false;
    let mut reset_cab: Option<u8> = None;
    let mut reset_seat: Option<u8> = None;
    let mut heat_film_test = false;
    let mut hf_cab: Option<u8> = None;
    let mut hf_seat: Option<u8> = None;
    let mut hf_pulse_secs = 8u64;
    let mut mcu_raw_dump: Option<u64> = None;
    let mut can_iface: Option<String> = None;
    let mut can_seconds = 5u64;
    let mut can_poll = false;
    let mut rs485_probe = false;
    let mut rs485_ports: Option<String> = None;
    let mut rs485_bauds: Option<String> = None;
    let mut rs485_slaves: Option<String> = None;
    let mut rs485_sniff = 0u64;
    let mut rs485_reads: Vec<(u8, u16, u16)> = Vec::new();
    let mut dump_state = false;
    let mut prices_probe = false;
    let mut solar_probe = false;
    let mut plan_probe_soc: Option<f64> = None;
    let mut write_probe: Option<i32> = None;
    let mut zero_setpoint = false;
    let mut reset_web_password = false;
    let mut switches_probe = false;
    let mut ev_probe = false;
    let mut ev_set_current: Option<u8> = None;
    let mut ev_start = false;
    let mut ev_stop = false;
    let mut ev_ac_enable = false;
    let raw_args: Vec<String> = std::env::args().collect();
    // Consolidate the sprawl of `--*-probe` / `--ev-*` flags under two tidy
    // subcommands while keeping the old flags working as aliases:
    //   lce probe mcu|can|rs485|prices|solar|switches|ev [opts]
    //   lce ev start|stop|set-current A|ac-enable|probe
    let args = normalize_args(raw_args);
    // `lce driver …` is equivalent to the bare driver invocation.
    let mut i = if args.get(1).map(String::as_str) == Some("driver") {
        2
    } else {
        1
    };
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                if let Some(p) = args.get(i + 1) {
                    cfg_path = PathBuf::from(p);
                    i += 1;
                }
            }
            "--help" | "-h" => {
                eprintln!("{DRIVER_USAGE}");
                return;
            }
            "--rollback" => rollback_mode = true,
            // The driver writes by default; this makes a run observe only.
            "--read-only" => read_only = true,
            "--mcu-probe" => mcu_probe = true,
            "--mcu-send" => {
                // --mcu-send HEXCMD[:HEXDATA]  e.g. --mcu-send ff11
                if let Some(s) = args.get(i + 1) {
                    let (c, d) = s.split_once(':').unwrap_or((s.as_str(), ""));
                    let cmd = u16::from_str_radix(c.trim_start_matches("0x"), 16)
                        .map_err(|e| format!("bad --mcu-send command {c:?}: {e}"))
                        .unwrap();
                    let data = if d.is_empty() {
                        Vec::new()
                    } else {
                        (0..d.len())
                            .step_by(2)
                            .map(|j| u8::from_str_radix(&d[j..(j + 2).min(d.len())], 16).unwrap())
                            .collect()
                    };
                    mcu_send = Some((cmd, data));
                    i += 1;
                }
            }
            "--mcu-reset" => {
                let Some(target) = args.get(i + 1) else {
                    eprintln!("mcu-reset: missing target (battery index 0..=255 or 'mcu')");
                    std::process::exit(2);
                };
                match parse_mcu_reset_target(target) {
                    Some(sel) => mcu_reset = Some(sel),
                    None => {
                        eprintln!(
                            "mcu-reset: invalid target {target:?} (expected battery index 0..=255 or 'mcu')"
                        );
                        std::process::exit(2);
                    }
                }
                i += 1;
            }
            "--mcu-raw-dump" => {
                mcu_raw_dump = Some(args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(5));
                if args
                    .get(i + 1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some()
                {
                    i += 1;
                }
            }
            "--mcu-port" => {
                if let Some(p) = args.get(i + 1) {
                    mcu_port = Some(p.clone());
                    i += 1;
                }
            }
            "--mcu-timeout-ms" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    mcu_timeout_ms = Some(v);
                    i += 1;
                }
            }
            "--no-mcu-registers" => no_mcu_registers = true,
            "--can-probe" => can_probe = true,
            "--probe-dump" => probe_dump = true,
            "--can-poke" => {
                can_poke = true;
                if let Some(c) = args.get(i + 1).and_then(|v| parse_num(v)) {
                    poke_cab = Some(c as u8);
                    i += 1;
                    if let Some(s) = args.get(i + 1).and_then(|v| parse_num(v)) {
                        poke_seat = Some(s as u8);
                        i += 1;
                    }
                }
            }
            "--can-reset" => {
                can_reset = true;
                if let Some(c) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                    match parse_num(c).and_then(|n| u8::try_from(n).ok()) {
                        Some(n) => reset_cab = Some(n),
                        None => {
                            eprintln!("can-reset: invalid cabinet {c:?} (expected 1..=15)");
                            std::process::exit(2);
                        }
                    }
                    i += 1;
                    if let Some(s) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                        match parse_num(s).and_then(|n| u8::try_from(n).ok()) {
                            Some(n) => reset_seat = Some(n),
                            None => {
                                eprintln!("can-reset: invalid seat {s:?} (expected 1..=8)");
                                std::process::exit(2);
                            }
                        }
                        i += 1;
                    }
                }
            }
            "--can-poll" => can_poll = true,
            "--heat-film-test" => {
                heat_film_test = true;
                if let Some(c) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                    match parse_num(c).and_then(|n| u8::try_from(n).ok()) {
                        Some(n) => hf_cab = Some(n),
                        None => {
                            eprintln!("heat-film-test: invalid cabinet {c:?} (expected 1..=15)");
                            std::process::exit(2);
                        }
                    }
                    i += 1;
                    if let Some(s) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                        match parse_num(s).and_then(|n| u8::try_from(n).ok()) {
                            Some(n) => hf_seat = Some(n),
                            None => {
                                eprintln!("heat-film-test: invalid seat {s:?} (expected 1..=8)");
                                std::process::exit(2);
                            }
                        }
                        i += 1;
                        // Optional pulse length in seconds (third positional).
                        if let Some(p) = args.get(i + 1).filter(|v| !v.starts_with('-')) {
                            if let Some(n) = parse_num(p) {
                                hf_pulse_secs = n.max(1) as u64;
                                i += 1;
                            }
                        }
                    }
                }
            }
            "--rs485-probe" => rs485_probe = true,
            "--rs485-ports" => {
                if let Some(v) = args.get(i + 1) {
                    rs485_ports = Some(v.clone());
                    i += 1;
                }
            }
            "--rs485-bauds" => {
                if let Some(v) = args.get(i + 1) {
                    rs485_bauds = Some(v.clone());
                    i += 1;
                }
            }
            "--rs485-slaves" => {
                if let Some(v) = args.get(i + 1) {
                    rs485_slaves = Some(v.clone());
                    i += 1;
                }
            }
            "--rs485-sniff" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    rs485_sniff = v;
                    i += 1;
                }
            }
            "--rs485-read" => {
                if let Some(v) = args.get(i + 1) {
                    for part in v.split(',') {
                        let toks: Vec<&str> = part.trim().split(':').collect();
                        let (fc, a, c) = match toks.len() {
                            2 => (3u8, toks[0], toks[1]),
                            3 => (parse_num(toks[0]).unwrap_or(3) as u8, toks[1], toks[2]),
                            _ => continue,
                        };
                        if let (Some(a), Some(c)) = (parse_num(a), parse_num(c)) {
                            rs485_reads.push((fc, a as u16, c as u16));
                        }
                    }
                    i += 1;
                }
            }
            "--state-dump" => dump_state = true,
            "--prices-probe" => prices_probe = true,
            "--solar-probe" => solar_probe = true,
            "--switches-probe" => switches_probe = true,
            "--write-probe" => {
                write_probe = Some(args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(300));
                if args
                    .get(i + 1)
                    .and_then(|v| v.parse::<i32>().ok())
                    .is_some()
                {
                    i += 1;
                }
            }
            "--zero-setpoint" => zero_setpoint = true,
            "--reset-web-password" => reset_web_password = true,
            "--plan-probe" => {
                plan_probe_soc = Some(args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(50.0));
                if args
                    .get(i + 1)
                    .and_then(|v| v.parse::<f64>().ok())
                    .is_some()
                {
                    i += 1;
                }
            }
            "--can-iface" => {
                if let Some(p) = args.get(i + 1) {
                    can_iface = Some(p.clone());
                    i += 1;
                }
            }
            "--can-seconds" => {
                if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                    can_seconds = v;
                    i += 1;
                }
            }
            "--ev-probe" => ev_probe = true,
            "--ev-set-current" => {
                ev_set_current = Some(args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0));
                if args.get(i + 1).and_then(|v| v.parse::<u8>().ok()).is_some() {
                    i += 1;
                }
            }
            "--ev-start" => ev_start = true,
            "--ev-stop" => ev_stop = true,
            "--ev-ac-enable" => ev_ac_enable = true,
            "--version" => {
                println!("local-control-for-emaldo {VERSION}");
                return;
            }
            other => {
                eprintln!(
                    "unknown argument {other:?}\nusage: lce driver [--config PATH] [--read-only] [--rollback] [--help]\n       lce ev start|stop|probe|ac-enable|set-current N\n       lce probe mcu|mcu-reset|can|rs485|prices|solar|switches|state|dump|can-poke|ev [opts]\n       (legacy flags still accepted: --ev-start, --mcu-probe, ...)\n       lce [--config PATH] --mcu-probe [--mcu-port PATH] [--mcu-timeout-ms N]\n       lce probe mcu-reset INDEX|mcu [--mcu-port PATH] [--mcu-timeout-ms N]   (Bmtp 0x000b ResetModule: soft-reset a stuck battery pack by 0-based index (0..=255 -> 01 <idx>, e.g. CAN seat 2 -> index 1) or the housekeeping MCU (00 00); vendor app and lce-driver must be stopped)
       lce probe can-reset CAB SEAT [--can-iface IF]   (non-Bmtp seat power-cycle via CAN type-2 set-battery-status: off 5s / on 7s + re-poll; requires writes_enabled, vendor app + cabinet bridge + lce-driver stopped)\n       lce [--config PATH] --mcu-raw-dump SECS [--mcu-port PATH]\n       lce --can-probe [--can-iface IF] [--can-seconds N]\n       lce [--config PATH] --can-poll [--can-iface IF] [--can-seconds N]\n       lce [--config PATH] --state-dump [--can-iface IF] [--can-seconds N]\n       lce [--config PATH] --prices-probe\n       lce [--config PATH] --solar-probe\n       lce [--config PATH] --plan-probe SOC\n       lce [--config PATH] --switches-probe\n       lce --write-probe WATTS   (WRITE_PORT/WRITE_SLAVE/WRITE_REG/WRITE_HOLD env; app must be stopped)\n       lce --rs485-probe [--rs485-ports P1,P2] [--rs485-bauds B1,B2] [--rs485-slaves HEX,...] [--rs485-sniff SECS]\n       lce --rs485-read \"[fc:]addr:count[,...]\" [--rs485-ports P1,P2] [--rs485-slaves N]   (reads only, 9600)\n       lce probe dump [--rs485-ports P1,P2] [--rs485-slaves N] [--rs485-read \"...\"] [--can-iface IF] [--can-seconds N]   (family-aware register+CAN snapshot for register mapping; app must be stopped)\n       lce probe can-poke CAB SEAT [--can-iface IF] [--can-seconds N]   (read-only: discovery + 7C 01 to one seat, reports if it answers; app must be stopped)\n       lce --zero-setpoint   (fail-safe: write 0 to the battery setpoint and exit; family-aware HiSolar 0x0FD8 / BST 0xFE1D)\n       lce --ev-probe | --ev-set-current A | --ev-start | --ev-stop   (needs hardware.ev_enabled; app must be stopped)\n       lce [--config PATH] --reset-web-password   (clear the web admin password; service must be stopped)"
                );
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let store = match config::Store::load(&cfg_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("config: {e}");
            std::process::exit(1);
        }
    };
    // The one driver timezone setting drives prices, schedule/EV windows,
    // the panel clock and log timestamps.
    display::apply_timezone(&store.get().hardware.display_timezone);

    if reset_web_password {
        // Forgotten admin password: clear the stored hash so the web UI
        // offers first-run setup again. Run with the service STOPPED —
        // a running driver holds the config in memory and a later save
        // would undo the reset.
        let mut c = store.get();
        if c.admin.password_hash.is_empty() {
            println!("reset-web-password: no password is set (setup already pending)");
            return;
        }
        c.admin.password_hash.clear();
        c.admin.password_salt.clear();
        match store.save(&c) {
            Ok(()) => println!(
                "reset-web-password: cleared. Start the service and open the web UI to set a new password (first-run setup)."
            ),
            Err(e) => {
                eprintln!("reset-web-password: save failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    // Runtime-only overrides (not persisted).
    if mcu_port.is_some() || can_iface.is_some() {
        let mut c = store.get();
        if let Some(p) = &mcu_port {
            c.hardware.mcu_port = p.clone();
        }
        if let Some(iface) = &can_iface {
            c.hardware.can_iface = iface.clone();
        }
        store.set_runtime(c);
    }

    // Fail-safe one-shot: drive the battery setpoint (0x0FD8) back to 0,
    // i.e. "no command — inverter behaves normally". The unit file uses
    // this in ExecStopPost/ExecStartPre so a stopped or crashed driver
    // never leaves a +/- charge or discharge command latched in the
    // inverter. Skipped while the vendor app owns the hardware.
    if zero_setpoint {
        if vendor_app_running() {
            println!("zero-setpoint: vendor app running, hardware is not ours, skipping");
            return;
        }
        let c = store.get();
        // Family-aware, like the controller: HiSolar zeroes the 0x0FD8 block
        // (FC16), BST zeroes the single 0xFE1D setpoint (FC06). With family
        // "auto" (no poller ran in ExecStopPost) try both; the dialect that is
        // not there just reads as unreadable and is skipped, so no stray write.
        let plans: Vec<&str> = match c.hardware.inverter_family.as_str() {
            "bst" => vec!["bst"],
            "hisolar" => vec!["hisolar"],
            _ => vec!["bst", "hisolar"],
        };
        let to = std::time::Duration::from_millis(c.control.inverter_timeout_ms.clamp(200, 10_000));
        // The configured ports are the primary target, but the CH9344
        // renumbers across replugs (USB0-3 <-> USB4-7) and the port we just
        // released may now carry a different number. Also try the
        // numerically-last present nodes (the profile's relative layout puts
        // the inverters last), skipping ones already listed, so the fail-safe
        // still lands after a renumbering.
        let mut ports: Vec<String> = c.hardware.inverter_ports.clone();
        let present = crate::config::ch9344_ports();
        let n_inv = c.hardware.inverter_ports.len().max(1);
        let tail = present.len().saturating_sub(n_inv);
        for p in present.split_at(tail).1 {
            if !ports.contains(p) {
                ports.push(p.clone());
            }
        }
        let slave_for = |fam: &str| -> u8 {
            if fam == "bst" && c.hardware.inverter_slave_id == crate::regs::DEFAULT_INVERTER_SLAVE {
                0xFF
            } else {
                c.hardware.inverter_slave_id
            }
        };
        for port in &ports {
            match serial::SerialPort::open(port, 9600) {
                Ok(mut p) => {
                    // The port was just released by the driver; give the
                    // adapter a moment before the first request.
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    for fam in &plans {
                        let status = if *fam == "bst" {
                            zero_bst_setpoint(&mut p, slave_for(fam), to)
                        } else {
                            zero_hisolar_setpoint(&mut p, slave_for(fam), to)
                        };
                        println!("zero-setpoint {port} [{fam}]: {status}");
                        if plans.len() > 1 {
                            std::thread::sleep(std::time::Duration::from_millis(300));
                        }
                    }
                }
                Err(e) => {
                    println!("zero-setpoint {port}: open failed: {e} (busy or another owner)")
                }
            }
        }
        return;
    }

    // One-shot raw RX dump (controlled live window): no user frames sent.
    if let Some(secs) = mcu_raw_dump {
        let cfg = store.get();
        match mcu_proto::raw_dump(
            &cfg.hardware.mcu_port,
            cfg.hardware.mcu_baud,
            std::time::Duration::from_secs(secs.max(1)),
        ) {
            Ok(n) => {
                eprintln!("mcu raw dump: {n} bytes from {}", cfg.hardware.mcu_port);
                return;
            }
            Err(e) => {
                eprintln!("mcu raw dump: {e}");
                std::process::exit(1);
            }
        }
    }

    if switches_probe {
        let c = store.get();
        match mcu::assert_inverters_on(&c.hardware.mcu_sysfs) {
            Ok(n) => {
                println!("inverter switches on: {n}/3 ({})", c.hardware.mcu_sysfs);
                return;
            }
            Err(e) => {
                eprintln!("switches probe: {e}");
                std::process::exit(1);
            }
        }
    }

    if let Some(watts) = write_probe {
        // CONTROLLED first-write test on one inverter port (free only when the
        // vendor app is stopped). Writes SetBatteryMaximumPower (0x0FDD),
        // reads back, holds a few seconds, then restores 0. Prints a JSON
        // timeline so the effect can be cross-checked against CAN current.
        let c = store.get();
        let port = std::env::var("WRITE_PORT").unwrap_or_else(|_| "/dev/ttyCH9344USB3".into());
        let slave: u8 = std::env::var("WRITE_SLAVE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let hold = std::env::var("WRITE_HOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8u64);
        let reg: u16 = std::env::var("WRITE_REG")
            .ok()
            .and_then(|v| {
                let v = v.trim().to_string();
                match v.strip_prefix("0x") {
                    Some(h) => u16::from_str_radix(h, 16).ok(),
                    None => v.parse().ok(),
                }
            })
            .unwrap_or(0x0FDD);
        // WRITE_BLOCK="0x0fd8:1500,0x0fdd:3000" applies several registers in
        // ONE FC16 span — the vendor BatchSetPowers pattern. Needed for the
        // setpoint: 0x0FDD (SetBatteryMaximumPower) is a true cap, and 0
        // there blocks charging, so a bare 0x0FD8 setpoint does nothing.
        let write_block: Vec<(u16, i32)> = std::env::var("WRITE_BLOCK")
            .map(|s| {
                s.split(',')
                    .filter_map(|p| {
                        let (a, v) = p.split_once(':')?;
                        let a = u16::from_str_radix(a.trim().trim_start_matches("0x"), 16).ok()?;
                        Some((a, v.trim().parse().ok()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let _ = &c;
        let mut p = match serial::SerialPort::open(&port, 9600) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("write probe: open {port}: {e}");
                std::process::exit(1);
            }
        };
        // Response budget per request, measured from after the request has
        // left the UART (the slave cannot answer earlier). 1500 ms covers a
        // slow inverter; the old 800 ms bounded TX+RX together.
        let to = std::time::Duration::from_millis(
            std::env::var("WRITE_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1500u64),
        );
        // One-register FC03 is refused (a 7-byte request is framed as 8 by
        // the inverter); the probe reads its block and takes the register.
        // One-register FC03 is refused (a 7-byte request is framed as 8 by
        // the inverter), so the probe reads an 8-register-aligned block and
        // picks the register out of it. Register addresses step by 1, byte
        // offsets by 2.
        let rb = |p: &mut serial::SerialPort| -> String {
            let base = reg & !0x0007u16; // 8-register aligned
            let count = (reg - base) + 1; // include `reg`
            match modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, base, count, to) {
                Ok(d) => {
                    let idx = (reg - base) as usize; // register index in block
                    let o = idx * 2;
                    if d.len() >= o + 2 {
                        format!("{}", u16::from_be_bytes([d[o], d[o + 1]]) as i16)
                    } else {
                        format!("short:{d:02x?}")
                    }
                }
                Err(e) => format!("err:{e}"),
            }
        };
        // The inverter intermittently answers a 16-register read with a
        // timeout when it follows another request; retry with a gap.
        let rb16 = |p: &mut serial::SerialPort| -> Option<Vec<u16>> {
            for attempt in 0..3u32 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                if let Ok(d) =
                    modbus::read_registers(p, modbus::FC_READ_HOLDING, slave, 0x0FD8, 16, to)
                {
                    if d.len() >= 32 {
                        return Some(
                            d.as_chunks::<2>()
                                .0
                                .iter()
                                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                                .collect(),
                        );
                    }
                }
            }
            None
        };
        let before = rb(&mut p);
        println!("{{\"step\":\"read_before\",\"reg\":{reg},\"value\":\"{before}\"}}");
        let use_fc16 = std::env::var("WRITE_FC")
            .map(|v| v == "16")
            .unwrap_or(false);
        let enc = watts as i16 as u16;
        // Written in block mode: the full pre-test span, restored verbatim
        // at the end of the hold.
        let mut pre_blk: Vec<u16> = Vec::new();
        let wres = if use_fc16 {
            // Vendor BatchSetPowers block 0x0FD8..0x0FDD; the probe widens the
            // span to 0x0FD8..0x0FE7 to reach the other writable candidates.
            // Read the current span first, change the selected register,
            // write the whole span back.
            let base = 0x0FD8u16;
            let mut blk = match rb16(&mut p) {
                Some(b) => b,
                None => {
                    eprintln!(
                        "write probe: WRITE_FC=16 needs the {base:#06x}..{:06x} block readable",
                        base + 15
                    );
                    std::process::exit(1);
                }
            };
            if reg < base || reg > base + 15 {
                eprintln!(
                    "write probe: WRITE_REG in {base:#06x}..{:06x} required with WRITE_FC=16",
                    base + 15
                );
                std::process::exit(1);
            }
            if !write_block.is_empty() {
                pre_blk = blk.clone();
            }
            blk[(reg - base) as usize] = enc;
            for (a, v) in &write_block {
                if *a < base || *a > base + 15 {
                    eprintln!(
                        "write probe: WRITE_BLOCK reg {a:#06x} outside {base:#06x}..{:06x}",
                        base + 15
                    );
                    std::process::exit(1);
                }
                blk[(*a - base) as usize] = *v as i16 as u16;
            }
            match modbus::write_multiple_registers(&mut p, slave, base, &blk, to) {
                Ok(()) => {
                    println!(
                        "{{\"step\":\"write16\",\"block\":{:?},\"set_reg\":\"{reg:#06x}\"}}",
                        blk
                    );
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else {
            modbus::write_single_register(&mut p, slave, reg, enc, to)
        };
        match wres {
            Ok(()) => println!("{{\"step\":\"write\",\"value\":{watts}}}"),
            Err(e) => {
                eprintln!("write probe: write failed: {e}");
                let _ = &port;
                std::process::exit(1);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        println!("{{\"step\":\"read_after\",\"value\":\"{}\"}}", rb(&mut p));
        std::thread::sleep(std::time::Duration::from_secs(hold));
        println!("{{\"step\":\"read_held\",\"value\":\"{}\"}}", rb(&mut p));
        // Restore via FC16 (FC06 on 0x0FD8..0x0FDD is rejected), then read.
        // Leave the register's PRE-TEST value, not 0: 0x0FDD is
        // SetBatteryMaximumPower, and a 0 there can command the battery
        // idle when its default was non-zero. WRITE_RESTORE overrides.
        // If the pre-read failed, fall back to 0 as before.
        let base = 0x0FD8u16;
        if !pre_blk.is_empty() {
            // Block mode (WRITE_BLOCK): put the whole pre-test span back so
            // every touched register lands on its original value.
            let _ = modbus::write_multiple_registers(&mut p, slave, base, &pre_blk, to);
            std::thread::sleep(std::time::Duration::from_millis(250));
            println!(
                "{{\"step\":\"restore_block\",\"span\":{base:#06x},\"regs\":{:?}}}",
                pre_blk
            );
            return;
        }
        let restore_w: i32 = std::env::var("WRITE_RESTORE")
            .ok()
            .and_then(|v| v.parse().ok())
            .or_else(|| before.parse::<i16>().ok().map(|v| v as i32))
            .unwrap_or(0);
        let mut blk = rb16(&mut p)
            .unwrap_or_else(|| vec![0, 3600, 560, 3600, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        if (base..=base + 15).contains(&reg) {
            blk[(reg - base) as usize] = restore_w as i16 as u16;
            let _ = modbus::write_multiple_registers(&mut p, slave, base, &blk, to);
        } else {
            let _ = modbus::write_single_register(&mut p, slave, reg, restore_w as i16 as u16, to);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        println!(
            "{{\"step\":\"restore\",\"to\":{restore_w},\"read\":\"{}\"}}",
            rb(&mut p)
        );
        return;
    }

    if let Some(soc) = plan_probe_soc {
        let c = store.get();
        let dir = cfg_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let pr = prices::refresh_live(
            &dir,
            &c.prices.area,
            &c.prices.currency,
            c.prices.tz_offset_now(),
        );
        let so = if c.solar.enabled {
            solar::refresh(&dir, &c.solar).ok()
        } else {
            None
        };
        let (price_slots, pv_slots) = match pr {
            Ok(p) => {
                let now = timectl::now_unix();
                let ps: Vec<(i64, f64)> = p
                    .slots
                    .iter()
                    .filter(|s| s.start + 900 > now)
                    .map(|s| (s.start, s.eur_kwh()))
                    .collect();
                let vs: Vec<(i64, f64)> = so
                    .as_ref()
                    .map(|f| {
                        f.hours
                            .iter()
                            .copied()
                            .zip(f.power_w.iter().copied())
                            .collect()
                    })
                    .unwrap_or_default();
                (ps, vs)
            }
            Err(e) => {
                eprintln!("plan probe: prices: {e}");
                std::process::exit(1);
            }
        };
        let o = &c.policy.optimizer;
        let inputs = optimizer::Inputs {
            prices: &price_slots,
            pv: &pv_slots,
            load: &[],
            load_w: 800.0,
            soc,
            capacity_wh: if o.capacity_wh > 0.0 {
                o.capacity_wh
            } else {
                15000.0
            },
            reserve_percent: c.policy.reserve_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent: o.max_soc_percent,
            charge_limit_w: f64::from(c.policy.charge_limit()),
            discharge_limit_w: f64::from(c.policy.discharge_limit()),
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            self_consumption_w: o.self_consumption_w,
            forced_idle: &[],
            forced: &[],
            balancing: &[],
            estimated_from: None,
            sleep_min_slots: if c.policy.sleep.enabled {
                c.policy.sleep.min_slots
            } else {
                0
            },
            sell_from_battery: o.sell_from_battery,
            now: timectl::now_unix(),
            slot_secs: 900,
        };
        let plan = optimizer::plan(&inputs);
        println!("{}", serde_json::to_string_pretty(&plan).unwrap());
        eprintln!("{}", plan.reason);
        return;
    }

    if solar_probe {
        let c = store.get();
        let dir = cfg_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        match solar::refresh(&dir, &c.solar) {
            Ok(f) => {
                let now = timectl::now_unix();
                let next: Vec<String> = f
                    .hours
                    .iter()
                    .zip(&f.power_w)
                    .filter(|(t, _)| **t + 3600 > now)
                    .take(12)
                    .map(|(t, w)| format!("{}={:.0}W", timectl::local_hhmm(*t, 3600), w))
                    .collect();
                println!(
                    "kwp={:.2} peak={:.0}W today={:.1}kWh next: {}",
                    f.kwp,
                    f.peak_w,
                    f.day_kwh,
                    next.join(" ")
                );
                return;
            }
            Err(e) => {
                eprintln!("solar probe: {e}");
                std::process::exit(1);
            }
        }
    }

    if prices_probe {
        let c = store.get();
        let dir = cfg_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        match prices::refresh_live(
            &dir,
            &c.prices.area,
            &c.prices.currency,
            c.prices.tz_offset_now(),
        ) {
            Ok(p) => {
                println!("{}", serde_json::to_string_pretty(&p).unwrap());
                return;
            }
            Err(e) => {
                eprintln!("prices probe: {e}");
                std::process::exit(1);
            }
        }
    }

    if !rs485_reads.is_empty() {
        let ports: Vec<String> = rs485_ports
            .as_deref()
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| {
                vec![
                    "/dev/ttyCH9344USB0".into(),
                    "/dev/ttyCH9344USB2".into(),
                    "/dev/ttyCH9344USB3".into(),
                ]
            });
        let slaves: Vec<u8> = rs485_slaves
            .as_deref()
            .map(|s| {
                s.split(',')
                    .filter_map(|x| {
                        u8::from_str_radix(x.trim().trim_start_matches("0x"), 16)
                            .ok()
                            .or_else(|| x.trim().parse().ok())
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![1]);
        let mut obs: Vec<rs485::Observation> = Vec::new();
        for port in &ports {
            if !port.starts_with(rs485::ALLOWED_PREFIX) {
                eprintln!("rs485 read: refused {port} (not an allowed RS485 port)");
                continue;
            }
            obs.extend(rs485::probe_custom(
                port,
                9600,
                &slaves,
                &rs485_reads,
                std::time::Duration::from_millis(1500),
            ));
        }
        println!("{}", serde_json::to_string_pretty(&obs).unwrap());
        return;
    }

    if rs485_probe {
        let ports: Vec<String> = rs485_ports
            .as_deref()
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| (0..5).map(|i| format!("/dev/ttyCH9344USB{i}")).collect());
        let bauds: Vec<u32> = rs485_bauds
            .as_deref()
            .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
            .unwrap_or_else(|| vec![9600, 19200, 115200]);
        let slaves: Vec<u8> = rs485_slaves
            .as_deref()
            .map(|s| {
                s.split(',')
                    .filter_map(|x| {
                        u8::from_str_radix(x.trim().trim_start_matches("0x"), 16)
                            .ok()
                            .or_else(|| x.trim().parse().ok())
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![1, 2, 3, 0x10, 0xF8, 0xFE, 0xFF]);
        let report = rs485::run(&ports, &bauds, &slaves, rs485_sniff, 300);
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return;
    }

    if let Some((module, index)) = mcu_reset {
        // Gated one-shot vendor ResetModule (0x000b): soft-reset a stuck
        // battery pack ([0x01, index]) or the housekeeping MCU ([0x00, 0x00]).
        // The MCU client is single-outstanding-request, so the UART must have
        // exactly one owner — refuse while the vendor app or lce-driver is
        // running and polling it.
        let cfg = store.get();
        if read_only || !cfg.control.writes_enabled {
            eprintln!("mcu-reset: WOULD-WRITE (read-only / writes disabled), nothing sent");
            std::process::exit(2);
        }
        let port = mcu_port.as_deref().unwrap_or(&cfg.hardware.mcu_port);
        if vendor_app_running() {
            eprintln!(
                "mcu-reset: vendor app is running and owns {port}; stop monitor.service and monitor-dog.service first"
            );
            std::process::exit(1);
        }
        if unit_active("lce-driver.service") {
            eprintln!(
                "mcu-reset: lce-driver.service is active and polling {port}; stop it first (systemctl stop lce-driver.service)"
            );
            std::process::exit(1);
        }
        let timeout = std::time::Duration::from_millis(
            mcu_timeout_ms
                .unwrap_or(cfg.hardware.mcu_timeout_ms)
                .max(100),
        );
        let payload = mcu_proto::reset_module_payload(module, index);
        let label = if module == mcu_proto::RESET_MODULE_BATTERY {
            format!("battery pack {index}")
        } else {
            "housekeeping MCU".to_string()
        };
        match mcu_proto::Client::open(port, cfg.hardware.mcu_baud, timeout) {
            Ok(mut c) => {
                eprintln!(
                    "mcu-reset: sending ResetModule (0x000b) data={} to {label} via {port}",
                    mcu_proto::hex(&payload)
                );
                match c.reset_module(module, index) {
                    Ok(()) => {
                        println!(
                            "mcu-reset: {label} acknowledged ResetModule (0x000b, data={})",
                            mcu_proto::hex(&payload)
                        );
                        return;
                    }
                    Err(e) => {
                        eprintln!("mcu-reset: {label} failed: {e}");
                        std::process::exit(1);
                    }
                }
            }
            Err(e) => {
                eprintln!("mcu-reset: open {port}: {e}");
                std::process::exit(1);
            }
        }
    }

    // One-shot read-only probes (controlled live window / emulator bench).
    if let Some((cmd, data)) = mcu_send.as_ref() {
        let cfg = store.get();
        let timeout = std::time::Duration::from_millis(
            mcu_timeout_ms
                .unwrap_or(cfg.hardware.mcu_timeout_ms)
                .max(100),
        );
        let port = mcu_port.as_deref().unwrap_or(&cfg.hardware.mcu_port);
        match mcu_proto::Client::open(port, cfg.hardware.mcu_baud, timeout) {
            Ok(mut c) => {
                println!(
                    "mcu send: {cmd:#06x} data={} via {port}",
                    mcu_proto::hex(data)
                );
                match c.request(*cmd, data) {
                    Ok(reply) => println!("  reply ({}B): {}", reply.len(), mcu_proto::hex(&reply)),
                    Err(e) => {
                        eprintln!("  {e}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            Err(e) => {
                eprintln!("mcu send: open {port}: {e}");
                std::process::exit(1);
            }
        }
    }

    if mcu_probe {
        let cfg = store.get();
        let timeout = std::time::Duration::from_millis(
            mcu_timeout_ms
                .unwrap_or(cfg.hardware.mcu_timeout_ms)
                .max(100),
        );
        match mcu_proto::probe(
            &cfg.hardware.mcu_port,
            cfg.hardware.mcu_baud,
            timeout,
            !no_mcu_registers,
        ) {
            Ok(snap) => {
                let errors = snap.errors.clone();
                let out = serde_json::json!({ "snapshot": snap, "errors": errors });
                println!("{}", serde_json::to_string_pretty(&out).unwrap());
                if out["snapshot"]["responses"].as_u64().unwrap_or(0) == 0 {
                    eprintln!("mcu probe: no responses from {}", cfg.hardware.mcu_port);
                    std::process::exit(1);
                }
                return;
            }
            Err(e) => {
                eprintln!("mcu probe: {e}");
                std::process::exit(1);
            }
        }
    }

    if ev_ac_enable {
        // Enable the inverter AC output (Modbus FC16 0x0FD3 = 1,
        // ToggleAlternatingCurrent) on every inverter, which powers the EV-gun
        // board (Joel's fork: enable_ac_output_all). Read-only/respected writes.
        let cfg = store.get();
        if read_only || !cfg.control.writes_enabled {
            eprintln!("ev-ac-enable: WOULD-WRITE (read-only), nothing sent");
            return;
        }
        let timeout = std::time::Duration::from_millis(cfg.control.inverter_timeout_ms.max(400));
        let mut ok = 0;
        for port in &cfg.hardware.inverter_ports {
            match serial::SerialPort::open(port, cfg.hardware.serial_baud) {
                Ok(mut p) => match modbus::write_multiple_registers(
                    &mut p,
                    cfg.hardware.inverter_slave_id,
                    crate::regs::hs_control::AC_ON_OFF,
                    &[1u16],
                    timeout,
                ) {
                    Ok(()) => {
                        ok += 1;
                        println!("0x0FD3=1 ok on {port}");
                    }
                    Err(e) => eprintln!("0x0FD3=1 failed on {port}: {e:?}"),
                },
                Err(e) => eprintln!("open {port}: {e}"),
            }
        }
        println!(
            "ev-ac-enable: {ok}/{} inverters",
            cfg.hardware.inverter_ports.len()
        );
        return;
    }

    if ev_probe || ev_set_current.is_some() || ev_start || ev_stop {
        let state_dir = std::path::PathBuf::from(store.get().paths.state_dir.clone());
        let cfg = store.get();
        if !cfg.hardware.ev_enabled {
            eprintln!("ev: disabled; set hardware.ev_enabled (docs/EV_PROTOCOL.md)");
            std::process::exit(2);
        }
        if vendor_app_running() && std::env::var_os("LCE_EV_FORCE").is_none() {
            eprintln!("ev: vendor app running, hardware is not ours, skipping");
            return;
        }
        let writes = ev_set_current.is_some() || ev_start || ev_stop;
        if writes && (read_only || !cfg.control.writes_enabled) {
            eprintln!("ev: WOULD-WRITE (read-only), nothing sent");
            return;
        }
        let timeout = std::time::Duration::from_millis(cfg.hardware.ev_timeout_ms.max(100));
        let _lock = match ev::PortLock::acquire(&state_dir, std::time::Duration::from_secs(10)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("ev: {e}");
                std::process::exit(1);
            }
        };
        if !writes {
            let r = ev::read_once(&cfg.hardware.ev_port, cfg.hardware.ev_baud, timeout);
            let ok = r.error.is_none();
            let out = serde_json::json!({
                "port": cfg.hardware.ev_port,
                "baud": cfg.hardware.ev_baud,
                "reading": r,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            if !ok {
                std::process::exit(1);
            }
            return;
        }
        let (name, amps, action) = if let Some(a) = ev_set_current {
            ("ev_gun_max_current", a as i32, "set-current")
        } else if ev_start {
            ("ev_gun_start", ev::MAX_CURRENT_A as i32, "start")
        } else {
            ("ev_gun_stop", 0, "stop")
        };
        let sent = ev::EvGun::open(&cfg.hardware.ev_port, cfg.hardware.ev_baud, timeout)
            .map_err(|e| e.to_string())
            .and_then(|mut gun| {
                let r = match action {
                    "set-current" => gun.set_max_current(amps as u8),
                    "start" => gun
                        .set_max_current(amps as u8)
                        .and_then(|_| gun.start_charging()),
                    _ => gun.stop_charging(),
                };
                r.map(|resp| resp.data).map_err(|e| e.to_string())
            });
        control::append_write_record(
            &state_dir,
            &control::WriteRecord {
                ts: crate::telemetry::now_unix(),
                source: "cli".to_string(),
                register: "ev:gun".to_string(),
                name: name.to_string(),
                value: amps,
                result: match &sent {
                    Ok(_) => "written".to_string(),
                    Err(e) => format!("error: {e}"),
                },
                reason: "cli request".to_string(),
            },
        );
        match sent {
            Ok(data) => {
                let hex: Vec<String> = data.iter().map(|b| format!("{b:02x}")).collect();
                println!("ev: ok, reply data [{}]", hex.join(" "));
            }
            Err(e) => {
                eprintln!("ev: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if can_poll {
        let c = store.get();
        match can_poll::probe(&c.hardware.can_iface, can_seconds.max(2)) {
            Ok(bats) => {
                let out = serde_json::json!({
                    "iface": c.hardware.can_iface,
                    "batteries": bats,
                });
                println!("{}", serde_json::to_string_pretty(&out).unwrap());
                return;
            }
            Err(e) => {
                eprintln!("can poll: {e}");
                std::process::exit(1);
            }
        }
    }

    if probe_dump {
        // Model-agnostic register + CAN snapshot for reproducible community
        // contributions (docs/REGISTERS.md). Auto-probes each port's family and
        // slave, reads that family's standard catalog, reads the grid meter, and
        // captures CAN in parallel so pack current is logged alongside the
        // registers (measured-vs-commanded, and which BMS modules enumerate).
        // Read-only; like --rs485-read, the driver/app must be stopped.
        let c = store.get();
        let baud = c.hardware.serial_baud;
        let ports: Vec<String> = rs485_ports
            .as_deref()
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| c.hardware.inverter_ports.clone());
        let to = std::time::Duration::from_millis(1500);
        // CAN runs concurrently so the bus activity spans the register reads.
        let iface = c.hardware.can_iface.clone();
        let can_secs = can_seconds.max(1);
        let can_join = std::thread::spawn(move || {
            can::probe(&iface, std::time::Duration::from_secs(can_secs))
        });

        // One discovery read set, from the same probe table the poller uses.
        let table = crate::regs::probe_table(c.hardware.inverter_slave_id);
        let mut disc_reads: Vec<(u8, u16, u16)> = Vec::new();
        let mut slaves: Vec<u8> = Vec::new();
        for &(sl, fc, a, cc) in &table {
            let r = (fc, a, cc);
            if !disc_reads.contains(&r) {
                disc_reads.push(r);
            }
            if !slaves.contains(&sl) {
                slaves.push(sl);
            }
        }
        let mut port_docs: Vec<serde_json::Value> = Vec::new();
        for port in &ports {
            if !port.starts_with(rs485::ALLOWED_PREFIX) {
                port_docs.push(serde_json::json!({"port": port, "error": "refused: not an allowed RS485 port"}));
                continue;
            }
            let disc = rs485::probe_custom(port, baud, &slaves, &disc_reads, to);
            let probed: Vec<(u8, u16, bool)> = disc
                .iter()
                .map(|o| (o.slave, o.addr, o.error.is_none()))
                .collect();
            let (family, slave) = match crate::regs::pick_family(&probed) {
                Some(fs) => fs,
                None => {
                    port_docs.push(serde_json::json!({"port": port, "error": "silent: neither hisolar (0x0FD8) nor bst (0xFE06) answered"}));
                    continue;
                }
            };
            let mut reads = crate::regs::inverter_catalog(family);
            reads.extend(rs485_reads.iter().copied());
            let blocks = rs485::probe_custom(port, baud, &[slave], &reads, to);
            port_docs.push(serde_json::json!({"port": port, "family": family, "slave": slave, "blocks": blocks}));
        }
        let meter_doc = if std::path::Path::new(&c.hardware.meter_port).exists() {
            let blocks = rs485::probe_custom(
                &c.hardware.meter_port,
                c.hardware.meter_baud,
                &[c.hardware.meter_slave],
                &crate::regs::meter_catalog(),
                to,
            );
            Some(
                serde_json::json!({"port": c.hardware.meter_port, "slave": c.hardware.meter_slave, "blocks": blocks}),
            )
        } else {
            None
        };
        let can = match can_join.join() {
            Ok(Ok(s)) => serde_json::to_value(&s).unwrap(),
            Ok(Err(e)) => serde_json::json!({"error": e}),
            Err(_) => serde_json::json!({"error": "can capture failed"}),
        };
        let doc = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "ts_unix": crate::telemetry::now_unix(),
            "model": {
                "profile": c.hardware.profile,
                "family_config": c.hardware.inverter_family,
                "can_iface": c.hardware.can_iface,
            },
            "ports": port_docs,
            "meter": meter_doc,
            "can": can,
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap());
        return;
    }

    if can_poke {
        // Read-only diagnostic: discovery broadcast + a `7C 01` read aimed at one
        // cabinet/seat, to check whether a dropped module is addressable on the
        // CAN bus at all. No control frames. Driver/app must be stopped.
        let c = store.get();
        let iface = can_iface
            .clone()
            .unwrap_or_else(|| c.hardware.can_iface.clone());
        let cab = poke_cab.unwrap_or(1);
        let seat = poke_seat.unwrap_or(2);
        match can_poll::poke(&iface, cab, seat, can_seconds.max(2)) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                if rep.answered {
                    eprintln!("can-poke {cab}:{seat}: ANSWERED");
                } else {
                    eprintln!(
                        "can-poke {cab}:{seat}: no reply from addr {:#04x}",
                        rep.target_addr
                    );
                    std::process::exit(1);
                }
                return;
            }
            Err(e) => {
                eprintln!("can-poke: {e}");
                std::process::exit(1);
            }
        }
    }

    if heat_film_test {
        // Bounded heat-film test: pulse the films ON on one pack (ideally while
        // the unit is asleep), sample the pack's reported heat-film state and
        // current, then force OFF and confirm. Sends control frames, so it is
        // gated by writes_enabled / --read-only like every other write. It opens
        // its own CAN socket and transmits only two frames, so it may run
        // alongside the driver (which holds the sleep window) — stop the driver
        // only if you want exclusive bus ownership. The OFF command is sent on
        // every path, so the film cannot be left on by an error.
        let c = store.get();
        if read_only || !c.control.writes_enabled {
            eprintln!(
                "heat-film-test: WOULD-WRITE (read-only / writes disabled), nothing sent — refusing with exit 2"
            );
            std::process::exit(2);
        }
        let iface = can_iface
            .clone()
            .unwrap_or_else(|| c.hardware.can_iface.clone());
        let mcu_dir = c.policy.sleep.mcu_dir.clone();
        let cab = hf_cab.unwrap_or(1);
        let seat = hf_seat.unwrap_or(1);
        eprintln!(
            "heat-film-test: pulsing heat film on {cab}:{seat} via {iface} for {hf_pulse_secs}s (dead-man OFF)"
        );
        match can_poll::heat_film_test(&iface, cab, seat, hf_pulse_secs, &mcu_dir) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                match rep.inverters_off {
                    Some(true) => eprintln!(
                        "heat-film-test: unit was ASLEEP (inverters off) — a valid pause-mode test"
                    ),
                    Some(false) => eprintln!(
                        "heat-film-test: WARNING — inverters were ON; this is not a pause-mode test"
                    ),
                    None => eprintln!(
                        "heat-film-test: could not read the inverter sleep state (MCU sysfs)"
                    ),
                }
                eprintln!(
                    "heat-film-test: on_sent={} off_sent={}",
                    rep.on_sent, rep.off_sent
                );
                if let Some(b) = &rep.baseline {
                    eprintln!(
                        "  baseline:  heating={} current={} mA temp={:.1}..{:.1} °C",
                        b.heating, b.current_ma, b.temp_min_c, b.temp_max_c
                    );
                }
                for s in &rep.samples {
                    eprintln!(
                        "  t+{:>5} ms: heating={} current={} mA temp={:.1}..{:.1} °C",
                        s.ms, s.heating, s.current_ma, s.temp_min_c, s.temp_max_c
                    );
                }
                if let Some(a) = &rep.after_off {
                    eprintln!(
                        "  after OFF: heating={} current={} mA",
                        a.heating, a.current_ma
                    );
                }
                if rep.any_heating {
                    eprintln!(
                        "heat-film-test: RESULT — the pack reported heating during the pulse"
                    );
                } else {
                    eprintln!(
                        "heat-film-test: RESULT — the pack did NOT report heating (a warm pack may be BMS-gated, or the film path is not alive while asleep)"
                    );
                }
                return;
            }
            Err(e) => {
                eprintln!("heat-film-test: {e}");
                std::process::exit(1);
            }
        }
    }

    if can_reset {
        // Non-Bmtp cabinet seat recovery (vendor hermes.ResetModule ->
        // BatteryHub.RestartBattery -> cabinet.toggleBattery): CAN type-2
        // set-battery-status OFF -> 5 s -> ON -> 7 s settle -> 7C 01 poll.
        // Cuts power to one seat, so respect writes_enabled / --read-only and
        // require exclusive ownership of can0 (no vendor app, cabinet bridge,
        // or lce-driver).
        let c = store.get();
        if read_only || !c.control.writes_enabled {
            eprintln!(
                "can-reset: WOULD-WRITE (read-only / writes disabled), nothing sent — refusing with exit 2"
            );
            std::process::exit(2);
        }
        let iface = can_iface
            .clone()
            .unwrap_or_else(|| c.hardware.can_iface.clone());
        if vendor_app_running() {
            eprintln!(
                "can-reset: vendor app is running; stop monitor.service and monitor-dog.service first"
            );
            std::process::exit(1);
        }
        if cabinet_bridge_running() {
            eprintln!("can-reset: /root/bin/cabinet (canapp) is running and polling {iface}; stop it first");
            std::process::exit(1);
        }
        if unit_active("lce-driver.service") {
            eprintln!(
                "can-reset: lce-driver.service is active and polling {iface}; stop it first (systemctl stop lce-driver.service)"
            );
            std::process::exit(1);
        }
        let cab = reset_cab.unwrap_or(1);
        let seat = reset_seat.unwrap_or(2);
        if can_poll::seat_power_mask(seat).is_none() || cab == 0 {
            eprintln!("can-reset: invalid target {cab}:{seat} (cabinet >= 1, seat 1..=8)");
            std::process::exit(2);
        }
        eprintln!(
            "can-reset: power-cycling cabinet seat {cab}:{seat} on {iface} (CAN type 2 off 5s / on 7s)"
        );
        match can_poll::restart_seat(&iface, cab, seat) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                if rep.on_ack != Some(1) {
                    eprintln!(
                        "can-reset {cab}:{seat}: FAILED — cabinet did not ACK power-on with 0x01 (on_reply={:02x?}, off_reply={:02x?}); reporting_after={}",
                        rep.on_reply, rep.off_reply, rep.reporting_after
                    );
                    std::process::exit(1);
                }
                if rep.off_ack != Some(1) {
                    if rep.off_probe_reported {
                        eprintln!(
                            "can-reset {cab}:{seat}: OFF rejected/ignored — cabinet replied {:02x?} (vendor toggleBattery: 'cabinet operation fail') and the seat STILL answered 7C 01 during the OFF window; no power-cycle occurred (ON reply {:02x?})",
                            rep.off_reply, rep.on_reply
                        );
                    } else {
                        eprintln!(
                            "can-reset {cab}:{seat}: OFF returned {:02x?} instead of [01] (vendor toggleBattery: 'cabinet operation fail'). Seat was silent on 7C 01 during the OFF window, which is INCONCLUSIVE on an already-stuck seat (0x00 could be a reject/interlock or a state echo). ON replied {:02x?}; reporting_after={}. Capture raw CAN (e.g. `candump -t a can0`) during the run to inspect the OFF reply DLC/bytes.",
                            rep.off_reply, rep.on_reply, rep.reporting_after
                        );
                    }
                    std::process::exit(1);
                }
                eprintln!(
                    "can-reset {cab}:{seat}: OFF and ON acknowledged (off_reply={:02x?}, on_reply={:02x?}, reporting_after={})",
                    rep.off_reply, rep.on_reply, rep.reporting_after
                );
                return;
            }
            Err(e) => {
                eprintln!("can-reset: {e}");
                std::process::exit(1);
            }
        }
    }

    if can_probe {
        let cfg = store.get();
        match can::probe(
            &cfg.hardware.can_iface,
            std::time::Duration::from_secs(can_seconds.max(1)),
        ) {
            Ok(summary) => {
                let ok = summary.frames > 0;
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
                if !ok {
                    eprintln!("can probe: no frames on {}", cfg.hardware.can_iface);
                    std::process::exit(1);
                }
                return;
            }
            Err(e) => {
                eprintln!("can probe: {e}");
                std::process::exit(1);
            }
        }
    }

    let telem = telemetry::Store::new();

    if dump_state {
        // Read-only snapshot: run the configured telemetry sources (passive
        // CAN) for a few seconds and print the same JSON as /api/status.
        let c = store.get();
        if c.hardware.can_poll {
            can_poll::start(c.hardware.can_iface.clone(), telem.clone(), store.clone());
        } else if c.hardware.can_listen {
            can::start(c.hardware.can_iface.clone(), telem.clone());
        }
        let dump_dir = cfg_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        prices::set_local_cache_context(
            dump_dir.clone(),
            c.prices.area.clone(),
            c.prices.currency.clone(),
        );
        if c.prices.enabled {
            prices::start(
                dump_dir.clone(),
                prices::Refresher {
                    area: c.prices.area.clone(),
                    currency: c.prices.currency.clone(),
                    offset: None,
                    refresh_secs: c.prices.refresh_secs,
                    keep_days: c.paths.price_cache_days,
                    profile_days: c.policy.optimizer.price_profile_days,
                    forecast: c.prices.forecast.clone(),
                },
                telem.clone(),
            );
        }
        if c.solar.enabled {
            solar::start(dump_dir.clone(), c.solar.clone(), 3600, telem.clone());
        }
        if c.hardware.meter_enabled {
            meter::start(
                dump_dir.clone(),
                c.hardware.meter_port.clone(),
                c.hardware.meter_baud,
                c.hardware.meter_slave,
                c.hardware.meter_interval_secs,
                c.prices.tz_offset_now(),
                telem.clone(),
            );
        }
        let wait = std::time::Duration::from_secs(can_seconds.max(4));
        let deadline = std::time::Instant::now() + wait;
        while std::time::Instant::now() < deadline {
            let st = telem.current();
            let bank_ok = !c.hardware.can_listen || st.battery.modules > 0;
            let prices_ok = !c.prices.enabled || st.prices.slots > 0;
            let solar_ok = !c.solar.enabled || st.solar.kwp > 0.0;
            if bank_ok && prices_ok && solar_ok {
                std::thread::sleep(std::time::Duration::from_millis(800));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if c.policy.enabled && c.policy.mode == "optimize" {
            let st = telem.current();
            let (w, reason, plan) = crate::policy::compute_optimized(&c.policy, &st);
            telem.update(|s| {
                s.policy.mode = "optimize".into();
                s.policy.setpoint_w = w;
                s.policy.reason = reason;
                s.policy.plan = plan;
            });
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&telem.current()).unwrap()
        );
        return;
    }
    // State dir: config's own `[paths] state_dir` if set, else next to the
    // config file. Keeps logs/journal/caches/certs/id out of /root.
    let state_dir = {
        let sd = store.get().paths.state_dir;
        if sd.is_empty() {
            cfg_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        } else {
            PathBuf::from(sd)
        }
    };
    let _ = std::fs::create_dir_all(&state_dir);
    // Water interlock boot state BEFORE Controller/policy/sleep threads can
    // write or wake: restores any persisted active water alarm (switch-off due
    // immediately) and arms fail-closed startup hold on CAN-polled units.
    can_poll::init_water_boot(&telem, &store);
    // Before the poll thread opens the MCU node: the kernel module signals
    // whoever has it open when the MCU reports a power-off.
    powerfail::install();
    // The OCPP lines (`logt!`) reach the web log through this process-wide sink.
    eventlog::install(telem.log().clone());
    // The event log (96 h) is kept in memory and appended to flash at most
    // every 15 min (at once on a critical line); loading the old days runs on
    // its own thread.
    eventlog::start_persistence(telem.log().clone(), state_dir.join("eventlog"));
    vendor_planner::set_event_log(telem.log().clone());
    let dev_id = util::device_id(&state_dir);
    // Remote log shipping (OTLP); idle while logging.otlp_url is empty.
    {
        let c = store.get();
        let name = if c.device.name.is_empty() {
            dev_id.clone()
        } else {
            c.device.name.clone()
        };
        logship::start(store.clone(), name, VERSION);
    }
    let bus = bus::Bus::new();
    // Single write controller for the whole process (its worker thread
    // serializes every bus write).
    let ctrl =
        control::Controller::new(store.clone(), telem.clone(), bus.clone(), state_dir.clone());

    // --read-only: same run, writes journaled as WOULD-WRITE. Applied to the
    // in-memory config only, so the file keeps what the operator chose.
    if read_only {
        let mut cfg = store.get();
        cfg.control.writes_enabled = false;
        store.set_runtime(cfg);
    }

    // --rollback: one-command restore of the pre-write register snapshot.
    // Opens the bus exclusively (the vendor app must be stopped), restores,
    // and exits. Refuses when the port cannot be opened.
    if rollback_mode {
        let cfg = store.get();
        match serial::SerialPort::open(&cfg.hardware.serial_port, cfg.hardware.serial_baud) {
            Ok(port) => {
                bus.attach(port);
                match ctrl.rollback() {
                    Ok(msg) => {
                        println!("rollback: {msg}");
                        return;
                    }
                    Err(e) => {
                        eprintln!("rollback failed: {e}");
                        std::process::exit(1);
                    }
                }
            }
            Err(e) => {
                eprintln!("rollback: cannot open bus: {e}");
                std::process::exit(1);
            }
        }
    }

    let (ev_hub, ev_rx) = ev_ctrl::Hub::new();

    // ---- MQTT bridge (re-created on config change) ----
    let mqtt_client: Arc<Mutex<Option<Arc<mqtt::Client>>>> = Arc::new(Mutex::new(None));
    // The optional entity groups last announced to Home Assistant
    // (`discovery::discovery_groups`), so they are announced again when the
    // policy engine, meter or prices come up after the MQTT connect.
    let discovery_groups = Arc::new(std::sync::atomic::AtomicU16::new(0));
    // The closure that (re)starts MQTT. A config change restarts it, and the
    // web handlers call `start_mqtt` inline, so the wrapped version below runs
    // it on its own thread: a slow broker (connect can block for seconds) must
    // not stall the HTTP request or reorder a concurrent config save.
    let start_mqtt_sync = {
        let store = store.clone();
        let telem = telem.clone();
        let mqtt_client = mqtt_client.clone();
        let discovery_groups = discovery_groups.clone();
        let dev_id = dev_id.clone();
        let ctrl = ctrl.clone();
        let ev_hub = ev_hub.clone();
        move || {
            let cfg = store.get();
            let mut guard = mqtt_client.lock().unwrap();
            if let Some(old) = guard.take() {
                old.close();
            }
            if cfg.mqtt.broker_url.is_empty() {
                return;
            }
            let avail_topic = format!("{}/status", cfg.mqtt.topic_prefix.trim_end_matches('/'));
            let mc = mqtt::Client::new(
                &cfg.mqtt.broker_url,
                &cfg.mqtt.username,
                &cfg.mqtt.password,
                &dev_id,
                cfg.mqtt.tls_insecure,
                Some((avail_topic.as_str(), b"offline".as_slice())),
            );
            let prefix = cfg.mqtt.topic_prefix.clone();
            let telem2 = telem.clone();
            let cmd_prefix = format!("{prefix}/cmd/");
            let resp_prefix = format!("{}/resp/", prefix.trim_end_matches('/'));
            let handler: mqtt::Handler = {
                let store = store.clone();
                let telem = telem.clone();
                let ctrl = ctrl.clone();
                let ev_hub = ev_hub.clone();
                let cmd_prefix = cmd_prefix.clone();
                let resp_prefix = resp_prefix.clone();
                let weak = Arc::downgrade(&mc);
                Arc::new(move |m: mqtt::Message| {
                    if let Some(cmd) = m.topic.strip_prefix(&cmd_prefix) {
                        let args = commands::parse_mqtt_args(&m.payload);
                        let ctx = commands::CmdCtx {
                            cfg: store.clone(),
                            telem: telem.clone(),
                            ctrl: ctrl.clone(),
                            walk: None,
                            ev: Some(ev_hub.clone()),
                            source: "mqtt",
                        };
                        // Every command answers on <prefix>/resp/<cmd> so an
                        // external controller can confirm the write. Not
                        // retained: a stale answer must not confirm a new write.
                        //
                        // App-level gate on top of the broker's ACLs: with
                        // mqtt.command_token set, a command must carry it as
                        // its "token" field or it is refused (and logged)
                        // without reaching the command handlers.
                        let token = store.get().mqtt.command_token.clone();
                        let mut reply = match commands::authorize_mqtt_command(&args, &token)
                            .and_then(|_| commands::dispatch(cmd, &args, &ctx))
                        {
                            Ok(msg) => {
                                telem.add_event("info", "mqtt", format!("cmd {cmd}: {msg}"));
                                serde_json::json!({"ok": true, "result": msg})
                            }
                            Err(e) => {
                                telem.add_event("warn", "mqtt", format!("cmd {cmd} failed: {e}"));
                                serde_json::json!({"ok": false, "error": e})
                            }
                        };
                        // Echo an optional correlation id so a controller can
                        // match the reply to its own request unambiguously.
                        if let Some(id) = args.get("id") {
                            if !id.is_null() {
                                reply["id"] = id.clone();
                            }
                        }
                        if let (Some(mc), Ok(b)) = (weak.upgrade(), serde_json::to_vec(&reply)) {
                            mc.publish(&format!("{resp_prefix}{cmd}"), &b, 1);
                        }
                    } else {
                        telem2.add_event(
                            "info",
                            "mqtt",
                            format!("message on {}: {} bytes", m.topic, m.payload.len()),
                        );
                    }
                })
            };
            mc.set_on_message(handler.clone());
            // The cmd subscription must carry the dispatcher itself: the
            // mqtt routing prefers a matching per-topic handler over the
            // global on_message hook, so a no-op here would swallow every
            // command (that's exactly what it used to do).
            mc.subscribe(&format!("{prefix}/cmd/#"), handler);
            {
                // Availability + discovery configs are (re)published on every
                // CONNACK, so a broker or HA restart re-registers the device
                // without waiting for the driver to restart.
                let name = if cfg.device.name.is_empty() {
                    "Emaldo Power Core".to_string()
                } else {
                    cfg.device.name.clone()
                };
                let dpfx = cfg.mqtt.discovery_prefix.clone();
                let base = prefix.clone();
                let dev2 = dev_id.clone();
                let telem3 = telem.clone();
                let discover = cfg.mqtt.ha_discovery;
                let uniq = cfg.mqtt.unique_prefix.clone();
                let weak = Arc::downgrade(&mc);
                let groups = discovery_groups.clone();
                mc.set_on_connect(Arc::new(move || {
                    let Some(c) = weak.upgrade() else { return };
                    discovery::publish_availability(&c, &base, "driver");
                    if discover {
                        let st = telem3.current();
                        groups.store(
                            discovery::discovery_groups(&st),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let n = discovery::publish_discovery(
                            &c, &dpfx, &dev2, &name, &st, &base, &uniq,
                        );
                        telem3.add_event(
                            "info",
                            "mqtt",
                            format!("published {n} discovery configs"),
                        );
                    }
                }));
            }
            // The `mqtt.overrides` topics ride the same client; the
            // subscription map re-subscribes on every reconnect.
            subscribe_overrides(&mc, &cfg.mqtt.overrides, &store, &telem);
            *guard = Some(mc);
        }
    };
    let start_mqtt = {
        let sync = Arc::new(start_mqtt_sync);
        Arc::new(move || {
            let sync = sync.clone();
            let _ = std::thread::Builder::new()
                .name("mqtt-restart".into())
                .spawn(move || sync());
        }) as Arc<dyn Fn() + Send + Sync + 'static>
    };
    start_mqtt();

    // Republish state changes to MQTT. (The 1 s coalescing is ported from
    // Hannes Westman's fork: updates arrive several times a second, and once
    // a second is plenty for MQTT.)
    const MQTT_STATE_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
    const MQTT_SNAPSHOT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
    {
        let mqtt_client = mqtt_client.clone();
        let store = store.clone();
        let rx = telem.subscribe();
        let pub_groups = discovery_groups.clone();
        let pub_dev_id = dev_id.clone();
        let pub_telem = telem.clone();
        std::thread::Builder::new()
            .name("mqtt-pub".into())
            .spawn(move || loop {
                match rx.recv() {
                    Ok(mut st) => {
                        // Updates come several times a second from many
                        // threads; once a second is plenty for MQTT. Wait,
                        // then take the newest state that arrived meanwhile.
                        std::thread::sleep(MQTT_STATE_MIN_INTERVAL);
                        while let Ok(newer) = rx.try_recv() {
                            st = newer;
                        }
                        let cfg = store.get();
                        if cfg.mqtt.broker_url.is_empty() {
                            continue;
                        }
                        if let Some(mc) = mqtt_client.lock().unwrap().as_ref() {
                            let groups = discovery::discovery_groups(&st);
                            if cfg.mqtt.ha_discovery
                                && pub_groups.swap(groups, std::sync::atomic::Ordering::Relaxed)
                                    != groups
                            {
                                let name = if cfg.device.name.is_empty() {
                                    "Emaldo Power Core".to_string()
                                } else {
                                    cfg.device.name.clone()
                                };
                                let n = discovery::publish_discovery(
                                    mc,
                                    &cfg.mqtt.discovery_prefix,
                                    &pub_dev_id,
                                    &name,
                                    &st,
                                    &cfg.mqtt.topic_prefix,
                                    &cfg.mqtt.unique_prefix,
                                );
                                pub_telem.add_event(
                                    "info",
                                    "mqtt",
                                    format!("published {n} discovery configs (entities changed)"),
                                );
                            }
                            discovery::publish_state(mc, &cfg.mqtt.topic_prefix, &st, &cfg.policy);
                        }
                    }
                    Err(_) => return,
                }
            })
            .expect("spawn mqtt-pub thread");
    }

    // Slow MQTT schedule: the whole state once a minute, for data that
    // changes slowly or not at all as well as for a fresh reading of everything.
    {
        let mqtt_client = mqtt_client.clone();
        let store = store.clone();
        let telem = telem.clone();
        std::thread::Builder::new()
            .name("mqtt-snapshot".into())
            .spawn(move || loop {
                std::thread::sleep(MQTT_SNAPSHOT_INTERVAL);
                let cfg = store.get();
                if cfg.mqtt.broker_url.is_empty() {
                    continue;
                }
                if let Some(mc) = mqtt_client.lock().unwrap().as_ref() {
                    mqtt_snapshot::publish_snapshot(mc, &cfg.mqtt.topic_prefix, &telem.current());
                }
            })
            .expect("spawn mqtt-snapshot thread");
    }

    // [vendor_cloud] seam: opt-in presence leg to the official Emaldo
    // servers (grid rewards and similar). Both threads idle while
    // `driver.vendor_cloud.enabled` is false, so the config switch works
    // without a restart. Reads are answered from state, control writes are
    // gated behind `commands.control`, destructive vendor commands are
    // never answered, OTA is only ever acknowledged, never installed.
    vendor_planner::set_template_cache_dir(store.dir());
    vendor_cloud::start(store.clone(), telem.clone(), ctrl.clone());

    // ---- Hardware ----
    let cfg0 = store.get();
    // The sleep controller comes up before the poller: the poller's
    // silent-bank self-heal power-cycles the switches through it, so a
    // single owner keeps the switch state coherent.
    let sleep = sleep::SleepController::new(store.clone(), telem.clone());
    let poller = poll::Poller::new(store.clone(), telem.clone(), bus.clone(), sleep.clone());
    if cfg0.hardware.can_poll {
        eprintln!(
            "can poll: {} (active BMS polling; discovery + BAK tunnel)",
            cfg0.hardware.can_iface
        );
        can_poll::start(
            cfg0.hardware.can_iface.clone(),
            telem.clone(),
            store.clone(),
        );
    } else if cfg0.hardware.can_listen {
        eprintln!(
            "can listener: {} (read-only DIN/BMS; no transmit)",
            cfg0.hardware.can_iface
        );
        can::start(cfg0.hardware.can_iface.clone(), telem.clone());
    }
    if cfg0.prices.enabled {
        eprintln!(
            "prices: Nordpool {} {} (refresh {}s, cache {})",
            cfg0.prices.area,
            cfg0.prices.currency,
            cfg0.prices.refresh_secs,
            state_dir.display()
        );
        prices::start(
            state_dir.clone(),
            prices::Refresher {
                area: cfg0.prices.area.clone(),
                currency: cfg0.prices.currency.clone(),
                offset: None,
                refresh_secs: cfg0.prices.refresh_secs,
                keep_days: cfg0.paths.price_cache_days,
                profile_days: cfg0.policy.optimizer.price_profile_days,
                forecast: cfg0.prices.forecast.clone(),
            },
            telem.clone(),
        );
    }
    // Rolling history for the chart, the learned forecasts and long-term
    // trend data. Retention is re-read from the config every sample.
    acsolar::publish(store.get().external_pv.planning_mode(), None);
    {
        let store = store.clone();
        history::start(state_dir.clone(), telem.clone(), move || {
            let h = store.get().history;
            history::Retention {
                raw_days: if h.raw_days == 0 {
                    history::DEFAULT_RAW_DAYS
                } else {
                    h.raw_days
                },
                rollup_days: h.rollup_days,
            }
        });
    }

    if cfg0.hardware.meter_enabled {
        eprintln!(
            "meter: {} @{} slave {} — reads every 5 s, counters saved every {}s (vendor app may own it)",
            cfg0.hardware.meter_port, cfg0.hardware.meter_baud,
            cfg0.hardware.meter_slave, cfg0.hardware.meter_interval_secs
        );
        meter::start(
            state_dir.clone(),
            cfg0.hardware.meter_port.clone(),
            cfg0.hardware.meter_baud,
            cfg0.hardware.meter_slave,
            cfg0.hardware.meter_interval_secs,
            cfg0.prices.tz_offset_now(),
            telem.clone(),
        );
    }
    // Idle until enabled in the settings.
    extpv::start(store.clone(), telem.clone());
    if !vendor_app_running() {
        if cfg0.hardware.ev_enabled {
            eprintln!(
                "ev: {} @{} every {}s, auto {} (protocol taken from the vendor app, not yet field-tested)",
                cfg0.hardware.ev_port,
                cfg0.hardware.ev_baud,
                cfg0.hardware.ev_poll_interval_secs,
                cfg0.hardware.ev_charge_mode
            );
            // Front-panel IoT button (gpiochip0 line 27) can start charging; it
            // re-checks the option per press, so it can be enabled live from the UI.
            iot_button::start(store.clone(), telem.clone(), ev_hub.clone());
        }
        // Runs even with the charger off: it idles until "EV charger present"
        // is ticked, which then takes effect without a restart.
        ev_ctrl::start(
            store.clone(),
            telem.clone(),
            state_dir.clone(),
            Some(bus.clone()),
            ev_rx,
        );
    }
    if cfg0.solar.enabled {
        eprintln!(
            "solar forecast: {} strings, {:.2} kWp @ {:.4},{:.4}",
            cfg0.solar.strings.len(),
            cfg0.solar.strings.iter().map(|s| s.kwp()).sum::<f64>(),
            cfg0.solar.latitude,
            cfg0.solar.longitude
        );
        solar::start(state_dir.clone(), cfg0.solar.clone(), 3600, telem.clone());
    }
    // Outdoor temperature for the load forecast, kept next to the history it
    // is matched against; idle until `policy.optimizer.load_temp` is on.
    outtemp::start(store.dir(), store.clone(), telem.clone());
    // On the mcu_driver node Bmtp cannot run; the poller logs that and goes on
    // as if `mcu_protocol` were off.
    let bmtp =
        cfg0.hardware.mcu_protocol && !mcu_proto::is_mcu_driver_node(&cfg0.hardware.mcu_port);
    if cfg0.hardware.simulate {
        telem.add_event(
            "warn",
            "hermes",
            "SIMULATE mode: synthetic telemetry, not the real battery",
        );
        sim::start(telem.clone());
    } else if !cfg0.hardware.bus_enabled {
        telem.add_event(
            "info",
            "hermes",
            if bmtp {
                "bus disabled: MCU/Bmtp read-only telemetry"
            } else if cfg0.hardware.can_listen {
                "bus disabled: MCU-sysfs + passive CAN telemetry (vendor app owns the UART)"
            } else {
                "bus disabled: MCU-sysfs-only telemetry (vendor app owns the UART)"
            },
        );
    }
    if bmtp && cfg0.hardware.bus_enabled {
        telem.add_event(
            "info",
            "hermes",
            "service mode: MCU/Bmtp telemetry polled once per bus tick alongside the inverters",
        );
    }

    // Water-leak protection coverage warnings: make unmet prerequisites and
    // model-specific limits loud at startup (stderr + event ring), never
    // implied by the feature headline.
    {
        let has_mcu_switches =
            !sleep::SleepController::nodes(&cfg0.policy.sleep.mcu_dir).is_empty();
        let is_bst = cfg0.hardware.inverter_family == "bst";
        if !cfg0.policy.water.enabled {
            let m = "WATER PROTECTION DISABLED: policy.water.enabled=false — cabinet water sensors are ignored";
            telem.add_event("warn", "battery", m);
            eprintln!("WARNING: {m}");
        } else if !cfg0.hardware.can_poll {
            let m = "WATER PROTECTION INACTIVE: hardware.can_poll is false — cabinet water sensors (CAN type 9) are not polled, so water will NOT stop or switch off inverters (set hardware.can_poll=true in exclusive-CAN takeover mode to enable)";
            telem.add_event("warn", "battery", m);
            eprintln!("WARNING: {m}");
        } else {
            if !cfg0.control.writes_enabled {
                let m = "WATER PROTECTION IN READ-ONLY MODE: control.writes_enabled=false — water alarms are raised and reported, but 0 W setpoints, inverter switch-off and EV stop are NOT written";
                telem.add_event("warn", "battery", m);
                eprintln!("WARNING: {m}");
            }
            if !cfg0.hardware.bus_enabled || cfg0.hardware.simulate {
                let m = "WATER PROTECTION 0 W PATH LIMITED: Modbus writes are off (bus_enabled=false or simulate) — 0 W setpoint stop cannot reach real inverters; MCU switch-off and EV stop still apply where armed";
                telem.add_event("warn", "battery", m);
                eprintln!("WARNING: {m}");
            }
            if !has_mcu_switches || is_bst {
                let m = "WATER SWITCH-OFF LAYER UNAVAILABLE (no MCU inverter_* switch nodes and/or BST family): on water the driver enforces verified family 0 W setpoint (0xFE1D on BST) and stops EV charging, but cannot physically switch off inverters via MCU sysfs — setpoint 0 is NOT power isolation";
                telem.add_event("warn", "battery", m);
                eprintln!("WARNING: {m}");
            } else if !cfg0.hardware.inverter_switches {
                let m = "water protection note: hardware.inverter_switches=false (normal sleep switching off); water hold still opens /dev/mcu1 gate (when Bmtp does not own it as a separate tty gate is opened directly) and forces switches off with read-back verification";
                telem.add_event("info", "battery", m);
            }
        }
    }

    // An unbounded power limit (0) resolves to the hardware ceiling, 10 kW
    // system-wide. On a small bank that is near a full-C rate, so flag it at
    // startup when writes are live — a Store owner testing with a default
    // config would otherwise push full power without meaning to.
    if cfg0.control.writes_enabled
        && !cfg0.hardware.simulate
        && (cfg0.policy.charge_limit_w == 0 || cfg0.policy.discharge_limit_w == 0)
    {
        let which = match (
            cfg0.policy.charge_limit_w == 0,
            cfg0.policy.discharge_limit_w == 0,
        ) {
            (true, true) => "charge and discharge",
            (true, false) => "charge",
            _ => "discharge",
        };
        telem.add_event(
            "warn",
            "policy",
            format!(
                "{which} power limit is unbounded (0): effective cap is {} W system-wide, near a full-C rate on a small bank — set a limit to bound it",
                config::MAX_BATTERY_POWER_W
            ),
        );
    }

    // ---- Policy engine (Phase 2; computes always, writes only when
    // control.writes_enabled) ----
    let engine = policy::Engine::new(
        store.clone(),
        telem.clone(),
        control::RegisterActuator::new(ctrl.clone()),
        Some(sleep),
    );
    let _ = engine;
    // [gridrewards] seam: balancing scheduler/metering; publishes directives
    // consumed by the policy engine above (no direct bus writes).
    gridrewards::Controller::start(store.clone(), telem.clone(), dev_id.clone());

    // ---- Display ----
    if cfg0.hardware.display_enabled {
        display::Renderer::new(store.clone(), telem.clone());
    }

    // ---- Web ----
    let tls_cfg = match tls::server_tls(
        &cfg0.web.tls_cert,
        &cfg0.web.tls_key,
        &state_dir,
        &tls::wanted_names(&cfg0.device.name),
    ) {
        Ok(t) => {
            // A generated certificate follows the device name from the settings.
            if let Some(auto) = t.auto {
                auto.watch(store.clone(), telem.clone());
            }
            Some(t.config)
        }
        Err(e) => {
            telem.add_event("error", "web", format!("tls: {e}"));
            eprintln!("tls: {e}");
            std::process::exit(1);
        }
    };
    // The device name as a .local name, e.g. remaldo.local.
    mdns::start(store.clone(), telem.clone());
    // External car charger over OCPP: listener and control loop, read by the
    // web UI. Nothing listens while policy.ocpp_charger.enabled is off.
    let ocpp_hub = ev_driver::EvHub::start(store.clone(), telem.clone());
    let server = web::WebServer::new(store.clone(), telem.clone(), tls_cfg);
    server.set_ocpp(ocpp_hub);
    // One switch (`vendor_cloud.enabled`) enables both the official Emaldo
    // cloud leg and Grid rewards; the Grid rewards tab is shown while it is on.
    // Follows config changes live.
    server.set_emaldo_enabled(store.get().vendor_cloud.enabled);
    server.set_on_config_change(Arc::new({
        let telem = telem.clone();
        let start_mqtt = start_mqtt.clone();
        let server_weak = Arc::downgrade(&server);
        let cfg_store = store.clone();
        move || {
            telem.add_event("info", "config", "configuration updated");
            let cfg = cfg_store.get();
            display::apply_timezone(&cfg.hardware.display_timezone);
            if let Some(srv) = server_weak.upgrade() {
                srv.set_emaldo_enabled(cfg.vendor_cloud.enabled);
            }
            start_mqtt();
        }
    }));
    server.set_on_cmd(Arc::new({
        let store = store.clone();
        let telem = telem.clone();
        let ctrl = ctrl.clone();
        let poller = poller.clone();
        move |cmd: &str, args: &serde_json::Value| {
            let ctx = commands::CmdCtx {
                cfg: store.clone(),
                telem: telem.clone(),
                ctrl: ctrl.clone(),
                walk: Some(Arc::new({
                    let poller = poller.clone();
                    move |ids| poller.walk_slaves(ids)
                })),
                ev: Some(ev_hub.clone()),
                source: "api",
            };
            commands::dispatch(cmd, args, &ctx)
        }
    }));
    if let Err(e) = server.start(&cfg0.web.listen_addr) {
        eprintln!("web: {e}");
        std::process::exit(1);
    }
    if !cfg0.web.http_listen_addr.is_empty() {
        if let Err(e) = server.start_http(&cfg0.web.http_listen_addr) {
            eprintln!("web http: {e}");
        } else {
            eprintln!(
                "web: plain HTTP (LAN only) on {}",
                cfg0.web.http_listen_addr
            );
        }
    }
    if cfg0.web.standard_ports {
        for note in server.start_standard(&cfg0.web.listen_addr) {
            eprintln!("{note}");
        }
    }

    if store.get().admin.password_hash.is_empty() {
        eprintln!("FIRST BOOT: open https://<device-ip>:4443/ to run the setup wizard");
    }
    if let Err(e) = store.limits().ensure_file() {
        eprintln!("hard limits: {e}");
    }
    if let Some(fault) = store.limits().fault() {
        eprintln!("hard limits: {fault} — charging and discharging are blocked until the file is repaired");
    }
    server.updater.report_healthy_later(telem.clone());
    telem.add_event(
        "info",
        "main",
        format!("local-control-for-emaldo {VERSION} up"),
    );
    eprintln!(
        "local-control-for-emaldo {VERSION} up: web {} (TLS), device id {}, bus {}, writes {}",
        cfg0.web.listen_addr,
        dev_id,
        if cfg0.hardware.bus_enabled {
            "enabled"
        } else if bmtp {
            "disabled (MCU/Bmtp read-only)"
        } else if cfg0.hardware.can_listen {
            "disabled (MCU sysfs + passive CAN)"
        } else {
            "disabled (MCU sysfs only)"
        },
        if cfg0.control.writes_enabled {
            "ENABLED"
        } else {
            "dry-run (off)"
        }
    );

    // Threads do the work. SIGTERM kills us — systemd restarts; state is in
    // the config file, nothing to flush. SIGPWR only sets a flag: say why we
    // stop, keep the event log, and fail so that systemd zeroes the setpoint
    // and restarts (see powerfail.rs).
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if powerfail::seen() {
            telem.add_event(
                "error",
                "main",
                "the MCU reported a power-off (SIGPWR from mcu_driver): stopping",
            );
            telem.log().flush_now();
            std::process::exit(powerfail::EXIT_CODE);
        }
    }
}

#[cfg(all(test, feature = "bridge"))]
mod role_tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn global_options_do_not_hide_the_command_word() {
        // The installer and the operator type both forms; the bridge must win.
        assert!(matches!(role_of(&a("mode status")), Role::Bridge));
        assert!(matches!(
            role_of(&a("--config /root/emaldo-local/config.json config")),
            Role::Bridge
        ));
        assert!(matches!(
            role_of(&a(
                "--state-dir /root/emaldo-local/state --config /c.json version"
            )),
            Role::Bridge
        ));
        assert!(matches!(role_of(&a("bridge mode vendor")), Role::Bridge));
        // A driver switch alone leaves the role open: Auto decides at start-up.
        assert!(matches!(role_of(&a("--mcu-probe")), Role::Auto));
        assert!(matches!(role_of(&a("driver --config x")), Role::Driver));
        // No command word at all: the start-up probe decides.
        assert!(matches!(role_of(&a("")), Role::Auto));
        assert!(matches!(role_of(&a("--config /c.json")), Role::Auto));
        assert!(matches!(role_of(&a("auto")), Role::Auto));
    }

    #[test]
    fn the_bridge_receives_options_and_the_command_word() {
        assert_eq!(
            bridge_args(&a("--config /c.json mode status")).join(" "),
            "--config /c.json mode status"
        );
        assert_eq!(
            bridge_args(&a("bridge run --config /c.json")).join(" "),
            "run --config /c.json"
        );
    }
}

#[cfg(test)]
mod mcu_reset_cli_tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn probe_mcu_reset_normalizes_to_legacy_flag() {
        assert_eq!(
            normalize_args(a("lce probe mcu-reset 2 --mcu-port /dev/pts/1")),
            a("lce --mcu-reset 2 --mcu-port /dev/pts/1")
        );
        assert_eq!(
            normalize_args(a("lce probe mcu-reset mcu")),
            a("lce --mcu-reset mcu")
        );
    }

    #[test]
    fn reset_target_parses_pack_index_or_mcu() {
        let bat = mcu_proto::RESET_MODULE_BATTERY;
        let mcu = mcu_proto::RESET_MODULE_MCU;
        assert_eq!(parse_mcu_reset_target("0"), Some((bat, 0)));
        assert_eq!(parse_mcu_reset_target("2"), Some((bat, 2)));
        assert_eq!(parse_mcu_reset_target("0x02"), Some((bat, 2)));
        assert_eq!(parse_mcu_reset_target("255"), Some((bat, 255)));
        assert_eq!(parse_mcu_reset_target("mcu"), Some((mcu, 0)));
        assert_eq!(parse_mcu_reset_target(" MCU "), Some((mcu, 0)));
        for bad in ["", "all", "-1", "256", "999", "pack2"] {
            assert_eq!(parse_mcu_reset_target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn mcu_reset_stays_in_driver_role() {
        assert!(matches!(role_of(&a("--mcu-reset 2")), Role::Auto));
        assert!(matches!(role_of(&a("driver --mcu-reset 2")), Role::Driver));
    }

    #[test]
    fn probe_can_reset_normalizes_to_legacy_flag() {
        assert_eq!(
            normalize_args(a("lce probe can-reset 1 2 --can-iface vcan0")),
            a("lce --can-reset 1 2 --can-iface vcan0")
        );
        assert_eq!(
            normalize_args(a("lce probe can-reset")),
            a("lce --can-reset")
        );
        assert!(matches!(role_of(&a("--can-reset 1 2")), Role::Auto));
        assert!(matches!(
            role_of(&a("driver --can-reset 1 2")),
            Role::Driver
        ));
    }

    #[test]
    fn zero_bst_setpoint_writes_and_verifies_over_pty() {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let reg = crate::regs::bst_control::MAX_POWER;
        let raw = Arc::new(std::sync::Mutex::new(
            crate::regs::bst_encode_setpoint(800).unwrap(),
        ));
        let writes = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (raw_s, writes_s, stop_s) = (raw.clone(), writes.clone(), stop.clone());
        let (mut master, path) = crate::ptytest::open_pty();
        let handle = std::thread::spawn(move || {
            while !stop_s.load(Ordering::SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 50) } <= 0 {
                    continue;
                }
                let mut q = [0u8; 8];
                if master.read_exact(&mut q).is_err() {
                    break;
                }
                assert_eq!(crate::modbus::crc16(&q[..6]), [q[6], q[7]]);
                match q[1] {
                    3 => {
                        let addr = u16::from_be_bytes([q[2], q[3]]);
                        let n = u16::from_be_bytes([q[4], q[5]]);
                        assert_eq!((addr, n), (reg & !1, 2), "aligned pair read, never count=1");
                        let mut r = vec![q[0], 3, 4, 0x00, 0x00];
                        r.extend_from_slice(&raw_s.lock().unwrap().to_be_bytes());
                        r.extend(crate::modbus::crc16(&r));
                        master.write_all(&r).unwrap();
                    }
                    6 => {
                        let addr = u16::from_be_bytes([q[2], q[3]]);
                        assert_eq!(addr, reg);
                        *raw_s.lock().unwrap() = u16::from_be_bytes([q[4], q[5]]);
                        writes_s.fetch_add(1, Ordering::SeqCst);
                        master.write_all(&q).unwrap();
                    }
                    other => panic!("unexpected fc {other}"),
                }
            }
        });

        let mut p = serial::SerialPort::open(&path, 9600).unwrap();
        let to = std::time::Duration::from_millis(500);
        assert_eq!(zero_bst_setpoint(&mut p, 0xFF, to), "written, verified 0");
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert_eq!(*raw.lock().unwrap(), 0);

        // Idempotent when already zero: no extra FC06 write.
        assert_eq!(zero_bst_setpoint(&mut p, 0xFF, to), "already 0");
        assert_eq!(writes.load(Ordering::SeqCst), 1);

        drop(p);
        stop.store(true, Ordering::SeqCst);
        handle.join().unwrap();
    }
}
