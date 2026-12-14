// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Manual "emergency charge": charge now for a chosen time, then carry on as
// before. It overrides mode, plan and schedule without changing any of them, so
// there is nothing to restore afterwards. The main fuse guard and the hard
// limits still apply on top.
//
// The end time has its own file: it survives a restart, and saving settings
// cannot revive or cancel it.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::config::PolicyConfig;
use crate::telemetry::State;

const FILE_NAME: &str = "boost.json";
/// The durations offered, in minutes.
pub const DURATIONS_MIN: [u64; 7] = [15, 30, 60, 120, 180, 240, 300];
const LONGEST_SECS: u64 = 300 * 60;

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    until: u64,
}

pub struct BoostStore {
    path: PathBuf,
    until: RwLock<u64>,
}

impl BoostStore {
    /// An unreadable file means no charge is running.
    pub fn load(dir: &Path) -> BoostStore {
        let path = dir.join(FILE_NAME);
        let stored: Stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        BoostStore {
            path,
            until: RwLock::new(stored.until),
        }
    }

    /// When the running charge ends. An end further off than the longest
    /// choice means the clock moved, and is not honoured.
    pub fn active_until(&self, now: u64) -> Option<u64> {
        let until = *self.until.read().unwrap();
        (until > now && until - now <= LONGEST_SECS).then_some(until)
    }

    pub fn start(&self, minutes: u64, now: u64) -> Result<u64, String> {
        if !DURATIONS_MIN.contains(&minutes) {
            return Err(format!("duration must be one of {DURATIONS_MIN:?} minutes"));
        }
        let until = now + minutes * 60;
        self.save(until)?;
        *self.until.write().unwrap() = until;
        Ok(until)
    }

    /// Stops in memory even if the file cannot be written.
    pub fn stop(&self) -> Result<(), String> {
        *self.until.write().unwrap() = 0;
        self.save(0)
    }

    fn save(&self, until: u64) -> Result<(), String> {
        let partial = self.path.with_extension("json.tmp");
        serde_json::to_string(&Stored { until })
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&partial, text))
            .and_then(|_| std::fs::rename(&partial, &self.path))
            .map_err(|e| format!("cannot save {FILE_NAME}: {e}"))
    }
}

/// The setpoint while a charge runs: the charge limit, or 0 once the battery is
/// at its maximum level (held there until the time is up).
pub fn setpoint(policy: &PolicyConfig, st: &State, was: &str) -> (i32, String) {
    let max = policy.optimizer.max_soc_percent;
    if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
        return (0, format!("manual charge: no battery data (was: {was})"));
    }
    if st.battery.soc_percent >= max {
        return (
            0,
            format!("manual charge: battery at the {max:.0}% maximum (was: {was})"),
        );
    }
    let watts = policy.charge_limit();
    (
        watts,
        format!("manual charge: charging +{watts}W (was: {was})"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-boost-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn battery_at(soc: f64) -> State {
        let mut st = State::default();
        st.battery.modules = 3;
        st.battery.capacity_wh = 15000.0;
        st.battery.soc_percent = soc;
        st
    }

    #[test]
    fn runs_for_the_chosen_time_and_survives_a_restart() {
        let dir = temp_dir("run");
        let store = BoostStore::load(&dir);
        assert_eq!(store.active_until(1000), None);
        assert_eq!(store.start(15, 1000), Ok(1900));
        assert_eq!(BoostStore::load(&dir).active_until(1899), Some(1900));
        assert_eq!(store.active_until(1900), None);
        store.stop().unwrap();
        assert_eq!(BoostStore::load(&dir).active_until(1000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_other_durations_and_a_clock_that_jumped() {
        let dir = temp_dir("refuse");
        let store = BoostStore::load(&dir);
        assert!(store.start(0, 1000).is_err());
        assert!(store.start(600, 1000).is_err());
        store.start(300, 100_000).unwrap();
        assert_eq!(store.active_until(50_000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn charges_at_the_limit_until_the_maximum_level() {
        let mut policy = PolicyConfig {
            charge_limit_w: 10000,
            ..Default::default()
        };
        policy.optimizer.max_soc_percent = 95.0;
        assert_eq!(setpoint(&policy, &battery_at(40.0), "idle").0, 10000);
        assert_eq!(setpoint(&policy, &battery_at(95.0), "idle").0, 0);
        assert_eq!(setpoint(&policy, &State::default(), "idle").0, 0);
        policy.charge_limit_w = 0;
        // 0 = no limit: the most the hardware takes.
        assert_eq!(
            setpoint(&policy, &battery_at(40.0), "idle").0,
            crate::config::MAX_BATTERY_POWER_W
        );
    }
}
