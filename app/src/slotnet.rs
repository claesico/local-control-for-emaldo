// Grid energy per settlement slot (quarter-hour).
//
// Where import and export inside one settlement period are netted against
// each other (Finland: per quarter-hour), the bill only sees the net of each
// slot. The 5-minute history averages hide what happens inside a slot, so
// this keeps its own small table: import, export and coverage per
// quarter-hour for the last 48 h, integrated from every meter sample.
//
// The table answers two questions:
//   * how much the netting already cancels (min(import, export) per slot);
//   * how far from zero the slots end that the policy steered toward zero
//     (`aim_secs`) — the energy a within-slot correction could still save
//     (policy.rs, `slot_balance`).
//
// The meter thread owns the integration; the web API and the policy read
// through the shared table / telemetry.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const SLOT_SECS: i64 = 900;
/// 48 h of quarter-hours, plus the running slot.
pub const KEEP_SLOTS: usize = 193;
/// A gap longer than this between two meter samples is not integrated (the
/// slot's `secs` shows the hole instead of a guessed bridge).
const MAX_GAP_SECS: u64 = 60;
/// How often the table goes to disk between slot changes.
const STORE_SECS: u64 = 300;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Slot {
    /// UNIX seconds, slot start (multiple of `SLOT_SECS`).
    pub start: i64,
    /// Energy while the phase-summed grid power was positive, Wh.
    pub import_wh: f64,
    /// Energy while the phase-summed grid power was negative, Wh.
    pub export_wh: f64,
    /// Seconds of the slot covered by meter samples.
    pub secs: f64,
    /// Seconds of those during which the policy steered the grid toward
    /// zero (covering the house or storing the PV surplus).
    #[serde(default)]
    pub aim_secs: f64,
    /// Spot price at the time, EUR/kWh (0 when unknown).
    #[serde(default)]
    pub spot: f64,
}

impl Slot {
    /// What the slot settles as: + bought, - sold.
    pub fn net_wh(&self) -> f64 {
        self.import_wh - self.export_wh
    }
}

pub fn slot_start(t: i64) -> i64 {
    t - t.rem_euclid(SLOT_SECS)
}

/// Integral of the positive part of a power that runs linearly from `p0` to
/// `p1` over `dt_s` seconds, in Wh.
fn positive_wh(p0: f64, p1: f64, dt_s: f64) -> f64 {
    let ws = if p0 >= 0.0 && p1 >= 0.0 {
        (p0 + p1) / 2.0 * dt_s
    } else if p0 <= 0.0 && p1 <= 0.0 {
        0.0
    } else {
        // One zero crossing: the positive side is a triangle.
        let p = p0.max(p1);
        p * (p / (p0.abs() + p1.abs())) * dt_s / 2.0
    };
    ws / 3600.0
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Table {
    pub slots: VecDeque<Slot>,
    /// Previous sample (time, net W); not persisted, so a restart starts a
    /// fresh segment instead of bridging the downtime.
    #[serde(skip)]
    last: Option<(u64, f64)>,
}

impl Table {
    fn slot_mut(&mut self, start: i64) -> &mut Slot {
        if self.slots.back().map(|s| s.start) != Some(start) {
            self.slots.push_back(Slot {
                start,
                ..Default::default()
            });
            while self.slots.len() > KEEP_SLOTS {
                self.slots.pop_front();
            }
        }
        self.slots.back_mut().expect("just pushed")
    }

    fn add_segment(&mut self, t0: u64, p0: f64, t1: u64, p1: f64, aim: bool, spot: f64) {
        let dt = (t1 - t0) as f64;
        let s = self.slot_mut(slot_start(t0 as i64));
        s.import_wh += positive_wh(p0, p1, dt);
        s.export_wh += positive_wh(-p0, -p1, dt);
        s.secs += dt;
        if aim {
            s.aim_secs += dt;
        }
        if spot != 0.0 {
            s.spot = spot;
        }
    }

    /// Add one meter sample (`net_w`: + import). `aim` says whether the
    /// policy is steering the grid toward zero right now. Returns true when
    /// the sample opened a new slot.
    pub fn integrate(&mut self, at: u64, net_w: f64, aim: bool, spot: f64) -> bool {
        let before = self.slots.back().map(|s| s.start);
        if let Some((t0, p0)) = self.last {
            if at > t0 && at - t0 <= MAX_GAP_SECS {
                let edge = (slot_start(t0 as i64) + SLOT_SECS) as u64;
                if at > edge {
                    // The segment crosses a slot boundary: split it there.
                    let pe = p0 + (net_w - p0) * (edge - t0) as f64 / (at - t0) as f64;
                    self.add_segment(t0, p0, edge, pe, aim, spot);
                    self.add_segment(edge, pe, at, net_w, aim, spot);
                } else {
                    self.add_segment(t0, p0, at, net_w, aim, spot);
                }
            }
        }
        // Also after a gap or a clock step back: the sample is the new baseline.
        self.last = Some((at, net_w));
        self.slots.back().map(|s| s.start) != before
    }

    /// The running slot, when the table has samples for it.
    pub fn running(&self, now: u64) -> Option<&Slot> {
        self.slots
            .back()
            .filter(|s| s.start == slot_start(now as i64))
    }

    fn path(dir: &Path) -> std::path::PathBuf {
        dir.join("grid-slots.json")
    }

    pub fn load(dir: &Path) -> Table {
        std::fs::read_to_string(Self::path(dir))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn store(&self, dir: &Path) {
        if let Ok(t) = serde_json::to_string(self) {
            let tmp = Self::path(dir).with_extension("json.tmp");
            if std::fs::write(&tmp, t).is_ok() {
                let _ = std::fs::rename(&tmp, Self::path(dir));
            }
        }
    }
}

struct Shared {
    table: Table,
    stored_at: u64,
}

fn shared() -> &'static Mutex<Shared> {
    static S: OnceLock<Mutex<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(Shared {
            table: Table::default(),
            stored_at: 0,
        })
    })
}

/// Load the stored table (meter thread, once at start).
pub fn init(dir: &Path) {
    let mut s = shared().lock().unwrap_or_else(|e| e.into_inner());
    s.table = Table::load(dir);
}

/// Add a meter sample to the shared table and keep the file fresh. Returns
/// the running slot for telemetry.
pub fn note(dir: &Path, at: u64, net_w: f64, aim: bool, spot: f64) -> Option<Slot> {
    let mut s = shared().lock().unwrap_or_else(|e| e.into_inner());
    let rolled = s.table.integrate(at, net_w, aim, spot);
    if rolled || at.saturating_sub(s.stored_at) >= STORE_SECS {
        s.table.store(dir);
        s.stored_at = at;
    }
    s.table.running(at).cloned()
}

/// The table, oldest slot first.
pub fn snapshot() -> Vec<Slot> {
    let s = shared().lock().unwrap_or_else(|e| e.into_inner());
    s.table.slots.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000;

    #[test]
    fn positive_part_of_a_linear_segment() {
        // 3600 W for 1 s = 1 Wh.
        assert!((positive_wh(3600.0, 3600.0, 1.0) - 1.0).abs() < 1e-9);
        assert_eq!(positive_wh(-100.0, -300.0, 10.0), 0.0);
        // +300 -> -100 over 4 s: positive for 3 s, mean 150 W -> 450 Ws.
        assert!((positive_wh(300.0, -100.0, 4.0) - 450.0 / 3600.0).abs() < 1e-9);
        assert!((positive_wh(-100.0, 300.0, 4.0) - 450.0 / 3600.0).abs() < 1e-9);
    }

    #[test]
    fn import_and_export_inside_one_slot_are_kept_apart() {
        let mut t = Table::default();
        // 5 min at +1200 W, then 5 min at -600 W.
        let mut at = T0;
        t.integrate(at, 1200.0, true, 0.05);
        while at < T0 + 300 {
            at += 5;
            t.integrate(at, 1200.0, true, 0.05);
        }
        t.integrate(at, -600.0, true, 0.05);
        while at < T0 + 600 {
            at += 5;
            t.integrate(at, -600.0, false, 0.05);
        }
        let s = t.running(at).unwrap();
        assert!((s.import_wh - 100.0).abs() < 0.01, "import {}", s.import_wh);
        assert!((s.export_wh - 50.0).abs() < 0.01, "export {}", s.export_wh);
        assert!((s.net_wh() - 50.0).abs() < 0.02);
        assert_eq!(s.secs, 600.0);
        assert_eq!(s.aim_secs, 300.0);
        assert_eq!(s.spot, 0.05);
    }

    #[test]
    fn a_segment_across_the_boundary_is_split() {
        let mut t = Table::default();
        assert!(!t.integrate(T0 + 896, 3600.0, false, 0.0));
        // 8 s at 3600 W: 4 s (4 Wh) in each slot.
        assert!(t.integrate(T0 + 904, 3600.0, false, 0.0));
        assert_eq!(t.slots.len(), 2);
        assert!((t.slots[0].import_wh - 4.0).abs() < 1e-9);
        assert!((t.slots[1].import_wh - 4.0).abs() < 1e-9);
        assert_eq!(t.slots[1].start, T0 as i64 + 900);
        assert!(t.running(T0 + 904).is_some());
        assert!(t.running(T0 + 1800).is_none());
    }

    #[test]
    fn gaps_are_not_bridged_and_the_table_stays_48_h() {
        let mut t = Table::default();
        t.integrate(T0, 1000.0, false, 0.0);
        t.integrate(T0 + 5, 1000.0, false, 0.0);
        // Ten minutes of silence: nothing is added for it.
        t.integrate(T0 + 605, 1000.0, false, 0.0);
        t.integrate(T0 + 610, 1000.0, false, 0.0);
        let s = t.running(T0 + 610).unwrap();
        assert_eq!(s.secs, 10.0);
        // A clock step backwards adds nothing either.
        t.integrate(T0 + 600, 1000.0, false, 0.0);
        assert_eq!(t.running(T0 + 610).unwrap().secs, 10.0);
        for i in 0..300u64 {
            let at = T0 + 900 * (i + 1);
            t.integrate(at, 10.0, false, 0.0);
            t.integrate(at + 5, 10.0, false, 0.0);
        }
        assert_eq!(t.slots.len(), KEEP_SLOTS);
    }

    #[test]
    fn stored_table_loads_without_bridging_the_downtime() {
        let dir = std::env::temp_dir().join(format!("lce-slotnet-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut t = Table::default();
        t.integrate(T0, 500.0, true, 0.1);
        t.integrate(T0 + 5, 500.0, true, 0.1);
        t.store(&dir);
        let mut back = Table::load(&dir);
        assert_eq!(back.slots, t.slots);
        // First sample after the restart only sets the baseline.
        back.integrate(T0 + 20, 500.0, true, 0.1);
        assert_eq!(back.running(T0 + 20).unwrap().secs, 5.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
