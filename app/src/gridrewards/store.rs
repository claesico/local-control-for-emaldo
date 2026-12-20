// SPDX-License-Identifier: GPL-3.0-only
//
// Persistent balancing task list (`gridrewards_tasks.json`, atomic 0600
// writes) plus the in-memory directive slot read by the shared policy engine.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::gridrewards::prequal::PrequalRun;
use crate::gridrewards::types::{Directive, Task};

const FILE_NAME: &str = "gridrewards_tasks.json";
const PREQUAL_FILE_NAME: &str = "gridrewards_prequal.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    tasks: Vec<Task>,
}

#[derive(Clone)]
pub struct TaskStore {
    path: PathBuf,
    inner: Arc<RwLock<Stored>>,
    /// Latest setpoint request for `policy::Engine`. Kept in RAM only: after
    /// a restart the controller re-evaluates from live telemetry before
    /// asking for any power.
    directive: Arc<RwLock<Option<Directive>>>,
    /// Prequalification rehearsal state (`gridrewards_prequal.json`).
    prequal_path: PathBuf,
    prequal: Arc<RwLock<Option<PrequalRun>>>,
    /// Requested policy/poll cadence while fast FCR is active, ms.
    fast_tick_ms: Arc<RwLock<Option<u64>>>,
}

impl TaskStore {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        let stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let prequal_path = dir.join(PREQUAL_FILE_NAME);
        let prequal = std::fs::read_to_string(&prequal_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        Self {
            path,
            inner: Arc::new(RwLock::new(stored)),
            directive: Arc::new(RwLock::new(None)),
            prequal_path,
            prequal: Arc::new(RwLock::new(prequal)),
            fast_tick_ms: Arc::new(RwLock::new(None)),
        }
    }

    pub fn list(&self) -> Vec<Task> {
        self.inner.read().unwrap().tasks.clone()
    }

    /// Replace the in-memory list after an `evaluate` step without touching
    /// disk (the controller persists dirty metering on a 30 s cadence and on
    /// task transitions).
    pub fn replace_all(&self, tasks: Vec<Task>) {
        self.inner.write().unwrap().tasks = tasks;
    }

    pub fn upsert(&self, task: Task) -> Result<(), String> {
        let mut g = self.inner.write().unwrap();
        if let Some(existing) = g.tasks.iter_mut().find(|t| t.id == task.id) {
            // Never silently un-abort or overwrite a task that already ran.
            if existing.aborted {
                return Err(format!("task {:?} was aborted", task.id));
            }
            *existing = task;
        } else {
            g.tasks.push(task);
        }
        g.tasks.sort_by_key(|t| t.effective_activation());
        self.save_locked(&g)
    }

    /// Abort a task (stops future activation; an active task ramps/stops on
    /// the next controller tick).
    pub fn cancel(&self, id: &str, now: i64) -> Result<bool, String> {
        let mut g = self.inner.write().unwrap();
        let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) else {
            return Ok(false);
        };
        t.aborted = true;
        if t.metering.activated_secs == 0.0 {
            t.end_unix = t.end_unix.min(now);
        }
        self.save_locked(&g)?;
        Ok(true)
    }

    /// Drop finished/aborted tasks older than `keep_secs`; returns count removed.
    pub fn prune_finished(&self, now: i64, keep_secs: i64) -> Result<usize, String> {
        let mut g = self.inner.write().unwrap();
        let before = g.tasks.len();
        g.tasks
            .retain(|t| !(t.is_finished(now) && now - t.end_unix > keep_secs));
        let removed = before - g.tasks.len();
        if removed > 0 {
            self.save_locked(&g)?;
        }
        Ok(removed)
    }

    /// Mutate the task list in place and persist atomically.
    pub fn update<F: FnOnce(&mut Vec<Task>)>(&self, f: F) -> Result<(), String> {
        let mut g = self.inner.write().unwrap();
        f(&mut g.tasks);
        self.save_locked(&g)
    }

    pub fn set_directive(&self, d: Option<Directive>) {
        *self.directive.write().unwrap() = d;
    }

    pub fn set_fast_tick_ms(&self, ms: Option<u64>) {
        *self.fast_tick_ms.write().unwrap() = ms;
    }

    pub fn fast_tick_ms(&self) -> Option<u64> {
        *self.fast_tick_ms.read().unwrap()
    }

    pub fn prequal(&self) -> Option<PrequalRun> {
        self.prequal.read().unwrap().clone()
    }

    pub fn set_prequal(&self, run: Option<PrequalRun>, persist: bool) -> Result<(), String> {
        *self.prequal.write().unwrap() = run.clone();
        if !persist {
            return Ok(());
        }
        let Some(run) = run else {
            let _ = std::fs::remove_file(&self.prequal_path);
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(&run).map_err(|e| e.to_string())?;
        if let Some(parent) = self.prequal_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = self.prequal_path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.prequal_path).map_err(|e| e.to_string())
    }

    /// Fresh directive for the policy engine. A stale directive (controller
    /// thread wedged or stopped) is ignored so the normal policy takes over.
    pub fn directive(&self, now: u64, max_age_secs: u64) -> Option<Directive> {
        let g = self.directive.read().unwrap();
        g.as_ref()
            .filter(|d| {
                d.updated_unix <= now.saturating_add(2)
                    && now.saturating_sub(d.updated_unix) <= max_age_secs
            })
            .cloned()
    }

    fn save_locked(&self, stored: &Stored) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(stored).map_err(|e| e.to_string())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| format!("rename {}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gridrewards::types::FcrKind;

    fn task(id: &str, start: i64) -> Task {
        Task {
            id: id.into(),
            kind: FcrKind::MfrrUp,
            max_power_w: 2000,
            down_power_w: None,
            start_unix: start,
            end_unix: start + 900,
            activation_unix: start,
            ramp_up_secs: 0,
            ramp_down_secs: 0,
            preparation: Default::default(),
            stop: false,
            dry_run: false,
            aborted: false,
            created_unix: 1,
            metering: Default::default(),
            settled: false,
            latch: Default::default(),
        }
    }

    #[test]
    fn tasks_survive_reload_and_stale_directive_is_dropped() {
        let dir = std::env::temp_dir().join(format!("lce-gr-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = TaskStore::load(&dir);
        s.upsert(task("b", 2000)).unwrap();
        s.upsert(task("a", 1000)).unwrap();
        s.set_directive(Some(Directive {
            watts: -1500,
            reason: "test".into(),
            inhibit_sleep: true,
            preempt_ev: true,
            updated_unix: 100,
            fast: false,
        }));
        assert_eq!(s.directive(110, 15).map(|d| d.watts), Some(-1500));
        assert!(s.directive(200, 15).is_none(), "stale directive ignored");

        let s2 = TaskStore::load(&dir);
        let ids: Vec<String> = s2.list().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["a", "b"], "sorted by start time and persisted");
        assert!(s2.directive(105, 15).is_none(), "directive is RAM-only");
        assert!(s2.cancel("a", 500).unwrap());
        assert!(s2.cancel("missing", 500).is_ok_and(|x| !x));
        let s3 = TaskStore::load(&dir);
        assert!(s3.list()[0].aborted);
        assert_eq!(s3.prune_finished(5000, 3600).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
