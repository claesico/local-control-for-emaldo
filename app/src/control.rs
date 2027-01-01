// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Phase-2 write controller — the ONLY code path that writes to the bus.
//
// Every write, whether from the policy engine, the REST/MQTT API, or the
// rollback path, goes through one queue and these gates, in order:
//   1. register must be in the writable table (HS_WRITABLE, recovered
//      from the vendor binary — docs/REGISTERS.md)
//   2. value must be inside the register's min/max (rejected, never
//      silently clamped)
//   3. rate limits: per-register interval + global per-minute budget
//   4. control.writes_enabled: when false (the default) the write is
//      validated and journaled as WOULD-WRITE but never touches the bus
//   5. before the first real write: snapshot all writable registers to
//      prerollback.json
//   6. write + read-back verify; mismatch = alarm + safe-state event
//
// Everything lands in the write journal (writes.log, JSON lines, rotated
// at 1 MB) and the event ring.

use crate::bus::retry_stale_s;
use crate::bus::Bus;
use crate::config::Store as ConfigStore;
use crate::telemetry::Store as TelemStore;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::io::Write as IoWrite;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct RegSpec {
    pub addr: u16,
    pub name: &'static str,
    pub min: i32,
    pub max: i32,
}

/// HiSolar writable holding registers (vendor functions in brackets;
/// docs/REGISTERS.md). Voltage bounds are conservative placeholders until
/// the live window confirms units.
pub const HS_WRITABLE: &[RegSpec] = &[
    RegSpec {
        addr: 0x0FD3,
        name: "ac_on_off",
        min: 0,
        max: 1,
    }, // ToggleAlternatingCurrent
    RegSpec {
        addr: 0x0FD8,
        name: "max_power",
        min: -3600,
        max: 3600,
    }, // SetMaximumPower
    RegSpec {
        addr: 0x0FD9,
        name: "mppt_max_power",
        min: -3600,
        max: 3600,
    }, // SetMPPTMaximumPower
    RegSpec {
        addr: 0x0FDA,
        name: "bat_charge_voltage",
        min: 0,
        max: 10000,
    }, // UpdateBatteryChargingVoltage
    RegSpec {
        addr: 0x0FDD,
        name: "bat_max_power",
        min: -3600,
        max: 3600,
    }, // SetBatteryMaximumPower
    RegSpec {
        addr: 0x0FE0,
        name: "bat_charge_voltage2",
        min: 0,
        max: 10000,
    },
    RegSpec {
        addr: 0x0FF6,
        name: "boost_on_off",
        min: 0,
        max: 1,
    }, // ToggleBoost (HS_1_5)
];

pub fn reg_spec(addr: u16) -> Option<&'static RegSpec> {
    HS_WRITABLE.iter().find(|r| r.addr == addr)
}

/// BST writable registers: the steering setpoint only (see Gate 1).
const BST_WRITABLE: &[RegSpec] = &[RegSpec {
    addr: crate::regs::bst_control::MAX_POWER,
    name: "max_power",
    min: -3600,
    max: 3600,
}];

fn reg_spec_for(bst: bool, addr: u16) -> Option<&'static RegSpec> {
    if bst {
        BST_WRITABLE.iter().find(|r| r.addr == addr)
    } else {
        reg_spec(addr)
    }
}

#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub register: u16,
    pub value: i32,
    pub source: String, // "policy" | "api" | "rollback"
    pub reason: String,
    /// True when `value` is a SYSTEM-wide wattage that must be split across
    /// the phase inverters (the vendor writes the same per-phase value to
    /// every inverter; three phases therefore deliver 3x the register
    /// value). False = raw register semantics (api write_register).
    pub system_watts: bool,
    /// Per-phase split of a system-wide setpoint: the offset from the equal
    /// third for each inverter port, W (phasebal.rs). None = equal split.
    pub phase_offsets: Option<[i32; 3]>,
    /// Real-time lane (e.g. frequency regulation): exempt from Gate 3's
    /// planner rate limits, and uses the cached setpoint-block template to
    /// skip the pre-write FC03 read between periodic full verifications.
    /// Gates 1/2 (table + bounds), Gate 4 (`writes_enabled`), Gate 5
    /// (snapshot), startup-zero and the dead-man still apply in full.
    pub fast: bool,
    /// Bypass the `skip_noop_writes` cache hit so the request always goes
    /// onto the RS485 wire (used by the bus-latency benchmark to measure
    /// real inverter round-trips rather than cache hits).
    pub force_bus: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WriteRecord {
    pub ts: u64,
    pub source: String,
    pub register: String,
    pub name: String,
    pub value: i32,
    /// "would-write" | "written+verified" | "rejected: ..." | "error: ..."
    pub result: String,
    pub reason: String,
}

/// Plain-language version of a write record for the web UI ("Battery power
/// target set to 0 W (idle) — confirmed by the inverter"). The technical
/// `register name=value -> result` form stays in `last_result`.
fn plain_write_result(rec: &WriteRecord) -> String {
    if matches!(
        rec.name.as_str(),
        "max_power" | "bat_max_power" | "mppt_max_power"
    ) {
        let w = rec.value.abs();
        let dir = if rec.value > 0 {
            "charging"
        } else if rec.value < 0 {
            "discharging"
        } else {
            "idle"
        };
        return match rec.result.as_str() {
            "written+verified" => {
                format!("Battery power target set to {w} W ({dir}) — confirmed by the inverter")
            }
            "would-write" => {
                format!("Battery power target would be set to {w} W ({dir}) — read-only mode, nothing was sent")
            }
            r if r.starts_with("rejected") => format!("Power target change refused: {r}"),
            r => format!("Setting the power target failed: {r}"),
        };
    }
    let what = match rec.name.as_str() {
        "ac_on_off" | "boost_on_off" => "inverter switch",
        "bat_charge_voltage" | "bat_charge_voltage2" => "charge voltage",
        other => other,
    };
    match rec.result.as_str() {
        "written+verified" => format!("{what} set to {} — confirmed by the hardware", rec.value),
        "would-write" => format!(
            "{what} would be set to {} — read-only mode, nothing was sent",
            rec.value
        ),
        r if r.starts_with("rejected") => format!("{what} change refused: {r}"),
        r => format!("Setting {what} failed: {r}"),
    }
}

fn configured_ports(hw: &crate::config::HardwareConfig) -> &[String] {
    if hw.inverter_ports.is_empty() {
        std::slice::from_ref(&hw.serial_port)
    } else {
        &hw.inverter_ports
    }
}

#[derive(Clone, PartialEq)]
struct ZeroCheck {
    since: u64,
    mapping: u64,
    configured: Vec<String>,
    family: String,
    slave: u8,
}

pub struct Controller {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    bus: Arc<Bus>,
    tx: Sender<WriteRequest>,
    state_dir: PathBuf,
    status: Mutex<WorkerStatus>,
    rate: Mutex<RateState>,
    /// Liveness clock for the setpoint dead-man: the last time a policy or
    /// API caller asked for a setpoint. The dead-man thread watches this and
    /// zeroes a latched setpoint when callers fall silent.
    heartbeat: Mutex<Instant>,
    /// Last fully verified wake cycle and inverter mapping.
    startup_zeroed: Mutex<Option<ZeroCheck>>,
    /// Last verified 6-register `0x0FD8..0x0FDD` block (from the pre-write
    /// snapshot / full read-modify-write), used by the fast lane so MPPT and
    /// charge-voltage registers are preserved without a pre-read every tick.
    setpoint_template: Mutex<Option<[u16; 6]>>,
    /// Last time a full read-modify-write setpoint pass succeeded.
    last_full_verify: Mutex<Option<Instant>>,
    /// Rate-limiter for STOP_ZERO missing-port error events (message, when).
    last_stop_zero_log: Mutex<Option<(Instant, String)>>,
    /// Rate-limiter for water-gate refusal events (result string, when): the
    /// write journal still records every refused request, but an external
    /// caller retrying in a loop must not flood the event ring / OTLP / stderr.
    last_water_reject_log: Mutex<Option<(Instant, String)>>,
}

/// The setpoint register per inverter family: HiSolar `0x0FD8` (signed
/// watts, + = charge, FC16 block), BST `0xFE1D` (same steering semantics,
/// register holds the sign-inverted value, FC06 single write). Writing 0
/// means "no command — inverter behaves normally".
fn setpoint_reg_fam(fam: &str) -> u16 {
    if fam == "bst" {
        crate::regs::bst_control::MAX_POWER
    } else {
        crate::regs::hs_control::MAX_POWER
    }
}

impl Controller {
    /// The effective inverter family: an explicit config value wins; the
    /// "auto" default follows the poller's one-time detection (empty =
    /// not detected yet, writes are refused).
    fn effective_family(&self) -> String {
        let cfg = self.cfg.get();
        if cfg.hardware.inverter_family != "auto" {
            return cfg.hardware.inverter_family.clone();
        }
        self.telem.current().inverter_family
    }

    /// The steering setpoint register for the effective inverter family:
    /// HiSolar `0x0FD8`, BST `0xFE1D`. Use this for every system-watt setpoint
    /// request (policy, safety stop, API, benchmark) — never hardcode `0x0FD8`.
    pub fn setpoint_register(&self) -> u16 {
        setpoint_reg_fam(&self.effective_family())
    }

    /// Effective slave id: BST inverters answer on 255 unless a Store
    /// config pins a different one; HiSolar stays on the configured (1).
    fn effective_slave(&self, fam: &str, cfg: &crate::config::Config) -> u8 {
        if fam == "bst" && cfg.hardware.inverter_slave_id == crate::regs::DEFAULT_INVERTER_SLAVE {
            0xFF
        } else {
            cfg.hardware.inverter_slave_id
        }
    }
}

struct RateState {
    last_write: HashMap<u16, Instant>,
    window: VecDeque<Instant>,
}

#[derive(Clone, Default, Serialize)]
pub struct WorkerStatus {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` for the web UI.
    pub last_plain: String,
    pub snapshot_taken: bool,
    /// Last verified value per register (what the hardware confirmed).
    #[serde(skip)]
    pub verified: HashMap<u16, i32>,
    // The historical map above also serves the dead-man. Keep it separate
    // from confirmation of the latest queued setpoint.
    #[serde(skip)]
    pending_power: usize,
    #[serde(skip)]
    confirmed: Option<(ZeroCheck, i32)>,
    /// Duration of the most recent write attempt, ms (round-trip across all
    /// attached inverters), and when it finished (unix s).
    #[serde(default)]
    pub last_write_ms: Option<f64>,
    #[serde(default)]
    pub last_write_unix: u64,
}

impl Controller {
    pub fn new(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        bus: Arc<Bus>,
        state_dir: PathBuf,
    ) -> Arc<Controller> {
        let (tx, rx) = channel();
        let c = Arc::new(Controller {
            cfg,
            telem,
            bus,
            tx,
            state_dir,
            status: Mutex::new(WorkerStatus::default()),
            rate: Mutex::new(RateState {
                last_write: HashMap::new(),
                window: VecDeque::new(),
            }),
            heartbeat: Mutex::new(Instant::now()),
            startup_zeroed: Mutex::new(None),
            setpoint_template: Mutex::new(None),
            last_full_verify: Mutex::new(None),
            last_stop_zero_log: Mutex::new(None),
            last_water_reject_log: Mutex::new(None),
        });
        let c2 = c.clone();
        std::thread::Builder::new()
            .name("control".into())
            .spawn(move || c2.worker(rx))
            .expect("spawn control thread");
        let c3 = c.clone();
        std::thread::Builder::new()
            .name("deadman".into())
            .spawn(move || c3.deadman_loop())
            .expect("spawn dead-man thread");
        c
    }

    /// Record liveness of setpoint callers (policy/API).
    fn beat(&self) {
        if let Ok(mut h) = self.heartbeat.lock() {
            *h = Instant::now();
        }
    }

    /// Public liveness poke for callers that hold a setpoint steady: the
    /// dead-man watches *decisions*, not writes, so an unchanged setpoint
    /// must still beat the heart (keepalive_secs can exceed deadman_secs).
    /// Never beats during a cabinet water/wet/startup hold: while water holds
    /// the bank down, the setpoint dead-man is part of the stop defence.
    pub fn poke(&self) {
        if !self.telem.current().can.water_hold() {
            self.beat();
        }
    }

    /// Setpoint dead-man. A latched setpoint (`0x0FD8`) keeps the inverter
    /// charging or discharging until something replaces it — the register is
    /// not reset by a dead host. If the driver's own decisions stop (a wedged
    /// policy thread while the process is still alive, a caller that holds the
    /// hardware but has gone silent), zero the setpoint. The systemd
    /// `ExecStopPost` `--zero-setpoint` covers a process exit; this covers the
    /// process staying up but no longer deciding.
    fn deadman_loop(&self) {
        let mut last_zero: Option<Instant> = None;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            self.deadman_step(&mut last_zero);
        }
    }

    /// One setpoint dead-man check (separated from the 2 s thread loop so tests
    /// can drive the exact production logic synchronously).
    fn deadman_step(&self, last_zero: &mut Option<Instant>) {
        // A zeroing write that fails (inverters powered off or the bus
        // gone) is retried at this pace rather than every check.
        const RETRY: Duration = Duration::from_secs(60);
        let cfg = self.cfg.get();
        let secs = cfg.control.deadman_secs;
        if !cfg.control.writes_enabled || secs == 0 {
            *last_zero = None;
            return;
        }
        let silent = self
            .heartbeat
            .lock()
            .map(|h| h.elapsed().as_secs())
            .unwrap_or(0);
        if silent < secs {
            *last_zero = None;
            return;
        }
        let fam = self.effective_family();
        let reg = setpoint_reg_fam(&fam);
        let latched = self
            .status
            .lock()
            .map(|s| s.verified.get(&reg).copied().unwrap_or(0))
            .unwrap_or(0);
        if latched == 0 {
            *last_zero = None;
            return;
        }
        if last_zero.is_some_and(|t| t.elapsed() < RETRY) {
            return;
        }
        *last_zero = Some(Instant::now());
        self.telem.add_event(
            "error",
            "control",
            format!(
                "dead-man: no setpoint decision for {silent}s with {latched} W latched — zeroing"
            ),
        );
        // Through the worker so it is journaled and verified like any
        // other write; the "deadman" source bypasses the rate limit.
        self.enqueue(WriteRequest {
            register: reg,
            value: 0,
            source: "deadman".into(),
            reason: "dead-man: setpoint callers silent".into(),
            system_watts: true,
            phase_offsets: None,
            fast: false,
            force_bus: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn deadman_step_for_test(&self) {
        self.deadman_step(&mut None);
    }

    /// Test hook: backdate the setpoint heartbeat by `secs` so the production
    /// `deadman_step` sees a silent caller without sleeping `deadman_secs`.
    #[cfg(test)]
    pub(crate) fn backdate_heartbeat_for_test(&self, secs: u64) {
        if let Ok(mut h) = self.heartbeat.lock() {
            *h = Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap_or_else(Instant::now);
        }
    }

    /// Test hook: current setpoint heartbeat age in seconds.
    #[cfg(test)]
    pub(crate) fn heartbeat_age_for_test(&self) -> u64 {
        self.heartbeat
            .lock()
            .map(|h| h.elapsed().as_secs())
            .unwrap_or(0)
    }

    /// Enqueue a write. Never blocks; returns immediately.
    pub fn request(&self, register: u16, value: i32, source: &str, reason: &str) {
        self.enqueue(WriteRequest {
            register,
            value,
            source: source.into(),
            reason: reason.into(),
            system_watts: false,
            phase_offsets: None,
            fast: false,
            force_bus: false,
        });
    }

    /// Enqueue a write whose value is a SYSTEM-wide wattage: with several
    /// phase inverters attached the fan-out divides it per phase (live
    /// 2026-11-30: a "3000 W" charge written to all three inverters pulled
    /// ~8 kW — the register is per-phase, so the bank delivered 3x).
    pub fn request_system(&self, register: u16, watts: i32, source: &str, reason: &str) {
        self.enqueue(WriteRequest {
            register,
            value: watts,
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            phase_offsets: None,
            fast: false,
            force_bus: false,
        });
    }

    /// Real-time system-watt setpoint (frequency regulation): bypasses the
    /// planner write rate limits and uses the cached block template between
    /// periodic full read-modify-write verifications. When the setpoint has
    /// not changed since the last confirmed value, skips the bus write
    /// entirely (a verified result still beats the dead-man; a rejected or
    /// failed write never does).
    pub fn request_system_fast(&self, register: u16, watts: i32, source: &str, reason: &str) {
        self.enqueue(WriteRequest {
            register,
            value: watts,
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            phase_offsets: None,
            fast: true,
            force_bus: false,
        });
    }

    /// Like [`Self::request_system_fast`], but always writes on the wire
    /// even when the setpoint is unchanged and `skip_noop_writes` is set.
    pub fn request_system_fast_verified(
        &self,
        register: u16,
        watts: i32,
        source: &str,
        reason: &str,
    ) {
        self.enqueue(WriteRequest {
            register,
            value: watts,
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            phase_offsets: None,
            fast: true,
            force_bus: true,
        });
    }

    /// `request_system` with a per-phase split: `offsets` is added to the
    /// equal third on each inverter port (phasebal.rs).
    pub fn request_system_split(
        &self,
        register: u16,
        watts: i32,
        offsets: [i32; 3],
        source: &str,
        reason: &str,
    ) {
        self.enqueue(WriteRequest {
            register,
            value: watts,
            source: source.into(),
            reason: reason.into(),
            system_watts: true,
            phase_offsets: Some(offsets),
            fast: false,
            force_bus: false,
        });
    }

    /// The phase map is configured in `hardware.inverter_ports` order, but
    /// the bus's attach order can differ: a port re-attached by the re-probe
    /// lands at the end of the list. Re-key the map by port path before the
    /// balancer uses it, so a late-attached inverter does not take another
    /// phase's share until a restart.
    pub fn phase_map(&self, phases: &[u8; 3]) -> [u8; 3] {
        let cfg = self.cfg.get();
        crate::phasebal::resolve_phase_map(
            &cfg.hardware.inverter_ports,
            &self.bus.port_paths(),
            phases,
        )
    }

    /// Derated setpoint for a *user-requested* setpoint (API/manual). The
    /// policy path derates upstream in policy.rs; a direct MQTT/REST command
    /// must go through the same protection, so it is clamped here before it
    /// can reach the worker. Protection-blocked directions become 0.
    pub fn request_system_derated(
        &self,
        watts: i32,
        source: &str,
        reason: &str,
    ) -> crate::derate::Verdict {
        let cfg = self.cfg.get();
        let st = self.telem.current();
        let v = crate::derate::apply(
            &cfg.policy.derate,
            watts,
            st.battery.soc_percent,
            st.battery.temp_min_c,
            st.battery.temp_max_c,
            st.battery.cell_min_mv,
            st.battery.charge_blocked,
            &crate::derate::DerateSource::User,
        );
        let v = crate::derate::apply_current_caps(
            &cfg.policy.derate,
            v,
            &st,
            crate::telemetry::now_unix(),
        );
        let fam = self.effective_family();
        self.enqueue(WriteRequest {
            register: setpoint_reg_fam(&fam),
            value: v.watts,
            source: source.into(),
            reason: if v.clamped {
                format!(
                    "{reason} (derated {} -> {} W: {})",
                    watts,
                    v.watts,
                    v.summary()
                )
            } else {
                reason.into()
            },
            system_watts: true,
            phase_offsets: None,
            fast: false,
            force_bus: false,
        });
        v
    }

    pub fn status(&self) -> WorkerStatus {
        let mut s = self.status.lock().unwrap().clone();
        s.writes_enabled = self.cfg.get().control.writes_enabled;
        s
    }

    fn enqueue(&self, req: WriteRequest) {
        if matches!(
            req.register,
            crate::regs::hs_control::MAX_POWER | crate::regs::bst_control::MAX_POWER
        ) {
            let mut st = self.status.lock().unwrap();
            st.pending_power += 1;
            st.confirmed = None;
        }
        // A disconnected worker cannot confirm a write.
        let _ = self.tx.send(req);
    }

    fn power_context(&self) -> Option<ZeroCheck> {
        let cfg = self.cfg.get();
        let family = self.effective_family();
        let slave = self.effective_slave(&family, &cfg);
        let mapping = self.bus.current_mapping()?;
        let configured = configured_ports(&cfg.hardware);
        let paths = self.bus.port_paths();
        let sleep = self.telem.current().sleep;
        if sleep.sleeping
            || !cfg.control.writes_enabled
            || configured.is_empty()
            || paths.iter().filter(|p| !p.is_empty()).count() != configured.len()
            || configured
                .iter()
                .enumerate()
                .any(|(i, p)| p.is_empty() || configured[..i].contains(p) || !paths.contains(p))
            || self.bus.current_mapping() != Some(mapping)
        {
            return None;
        }
        Some(ZeroCheck {
            since: sleep.since,
            mapping,
            configured: configured.to_vec(),
            family,
            slave,
        })
    }

    fn worker(&self, rx: Receiver<WriteRequest>) {
        for req in rx {
            let power = matches!(
                req.register,
                crate::regs::hs_control::MAX_POWER | crate::regs::bst_control::MAX_POWER
            );
            let context = if power { self.power_context() } else { None };
            let t0 = Instant::now();
            let rec = self.process(&req);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            self.journal(&rec);
            let mut st = self.status.lock().unwrap();
            st.last_result = format!(
                "{} {}={} -> {}",
                rec.register, rec.name, rec.value, rec.result
            );
            st.last_plain = plain_write_result(&rec);
            st.write_count += 1;
            st.last_write_ms = Some(elapsed_ms);
            st.last_write_unix = crate::telemetry::now_unix();
            st.snapshot_taken |= rec.result == "written+verified";
            if rec.result == "written+verified" {
                st.verified.insert(req.register, req.value);
            }
            if power {
                st.pending_power = st.pending_power.saturating_sub(1);
                if st.pending_power == 0
                    && rec.result == "written+verified"
                    && !(rec.value == 0 && req.phase_offsets.is_some_and(|o| o != [0; 3]))
                {
                    st.confirmed = context.map(|key| (key, rec.value));
                }
            }
            let snap = st.clone();
            drop(st);
            // Only a setpoint that actually reached and verified on hardware
            // proves the caller's setpoint decision is running. Rejected,
            // dry-run, rate-limited or failed requests must NOT beat the
            // dead-man — otherwise a rejected 0 W retry loop (or wrong-register
            // retry on BST) keeps a latched non-zero setpoint alive forever.
            // Callers holding a steady verified setpoint use `poke()` (which
            // itself refuses to beat during water holds). Heartbeat lock is
            // taken only after `status` has been released.
            if power && req.system_watts && rec.result == "written+verified" {
                self.beat();
            }
            self.telem.update(|s| {
                s.control.writes_enabled = self.cfg.get().control.writes_enabled;
                s.control.write_count = snap.write_count;
                s.control.last_result = snap.last_result.clone();
                s.control.last_plain = snap.last_plain.clone();
                s.control.snapshot_taken = snap.snapshot_taken;
                s.control.last_write_ms = snap.last_write_ms;
            });
        }
    }

    fn process(&self, req: &WriteRequest) -> WriteRecord {
        let cfg = self.cfg.get();
        let mut rec = WriteRecord {
            ts: crate::telemetry::now_unix(),
            source: req.source.clone(),
            register: format!("{:#06x}", req.register),
            name: String::new(),
            value: req.value,
            result: String::new(),
            reason: req.reason.clone(),
        };
        // Gate 1: writable table. The auto family must be detected first —
        // writes before detection would go nowhere. BST keeps only the
        // steering setpoint: the vendor's MPPT/battery-max/AC-toggle entries
        // are error stubs in its driver (binary-verified), and its
        // charge-voltage register (0xA08D) is left alone until a Store
        // window validates it.
        let fam = self.effective_family();
        if fam.is_empty() {
            rec.result = "rejected: inverter family not detected yet".into();
            self.telem.add_event(
                "info",
                "control",
                format!(
                    "rejected write {:#06x}={} ({}): inverter family not detected yet",
                    req.register, req.value, req.source
                ),
            );
            return rec;
        }
        let bst = fam == "bst";
        let Some(spec) = reg_spec_for(bst, req.register) else {
            rec.result = "rejected: register not in writable table".into();
            self.telem.add_event(
                "warn",
                "control",
                format!(
                    "rejected write {:#06x}={} ({}): not writable",
                    req.register, req.value, req.source
                ),
            );
            return rec;
        };
        rec.name = spec.name.into();
        // The HiSolar inverter rejects FC06 writes to the 0x0FD8..0x0FDD
        // setpoint block (verified live); it accepts the vendor's FC16 block
        // write. Registers inside it fan out to every phase inverter. The
        // BST inverters take the opposite shape: FC06 single-register
        // writes of the sign-inverted setpoint (0xFE1D), fanned out per
        // port the same way.
        const BLK_START: u16 = 0x0FD8;
        const BLK_LEN: u16 = 6; // 0x0FD8..0x0FDD
        let in_block = !bst && req.register >= BLK_START && req.register < BLK_START + BLK_LEN;
        let mapping = (req.register == setpoint_reg_fam(&fam)).then(|| self.bus.pin_mapping());
        let fanout = self.bus.len() > 1
            && (in_block || (bst && req.register == crate::regs::bst_control::MAX_POWER));
        // Gate 2: range. A system-wide wattage is checked against the
        // per-phase limit x phase count; the fan-out below divides it.
        let phases = if fanout { self.bus.len() as i32 } else { 1 };
        let (lo, hi) = if req.system_watts {
            (
                spec.min.saturating_mul(phases),
                spec.max.saturating_mul(phases),
            )
        } else {
            (spec.min, spec.max)
        };
        if req.value < lo || req.value > hi {
            rec.result = format!("rejected: out of range {lo}..{hi}");
            self.telem.add_event(
                "warn",
                "control",
                format!(
                    "rejected write {}={} ({}): out of range {lo}..{hi}",
                    spec.name, req.value, req.source
                ),
            );
            return rec;
        }
        // Water interlock (above every caller source: policy, API raw write,
        // MQTT, external directives, fast lane, benchmark):
        //   * while any water hold is active (confirmed alarm, pre-alarm wet,
        //     or fail-closed startup water status not yet known), refuse every
        //     non-zero setpoint — including a `value == 0` request whose
        //     `phase_offsets` would fan out to non-zero per-phase watts;
        //   * during a confirmed water alarm (`water_since != 0`) refuse all
        //     other writable registers too (AC output `0x0FD3 = 1`, boost,
        //     charge voltages and non-zero power caps must not energize or
        //     enable power into a wet cabinet).
        // Zeroing the family setpoint register (`0x0FD8` or `0xFE1D` -> 0,
        // zero offsets) is always allowed and bypasses rate limits via
        // SAFETY_SOURCE/deadman as before. Placed before hard-limit events and
        // Gate 3 rate accounting so refusals neither spam clamp events nor
        // consume the caller's rate budget. Runs before Gate 4 so refusals
        // are reported as refusals (never "would-write") and never touch the bus.
        let can = self.telem.current().can;
        if can.water_hold() {
            let set_reg = setpoint_reg_fam(&fam);
            let alarm = can.water_since != 0;
            let nonzero_offsets = req.phase_offsets.is_some_and(|o| o.iter().any(|&x| x != 0));
            let refuse = if req.register == set_reg {
                req.value != 0 || nonzero_offsets
            } else {
                alarm
            };
            if refuse {
                let why = if alarm {
                    "water in the battery cabinet".to_string()
                } else {
                    "cabinet water protection hold (wet sensor or cabinet dry status not yet confirmed)"
                        .to_string()
                };
                rec.result = format!("rejected: {why}");
                let mut last = self.last_water_reject_log.lock().unwrap();
                let due = last
                    .as_ref()
                    .map(|(t, prev)| t.elapsed() >= Duration::from_secs(10) || prev != &rec.result)
                    .unwrap_or(true);
                if due {
                    self.telem.add_event(
                        "warn",
                        "control",
                        format!(
                            "refused write {:#06x}={} ({}): {why}",
                            req.register, req.value, req.source
                        ),
                    );
                    *last = Some((Instant::now(), rec.result.clone()));
                }
                return rec;
            }
        }
        // Gate 2b: hard limits. A violating setpoint is lowered rather than
        // refused, because refusing would leave the previous one latched.
        let value = match self.hard_limited(req, phases) {
            Ok((value, why)) => {
                if let Some(why) = why {
                    rec.reason = format!(
                        "hard limit ({why}): {} -> {value}; {}",
                        req.value, rec.reason
                    );
                    self.telem.add_event(
                        "warn",
                        "control",
                        format!(
                            "hard limit ({why}): {}={} lowered to {value} ({})",
                            spec.name, req.value, req.source
                        ),
                    );
                }
                rec.value = value;
                value
            }
            Err(why) => {
                rec.result = format!("rejected: {why}");
                self.telem.add_event(
                    "warn",
                    "control",
                    format!(
                        "rejected write {}={} ({}): {why}",
                        spec.name, req.value, req.source
                    ),
                );
                return rec;
            }
        };
        // Gate 3: rate limits (planner/API budget; safety and real-time
        // balancing writes have their own cadence and are never queued
        // behind a 5 s planner interval).
        if let Err(why) = self.rate_check(
            req.register,
            cfg.control.min_write_interval_ms,
            cfg.control.max_writes_per_minute,
            req.fast
                || req.source == "rollback"
                || req.source == "deadman"
                || req.source == SAFETY_SOURCE,
        ) {
            rec.result = format!("rejected: {why}");
            self.telem.add_event(
                "warn",
                "control",
                format!(
                    "rate-limited write {}={} ({}): {why}",
                    spec.name, req.value, req.source
                ),
            );
            return rec;
        }
        // Gate 4: writes enabled?
        if !cfg.control.writes_enabled {
            rec.result = "would-write".into();
            self.telem.add_event(
                "info",
                "control",
                format!(
                    "DRY-RUN write {}={} ({}, {}): not sent (control.writes_enabled=false)",
                    spec.name, req.value, req.source, req.reason
                ),
            );
            return rec;
        }
        // Gate 5: snapshot before the first real write.
        if req.source != "rollback" {
            if let Err(e) = self.ensure_snapshot() {
                rec.result = format!("error: snapshot failed: {e}");
                self.telem.add_event(
                    "error",
                    "control",
                    format!("snapshot failed: {e}; write aborted"),
                );
                return rec;
            }
        }
        // Gate 6: write + read-back verify.
        let slave = self.effective_slave(&fam, &cfg);
        // Response budget per request, measured after the request has left
        // the UART (modbus::read_frame). Defaults to 1500 ms: the real
        // inverters answer slower than the bench fakes.
        let timeout = Duration::from_millis(cfg.control.inverter_timeout_ms.clamp(200, 10_000));
        // Startup gate (issue #23): 0x0FD8 stays latched in the inverters
        // across a driver restart, and a cold boot can expose a latched
        // value before any host has spoken Modbus. Before the first
        // non-zero setpoint after startup or wake reaches the hardware, zero the
        // register on every inverter and verify it reads back 0.
        if let Some(generation) = mapping.as_deref() {
            let split = !bst
                && phases == 3
                && req.system_watts
                && value == req.value
                && req.phase_offsets.is_some_and(|o| o != [0; 3]);
            if value != 0 || split {
                if let Err(why) = self.ensure_startup_zero(&cfg, &fam, slave, timeout, *generation)
                {
                    rec.result = format!("STOP_ZERO: {why}; non-zero request blocked");
                    return rec;
                }
            }
            // Check after potentially slow startup readbacks, also for phase-only orders.
            if value != 0 || split {
                let can = &self.telem.current().can;
                if can.water_hold() {
                    rec.result = "rejected: cabinet water protection hold".into();
                    return rec;
                }
                if !self.telem.bank_ready(cfg.hardware.can_poll) {
                    rec.result = "rejected: incomplete or stale BAK bank".into();
                    return rec;
                }
            }
        }
        if bst {
            // BST steering: FC06 the sign-inverted per-phase setpoint to
            // every port, verify with a decoded read-back (the vendor's
            // SetMaximumPower + ReadControlData shape).
            let per = if req.system_watts && phases > 1 {
                value / phases
            } else {
                value
            };
            let raw = match crate::regs::bst_encode_setpoint(per) {
                Ok(r) => r,
                Err(e) => {
                    rec.result = format!("rejected: {e}");
                    self.telem.add_event(
                        "warn",
                        "control",
                        format!("rejected bst setpoint {per} ({}): {e}", req.source),
                    );
                    return rec;
                }
            };
            let mut ok = 0;
            let mut fails = Vec::new();
            // count=1 FC03 is refused client-side; 0xFE1D is the last word
            // of the FC03-readable 0xFE06 x24 block, so read (0xFE1C, 2).
            let (rbase, rcount) = crate::modbus::pair_window(spec.addr);
            for idx in self.bus.port_indices() {
                let v = self
                    .bus
                    .write_single_at(idx, slave, spec.addr, raw, timeout)
                    .and_then(|_| {
                        self.bus
                            .read_block_at_retry(idx, slave, rbase, rcount, timeout)
                    });
                match v {
                    Ok(b)
                        if crate::modbus::block_word(&b, rbase, spec.addr)
                            .is_some_and(|w| crate::regs::bst_decode_setpoint(w) == per) =>
                    {
                        ok += 1
                    }
                    Ok(b) => fails.push(format!("inv{idx}: read-back {b:?}")),
                    Err(e) => fails.push(format!("inv{idx}: {e}")),
                }
            }
            if fails.is_empty() && ok > 0 {
                rec.result = "written+verified".into();
                let split = if req.system_watts {
                    format!(" ({} W/phase x {phases})", per)
                } else {
                    String::new()
                };
                self.telem.add_event(
                    "info",
                    "control",
                    format!(
                        "write {}={}{} ({}, {}) verified on {ok} inverter(s)",
                        spec.name, req.value, split, req.source, req.reason
                    ),
                );
            } else if ok > 0 {
                rec.result = format!("partial: {ok} ok, {fails:?}");
                self.telem.add_event(
                    "warn",
                    "control",
                    format!(
                        "write {}={} partial: {ok} ok; {fails:?}",
                        spec.name, req.value
                    ),
                );
            } else {
                rec.result = format!("error: all inverters failed: {fails:?}");
                self.telem.add_event(
                    "error",
                    "control",
                    format!(
                        "write {}={} failed on all inverters: {fails:?}",
                        spec.name, req.value
                    ),
                );
            }
            return rec;
        }
        let raw = (value as i64 & 0xFFFF) as u16;
        // Use read-modify-write on the 6-register setpoint block for any
        // register inside it, FC06 for everything else.
        if fanout {
            // Fan out the setpoint to every inverter (vendor does the same).
            // Each port is written and read back inside the same quiet
            // window under the bus lock; no separate read pass.
            // A system-wide wattage is divided per phase first: the bank
            // delivers phases x register value otherwise.
            let per = if req.system_watts {
                value / phases
            } else {
                value
            };
            let per_raw = (per as i64 & 0xFFFF) as u16;
            // Per-phase split: only for the setpoint itself, with all three
            // phase inverters attached, and when no gate changed the value
            // the split was made for.
            let split = req
                .phase_offsets
                .filter(|_| {
                    req.system_watts
                        && req.register == setpoint_reg_fam(&fam)
                        && phases == 3
                        && value == req.value
                })
                .map(|off| split_setpoints(per, off, spec.min, spec.max));
            let split_raw = split.map(|sp| sp.map(|w| (w as i64 & 0xFFFF) as u16));
            let fast_eligible = req.fast && split_raw.is_none() && req.register == 0x0FD8;
            let template = if fast_eligible {
                *self.setpoint_template.lock().unwrap()
            } else {
                None
            };
            let verify_due =
                !fast_eligible
                    || !self.last_full_verify.lock().unwrap().is_some_and(|t| {
                        t.elapsed().as_secs() < cfg.control.fast_verify_secs.max(2)
                    });
            // No-op fast update: the register already holds this value from a
            // recent verified write, so only beat the dead-man.
            if fast_eligible
                && !verify_due
                && !req.force_bus
                && cfg.control.skip_noop_writes
                && self.status.lock().unwrap().verified.get(&req.register) == Some(&req.value)
            {
                rec.result = "written+verified".into();
                return rec;
            }
            let use_fast = fast_eligible && !verify_due && template.is_some();
            let results = if use_fast {
                self.bus.write_setpoint_fast(
                    slave,
                    BLK_START,
                    BLK_LEN,
                    req.register,
                    per_raw,
                    &template.unwrap(),
                    timeout,
                )
            } else {
                crate::modbus::probe(&format!(
                    "write_setpoint_all enter ports={:?}",
                    self.bus.port_indices()
                ));
                self.bus.write_setpoint_all(
                    slave,
                    BLK_START,
                    BLK_LEN,
                    req.register,
                    per_raw,
                    split_raw.as_ref().map(|v| v.as_slice()),
                    timeout,
                    cfg.control.skip_noop_writes,
                )
            };
            let mut ok = 0;
            let mut fails = Vec::new();
            for (i, r) in &results {
                match r {
                    Ok(()) => ok += 1,
                    Err(e) => fails.push(format!("inv{i}: {e}")),
                }
            }
            if results.is_empty() {
                fails.push("no inverter ports attached".into());
            }
            if fails.is_empty() {
                if !use_fast {
                    *self.last_full_verify.lock().unwrap() = Some(Instant::now());
                }
                if req.register == 0x0FD8 {
                    let mut tpl = self.setpoint_template.lock().unwrap();
                    if let Some(t) = tpl.as_mut() {
                        t[0] = per_raw;
                        t[5] = per_raw;
                    }
                }
                rec.result = "written+verified".into();
                let split = match split {
                    Some(sp) => format!(" ({} / {} / {} W on the phases)", sp[0], sp[1], sp[2]),
                    None if req.system_watts => format!(" ({} W/phase x {phases})", per),
                    None => String::new(),
                };
                self.telem.add_event(
                    "info",
                    "control",
                    format!(
                        "write {}={}{} ({}, {}) verified on {ok} inverter(s)",
                        spec.name, req.value, split, req.source, req.reason
                    ),
                );
            } else if ok > 0 {
                rec.result = format!("partial: {ok} ok, {fails:?}");
                self.telem.add_event(
                    "warn",
                    "control",
                    format!(
                        "write {}={} partial: {ok} ok; {fails:?}",
                        spec.name, req.value
                    ),
                );
            } else {
                rec.result = format!("error: all inverters failed: {fails:?}");
                self.telem.add_event(
                    "error",
                    "control",
                    format!(
                        "write {}={} failed on all inverters: {fails:?}",
                        spec.name, req.value
                    ),
                );
            }
            return rec;
        }
        let write_res: Result<(), String> = if in_block {
            match self.bus.read_holding(slave, BLK_START, BLK_LEN, timeout) {
                Ok(b) if b.len() as u16 >= BLK_LEN * 2 => {
                    let mut vals: Vec<u16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    vals[(req.register - BLK_START) as usize] = raw;
                    // Same signed-cap rule as bus::write_setpoint_all:
                    // 0x0FDD (idx 5) must equal the setpoint — a positive
                    // cap blocks discharge entirely, 0 blocks charging
                    // (live-verified 2026-11-29 / 2026-12-01).
                    if req.register == 0x0FD8 && vals[5] != raw {
                        vals[5] = raw;
                    }
                    self.bus.write_block(slave, BLK_START, &vals, timeout)
                }
                Ok(b) => Err(format!("short read of setpoint block: {}B", b.len())),
                Err(e) => Err(format!("read setpoint block: {e}")),
            }
        } else {
            self.bus.write_single(slave, req.register, raw, timeout)
        };
        let verified: Result<(), String> = match write_res {
            Err(e) => Err(format!("write failed: {e}")),
            // Out-of-block registers (0x0FD3 AC toggle etc.) are not
            // FC03-readable as a block; write_single already validated
            // the 8-byte FC06 echo of address AND value (same rule as
            // rollback()).
            Ok(()) if !in_block => Ok(()),
            // count=1 FC03 is refused client-side, so read the 6-word
            // setpoint block back and pick req.register out of it. Sleep a
            // real post-RX gap first: `note_frame` timestamps TX drain (not
            // last RX byte), so `read_registers_quiet`'s `idle_for` check can
            // see >gap and transmit within ~1 ms of the FC16 echo finishing.
            // On live hardware the identical 0x0FD8 x6 read answered before
            // every FC16 and timed out after every one without this gap.
            Ok(()) => {
                std::thread::sleep(crate::modbus::frame_gap().max(Duration::from_millis(60)));
                self.bus
                    .read_holding_at(0, slave, BLK_START, BLK_LEN, timeout)
                    .map_err(|e| format!("read-back failed: {e}"))
                    .and_then(|b| {
                        if crate::modbus::block_word(&b, BLK_START, req.register) == Some(raw) {
                            Ok(())
                        } else {
                            Err(format!("read-back mismatch (block {b:?})"))
                        }
                    })
            }
        };
        match verified {
            Ok(()) => {
                rec.result = "written+verified".into();
                self.telem.add_event(
                    "info",
                    "control",
                    format!(
                        "write {}={} ({}, {}) verified",
                        spec.name, req.value, req.source, req.reason
                    ),
                );
            }
            Err(e) => {
                rec.result = format!("error: {e}");
                self.telem.add_event(
                    "error",
                    "control",
                    format!(
                        "write {}={} ({}, {}) failed verification: {e}",
                        spec.name, req.value, req.source, req.reason
                    ),
                );
            }
        }
        rec
    }

    /// Re-arm after each physical Sleep. Only a fresh read-back from every
    /// configured port admits a non-zero setpoint for this wake cycle.
    fn ensure_startup_zero(
        &self,
        cfg: &crate::config::Config,
        fam: &str,
        slave: u8,
        timeout: Duration,
        mapping: u64,
    ) -> Result<(), String> {
        let mut done = self.startup_zeroed.lock().unwrap();
        let sleep = self.telem.current().sleep;
        let paths = self.bus.port_paths();
        // Match Poller?s single-port fallback.
        let expected = configured_ports(&cfg.hardware);
        let attached = paths.iter().filter(|p| !p.is_empty()).count();
        let missing: Vec<&str> = expected
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                !p.is_empty()
                    && (expected[..*i].contains(p) || !paths.iter().any(|live| live == p.as_str()))
            })
            .map(|(_, p)| p.as_str())
            .collect();
        let all_present = !expected.is_empty()
            && attached == expected.len()
            && attached > 0
            && missing.is_empty();
        let unchanged = || {
            let live = self.cfg.get();
            let telem_now = self.telem.current();
            let after = telem_now.sleep;
            !after.sleeping
                && !telem_now.can.water_hold()
                && after.since == sleep.since
                && configured_ports(&live.hardware) == expected
                && self.effective_family() == fam
                && self.effective_slave(fam, &live) == slave
                && live.control.writes_enabled
        };
        if sleep.sleeping || !all_present || !unchanged() {
            *done = None;
            if sleep.sleeping {
                return Err("inverters are sleeping".into());
            }
            if !all_present {
                let msg = if expected.is_empty() || attached == 0 {
                    "no inverter ports attached".to_string()
                } else {
                    format!(
                        "configured inverter port(s) missing or duplicated: {} ({attached}/{} present) — check hardware.inverter_ports or wake sleeping inverters",
                        missing.join(", "),
                        expected.len()
                    )
                };
                // Surface the root cause in logs/MQTT at most once a minute
                // (previously this returned false silently and hid missing
                // or unpopulated configured ports behind generic STOP_ZEROs).
                let mut last = self.last_stop_zero_log.lock().unwrap();
                let due = last
                    .as_ref()
                    .map(|(t, prev)| t.elapsed() >= Duration::from_secs(60) || prev != &msg)
                    .unwrap_or(true);
                if due {
                    self.telem
                        .add_event("error", "control", format!("STOP_ZERO: {msg}"));
                    *last = Some((Instant::now(), msg.clone()));
                }
                return Err(msg);
            }
            return Err("configuration, family or power state changed during zero check".into());
        }
        let key = ZeroCheck {
            since: sleep.since,
            mapping,
            configured: expected.to_vec(),
            family: fam.to_owned(),
            slave,
        };
        if done.as_ref() == Some(&key) {
            return Ok(());
        }
        let mut ok = 0;
        if fam == "bst" {
            // BST: FC06 zero + read-back per port (count=1 FC03 is refused
            // client-side, so read the (0xFE1C, 0xFE1D) pair).
            let set_reg = crate::regs::bst_control::MAX_POWER;
            let (rbase, rcount) = crate::modbus::pair_window(set_reg);
            for idx in self.bus.port_indices() {
                let v = self
                    .bus
                    .write_single_at(idx, slave, set_reg, 0, timeout)
                    .and_then(|_| {
                        self.bus
                            .read_block_at_retry(idx, slave, rbase, rcount, timeout)
                    });
                match v {
                    Ok(b) if crate::modbus::block_word(&b, rbase, set_reg) == Some(0) => ok += 1,
                    Ok(b) => self.telem.add_event(
                        "warn",
                        "control",
                        format!("startup zero inv{idx}: reads {b:?}, expected 0"),
                    ),
                    Err(e) => self.telem.add_event(
                        "warn",
                        "control",
                        format!("startup zero inv{idx} failed: {e}"),
                    ),
                }
            }
            let complete = ok == attached && unchanged();
            *done = complete.then_some(key);
            return if complete {
                Ok(())
            } else {
                Err(format!(
                    "BST setpoint zeroing incomplete ({ok}/{attached} verified)"
                ))
            };
        }
        let results = self.bus.write_setpoint_all(
            slave,
            0x0FD8,
            6,
            setpoint_reg_fam(fam),
            0,
            None,
            timeout,
            cfg.control.skip_noop_writes,
        );
        let mut fails = Vec::new();
        for (i, r) in &results {
            match r {
                Ok(()) => match self.bus.read_holding_at(*i, slave, 0x0FD8, 6, timeout) {
                    Ok(b) if b.len() >= 2 && u16::from_be_bytes([b[0], b[1]]) == 0 => ok += 1,
                    Ok(_) => fails.push(format!("inv{i}: setpoint not 0 after zeroing")),
                    Err(e) => fails.push(format!("inv{i}: zero read-back failed: {e}")),
                },
                Err(e) => fails.push(format!("inv{i}: {e}")),
            }
        }
        if results.is_empty() {
            fails.push("no inverter ports attached".into());
        }
        let complete = unchanged() && fails.is_empty() && ok == attached;
        if complete {
            self.telem.add_event(
                "info",
                "control",
                format!("startup: zeroed and verified the setpoint on {ok} inverter(s)"),
            );
        } else {
            self.telem.add_event(
                "error",
                "control",
                format!(
                    "STOP_ZERO: setpoint zeroing incomplete ({ok}/{attached} verified): {fails:?}; power blocked"
                ),
            );
        }
        *done = complete.then_some(key);
        if complete {
            Ok(())
        } else {
            Err(format!(
                "setpoint zeroing incomplete ({ok}/{attached} verified): {fails:?}"
            ))
        }
    }

    /// The register value the hard limits allow for this request, and why it
    /// differs from the requested one. (Ported from Hannes Westman's fork.)
    fn hard_limited(
        &self,
        req: &WriteRequest,
        phases: i32,
    ) -> Result<(i32, Option<String>), String> {
        use crate::regs::hs_control::BAT_MAX_POWER;
        let limits = self.cfg.limits();
        // Family-aware setpoint register: hardcoding HiSolar 0x0FD8 here
        // refused every BST 0xFE1D setpoint as "locked by the hard limits".
        let max_power_reg = setpoint_reg_fam(if self.effective_family() == "bst" {
            "bst"
        } else {
            "hisolar"
        });
        // Register values are plain watts (system-wide or per phase).
        let per_unit = if req.system_watts { 1 } else { phases };
        match req.register {
            r if r == max_power_reg => {
                let soc = crate::hardlimits::usable_soc(
                    &self.telem.current(),
                    crate::telemetry::now_unix(),
                );
                let (watts, why) = limits.gate(req.value.saturating_mul(per_unit), soc);
                Ok((
                    if why.is_some() {
                        watts / per_unit
                    } else {
                        req.value
                    },
                    why,
                ))
            }
            // A cap only: it cannot move energy, but must not exceed ours.
            BAT_MAX_POWER => {
                let top = limits.current().max_power_w / per_unit;
                let value = req.value.clamp(-top, top);
                Ok((
                    value,
                    (value != req.value).then(|| "power cap above the maximum".into()),
                ))
            }
            // Charge voltages and switches could defeat the level limits.
            _ => Err("register is locked by the hard limits".into()),
        }
    }

    fn rate_check(
        &self,
        register: u16,
        min_interval_ms: u64,
        max_per_min: u32,
        bypass: bool,
    ) -> Result<(), String> {
        if bypass {
            return Ok(());
        }
        let mut st = self.rate.lock().unwrap();
        let now = Instant::now();
        while st
            .window
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
        {
            st.window.pop_front();
        }
        if st.window.len() >= max_per_min as usize {
            return Err(format!("global budget {max_per_min}/min exhausted"));
        }
        if let Some(last) = st.last_write.get(&register) {
            if now.duration_since(*last) < Duration::from_millis(min_interval_ms) {
                return Err(format!(
                    "min interval {min_interval_ms}ms for {register:#06x}"
                ));
            }
        }
        st.last_write.insert(register, now);
        st.window.push_back(now);
        Ok(())
    }

    // Rate-limit state lives behind its own mutex (worker is single-threaded
    // but status() reads from other threads).
    fn ensure_snapshot(&self) -> Result<(), String> {
        let path = self.state_dir.join("prerollback.json");
        if path.exists() {
            return Ok(());
        }
        if !self.bus.is_connected() {
            return Err("bus not connected yet".into());
        }
        let cfg = self.cfg.get();
        let fam = self.effective_family();
        let slave = self.effective_slave(&fam, &cfg);
        // The inverter answers a block read far more reliably than a burst of
        // single reads (single reads of 0x0FD8 timed out live). Live probe
        // 2026-11-29: FC03 0x0FD8 x6 (the setpoint block) answers on all
        // three inverters; the wider 0x0FD3..0x0FE0 span does NOT (0x0FD3 is
        // the write-only AC toggle and the device refuses the read), so the
        // snapshot covers the setpoint block only. Registers outside it are
        // deliberately NOT snapshotted: a placeholder read of 0 would make
        // rollback WRITE 0 into registers it never touched (e.g. a charging
        // voltage). Single-register FC03 reads are not attempted anywhere on
        // HiSolar: the inverter frames requests by 8 bytes and a 7-byte
        // request desynchronises the answer (docs/REGISTERS.md, RTU framing
        // quirks). BST differs: its vendor ReadControlData reads 0xFE1D,
        // so the BST snapshot holds just that one register (raw, i.e.
        // sign-inverted; rollback restores register contents as-is). Our
        // FC03 client refuses count=1, so read the aligned pair
        // (0xFE1C, 0xFE1D) — both inside 0xFE06 x24 — and keep 0xFE1D below.
        let timeout = Duration::from_millis(3000);
        let mut snap = serde_json::Map::new();
        let (blk_start, blk_len): (u16, u16) = if fam == "bst" {
            crate::modbus::pair_window(crate::regs::bst_control::MAX_POWER)
        } else {
            (0x0FD8, 6) // FC16 write target
        };
        let writable: Vec<(u16, &'static str)> = if fam == "bst" {
            BST_WRITABLE.iter().map(|s| (s.addr, s.name)).collect()
        } else {
            HS_WRITABLE.iter().map(|s| (s.addr, s.name)).collect()
        };
        let blk = self
            .bus
            .read_holding(slave, blk_start, blk_len, timeout)
            .map_err(|e| format!("read block {blk_start:#06x}..: {e}"))?;
        if (blk.len() as u16) < blk_len * 2 {
            return Err(format!("short block read: {}B", blk.len()));
        }
        let words: Vec<u16> = blk
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        if blk_start == 0x0FD8 && words.len() >= 6 {
            *self.setpoint_template.lock().unwrap() =
                Some([words[0], words[1], words[2], words[3], words[4], words[5]]);
        }
        for (addr, _name) in &writable {
            if *addr >= blk_start && *addr < blk_start + blk_len {
                let v = words[(addr - blk_start) as usize];
                snap.insert(format!("{:#06x}", addr), serde_json::Value::from(v));
            }
            // Outside the setpoint block (0x0FD3 AC toggle, 0x0FE0 charge
            // voltage 2, 0x0FF6 boost): not FC03-readable live, not written
            // by the policy path - skip. Rollback restores what it knows.
        }
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(snap))
            .map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        self.telem.add_event(
            "info",
            "control",
            format!("pre-write snapshot saved to {}", path.display()),
        );
        Ok(())
    }

    /// Read-only holding-register read via the bus (fc 0x03). Used by the
    /// read_register command for window validation; never writes.
    pub fn read_holding(&self, register: u16, count: u16) -> Result<String, String> {
        let cfg = self.cfg.get();
        let slave = cfg.hardware.inverter_slave_id;
        let b = self
            .bus
            .read_holding(slave, register, count, Duration::from_millis(2000))?;
        let hex: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
        let mut regs = Vec::new();
        for chunk in b.chunks(2) {
            if chunk.len() == 2 {
                regs.push(u16::from_be_bytes([chunk[0], chunk[1]]).to_string());
            }
        }
        let out = format!(
            "{register:#06x} +{count}: {} (dec: {})",
            hex.join(" "),
            regs.join(", ")
        );
        self.telem
            .add_event("info", "control", format!("read {out}"));
        Ok(out)
    }

    /// Restore the pre-write snapshot and return to a safe state.
    /// Bypasses rate limits; never bypasses verification.
    pub fn rollback(&self) -> Result<String, String> {
        let cfg = self.cfg.get();
        if !cfg.control.writes_enabled {
            return Err(
                "rollback refused: control.writes_enabled is false (read-only mode)".into(),
            );
        }
        if self.telem.current().can.water_hold() {
            return Err("rollback refused: cabinet water protection hold is active".into());
        }
        if self.telem.current().sleep.sleeping {
            return Err("rollback refused: inverters are switched off (sleeping)".into());
        }
        let path = self.state_dir.join("prerollback.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("no snapshot at {}: {e}", path.display()))?;
        let snap: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let fam = self.effective_family();
        if fam.is_empty() {
            return Err("rollback refused: inverter family not detected yet".into());
        }
        let bst = fam == "bst";
        let slave = self.effective_slave(&fam, &cfg);
        let timeout = Duration::from_millis(2000);
        // The HiSolar inverter rejects FC06 writes to the 0x0FD8..0x0FDD setpoint
        // block, so restore that block with one FC16 per port and everything
        // else with FC06. On BST only 0xFE1D (FC06 single write) is writable.
        const BLK_START: u16 = 0x0FD8;
        const BLK_LEN: u16 = 6; // 0x0FD8..0x0FDD
        let in_block = |a: u16| !bst && (BLK_START..BLK_START + BLK_LEN).contains(&a);
        let mut want: Vec<(u16, u16)> = snap
            .as_object()
            .ok_or("bad snapshot format")?
            .iter()
            .map(|(k, v)| {
                let addr = u16::from_str_radix(k.trim_start_matches("0x"), 16)
                    .map_err(|e| e.to_string())?;
                let val = v.as_u64().ok_or("bad snapshot value")? as u16;
                if reg_spec_for(bst, addr).is_none() {
                    return Err(format!(
                        "snapshot register {addr:#06x} not in {fam} writable table"
                    ));
                }
                Ok((addr, val))
            })
            .collect::<Result<_, String>>()?;
        if want.is_empty() {
            return Err("rollback snapshot contains no writable registers".into());
        }
        // Non-zero restored setpoints must also respect BAK bank readiness and
        // the hard safety limits (previously rollback restored any snapshot
        // power straight to hardware with no bank or hard-limit check).
        let set_reg = setpoint_reg_fam(&fam);
        let phases = self.bus.len().max(1) as i32;
        if let Some((_, raw)) = want.iter_mut().find(|(a, _)| *a == set_reg) {
            let per_w = if bst {
                crate::regs::bst_decode_setpoint(*raw)
            } else {
                *raw as i16 as i32
            };
            if per_w != 0 && !self.telem.bank_ready(cfg.hardware.can_poll) {
                return Err(
                    "rollback refused: non-zero snapshot setpoint with incomplete or stale BAK bank"
                        .into(),
                );
            }
            let gated_req = WriteRequest {
                register: set_reg,
                value: per_w,
                source: "rollback".into(),
                reason: "rollback hard-limit gate".into(),
                system_watts: false,
                phase_offsets: None,
                fast: false,
                force_bus: false,
            };
            let (gated_w, why) = self
                .hard_limited(&gated_req, phases)
                .map_err(|e| format!("rollback refused: {e}"))?;
            if why.is_some() {
                self.telem.add_event(
                    "warn",
                    "control",
                    format!("rollback setpoint {per_w} W limited to {gated_w} W by hard limits"),
                );
            }
            *raw = if bst {
                crate::regs::bst_encode_setpoint(gated_w)
                    .map_err(|e| format!("rollback setpoint encode: {e}"))?
            } else {
                (gated_w as i64 & 0xFFFF) as u16
            };
        }
        let block_writes: Vec<(u16, u16)> =
            want.iter().copied().filter(|(a, _)| in_block(*a)).collect();
        let single_writes: Vec<(u16, u16)> = want
            .iter()
            .copied()
            .filter(|(a, _)| !in_block(*a))
            .collect();
        let mut done: Vec<String> = Vec::new();
        type RegPairs = Vec<(u16, u16)>;
        type PortRestore = (usize, RegPairs, Vec<u16>);
        let mut ok_ports: Vec<PortRestore> = Vec::new();
        let mut port_errors = Vec::new();
        for i in self.bus.port_indices() {
            // Fail closed if an interlock tripped since rollback started.
            if self.telem.current().can.water_hold() {
                return Err(
                    "rollback aborted: water protection hold started during restore".into(),
                );
            }
            let live_cfg = self.cfg.get();
            if !live_cfg.control.writes_enabled {
                return Err("rollback aborted: control.writes_enabled turned off".into());
            }
            if self.telem.current().sleep.sleeping {
                return Err("rollback aborted: inverters went to sleep during restore".into());
            }
            let r = (|| -> Result<(RegPairs, Vec<u16>), String> {
                let mut verified = Vec::new();
                if !block_writes.is_empty() {
                    let b = retry_stale_s(|| {
                        self.bus
                            .read_block_at_retry(i, slave, BLK_START, BLK_LEN, timeout)
                    })
                    .map_err(|e| format!("read block: {e}"))?;
                    let mut vals: Vec<u16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect();
                    if vals.len() < BLK_LEN as usize {
                        return Err(format!("short block {}B", b.len()));
                    }
                    let mut changed = false;
                    for &(addr, val) in &block_writes {
                        let slot = &mut vals[(addr - BLK_START) as usize];
                        if *slot != val {
                            *slot = val;
                            changed = true;
                        }
                        verified.push((addr, val));
                    }
                    if changed {
                        if self.telem.current().can.water_hold()
                            || !self.cfg.get().control.writes_enabled
                        {
                            return Err("water hold or read-only mode started mid-port".into());
                        }
                        retry_stale_s(|| {
                            self.bus
                                .write_block_at_retry(i, slave, BLK_START, &vals, timeout)
                        })
                        .map_err(|e| format!("write block: {e}"))?;
                    }
                }
                for &(addr, val) in &single_writes {
                    if self.telem.current().can.water_hold()
                        || !self.cfg.get().control.writes_enabled
                    {
                        return Err("water hold or read-only mode started mid-port".into());
                    }
                    // One-register FC03 is not used anywhere: a 7-byte
                    // request is framed as 8 bytes by the inverter and the
                    // answer desynchronises. Write and confirm with the FC06
                    // echo instead (it echoes address AND value).
                    retry_stale_s(|| self.bus.write_single_at_retry(i, slave, addr, val, timeout))
                        .map_err(|e| format!("write {addr:#06x}: {e}"))?;
                    verified.push((addr, val));
                }
                // Verify: block read for the setpoint, FC06 echo for the rest
                // (0x0FD3..0x0FD7 are write-only and reported as such).
                let vals: Vec<u16> = if block_writes.is_empty() {
                    Vec::new()
                } else {
                    let b = retry_stale_s(|| {
                        self.bus
                            .read_block_at_retry(i, slave, BLK_START, BLK_LEN, timeout)
                    })
                    .map_err(|e| format!("verify read: {e}"))?;
                    b.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect()
                };
                for &(addr, val) in &verified {
                    let got = if in_block(addr) {
                        vals.get((addr - BLK_START) as usize).copied()
                    } else {
                        Some(val)
                    };
                    if got != Some(val) {
                        if std::env::var_os("EMALDO_FRAME_PROBE").is_some() {
                            crate::modbus::probe(&format!(
                                "verify i{i} {addr:#06x} got={got:?} want={val}"
                            ));
                        }
                        return Err(format!("verify {addr:#06x} {got:?} != {val}"));
                    }
                }
                Ok((verified, vals))
            })();
            match r {
                Ok((v, vals)) => ok_ports.push((i, v, vals)),
                Err(e) => port_errors.push(format!("port{i}: {e}")),
            }
        }
        if ok_ports.is_empty() {
            return Err(format!("rollback: no inverter restored ({port_errors:?})"));
        }
        if !port_errors.is_empty() {
            self.telem.add_event(
                "warn",
                "control",
                format!(
                    "rollback: {} of {} port(s) not restored: {port_errors:?}",
                    port_errors.len(),
                    ok_ports.len() + port_errors.len()
                ),
            );
        }
        for (port, verified, _) in ok_ports.iter() {
            self.telem.add_event(
                "info",
                "control",
                format!(
                    "rollback: inverter {} restored {} register(s)",
                    port,
                    verified.len()
                ),
            );
        }
        // Update the controller's hardware caches from what was actually
        // restored and verified (previously rollback left `verified` claiming
        // 0 W and `confirmed` at the old value while hardware ran restored
        // non-zero power). `confirmed` is cleared rather than claimed: policy
        // must re-confirm its own setpoint through the normal verified path.
        {
            let mut st = self.status.lock().unwrap();
            for &(addr, raw) in &want {
                let w = if addr == set_reg {
                    let per = if bst {
                        crate::regs::bst_decode_setpoint(raw)
                    } else {
                        raw as i16 as i32
                    };
                    per.saturating_mul(self.bus.len().max(1) as i32)
                } else {
                    raw as i32
                };
                st.verified.insert(addr, w);
            }
            st.confirmed = None;
            st.last_result = format!(
                "rollback: restored {} register(s) on {} inverter port(s)",
                want.len(),
                ok_ports.len()
            );
            st.last_plain = st.last_result.clone();
            let snap_st = st.clone();
            drop(st);
            self.telem.update_no_ts(|s| {
                s.control.last_result = snap_st.last_result;
                s.control.last_plain = snap_st.last_plain;
            });
        }
        *self.startup_zeroed.lock().unwrap() = None;
        if let Some((_, _, vals)) = ok_ports.iter().find(|(_, _, vals)| vals.len() >= 6) {
            *self.setpoint_template.lock().unwrap() =
                Some([vals[0], vals[1], vals[2], vals[3], vals[4], vals[5]]);
        }
        self.beat();
        let full = port_errors.is_empty();
        for &(addr, val) in &want {
            done.push(format!("{addr:#06x}={val}"));
            self.journal(&WriteRecord {
                ts: crate::telemetry::now_unix(),
                source: "rollback".into(),
                register: format!("{addr:#06x}"),
                name: reg_spec_for(bst, addr)
                    .map(|s| s.name.into())
                    .unwrap_or_default(),
                value: val as i32,
                result: if full {
                    "written+verified".into()
                } else {
                    format!(
                        "partial: {} of {} port(s)",
                        ok_ports.len(),
                        ok_ports.len() + port_errors.len()
                    )
                },
                reason: format!(
                    "rollback to pre-write snapshot ({} inverter(s))",
                    ok_ports.len()
                ),
            });
        }
        self.telem.add_event(
            "info",
            "control",
            format!("rollback complete: {}", done.join(", ")),
        );
        Ok(format!("restored {} registers", done.len()))
    }

    fn journal(&self, rec: &WriteRecord) {
        append_write_record(&self.state_dir, rec);
    }
}

pub fn append_write_record(state_dir: &std::path::Path, rec: &WriteRecord) {
    let path = state_dir.join("writes.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 1024 * 1024 {
            let _ = std::fs::rename(&path, state_dir.join("writes.log.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        if let Ok(line) = serde_json::to_string(rec) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
}

// ---------------------------------------------------------------------------
// Actuation seam
// ---------------------------------------------------------------------------

/// Where a computed setpoint is applied.
///
/// The driver writes the inverter's setpoint register through
/// [`Controller`]; the bridge role pushes the module's E2E override table
/// (`bridge::actuate`). Both take watts (+ = charging), so `policy::Engine`
/// decides what the battery should do without knowing which hardware is
/// underneath it.
pub trait Actuator: Send + Sync {
    /// Ask for `watts` (+ = charging). Implementations apply their own gates:
    /// the register path honours `control.writes_enabled`, the rate limits and
    /// the pre-write snapshot; the E2E path honours the same flag.
    fn apply(&self, watts: i32, reason: &str);

    /// Real-time setpoint request from an external fast controller: honours
    /// every safety gate, but bypasses the planner write rate limits on
    /// actuators that support a fast lane. Defaults to `apply`.
    fn apply_fast(&self, watts: i32, reason: &str) {
        self.apply(watts, reason);
    }

    /// `apply` with a per-phase split (the offset from the equal third per
    /// inverter port). Actuators without phases apply the total.
    fn apply_split(&self, watts: i32, _offsets: [i32; 3], reason: &str) {
        self.apply(watts, reason);
    }

    /// Re-key the phase map (`policy.phase_balance.inverter_phases`, defined
    /// in the order of `hardware.inverter_ports`) onto the bus's current
    /// attach order — a port re-attached by the re-probe lands at the end of
    /// the bus list. Actuators without hardware phases return it unchanged.
    fn resolve_phase_map(&self, phases: &[u8; 3]) -> [u8; 3] {
        *phases
    }

    /// Record that the caller is alive and holding its current setpoint, even
    /// when no `apply` is needed because the value is unchanged. The setpoint
    /// dead-man watches decisions, not writes: a steady setpoint is not a
    /// wedged caller.
    fn poke(&self);

    /// A reduction demanded by a safety limit: it must not be dropped by the
    /// write rate limits.
    fn apply_safety(&self, watts: i32, reason: &str) {
        self.apply(watts, reason);
    }

    /// What has actually been applied, for the engine's retry logic and for the
    /// web UI.
    fn status(&self) -> Applied;
}

/// The per-port setpoints of a split: the equal share plus each offset, kept
/// inside the register range and on the side of zero the share is on — an
/// inverter never runs against the direction of the total.
fn split_setpoints(per: i32, offsets: [i32; 3], min: i32, max: i32) -> [i32; 3] {
    let (lo, hi) = if per < 0 { (min, 0) } else { (0, max) };
    offsets.map(|o| per.saturating_add(o).clamp(lo, hi))
}

/// Write source for safety-limit reductions (see `Actuator::apply_safety`):
/// bypasses the write rate limits so a limit can never be queued behind them.
pub const SAFETY_SOURCE: &str = "safety";

/// [`Actuator::status`] in actuator-neutral terms.
#[derive(Clone, Debug, Default)]
pub struct Applied {
    pub writes_enabled: bool,
    pub write_count: u64,
    pub last_result: String,
    /// Plain-language version of `last_result` (see control.rs).
    pub last_plain: String,
    pub snapshot_taken: bool,
    /// Setpoint the actuator has confirmed, in watts (+ = charging).
    pub confirmed_w: Option<i32>,
    /// Number of setpoint requests still in the controller worker queue (or
    /// currently being written). Callers retrying an unverified safety 0 W
    /// check this so they never pile duplicate requests onto the queue.
    pub pending_power: usize,
}

/// The driver's actuator: one register in the inverter's setpoint block.
pub struct RegisterActuator {
    ctrl: Arc<Controller>,
}

impl RegisterActuator {
    pub fn new(ctrl: Arc<Controller>) -> Arc<RegisterActuator> {
        Arc::new(RegisterActuator { ctrl })
    }
}

impl Actuator for RegisterActuator {
    fn poke(&self) {
        self.ctrl.poke();
    }

    fn resolve_phase_map(&self, phases: &[u8; 3]) -> [u8; 3] {
        self.ctrl.phase_map(phases)
    }

    fn apply(&self, watts: i32, reason: &str) {
        // Watts here are SYSTEM-wide and the family setpoint register holds
        // plain signed watts per phase (docs/REGISTERS.md; HiSolar `0x0FD8`,
        // BST `0xFE1D` — family selection via `Controller::setpoint_register`).
        // The controller divides by the phase count and applies the per-phase
        // range check. Clamp only against absurd values so an i32::MAX bug
        // cannot wrap the u16 cast: the system-wide value is clamped to 3
        // phase-inverters x the per-phase limit (10800 W); the controller
        // re-checks it against the attached phase count and divides per phase.
        let sys_max = 3 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX;
        let reg = watts.clamp(-sys_max, sys_max);
        self.ctrl
            .request_system(self.ctrl.setpoint_register(), reg, "policy", reason);
    }

    fn apply_fast(&self, watts: i32, reason: &str) {
        let sys_max = 3 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX;
        let reg = watts.clamp(-sys_max, sys_max);
        self.ctrl
            .request_system_fast(self.ctrl.setpoint_register(), reg, "policy-fast", reason);
    }

    fn apply_split(&self, watts: i32, offsets: [i32; 3], reason: &str) {
        let sys_max = 3 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX;
        let reg = watts.clamp(-sys_max, sys_max);
        if reg != watts {
            return self.apply(watts, reason);
        }
        self.ctrl.request_system_split(
            self.ctrl.setpoint_register(),
            reg,
            offsets,
            "policy",
            reason,
        );
    }

    fn apply_safety(&self, watts: i32, reason: &str) {
        // Same family register path as `apply`, but through the safety source
        // so the rate limits cannot delay a demanded reduction (or water 0 W).
        let sys_max = 3 * crate::regs::hs_control::POWER_LIMIT_ABS_MAX;
        let reg = watts.clamp(-sys_max, sys_max);
        self.ctrl
            .request_system(self.ctrl.setpoint_register(), reg, SAFETY_SOURCE, reason);
    }

    fn status(&self) -> Applied {
        let st = self.ctrl.status();
        Applied {
            writes_enabled: st.writes_enabled,
            write_count: st.write_count,
            last_result: st.last_result.clone(),
            last_plain: st.last_plain.clone(),
            snapshot_taken: st.snapshot_taken,
            confirmed_w: st
                .confirmed
                .and_then(|(key, w)| (Some(key) == self.ctrl.power_context()).then_some(w)),
            pending_power: st.pending_power,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Store as TelemStore;

    #[test]
    fn startup_requires_zero_readbacks() {
        check_zero_readbacks("startup");
    }

    #[test]
    fn reconnect_requires_zero_readbacks() {
        check_zero_readbacks("reconnect");
    }

    #[test]
    fn wake_requires_zero_readbacks() {
        check_zero_readbacks("wake");
    }

    #[test]
    fn bank_startup_blocks_until_first_report() {
        check_zero_readbacks("bank-start");
    }

    #[test]
    fn bank_partial_loss_after_wake_blocks_writes() {
        check_zero_readbacks("bank-wake");
    }

    #[test]
    fn bank_total_loss_despite_fresh_timestamp_blocks_writes() {
        check_zero_readbacks("bank-loss");
    }

    #[test]
    fn failed_charge_and_stop_cannot_reuse_old_zero() {
        check_zero_readbacks("stale");
    }

    fn check_zero_readbacks(case: &'static str) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let dir = std::env::temp_dir().join(format!("emaldo-zero-{case}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let cfg = ConfigStore::load(&path).unwrap();
        let bus = Bus::new();
        let silent = Arc::new(AtomicBool::new(false));
        let reorder = Arc::new(AtomicBool::new(false));
        let writes = Arc::new([const { AtomicUsize::new(0) }; 3]);
        for i in 0..3 {
            let (mut master, path) = crate::ptytest::open_pty();
            bus.attach_more(crate::serial::SerialPort::open(&path, 9600).unwrap());
            let (silent, writes) = (silent.clone(), writes.clone());
            let (cfg, reorder) = (cfg.clone(), reorder.clone());
            std::thread::spawn(move || {
                let mut req = [0; 8];
                let mut block = [0u8; 12];
                while master.read_exact(&mut req).is_ok() {
                    let mut reply = match req[1] {
                        3 => {
                            if i == usize::from(case == "startup") && silent.load(SeqCst) {
                                continue;
                            }
                            if i == 1 && reorder.swap(false, SeqCst) {
                                let mut next = cfg.get();
                                next.hardware.inverter_ports.swap(0, 1);
                                cfg.set_runtime(next);
                            }
                            let mut bytes = vec![req[0], 3, 12];
                            bytes.extend(block);
                            bytes
                        }
                        16 => {
                            let mut tail = [0; 13];
                            master.read_exact(&mut tail).unwrap();
                            block[0] = req[7];
                            block[1..].copy_from_slice(&tail[..11]);
                            if block[..2] != [0, 0] {
                                writes[i].fetch_add(1, SeqCst);
                            }
                            req[..6].to_vec()
                        }
                        _ => panic!("unexpected function"),
                    };
                    reply.extend(crate::modbus::crc16(&reply));
                    if master.write_all(&reply).is_err() {
                        break;
                    }
                }
            });
        }
        let mut c = cfg.get();
        c.hardware.inverter_ports = bus.port_paths();
        c.control.writes_enabled = true;
        c.control.min_write_interval_ms = 0;
        c.control.inverter_timeout_ms = 200;
        c.control.skip_noop_writes = true;
        cfg.set_runtime(c);
        let telem = TelemStore::new();
        telem.update(|st| {
            st.inverter_family = "hisolar".into();
            st.battery.modules = 3;
            st.battery.soc_percent = 50.0;
            st.updated_at = crate::telemetry::now_unix();
        });
        let ctrl = Controller::new(cfg.clone(), telem.clone(), bus.clone(), dir.clone());
        let send = |watts| {
            let count = ctrl.status().write_count;
            ctrl.request_system(0x0FD8, watts, "policy", "wake regression");
            let start = Instant::now();
            while ctrl.status().write_count == count {
                assert!(start.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(5));
            }
            ctrl.status().last_result
        };
        let counts = || writes.each_ref().map(|n| n.load(SeqCst));
        if case.starts_with("bank-") {
            let mut c = cfg.get();
            c.hardware.can_poll = true;
            cfg.set_runtime(c);
            let now = crate::telemetry::now_unix();
            telem.update(|s| {
                s.can.enabled = true;
                s.can.batteries = (1..=2)
                    .map(|position| crate::telemetry::CanBattery {
                        cabinet: 1,
                        position,
                        last_seen: now,
                        ..Default::default()
                    })
                    .collect();
                s.can.active_poll = true;
                s.can.expected_seats = vec![(1, 1), (1, 2)];
                if case == "bank-start" {
                    s.can.batteries.clear();
                    s.battery.modules = 0;
                } else if case == "bank-wake" {
                    s.sleep.sleeping = true;
                    s.sleep.since = now - 60;
                    s.can.batteries[1].last_seen = now - 31;
                    s.battery.modules = 1;
                } else {
                    for b in &mut s.can.batteries {
                        b.last_seen = now - 31;
                    }
                    s.battery.modules = 2;
                }
            });
            // A non-CAN update makes the shared timestamp current.
            telem.update(|s| s.sleep.sleeping = false);
            let result = send(300);
            assert_eq!(counts(), [0; 3], "{result}");
            assert!(send(0).contains("verified"));
            telem.update(|s| {
                s.can.batteries = (1..=2)
                    .map(|position| crate::telemetry::CanBattery {
                        cabinet: 1,
                        position,
                        last_seen: now,
                        ..Default::default()
                    })
                    .collect();
                s.battery.modules = 2;
            });
        }
        if case == "startup" {
            // Keep the primary responsive for the pre-write snapshot.
            silent.store(true, SeqCst);
            let result = send(300);
            assert_eq!(counts(), [0; 3], "{result}");
            assert!(result.contains("STOP_ZERO"), "{result}");
            silent.store(false, SeqCst);
        }
        let result = send(300);
        assert_eq!(counts(), [1; 3], "{result}");
        if case == "stale" {
            let act = RegisterActuator::new(ctrl.clone());
            assert!(send(0).contains("written+verified"));
            assert_eq!(act.status().confirmed_w, Some(0));
            silent.store(true, SeqCst);
            let count = ctrl.status().write_count;
            act.apply(600, "delayed");
            assert_eq!(act.status().confirmed_w, None);
            let start = Instant::now();
            while ctrl.status().write_count == count {
                assert!(start.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!ctrl.status().last_result.contains("written+verified"));
            assert_eq!(counts(), [1, 2, 2]);
            assert!(!send(0).contains("written+verified"));
            assert_eq!(act.status().confirmed_w, None);
            silent.store(false, SeqCst);
            assert!(send(0).contains("written+verified"));
            assert_eq!(act.status().confirmed_w, Some(0));
        }
        if case == "stale" {
            let paths = bus.port_paths();
            let open = |p: &String| crate::serial::SerialPort::open(p, 9600).unwrap();
            let late = open(&paths[0]);
            let act = RegisterActuator::new(ctrl.clone());
            bus.attach_all(paths[1..].iter().map(open).collect());
            assert_eq!(act.status().confirmed_w, None);
            send(0);
            assert_eq!(act.status().confirmed_w, None);
            bus.attach_more(late);
            assert_eq!(act.status().confirmed_w, None);
            send(0);
            assert_eq!(act.status().confirmed_w, Some(0));
        }
        if case == "reconnect" {
            // Replace the handles without changing the configured paths.
            let paths = bus.port_paths();
            let open = |p: &String| crate::serial::SerialPort::open(p, 9600).unwrap();
            bus.attach_all(paths.iter().map(open).collect());
            silent.store(true, SeqCst);
            let result = send(600);
            assert_eq!(counts(), [1; 3], "{result}");
            assert!(result.contains("STOP_ZERO"), "{result}");
            silent.store(false, SeqCst);
            // Keep the PTY alive while it is absent from the bus.
            let late = open(&paths[0]);
            bus.attach_all(paths[1..].iter().map(open).collect());
            let missing_res = send(600);
            assert!(missing_res.contains("STOP_ZERO"), "{missing_res}");
            assert!(
                missing_res.contains(&paths[0]) && missing_res.contains("hardware.inverter_ports"),
                "{missing_res}"
            );
            assert_eq!(counts(), [1; 3]);
            bus.attach_more(late);
            assert!(send(600).contains("written+verified"));
            assert_eq!(counts(), [2; 3]);
        }
        if case == "startup" {
            let path = bus.port_paths()[0].clone();
            let mut c = cfg.get();
            c.hardware.inverter_ports.clear();
            c.hardware.serial_port = path.clone();
            cfg.set_runtime(c);
            bus.attach(crate::serial::SerialPort::open(&path, 9600).unwrap());
            let result = send(400);
            assert_eq!(counts(), [2, 1, 1], "{result}");
        }
        if case == "wake" {
            telem.update(|st| {
                st.sleep.since = 100;
                st.sleep.sleeping = true;
            });
            telem.update(|st| st.sleep.sleeping = false);
            silent.store(true, SeqCst);
            for watts in [600, 900] {
                let result = send(watts);
                assert_eq!(counts(), [1; 3], "{result}");
                assert!(result.contains("STOP_ZERO"), "{result}");
            }
            silent.store(false, SeqCst);
            // Change configured order during the retry, before its last read-back.
            reorder.store(true, SeqCst);
            assert!(send(600).contains("STOP_ZERO"));
            assert!(!reorder.load(SeqCst));
            assert_eq!(counts(), [1; 3]);
            assert!(send(600).contains("written+verified"));
            assert_eq!(counts(), [2; 3]);
            let mut c = cfg.get();
            c.hardware.inverter_ports.swap(0, 1);
            cfg.set_runtime(c);
            silent.store(true, SeqCst);
            assert!(send(900).contains("STOP_ZERO"));
            assert_eq!(counts(), [2; 3]);
            silent.store(false, SeqCst);
            assert!(send(900).contains("written+verified"));
            assert_eq!(counts(), [3; 3]);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn split_keeps_every_phase_on_the_side_of_the_total() {
        assert_eq!(
            split_setpoints(-850, [-1140, 460, 680], -3600, 3600),
            [-1990, -390, -170]
        );
        // An offset past zero or past the per-phase limit is cut off.
        assert_eq!(
            split_setpoints(-400, [-3500, 500, 3000], -3600, 3600),
            [-3600, 0, 0]
        );
        assert_eq!(
            split_setpoints(1000, [-1200, 600, 3000], -3600, 3600),
            [0, 1600, 3600]
        );
    }

    /// Watts reach the register unscaled (issue #20: "Max charge 10000 W"
    /// used to become a 1000 W target because of the old `power_scale`).
    #[test]
    fn setpoint_is_written_as_plain_watts() {
        let dir = std::env::temp_dir().join(format!("emaldo-act-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // power_scale is still tolerated in the file but no longer used.
        std::fs::write(
            dir.join("config.json"),
            r#"{"driver": {"control": {"power_scale": 10, "writes_enabled": false}}}"#,
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let ctrl = Controller::new(cfg.clone(), TelemStore::new(), Bus::new(), dir.clone());
        let act = RegisterActuator::new(ctrl.clone());

        act.apply(10_000, "test: charge 10 kW");
        let journal = loop {
            let j = std::fs::read_to_string(dir.join("writes.log")).unwrap_or_default();
            if j.contains("would-write") || j.contains("rejected") {
                break j;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        // 10000 W stays 10000 W (clamped to 3x3600 = 10800 system watts), not
        // 1000. With no inverter ports attached the write is journaled as a
        // would-write at the system value.
        assert!(journal.contains("\"value\":10000"), "{journal}");
        assert!(
            !journal.contains("\"value\":1000,"),
            "dividing again: {journal}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_write_result_translates_the_record() {
        let rec = |name: &str, value: i32, result: &str| WriteRecord {
            ts: 0,
            source: "policy".into(),
            register: "0x0fd8".into(),
            name: name.into(),
            value,
            result: result.into(),
            reason: String::new(),
        };
        let p = plain_write_result(&rec("max_power", 0, "written+verified"));
        assert!(
            p.contains("0 W") && p.contains("idle") && p.contains("confirmed"),
            "{p}"
        );
        let p = plain_write_result(&rec("max_power", 2000, "written+verified"));
        assert!(p.contains("2000 W") && p.contains("charging"), "{p}");
        let p = plain_write_result(&rec("max_power", -1500, "would-write"));
        assert!(
            p.contains("1500 W") && p.contains("discharging") && p.contains("read-only"),
            "{p}"
        );
        let p = plain_write_result(&rec(
            "max_power",
            9000,
            "rejected: out of range -3600..3600",
        ));
        assert!(p.contains("refused"), "{p}");
        let p = plain_write_result(&rec("ac_on_off", 1, "written+verified"));
        assert!(p.contains("inverter switch"), "{p}");
    }

    struct RtuServer {
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for RtuServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Read one complete RTU request frame (8B for FC03/FC06, 7+byte count
    /// +2 for FC16), returning None once `stop` is set.
    fn read_rtu_frame(
        m: &mut std::fs::File,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Option<Vec<u8>> {
        use std::io::Read;
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::Ordering;
        loop {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            let mut pfd = libc::pollfd {
                fd: m.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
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
            assert_eq!(
                crate::modbus::crc16(&frame[..frame.len() - 2]),
                [frame[frame.len() - 2], frame[frame.len() - 1]],
                "request crc"
            );
            return Some(frame);
        }
    }

    fn reply_rtu(m: &mut std::fs::File, mut body: Vec<u8>) {
        use std::io::Write;
        body.extend(crate::modbus::crc16(&body));
        m.write_all(&body).unwrap();
    }

    #[test]
    fn single_port_in_block_write_is_read_back_and_verified() {
        let dir = std::env::temp_dir().join(format!("emaldo-nonfanout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let cfg = ConfigStore::load(&path).unwrap();

        let bus = Bus::new();
        let (master, slave_path) = crate::ptytest::open_pty();
        bus.attach(crate::serial::SerialPort::open(&slave_path, 9600).unwrap());
        assert_eq!(bus.len(), 1, "single attached port -> non-fanout path");

        // Initial 0x0FD8 block non-zero so startup-zero also exercises FC16.
        let block = Arc::new(std::sync::Mutex::new([800u16, 900, 560, 10, 20, 800]));
        let ignore_writes = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (blk_s, ign_s, stop_s) = (block.clone(), ignore_writes.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let mut m = master;
            while let Some(req) = read_rtu_frame(&mut m, &stop_s) {
                match req[1] {
                    crate::modbus::FC_READ_HOLDING => {
                        let addr = u16::from_be_bytes([req[2], req[3]]);
                        let n = u16::from_be_bytes([req[4], req[5]]);
                        assert!(n >= 2, "never send a 1-register FC03: {req:?}");
                        let b = blk_s.lock().unwrap();
                        let mut data = vec![0u8; (n * 2) as usize];
                        for (off, chunk) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            let r = addr.wrapping_add(off as u16);
                            if (0x0FD8..0x0FDE).contains(&r) {
                                chunk.copy_from_slice(&b[(r - 0x0FD8) as usize].to_be_bytes());
                            }
                        }
                        let mut r = vec![req[0], 3, data.len() as u8];
                        r.extend_from_slice(&data);
                        reply_rtu(&mut m, r);
                    }
                    crate::modbus::FC_WRITE_MULTIPLE => {
                        let addr = u16::from_be_bytes([req[2], req[3]]);
                        let n = u16::from_be_bytes([req[4], req[5]]);
                        assert_eq!(addr, 0x0FD8);
                        assert_eq!(n, 6);
                        if !ign_s.load(std::sync::atomic::Ordering::SeqCst) {
                            let mut b = blk_s.lock().unwrap();
                            for j in 0..6usize {
                                b[j] = u16::from_be_bytes([req[7 + 2 * j], req[8 + 2 * j]]);
                            }
                        }
                        reply_rtu(&mut m, req[..6].to_vec());
                    }
                    other => panic!("unexpected fc {other}"),
                }
            }
        });
        let _server = RtuServer {
            stop,
            handle: Some(handle),
        };

        let mut c = cfg.get();
        c.hardware.inverter_family = "hisolar".into();
        c.hardware.inverter_ports = bus.port_paths();
        c.control.writes_enabled = true;
        c.control.min_write_interval_ms = 0;
        c.control.max_writes_per_minute = 600;
        c.control.inverter_timeout_ms = 400;
        c.control.skip_noop_writes = false;
        cfg.set_runtime(c);
        let telem = TelemStore::new();
        telem.update(|st| {
            st.inverter_family = "hisolar".into();
            st.battery.modules = 3;
            st.battery.soc_percent = 50.0;
            st.updated_at = crate::telemetry::now_unix();
        });
        let ctrl = Controller::new(cfg, telem, bus, dir.clone());
        let req = |reg: u16, value: i32| WriteRequest {
            register: reg,
            value,
            source: "policy".into(),
            reason: "issue67".into(),
            system_watts: false,
            phase_offsets: None,
            fast: false,
            force_bus: true,
        };

        let r = ctrl.process(&req(0x0FD8, 300));
        assert_eq!(r.result, "written+verified", "0x0FD8 write");
        assert_eq!(block.lock().unwrap()[0] as i16, 300);

        // Non-zero word offset at the end of the block (0x0FDD = index 5).
        let r = ctrl.process(&req(0x0FDD, 1000));
        assert_eq!(r.result, "written+verified", "0x0FDD write");
        assert_eq!(block.lock().unwrap()[5], r.value as u16);

        // A real read-back mismatch must still be caught (not rubber-stamped).
        ignore_writes.store(true, std::sync::atomic::Ordering::SeqCst);
        let r = ctrl.process(&req(0x0FD8, 777));
        assert!(
            r.result.starts_with("error: read-back mismatch"),
            "mismatch reported: {}",
            r.result
        );
        assert_eq!(block.lock().unwrap()[0] as i16, 300);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bst_write_snapshot_zero_and_rollback_use_pair_readback() {
        let dir = std::env::temp_dir().join(format!("emaldo-bst-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, "{}").unwrap();
        let cfg = ConfigStore::load(&path).unwrap();

        let bus = Bus::new();
        let initial_raw = crate::regs::bst_encode_setpoint(500).unwrap();
        let echos = Arc::new([
            std::sync::Mutex::new(initial_raw),
            std::sync::Mutex::new(initial_raw),
        ]);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::new();
        for i in 0..2 {
            let (master, slave_path) = crate::ptytest::open_pty();
            bus.attach_more(crate::serial::SerialPort::open(&slave_path, 9600).unwrap());
            let (stop_s, echos_s) = (stop.clone(), echos.clone());
            handles.push(std::thread::spawn(move || {
                let mut m = master;
                while let Some(req) = read_rtu_frame(&mut m, &stop_s) {
                    let addr = u16::from_be_bytes([req[2], req[3]]);
                    match req[1] {
                        crate::modbus::FC_READ_HOLDING => {
                            let n = u16::from_be_bytes([req[4], req[5]]);
                            assert!(n >= 2, "never send a 1-register FC03: {req:?}");
                            assert_eq!((addr, n), (0xFE1C, 2), "BST setpoint pair read");
                            let echo = *echos_s[i].lock().unwrap();
                            let mut data = Vec::new();
                            data.extend_from_slice(&0x1234u16.to_be_bytes()); // 0xFE1C neighbour
                            data.extend_from_slice(&echo.to_be_bytes()); // 0xFE1D
                            let mut r = vec![req[0], 3, data.len() as u8];
                            r.extend_from_slice(&data);
                            reply_rtu(&mut m, r);
                        }
                        crate::modbus::FC_WRITE_SINGLE => {
                            assert_eq!(addr, crate::regs::bst_control::MAX_POWER);
                            let val = u16::from_be_bytes([req[4], req[5]]);
                            *echos_s[i].lock().unwrap() = val;
                            reply_rtu(&mut m, req[..6].to_vec());
                        }
                        other => panic!("unexpected fc {other}"),
                    }
                }
            }));
        }
        let _servers: Vec<RtuServer> = handles
            .into_iter()
            .map(|h| RtuServer {
                stop: stop.clone(),
                handle: Some(h),
            })
            .collect();
        drop(stop); // one stop Arc per RtuServer guard now

        let mut c = cfg.get();
        c.hardware.inverter_family = "bst".into();
        c.hardware.inverter_slave_id = 0xFF;
        c.hardware.inverter_ports = bus.port_paths();
        c.control.writes_enabled = true;
        c.control.min_write_interval_ms = 0;
        c.control.max_writes_per_minute = 600;
        c.control.inverter_timeout_ms = 400;
        c.control.skip_noop_writes = false;
        cfg.set_runtime(c);
        let telem = TelemStore::new();
        telem.update(|st| {
            st.inverter_family = "bst".into();
            st.battery.modules = 3;
            st.battery.soc_percent = 50.0;
            st.updated_at = crate::telemetry::now_unix();
        });
        let ctrl = Controller::new(cfg, telem, bus, dir.clone());
        let set_reg = crate::regs::bst_control::MAX_POWER;
        let req = WriteRequest {
            register: set_reg,
            value: 600,
            source: "policy".into(),
            reason: "issue67 bst".into(),
            system_watts: false,
            phase_offsets: None,
            fast: false,
            force_bus: true,
        };

        // Exercises BST startup-zero pair read-back (initial echo != 0),
        // ensure_snapshot pair read, and BST write pair read-back.
        let r = ctrl.process(&req);
        assert_eq!(r.result, "written+verified", "BST setpoint write");
        let want = crate::regs::bst_encode_setpoint(600).unwrap();
        for e in echos.iter() {
            assert_eq!(*e.lock().unwrap(), want);
        }
        let snap: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("prerollback.json")).unwrap())
                .unwrap();
        assert_eq!(
            snap["0xfe1d"],
            serde_json::json!(initial_raw),
            "snapshot captured the raw 0xFE1D word (not neighbour 0x1234): {snap}"
        );

        ctrl.rollback().expect("BST rollback from pair snapshot");
        for e in echos.iter() {
            assert_eq!(*e.lock().unwrap(), initial_raw);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
