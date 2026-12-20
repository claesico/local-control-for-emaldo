// SPDX-License-Identifier: GPL-3.0-only
//
// "Charge now" for the car: lets the car charge for a configured number of
// hours (default 4) whatever the night window and the prices say. It does not
// override the main fuse guard, the meter check or the battery-discharge rule;
// see `ev_control`.
//
// The end time is kept in its own file, so it survives a restart and saving
// the settings cannot revive or cancel it (same pattern as `boost.rs`).
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

/// Default length of one "Charge now", hours.
pub const DEFAULT_CHARGE_NOW_HOURS: u32 = 4;
/// Longest duration the settings accept, hours.
pub const MAX_CHARGE_NOW_HOURS: u32 = 24;
const FILE_NAME: &str = "ev_charge_now.json";

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    until: u64,
}

pub struct ChargeNow {
    path: PathBuf,
    until: RwLock<u64>,
}

impl ChargeNow {
    /// An unreadable file means no override is running.
    pub fn load(dir: &Path) -> ChargeNow {
        let path = dir.join(FILE_NAME);
        let stored: Stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        ChargeNow {
            path,
            until: RwLock::new(stored.until),
        }
    }

    /// When the override ends, if it is running. An end further off than
    /// `duration_secs` means the clock moved (or the configured duration was
    /// shortened past the remaining time), and is not honoured.
    pub fn active_until(&self, now: u64, duration_secs: u64) -> Option<u64> {
        let until = *self.until.read().unwrap_or_else(|p| p.into_inner());
        (until > now && until - now <= duration_secs).then_some(until)
    }

    /// Start the override from `now` for `duration_secs`; returns its end time.
    pub fn start(&self, now: u64, duration_secs: u64) -> Result<u64, String> {
        let until = now + duration_secs;
        self.save(until)?;
        *self.until.write().unwrap_or_else(|p| p.into_inner()) = until;
        Ok(until)
    }

    /// Ends the override in memory even if the file cannot be written.
    pub fn stop(&self) -> Result<(), String> {
        *self.until.write().unwrap_or_else(|p| p.into_inner()) = 0;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lce-charge-now-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const FOUR_H: u64 = 4 * 3600;

    #[test]
    fn runs_for_the_configured_hours_and_survives_a_restart() {
        let dir = temp_dir("restart");
        let store = ChargeNow::load(&dir);
        let until = store.start(1_000, FOUR_H).unwrap();
        assert_eq!(until, 1_000 + FOUR_H);
        assert_eq!(
            ChargeNow::load(&dir).active_until(1_500, FOUR_H),
            Some(until)
        );
        assert_eq!(
            ChargeNow::load(&dir).active_until(until, FOUR_H),
            None,
            "ends at the time set"
        );

        // A custom duration (1 h or 12 h) sets its own end time.
        let one_h = store.start(10_000, 3600).unwrap();
        assert_eq!(one_h, 13_600);
        assert_eq!(store.active_until(12_000, 3600), Some(one_h));
        assert_eq!(store.active_until(13_600, 3600), None);
        let twelve_h = store.start(20_000, 12 * 3600).unwrap();
        assert_eq!(twelve_h, 20_000 + 12 * 3600);
        assert_eq!(store.active_until(30_000, 12 * 3600), Some(twelve_h));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_ends_it_and_is_kept() {
        let dir = temp_dir("stop");
        let store = ChargeNow::load(&dir);
        store.start(1_000, FOUR_H).unwrap();
        store.stop().unwrap();
        assert_eq!(store.active_until(1_100, FOUR_H), None);
        assert_eq!(ChargeNow::load(&dir).active_until(1_100, FOUR_H), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_end_beyond_the_duration_is_not_honoured() {
        let dir = temp_dir("clock");
        let store = ChargeNow::load(&dir);
        store.start(1_000, FOUR_H).unwrap();
        // The clock jumped back: the stored end is more than four hours away.
        assert_eq!(store.active_until(0, FOUR_H), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
