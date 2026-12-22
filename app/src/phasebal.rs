// Per-phase split of the battery setpoint (fork method, as in the v0.11 fork).
//
// The three inverters are one per phase, and each takes its own setpoint.
// Writing the same third to all of them (the default, as the vendor does)
// makes the bank's total right but ignores where the house load sits: with
// 2 kW on L1 and little on L2/L3, the battery then exports on two phases
// what the house imports on the third.
//
// With `policy.phase_balance` on, the policy still decides the total (all
// limits, derating and the fuse guard work on it as before) and this module
// decides how the total is shared:
//
//   discharge  every inverter covers its own phase: the share follows the
//              phase's house load (grid import + what the inverter delivers
//              now). A phase that exports gets nothing.
//   charge     equal thirds, but never more on a phase than the fuse guard
//              leaves room for (`set_caps`): the rest goes to the other
//              phases, so a heavy L3 does not limit the whole charge.
//
// It needs no per-inverter measurement: it reads the grid meter's per-phase
// power and remembers what it sent. No inverter is ever asked to run against
// the direction of the total. Re-evaluated once per meter sample, and only
// after the inverters had time to act on the last split.

use crate::config::PhaseBalanceConfig;
use crate::telemetry::MeterState;

/// Per-phase setpoint limit of the inverters, W.
const PHASE_MAX_W: f64 = crate::regs::hs_control::POWER_LIMIT_ABS_MAX as f64;
/// A meter sample older than this is not steered on, s.
const METER_FRESH_SECS: u64 = 15;
/// Time the inverters get to act on a changed split before the meter is
/// read for the next correction, s.
const SETTLE_SECS: u64 = 2;
/// A discharge split is left alone while the phases read this close to each
/// other, W.
const DEADBAND_W: f64 = 30.0;

#[derive(Debug)]
pub struct PhaseBalancer {
    /// Share of the total per meter phase (sums to 1).
    shares: [f64; 3],
    /// The total the shares were last applied to, W.
    last_total: f64,
    /// Meter sample the shares were last corrected on.
    corrected_at: u64,
    /// Last time a split went to the inverters.
    wrote_at: u64,
    /// What each meter phase can take in charge right now, W.
    caps: Option<[i32; 3]>,
}

impl Default for PhaseBalancer {
    fn default() -> Self {
        Self {
            shares: [1.0 / 3.0; 3],
            last_total: 0.0,
            corrected_at: 0,
            wrote_at: 0,
            caps: None,
        }
    }
}

/// Share `total` over three phases in proportion to `weights`, no phase above
/// its cap; what a capped phase cannot take goes to the others.
fn distribute(total: f64, weights: [f64; 3], caps: [f64; 3]) -> [f64; 3] {
    let mut out = [0.0; 3];
    let mut fixed = [false; 3];
    for _ in 0..3 {
        let rest = total - (0..3).filter(|&p| fixed[p]).map(|p| out[p]).sum::<f64>();
        let wsum: f64 = (0..3).filter(|&p| !fixed[p]).map(|p| weights[p]).sum();
        if rest <= 0.0 || wsum <= 0.0 {
            break;
        }
        let capped: Vec<usize> = (0..3)
            .filter(|&p| !fixed[p] && rest * weights[p] / wsum >= caps[p])
            .collect();
        if capped.is_empty() {
            for p in (0..3).filter(|&p| !fixed[p]) {
                out[p] = rest * weights[p] / wsum;
            }
            break;
        }
        for p in capped {
            out[p] = caps[p];
            fixed[p] = true;
        }
    }
    out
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
    /// What each meter phase can take in charge right now (the fuse guard's
    /// per-phase room, own draw included); None = no limit but the inverters'.
    pub fn set_caps(&mut self, caps: Option<[i32; 3]>) {
        self.caps = caps;
    }

    /// The setpoint each meter phase was last given, W (+ = charge).
    pub fn phase_w(&self) -> [i32; 3] {
        std::array::from_fn(|p| (self.shares[p] * self.last_total).round() as i32)
    }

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
            // Nothing flows, so nothing can be shared; the shares are kept
            // for when it does (the load usually sits where it was).
            self.last_total = 0.0;
            return None;
        }
        let total = f64::from(total_w);
        let gain = cfg.gain.clamp(0.05, 1.0);
        let mut per_phase = [0.0; 3];
        if total > 0.0 {
            // Charge: equal thirds within each phase's room.
            let caps = match self.caps {
                Some(c) => c.map(|w| f64::from(w.max(0)).min(PHASE_MAX_W)),
                None => [PHASE_MAX_W; 3],
            };
            per_phase = distribute(total, [1.0; 3], caps);
            let sum: f64 = per_phase.iter().sum();
            if sum > 0.0 {
                self.shares = per_phase.map(|v| v / sum);
            }
        } else if meter.updated_at != self.corrected_at
            && meter.updated_at >= self.wrote_at + SETTLE_SECS
        {
            // Discharge: each inverter covers its phase. The phase's load is
            // what it imports plus what the inverter already delivers there.
            let g = meter.power_w.map(f64::from);
            let mean = (g[0] + g[1] + g[2]) / 3.0;
            if g.iter().any(|v| (v - mean).abs() >= DEADBAND_W) {
                let sent = if self.last_total < 0.0 {
                    self.shares.map(|s| -s * self.last_total)
                } else {
                    [0.0; 3]
                };
                let demand: [f64; 3] = std::array::from_fn(|p| (g[p] + sent[p]).max(0.0));
                let sum: f64 = demand.iter().sum();
                if sum > 1.0 {
                    for (p, d) in demand.iter().enumerate() {
                        self.shares[p] += gain * (d / sum - self.shares[p]);
                    }
                }
            }
            self.corrected_at = meter.updated_at;
        }
        self.last_total = total;
        if total < 0.0 {
            per_phase = distribute(-total, self.shares.map(|s| s.max(0.0)), [PHASE_MAX_W; 3]);
        }
        let sign = total.signum();
        let per_i = total_w / 3;
        let mut out: [i32; 3] =
            std::array::from_fn(|i| (sign * per_phase[map[i] as usize]).round() as i32 - per_i);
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
        // The equal split is what is delivered when the loop starts.
        b.last_total = f64::from(total);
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
        // battery covers less than the two loaded phases need: they share
        // it in proportion to their load, the exporting phase gets nothing.
        let (grid, sp) = settle(&cfg(), [1500, 900, -600], -1200, 30);
        assert!(sp.iter().all(|w| *w <= 0), "sp {sp:?}");
        assert_eq!(sp.iter().sum::<i32>(), -1200);
        assert_eq!(sp[2], 0);
        assert!(
            (sp[0] + 750).abs() <= 5 && (sp[1] + 450).abs() <= 5,
            "sp {sp:?}"
        );
        assert!(grid[0] > grid[1], "grid {grid:?}");
    }

    #[test]
    fn respects_the_per_phase_limit() {
        let (_, sp) = settle(&cfg(), [6000, 300, 300], -6600, 30);
        assert_eq!(sp[0], -3600);
        assert_eq!(sp.iter().sum::<i32>(), -6600);
        assert!(sp.iter().all(|w| *w >= -3600 && *w <= 0), "sp {sp:?}");
    }

    #[test]
    fn charging_is_equal_thirds_within_each_phases_room() {
        let m = meter(1000, [1000, 200, 200]);
        let mut b = PhaseBalancer::default();
        let off = b.step(&cfg(), &m, 6000, 1000).unwrap();
        assert_eq!(off, [0, 0, 0]);
        // L3 has room for only 800 W: the other two take the rest.
        b.set_caps(Some([3600, 3600, 800]));
        let off = b.step(&cfg(), &m, 6000, 1001).unwrap();
        let sp: Vec<i32> = off.iter().map(|o| 2000 + o).collect();
        assert_eq!(sp, [2600, 2600, 800]);
        assert_eq!(b.phase_w(), [2600, 2600, 800]);
    }

    #[test]
    fn discharge_follows_a_load_that_moves_between_phases() {
        let c = cfg();
        // The load moves from L1 to L3; the shares follow within a few rounds.
        let (_, sp) = settle(&c, [1500, 200, 200], -1900, 12);
        assert!(sp[0] < -1400, "sp {sp:?}");
        let (_, sp) = settle(&c, [200, 200, 1500], -1900, 12);
        assert!(sp[2] < -1400, "sp {sp:?}");
    }

    #[test]
    fn equal_split_without_a_fresh_meter_or_when_off() {
        let mut b = PhaseBalancer::default();
        let m = meter(1000, [1000, 0, 0]);
        let off = PhaseBalanceConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(b.step(&off, &m, -900, 1000).is_none());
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
            b.step(&c, &meter(1008, [0, 450, 0]), -900, 1008).unwrap(),
            first
        );
    }
}
