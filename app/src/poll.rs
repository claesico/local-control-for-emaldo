// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Polling loop. Owns the serial connection lifecycle (open/reattach/
// reconnect with backoff) and publishes the port into the shared Bus so
// the Phase-2 controller serializes with polls on the single-master bus.
// Degrades gracefully: a missing port or silent bus produces an event and
// a retry, never a panic.
//
// Modes:
//   hardware.simulate = true     -> idle (sim.rs feeds state)
//   hardware.bus_enabled = false -> MCU-sysfs-only; the UART is never
//       opened (live battery next to the vendor app)

use crate::bus::Bus;
use crate::config::Store as ConfigStore;
use crate::mcu;
use crate::mcu_proto;
use crate::regs;
use crate::serial::SerialPort;
use crate::telemetry::{InverterState, Store as TelemStore};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub enum Cmd {
    /// Walk slave ids (read-only) and store the result in state.raw.
    WalkSlaves(Vec<u8>),
}

pub struct Poller {
    pub cfg: Arc<ConfigStore>,
    pub telem: Arc<TelemStore>,
    pub bus: Arc<Bus>,
    /// The sleep controller, for the silent-bank power-cycle self-heal.
    sleep: Arc<crate::sleep::SleepController>,
    cmd_tx: Sender<Cmd>,
    /// Persistent read-only MCU/Bmtp client, used only when the bus is
    /// enabled too (service mode): the MCU is polled once per bus tick
    /// instead of owning the poll thread.
    mcu: Mutex<Option<crate::mcu_proto::Client>>,
    /// The kernel mcu driver drops every sysfs store with "no user open
    /// driver" unless the device node is held open. In driver mode nothing
    /// else opens it (the Bmtp client refuses that node), so hold this gate
    /// fd whenever we assert the inverter switches.
    mcu_gate: Mutex<Option<std::fs::File>>,
    /// `mcu_proto::SYS_DEV_CHAR`; tests point it at a fake sysfs.
    sys_dev_char: std::path::PathBuf,
    /// The "Bmtp stays off on the mcu_driver node" warning has been given.
    bmtp_refused: std::sync::atomic::AtomicBool,
    /// Set once the MCU poll loop has been given its own thread.
    mcu_started: std::sync::atomic::AtomicBool,
    /// True once the static MCU identification nodes (version, temperature,
    /// ...) have been read. They never change while running, so they are read
    /// once at startup and the per-tick path only touches the live signals.
    mcu_full_read: std::sync::atomic::AtomicBool,
    /// Inverter register family detected by the auto-probe
    /// (`hardware.inverter_family = "auto"`): Some("hisolar") / Some("bst")
    /// once one dialect answered. Probed once at startup, then sticky for
    /// the process lifetime — the dialect cannot change while the box runs.
    family: Mutex<Option<&'static str>>,
}

/// How often a port that was silent at connect time is probed again.
const REPROBE_INTERVAL: Duration = Duration::from_secs(30);
/// All inverter ports dead for this long while the bank should be awake:
/// power-cycle the switches once (off, 5 s, on — the controller's
/// `power_cycle`), at most once per `SILENT_CYCLE_EVERY`. Seen live
/// 2026-12-21 (Joel Agrell's install): the bank stayed silent for 10
/// minutes until the switches were toggled by hand.
const SILENT_CYCLE_AFTER: Duration = Duration::from_secs(75);
const SILENT_CYCLE_EVERY: Duration = Duration::from_secs(240);

impl Poller {
    pub fn new(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        bus: Arc<Bus>,
        sleep: Arc<crate::sleep::SleepController>,
    ) -> Arc<Poller> {
        let (tx, rx) = channel();
        let p = Arc::new(Poller {
            cfg,
            telem,
            bus,
            sleep,
            cmd_tx: tx,
            mcu: Mutex::new(None),
            mcu_gate: Mutex::new(None),
            sys_dev_char: mcu_proto::SYS_DEV_CHAR.into(),
            bmtp_refused: std::sync::atomic::AtomicBool::new(false),
            mcu_started: std::sync::atomic::AtomicBool::new(false),
            mcu_full_read: std::sync::atomic::AtomicBool::new(false),
            family: Mutex::new(None),
        });
        let p2 = p.clone();
        std::thread::Builder::new()
            .name("poll".into())
            .spawn(move || Poller::run(&p2, rx))
            .expect("spawn poll thread");
        p
    }

    pub fn walk_slaves(&self, ids: Vec<u8>) {
        let _ = self.cmd_tx.send(Cmd::WalkSlaves(ids));
    }

    fn run(me: &Arc<Poller>, rx: std::sync::mpsc::Receiver<Cmd>) {
        let this: &Poller = me;
        let _ = this;
        // All inverter ports dead although they should be awake: since when,
        // and when the switches were last power-cycled to get them back.
        let mut silent_since: Option<std::time::Instant> = None;
        let mut last_cycle: Option<std::time::Instant> = None;
        loop {
            let cfg = me.cfg.get();
            if cfg.hardware.simulate {
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            // MCU sysfs every cycle, bus or not.
            me.poll_mcu();

            // Read-only Bmtp polling over the housekeeping MCU. With the
            // bus disabled (live battery next to the vendor app) it owns
            // the MCU UART and therefore the whole poll thread. With the
            // bus enabled (service mode) the MCU is a separate UART and is
            // polled once per bus tick (poll_loop); running run_mcu() here
            // would never return and the controller would never get the
            // bus, failing every write with "bus not connected".
            if me.bmtp_on(&cfg) && !cfg.hardware.bus_enabled {
                me.run_mcu(&rx);
                continue;
            }
            if !cfg.hardware.bus_enabled {
                // Live-battery mode: the vendor app owns the UART.
                match rx.recv_timeout(Duration::from_secs(cfg.hardware.poll_interval_secs.max(1))) {
                    Ok(Cmd::WalkSlaves(_)) => {
                        me.telem.add_event(
                            "warn",
                            "hermes",
                            "slave walk refused: bus disabled (vendor app owns the UART)",
                        );
                    }
                    Err(_) => {}
                }
                continue;
            }

            // Open all configured inverter ports (A/B/C) when set; else the
            // single serial_port. Index 0 is the primary for telemetry.
            let port_list: Vec<String> = if cfg.hardware.inverter_ports.is_empty() {
                vec![cfg.hardware.serial_port.clone()]
            } else {
                cfg.hardware.inverter_ports.clone()
            };
            // A node can exist and still be a ghost (the CH9344 kept both
            // USB0-3 and USB4-7 after a re-plug), so each port is checked with
            // a Modbus read. The check KEEPS the handle it opened: a
            // second open() of the same CH9344 node while the first fd is still
            // alive wedges the port (driver saw timeouts on ports that answer
            // to an external probe), so probing and using must share one fd.
            //
            // The probe must obey the same framing rules as every other
            // request: a one-register read is refused client-side (7-byte
            // request vs the inverter's 8-byte framing) and 0x1012 is the
            // MCU's Bmtp command, not a Modbus register. Read the setpoint
            // block the controller actually uses instead (FC03 0x0FD8 x6,
            // the block whose live reliability control.rs relies on). ANY
            // Modbus answer means a slave is listening - even an exception,
            // which a ghost node never produces - so keep the fd.
            let mut opened: Vec<SerialPort> = Vec::new();
            let mut dead: Vec<String> = Vec::new();
            for path in &port_list {
                match me.probe_port(path, &cfg) {
                    Ok(port) => opened.push(port),
                    Err(why) => {
                        // Say why: open failure and a silent read look the
                        // same in the summary line.
                        me.telem
                            .add_event("warn", "hermes", format!("probe {path}: {why}"));
                        dead.push(path.clone());
                    }
                }
            }
            if !dead.is_empty() {
                me.telem.add_event(
                    "warn",
                    "hermes",
                    format!("silent serial nodes ignored: {}", dead.join(", ")),
                );
            }
            if opened.is_empty() {
                // No inverter port answered this pass. Wait and retry - the
                // ports may be busy with the vendor app, or slow to enumerate
                // after a re-plug.
                //
                // The MCU must NOT be run on this thread: run_mcu() loops
                // until mcu_protocol is cleared, so taking the poll thread
                // there permanently starved the inverter bus and every write
                // failed with "bus not connected". It gets its own thread the
                // first time it is wanted (see `mcu_thread_started`).
                Poller::ensure_mcu_thread(me);
                // All ports dead while the bank should be awake: the
                // inverters went silent at the serial level. One switch
                // power-cycle gets them back (seen live: 10 minutes of
                // silence until a manual toggle); skipped while asleep and
                // rate-limited inside the controller.
                let since = silent_since.get_or_insert_with(std::time::Instant::now);
                if !me.sleep.sleeping()
                    && since.elapsed() >= SILENT_CYCLE_AFTER
                    && last_cycle.is_none_or(|t| t.elapsed() >= SILENT_CYCLE_EVERY)
                {
                    last_cycle = Some(std::time::Instant::now());
                    if me.sleep.power_cycle() {
                        silent_since = Some(std::time::Instant::now());
                    }
                }
                std::thread::sleep(Duration::from_secs(30));
                continue;
            }
            silent_since = None;
            Poller::ensure_mcu_thread(me);
            me.telem.add_event(
                "info",
                "hermes",
                format!("serial connected {} port(s)", opened.len()),
            );
            me.bus.attach_all(opened);
            if me.bmtp_on(&cfg) {
                me.poll_mcu_tick(&rx);
            }
            if let Err(e) = me.poll_loop(&rx, dead) {
                me.telem
                    .add_event("warn", "hermes", format!("serial lost: {e} (reconnecting)"));
            }
            me.bus.detach();
        }
    }

    /// One MCU/Bmtp snapshot over the persistent client (service mode,
    /// where the bus is enabled as well). Reconnects when the port or baud
    /// changes or the device goes away.
    fn poll_mcu_tick(&self, rx: &std::sync::mpsc::Receiver<Cmd>) {
        let cfg = self.cfg.get();
        let mut guard = self.mcu.lock().unwrap();
        // Drop any client whose port/baud no longer matches the config.
        if guard
            .as_ref()
            .is_some_and(|c| c.path() != cfg.hardware.mcu_port || c.baud() != cfg.hardware.mcu_baud)
        {
            *guard = None;
        }
        if guard.is_none() {
            self.open_mcu(&mut guard);
        }
        self.poll_mcu();
        let mut give_up = false;
        {
            if let Some(client) = guard.as_mut() {
                match mcu_proto::read_snapshot_strict(client) {
                    Ok(snap) => {
                        if let Some(e) = snap.errors.first() {
                            self.telem.add_event("warn", "mcu", format!("poll: {e}"));
                        }
                        self.publish_snapshot(&snap);
                    }
                    Err(e) => {
                        // Port gone (USB reset, unplug): drop it, reopen on
                        // the next tick, and shorten this tick so a dead
                        // MCU never stalls the bus for long.
                        *guard = None;
                        self.telem
                            .add_event("warn", "mcu", format!("poll: {e} (reopening)"));
                        give_up = true;
                    }
                }
            }
        }
        drop(guard);
        if give_up {
            return;
        }
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Cmd::WalkSlaves(ids) => self.do_walk(&ids),
            }
        }
    }

    /// Start the MCU poll loop on its own thread, once.
    ///
    /// `run_mcu` blocks for the life of the process (it only returns when
    /// `mcu_protocol` is cleared), so it must never be called on the bus
    /// thread: doing so starved every inverter write with "bus not connected".
    /// The thread is not joined; it ends with the process, like the bus thread.
    fn ensure_mcu_thread(this: &Arc<Poller>) {
        if !this.bmtp_on(&this.cfg.get()) {
            return;
        }
        if this
            .mcu_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        // The MCU loop ignores the command channel; hand it a dead receiver so
        // the bus thread keeps ownership of the real one.
        let (_tx, dead_rx) = std::sync::mpsc::channel();
        let me: Arc<Poller> = Arc::clone(this);
        let flag = Arc::clone(&me);
        if std::thread::Builder::new()
            .name("mcu".into())
            .spawn(move || me.run_mcu(&dead_rx))
            .is_err()
        {
            // No thread: allow a later attempt rather than latching the flag.
            flag.mcu_started
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// (Re)open the MCU client, recording one event per failure.
    fn open_mcu(&self, guard: &mut std::sync::MutexGuard<'_, Option<crate::mcu_proto::Client>>) {
        let cfg = self.cfg.get();
        let timeout = Duration::from_millis(cfg.hardware.mcu_timeout_ms.max(100));
        match crate::mcu_proto::Client::open(&cfg.hardware.mcu_port, cfg.hardware.mcu_baud, timeout)
        {
            Ok(c) => {
                self.telem.add_event(
                    "info",
                    "mcu",
                    format!("MCU connected {} (read-only Bmtp)", cfg.hardware.mcu_port),
                );
                **guard = Some(c);
            }
            Err(e) => {
                self.telem.add_event(
                    "warn",
                    "mcu",
                    format!("open {}: {e}", cfg.hardware.mcu_port),
                );
            }
        }
    }

    /// Bmtp polling is wanted and `mcu_port` can carry it. On the kernel
    /// module's own node it cannot (`mcu_proto::is_mcu_driver_node`): there
    /// `mcu_protocol` counts as off, which also keeps the gate fd held.
    fn bmtp_on(&self, cfg: &crate::config::Config) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let hw = &cfg.hardware;
        let refused =
            hw.mcu_protocol && mcu_proto::is_mcu_driver_node_in(&hw.mcu_port, &self.sys_dev_char);
        if self.bmtp_refused.swap(refused, SeqCst) != refused && refused {
            self.telem.add_event(
                "warn",
                "mcu",
                format!(
                    "mcu_protocol ignored on {}: {}",
                    hw.mcu_port,
                    mcu_proto::DRIVER_NODE_REFUSAL
                ),
            );
        }
        hw.mcu_protocol && !refused
    }

    fn poll_mcu(&self) {
        let cfg = self.cfg.get();
        let can = self.telem.current().can;
        let water_hold = can.water_hold();
        let bmtp = self.bmtp_on(&cfg);
        // Water switch-off must reach the MCU even when `inverter_switches` is
        // false: the kernel drops `inverter_*` stores with success return
        // unless `sport->users > 0`. Hold `/dev/mcu1` open for the whole water
        // hold (persistent fd, never per-write opens) — including when Bmtp
        // runs on a separate tty (`bmtp_on` is only true when `mcu_port` is NOT
        // the `mcu_driver` node, so opening `/dev/mcu1` never collides with Bmtp).
        let water_gate_port = if bmtp {
            "/dev/mcu1".to_string()
        } else {
            cfg.hardware.mcu_port.clone()
        };
        let want_gate = cfg.hardware.inverter_switches
            || (water_hold && std::path::Path::new(&water_gate_port).exists());
        if want_gate && (!bmtp || water_hold) {
            let base = std::path::Path::new(&cfg.hardware.mcu_sysfs);
            let mut gate = self.mcu_gate.lock().unwrap();
            if !base.is_dir() {
                *gate = None;
            } else if gate.is_none() {
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&water_gate_port)
                {
                    Ok(f) => *gate = Some(f),
                    Err(e) => {
                        if !water_hold || cfg.hardware.inverter_switches {
                            self.telem.add_event(
                                "warn",
                                "mcu",
                                format!("gate open {}: {e}", cfg.hardware.mcu_port),
                            );
                        }
                    }
                }
            }
        } else {
            self.mcu_gate.lock().unwrap().take();
        }
        // Read the static identification nodes once, then only the live
        // signals every tick (they never change; `temperature` is the
        // firmware's -999 sentinel here). Keeps the version/temperature out
        // of the every-few-seconds path.
        let full = !self
            .mcu_full_read
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        let mut m = mcu::read_mcu(&cfg.hardware.mcu_sysfs, full);
        // Sleep mode owns the inverter switches: it turns them off (and
        // re-asserts off). Re-asserting them ON here every poll would fight
        // the sleep controller, toggling the inverters on/off continuously —
        // their UART then never settles (read cycles time out), the standby
        // saving is lost, and the battery power telemetry flaps. Yield to
        // sleep while it holds the inverters off.
        // Never re-assert inverter switches ON during any water hold (also
        // pre-alarm wet and before switch-off is verified): that would fight
        // SleepController's switch-off and re-energize a wet cabinet.
        let sleeping = self.telem.current().sleep.sleeping || water_hold;
        if cfg.hardware.inverter_switches && m.present && !sleeping {
            // Keep the three inverter outputs switched on (vendor app does
            // the same). Re-asserted every poll; only writes when a node is
            // not already "1".
            match mcu::assert_inverters_on(&cfg.hardware.mcu_sysfs) {
                Ok(n) => {
                    m.extra.insert("inverter_switches_on".into(), n.to_string());
                    if n < 3 {
                        self.telem.add_event(
                            "warn",
                            "mcu",
                            format!("inverter switches: only {n}/3 on"),
                        );
                    }
                }
                Err(e) => {
                    self.telem
                        .add_event("warn", "mcu", format!("inverter switches: {e}"));
                }
            }
        }
        self.telem.update(|s| {
            if !full {
                // A light read returns no `extra`; keep the version/temperature
                // read at startup instead of blanking them every tick.
                for (k, v) in &s.mcu.extra {
                    m.extra.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            s.mcu = m;
        });
    }

    /// Read-only MCU/Bmtp poll loop. Opens the MCU device, runs the vendor
    /// app's read-only command set, publishes telemetry, and reconnects on
    /// loss. Never sends a write command.
    fn run_mcu(&self, rx: &std::sync::mpsc::Receiver<Cmd>) {
        let mut announced_online = false;
        let mut last_error = String::new();
        loop {
            let cfg = self.cfg.get();
            if !self.bmtp_on(&cfg) {
                return;
            }
            let timeout = Duration::from_millis(cfg.hardware.mcu_timeout_ms.max(100));
            match mcu_proto::Client::open(&cfg.hardware.mcu_port, cfg.hardware.mcu_baud, timeout) {
                Ok(mut client) => {
                    self.telem.add_event(
                        "info",
                        "mcu",
                        format!("MCU connected {} (read-only Bmtp)", cfg.hardware.mcu_port),
                    );
                    // Send the sidecar control writes immediately — the sidecar
                    // only answers for a short window after boot, so if enabled
                    // this must fire at once, then on every poll, to keep the
                    // EV gun enabled (see docs/EV_PROTOCOL.md).
                    if cfg.hardware.mcu_control && !self.telem.current().can.water_hold() {
                        match client.control_burst() {
                            Ok(()) => self.telem.add_event(
                                "info",
                                "mcu",
                                "sent sidecar control burst (0xFF11/0x0008/0x0006)",
                            ),
                            Err(e) => {
                                self.telem
                                    .add_event("warn", "mcu", format!("control burst: {e}"))
                            }
                        }
                    }
                    loop {
                        self.poll_mcu();
                        if cfg.hardware.mcu_control && !self.telem.current().can.water_hold() {
                            let _ = client.control_burst();
                        }
                        let snap = mcu_proto::read_snapshot(&mut client, true);
                        if snap.responses > 0 && !announced_online {
                            announced_online = true;
                            self.telem.add_event(
                                "info",
                                "mcu",
                                format!(
                                    "MCU telemetry online: {} responses, {} inverters",
                                    snap.responses,
                                    snap.inverters.len()
                                ),
                            );
                        }
                        if let Some(e) = snap.errors.first() {
                            if *e != last_error {
                                last_error = e.clone();
                                self.telem.add_event("warn", "mcu", format!("poll: {e}"));
                            }
                        }
                        self.publish_snapshot(&snap);

                        match rx.recv_timeout(Duration::from_secs(
                            self.cfg.get().hardware.poll_interval_secs.max(1),
                        )) {
                            Ok(Cmd::WalkSlaves(_)) => self.telem.add_event(
                                "warn",
                                "mcu",
                                "slave walk unavailable in MCU/Bmtp mode",
                            ),
                            Err(_) => {}
                        }
                        let now = self.cfg.get();
                        if !now.hardware.mcu_protocol
                            || now.hardware.mcu_port != cfg.hardware.mcu_port
                            || now.hardware.mcu_baud != cfg.hardware.mcu_baud
                        {
                            break; // re-open / stop
                        }
                    }
                    self.telem
                        .add_event("warn", "mcu", "MCU poll loop exited; reconnecting");
                }
                Err(e) => {
                    self.telem.add_event(
                        "warn",
                        "mcu",
                        format!("open {}: {e} (retrying in 5s)", cfg.hardware.mcu_port),
                    );
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    }

    fn publish_snapshot(&self, snap: &mcu_proto::Snapshot) {
        self.telem.update(|s| {
            s.raw.retain(|k, _| !k.starts_with("mcu:"));
            s.faults.retain(|f| !f.starts_with("mcu:"));
            for (k, v) in &snap.raw {
                s.raw.insert(k.clone(), v.clone());
            }
            for (k, v) in &snap.registers {
                s.raw.insert(k.clone(), v.clone());
            }
            if let Some(p) = &snap.powers {
                s.battery.power_w = p.battery_w as f64;
                s.pv.power_w = p.pv_w as f64;
                s.mcu.extra.insert("ev_power_w".into(), p.ev_w.to_string());
                s.mcu.extra.insert(
                    "grid_ct_valid".into(),
                    if p.grid_valid { "1" } else { "0" }.into(),
                );
                // The grid reading is the meter's authority. The MCU only
                // answers it (its CT/lin registers) when it actually sees the
                // meter; when grid_valid is false the MCU's grid_w is a
                // meaningless zero. Writing it here would pin the grid view
                // at 0 AND refresh its source/timestamp, so the meter could
                // never reclaim it (live 2026-12-09: all-zero grid/pv/load
                // through a night's EV charge). Claim grid only when valid;
                // otherwise let the B-sensor meter keep publishing it.
                if p.grid_valid {
                    s.grid.net_w = p.grid_w as f64;
                    s.grid.import_w = p.grid_w.max(0) as f64;
                    s.grid.export_w = (-p.grid_w).max(0) as f64;
                    s.grid.source = "mcu".into();
                    s.grid.updated_at = crate::telemetry::now_unix();
                    s.load.net_w = p.load_w as f64;
                    s.load.derived = false; // direct inverter reading
                }
            }
            if let Some(b) = &snap.battery {
                s.battery.soc_percent = b.soc_percent as f64;
                s.battery.voltage_v = b.total_voltage_mv as f64 / 1000.0;
                s.battery.current_a = b.current_ma as f64 / 1000.0;
                s.battery.remaining_wh = b.current_charge_wh as f64;
                s.battery.capacity_wh = b.full_charge_wh as f64;
                s.battery.modules = b.total_number as u32;
                if let Some(t) = mcu_proto::TotalBattery::temp_c(b.max_cell_temp_raw) {
                    s.battery.temp_c = t;
                }
                s.mcu
                    .extra
                    .insert("cell_mv_min".into(), b.min_cell_voltage_mv.to_string());
                s.mcu
                    .extra
                    .insert("cell_mv_max".into(), b.max_cell_voltage_mv.to_string());
            }
            if !snap.battery_info.is_empty() {
                if snap.battery.is_none() {
                    let n = snap.battery_info.len() as f64;
                    s.battery.soc_percent = snap
                        .battery_info
                        .iter()
                        .map(|b| b.soc_percent as f64)
                        .sum::<f64>()
                        / n;
                    s.battery.voltage_v = snap
                        .battery_info
                        .iter()
                        .map(|b| b.voltage_mv as f64)
                        .sum::<f64>()
                        / n
                        / 1000.0;
                    s.battery.current_a = snap
                        .battery_info
                        .iter()
                        .map(|b| b.current_ma as f64)
                        .sum::<f64>()
                        / 1000.0;
                }
                s.battery.modules = snap.battery_info.len() as u32;
                for b in &snap.battery_info {
                    s.mcu.extra.insert(
                        format!("battery_{}_soc", b.index),
                        b.soc_percent.to_string(),
                    );
                    s.mcu
                        .extra
                        .insert(format!("battery_{}_mv", b.index), b.voltage_mv.to_string());
                    s.mcu.extra.insert(
                        format!("battery_{}_temp", b.index),
                        mcu_proto::TotalBattery::temp_c(b.cell_a_temp_raw)
                            .map(|t| format!("{t:.1}"))
                            .unwrap_or_else(|| b.cell_a_temp_raw.to_string()),
                    );
                }
            }
            if let Some(ge) = &snap.global_err {
                for (i, e) in ge.inverter.iter().enumerate() {
                    if *e != 0 {
                        s.faults.push(format!("mcu:inverter{i}:0x{e:04x}"));
                    }
                }
                for (name, e) in [
                    ("ev_gun", ge.ev_gun),
                    ("mppt", ge.mppt),
                    ("case_accs", ge.case_accs),
                    ("battery", ge.battery),
                    ("system_overload", ge.system_overload),
                    ("comm", ge.comm),
                ] {
                    if e != 0 {
                        s.faults.push(format!("mcu:{name}:0x{e:04x}"));
                    }
                }
            }
            if !snap.inverters.is_empty() {
                let mut list = Vec::new();
                for i in &snap.inverters {
                    let faults: Vec<String> = i
                        .errors
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| **e != 0)
                        .map(|(n, e)| format!("err{n}=0x{e:04x}"))
                        .collect();
                    s.mcu
                        .extra
                        .insert(format!("inverter_{}_model", i.index), i.model.clone());
                    s.mcu
                        .extra
                        .insert(format!("inverter_{}_version", i.index), i.version.clone());
                    s.mcu.extra.insert(
                        format!("inverter_{}_fan", i.index),
                        i.fan_status.to_string(),
                    );
                    list.push(InverterState {
                        index: i.index as u32,
                        running: i.status != 0,
                        mode: format!("mcu status {}", i.status),
                        faults,
                        fan_raw: Some(i.fan_status),
                        ..Default::default()
                    });
                }
                s.inverters = list;
            }
            if let Some(m) = &snap.mcu_info {
                s.mcu.extra.insert("protocol_model".into(), m.model.clone());
                s.mcu
                    .extra
                    .insert("protocol_version".into(), m.version.clone());
                s.mcu
                    .extra
                    .insert("protocol_barcode".into(), m.barcode.clone());
            }
            if let Some(n) = snap.case_total {
                s.mcu.extra.insert("case_total".into(), n.to_string());
            }
            if let Some(n) = snap.global_load {
                s.mcu.extra.insert("global_load".into(), n.to_string());
            }
            if let Some(n) = snap.system_status {
                s.mcu.extra.insert("system_status".into(), n.to_string());
            }
            if let Some(v) = &snap.hw_version {
                s.mcu.extra.insert("hw_version".into(), v.clone());
            }
            if let Some(l) = &snap.lin_mode {
                s.mcu.extra.insert(
                    "lin_mode".into(),
                    format!("{},{},{},{}", l.lin[0], l.lin[1], l.lin[2], l.mode),
                );
            }
            if let Some(m) = &snap.mppt_status {
                s.mcu.extra.insert(
                    "mppt_status".into(),
                    format!(
                        "{};0x{:04x},0x{:04x},0x{:04x}",
                        m.status, m.errors[0], m.errors[1], m.errors[2]
                    ),
                );
            }
            if let Some(ev) = &snap.ev_gun {
                s.mcu.extra.insert(
                    "ev_operating_status".into(),
                    ev.operating_status.to_string(),
                );
                s.mcu
                    .extra
                    .insert("ev_error".into(), format!("0x{:04x}", ev.error));
            }
        });
    }

    /// Open one inverter port and check that a Modbus slave answers on it.
    /// The handle that was probed is the one returned (see the note on the
    /// CH9344 in `run`); a port that stays silent is closed again.
    ///
    /// The probe is family-agnostic and retries each family: HiSolar setpoint
    /// (`0x0FD8` x6) and telemetry (`0x0FA0` x2) windows are interleaved with
    /// BST `0xFE06` probes (configured slave, then Store slave `0xFF`) rather
    /// than spending one HiSolar shot and two BST-only fallbacks. A HiSolar
    /// inverter never answers `0xFE06`, so the old sequence turned any single
    /// lost/slow first frame after `open()` into a false "silent port" (live:
    /// whichever port sat at `inverter_ports[0]` failed 48 of 54 startups on
    /// one 3-channel unit while indices 1/2 never failed, and the `USB0`
    /// channel was mislabelled unpopulated). Any Modbus answer — including
    /// an exception, which a ghost node never produces — means a real slave
    /// is listening. Per-probe timeout is bounded (300..500 ms) and the
    /// initial post-open settle precedes a quiet-settled read, so a truly
    /// silent port still fails faster than three 1500 ms timeouts (limiting
    /// how long 30 s re-probes hold up `poll_loop`).
    fn probe_port(&self, path: &str, cfg: &crate::config::Config) -> Result<SerialPort, String> {
        let mut port =
            SerialPort::open(path, cfg.hardware.serial_baud).map_err(|e| e.to_string())?;
        // Let the freshly opened CH9344 channel settle before the first TX.
        std::thread::sleep(Duration::from_millis(60));
        let timeout = Duration::from_millis(cfg.control.inverter_timeout_ms.clamp(300, 500));
        let slave = cfg.hardware.inverter_slave_id;
        // (slave, addr, count): alternate HiSolar and BST probes with 3
        // HiSolar attempts (two windows) and BST on configured slave + 0xFF.
        let probes = [
            (slave, 0x0FD8u16, 6u16),
            (slave, regs::BST_BLOCK_ADDR, 2u16),
            (slave, regs::HS_BLOCK_ADDR, 2u16),
            (0xFF, regs::BST_BLOCK_ADDR, 2u16),
            (slave, 0x0FD8u16, 6u16),
        ];
        let mut last_err = String::new();
        for (sl, addr, count) in probes {
            match crate::modbus::read_registers_quiet(
                &mut port,
                crate::modbus::FC_READ_HOLDING,
                sl,
                addr,
                count,
                timeout,
            ) {
                Ok(_) => return Ok(port),
                Err(crate::modbus::ModbusError::Exception(_)) => {
                    self.telem.add_event(
                        "info",
                        "hermes",
                        format!("probe {path}: slave answered with an exception"),
                    );
                    return Ok(port);
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(format!("opened, {last_err}"))
    }

    /// Ports that were silent when the bus was attached are tried again here.
    /// An inverter that is switched off (sleep) does not answer Modbus, so a
    /// driver started while the unit sleeps may find only some of the ports;
    /// without this the missing inverters stayed off the bus until the next
    /// restart and every setpoint reached only the ones found at start.
    fn poll_loop(
        &self,
        rx: &std::sync::mpsc::Receiver<Cmd>,
        mut silent: Vec<String>,
    ) -> Result<(), String> {
        let interval = Duration::from_secs(self.cfg.get().hardware.poll_interval_secs.max(1));
        let mut next_reprobe = std::time::Instant::now() + REPROBE_INTERVAL;
        let mut last_full_sweep = std::time::Instant::now() - Duration::from_secs(60);
        // Initial silent paths were already logged by run(); report ongoing
        // re-probe failures at most every 10 min so a persistently silent
        // port is not invisible in the logs.
        let mut last_silent_report = std::time::Instant::now();
        loop {
            if !silent.is_empty() && std::time::Instant::now() >= next_reprobe {
                next_reprobe = std::time::Instant::now() + REPROBE_INTERVAL;
                let cfg = self.cfg.get();
                let mut still_errs: Vec<String> = Vec::new();
                silent.retain(|path| match self.probe_port(path, &cfg) {
                    Ok(port) => {
                        let n = self.bus.attach_more(port);
                        self.telem.add_event(
                            "info",
                            "hermes",
                            format!("serial {path} answers now: attached, {n} port(s)"),
                        );
                        false
                    }
                    Err(e) => {
                        still_errs.push(format!("{path}: {e}"));
                        true
                    }
                });
                if !still_errs.is_empty()
                    && last_silent_report.elapsed() >= Duration::from_secs(600)
                {
                    last_silent_report = std::time::Instant::now();
                    self.telem.add_event(
                        "warn",
                        "hermes",
                        format!(
                            "{} silent port(s) still unanswered after re-probes: {}",
                            still_errs.len(),
                            still_errs
                                .iter()
                                .take(3)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("; ")
                        ),
                    );
                }
            }
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::WalkSlaves(ids) => self.do_walk(&ids),
                }
            }
            self.poll_mcu();
            // [gridrewards] seam: while a fast-FCR window is active, keep the
            // RS485 bus mostly free for setpoint writes — read only the mHz
            // frequency register each fast tick and run a full sweep at most
            // every 30 s so temperatures/fan/raw blocks stay fresh.
            let gr = self.telem.current().gridrewards;
            let fast_only = gr.fast_active && last_full_sweep.elapsed() < Duration::from_secs(30);
            // A transient read failure must NOT tear down the bus (that would
            // drop the controller's access for 30 s and stall writes). Log it
            // and keep the ports attached; retry next tick.
            match self.read_once(fast_only) {
                Ok(()) => {
                    if !fast_only {
                        last_full_sweep = std::time::Instant::now();
                    }
                }
                Err(e) => {
                    self.telem
                        .add_event("warn", "hermes", format!("read cycle: {e}"));
                }
            }
            if gr.fast_active {
                std::thread::sleep(Duration::from_millis(gr.fast_tick_ms.clamp(250, 5000)));
            } else {
                std::thread::sleep(interval);
            }
        }
    }

    /// One read cycle: HiSolar slow/full block 0x0FA0 x43 and fast/power
    /// block 0x0FAF x18 (regs.rs; recovered from the vendor binary).
    /// Field mapping is unvalidated, so named telemetry fields are only
    /// filled when hardware.map_unvalidated is set (bench); otherwise the
    /// raw windows are exposed as-is.
    fn read_once(&self, fast_only: bool) -> Result<(), String> {
        let cfg = self.cfg.get();
        let cfg_fam = cfg.hardware.inverter_family.as_str();
        if cfg_fam == "bst" {
            return self.read_once_bst();
        }
        if cfg_fam != "auto" {
            if fast_only {
                return self.read_freq_only_hisolar();
            }
            return self.read_once_hisolar();
        }
        // Auto: one probe at startup (reads only), then sticky for the
        // process lifetime — the inverter dialect cannot change while the
        // box runs. A silent bus afterwards errors the cycle like any
        // other read failure; a restart probes again.
        // Copy out of the mutex before matching: matching directly on the
        // guard keeps it alive across the arms, and caching a successful
        // probe below would re-lock the same non-reentrant mutex forever.
        let cached_family = *self.family.lock().unwrap();
        let fam = match cached_family {
            Some(f) => f,
            None => match self.probe_family() {
                Some(f) => {
                    self.telem.add_event(
                        "info",
                        "hermes",
                        format!("inverter family detected: {f} (auto-probe)"),
                    );
                    self.telem.update(|s| s.inverter_family = f.to_string());
                    *self.family.lock().unwrap() = Some(f);
                    f
                }
                None => {
                    self.telem.update(|s| s.inverter_family = String::new());
                    return Err("inverter family auto-probe: neither hisolar (0x0FA0 slave 1) nor bst (0xFE06 slave 255) answered".into());
                }
            },
        };
        if fam == "bst" {
            self.read_once_bst()
        } else if fast_only {
            self.read_freq_only_hisolar()
        } else {
            self.read_once_hisolar()
        }
    }

    /// Lightweight balancing-frequency read (`0x0FB2` ×1 per inverter) used
    /// during fast-FCR windows to leave the RS485 bus free for FC16 writes.
    fn read_freq_only_hisolar(&self) -> Result<(), String> {
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let timeout = Duration::from_millis(cfg.control.inverter_timeout_ms.clamp(200, 1500));
        let (reads, errs) =
            self.bus
                .read_all_inverters(slave, (regs::HS_BALANCING_FREQ_REG, 1), (0, 0), timeout);
        if reads.is_empty() {
            let e = errs
                .first()
                .map(|(i, e)| format!("inverter {i}: {e}"))
                .unwrap_or_else(|| "no inverter ports".into());
            return Err(format!("hisolar freq: {e}"));
        }
        self.telem.update(|s| {
            for (i, (hex, _)) in reads.iter().enumerate() {
                let b = hex_to_bytes(hex);
                if b.len() < 2 || i >= s.inverters.len() {
                    continue;
                }
                let hz = u16::from_be_bytes([b[0], b[1]]) as f64 / 1000.0;
                s.inverters[i].balancing_freq_hz = hz;
            }
        });
        Ok(())
    }

    /// One probe per dialect, reads only: HiSolar answers FC03 0x0FA0 on
    /// slave 1, BST answers FC03 0xFE06 on slave 255. Two registers, not
    /// one (a one-register FC03 is refused client-side, see do_walk).
    fn probe_family(&self) -> Option<&'static str> {
        let t = Duration::from_millis(self.cfg.get().control.inverter_timeout_ms.max(600));
        if self.bus.read_holding(1, regs::HS_BLOCK_ADDR, 2, t).is_ok() {
            return Some("hisolar");
        }
        if self
            .bus
            .read_holding(0xFF, regs::BST_BLOCK_ADDR, 2, t)
            .is_ok()
        {
            return Some("bst");
        }
        None
    }

    fn read_once_hisolar(&self) -> Result<(), String> {
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let timeout = Duration::from_millis(2000);
        let (reads, errs) = self.bus.read_all_inverters(
            slave,
            (regs::HS_BLOCK_ADDR, regs::HS_BLOCK_COUNT),
            (regs::HS_FAST_ADDR, regs::HS_FAST_COUNT),
            timeout,
        );
        if reads.is_empty() {
            let e = errs
                .first()
                .map(|(i, e)| format!("inverter {i}: {e}"))
                .unwrap_or_else(|| "no inverter ports".into());
            return Err(format!("hisolar blocks: {e}"));
        }
        let map = cfg.hardware.map_unvalidated;
        self.telem.update(|s| {
            s.raw
                .retain(|k, _| !k.starts_with("0x0fa0") && !k.starts_with("0x0faf"));
            // KeepOn = hermes RetrieveOutputToLine: u16 W at reg 0x0FBF of
            // the 0x0FA0 block (byte 0x3E), summed over all inverters.
            // Mapping recovered from the vendor binary's parsePowerFromCache
            // + inverter HAL getters; confirmed live (0 W idle, register
            // flagged >0 by the vendor parser exactly when non-zero).
            s.keepon_w = reads
                .iter()
                .map(|(slow_hex, _)| line_out_w(&hex_to_bytes(slow_hex)))
                .sum();
            for (i, (slow_hex, fast_hex)) in reads.iter().enumerate() {
                let tag = if reads.len() > 1 {
                    format!(":inv{i}")
                } else {
                    String::new()
                };
                s.raw.insert(
                    format!("{:#06x}{tag}", regs::HS_BLOCK_ADDR),
                    slow_hex.clone(),
                );
                if !fast_hex.is_empty() {
                    s.raw.insert(
                        format!("{:#06x}{tag}", regs::HS_FAST_ADDR),
                        fast_hex.clone(),
                    );
                }
                if i == 0 {
                    // Primary drives the named telemetry fields.
                    if map {
                        let bytes = hex_to_bytes(slow_hex);
                        let parsed = parse_inverter_block(&bytes);
                        apply_block(s, &parsed);
                    }
                }
            }
            // Each inverter reports its own share: the battery power it
            // moves (0x0FB6, + = charge) and its grid frequency (0x0FBD),
            // both confirmed on real hardware (docs/REGISTERS.md), so they
            // are read like the line output above. The temperature value's
            // scale is not confirmed and stays behind `map_unvalidated`.
            s.inverters = reads
                .iter()
                .enumerate()
                .map(|(i, (slow_hex, _))| {
                    let m = parse_inverter_block(&hex_to_bytes(slow_hex));
                    crate::telemetry::InverterState {
                        index: i as u32,
                        running: true,
                        power_w: m.battery_w,
                        frequency_hz: m.grid_freq,
                        balancing_freq_hz: m.balancing_freq_hz,
                        dc_temp_c: if map { m.dc_temp } else { 0.0 },
                        fan_raw: m.fan_raw,
                        ..Default::default()
                    }
                })
                .collect();
        });
        Ok(())
    }

    /// BST read cycle: FC03 0xFE06 x24 raw (regs.rs; recovered from the
    /// vendor binary's inverters/bst package). The field decode inside the
    /// block is not mapped yet, so this exposes the raw windows and marks
    /// the inverters running without named power fields; the steering
    /// surface (setpoint 0xFE1D) lives in control.rs, and the grid/power
    /// truth on a Store comes from the battery CAN until the block (or the
    /// BST AC unit at 0xDF58/0xDF5A) is decoded against live dumps.
    fn read_once_bst(&self) -> Result<(), String> {
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let timeout = Duration::from_millis(2000);
        let (reads, errs) = self.bus.read_all_inverters(
            slave,
            (regs::BST_BLOCK_ADDR, regs::BST_BLOCK_COUNT),
            (0, 0),
            timeout,
        );
        if reads.is_empty() {
            let e = errs
                .first()
                .map(|(i, e)| format!("inverter {i}: {e}"))
                .unwrap_or_else(|| "no inverter ports".into());
            return Err(format!("bst block: {e}"));
        }
        self.telem.update(|s| {
            s.raw.retain(|k, _| !k.starts_with("0xfe06"));
            let mut invs: Vec<InverterState> = Vec::new();
            for (i, (block_hex, _)) in reads.iter().enumerate() {
                let tag = if reads.len() > 1 {
                    format!(":inv{i}")
                } else {
                    String::new()
                };
                s.raw.insert(
                    format!("{:#06x}{tag}", regs::BST_BLOCK_ADDR),
                    block_hex.clone(),
                );
                let v = parse_bst_block(&hex_to_bytes(block_hex));
                // A block that answers means the inverter is up; named power
                // fields are left at 0 until a measured (vs commanded) register
                // is confirmed on hardware — the pack truth is the CAN BMS.
                invs.push(InverterState {
                    index: i as u32,
                    running: true,
                    frequency_hz: v.frequency_hz,
                    // BST's 0xFE13 is also what the vendor's balancing path reads.
                    balancing_freq_hz: v.frequency_hz,
                    voltage_v: v.voltage_v,
                    ..Default::default()
                });
            }
            s.inverters = invs;
        });
        Ok(())
    }

    fn do_walk(&self, ids: &[u8]) {
        self.telem
            .add_event("info", "hermes", format!("slave walk: {} ids", ids.len()));
        let mut lines = Vec::new();
        for &id in ids {
            // Two registers, not one: a one-register FC03 is refused
            // client-side (7-byte request vs the inverter's 8-byte framing).
            let r = self.bus.read_holding(
                id,
                regs::HS_BLOCK_ADDR,
                2,
                Duration::from_millis(self.cfg.get().control.inverter_timeout_ms.max(400)),
            );
            match r {
                Ok(_) => lines.push(format!("{id}: ok")),
                Err(e) => lines.push(format!("{id}: {e}")),
            }
        }
        let summary = lines.join("; ");
        self.telem.update(|s| {
            s.raw.insert("slave_walk".into(), summary.clone());
        });
        self.telem
            .add_event("info", "hermes", format!("slave walk done: {summary}"));
    }
}

#[allow(dead_code)]
fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) struct ParsedBlock {
    pub setpoint_w: f64,
    pub battery_w: f64,
    pub grid_freq: f64,
    /// Grid frequency in mHz from `0x0FB2` (byte 0x24, ×0.001 Hz), the
    /// register the vendor's balancing path uses (`regs::hs_field`).
    pub balancing_freq_hz: f64,
    pub dc_temp: f64,
    /// Fan status, register 0x0FC9 low byte (block byte 0x53): 0 = stopped,
    /// 1 = running. The vendor `parseSlowFromCache` copies exactly this byte
    /// into the inverter's FanStatus (served as "Fans Pack 0N" in the app).
    pub fan_raw: Option<u8>,
}

/// Map the HiSolar 0x0FA0 block onto state fields. Offsets and names are
/// validated against the vendor binary (parsePowerFromCache at +0x14..0x3c
/// of the power struct) and live charge experiments on PC1-BAK15-HS10:
///   0x0FB1 (0x22) setpoint echo (tracks written 0x0FD8),
///   0x0FB4 (0x28) battery V x10, 0x0FB5 (0x2A) battery A x10 (+charge),
///   0x0FB6 (0x2C) battery W (+charge; vendor negates internally),
///   0x0FBD (0x3A) grid Hz x100, 0x0FBF (0x3E) line out W (see keepon_w),
///   0x0FBE (0x3C) temperature-ish value, scale TODO(validate),
///   0x0FC9 (0x53, low byte) fan status (vendor parseSlowFromCache,
///   v2.36.8: `ldrb [buf,#0x53]` -> FanStatus; 0 stop, 1 running).
/// Grid/PV power is NOT in this block on this model: grid comes from the
/// b-sensor (meter.rs), PV from MPPT hardware not present here.
pub(crate) fn parse_inverter_block(b: &[u8]) -> ParsedBlock {
    let u16be = |off: usize| -> f64 {
        if off + 2 > b.len() {
            return 0.0;
        }
        u16::from_be_bytes([b[off], b[off + 1]]) as f64
    };
    let s16be = |off: usize| -> f64 {
        if off + 2 > b.len() {
            return 0.0;
        }
        i16::from_be_bytes([b[off], b[off + 1]]) as f64
    };
    ParsedBlock {
        setpoint_w: u16be(0x22),
        battery_w: s16be(0x2C),
        grid_freq: u16be(0x3A) / 100.0,
        balancing_freq_hz: u16be(regs::hs_field::BALANCING_FREQ) / 1000.0,
        dc_temp: s16be(0x3C), // TODO(validate scale)
        fan_raw: b.get(0x53).copied(),
    }
}

fn apply_block(s: &mut crate::telemetry::State, m: &ParsedBlock) {
    s.battery.power_w = m.battery_w;
    if s.inverters.is_empty() {
        s.inverters.push(InverterState {
            index: 0,
            ..Default::default()
        });
    }
    s.inverters[0].frequency_hz = m.grid_freq;
    s.inverters[0].balancing_freq_hz = m.balancing_freq_hz;
    s.inverters[0].dc_temp_c = m.dc_temp;
    s.inverters[0].fan_raw = m.fan_raw;
    s.inverters[0].running = m.setpoint_w > 1.0 || m.battery_w.abs() > 1.0;
}

pub(crate) struct BstParsed {
    pub frequency_hz: f64,
    pub voltage_v: f64,
}

/// Decode the confirmed BST `0xFE06` telemetry fields (live Store captures,
/// 2026-12-14). Only the frequency and phase voltage are mapped as
/// trustworthy measured values; the power registers read close to the
/// commanded setpoint (see `regs::bst_field` notes) and are left unmapped.
pub(crate) fn parse_bst_block(b: &[u8]) -> BstParsed {
    let reg = |idx: usize| -> i16 {
        let off = idx * 2;
        if off + 2 > b.len() {
            return 0;
        }
        i16::from_be_bytes([b[off], b[off + 1]])
    };
    BstParsed {
        frequency_hz: reg(regs::bst_field::GRID_FREQ) as f64 / 100.0,
        voltage_v: reg(regs::bst_field::V_PHASE) as f64 / 10.0,
    }
}

/// Line/backup output power ("KeepOn" channel): u16 W at register 0x0FBF,
/// byte 0x3E of the 0x0FA0 block (vendor `RetrieveOutputToLine`).
pub(crate) fn line_out_w(b: &[u8]) -> f64 {
    if b.len() >= 0x40 {
        u16::from_be_bytes([b[0x3E], b[0x3F]]) as f64
    } else {
        0.0
    }
}

fn hex_to_bytes(h: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for tok in h.split_whitespace() {
        if let Ok(b) = u8::from_str_radix(tok, 16) {
            out.push(b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bst_block_decodes_frequency_and_phase_voltage() {
        // A Store idle block, one port, FC03 0xFE06 x24 (regs.rs bst_field).
        let data = "00020001000100af015500000000000000000000000008ba000413820007fff908be00000000020a0000000000010000";
        let bytes: Vec<u8> = (0..data.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&data[i..i + 2], 16).unwrap())
            .collect();
        let p = parse_bst_block(&bytes);
        // 0xFE11 = 0x08ba = 2234 -> 223.4 V; 0xFE13 = 0x1382 = 4994 -> 49.94 Hz.
        assert!((p.voltage_v - 223.4).abs() < 1e-6, "{}", p.voltage_v);
        assert!((p.frequency_hz - 49.94).abs() < 1e-6, "{}", p.frequency_hz);
    }

    #[test]
    fn inverter_block_gives_each_inverter_its_own_power() {
        // Bytes as read from a discharging inverter: 0x2C = -1772 W,
        // 0x3A = 49.95 Hz.
        let mut b = vec![0u8; 0x56];
        b[0x2C..0x2E].copy_from_slice(&(-1772i16).to_be_bytes());
        b[0x3A..0x3C].copy_from_slice(&4995u16.to_be_bytes());
        let m = parse_inverter_block(&b);
        assert_eq!(m.battery_w, -1772.0);
        assert!((m.grid_freq - 49.95).abs() < 1e-9);
    }

    #[test]
    fn inverter_block_decodes_balancing_frequency_mhz() {
        // 0x0FB2 (byte 0x24) = 50040 -> 50.040 Hz (the vendor balancing input).
        let mut b = vec![0u8; 0x56];
        b[0x24..0x26].copy_from_slice(&50040u16.to_be_bytes());
        let m = parse_inverter_block(&b);
        assert!((m.balancing_freq_hz - 50.04).abs() < 1e-9);
        // A short block without 0x0FB2 leaves it at 0 (unknown).
        assert_eq!(parse_inverter_block(&b[..0x20]).balancing_freq_hz, 0.0);
    }

    #[test]
    fn fan_status_is_register_0fc9_low_byte() {
        // Full 43-register block: 0x0FC9 is byte 0x52..0x54, status in 0x53.
        let mut b = vec![0u8; 0x56];
        b[0x52..0x54].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(parse_inverter_block(&b).fan_raw, Some(1));
        b[0x53] = 0;
        assert_eq!(parse_inverter_block(&b).fan_raw, Some(0));
        // A short read never invents a fan state.
        assert_eq!(parse_inverter_block(&b[..0x53]).fan_raw, None);
    }

    #[test]
    fn line_out_reads_register_0fbf() {
        let mut b = vec![0u8; 0x56];
        b[0x3E..0x40].copy_from_slice(&230u16.to_be_bytes());
        assert_eq!(line_out_w(&b), 230.0);
        assert_eq!(line_out_w(&b[..0x3F]), 0.0); // truncated block
    }

    fn poller_with_cfg(cfg: Arc<ConfigStore>) -> Arc<Poller> {
        let (tx, _rx) = channel();
        let sleep = crate::sleep::SleepController::new_detached(cfg.clone(), TelemStore::new());
        Arc::new(Poller {
            cfg,
            telem: TelemStore::new(),
            bus: Bus::new(),
            sleep,
            cmd_tx: tx,
            mcu: Mutex::new(None),
            mcu_gate: Mutex::new(None),
            sys_dev_char: mcu_proto::SYS_DEV_CHAR.into(),
            bmtp_refused: std::sync::atomic::AtomicBool::new(false),
            mcu_started: std::sync::atomic::AtomicBool::new(false),
            mcu_full_read: std::sync::atomic::AtomicBool::new(false),
            family: Mutex::new(None),
        })
    }

    /// A Poller wired to a temp-dir config, without spawning the poll
    /// thread (tests call the methods under test directly, on PTYs).
    fn probe_poller(tag: &str) -> (Arc<ConfigStore>, Arc<Poller>) {
        let dir = std::env::temp_dir().join(format!("emaldo-probe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let poller = poller_with_cfg(cfg.clone());
        (cfg, poller)
    }

    #[test]
    fn bmtp_on_the_mcu_driver_node_counts_as_off_and_keeps_the_gate() {
        let (cfg, poller) = probe_poller("mcu-node");
        let dir = cfg.dir().join("sys");
        // /dev/null (char 1:3) stands in for the node, in class `mcu`.
        std::fs::create_dir_all(dir.join("1:3")).unwrap();
        std::fs::create_dir_all(dir.join("class/mcu")).unwrap();
        std::os::unix::fs::symlink(dir.join("class/mcu"), dir.join("1:3/subsystem")).unwrap();
        let mut c = cfg.get();
        c.hardware.mcu_protocol = true;
        c.hardware.inverter_switches = true;
        c.hardware.mcu_port = "/dev/null".into();
        c.hardware.mcu_sysfs = dir.to_string_lossy().into_owned();
        cfg.set_runtime(c);
        let mut poller = Arc::into_inner(poller).unwrap();
        let refusals = |p: &Poller| {
            let ev = p.telem.events();
            ev.iter()
                .filter(|e| e.message.contains("mcu_protocol ignored"))
                .map(|e| e.n)
                .sum::<u32>()
        };

        // An ordinary device: Bmtp is on, its client holds the port.
        assert!(poller.bmtp_on(&cfg.get()));
        poller.poll_mcu();
        assert!(poller.mcu_gate.lock().unwrap().is_none());
        assert_eq!(refusals(&poller), 0);

        // The kernel module's node: off, said once, and the gate is held so
        // that the inverter switch writes are not dropped.
        poller.sys_dev_char = dir;
        assert!(!poller.bmtp_on(&cfg.get()));
        poller.poll_mcu();
        poller.poll_mcu();
        assert!(poller.mcu_gate.lock().unwrap().is_some());
        assert_eq!(refusals(&poller), 1);
    }

    #[test]
    fn silent_ports_are_reprobed_every_thirty_seconds() {
        assert_eq!(REPROBE_INTERVAL, Duration::from_secs(30));
    }

    #[test]
    fn the_probe_is_a_read_only_holding_request_on_0fd8() {
        let (cfg, poller) = probe_poller("read");
        let (master, slave_path) = crate::ptytest::open_pty();
        let slave_id = cfg.get().hardware.inverter_slave_id;
        // The fake slave returns the master so the caller keeps it open:
        // closing it discards pending slave input (see ptytest.rs).
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut m = master;
            let mut req = [0u8; 8];
            m.read_exact(&mut req).expect("probe request");
            assert_eq!(
                crate::modbus::crc16(&req[..6]),
                [req[6], req[7]],
                "request crc"
            );
            assert_eq!(req[0], slave_id);
            // Read-only: the probe must never write to a possibly foreign
            // slave — only the read-holding window the controller itself
            // uses for live verification.
            assert_eq!(req[1], crate::modbus::FC_READ_HOLDING);
            assert_eq!(u16::from_be_bytes([req[2], req[3]]), 0x0FD8);
            assert_eq!(u16::from_be_bytes([req[4], req[5]]), 6);
            let mut resp = vec![slave_id, crate::modbus::FC_READ_HOLDING, 12];
            resp.extend_from_slice(&[0u8; 12]);
            resp.extend_from_slice(&crate::modbus::crc16(&resp));
            m.write_all(&resp).expect("probe answer");
            m
        });
        // A slave that answers keeps the opened handle: it is attached and
        // leaves the silent list (the retain in poll_loop drops it).
        let _port = poller
            .probe_port(&slave_path, &cfg.get())
            .expect("answering slave is attached");
        let master = server.join().unwrap();
        drop(master); // now the master can close
    }

    #[test]
    fn a_silent_port_stays_a_reprobe_candidate() {
        let (cfg, poller) = probe_poller("silent");
        let (_master, slave_path) = crate::ptytest::open_pty();
        // Nobody answers on the master side: the port is closed again and
        // stays in the silent list for the next 30 s re-probe round.
        assert!(poller.probe_port(&slave_path, &cfg.get()).is_err());
    }

    struct FakeBank {
        stop: Arc<std::sync::atomic::AtomicBool>,
        reqs: Arc<Mutex<Vec<(u8, u16, u16)>>>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl Drop for FakeBank {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    /// Two HiSolar Modbus RTU slaves on PTYs (FC03 only, like the real
    /// firmware). Slave 255 (BST) is left unanswered.
    fn fake_hisolar_bank(n_ports: usize) -> (FakeBank, Vec<SerialPort>) {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::{AtomicBool, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        let mut ports = Vec::new();
        for i in 0..n_ports {
            let (master, path) = crate::ptytest::open_pty();
            ports.push(SerialPort::open(&path, 9600).unwrap());
            let (stop, reqs) = (stop.clone(), reqs.clone());
            handles.push(std::thread::spawn(move || {
                let mut m = master;
                while !stop.load(Ordering::SeqCst) {
                    let mut pfd = libc::pollfd {
                        fd: m.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if rc == 0 {
                        continue;
                    }
                    let mut q = [0u8; 8];
                    if m.read_exact(&mut q).is_err() {
                        break;
                    }
                    assert_eq!(crate::modbus::crc16(&q[..6]), [q[6], q[7]], "request crc");
                    let (slave, fc, addr, n) = (
                        q[0],
                        q[1],
                        u16::from_be_bytes([q[2], q[3]]),
                        u16::from_be_bytes([q[4], q[5]]),
                    );
                    reqs.lock().unwrap().push((slave, addr, n));
                    if fc != crate::modbus::FC_READ_HOLDING || !(2..=64).contains(&n) {
                        continue;
                    }
                    let mut data = vec![0u8; (n * 2) as usize];
                    if addr == regs::HS_BLOCK_ADDR && n >= 32 {
                        data[0x24..0x26].copy_from_slice(&50040u16.to_be_bytes());
                        data[0x2C..0x2E].copy_from_slice(&(1200i16 + i as i16).to_be_bytes());
                        data[0x3A..0x3C].copy_from_slice(&5001u16.to_be_bytes());
                        data[0x3E..0x40].copy_from_slice(&230u16.to_be_bytes());
                    }
                    let mut r = vec![slave, fc, (n * 2) as u8];
                    r.extend_from_slice(&data);
                    r.extend_from_slice(&crate::modbus::crc16(&r));
                    if m.write_all(&r).is_err() {
                        break;
                    }
                }
            }));
        }
        (
            FakeBank {
                stop,
                reqs,
                handles,
            },
            ports,
        )
    }

    #[test]
    fn probe_port_retries_hisolar_after_first_frame_is_lost() {
        let (cfg, poller) = probe_poller("port-retry-hs");
        let mut c = cfg.get();
        c.control.inverter_timeout_ms = 300; // clamp lower bound -> 300 ms per probe
        cfg.set_runtime(c);

        let (master, slave_path) = crate::ptytest::open_pty();
        let addrs = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (addrs_s, stop_s) = (addrs.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            use std::os::unix::io::AsRawFd;
            use std::sync::atomic::Ordering;
            let mut m = master;
            while !stop_s.load(Ordering::SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: m.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 50) } <= 0 {
                    continue;
                }
                let mut q = [0u8; 8];
                if m.read_exact(&mut q).is_err() {
                    break;
                }
                assert_eq!(
                    q[1],
                    crate::modbus::FC_READ_HOLDING,
                    "probe must only read FC03"
                );
                assert_eq!(crate::modbus::crc16(&q[..6]), [q[6], q[7]], "probe crc");
                let addr = u16::from_be_bytes([q[2], q[3]]);
                let n = u16::from_be_bytes([q[4], q[5]]);
                assert!(n >= 2, "no single-register probe");
                let first = {
                    let mut v = addrs_s.lock().unwrap();
                    v.push(addr);
                    v.len() == 1
                };
                // Simulate first request after open() being lost; a HiSolar
                // inverter never answers BST 0xFE06 probes either.
                if first || addr == regs::BST_BLOCK_ADDR {
                    continue;
                }
                assert_eq!(
                    addr,
                    regs::HS_BLOCK_ADDR,
                    "retries must try HiSolar again, not only BST"
                );
                let mut r = vec![q[0], q[1], (n * 2) as u8];
                r.resize(3 + 2 * n as usize, 0);
                r.extend(crate::modbus::crc16(&r));
                m.write_all(&r).unwrap();
            }
        });

        let port = poller
            .probe_port(&slave_path, &cfg.get())
            .expect("HiSolar port must attach after first probe frame is lost");
        drop(port);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();

        let seen = addrs.lock().unwrap();
        assert_eq!(
            seen.len(),
            3,
            "expected 1 lost HS + 1 BST + 1 answering HS: {seen:?}"
        );
        assert_eq!(seen[0], 0x0FD8);
        assert_eq!(seen[1], regs::BST_BLOCK_ADDR);
        assert_eq!(seen[2], regs::HS_BLOCK_ADDR);
    }

    #[test]
    fn auto_probe_does_not_deadlock_and_polls_attached_inverters() {
        let (cfg, poller) = probe_poller("auto-family");
        let mut c = cfg.get();
        c.hardware.inverter_family = "auto".into();
        cfg.set_runtime(c);

        let (bank, ports) = fake_hisolar_bank(2);
        poller.bus.attach_all(ports);

        let (tx, rx) = channel();
        let p = poller.clone();
        std::thread::spawn(move || {
            let first = p.read_once(false);
            let second = p.read_once(false);
            let _ = tx.send((first, second));
        });
        let (r1, r2) = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("auto-probe read cycles must not self-deadlock");
        r1.expect("first HiSolar cycle");
        r2.expect("second HiSolar cycle");

        assert_eq!(
            poller.family.try_lock().unwrap().as_deref(),
            Some("hisolar")
        );
        let st = poller.telem.current();
        assert_eq!(st.inverter_family, "hisolar");
        assert_eq!(st.inverters.len(), 2);
        assert_eq!(st.inverters[0].power_w, 1200.0);
        assert_eq!(st.inverters[1].power_w, 1201.0);
        assert_eq!(st.keepon_w, 460.0);

        let reqs = bank.reqs.lock().unwrap();
        let probes = reqs
            .iter()
            .filter(|(slave, addr, n)| *slave == 1 && *addr == regs::HS_BLOCK_ADDR && *n == 2)
            .count();
        assert_eq!(probes, 1, "auto-probe runs once, then family is sticky");
        assert!(
            reqs.iter().all(|(slave, _, _)| *slave != 0xFF),
            "HiSolar answering means no BST fallback is needed"
        );
        assert_eq!(
            reqs.iter()
                .filter(|(_, addr, n)| *addr == regs::HS_BLOCK_ADDR && *n == regs::HS_BLOCK_COUNT)
                .count(),
            4,
            "both inverters read in both cycles"
        );
    }

    #[test]
    fn explicit_hisolar_from_disk_bypasses_probe_and_polls() {
        let dir = std::env::temp_dir().join(format!("emaldo-explicit-hs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"driver":{"hardware":{"profile":"powercore2","inverter_family":"hisolar"}}}"#,
        )
        .unwrap();
        let cfg = ConfigStore::load(&path).unwrap();
        assert_eq!(cfg.get().hardware.inverter_family, "hisolar");
        let poller = poller_with_cfg(cfg);

        let (bank, ports) = fake_hisolar_bank(2);
        poller.bus.attach_all(ports);

        let (tx, rx) = channel();
        let p = poller.clone();
        std::thread::spawn(move || {
            let _ = tx.send(p.read_once(false));
        });
        rx.recv_timeout(Duration::from_secs(15))
            .expect("explicit HiSolar cycle must not deadlock")
            .expect("HiSolar cycle reads");

        assert_eq!(poller.telem.current().inverters.len(), 2);
        assert!(poller.family.lock().unwrap().is_none(), "never auto-probed");
        let reqs = bank.reqs.lock().unwrap();
        assert!(
            reqs.iter().all(|(slave, _, _)| *slave != 0xFF),
            "explicit HiSolar must never probe BST slave 255: {reqs:?}"
        );
        assert!(
            reqs.iter().all(|(_, _, n)| *n != 2),
            "explicit HiSolar skips the two-register family probe: {reqs:?}"
        );
        assert!(reqs
            .iter()
            .any(|(_, addr, n)| *addr == regs::HS_BLOCK_ADDR && *n == regs::HS_BLOCK_COUNT));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
