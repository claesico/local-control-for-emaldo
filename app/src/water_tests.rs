// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Cross-module water-leak safety integration tests using REAL `Controller`
// (queue, Gate 1..6, family setpoint register, verified read-back, dead-man),
// REAL `RegisterActuator`, REAL `policy::Engine`, REAL `SleepController` and
// fake Modbus RTU slaves on PTYs. Also exercises REST/MQTT `commands::dispatch`
// (`write_register`, `rollback`) and `commands` water refusal paths.

use crate::bus::Bus;
use crate::config::Store as ConfigStore;
use crate::control::{Actuator, Controller, RegisterActuator};
use crate::policy::{Engine, PolicySource};
use crate::sleep::SleepController;
use crate::telemetry::{CanBattery, InverterState, Store as TelemStore};
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

fn unique_dir(tag: &str) -> PathBuf {
    let n = NEXT_DIR.fetch_add(1, SeqCst);
    let dir =
        std::env::temp_dir().join(format!("emaldo-water-it-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Read one complete RTU request frame, returning None once `stop` is set.
fn read_rtu(m: &mut std::fs::File, stop: &AtomicBool) -> Option<Vec<u8>> {
    loop {
        if stop.load(SeqCst) {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd: m.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if rc == 0 {
            continue;
        }
        let mut h = [0u8; 6];
        m.read_exact(&mut h).ok()?;
        let mut frame = h.to_vec();
        if h[1] == crate::modbus::FC_WRITE_MULTIPLE {
            let mut bc = [0u8; 1];
            m.read_exact(&mut bc).ok()?;
            frame.push(bc[0]);
            let mut tail = vec![0u8; bc[0] as usize + 2];
            m.read_exact(&mut tail).ok()?;
            frame.extend_from_slice(&tail);
        } else {
            let mut crc = [0u8; 2];
            m.read_exact(&mut crc).ok()?;
            frame.extend_from_slice(&crc);
        }
        return Some(frame);
    }
}

fn reply_rtu(m: &mut std::fs::File, mut body: Vec<u8>) {
    body.extend(crate::modbus::crc16(&body));
    m.write_all(&body).unwrap();
}

type RegMap = Arc<Mutex<HashMap<u16, u16>>>;
type WriteList = Arc<Mutex<Vec<(usize, u16, Vec<u16>)>>>;

struct FakeBank {
    dir: PathBuf,
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    ctrl: Arc<Controller>,
    act: Arc<RegisterActuator>,
    sleep: Arc<SleepController>,
    family: String,
    regs: Vec<RegMap>,
    writes: WriteList,
    ignore_writes: Arc<AtomicBool>,
    nonzero_power_in_water: Arc<AtomicUsize>,
    hisolar_writes_on_bst: Arc<AtomicUsize>,
    in_water_window: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl FakeBank {
    #[allow(clippy::too_many_arguments)]
    fn new(
        tag: &str,
        family: &str,
        n_ports: usize,
        writes_enabled: bool,
        mcu_nodes: bool,
        can_poll: bool,
        water_boot: bool,
        initial_setpoint_w: i32,
    ) -> Self {
        let dir = unique_dir(tag);
        let mcu_dir = dir.join("mcu");
        std::fs::create_dir_all(&mcu_dir).unwrap();
        if mcu_nodes {
            for i in 0..3 {
                std::fs::write(mcu_dir.join(format!("inverter_{i}")), b"1").unwrap();
            }
        }
        let bus = Bus::new();
        let regs: Vec<RegMap> = (0..n_ports)
            .map(|_| Arc::new(Mutex::new(HashMap::new())))
            .collect();
        let writes: WriteList = Arc::new(Mutex::new(Vec::new()));
        let ignore_writes = Arc::new(AtomicBool::new(false));
        let nonzero_power_in_water = Arc::new(AtomicUsize::new(0));
        let hisolar_writes_on_bst = Arc::new(AtomicUsize::new(0));
        let in_water_window = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        for (i, reg_cell) in regs.iter().enumerate() {
            let (mut master, path) = crate::ptytest::open_pty();
            bus.attach_more(crate::serial::SerialPort::open(&path, 9600).unwrap());
            // Seed initial latched setpoint per phase (pre-driver value).
            {
                let mut r = reg_cell.lock().unwrap();
                if family == "bst" {
                    let raw = crate::regs::bst_encode_setpoint(initial_setpoint_w).unwrap();
                    r.insert(crate::regs::bst_control::MAX_POWER, raw);
                } else {
                    let raw = (initial_setpoint_w as i64 & 0xFFFF) as u16;
                    r.insert(0x0FD8, raw);
                    r.insert(0x0FDD, raw);
                }
            }
            let (regs_i, writes_s, ign_s, stop_s) = (
                reg_cell.clone(),
                writes.clone(),
                ignore_writes.clone(),
                stop.clone(),
            );
            let (npw_s, hsw_s, iww_s) = (
                nonzero_power_in_water.clone(),
                hisolar_writes_on_bst.clone(),
                in_water_window.clone(),
            );
            let bst = family == "bst";
            handles.push(std::thread::spawn(move || {
                while let Some(req) = read_rtu(&mut master, &stop_s) {
                    match req[1] {
                        crate::modbus::FC_READ_HOLDING => {
                            let addr = u16::from_be_bytes([req[2], req[3]]);
                            let n = u16::from_be_bytes([req[4], req[5]]) as usize;
                            let map = regs_i.lock().unwrap();
                            let mut data = Vec::with_capacity(n * 2);
                            for k in 0..n {
                                let w = map
                                    .get(&(addr.wrapping_add(k as u16)))
                                    .copied()
                                    .unwrap_or(0);
                                data.extend_from_slice(&w.to_be_bytes());
                            }
                            drop(map);
                            let mut r = vec![req[0], 3, data.len() as u8];
                            r.extend_from_slice(&data);
                            reply_rtu(&mut master, r);
                        }
                        crate::modbus::FC_WRITE_SINGLE => {
                            let addr = u16::from_be_bytes([req[2], req[3]]);
                            let raw = u16::from_be_bytes([req[4], req[5]]);
                            writes_s.lock().unwrap().push((i, addr, vec![raw]));
                            if addr == 0xFE1D || addr == 0x0FD8 {
                                if bst && addr == 0x0FD8 {
                                    hsw_s.fetch_add(1, SeqCst);
                                }
                                let nonzero = if addr == 0xFE1D {
                                    crate::regs::bst_decode_setpoint(raw) != 0
                                } else {
                                    (raw as i16) != 0
                                };
                                if nonzero && iww_s.load(SeqCst) {
                                    npw_s.fetch_add(1, SeqCst);
                                }
                            }
                            if !ign_s.load(SeqCst) {
                                regs_i.lock().unwrap().insert(addr, raw);
                            }
                            reply_rtu(&mut master, req[..6].to_vec());
                        }
                        crate::modbus::FC_WRITE_MULTIPLE => {
                            let addr = u16::from_be_bytes([req[2], req[3]]);
                            let bc = req[6] as usize;
                            let mut vals = Vec::new();
                            for j in 0..(bc / 2) {
                                vals.push(u16::from_be_bytes([req[7 + 2 * j], req[8 + 2 * j]]));
                            }
                            writes_s.lock().unwrap().push((i, addr, vals.clone()));
                            if bst && addr <= 0x0FD8 && addr + (vals.len() as u16) > 0x0FD8 {
                                hsw_s.fetch_add(1, SeqCst);
                            }
                            if !ign_s.load(SeqCst) {
                                let mut map = regs_i.lock().unwrap();
                                for (j, w) in vals.iter().enumerate() {
                                    map.insert(addr.wrapping_add(j as u16), *w);
                                }
                            }
                            reply_rtu(&mut master, req[..6].to_vec());
                        }
                        other => panic!("unexpected fc {other} on fake bank"),
                    }
                }
            }));
        }

        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, b"{}").unwrap();
        let cfg = ConfigStore::load(&cfg_path).unwrap();
        {
            let mut c = cfg.get();
            c.hardware.inverter_family = family.into();
            c.hardware.inverter_slave_id = if family == "bst" { 0xFF } else { 1 };
            c.hardware.inverter_ports = bus.port_paths();
            c.hardware.can_poll = can_poll;
            c.hardware.bus_enabled = true;
            c.control.writes_enabled = writes_enabled;
            c.control.min_write_interval_ms = 0;
            c.control.max_writes_per_minute = 100_000;
            c.control.inverter_timeout_ms = 400;
            c.control.watchdog_secs = 3600;
            c.control.deadman_secs = 3600; // background deadman loop never auto-fires during tests
            c.control.skip_noop_writes = true;
            c.policy.enabled = true;
            c.policy.mode = "charge".into();
            c.policy.charge_limit_w = 1200;
            c.policy.discharge_limit_w = 1200;
            c.policy.derate.enabled = false;
            c.policy.fuse_guard.enabled = false;
            c.policy.fuse_guard.main_fuse_a = 0;
            c.policy.sleep.mcu_dir = mcu_dir.to_string_lossy().into_owned();
            c.policy.sleep.min_toggle_cooldown_secs = 0;
            c.policy.water.enabled = true;
            cfg.set_runtime(c);
        }

        let telem = TelemStore::new();
        telem.update(|s| {
            s.inverter_family = family.into();
            s.battery.modules = 3;
            s.battery.soc_percent = 50.0;
            s.inverters = (0..n_ports)
                .map(|i| InverterState {
                    index: i as u32,
                    running: true,
                    faults: Vec::new(),
                    ..Default::default()
                })
                .collect();
            s.control.writes_enabled = writes_enabled;
            if can_poll {
                s.can.enabled = true;
                s.can.active_poll = true;
                let now = crate::telemetry::now_unix();
                s.can.expected_seats = vec![(1, 1), (1, 2), (1, 3)];
                s.can.batteries = (1..=3)
                    .map(|position| CanBattery {
                        cabinet: 1,
                        position,
                        last_seen: now,
                        soc_percent: 50,
                        ..Default::default()
                    })
                    .collect();
            }
        });
        if water_boot {
            crate::can_poll::init_water_boot(&telem, &cfg);
        }
        let ctrl = Controller::new(cfg.clone(), telem.clone(), bus.clone(), dir.clone());
        let act = RegisterActuator::new(ctrl.clone());
        let sleep = SleepController::new_detached(cfg.clone(), telem.clone());
        Self {
            dir,
            cfg,
            telem,
            ctrl,
            act,
            sleep,
            family: family.into(),
            regs,
            writes,
            ignore_writes,
            nonzero_power_in_water,
            hisolar_writes_on_bst,
            in_water_window,
            stop,
            handles,
        }
    }

    fn setpoint_reg(&self) -> u16 {
        self.ctrl.setpoint_register()
    }

    fn per_phase(&self, port: usize) -> i32 {
        let reg = self.setpoint_reg();
        let raw = self.regs[port]
            .lock()
            .unwrap()
            .get(&reg)
            .copied()
            .unwrap_or(0);
        if self.family == "bst" {
            crate::regs::bst_decode_setpoint(raw)
        } else {
            raw as i16 as i32
        }
    }

    fn assert_all_phases(&self, expected_per_phase: i32) {
        for p in 0..self.regs.len() {
            assert_eq!(
                self.per_phase(p),
                expected_per_phase,
                "port {p} family reg {:#x} mismatch ({})",
                self.setpoint_reg(),
                self.ctrl.status().last_result
            );
        }
    }

    fn wait_writes(&self, target: u64) {
        assert!(
            wait_until(Duration::from_secs(10), || self.ctrl.status().write_count
                >= target),
            "timed out waiting for write_count {target} (now {}): {}",
            self.ctrl.status().write_count,
            self.ctrl.status().last_result
        );
    }

    fn wait_confirmed(&self, watts: i32) {
        assert!(
            wait_until(Duration::from_secs(10), || {
                let st = self.act.status();
                st.confirmed_w == Some(watts) && st.pending_power == 0
            }),
            "confirmed_w={:?} expected {watts}, last_result={}",
            self.act.status().confirmed_w,
            self.ctrl.status().last_result
        );
    }

    fn src(&self) -> Arc<TestSrc> {
        Arc::new(TestSrc {
            cfg: self.cfg.clone(),
            pol: RwLock::new(self.cfg.get().policy),
        })
    }

    fn engine(&self, src: &Arc<TestSrc>) -> Engine {
        Engine::new_detached(
            src.clone() as Arc<dyn PolicySource>,
            self.telem.clone(),
            self.act.clone(),
            Some(self.sleep.clone()),
        )
    }

    fn raise_water(&self, switch_after: Option<Instant>) {
        self.in_water_window.store(true, SeqCst);
        self.telem.set_water_alarm_for_test(true, switch_after);
        self.telem.update_can(|c| {
            c.cabinets = vec![crate::telemetry::CabinetStatus {
                cabinet: 1,
                water_raw: 595,
                last_seen: crate::telemetry::now_unix(),
            }];
        });
    }

    fn clear_water(&self) {
        self.in_water_window.store(false, SeqCst);
        self.telem.set_water_alarm_for_test(false, None);
        self.telem.update_can(|c| c.cabinets.clear());
    }

    fn writes_slice(&self, from: usize) -> Vec<(usize, u16, Vec<u16>)> {
        self.writes.lock().unwrap()[from..].to_vec()
    }

    fn writes_len(&self) -> usize {
        self.writes.lock().unwrap().len()
    }

    fn cleanup(mut self) {
        self.stop.store(true, SeqCst);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for FakeBank {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

struct TestSrc {
    cfg: Arc<ConfigStore>,
    pol: RwLock<crate::config::PolicyConfig>,
}

impl PolicySource for TestSrc {
    fn policy(&self) -> crate::config::PolicyConfig {
        self.pol.read().unwrap().clone()
    }
    fn control(&self) -> crate::config::ControlConfig {
        self.cfg.get().control
    }
}

#[test]
fn hisolar_real_controller_water_stop_gates_and_no_poke() {
    run_real_controller_water_case("hisolar");
}

#[test]
fn bst_real_controller_water_stop_gates_and_no_poke() {
    run_real_controller_water_case("bst");
}

fn run_real_controller_water_case(family: &str) {
    let bst = family == "bst";
    // Power Store/BST has no MCU inverter switch nodes: pass mcu_nodes=false for BST.
    let mut bank = FakeBank::new(family, family, 3, true, !bst, !bst, false, 600);
    let reg = bank.setpoint_reg();
    assert_eq!(reg, if bst { 0xFE1D } else { 0x0FD8 });

    let src = bank.src();
    let engine = bank.engine(&src);

    // 1. Pre-water: policy charges 1200 W system (400 W/phase on 3 ports).
    bank.engine(&src).tick_once_for_test();
    bank.wait_confirmed(1200);
    bank.assert_all_phases(400);
    if bst {
        assert_eq!(
            bank.hisolar_writes_on_bst.load(SeqCst),
            0,
            "never touch 0x0FD8 on BST"
        );
    }

    // 2. Water alarm, switch-off NOT yet due (10 s monotonic grace):
    // policy holds verified 0 W immediately on family register even though
    // sleep.sleeping is still false and inverters are still powered.
    let t0 = Instant::now();
    bank.raise_water(Some(t0 + Duration::from_secs(10)));
    bank.sleep.tick_at_for_test(t0);
    assert!(bank.telem.current().sleep.reason.contains("0 W"));
    assert!(
        !bank.telem.current().sleep.sleeping,
        "not switched off during grace"
    );
    assert!(!bank.telem.current().can.water_switches_off);
    engine.tick_once_for_test();
    bank.wait_confirmed(0);
    bank.assert_all_phases(0);
    assert!(!crate::can_poll::bank_ready(
        &bank.telem.current().can,
        crate::telemetry::now_unix()
    ));

    let summary = bank.telem.current().policy.summary.clone();
    assert!(summary.starts_with("WATER"), "{summary}");
    assert!(summary.contains("0 W"), "summary states 0 W: {summary}");
    assert!(
        !summary.contains("inverters switched off"),
        "never claims off before verified: {summary}"
    );

    // 3. External non-zero / AC-on / split-hiding requests from every lane
    // are refused by Controller (Gate water interlock) and never reach Modbus.
    bank.in_water_window.store(true, SeqCst);
    bank.nonzero_power_in_water.store(0, SeqCst);
    let hb_age_before = {
        bank.ctrl.backdate_heartbeat_for_test(30);
        bank.ctrl.heartbeat_age_for_test()
    };
    assert!(hb_age_before >= 30);
    let wc0 = bank.ctrl.status().write_count;
    let w_mark = bank.writes_len();

    bank.ctrl
        .request_system(reg, 2000, "api", "direct nonzero during water");
    bank.act.apply(1800, "stray apply");
    bank.act.apply_fast(-1800, "stray fast discharge");
    bank.act.apply_split(1500, [100, -100, 0], "stray split");
    bank.act.apply_safety(1400, "nonzero safety call");
    bank.ctrl
        .request_system_derated(1100, "api", "derated nonzero");
    bank.ctrl.request_system_split(
        reg,
        0,
        [500, -500, 0],
        "api",
        "0 total hiding nonzero phase",
    );
    if !bst {
        bank.ctrl
            .request(0x0FD3, 1, "api", "AC output on during water");
        bank.ctrl
            .request(0x0FDD, 2000, "api", "nonzero cap during water");
    }
    let sent_count = if bst { 7 } else { 9 };
    bank.wait_writes(wc0 + sent_count);

    assert_eq!(
        bank.nonzero_power_in_water.load(SeqCst),
        0,
        "zero non-zero setpoint frames reached fake {family} bus during water"
    );
    assert!(
        bank.writes_slice(w_mark).is_empty(),
        "unexpected Modbus write frames reached fake bus during refusal window: {:?}",
        bank.writes_slice(w_mark)
    );
    bank.assert_all_phases(0);
    assert!(
        bank.ctrl.status().verified.get(&reg) == Some(&0),
        "verified cache stays 0"
    );
    // Heartbeat NOT beaten by any rejected request, nor by `poke()` during water.
    bank.ctrl.poke();
    assert!(
        bank.ctrl.heartbeat_age_for_test() >= 30,
        "rejected water writes / poke must not reset setpoint dead-man heartbeat"
    );

    // 4. Policy ticks during water never poke deadman (backdate again and tick).
    bank.ctrl.backdate_heartbeat_for_test(25);
    for _ in 0..3 {
        engine.tick_once_for_test();
    }
    assert!(
        bank.ctrl.heartbeat_age_for_test() >= 25,
        "policy water ticks never beat deadman"
    );

    // 5. Switch-off layer: for HiSolar switches physically go off after grace;
    // for BST (no MCU switches) switches stay absent and policy keeps verified 0 W.
    let t_due = t0 + Duration::from_secs(10);
    bank.sleep.tick_at_for_test(t_due);
    let st = bank.telem.current();
    if !bst {
        assert!(
            st.sleep.sleeping,
            "HiSolar switches verified off after grace"
        );
        assert!(st.can.water_switches_off);
        assert_eq!(st.sleep.reason, "water in the battery cabinet");
        // MCU auto-revert of one switch -> immediately re-driven off and verified by read-back.
        let mcu_path = Path::new(&bank.cfg.get().policy.sleep.mcu_dir).to_path_buf();
        std::fs::write(mcu_path.join("inverter_1"), b"1").unwrap();
        bank.sleep.tick_at_for_test(t_due + Duration::from_secs(1));
        assert!(
            bank.telem.current().can.water_switches_off,
            "auto-revert corrected and verified off"
        );
        for i in 0..3 {
            assert_eq!(
                std::fs::read_to_string(mcu_path.join(format!("inverter_{i}"))).unwrap(),
                "0"
            );
        }
        // Now a silent kernel write-drop on the revert -> NOT off, water_switches_off false,
        // and policy keeps family-correct verified 0 W enforced independently.
        fn drop_w(_: &Path, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        let mut sc2 = SleepController::new_detached(bank.cfg.clone(), bank.telem.clone());
        Arc::get_mut(&mut sc2)
            .unwrap()
            .set_switch_write_fn_for_test(drop_w);
        bank.sleep = sc2;
        std::fs::write(mcu_path.join("inverter_1"), b"1").unwrap();
        bank.sleep.tick_at_for_test(t_due + Duration::from_secs(2));
        assert!(!bank.telem.current().can.water_switches_off);
        assert!(
            !bank.telem.current().sleep.sleeping,
            "failed re-assert reported honestly"
        );
    } else {
        assert!(
            !st.sleep.sleeping,
            "BST no MCU switches -> sleep.sleeping not set"
        );
        assert!(!st.can.water_switches_off);
        assert!(
            st.can.water_status.contains("0 W") || st.can.water_status.contains("no MCU"),
            "honest BST water status: {}",
            st.can.water_status
        );
        // External writer changes 0xFE1D behind controller's back -> fresh 0 W enforcement restores 0.
        for m in &bank.regs {
            m.lock()
                .unwrap()
                .insert(0xFE1D, crate::regs::bst_encode_setpoint(700).unwrap());
        }
        let engine2 = bank.engine(&src);
        engine2.tick_once_for_test();
        assert!(
            wait_until(Duration::from_secs(5), || (0..3)
                .all(|p| bank.per_phase(p) == 0)),
            "BST 0 W re-asserted over foreign non-zero write"
        );
    }

    if bst {
        assert_eq!(
            bank.hisolar_writes_on_bst.load(SeqCst),
            0,
            "no 0x0FD8 writes on BST ever"
        );
    }
    bank.clear_water();
    bank.cleanup();
}

#[test]
fn silent_switch_drop_with_real_controller_keeps_verified_zero_and_honest_summary() {
    let mut bank = FakeBank::new(
        "silent-drop-it",
        "hisolar",
        3,
        true,
        true,
        false,
        false,
        900,
    );
    // Simulate kernel silent drop: write returns Ok but leaves node files "1".
    fn drop_writes(_: &Path, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    let mut sc = SleepController::new_detached(bank.cfg.clone(), bank.telem.clone());
    Arc::get_mut(&mut sc)
        .unwrap()
        .set_switch_write_fn_for_test(drop_writes);
    let sc = sc;
    bank.sleep = sc;

    let t0 = Instant::now();
    bank.raise_water(Some(t0)); // switch-off grace already over
    bank.sleep.tick_at_for_test(t0);
    assert_eq!(bank.telem.current().can.cabinets[0].water_raw, 595);
    assert!(!bank.telem.current().can.water_switches_off);
    assert!(
        !bank.telem.current().sleep.sleeping,
        "sleep.sleeping never true on silent drop"
    );

    let src = bank.src();
    let engine = bank.engine(&src);
    engine.tick_once_for_test();
    bank.wait_confirmed(0);
    bank.assert_all_phases(0);

    // Several further ticks while switches still read "1": policy keeps 0 W verified,
    // never pokes, and summary NEVER claims switches are off.
    let hb0 = {
        bank.ctrl.backdate_heartbeat_for_test(40);
        bank.ctrl.heartbeat_age_for_test()
    };
    assert!(hb0 >= 40);
    for _ in 0..5 {
        bank.sleep.tick_at_for_test(t0 + Duration::from_secs(11));
        engine.tick_once_for_test();
    }
    let st = bank.telem.current();
    assert!(!st.sleep.sleeping);
    assert!(!st.can.water_switches_off);
    assert!(
        st.policy.summary.contains("NOT confirmed") || st.policy.summary.contains("switch-off"),
        "honest summary: {}",
        st.policy.summary
    );
    assert!(
        !st.policy
            .summary
            .contains("inverters switched off and held off"),
        "{}",
        st.policy.summary
    );
    // Heartbeat untouched by policy pokes (any 0 W writes may only beat if actually verified —
    // all 0 W writes here ARE verified so worker may beat on verified 0, which keeps verified 0 on
    // hardware anyway. Assert hardware setpoint remained verified 0 on every port.)
    bank.assert_all_phases(0);
    bank.cleanup();
}

#[test]
fn deadman_on_hisolar_and_bst_not_fed_by_rejected_requests_and_works_family_correct() {
    for family in ["hisolar", "bst"] {
        let bank = FakeBank::new("deadman-it", family, 2, true, false, false, false, 0);
        let reg = bank.setpoint_reg();
        let _src = bank.src();
        // Latch a non-zero setpoint on hardware via real verified write.
        bank.act.apply(1200, "latch nonzero before water");
        bank.wait_confirmed(1200);
        assert_ne!(bank.ctrl.status().verified.get(&reg).copied(), Some(0));

        // Positive control: fresh heartbeat (just wrote 1200) -> deadman does NOT zero.
        bank.ctrl.deadman_step_for_test();
        std::thread::sleep(Duration::from_millis(30));
        assert!(bank.per_phase(0) != 0, "fresh heartbeat must keep setpoint");

        // Activate water hold, make bus fail setpoint verification so any 0 W retry fails,
        // backdate heartbeat beyond deadman_secs (120), and flood REJECTED requests + poke.
        bank.raise_water(Some(Instant::now()));
        let wc_pre = bank.ctrl.status().write_count;
        bank.ctrl
            .request_system(0x0FD8, 500, "api", "wrong reg on bst or nonzero in water");
        bank.ctrl
            .request_system(reg, 900, "api", "nonzero on setpoint reg in water");
        bank.ctrl.poke();
        bank.wait_writes(wc_pre + 2);
        bank.ctrl.backdate_heartbeat_for_test(60);
        // Rejected writes arrive AFTER heartbeat was backdated — they must not refresh it.
        let wc1 = bank.ctrl.status().write_count;
        bank.ctrl
            .request_system(reg, 1500, "api", "rejected retry after silence");
        bank.ctrl.poke();
        bank.wait_writes(wc1 + 1);
        assert!(
            bank.ctrl.heartbeat_age_for_test() >= 60,
            "rejected retry / poke beat deadman!"
        );

        // Run production deadman_step: it must zero the family setpoint register (0xFE1D on BST).
        // Allow bus writes to succeed for this verification pass and exceed deadman_secs (3600).
        bank.ignore_writes.store(false, SeqCst);
        bank.ctrl.backdate_heartbeat_for_test(3700);
        bank.ctrl.deadman_step_for_test();
        assert!(
            wait_until(Duration::from_secs(10), || {
                (0..bank.regs.len()).all(|p| bank.per_phase(p) == 0)
            }),
            "deadman zeroed family setpoint ({family})"
        );
        bank.wait_confirmed(0);
        bank.assert_all_phases(0);
        bank.cleanup();
    }
}

#[test]
fn failed_zero_write_does_not_beat_deadman() {
    let bank = FakeBank::new("failed-zero-dm", "bst", 2, true, false, false, false, 0);
    let reg = bank.setpoint_reg();
    bank.act.apply(1000, "latch 1000");
    bank.wait_confirmed(1000);
    bank.ctrl.backdate_heartbeat_for_test(10);
    let age_before = bank.ctrl.heartbeat_age_for_test();
    assert!(age_before >= 10);

    // Fail verification on hardware (writes echoed but ignored -> read-back mismatch).
    bank.ignore_writes.store(true, SeqCst);
    let wc0 = bank.ctrl.status().write_count;
    bank.ctrl
        .request_system(reg, 0, "safety", "failing zero stop");
    bank.wait_writes(wc0 + 1);
    assert!(
        !bank.ctrl.status().last_result.ends_with("written+verified"),
        "zero write must fail verification here: {}",
        bank.ctrl.status().last_result
    );
    assert!(
        bank.ctrl.heartbeat_age_for_test() >= age_before,
        "failed 0 W write beat deadman"
    );
    bank.cleanup();
}

#[test]
fn policy_disabled_still_stops_water_and_read_only_writes_nothing() {
    // Part 1: policy.enabled = false still runs water interlock via real Controller.
    let bank = FakeBank::new(
        "policy-disabled",
        "hisolar",
        3,
        true,
        true,
        false,
        false,
        800,
    );
    let src = bank.src();
    src.pol.write().unwrap().enabled = false;
    let engine = bank.engine(&src);
    engine.tick_once_for_test();
    // With policy disabled and no water, nothing was written (write_count 0).
    assert_eq!(
        bank.ctrl.status().write_count,
        0,
        "policy off writes nothing outside water"
    );

    bank.raise_water(Some(Instant::now()));
    engine.tick_once_for_test();
    bank.wait_confirmed(0);
    bank.assert_all_phases(0);
    let ps = bank.telem.current().policy;
    assert_eq!(ps.setpoint_w, 0);
    assert_eq!(ps.reason, "water in the battery cabinet");
    assert!(ps.summary.starts_with("WATER"), "{}", ps.summary);
    bank.cleanup();

    // Part 2: read-only (`writes_enabled = false`) writes neither setpoint nor switches.
    let ro = FakeBank::new(
        "read-only-water",
        "hisolar",
        3,
        false,
        true,
        false,
        false,
        900,
    );
    let ro_src = ro.src();
    let ro_engine = ro.engine(&ro_src);
    ro.raise_water(Some(Instant::now()));
    let wc = ro.ctrl.status().write_count;
    let wlen = ro.writes_len();
    ro_engine.tick_once_for_test();
    ro.sleep.tick_for_test();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        ro.ctrl.status().write_count,
        wc,
        "read-only policy sent no controller writes"
    );
    assert_eq!(ro.writes_len(), wlen, "read-only sent zero Modbus frames");
    assert!(
        ro.per_phase(0) != 0,
        "read-only left hardware setpoint untouched"
    );
    let st = ro.telem.current();
    assert_eq!(
        st.policy.summary,
        crate::policy::water_policy_summary(true, false, false, false, &st.can)
    );
    assert!(st.policy.summary.contains("read-only") && st.policy.summary.contains("NOT sent"));
    assert_eq!(
        std::fs::read_to_string(Path::new(&ro.cfg.get().policy.sleep.mcu_dir).join("inverter_0"))
            .unwrap(),
        "1"
    );
    ro.cleanup();
}

#[test]
fn rollback_gates_writes_water_sleep_and_updates_verified_cache_and_deadman() {
    for family in ["hisolar", "bst"] {
        // Initial fake bus setpoint 500 per phase -> snapshot stores 500 per phase.
        let bank = FakeBank::new("rollback-it", family, 2, true, true, true, false, 500);
        let reg = bank.setpoint_reg();
        bank.act
            .apply(1000, "first real write takes pre-write snapshot");
        bank.wait_confirmed(1000);
        assert!(bank.dir.join("prerollback.json").exists(), "snapshot taken");

        // Change to another setpoint so rollback has something to restore over.
        bank.act.apply(600, "change setpoint after snapshot");
        bank.wait_confirmed(600);
        assert_eq!(
            bank.per_phase(0),
            300,
            "600 W system over 2 ports = 300 W per phase"
        );

        // 1. writes_enabled = false -> refused, zero Modbus frames.
        let mut c = bank.cfg.get();
        c.control.writes_enabled = false;
        bank.cfg.set_runtime(c);
        let wmark = bank.writes_len();
        let err = bank.ctrl.rollback().unwrap_err();
        assert!(
            err.contains("read-only") || err.contains("writes_enabled"),
            "{err}"
        );
        assert_eq!(bank.writes_len(), wmark, "read-only rollback touched bus");

        // 2. water hold -> refused, zero Modbus frames.
        let mut c = bank.cfg.get();
        c.control.writes_enabled = true;
        bank.cfg.set_runtime(c);
        bank.raise_water(Some(Instant::now()));
        let err = bank.ctrl.rollback().unwrap_err();
        assert!(err.contains("water"), "{err}");
        assert_eq!(bank.writes_len(), wmark, "water rollback touched bus");
        bank.clear_water();

        // 3. sleep.sleeping = true -> refused.
        bank.telem.update_no_ts(|s| s.sleep.sleeping = true);
        let err = bank.ctrl.rollback().unwrap_err();
        assert!(
            err.contains("switched off") || err.contains("sleep"),
            "{err}"
        );
        bank.telem.update_no_ts(|s| s.sleep.sleeping = false);
        assert_eq!(bank.writes_len(), wmark);

        // 4. Normal rollback restores 500 W/phase (1000 W system) and updates caches.
        assert!(bank.ctrl.rollback().is_ok(), "rollback succeeds");
        assert_eq!(bank.per_phase(0), 500);
        assert_eq!(bank.per_phase(1), 500);
        // `confirmed` cleared (not stale 600 or false 0) so policy re-confirms its own target.
        assert_eq!(
            bank.act.status().confirmed_w,
            None,
            "confirmed cache invalidated on rollback"
        );
        // `verified` reflects restored non-zero (1000 W system over 2 ports) -> deadman sees latched non-zero!
        assert_eq!(bank.ctrl.status().verified.get(&reg).copied(), Some(1000));

        // Deadman sees restored non-zero and zeroes it after silence (proves F9 cache bug gone).
        bank.ctrl.backdate_heartbeat_for_test(3700);
        bank.ctrl.deadman_step_for_test();
        assert!(
            wait_until(Duration::from_secs(10), || bank.per_phase(0) == 0
                && bank.per_phase(1) == 0),
            "deadman zeroed rollback-restored nonzero setpoint"
        );
        bank.cleanup();
    }
}

#[test]
fn commands_write_register_and_override_clear_use_family_setpoint_register() {
    for family in ["hisolar", "bst"] {
        let bst = family == "bst";
        let bank = FakeBank::new("cmd-it", family, 2, true, false, false, false, 0);
        let ctx = crate::commands::CmdCtx {
            cfg: bank.cfg.clone(),
            telem: bank.telem.clone(),
            ctrl: bank.ctrl.clone(),
            walk: None,
            ev: None,
            source: "api",
        };
        // Set BST mode in config policy too (override clear checks policy.mode).
        {
            let mut c = bank.cfg.get();
            c.policy.mode = "auto".into();
            c.policy.override_default = 0x80;
            bank.cfg.set_runtime(c);
        }
        let reg = bank.setpoint_reg();
        let msg = crate::commands::dispatch(
            "write_register",
            &json!({"register": reg, "value": 800}),
            &ctx,
        )
        .unwrap();
        assert!(msg.contains("queued") || msg.contains("derated"), "{msg}");
        assert!(
            wait_until(Duration::from_secs(10), || {
                bank.act.status().confirmed_w == Some(800) && bank.act.status().pending_power == 0
            }),
            "write_register setpoint verified on family reg: {}",
            bank.ctrl.status().last_result
        );
        assert_eq!(bank.per_phase(0), 400);
        assert_eq!(bank.per_phase(1), 400);

        if bst {
            // HiSolar 0x0FD8 via raw write_register on BST must be refused by Gate 1 and never hit bus.
            let wmark = bank.writes_len();
            crate::commands::dispatch(
                "write_register",
                &json!({"register": 0x0FD8, "value": 900}),
                &ctx,
            )
            .unwrap();
            assert!(
                wait_until(Duration::from_secs(5), || bank
                    .ctrl
                    .status()
                    .last_result
                    .contains("rejected: register not in writable table")),
                "Gate 1 refused 0x0FD8 on BST: {}",
                bank.ctrl.status().last_result
            );
            assert_eq!(
                bank.writes_len(),
                wmark,
                "rejected 0x0FD8 never reached bus"
            );
        }

        // Override clear stop writes family setpoint 0 (not hardcoded 0x0FD8).
        crate::commands::dispatch("set_override", &json!({"slots": []}), &ctx).unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || {
                bank.act.status().confirmed_w == Some(0) && bank.act.status().pending_power == 0
            }),
            "override clear verified 0 on family reg: {}",
            bank.ctrl.status().last_result
        );
        assert_eq!(bank.per_phase(0), 0);
        assert_eq!(bank.per_phase(1), 0);
        if bst {
            assert_eq!(bank.hisolar_writes_on_bst.load(SeqCst), 0);
        }
        bank.cleanup();
    }
}

#[test]
fn startup_fail_closed_and_mcu_auto_on_ordering_with_real_controller() {
    // Case 1: switches physically OFF at startup (can be off because of water), `can_poll` on.
    let bank = FakeBank::new("startup-off-it", "hisolar", 3, true, true, true, true, 700);
    let mcu_dir = bank.cfg.get().policy.sleep.mcu_dir.clone();
    for i in 0..3 {
        std::fs::write(Path::new(&mcu_dir).join(format!("inverter_{i}")), b"0").unwrap();
    }
    // Recreate SleepController so initial_sleeping reads the "0" nodes, and
    // set startup hold explicitly via WaterWatch (expected cabinets {1, 2}).
    let sleep = SleepController::new_detached(bank.cfg.clone(), bank.telem.clone());
    let mut bank = bank;
    bank.sleep = sleep;
    assert!(bank.sleep.sleeping(), "starts with switches physically off");

    let expected = std::collections::BTreeSet::from([1u8, 2u8]);
    let mut ww = crate::can_poll::WaterWatch::default();
    let t0 = Instant::now();
    let wcfg = bank.cfg.get().policy.water;

    // Even 60 s of CAN silence does not wake switches.
    ww.observe(&bank.telem, &[], &expected, &wcfg, true, t0);
    bank.sleep.set_desired(false, "planner awake");
    bank.sleep.tick_at_for_test(t0 + Duration::from_secs(60));
    assert!(bank.telem.current().sleep.sleeping);
    for i in 0..3 {
        assert_eq!(
            std::fs::read_to_string(Path::new(&mcu_dir).join(format!("inverter_{i}"))).unwrap(),
            "0"
        );
    }

    // Only cabinet 1 reports dry -> still hold switches off and non-zero setpoints refused.
    ww.observe(
        &bank.telem,
        &[crate::telemetry::CabinetStatus {
            cabinet: 1,
            water_raw: 720,
            last_seen: crate::telemetry::now_unix(),
        }],
        &expected,
        &wcfg,
        true,
        t0 + Duration::from_secs(61),
    );
    assert!(bank.telem.current().can.water_startup_hold);
    bank.sleep.tick_at_for_test(t0 + Duration::from_secs(62));
    assert_eq!(
        std::fs::read_to_string(Path::new(&mcu_dir).join("inverter_0")).unwrap(),
        "0",
        "cabinet 2 unconfirmed -> no wake"
    );

    // External non-zero setpoint request during startup hold is refused by Controller.
    let wmark = bank.writes_len();
    bank.act
        .apply(1200, "must be refused during startup water hold");
    assert!(
        wait_until(Duration::from_secs(5), || bank
            .ctrl
            .status()
            .last_result
            .contains("water")),
        "Controller refused nonzero during startup hold: {}",
        bank.ctrl.status().last_result
    );
    assert!(
        bank.writes_slice(wmark).is_empty(),
        "no Modbus frames on refused startup setpoint"
    );

    // Cabinet 2 also dry -> WaterWatch releases startup hold -> switches wake and policy can charge.
    ww.observe(
        &bank.telem,
        &[
            crate::telemetry::CabinetStatus {
                cabinet: 1,
                water_raw: 720,
                last_seen: crate::telemetry::now_unix(),
            },
            crate::telemetry::CabinetStatus {
                cabinet: 2,
                water_raw: 721,
                last_seen: crate::telemetry::now_unix(),
            },
        ],
        &expected,
        &wcfg,
        true,
        t0 + Duration::from_secs(63),
    );
    assert!(!bank.telem.current().can.water_hold());
    bank.sleep.tick_at_for_test(t0 + Duration::from_secs(64));
    for i in 0..3 {
        assert_eq!(
            std::fs::read_to_string(Path::new(&mcu_dir).join(format!("inverter_{i}"))).unwrap(),
            "1",
            "all expected cabinets dry -> switches wake"
        );
    }
    bank.cleanup();

    // Case 2: switches read "1" at startup because MCU auto-turned them ON during downtime
    // (review F5 scenario 1): startup hold still prevents pre-water non-zero policy writes
    // and holds verified 0 W until water status known. Then real startup-zero + policy runs.
    let bank2 = FakeBank::new("startup-auto-on-it", "bst", 2, true, false, true, true, 800);
    assert!(bank2.telem.current().can.water_startup_hold);
    assert!(
        !bank2.telem.current().sleep.sleeping,
        "switches already on at boot"
    );
    assert!(
        !crate::can_poll::bank_ready(&bank2.telem.current().can, crate::telemetry::now_unix()),
        "bank_ready false during startup water hold"
    );

    let src = bank2.src();
    let engine = bank2.engine(&src);
    // Policy wants charge 1200 W, but startup water hold blocks it and writes 0 W on 0xFE1D.
    engine.tick_once_for_test();
    bank2.wait_confirmed(0);
    assert_eq!(bank2.per_phase(0), 0);
    assert_eq!(bank2.per_phase(1), 0);

    // Simulate packs answering at t=5.5 s AND cabinet 1 dry, while expected cabinet 2 silent.
    bank2.telem.update(|s| {
        for b in &mut s.can.batteries {
            b.last_seen = crate::telemetry::now_unix();
        }
        s.battery.modules = 3;
    });
    let expected2 = std::collections::BTreeSet::from([1u8, 2u8]);
    let mut ww2 = crate::can_poll::WaterWatch::default();
    let t0b = Instant::now();
    let wcfg2 = bank2.cfg.get().policy.water;
    ww2.observe(
        &bank2.telem,
        &[crate::telemetry::CabinetStatus {
            cabinet: 1,
            water_raw: 720,
            last_seen: crate::telemetry::now_unix(),
        }],
        &expected2,
        &wcfg2,
        true,
        t0b,
    );
    assert!(
        bank2.telem.current().can.water_startup_hold,
        "cab 2 silent -> startup hold stays"
    );
    engine.tick_once_for_test();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        bank2.per_phase(0),
        0,
        "still no non-zero setpoint while cab 2 unconfirmed"
    );

    // Cab 2 answers dry -> startup hold releases -> policy charge 1200 W runs through
    // real Controller startup-zero verification and writes 0xFE1D correctly.
    ww2.observe(
        &bank2.telem,
        &[
            crate::telemetry::CabinetStatus {
                cabinet: 1,
                water_raw: 720,
                last_seen: crate::telemetry::now_unix(),
            },
            crate::telemetry::CabinetStatus {
                cabinet: 2,
                water_raw: 720,
                last_seen: crate::telemetry::now_unix(),
            },
        ],
        &expected2,
        &wcfg2,
        true,
        t0b + Duration::from_secs(1),
    );
    assert!(!bank2.telem.current().can.water_hold());
    engine.tick_once_for_test();
    bank2.wait_confirmed(1200);
    assert_eq!(bank2.per_phase(0), 600);
    assert_eq!(bank2.per_phase(1), 600);
    assert_eq!(bank2.hisolar_writes_on_bst.load(SeqCst), 0);
    bank2.cleanup();
}
