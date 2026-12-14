// Per-phase split of the battery setpoint.
//
// The three inverters are one per phase, and each takes its own setpoint.
// Writing the same third to all of them (the default, as the vendor does)
// makes the bank's total right but ignores where the house load sits: with
// 2 kW on L1 and little on L2/L3, the battery then exports on two phases
// what the house imports on the third. A meter that sums the phases sees
// zero; one that counts each phase by itself sees export and import at once.
//
// With `policy.phase_balance` on, the policy still decides the total (all
// limits, derating and the fuse guard work on it as before) and this module
// decides how the total is shared: it shifts power between the inverters
// until the grid meter reads the same on all three phases, which is zero on
// each while the battery covers the house.
//
// It is a slow closed loop on the meter's per-phase power, so it needs no
// per-inverter measurement and no model of the inverter's efficiency:
//
//   offset[i] -= gain * (meter[phase of i] - mean(meter))
//
// The offsets always sum to zero, and no inverter is ever asked to run
// against the direction of the total (one charging while another
// discharges would only circulate energy through the battery).

use crate::config::PhaseBalanceConfig;
use crate::telemetry::MeterState;

/// Per-phase setpoint limit of the inverters, W.
const PHASE_MAX_W: f64 = crate::regs::hs_control::POWER_LIMIT_ABS_MAX as f64;
/// A meter sample older than this is not steered on, s.
const METER_FRESH_SECS: u64 = 15;
/// Time the inverters get to act on a changed split before the meter is
/// read for the next correction, s.
const SETTLE_SECS: u64 = 3;
/// Imbalance below this is left alone, W.
const DEADBAND_W: f64 = 30.0;

#[derive(Debug, Default)]
pub struct PhaseBalancer {
    /// Offset from the equal split per inverter port, W (sums to zero).
    offsets: [f64; 3],
    /// Meter sample the offsets were last corrected on.
    corrected_at: u64,
    /// Last time a split went to the inverters.
    wrote_at: u64,
}

/// Share `total` over three phases as `total/3 + offsets`, every share
/// inside `[lo, hi]`, the sum kept at `total` (when the box allows it).
fn project(total: f64, offsets: [f64; 3], lo: f64, hi: f64) -> [f64; 3] {
    let per = total / 3.0;
    let mut sp = [per + offsets[0], per + offsets[1], per + offsets[2]];
    let mut fixed = [false; 3];
    for _ in 0..3 {
        for i in 0..3 {
            if sp[i] <= lo {
                sp[i] = lo;
                fixed[i] = true;
            } else if sp[i] >= hi {
                sp[i] = hi;
                fixed[i] = true;
            }
        }
        let free = fixed.iter().filter(|f| !**f).count();
        let rest = total - sp.iter().sum::<f64>();
        if free == 0 || rest.abs() < 0.5 {
            break;
        }
        for i in 0..3 {
            if !fixed[i] {
                sp[i] += rest / free as f64;
            }
        }
    }
    sp
}

/// Re-key the configured inverter→phase assignment from
/// `hardware.inverter_ports` order onto the bus's current attach order.
/// `phases[p]` is the meter phase the p-th configured port feeds; a bus
/// port keeps the phase of its own device path's position in that list.
/// A port the list does not name (renamed, removed, extra) keeps its
/// attach index — the behaviour before the re-probe could reorder ports.
/// Without the re-key, a port re-attached by the 30 s re-probe (it lands
/// at the end of the bus list) would take another phase's share and the
/// balancer would drive the phases apart until a restart.
pub fn resolve_phase_map(hw_ports: &[String], bus_paths: &[String], phases: &[u8; 3]) -> [u8; 3] {
    let mut out = *phases;
    for (i, path) in bus_paths.iter().enumerate().take(3) {
        if let Some(p) = hw_ports.iter().position(|h| h == path) {
            if p < 3 {
                out[i] = phases[p];
            }
        }
    }
    out
}

impl PhaseBalancer {
    /// The split for a whole-bank setpoint of `total_w`: the offset from
    /// `total_w / 3` for each inverter port, in whole watts summing to zero.
    /// None when the equal split should be used (off, no fresh meter, or
    /// nothing to share).
    pub fn step(
        &mut self,
        cfg: &PhaseBalanceConfig,
        meter: &MeterState,
        total_w: i32,
        now: u64,
    ) -> Option<[i32; 3]> {
        let map = cfg.inverter_phases;
        let valid_map = {
            let mut seen = [false; 3];
            map.iter()
                .all(|p| (*p as usize) < 3 && !std::mem::replace(&mut seen[*p as usize], true))
        };
        if !cfg.enabled
            || !valid_map
            || !meter.available
            || now.saturating_sub(meter.updated_at) > METER_FRESH_SECS
        {
            return None;
        }
        if total_w == 0 {
            // Nothing flows, so nothing can be shared; the offsets are kept
            // for when it does (the load usually sits where it was).
            return None;
        }
        // One correction per meter sample, and only on a sample taken after
        // the inverters had time to act on the previous write.
        if meter.updated_at != self.corrected_at && meter.updated_at >= self.wrote_at + SETTLE_SECS
        {
            let m = [
                meter.power_w[map[0] as usize] as f64,
                meter.power_w[map[1] as usize] as f64,
                meter.power_w[map[2] as usize] as f64,
            ];
            let mean = (m[0] + m[1] + m[2]) / 3.0;
            if m.iter().any(|v| (v - mean).abs() >= DEADBAND_W) {
                let gain = cfg.gain.clamp(0.05, 1.0);
                for (i, v) in m.iter().enumerate() {
                    // Importing more than the others: this phase needs
                    // more discharge (or less charge).
                    self.offsets[i] -= gain * (v - mean);
                }
            }
            self.corrected_at = meter.updated_at;
        }
        let total = total_w as f64;
        let (lo, hi) = if total < 0.0 {
            (-PHASE_MAX_W, 0.0)
        } else {
            (0.0, PHASE_MAX_W)
        };
        let sp = project(total, self.offsets, lo, hi);
        let per = total / 3.0;
        // What could not be applied is forgotten, so a saturated phase does
        // not wind the offsets up.
        self.offsets = [sp[0] - per, sp[1] - per, sp[2] - per];
        let per_i = total_w / 3;
        let mut out = [
            sp[0].round() as i32 - per_i,
            sp[1].round() as i32 - per_i,
            sp[2].round() as i32 - per_i,
        ];
        // Whole watts: put the rounding remainder on the largest share.
        let rest: i32 = out.iter().sum();
        if rest != 0 {
            let k = (0..3).max_by_key(|i| out[*i].abs()).unwrap_or(0);
            out[k] -= rest;
        }
        Some(out)
    }

    /// A split reached the inverters at `now`.
    pub fn wrote(&mut self, now: u64) {
        self.wrote_at = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> PhaseBalanceConfig {
        PhaseBalanceConfig {
            enabled: true,
            ..Default::default()
        }
    }

    fn paths(ps: &[&str]) -> Vec<String> {
        ps.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_reattached_port_keeps_its_configured_phase() {
        // B was silent at boot; the 30 s re-probe attaches it last, so the
        // bus order is A, C, B while the config names A, B, C.
        let hw = paths(&["/dev/ttyA", "/dev/ttyB", "/dev/ttyC"]);
        let bus = paths(&["/dev/ttyA", "/dev/ttyC", "/dev/ttyB"]);
        assert_eq!(resolve_phase_map(&hw, &bus, &[0, 1, 2]), [0, 2, 1]);
    }

    #[test]
    fn an_unlisted_port_keeps_its_attach_index() {
        let hw = paths(&["/dev/ttyA", "/dev/ttyB"]);
        let bus = paths(&["/dev/ttyA", "/dev/ttyB", "/dev/ttyD"]);
        assert_eq!(resolve_phase_map(&hw, &bus, &[0, 1, 2]), [0, 1, 2]);
    }

    #[test]
    fn an_in_order_bus_needs_no_rekeying() {
        let hw = paths(&["/dev/ttyA", "/dev/ttyB", "/dev/ttyC"]);
        let bus = hw.clone();
        assert_eq!(resolve_phase_map(&hw, &bus, &[2, 0, 1]), [2, 0, 1]);
    }

    fn meter(at: u64, p: [i32; 3]) -> MeterState {
        MeterState {
            available: true,
            updated_at: at,
            power_w: p,
            ..Default::default()
        }
    }

    /// A house with the given per-phase load and three inverters that deliver
    /// exactly their setpoint: run the loop and return the final meter and
    /// per-port setpoints.
    fn settle(
        c: &PhaseBalanceConfig,
        house: [i32; 3],
        total: i32,
        rounds: usize,
    ) -> ([i32; 3], [i32; 3]) {
        let mut b = PhaseBalancer::default();
        let per = total / 3;
        let mut sp = [per; 3];
        let mut grid = [0; 3];
        let observe = |sp: &[i32; 3], grid: &mut [i32; 3]| {
            for (port, share) in sp.iter().enumerate() {
                let ph = c.inverter_phases[port] as usize;
                grid[ph] = house[ph] + share;
            }
        };
        for n in 0..rounds {
            let now = 1000 + 5 * n as u64;
            observe(&sp, &mut grid);
            let off = b.step(c, &meter(now, grid), total, now).expect("split");
            assert_eq!(off.iter().sum::<i32>(), 0);
            sp = [per + off[0], per + off[1], per + off[2]];
            b.wrote(now);
        }
        observe(&sp, &mut grid);
        (grid, sp)
    }

    #[test]
    fn covers_each_phase_with_its_own_load() {
        // The morning this was written for: 1990 / 390 / 170 W of house
        // load, the battery covering all of it.
        let (grid, sp) = settle(&cfg(), [1990, 390, 170], -2550, 20);
        for g in grid {
            assert!(g.abs() <= 30, "grid {grid:?} sp {sp:?}");
        }
        assert!(sp.iter().all(|w| *w <= 0));
        assert_eq!(sp.iter().sum::<i32>(), -2550);
    }

    #[test]
    fn follows_the_inverter_to_phase_order() {
        let mut c = cfg();
        c.inverter_phases = [2, 0, 1];
        let (grid, sp) = settle(&c, [1990, 390, 170], -2550, 20);
        for g in grid {
            assert!(g.abs() <= 30, "grid {grid:?} sp {sp:?}");
        }
        // Port 1 feeds phase 0, the loaded one.
        assert!(sp[1] < -1900, "sp {sp:?}");
    }

    #[test]
    fn never_runs_an_inverter_against_the_total() {
        // Phase 2 exports by itself (PV there); the others import. The
        // battery covers less than the two loaded phases need.
        let (grid, sp) = settle(&cfg(), [1500, 900, -600], -1200, 30);
        assert!(sp.iter().all(|w| *w <= 0), "sp {sp:?}");
        assert_eq!(sp.iter().sum::<i32>(), -1200);
        assert_eq!(sp[2], 0);
        // The two loaded phases end level with each other.
        assert!((grid[0] - grid[1]).abs() <= 30, "grid {grid:?}");
    }

    #[test]
    fn respects_the_per_phase_limit() {
        let (_, sp) = settle(&cfg(), [6000, 300, 300], -6600, 30);
        assert_eq!(sp[0], -3600);
        assert_eq!(sp.iter().sum::<i32>(), -6600);
        assert!(sp.iter().all(|w| *w >= -3600 && *w <= 0), "sp {sp:?}");
    }

    #[test]
    fn charging_fills_the_lightly_loaded_phases_first() {
        let (grid, sp) = settle(&cfg(), [1000, 200, 200], 3000, 30);
        assert!(sp.iter().all(|w| *w >= 0), "sp {sp:?}");
        assert_eq!(sp.iter().sum::<i32>(), 3000);
        assert!(sp[0] < sp[1], "sp {sp:?}");
        let spread = grid.iter().max().unwrap() - grid.iter().min().unwrap();
        assert!(spread <= 60, "grid {grid:?}");
    }

    #[test]
    fn equal_split_without_a_fresh_meter_or_when_off() {
        let mut b = PhaseBalancer::default();
        let m = meter(1000, [1000, 0, 0]);
        assert!(b
            .step(&PhaseBalanceConfig::default(), &m, -900, 1000)
            .is_none());
        assert!(b
            .step(&cfg(), &m, -900, 1000 + METER_FRESH_SECS + 1)
            .is_none());
        assert!(b.step(&cfg(), &m, 0, 1000).is_none());
        let mut gone = m.clone();
        gone.available = false;
        assert!(b.step(&cfg(), &gone, -900, 1000).is_none());
        let mut bad = cfg();
        bad.inverter_phases = [0, 0, 1];
        assert!(b.step(&bad, &m, -900, 1000).is_none());
    }

    #[test]
    fn one_correction_per_sample_and_only_after_the_write_settled() {
        let mut b = PhaseBalancer::default();
        let c = cfg();
        let first = b.step(&c, &meter(1000, [900, 0, 0]), -900, 1000).unwrap();
        // Same sample again: no further shift.
        assert_eq!(
            b.step(&c, &meter(1000, [900, 0, 0]), -900, 1001).unwrap(),
            first
        );
        // A sample taken right after the write is not acted on either.
        b.wrote(1004);
        assert_eq!(
            b.step(&c, &meter(1005, [900, 0, 0]), -900, 1005).unwrap(),
            first
        );
        assert_ne!(
            b.step(&c, &meter(1008, [900, 0, 0]), -900, 1008).unwrap(),
            first
        );
    }
}
