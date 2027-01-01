// SPDX-License-Identifier: GPL-3.0-only
//! Short-lived handoff between the Modbus worker and the history sampler.
//! Never perform network or file I/O while holding this lock.
use crate::config::AcPlanning;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Observation {
    mode: AcPlanning,
    at: Instant,
    watts: Option<f64>,
}

impl Observation {
    fn sample(&self, now: Instant) -> Option<(f64, f64)> {
        let restore = match self.mode {
            AcPlanning::Off => return None,
            AcPlanning::Gross => 0.0,
            AcPlanning::Net => 1.0,
        };
        let watts = self.watts.filter(|w| {
            w.is_finite() && *w >= 0.0 && now.duration_since(self.at) <= Duration::from_secs(30)
        });
        Some((
            if self.watts == Some(-2.0) {
                -2.0
            } else {
                watts.unwrap_or(-1.0)
            },
            restore,
        ))
    }
}

// A change of configuration must never pair old watts with a new scope.
static LATEST: Mutex<Option<(String, Observation)>> = Mutex::new(None);

fn store_sample(scope: String, mode: AcPlanning, watts: Option<f64>) {
    let obs = Observation {
        mode,
        watts,
        at: Instant::now(),
    };
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some((scope, obs));
}

pub fn publish(mode: AcPlanning, watts: Option<f64>) {
    // Called with None while CONFIG is locked during a transition.
    let scope = if watts.is_some() {
        context().0
    } else {
        String::new()
    };
    store_sample(scope, mode, watts);
}

pub fn snapshot() -> Option<(f64, f64)> {
    let restore = requested()?;
    let (scope, _, reason) = context();
    let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    let sampled = latest
        .as_ref()
        .and_then(|(source, obs)| obs.sample(Instant::now()).map(|(w, r)| (source, w, r)));
    Some(match sampled {
        Some((source, w, r))
            if reason.is_none() && (source.is_empty() || *source == scope) && r == restore =>
        {
            (w, r)
        }
        _ => (-2.0, restore),
    })
}

pub fn publish_checked(cfg: &crate::config::ExternalPvConfig, watts: Option<f64>, rejected: bool) {
    store_sample(
        scope_for(cfg),
        cfg.planning_mode(),
        if rejected { Some(-2.0) } else { watts },
    );
}
static CONFIG: Mutex<Option<crate::config::ExternalPvConfig>> = Mutex::new(None);
static STORE: Mutex<Option<std::sync::Arc<crate::config::Store>>> = Mutex::new(None);
pub fn register(store: std::sync::Arc<crate::config::Store>) {
    *STORE.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
}
pub fn configure(cfg: &crate::config::ExternalPvConfig) {
    let mut previous = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = cfg.clone();
    if let Some(old) = previous.as_ref() {
        preserve_epoch(old, &mut cfg);
    }
    if previous.as_ref() != Some(&cfg) {
        publish(cfg.planning_mode(), None);
        *previous = Some(cfg);
    }
}
/// Ignore a caller-supplied epoch. Persist a fresh epoch on every topology,
/// limit or mode change, including off/on and A -> B -> A transitions.
pub fn preserve_epoch(
    old: &crate::config::ExternalPvConfig,
    new: &mut crate::config::ExternalPvConfig,
) {
    new.learning_epoch = old.learning_epoch.clone();
    if old != new {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        new.learning_epoch = format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
    }
}
pub fn current_config() -> Option<crate::config::ExternalPvConfig> {
    let live = STORE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let cfg = live
        .map(|s| s.get().external_pv)
        .or_else(|| CONFIG.lock().unwrap_or_else(|e| e.into_inner()).clone());
    cfg
}
pub fn requested() -> Option<f64> {
    match current_config()?.planning_mode() {
        AcPlanning::Off => None,
        AcPlanning::Net => Some(1.0),
        AcPlanning::Gross => Some(0.0),
    }
}
fn scope_for(cfg: &crate::config::ExternalPvConfig) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(cfg)
        .unwrap_or_default()
        .hash(&mut hash);
    format!("guard1-{:016x}", hash.finish())
}

pub fn context() -> (String, u32, Option<String>) {
    let Some(cfg) = current_config() else {
        return (String::new(), 0, Some("topology not confirmed".into()));
    };
    (
        scope_for(&cfg),
        cfg.external_limit_w,
        eligibility(&cfg).err().map(str::to_string),
    )
}
/// A rejected live observation must invalidate cached plans immediately,
/// without waiting for the five-minute history sampler.
pub fn blocked() -> bool {
    snapshot().is_some_and(|(w, _)| w == -2.0)
}
pub fn revision() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    context().0.hash(&mut hash);
    blocked().hash(&mut hash);
    hash.finish()
}
pub fn eligibility(cfg: &crate::config::ExternalPvConfig) -> Result<(), &'static str> {
    if !cfg.topology_confirmed {
        return Err("topology not confirmed");
    }
    if !(1..=1_000_000).contains(&cfg.external_limit_w) {
        return Err("explicit external AC limit required (1..=1000000 W)");
    }
    if !cfg.valid() {
        return Err("invalid external PV configuration");
    }
    if cfg.planning_mode() == AcPlanning::Off {
        return Err("external AC planning off");
    }
    Ok(())
}

/// Scoped exception to the legacy -2 kW derived-load floor. A complete,
/// validated external group may explain negative net demand, but must not
/// bless an impossible balance or stale internal measurements. Core-MPPT
/// installations retain the old rule until their freshness path is verified.
pub(crate) fn net_export_balance(st: &crate::telemetry::State, external: f64) -> Option<f64> {
    let cfg = current_config()?;
    if cfg.planning_mode() != AcPlanning::Net || eligibility(&cfg).is_err() {
        return None;
    }
    let now = crate::telemetry::now_unix();
    let fresh = |at: u64| at > 0 && at <= now && now - at <= 5;
    if st.pv.power_w != 0.0
        || st.pv.mppts != 0
        || !fresh(st.grid.updated_at)
        || !st.can.enabled
        || st.can.batteries.is_empty()
        || st.battery.modules as usize != st.can.batteries.len()
        || !crate::can_poll::bank_ready(&st.can, now)
        || !st.can.expected_seats.iter().all(|id| {
            st.can
                .batteries
                .iter()
                .any(|b| (b.cabinet, b.position) == *id)
        })
        || !st.can.batteries.iter().all(|b| fresh(b.last_seen))
        || !st.grid.net_w.is_finite()
        || !st.battery.power_w.is_finite()
        || !external.is_finite()
        || external < 0.0
        || external > f64::from(cfg.external_limit_w)
    {
        return None;
    }
    let balance = st.pv.power_w + st.grid.net_w - st.battery.power_w;
    if balance >= -2000.0
        || measurement_reason(balance, st.pv.power_w, external, 1.0, cfg.external_limit_w).is_some()
        || !(0.0..=50000.0).contains(&(balance + external))
    {
        return None;
    }
    Some(balance)
}
/// Derived load is explicitly core PV + grid - charging battery, hence it
/// is net of separate AC PV. It cannot truthfully be declared gross. Also
/// reject the frozen value derive_load retains outside its accepted range.
pub fn derived_reason(
    st: &crate::telemetry::State,
    restore: f64,
    external: f64,
) -> Option<&'static str> {
    if !st.load.derived || external < 100.0 {
        return None;
    }
    if restore == 0.0 {
        return Some("derived load is net: gross mode inconsistent");
    }
    let balance = st.pv.power_w + st.grid.net_w - st.battery.power_w;
    if balance < -2000.0 && net_export_balance(st, external).is_none() {
        return Some("strong net export lacks fresh verified measurements");
    }
    if !balance.is_finite() || (st.load.net_w - balance).abs() > 50.0_f64.max(balance.abs() * 0.05)
    {
        return Some("derived net load is stale/inconsistent with power balance");
    }
    None
}

/// A conservative heuristic, not proof of physical topology. Equal production
/// can occur on independent roofs; fail closed and ask for measurement review.
pub fn measurement_reason(
    load: f64,
    core: f64,
    external: f64,
    restore: f64,
    limit: u32,
) -> Option<&'static str> {
    if !load.is_finite() || !core.is_finite() || core < 0.0 {
        return Some("invalid core/load measurement");
    }
    if external >= 0.0 && (!external.is_finite() || external > limit as f64) {
        return Some("external AC exceeds configured limit");
    }
    if external.is_nan() || external.is_infinite() {
        return Some("invalid external AC");
    }
    if external >= 100.0
        && core >= 100.0
        && (external - core).abs() <= 20.0_f64.max(external.max(core) * 0.03)
    {
        return Some("possible overlap with core PV");
    }
    if restore == 0.0 && load < 0.0 {
        return Some("negative gross load: check net/gross mode");
    }
    if restore == 1.0 && external >= 0.0 && load + external < 0.0 {
        return Some("negative reconstructed load: check topology/mode");
    }
    None
}

/// Serializes tests that mutate the process-global AC planner handoff and
/// restores a clean `None` state both before and after each guarded test
/// (including when a test panics). Re-entrant on the same thread.
#[cfg(test)]
mod test_support {
    use super::*;
    use std::cell::Cell;
    use std::sync::{MutexGuard, OnceLock};

    thread_local! {
        static HELD: Cell<bool> = const { Cell::new(false) };
    }

    fn global_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn reset() {
        *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *CONFIG.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *STORE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) struct TestGuard {
        lock: Option<MutexGuard<'static, ()>>,
    }

    pub(crate) fn test_guard() -> TestGuard {
        if HELD.with(|h| h.replace(true)) {
            return TestGuard { lock: None };
        }
        let guard = global_lock().lock().unwrap_or_else(|e| e.into_inner());
        reset();
        TestGuard { lock: Some(guard) }
    }

    impl Drop for TestGuard {
        fn drop(&mut self) {
            if let Some(g) = self.lock.take() {
                reset();
                HELD.with(|h| h.set(false));
                drop(g);
            }
        }
    }
}

#[cfg(test)]
pub(crate) use test_support::test_guard;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExternalPvConfig, ExternalPvKind, ExternalPvSource};

    #[test]
    fn derived_net_gross_and_frozen_load() {
        let _guard = test_guard();
        let mut st = crate::telemetry::State::default();
        st.load.derived = true;
        st.load.net_w = 600.0;
        st.grid.net_w = 600.0;
        assert!(derived_reason(&st, 0.0, 1000.0).is_some());
        assert!(derived_reason(&st, 1.0, 1000.0).is_none());
        st.grid.net_w = -4000.0;
        assert!(derived_reason(&st, 1.0, 1000.0).is_some());
        st.load.derived = false;
        assert!(derived_reason(&st, 0.0, 1000.0).is_none());
    }

    #[test]
    fn legacy_defaults_and_duplicate_channels() {
        let _guard = test_guard();
        let mut cfg: ExternalPvConfig = serde_json::from_str(
            r#"{"enabled":true,"host":"Garage","kind":"sunspec","unit_id":126}"#,
        )
        .unwrap();
        assert_eq!(cfg.planning_mode(), AcPlanning::Off);
        assert!(cfg.valid());
        cfg.planning = AcPlanning::Net;
        cfg.additional.push(ExternalPvSource {
            host: "garage.".into(),
            port: 502,
            unit_id: 126,
            kind: ExternalPvKind::Huawei,
        });
        assert!(!cfg.valid());
        cfg.additional[0].unit_id = 1;
        assert!(cfg.valid());
        let encoded = serde_json::to_string(&cfg).unwrap();
        assert_eq!(
            serde_json::from_str::<ExternalPvConfig>(&encoded).unwrap(),
            cfg
        );
        cfg.enabled = false;
        assert_eq!(cfg.planning_mode(), AcPlanning::Off);
    }

    #[test]
    fn old_poll_finishing_after_a_config_change_is_rejected() {
        let _guard = test_guard();
        let a = ExternalPvConfig {
            host: "source-a.invalid".into(),
            enabled: true,
            planning: AcPlanning::Net,
            external_limit_w: 10000,
            topology_confirmed: true,
            ..Default::default()
        };
        let b = ExternalPvConfig {
            host: "source-b.invalid".into(),
            ..a.clone()
        };
        configure(&b);
        let b = current_config().unwrap();
        publish_checked(&a, Some(1000.0), false);
        assert_eq!(snapshot(), Some((-2.0, 1.0)));
        publish_checked(&b, Some(1000.0), false);
        assert_eq!(snapshot(), Some((1000.0, 1.0)));
        configure(&ExternalPvConfig::default());
    }

    #[test]
    fn stale_missing_and_zero_are_distinct() {
        let _guard = test_guard();
        let at = Instant::now();
        let mut obs = Observation {
            mode: AcPlanning::Net,
            at,
            watts: Some(0.0),
        };
        assert_eq!(obs.sample(at), Some((0.0, 1.0)));
        assert_eq!(obs.sample(at + Duration::from_secs(31)), Some((-1.0, 1.0)));
        obs.mode = AcPlanning::Gross;
        obs.watts = Some(1368.0);
        assert_eq!(obs.sample(at), Some((1368.0, 0.0)));
        for bad in [None, Some(f64::NAN), Some(-10.0)] {
            obs.watts = bad;
            assert_eq!(obs.sample(at), Some((-1.0, 0.0)));
        }
        obs.mode = AcPlanning::Off;
        assert_eq!(obs.sample(at), None);
    }

    #[test]
    fn solar0407_expired_ac_cannot_extend_the_derived_load_bound() {
        let _g = test_guard();
        configure(&ExternalPvConfig {
            enabled: true,
            host: "offline.invalid".into(),
            planning: AcPlanning::Net,
            topology_confirmed: true,
            external_limit_w: 24500,
            ..Default::default()
        });
        let cfg = current_config().unwrap();
        assert!(eligibility(&cfg).is_ok());
        let now = crate::telemetry::now_unix();
        let mut initial = crate::telemetry::State::default();
        initial.load.derived = true;
        initial.load.net_w = 600.0;
        initial.grid.net_w = -2400.0;
        initial.grid.updated_at = now;
        initial.battery.modules = 1;
        initial.can.enabled = true;
        initial.can.active_poll = true;
        initial.can.expected_seats = vec![(1, 1)];
        initial.can.batteries = vec![crate::telemetry::CanBattery {
            cabinet: 1,
            position: 1,
            last_seen: now,
            ..Default::default()
        }];
        assert_eq!(net_export_balance(&initial, 3000.0), Some(-2400.0));

        // Positive control: this exact internal state admits a fresh AC handoff.
        publish_checked(&cfg, Some(3000.0), false);
        assert_eq!(snapshot(), Some((3000.0, 1.0)));
        let mut fresh = initial.clone();
        crate::telemetry::derive_load(&mut fresh);
        assert_eq!(fresh.load.net_w, -2400.0);

        // Change only handoff age. Internal samples/configuration stay identical.
        LATEST.lock().unwrap().as_mut().unwrap().1.at = Instant::now() - Duration::from_secs(31);
        let mut expired = initial.clone();
        crate::telemetry::derive_load(&mut expired);
        assert_eq!(expired.load.net_w, 600.0);
        assert_eq!(snapshot(), Some((-1.0, 1.0)));

        // A newly published group restores acceptance without changing the state.
        publish_checked(&cfg, Some(3000.0), false);
        let mut recovered = initial;
        crate::telemetry::derive_load(&mut recovered);
        assert_eq!(recovered.load.net_w, -2400.0);
    }
}
