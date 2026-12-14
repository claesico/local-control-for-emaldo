// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Hard safety limits, kept in their own file (`hardlimits.json`, next to the
// config) so that no settings save, schedule, MQTT command or software update
// can loosen them.
//
// They are enforced twice: on the policy the engine plans with, and again in
// the register controller, the one path every setpoint takes to the inverters.
// Changing them takes two separate confirmations with the admin password.
//
// An unreadable or invalid file does not fall back to the defaults, which
// could be looser than what the owner chose: it stops all charging and
// discharging until the file is repaired.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{
    PolicyConfig, FUSE_LIMIT_PERCENT_RANGE, MAIN_FUSE_A_RANGE, MAX_BATTERY_POWER_W,
};
use crate::telemetry::State;

pub const FILE_NAME: &str = "hardlimits.json";

/// Battery data older than this cannot show that a limit is being respected.
const SOC_MAX_AGE_SECS: u64 = 60;
/// The periodic balancing charge ends at this SOC, so a lower maximum would
/// leave its window open for good.
const BALANCING_TARGET_PERCENT: f64 = 99.0;
const CONFIRM_WINDOW: Duration = Duration::from_secs(120);
const CONFIRM_ATTEMPTS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardLimits {
    /// No discharging at or below this state of charge.
    pub min_soc_percent: f64,
    /// No charging at or above this state of charge.
    pub max_soc_percent: f64,
    /// Highest share of the main fuse rating that charging may load a phase to.
    pub max_fuse_load_percent: u32,
    /// Largest main fuse the settings may claim, per phase.
    pub max_main_fuse_a: u32,
    /// Charge and discharge ceiling for the whole bank.
    pub max_power_w: i32,
}

impl Default for HardLimits {
    fn default() -> Self {
        HardLimits {
            min_soc_percent: 10.0,
            max_soc_percent: 95.0,
            max_fuse_load_percent: 90,
            max_main_fuse_a: 20,
            max_power_w: MAX_BATTERY_POWER_W,
        }
    }
}

impl HardLimits {
    /// Bounds no file or request can go beyond.
    pub fn validate(&self) -> Result<(), String> {
        let check = |ok: bool, message: &str| if ok { Ok(()) } else { Err(message.to_string()) };
        check(
            (5.0..=50.0).contains(&self.min_soc_percent),
            "minimum battery level must be 5..50 %",
        )?;
        check(
            (50.0..=100.0).contains(&self.max_soc_percent),
            "maximum battery level must be 50..100 %",
        )?;
        check(
            self.min_soc_percent < self.max_soc_percent,
            "minimum level must be below the maximum",
        )?;
        check(
            FUSE_LIMIT_PERCENT_RANGE.contains(&self.max_fuse_load_percent),
            "maximum fuse load must be 50..100 %",
        )?;
        check(
            MAIN_FUSE_A_RANGE.contains(&self.max_main_fuse_a),
            "largest main fuse must be 6..125 A",
        )?;
        check(
            (0..=MAX_BATTERY_POWER_W).contains(&self.max_power_w),
            "maximum power must be 0..10000 W",
        )
    }

    /// Tighten a policy to these limits. Works on a copy in memory: the
    /// settings file keeps what the user entered.
    pub fn apply_to_policy(&self, policy: &mut PolicyConfig) {
        policy.reserve_percent = policy.reserve_percent.max(self.min_soc_percent);
        policy.absolute_min_percent = policy.absolute_min_percent.max(self.min_soc_percent);
        policy.optimizer.max_soc_percent =
            policy.optimizer.max_soc_percent.min(self.max_soc_percent);
        if self.max_soc_percent < BALANCING_TARGET_PERCENT {
            policy.optimizer.full_charge_interval_days = 0;
        }
        // 0 means "no limit" in the settings, so it becomes the ceiling.
        let cap = |watts: i32| {
            if watts <= 0 {
                self.max_power_w
            } else {
                watts.min(self.max_power_w)
            }
        };
        policy.charge_limit_w = cap(policy.charge_limit_w);
        policy.discharge_limit_w = cap(policy.discharge_limit_w);
        policy.fuse_guard.enabled = true;
        policy.fuse_guard.limit_percent = policy
            .fuse_guard
            .limit_percent
            .min(self.max_fuse_load_percent);
        policy.fuse_guard.main_fuse_a = policy.fuse_guard.main_fuse_a.min(self.max_main_fuse_a);
    }

    /// Why settings may not be saved as they are, if they exceed a limit.
    pub fn violation(&self, policy: &PolicyConfig) -> Option<String> {
        let min = self.min_soc_percent;
        if policy.reserve_percent < min || policy.absolute_min_percent < min {
            return Some(format!(
                "reserve and absolute minimum must be at least {min} % (hard limit)"
            ));
        }
        if policy.optimizer.max_soc_percent > self.max_soc_percent {
            return Some(format!(
                "maximum charge level must be at most {} % (hard limit)",
                self.max_soc_percent
            ));
        }
        if policy.charge_limit_w > self.max_power_w || policy.discharge_limit_w > self.max_power_w {
            return Some(format!(
                "max charge and discharge must be at most {} W (hard limit)",
                self.max_power_w
            ));
        }
        let fuse = &policy.fuse_guard;
        if !fuse.enabled {
            return Some("main fuse protection cannot be switched off (hard limit)".into());
        }
        if fuse.limit_percent > self.max_fuse_load_percent {
            return Some(format!(
                "fuse limit must be at most {} % (hard limit)",
                self.max_fuse_load_percent
            ));
        }
        if fuse.main_fuse_a > self.max_main_fuse_a {
            return Some(format!(
                "main fuse size must be at most {} A (hard limit)",
                self.max_main_fuse_a
            ));
        }
        None
    }

    /// Like [`Self::violation`], ignoring values the save leaves unchanged.
    /// After a limit is tightened, an older setting above it (already capped
    /// in effect) must not make every other save fail.
    pub fn new_violation(&self, stored: &PolicyConfig, wanted: &PolicyConfig) -> Option<String> {
        let mut tight = wanted.clone();
        self.apply_to_policy(&mut tight);
        let mut probe = wanted.clone();
        macro_rules! excuse_unchanged {
            ($($field:ident).+) => {
                if wanted.$($field).+ == stored.$($field).+ {
                    probe.$($field).+ = tight.$($field).+;
                }
            };
        }
        excuse_unchanged!(reserve_percent);
        excuse_unchanged!(absolute_min_percent);
        excuse_unchanged!(optimizer.max_soc_percent);
        excuse_unchanged!(charge_limit_w);
        excuse_unchanged!(discharge_limit_w);
        excuse_unchanged!(fuse_guard.enabled);
        excuse_unchanged!(fuse_guard.limit_percent);
        excuse_unchanged!(fuse_guard.main_fuse_a);
        self.violation(&probe)
    }

    /// The setpoint (+ = charge) allowed instead of `wanted_w`, and why it
    /// differs. Stopping (0 W) is always allowed.
    pub fn gate(&self, wanted_w: i32, soc: Option<f64>) -> (i32, Option<String>) {
        if wanted_w == 0 {
            return (0, None);
        }
        let Some(soc) = soc else {
            return (0, Some("no current battery level".into()));
        };
        if wanted_w > 0 && soc >= self.max_soc_percent {
            return (
                0,
                Some(format!("battery at the {} % maximum", self.max_soc_percent)),
            );
        }
        if wanted_w < 0 && soc <= self.min_soc_percent {
            return (
                0,
                Some(format!("battery at the {} % minimum", self.min_soc_percent)),
            );
        }
        let capped = wanted_w.clamp(-self.max_power_w, self.max_power_w);
        let why = (capped != wanted_w).then(|| format!("power above {} W", self.max_power_w));
        (capped, why)
    }

    /// True when the battery is measurably moving past a limit, whatever set
    /// it in motion (a setpoint stays latched in the inverters).
    ///
    /// `latched_w` is the setpoint the inverters last confirmed. Below the
    /// minimum, a latched setpoint that is not discharging is not what drains
    /// the pack: the inverters' standby bleed (about -170 W here) is not
    /// register-controllable, and a charge setpoint is the only cure for it.
    /// Writing 0 over it would cancel the recharge before the inverters ramp
    /// up, every tick (seen live on 2026-12-12: SoC sank from 5.7 % to 2 %
    /// while the absolute-min defence and this check took turns 0 / +632 W).
    pub fn breached(&self, st: &State, now: u64, latched_w: Option<i32>) -> bool {
        const IDLE_W: f64 = 100.0;
        let discharge_latched = latched_w.is_none_or(|w| w < 0);
        match usable_soc(st, now) {
            Some(soc) => {
                (soc >= self.max_soc_percent && st.battery.power_w > IDLE_W)
                    || (soc <= self.min_soc_percent
                        && st.battery.power_w < -IDLE_W
                        && discharge_latched)
            }
            None => false,
        }
    }
}

/// The state of charge, when there is recent battery data to take it from.
pub fn usable_soc(st: &State, now: u64) -> Option<f64> {
    let present = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
    let fresh = now.saturating_sub(st.updated_at) <= SOC_MAX_AGE_SECS;
    (present && fresh).then_some(st.battery.soc_percent)
}

struct Loaded {
    limits: HardLimits,
    /// Set when the file exists but cannot be used.
    fault: Option<String>,
}

/// A change waiting for its second confirmation.
struct Pending {
    limits: HardLimits,
    code: String,
    expires: Instant,
    attempts_left: u32,
}

pub struct LimitStore {
    path: PathBuf,
    loaded: RwLock<Loaded>,
    pending: Mutex<Option<Pending>>,
}

fn read_file(path: &Path) -> Loaded {
    let fault = |message: String| Loaded {
        limits: HardLimits::default(),
        fault: Some(message),
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Loaded {
                limits: HardLimits::default(),
                fault: None,
            }
        }
        Err(e) => return fault(format!("cannot read {FILE_NAME}: {e}")),
    };
    match serde_json::from_str::<HardLimits>(&text) {
        Ok(limits) => match limits.validate() {
            Ok(()) => Loaded {
                limits,
                fault: None,
            },
            Err(e) => fault(format!("{FILE_NAME}: {e}")),
        },
        Err(e) => fault(format!("{FILE_NAME} is not valid: {e}")),
    }
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp-limits");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

impl LimitStore {
    pub fn load(dir: &Path) -> LimitStore {
        let path = dir.join(FILE_NAME);
        let loaded = RwLock::new(read_file(&path));
        LimitStore {
            path,
            loaded,
            pending: Mutex::new(None),
        }
    }

    /// Create the file with the defaults on first start. An existing file is
    /// never touched.
    pub fn ensure_file(&self) -> Result<(), String> {
        if self.path.exists() {
            return Ok(());
        }
        self.write(&self.current())
    }

    pub fn current(&self) -> HardLimits {
        self.loaded.read().unwrap().limits
    }

    pub fn fault(&self) -> Option<String> {
        self.loaded.read().unwrap().fault.clone()
    }

    /// [`HardLimits::gate`], blocking everything while the file is unusable.
    pub fn gate(&self, wanted_w: i32, soc: Option<f64>) -> (i32, Option<String>) {
        match self.fault() {
            Some(fault) if wanted_w != 0 => (0, Some(fault)),
            _ => self.current().gate(wanted_w, soc),
        }
    }

    /// First confirmation: remember the new limits and hand out the code that
    /// the second confirmation has to repeat.
    pub fn propose(&self, limits: HardLimits) -> Result<String, String> {
        limits.validate()?;
        let bytes = crate::util::random_bytes(4);
        let number = bytes.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b));
        let code = format!("{:06}", number % 1_000_000);
        *self.pending.lock().unwrap() = Some(Pending {
            limits,
            code: code.clone(),
            expires: Instant::now() + CONFIRM_WINDOW,
            attempts_left: CONFIRM_ATTEMPTS,
        });
        Ok(code)
    }

    /// Second confirmation: apply the proposed limits.
    pub fn confirm(&self, code: &str) -> Result<HardLimits, String> {
        let mut pending = self.pending.lock().unwrap();
        let Some(change) = pending.as_mut() else {
            return Err("no change is waiting for confirmation".into());
        };
        if Instant::now() > change.expires {
            *pending = None;
            return Err("the confirmation code has expired; start again".into());
        }
        if code != change.code {
            change.attempts_left -= 1;
            if change.attempts_left == 0 {
                *pending = None;
                return Err("wrong code; the change was discarded".into());
            }
            return Err("wrong code".into());
        }
        let limits = change.limits;
        *pending = None;
        self.write(&limits)?;
        *self.loaded.write().unwrap() = Loaded {
            limits,
            fault: None,
        };
        Ok(limits)
    }

    /// Atomic write, keeping the replaced file under a timestamped name.
    fn write(&self, limits: &HardLimits) -> Result<(), String> {
        if let Ok(old) = std::fs::read_to_string(&self.path) {
            let backup = self
                .path
                .with_file_name(format!("{FILE_NAME}.{}.bak", crate::telemetry::now_unix()));
            write_private(&backup, &old).map_err(|e| format!("cannot back up {FILE_NAME}: {e}"))?;
        }
        let text = serde_json::to_string_pretty(limits).map_err(|e| e.to_string())?;
        write_private(&self.path, &text).map_err(|e| format!("cannot write {FILE_NAME}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-limits-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn min_breach_does_not_cancel_a_recharge() {
        let l = HardLimits {
            min_soc_percent: 5.5,
            ..HardLimits::default()
        };
        let now = 1_000;
        let mut st = State {
            updated_at: now,
            ..State::default()
        };
        st.battery.modules = 3;
        st.battery.soc_percent = 3.0;
        // Standby bleed while the inverters ramp a charge up.
        st.battery.power_w = -170.0;
        assert!(
            !l.breached(&st, now, Some(632)),
            "a charge setpoint is the cure"
        );
        assert!(!l.breached(&st, now, Some(0)), "0 W cannot stop the bleed");
        assert!(
            l.breached(&st, now, Some(-2000)),
            "a latched discharge is stopped"
        );
        assert!(
            l.breached(&st, now, None),
            "unknown setpoint: stop to be safe"
        );
        st.battery.soc_percent = 6.0;
        assert!(!l.breached(&st, now, Some(-2000)));
        // The top side is unchanged.
        st.battery.soc_percent = 100.0;
        st.battery.power_w = 500.0;
        assert!(l.breached(&st, now, Some(0)));
    }

    #[test]
    fn gate_enforces_levels_power_and_missing_data() {
        let l = HardLimits::default();
        assert_eq!(l.gate(3000, Some(50.0)), (3000, None));
        assert_eq!(l.gate(3000, Some(95.0)).0, 0);
        assert_eq!(l.gate(-3000, Some(95.0)).0, -3000);
        assert_eq!(l.gate(-3000, Some(10.0)).0, 0);
        assert_eq!(l.gate(3000, Some(10.0)).0, 3000);
        assert_eq!(l.gate(20_000, Some(50.0)).0, 10_000);
        assert_eq!(l.gate(-20_000, Some(50.0)).0, -10_000);
        assert_eq!(l.gate(3000, None).0, 0);
        assert_eq!(l.gate(0, None), (0, None));
    }

    #[test]
    fn a_policy_is_tightened_and_a_loose_one_reported() {
        let l = HardLimits::default();
        let mut p = PolicyConfig {
            reserve_percent: 0.0,
            charge_limit_w: 0,
            ..PolicyConfig::default()
        };
        p.optimizer.max_soc_percent = 100.0;
        p.optimizer.full_charge_interval_days = 14;
        p.fuse_guard.enabled = false;
        p.fuse_guard.limit_percent = 100;
        p.fuse_guard.main_fuse_a = 63;
        assert!(l.violation(&p).is_some());
        l.apply_to_policy(&mut p);
        assert_eq!(l.violation(&p), None);
        assert_eq!(
            (p.reserve_percent, p.optimizer.max_soc_percent),
            (10.0, 95.0)
        );
        assert_eq!(p.optimizer.full_charge_interval_days, 0);
        assert_eq!(p.charge_limit_w, 10_000);
        assert!(p.fuse_guard.enabled);
        assert_eq!(
            (p.fuse_guard.limit_percent, p.fuse_guard.main_fuse_a),
            (90, 20)
        );
    }

    #[test]
    fn only_changed_settings_are_refused() {
        let l = HardLimits {
            max_soc_percent: 90.0,
            ..HardLimits::default()
        };
        let mut stored = PolicyConfig::default();
        stored.optimizer.max_soc_percent = 95.0;
        let mut wanted = stored.clone();
        wanted.reserve_percent = 30.0;
        assert_eq!(l.new_violation(&stored, &wanted), None);
        wanted.optimizer.max_soc_percent = 100.0;
        assert!(l.new_violation(&stored, &wanted).is_some());
    }

    #[test]
    fn a_missing_file_is_created_once_and_never_overwritten() {
        let dir = temp_dir("create");
        let store = LimitStore::load(&dir);
        assert_eq!(store.fault(), None);
        store.ensure_file().unwrap();
        let strict = HardLimits {
            min_soc_percent: 20.0,
            ..HardLimits::default()
        };
        std::fs::write(dir.join(FILE_NAME), serde_json::to_string(&strict).unwrap()).unwrap();
        let store = LimitStore::load(&dir);
        store.ensure_file().unwrap();
        assert_eq!(store.current(), strict);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_blocks_the_battery_and_is_left_alone() {
        let dir = temp_dir("broken");
        for text in ["{ not json", r#"{"min_soc_percent": 10}"#] {
            std::fs::write(dir.join(FILE_NAME), text).unwrap();
            let store = LimitStore::load(&dir);
            assert!(store.fault().is_some(), "{text}");
            assert_eq!(store.gate(3000, Some(50.0)).0, 0);
            assert_eq!(store.gate(-3000, Some(50.0)).0, 0);
            store.ensure_file().unwrap();
            assert_eq!(std::fs::read_to_string(dir.join(FILE_NAME)).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_change_needs_the_matching_code_and_keeps_the_old_file() {
        let dir = temp_dir("change");
        let store = LimitStore::load(&dir);
        store.ensure_file().unwrap();
        let wanted = HardLimits {
            max_soc_percent: 90.0,
            ..HardLimits::default()
        };
        assert!(store.confirm("000000").is_err(), "nothing proposed");

        let code = store.propose(wanted).unwrap();
        let wrong = if code == "111111" { "222222" } else { "111111" };
        for _ in 0..CONFIRM_ATTEMPTS {
            assert!(store.confirm(wrong).is_err());
        }
        assert!(
            store.confirm(&code).is_err(),
            "discarded after repeated wrong codes"
        );
        assert_eq!(store.current(), HardLimits::default());

        let code = store.propose(wanted).unwrap();
        assert_eq!(store.confirm(&code).unwrap(), wanted);
        assert!(store.confirm(&code).is_err(), "single use");
        assert_eq!(LimitStore::load(&dir).current(), wanted);
        let backups = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".bak")
            })
            .count();
        assert_eq!(backups, 1);
        assert!(store
            .propose(HardLimits {
                min_soc_percent: 0.0,
                ..wanted
            })
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
