// SPDX-License-Identifier: GPL-3.0-only
//
// Balancing task scheduler, state machine and controller thread.
//
// `evaluate` is a pure, synchronous step (no I/O, no threads) so every mode
// transition, preparation window, LER clamp and mFRR ramp is unit-testable.
// `Controller` runs it once per `tick_ms`, persists task metering changes,
// mirrors `Status` into telemetry, and publishes a `Directive` that the shared
// `policy::Engine` consumes as the single bus writer.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::{Config as DriverConfig, ControlConfig, PolicyConfig, Store as ConfigStore};
use crate::gridrewards::config::Config;
use crate::gridrewards::fcr::{fcr_setpoint_latched, mfrr_setpoint};
use crate::gridrewards::ler::{bounds, preparation_setpoint};
use crate::gridrewards::prequal::PrequalRun;
use crate::gridrewards::settlement::{SettlementLog, SettlementRecord};
use crate::gridrewards::store::TaskStore;
use crate::gridrewards::types::{BalancingState, Directive, RewardMode, Status, Task};
use crate::gridrewards::uplink::{Uplink, UplinkStatus};
use crate::telemetry::{State, Store as TelemStore};

/// Directive older than this is ignored by the policy engine (fail-safe).
pub const DIRECTIVE_TTL_SECS: u64 = 15;
/// How far ahead AI mode starts conditioning SOC for an upcoming task.
const AI_PREPARE_LEAD_SECS: i64 = 3600;
/// Keep completed tasks on disk for a week of settlement history.
const FINISHED_KEEP_SECS: i64 = 7 * 86_400;

pub struct EngineOutput {
    pub status: Status,
    pub directive: Option<Directive>,
    pub dirty: bool,
    /// Tasks that finished or were aborted during this step and have not yet
    /// been written to the settlement log.
    pub settled_tasks: Vec<Task>,
    /// True when the prequalification run changed and should be persisted.
    pub prequal_dirty: bool,
}

/// Pure scheduler/state-machine step. Mutates `tasks` only for metering
/// baselines/accumulators and returns the status + policy directive.
pub fn evaluate(
    now: i64,
    now_frac: f64,
    cfg: &Config,
    policy: &PolicyConfig,
    control: &ControlConfig,
    st: &State,
    tasks: &mut Vec<Task>,
) -> EngineOutput {
    let mut status = Status {
        enabled: cfg.enabled,
        reward_mode: Some(match cfg.reward_mode {
            RewardMode::Traditional => "traditional".into(),
            RewardMode::Ai => "ai".into(),
        }),
        paused: cfg.paused,
        grid_freq_hz: st.best_grid_frequency_hz(),
        ..Default::default()
    };

    if !cfg.enabled {
        for t in tasks.iter_mut() {
            t.metering.last_ts = 0.0;
        }
        status.state = Some(BalancingState::Off.label().into());
        status.e2e_state = Some(0);
        return EngineOutput {
            status,
            directive: None,
            dirty: false,
            settled_tasks: Vec::new(),
            prequal_dirty: false,
        };
    }

    // Housekeeping: settle newly finished/aborted tasks exactly once, drop
    // very old ones, and clear metering baselines on stopped tasks.
    let mut settled_tasks = Vec::new();
    tasks.retain(|t| !(t.is_finished(now) && now - t.end_unix > FINISHED_KEEP_SECS));
    for t in tasks.iter_mut() {
        if t.is_finished(now) {
            t.metering.last_ts = 0.0;
            if !t.settled {
                t.settled = true;
                // Dry-run rehearsals never delivered battery energy: do not
                // write fictional revenue to the settlement log or uplink.
                if !t.dry_run {
                    settled_tasks.push(t.clone());
                }
            }
        } else if t.stop {
            t.metering.last_ts = 0.0;
        }
    }

    let active_idx = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            !t.aborted
                && !t.stop
                && t.kind.is_balancing()
                && now >= t.effective_activation()
                && now < t.end_unix
        })
        .map(|(i, _)| i)
        .next();

    let bank_ok = crate::can_poll::bank_ready(&st.can, now.max(0) as u64);
    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;

    let mut directive: Option<Directive> = None;
    let mut state = BalancingState::Idle;
    let mut reason = if cfg.paused {
        "grid rewards paused".to_string()
    } else {
        "no balancing task active".to_string()
    };
    let mut error: Option<String> = None;
    let mut dirty = false;

    if let Some(idx) = active_idx {
        let overlapping = tasks.iter().enumerate().any(|(i, t)| {
            i != idx
                && !t.aborted
                && !t.stop
                && t.kind.is_balancing()
                && now >= t.effective_activation()
                && now < t.end_unix
        });
        if overlapping {
            error = Some("overlapping balancing tasks; running the first scheduled".into());
        }
        let task = &mut tasks[idx];
        status.active_task_id = Some(task.id.clone());
        status.active_kind = Some(task.kind.label().into());
        status.e2e_state = Some(BalancingState::Activated.e2e_state(task.kind, error.is_some()));

        if cfg.paused {
            state = BalancingState::Idle;
            task.metering.last_ts = 0.0;
        } else if !have_battery || !bank_ok {
            state = BalancingState::Error;
            task.metering.last_ts = 0.0;
            error = Some(if !have_battery {
                "no battery telemetry".into()
            } else {
                "BAK bank incomplete or stale; balancing held at zero".into()
            });
            status.e2e_state = Some(0);
        } else {
            state = BalancingState::Activated;
            let cap_w = if cfg.max_power_w > 0 {
                task.max_power_w.min(cfg.max_power_w)
            } else {
                task.max_power_w
            };
            let ler = bounds(
                st.battery.soc_percent,
                st.battery.capacity_wh,
                policy,
                &cfg.ler,
            );
            status.soc_lower_percent = Some(ler.floor_percent);
            status.soc_upper_percent = Some(ler.ceil_percent);

            let mut note = String::new();
            let mut actuate = true;
            let raw_w = if task.kind.is_mfrr() {
                // Keep ramp steps at least 1 s above the write controller's
                // per-register min interval so normal policy ticks never trip
                // Gate 3 on a slow mFRR ramp.
                let min_step = control
                    .min_write_interval_ms
                    .div_ceil(1000)
                    .saturating_add(1)
                    .max(5) as i64;
                mfrr_setpoint(task, now, min_step)
            } else {
                let freq = st.best_grid_frequency_hz();
                match freq {
                    Some(f) => {
                        let down_w = task.down_power_w.unwrap_or(task.max_power_w);
                        let w = fcr_setpoint_latched(
                            task.kind,
                            task.max_power_w,
                            down_w,
                            f,
                            cfg.fcr_deadband_hz,
                            &mut task.latch,
                            cfg.fcr_hysteresis_hz,
                            cfg.fcr_dither_w,
                            now.max(0) as u64,
                        );
                        if !cfg.allow_fast_fcr {
                            actuate = false;
                            note = format!(
                                " (observe only: {f:.3} Hz -> {w} W; allow_fast_fcr=false)"
                            );
                        }
                        w
                    }
                    None => {
                        actuate = false;
                        note = " (waiting for plausible grid frequency)".to_string();
                        0
                    }
                }
            };
            let clamped_w = ler.clamp_power(raw_w);
            if clamped_w != raw_w {
                note.push_str(&format!(" (LER clamp {raw_w} -> {clamped_w} W)"));
            }
            // `Task.dry_run` computes and journals the setpoint for Status but
            // must never emit a policy directive (mFRR otherwise actuates even
            // when `allow_fast_fcr` is false). Vendor `dry_run` / `dryRun`
            // schedule fields rely on this.
            if task.dry_run {
                actuate = false;
                note.push_str(" (dry-run: not actuating)");
            }
            let sign_dir = if clamped_w > 0 {
                "charging"
            } else if clamped_w < 0 {
                "discharging"
            } else {
                "idle"
            };
            reason = format!(
                "{} {}: {clamped_w} W ({sign_dir}){note}",
                task.id,
                task.kind.label()
            );
            status.setpoint_w = Some(clamped_w);
            status.fast = task.kind.is_fcr();
            status.availability_percent = task.metering.availability().map(|a| a * 100.0);

            let tolerance = (cap_w as f64 * 0.15).max(150.0);
            let before = task.metering;
            task.metering
                .sample(now_frac, st.battery.power_w, clamped_w as f64, tolerance);
            dirty = task.metering != before;

            if actuate {
                let fast = task.kind.is_fcr();
                status.fast_active = fast;
                status.fast_tick_ms = if fast { cfg.fast_tick_ms } else { 0 };
                directive = Some(Directive {
                    watts: clamped_w,
                    reason: reason.clone(),
                    inhibit_sleep: true,
                    preempt_ev: cfg.preempt_ev,
                    updated_unix: now.max(0) as u64,
                    fast,
                });
            }
        }
    } else if cfg.paused {
        status.e2e_state = Some(0);
    } else {
        status.e2e_state = Some(0);
        // Next upcoming task (earliest activation in the future).
        let next = tasks
            .iter()
            .filter(|t| {
                !t.aborted && !t.stop && t.kind.is_balancing() && t.effective_activation() > now
            })
            .min_by_key(|t| t.effective_activation());
        if let Some(t) = next {
            status.next_task_id = Some(t.id.clone());
            status.next_start_unix = Some(t.effective_activation());
            let lead = cfg.prepare_lead_secs as i64
                + match cfg.reward_mode {
                    RewardMode::Traditional => 0,
                    RewardMode::Ai => AI_PREPARE_LEAD_SECS,
                };
            if now >= t.effective_activation() - lead {
                state = BalancingState::Preparing;
                status.e2e_state = Some(BalancingState::Preparing.e2e_state(t.kind, false));
                let mut prep = t.preparation;
                if !prep.enabled && cfg.reward_mode == RewardMode::Ai {
                    prep = cfg.preparation;
                }
                if !have_battery || !bank_ok {
                    error = Some("cannot prepare: battery bank not ready".into());
                } else {
                    let ler = bounds(
                        st.battery.soc_percent,
                        st.battery.capacity_wh,
                        policy,
                        &cfg.ler,
                    );
                    status.soc_lower_percent = Some(ler.floor_percent);
                    status.soc_upper_percent = Some(ler.ceil_percent);
                    match preparation_setpoint(
                        t.kind,
                        &prep,
                        st.battery.soc_percent,
                        st.battery.capacity_wh,
                        policy,
                        &cfg.ler,
                    ) {
                        Some((w, why)) => {
                            status.setpoint_w = Some(w);
                            if t.dry_run {
                                reason = format!("{why} (dry-run: not actuating)");
                            } else {
                                reason = why;
                                directive = Some(Directive {
                                    watts: w,
                                    reason: reason.clone(),
                                    inhibit_sleep: true,
                                    preempt_ev: false,
                                    updated_unix: now.max(0) as u64,
                                    fast: false,
                                });
                            }
                        }
                        None => {
                            // No SOC conditioning requested, but keep the
                            // inverters awake so activation does not wait ~20 s
                            // for an inverter boot.
                            reason = format!(
                                "preparing inverters for {} at {}",
                                t.id,
                                t.effective_activation()
                            );
                        }
                    }
                }
            } else if cfg.reward_mode == RewardMode::Ai {
                // AI mode also respects the default preparation window ahead
                // of the shorter lead time.
                reason = format!("ai mode: next balancing window {}", t.id);
            }
        }
    }

    status.state = Some(state.label().into());
    status.reason = Some(reason.clone());
    status.last_error = error;
    status.preempt_ev = directive.as_ref().is_some_and(|d| d.preempt_ev);
    status.bus_write_ms = st.control.last_write_ms;

    EngineOutput {
        status,
        directive,
        dirty: dirty || !settled_tasks.is_empty(),
        settled_tasks,
        prequal_dirty: false,
    }
}

/// Full controller step: paid tasks first (`evaluate`), then a prequalification
/// rehearsal when no paid task is steering the battery.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_full(
    now: i64,
    now_frac: f64,
    cfg: &Config,
    policy: &PolicyConfig,
    control: &ControlConfig,
    st: &State,
    tasks: &mut Vec<Task>,
    prequal: &mut Option<PrequalRun>,
    uplink: Option<UplinkStatus>,
    settled_net_eur: Option<f64>,
) -> EngineOutput {
    let mut out = evaluate(now, now_frac, cfg, policy, control, st, tasks);
    out.status.uplink = uplink;
    out.status.settled_net_eur = settled_net_eur;
    if !cfg.enabled {
        return out;
    }
    let subsec_ms = ((now_frac.fract().abs() * 1000.0).round() as u32).min(999);
    if let Some(pq) = prequal.as_mut() {
        if pq.is_running(now) && out.status.active_task_id.is_none() {
            if cfg.paused && !pq.dry_run {
                pq.stopped = true;
                pq.report = Some(pq.finish_report(&cfg.prequal));
                out.prequal_dirty = true;
            } else if !crate::can_poll::bank_ready(&st.can, now.max(0) as u64)
                || (st.battery.modules == 0 && st.battery.capacity_wh <= 0.0)
            {
                pq.stopped = true;
                pq.report = Some(pq.finish_report(&cfg.prequal));
                out.prequal_dirty = true;
                out.status.last_error =
                    Some("prequalification stopped: battery bank not ready".into());
            } else if !pq.dry_run && (!cfg.allow_fast_fcr || !control.writes_enabled) {
                pq.stopped = true;
                pq.report = Some(pq.finish_report(&cfg.prequal));
                out.prequal_dirty = true;
                out.status.last_error = Some(
                    "live prequalification requires allow_fast_fcr=true and control.writes_enabled=true"
                        .into(),
                );
            } else {
                let (freq, raw_w) = pq.target_at(
                    now,
                    cfg.fcr_deadband_hz,
                    cfg.fcr_hysteresis_hz,
                    cfg.fcr_dither_w,
                );
                let ler = bounds(
                    st.battery.soc_percent,
                    st.battery.capacity_wh,
                    policy,
                    &cfg.ler,
                );
                let w = ler.clamp_power(raw_w);
                let meter_net = (st.meter.available
                    && now.saturating_sub(st.meter.updated_at as i64) <= 10)
                    .then_some(st.meter.net_w);
                pq.record(now, subsec_ms, freq, w, st.battery.power_w, meter_net);
                out.status.state = Some(BalancingState::Activated.label().into());
                out.status.active_task_id = Some(format!("prequal:{}", pq.id));
                out.status.active_kind = Some(pq.kind.label().into());
                out.status.setpoint_w = Some(w);
                out.status.grid_freq_hz = Some(freq);
                out.status.soc_lower_percent = Some(ler.floor_percent);
                out.status.soc_upper_percent = Some(ler.ceil_percent);
                let live = !pq.dry_run;
                out.status.reason = Some(format!(
                    "prequal {}: {freq:.3} Hz -> {w} W ({})",
                    pq.id,
                    if live { "live" } else { "dry-run" }
                ));
                if live {
                    out.directive = Some(Directive {
                        watts: w,
                        reason: out.status.reason.clone().unwrap_or_default(),
                        inhibit_sleep: true,
                        preempt_ev: cfg.preempt_ev,
                        updated_unix: now.max(0) as u64,
                        fast: true,
                    });
                    out.status.fast_active = true;
                    out.status.fast_tick_ms = cfg.fast_tick_ms;
                    out.status.preempt_ev = cfg.preempt_ev;
                }
            }
        } else if !pq.is_running(now) && pq.report.is_none() {
            pq.report = Some(pq.finish_report(&cfg.prequal));
            out.prequal_dirty = true;
        }
        out.status.prequal = Some(pq.status(now));
    }
    out
}

/// Background controller owning the scheduler/metering tick.
pub struct Controller {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    store: TaskStore,
    settlement: SettlementLog,
    uplink: Option<Arc<Uplink>>,
    settled_net_eur: std::sync::Mutex<Option<f64>>,
}

impl Controller {
    /// Spawn the controller thread. When the shared Emaldo switch
    /// (`driver.vendor_cloud.enabled`) is false the loop still runs (cheap 1 s
    /// check) so enabling takes effect without a restart.
    pub fn start(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        device_id: String,
    ) -> Arc<Controller> {
        let store = cfg.gridrewards().clone();
        let settlement = SettlementLog::new(&cfg.dir());
        let uplink = Some(Uplink::start(cfg.clone(), telem.clone(), device_id));
        let settled_net_eur = std::sync::Mutex::new(Some(
            settlement
                .load_all()
                .iter()
                .map(|r| r.net_revenue_eur)
                .sum(),
        ));
        let c = Arc::new(Self {
            cfg,
            telem,
            store,
            settlement,
            uplink,
            settled_net_eur,
        });
        let c2 = c.clone();
        std::thread::Builder::new()
            .name("gridrewards".into())
            .spawn(move || {
                let mut last_persist = Instant::now();
                loop {
                    let gr = c2.cfg.get().gridrewards;
                    let tick_ms = if c2.store.fast_tick_ms().is_some() {
                        gr.fast_tick_ms
                    } else {
                        gr.tick_ms
                    }
                    .clamp(250, 5000);
                    let now_u = crate::telemetry::now_unix();
                    let (now, frac) = match SystemTime::now().duration_since(UNIX_EPOCH) {
                        Ok(d) => (d.as_secs() as i64, d.as_secs_f64()),
                        Err(_) => (now_u as i64, now_u as f64),
                    };
                    let out = c2.step(now, frac);
                    if out.dirty && last_persist.elapsed() >= Duration::from_secs(30) {
                        let _ = c2.store.update(|_| {});
                        last_persist = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(tick_ms));
                }
            })
            .expect("spawn gridrewards thread");
        c
    }

    /// Synchronous step (also used directly by tests).
    pub fn step(&self, now: i64, now_frac: f64) -> EngineOutput {
        let dcfg: DriverConfig = self.cfg.get();
        let mut gr_cfg = dcfg.gridrewards.clone();
        // Single user-facing switch: enabling the Emaldo integration enables
        // its cloud leg and Grid rewards together.
        gr_cfg.enabled = dcfg.vendor_cloud.enabled;
        gr_cfg.clamp();
        let st = self.telem.current();
        let mut tasks = self.store.list();
        let mut prequal = self.store.prequal();
        let uplink_status = self.uplink.as_ref().map(|u| u.status());
        let settled_net = *self.settled_net_eur.lock().unwrap();
        let out = evaluate_full(
            now,
            now_frac,
            &gr_cfg,
            &dcfg.policy,
            &dcfg.control,
            &st,
            &mut tasks,
            &mut prequal,
            uplink_status,
            settled_net,
        );
        if !out.settled_tasks.is_empty() {
            let mut sum = settled_net.unwrap_or(0.0);
            for t in &out.settled_tasks {
                let rec = SettlementRecord::from_task(
                    t,
                    now,
                    &gr_cfg.pricing,
                    dcfg.policy.optimizer.wear_eur_per_kwh,
                );
                sum += rec.net_revenue_eur;
                if let Err(e) = self.settlement.append(&rec) {
                    self.telem
                        .add_event("error", "gridrewards", format!("settlement log: {e}"));
                }
            }
            *self.settled_net_eur.lock().unwrap() = Some(sum);
            let _ = self.store.update(|list| *list = tasks.clone());
        } else {
            self.store.replace_all(tasks);
        }
        if out.prequal_dirty {
            let _ = self.store.set_prequal(prequal, true);
        } else {
            self.store.set_prequal(prequal, false).ok();
        }
        self.store.set_fast_tick_ms(if out.status.fast_active {
            Some(gr_cfg.fast_tick_ms)
        } else {
            None
        });
        self.store.set_directive(out.directive.clone());
        let mut status = out.status.clone();
        status.settled_net_eur = *self.settled_net_eur.lock().unwrap();
        let prequal_running = status.prequal.as_ref().is_some_and(|p| p.running);
        let fast_meter = status.fast_active || prequal_running;
        let for_telem = status.clone();
        self.telem.update(|s| {
            s.gridrewards = for_telem;
            // [gridrewards] seam: 1 s AC meter feedback during rehearsals.
            s.control.fast_meter_poll = fast_meter;
        });
        EngineOutput { status, ..out }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gridrewards::types::{FcrKind, Preparation};

    fn base_cfg(enabled: bool) -> Config {
        Config {
            enabled,
            ..Default::default()
        }
    }

    fn policy() -> PolicyConfig {
        PolicyConfig {
            reserve_percent: 15.0,
            absolute_min_percent: 10.0,
            charge_limit_w: 3000,
            discharge_limit_w: 3000,
            ..Default::default()
        }
    }

    fn healthy_state(soc: f64, freq: f64) -> State {
        let mut st = State::default();
        st.battery.modules = 3;
        st.battery.capacity_wh = 15_000.0;
        st.battery.soc_percent = soc;
        st.inverters.push(crate::telemetry::InverterState {
            balancing_freq_hz: freq,
            ..Default::default()
        });
        st
    }

    fn task(id: &str, kind: FcrKind, act: i64, end: i64, w: i32) -> Task {
        Task {
            id: id.into(),
            kind,
            max_power_w: w,
            down_power_w: None,
            start_unix: act,
            end_unix: end,
            activation_unix: act,
            ramp_up_secs: 0,
            ramp_down_secs: 0,
            preparation: Preparation::default(),
            stop: false,
            dry_run: false,
            aborted: false,
            created_unix: 0,
            metering: Default::default(),
            settled: false,
            latch: Default::default(),
        }
    }

    #[test]
    fn disabled_emits_no_directive_and_off_status() {
        let mut tasks = vec![task("t1", FcrKind::MfrrUp, 100, 1000, 2000)];
        let out = evaluate(
            200,
            200.0,
            &base_cfg(false),
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut tasks,
        );
        assert!(out.directive.is_none());
        assert_eq!(out.status.state.as_deref(), Some("off"));
        assert!(!out.status.enabled);
    }

    #[test]
    fn mfrr_up_activates_discharges_and_inhibits_sleep_and_ev() {
        let mut tasks = vec![task("m1", FcrKind::MfrrUp, 100, 1000, 2000)];
        let out = evaluate(
            200,
            200.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut tasks,
        );
        assert_eq!(out.status.state.as_deref(), Some("activated"));
        assert_eq!(out.status.e2e_state, Some(6));
        let d = out.directive.expect("active directive");
        assert_eq!(d.watts, -2000);
        assert!(d.inhibit_sleep && d.preempt_ev && !out.status.fast);
        assert!(out.dirty, "initial metering baseline is persisted");
        // One second later at 2000 W measured discharge: 2000 / 3600 Wh integrated.
        let mut st = healthy_state(50.0, 50.0);
        st.battery.power_w = -2000.0;
        let out2 = evaluate(
            201,
            201.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut tasks,
        );
        assert!(out2.dirty);
        // Trapezoid from 0 W (t=200) to -2000 W (t=201): average -1000 W * 1 s.
        assert!((tasks[0].metering.measured_wh + 1000.0 / 3600.0).abs() < 1e-6);
        assert_eq!(tasks[0].metering.activated_secs, 1.0);
        // Steady -2000 W for the next second adds the full -2000/3600 Wh.
        evaluate(
            202,
            202.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut tasks,
        );
        assert!((tasks[0].metering.measured_wh + 3000.0 / 3600.0).abs() < 1e-6);
        assert_eq!(tasks[0].metering.activated_secs, 2.0);
    }

    #[test]
    fn task_dry_run_computes_status_but_never_actuates_or_settles() {
        let mut t = task("dry-mfrr", FcrKind::MfrrUp, 100, 1000, 2000);
        t.dry_run = true;
        let mut tasks = vec![t];
        let out = evaluate(
            200,
            200.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut tasks,
        );
        assert!(
            out.directive.is_none(),
            "dry_run task must not emit a directive"
        );
        assert!(!out.status.fast_active);
        assert_eq!(out.status.setpoint_w, Some(-2000));
        assert!(
            out.status
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("dry-run"),
            "{:?}",
            out.status.reason
        );

        // After the window ends, a dry-run task is marked settled internally
        // without producing a settlement record for the payout log/uplink.
        let out_end = evaluate(
            1001,
            1001.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut tasks,
        );
        assert!(out_end.settled_tasks.is_empty());
        assert!(tasks[0].settled);

        // Also never actuate SOC preparation ahead of a dry-run window.
        let mut prep_dry = task("dry-prep", FcrKind::MfrrUp, 1000, 1900, 2000);
        prep_dry.dry_run = true;
        prep_dry.preparation = Preparation {
            enabled: true,
            upper_percent: 95.0,
            lower_percent: 40.0,
        };
        let mut prep_tasks = vec![prep_dry];
        let cfg = Config {
            enabled: true,
            prepare_lead_secs: 600,
            ..Default::default()
        };
        let prep_out = evaluate(
            700,
            700.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut prep_tasks,
        );
        assert_eq!(prep_out.status.state.as_deref(), Some("preparing"));
        assert!(
            prep_out.directive.is_none(),
            "dry-run task must not drive preparation power either"
        );
    }

    #[test]
    fn preparation_window_charges_ahead_of_up_task_and_wakes_inverters() {
        let mut t = task("m1", FcrKind::MfrrUp, 1000, 1900, 2000);
        t.preparation = Preparation {
            enabled: true,
            upper_percent: 80.0,
            lower_percent: 40.0,
        };
        let mut tasks = vec![t];
        let cfg = base_cfg(true);
        // 5 min before activation, SOC 50% -> charge at 3000 W.
        let out = evaluate(
            700,
            700.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &healthy_state(50.0, 50.0),
            &mut tasks,
        );
        assert_eq!(out.status.state.as_deref(), Some("preparing"));
        assert_eq!(out.status.e2e_state, Some(1));
        let d = out.directive.unwrap();
        assert_eq!(d.watts, 3000);
        assert!(d.inhibit_sleep && !d.preempt_ev);
        // Once at 82%, holds at 0 W but still keeps inverters awake.
        let out = evaluate(
            800,
            800.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &healthy_state(82.0, 50.0),
            &mut tasks,
        );
        assert_eq!(out.directive.unwrap().watts, 0);
    }

    #[test]
    fn fast_fcr_observes_without_actuating_until_allowed() {
        let mut tasks = vec![task("f1", FcrKind::FcrDUp, 100, 1000, 3000)];
        let mut cfg = base_cfg(true);
        let st = healthy_state(50.0, 49.7); // 0.2 Hz below 49.9 -> -1500 W
        let out = evaluate(
            200,
            200.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut tasks,
        );
        assert_eq!(out.status.state.as_deref(), Some("activated"));
        assert_eq!(out.status.setpoint_w, Some(-1500));
        assert!(out.directive.is_none(), "fast FCR gated off by default");
        assert!(out.status.reason.unwrap().contains("observe only"));

        cfg.allow_fast_fcr = true;
        let out = evaluate(
            201,
            201.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut tasks,
        );
        assert_eq!(out.directive.unwrap().watts, -1500);
    }

    #[test]
    fn ler_clamps_active_task_and_bak_loss_holds_zero() {
        let mut tasks = vec![task("m1", FcrKind::MfrrDown, 100, 1000, 3000)];
        // SOC 94% on 15 kWh: ceil = 93% -> no charge room left.
        let out = evaluate(
            200,
            200.0,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &healthy_state(94.0, 50.0),
            &mut tasks,
        );
        assert_eq!(out.directive.unwrap().watts, 0);

        // Stale active BAK seat -> error, no directive.
        let mut st = healthy_state(50.0, 50.0);
        let now = crate::telemetry::now_unix();
        let mut live_tasks = vec![task(
            "m2",
            FcrKind::MfrrDown,
            now as i64 - 10,
            now as i64 + 900,
            3000,
        )];
        st.can.active_poll = true;
        st.can.expected_seats = vec![(1, 1)];
        st.can.batteries.push(crate::telemetry::CanBattery {
            cabinet: 1,
            position: 1,
            last_seen: now - 60,
            ..Default::default()
        });
        let out = evaluate(
            now as i64,
            now as f64,
            &base_cfg(true),
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut live_tasks,
        );
        assert_eq!(out.status.state.as_deref(), Some("error"));
        assert!(out.directive.is_none());
    }

    /// Full end-to-end over real PTYs: an mFRR Down task is scheduled, the
    /// grid-rewards controller publishes a directive, the real policy engine
    /// consumes it, and the real control worker writes FC16 setpoints to all
    /// three fake HiSolar inverters — then stops them when the task ends.
    #[test]
    fn mfrr_task_end_to_end_over_modbus_pty() {
        use crate::control::Actuator;
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("lce-gr-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix();
        std::fs::write(
            dir.join("config.json"),
            r#"{"driver": {
                "control": {"writes_enabled": true, "min_write_interval_ms": 0, "inverter_timeout_ms": 500},
                "policy": {"mode": "auto", "fuse_guard": {"enabled": false}, "derate": {"enabled": false}},
                "vendor_cloud": {"enabled": true}
            }}"#,
        )
        .unwrap();
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let bus = crate::bus::Bus::new();
        let latched = Arc::new([const { AtomicI32::new(0) }; 3]);
        let ports = [
            crate::ptytest::open_pty(),
            crate::ptytest::open_pty(),
            crate::ptytest::open_pty(),
        ];
        let mut paths = Vec::new();
        for (i, (mut master, path)) in ports.into_iter().enumerate() {
            paths.push(path);
            let latched = latched.clone();
            std::thread::spawn(move || {
                let mut hdr = [0u8; 6];
                let mut block = [0u8; 12];
                while master.read_exact(&mut hdr).is_ok() {
                    let mut reply = match hdr[1] {
                        3 => {
                            let mut crc = [0u8; 2];
                            if master.read_exact(&mut crc).is_err() {
                                break;
                            }
                            let addr = u16::from_be_bytes([hdr[2], hdr[3]]);
                            let count = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
                            if addr == 0x0FD8 && count >= 1 {
                                block[0..2].copy_from_slice(
                                    &(latched[i].load(SeqCst) as i16).to_be_bytes(),
                                );
                            }
                            let mut v = vec![hdr[0], 3, (count * 2) as u8];
                            v.extend_from_slice(&block[..count * 2]);
                            v
                        }
                        16 => {
                            let mut bc = [0u8; 1];
                            if master.read_exact(&mut bc).is_err() {
                                break;
                            }
                            let n = bc[0] as usize;
                            let mut tail = vec![0u8; n + 2];
                            if master.read_exact(&mut tail).is_err() {
                                break;
                            }
                            if n >= 2 {
                                let v = i16::from_be_bytes([tail[0], tail[1]]) as i32;
                                latched[i].store(v, SeqCst);
                                block[0..2].copy_from_slice(&(v as i16).to_be_bytes());
                            }
                            hdr.to_vec()
                        }
                        _ => break,
                    };
                    reply.extend(crate::modbus::crc16(&reply));
                    if master.write_all(&reply).is_err() {
                        break;
                    }
                }
            });
        }
        let mut c = cfg.get();
        c.hardware.inverter_family = "hisolar".into();
        c.hardware.inverter_ports = paths;
        cfg.set_runtime(c);
        bus.attach_all(
            cfg.get()
                .hardware
                .inverter_ports
                .iter()
                .map(|p| crate::serial::SerialPort::open(p, 9600).unwrap())
                .collect(),
        );
        cfg.limits().ensure_file().unwrap();
        let telem = TelemStore::new();
        telem.update(|s| {
            s.inverter_family = "hisolar".into();
            s.battery.modules = 3;
            s.battery.capacity_wh = 15_000.0;
            s.battery.soc_percent = 50.0;
            // Downward balancing charges the battery: the hard-limits layer
            // always enforces the main-fuse guard on charging, which needs a
            // fresh grid-meter sample.
            s.meter.available = true;
            s.meter.updated_at = now;
            s.meter.voltage_v = [230.0, 230.0, 230.0];
            s.meter.current_a = [1.0, 1.0, 1.0];
            s.meter.power_w = [230, 230, 230];
        });
        let ctrl = crate::control::Controller::new(cfg.clone(), telem.clone(), bus, dir.clone());

        // Schedule an immediate mFRR Down window (+900 W charge).
        let t = task(
            "e2e-mfrr",
            FcrKind::MfrrDown,
            now as i64 - 5,
            now as i64 + 600,
            900,
        );
        cfg.gridrewards().upsert(t).unwrap();
        let gr = Controller {
            cfg: cfg.clone(),
            telem: telem.clone(),
            store: cfg.gridrewards().clone(),
            settlement: SettlementLog::new(&dir),
            uplink: None,
            settled_net_eur: std::sync::Mutex::new(Some(0.0)),
        };
        gr.step(now as i64, now as f64);

        let act = crate::control::RegisterActuator::new(ctrl.clone());
        let engine =
            crate::policy::Engine::new_detached(cfg.clone(), telem.clone(), act.clone(), None);
        engine.tick_once_for_test();

        let deadline = Instant::now() + Duration::from_secs(8);
        while act.status().confirmed_w != Some(900) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            ctrl.status()
                .last_result
                .contains("max_power=900 -> written+verified"),
            "all three phases received the +300 W/phase mFRR Down setpoint: {}",
            ctrl.status().last_result
        );
        assert_eq!(
            latched.each_ref().map(|a| a.load(SeqCst)),
            [300, 300, 300],
            "900 W system = +300 W per phase (+ = charge)"
        );
        assert_eq!(telem.current().policy.setpoint_w, 900);
        assert!(telem.current().policy.reason.contains("gridrewards"));

        // Cancel the task: next grid-rewards step clears the directive and
        // the policy engine zeroes the latched setpoint on all inverters.
        cfg.gridrewards().cancel("e2e-mfrr", now as i64).unwrap();
        gr.step(now as i64 + 1, now as f64 + 1.0);
        engine.tick_once_for_test();
        let deadline = Instant::now() + Duration::from_secs(8);
        while latched.each_ref().map(|a| a.load(SeqCst)) != [0, 0, 0] && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(latched.each_ref().map(|a| a.load(SeqCst)), [0, 0, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fast FCR-D Up: consecutive sub-second setpoint changes bypass the
    /// 5 000 ms planner rate limit, and after the first write they use the
    /// cached block template (no FC03 pre-read) until the periodic verify.
    #[test]
    fn fast_fcr_bypasses_planner_rate_limit_and_skips_preread() {
        use crate::control::Actuator;
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::SeqCst};
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("lce-gr-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix();
        std::fs::write(
            dir.join("config.json"),
            r#"{"driver": {
                "control": {"writes_enabled": true, "min_write_interval_ms": 5000, "max_writes_per_minute": 2, "fast_verify_secs": 60, "inverter_timeout_ms": 500, "skip_noop_writes": true},
                "policy": {"mode": "optimize", "fuse_guard": {"enabled": false}, "derate": {"enabled": false}},
                "vendor_cloud": {"enabled": true},
                "gridrewards": {"allow_fast_fcr": true, "fast_tick_ms": 250}
            }}"#,
        )
        .unwrap();
        cfg_limits_file(&dir);
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        let bus = crate::bus::Bus::new();
        let latched = Arc::new([const { AtomicI32::new(0) }; 3]);
        let fc03_count = Arc::new([const { AtomicUsize::new(0) }; 3]);
        let fc16_count = Arc::new([const { AtomicUsize::new(0) }; 3]);
        let mut paths = Vec::new();
        for i in 0..3 {
            let (mut master, path) = crate::ptytest::open_pty();
            paths.push(path);
            let (latched, fc03_count, fc16_count) =
                (latched.clone(), fc03_count.clone(), fc16_count.clone());
            std::thread::spawn(move || {
                let mut hdr = [0u8; 6];
                let mut block = [0x02, 0x30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // template: 0x0FD9=560
                while master.read_exact(&mut hdr).is_ok() {
                    let mut reply = match hdr[1] {
                        3 => {
                            let mut crc = [0u8; 2];
                            if master.read_exact(&mut crc).is_err() {
                                break;
                            }
                            fc03_count[i].fetch_add(1, SeqCst);
                            let count = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
                            block[0..2]
                                .copy_from_slice(&(latched[i].load(SeqCst) as i16).to_be_bytes());
                            let mut v = vec![hdr[0], 3, (count * 2) as u8];
                            v.extend_from_slice(&block[..count * 2]);
                            v
                        }
                        16 => {
                            let mut bc = [0u8; 1];
                            if master.read_exact(&mut bc).is_err() {
                                break;
                            }
                            let mut tail = vec![0u8; bc[0] as usize + 2];
                            if master.read_exact(&mut tail).is_err() {
                                break;
                            }
                            fc16_count[i].fetch_add(1, SeqCst);
                            let v = i16::from_be_bytes([tail[0], tail[1]]) as i32;
                            latched[i].store(v, SeqCst);
                            hdr.to_vec()
                        }
                        _ => break,
                    };
                    reply.extend(crate::modbus::crc16(&reply));
                    if master.write_all(&reply).is_err() {
                        break;
                    }
                }
            });
        }
        let mut c = cfg.get();
        c.hardware.inverter_family = "hisolar".into();
        c.hardware.inverter_ports = paths;
        cfg.set_runtime(c);
        bus.attach_all(
            cfg.get()
                .hardware
                .inverter_ports
                .iter()
                .map(|p| crate::serial::SerialPort::open(p, 9600).unwrap())
                .collect(),
        );
        let telem = TelemStore::new();
        telem.update(|s| {
            s.inverter_family = "hisolar".into();
            s.battery.modules = 3;
            s.battery.capacity_wh = 15_000.0;
            s.battery.soc_percent = 50.0;
            s.inverters.push(crate::telemetry::InverterState {
                balancing_freq_hz: 49.70,
                ..Default::default()
            });
        });
        let ctrl = crate::control::Controller::new(cfg.clone(), telem.clone(), bus, dir.clone());
        cfg.gridrewards()
            .upsert(task(
                "fast-d",
                FcrKind::FcrDUp,
                now as i64 - 5,
                now as i64 + 600,
                3000,
            ))
            .unwrap();
        let gr = Controller {
            cfg: cfg.clone(),
            telem: telem.clone(),
            store: cfg.gridrewards().clone(),
            settlement: SettlementLog::new(&dir),
            uplink: None,
            settled_net_eur: std::sync::Mutex::new(Some(0.0)),
        };
        let act = crate::control::RegisterActuator::new(ctrl.clone());
        let engine =
            crate::policy::Engine::new_detached(cfg.clone(), telem.clone(), act.clone(), None);
        let wait_w = |want: i32| {
            let deadline = Instant::now() + Duration::from_secs(6);
            while act.status().confirmed_w != Some(want) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                act.status().confirmed_w,
                Some(want),
                "{}",
                ctrl.status().last_result
            );
        };

        // First activation: -1500 W (-500 W/phase) — includes snapshot/startup reads.
        gr.step(now as i64, now as f64);
        assert!(gr.store.fast_tick_ms().is_some());
        engine.tick_once_for_test();
        wait_w(-1500);
        let reads_after_first = fc03_count.each_ref().map(|a| a.load(SeqCst));
        assert!(reads_after_first.iter().all(|&n| n >= 1));

        // Immediately (< 5 s later, with max_writes_per_minute = 2 already
        // exceeded by the first write!): frequency drops to 49.60 Hz -> -2250 W.
        telem.update(|s| s.inverters[0].balancing_freq_hz = 49.60);
        gr.step(now as i64 + 1, now as f64 + 1.0);
        engine.tick_once_for_test();
        wait_w(-2250);
        assert_eq!(
            fc03_count.each_ref().map(|a| a.load(SeqCst)),
            reads_after_first,
            "fast lane must not issue FC03 pre-reads between periodic verifications"
        );
        assert_eq!(
            latched.each_ref().map(|a| a.load(SeqCst)),
            [-750, -750, -750],
            "signed cap + setpoint mirrored per phase"
        );

        // Frequency recovers above 49.9 + hysteresis -> 0 W.
        telem.update(|s| s.inverters[0].balancing_freq_hz = 50.0);
        gr.step(now as i64 + 2, now as f64 + 2.0);
        engine.tick_once_for_test();
        wait_w(0);
        assert!(fc16_count.each_ref().map(|a| a.load(SeqCst))[0] >= 3);

        // An ordinary fast write of the already-confirmed 0 W is a no-op
        // cache hit (no FC16 on the wire), whereas the benchmark's verified
        // fast write must always reach every inverter so latency numbers
        // reflect real bus traffic rather than cache hits.
        let fc16_before_noop = fc16_count.each_ref().map(|a| a.load(SeqCst));
        let writes_before = ctrl.status().write_count;
        ctrl.request_system_fast(0x0FD8, 0, "test", "noop");
        let deadline = Instant::now() + Duration::from_secs(3);
        while ctrl.status().write_count == writes_before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ctrl.status().write_count > writes_before);
        assert_eq!(
            fc16_count.each_ref().map(|a| a.load(SeqCst)),
            fc16_before_noop
        );
        let writes_before = ctrl.status().write_count;
        ctrl.request_system_fast_verified(0x0FD8, 0, "test", "bench");
        let deadline = Instant::now() + Duration::from_secs(3);
        while ctrl.status().write_count == writes_before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ctrl.status().write_count > writes_before);
        assert_eq!(
            fc16_count.each_ref().map(|a| a.load(SeqCst)),
            fc16_before_noop.map(|n| n + 1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cfg_limits_file(dir: &std::path::Path) {
        let cfg = ConfigStore::load(&dir.join("config.json")).unwrap();
        cfg.limits().ensure_file().unwrap();
    }

    #[test]
    fn prequal_dry_run_observes_and_live_run_drives_fast_directive() {
        let now = 10_000i64;
        let cfg = Config {
            enabled: true,
            allow_fast_fcr: true,
            ..Default::default()
        };
        let st = healthy_state(50.0, 50.0);
        let mut tasks = Vec::new();
        let mut pq = Some(PrequalRun {
            id: "pq-test".into(),
            kind: FcrKind::FcrDDown,
            waveform: crate::gridrewards::fcr::TestWaveform::Step {
                base_hz: 50.0,
                step_hz: 0.4,
                period_secs: 10.0,
                duty_percent: 50.0,
            },
            max_power_w: 2000,
            started_unix: now,
            duration_secs: 20,
            dry_run: true,
            baseline_battery_w: 0.0,
            baseline_grid_w: None,
            samples: Vec::new(),
            report: None,
            stopped: false,
            latch: Default::default(),
        });
        let out = evaluate_full(
            now + 1,
            now as f64 + 1.0,
            &cfg,
            &policy(),
            &ControlConfig::default(),
            &st,
            &mut tasks,
            &mut pq,
            None,
            None,
        );
        assert!(out.directive.is_none(), "dry-run prequal never writes");
        assert!(!out.status.fast_active);
        assert_eq!(pq.as_ref().unwrap().samples.len(), 1);
        assert_eq!(out.status.setpoint_w, Some(1500)); // 50.4 Hz -> 75% of 2000 W charge

        // Live prequal drives the fast lane.
        pq.as_mut().unwrap().dry_run = false;
        let out = evaluate_full(
            now + 2,
            now as f64 + 2.0,
            &cfg,
            &policy(),
            &ControlConfig {
                writes_enabled: true,
                ..Default::default()
            },
            &st,
            &mut tasks,
            &mut pq,
            None,
            None,
        );
        let d = out.directive.expect("live prequal directive");
        assert!(d.fast && out.status.fast_active);
        assert_eq!(d.watts, 1500);

        // Without writes_enabled, live prequal aborts safely.
        pq.as_mut().unwrap().report = None;
        let out = evaluate_full(
            now + 3,
            now as f64 + 3.0,
            &cfg,
            &policy(),
            &ControlConfig {
                writes_enabled: false,
                ..Default::default()
            },
            &st,
            &mut tasks,
            &mut pq,
            None,
            None,
        );
        assert!(out.directive.is_none());
        assert!(pq.as_ref().unwrap().stopped);
        assert!(pq.as_ref().unwrap().report.is_some());
    }
}
