// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
// Reserve recharge: a hysteresis around the reserve level.
//
// Holding the battery exactly at its reserve costs a steady trickle (the standby
// drain plus fixed inverter losses, about 130 W at this site, so charging below
// roughly 150 W puts almost nothing into the pack). Instead the battery may sink
// a little below the reserve and is then brought back in one go at a higher power:
//
//   below reserve - start      look for the cheapest quarter-hours within the window
//                              and charge in those
//   below reserve - band       charge at once (the fallback)
//   window over, or no prices  charge at once
//
// A cycle runs until the reserve is reached. The charge setpoint still passes the
// fuse guard and the hard limits, and the inverters are woken for it.

use crate::config::ReserveRechargeConfig;

const SLOT_SECS: u64 = 900;
/// Share of the charge power that reaches the pack at this power, used to
/// count the quarter-hours needed (measured about 74 % at 500 W; kept lower so
/// the plan is not short).
const NET_EFFICIENCY: f64 = 0.7;
/// Below this the inverters' fixed losses eat everything (measured).
const MIN_POWER_W: i32 = 150;

#[derive(Debug, Default)]
pub struct ReserveRecharge {
    /// When this cycle started (SoC first below reserve - start).
    since: Option<u64>,
    /// How many of the cheapest quarter-hours the cycle charges in, picked
    /// once at cycle start. The pack SoC reading jumps in coarse steps (the
    /// bank average of per-pack integer percentages), and a flap across a
    /// step boundary would otherwise change `wanted` mid-quarter and flip
    /// the charge decision every tick (observed live as a +500 W/0 W
    /// limit cycle at the 14.0 % boundary).
    wanted: Option<usize>,
    /// The cycle has gone to "charge at once": it stays there until the
    /// reserve is reached. The SoC reading sits on coarse steps and floats a
    /// hair either side of them, so a fresh band test every tick flipped
    /// between charging and sleeping (seen live 2026-12-12 at 5.0 % against a
    /// 7 % reserve and a 2 % band: inverters off/on every few seconds).
    at_once: bool,
}

#[derive(Debug, PartialEq)]
pub struct Decision {
    pub power_w: i32,
    pub reason: String,
}

/// What a tick knows about the battery and the prices.
pub struct Inputs<'a> {
    pub reserve_percent: f64,
    pub charge_limit_w: i32,
    pub soc_percent: f64,
    pub capacity_wh: f64,
    /// (start unix, price), any order; the ranking is all that matters.
    pub prices: &'a [(u64, f64)],
    pub now: u64,
}

impl ReserveRecharge {
    /// Some(charge power) while the battery should be charging for this reason,
    /// None when the normal plan decides.
    pub fn step(&mut self, cfg: &ReserveRechargeConfig, inp: &Inputs) -> Option<Decision> {
        if !cfg.enabled || inp.capacity_wh <= 0.0 || inp.reserve_percent <= 0.0 {
            self.since = None;
            self.wanted = None;
            self.at_once = false;
            return None;
        }
        let depth = inp.reserve_percent - inp.soc_percent;
        if depth <= 0.0 {
            self.since = None;
            self.wanted = None;
            self.at_once = false;
            return None;
        }
        if depth < cfg.start_percent && self.since.is_none() {
            return None;
        }
        let limit = if inp.charge_limit_w > 0 {
            inp.charge_limit_w
        } else {
            i32::MAX
        };
        let power_w = cfg
            .power_w
            .clamp(MIN_POWER_W, crate::config::MAX_BATTERY_POWER_W)
            .min(limit);
        if self.since.is_none() {
            // Cycle start: pin how many of the cheapest quarter-hours to
            // charge in. Recomputing this from the (quantized, flapping)
            // SoC every tick can flip whether the current quarter counts as
            // cheap and oscillate the setpoint (live-observed limit cycle).
            let per_slot_wh = f64::from(power_w) * (SLOT_SECS as f64 / 3600.0) * NET_EFFICIENCY;
            let need_wh = depth / 100.0 * inp.capacity_wh;
            self.wanted = Some((need_wh / per_slot_wh).ceil().max(1.0) as usize);
        }
        let since = *self.since.get_or_insert(inp.now);
        let now_charge = |why: &str| {
            Some(Decision {
                power_w,
                reason: format!(
                    "reserve recharge: {:.1} % is {depth:.1} below the reserve, {why}",
                    inp.soc_percent
                ),
            })
        };

        if self.at_once {
            return now_charge("charging at once until the reserve");
        }
        if depth >= cfg.band_percent - 1e-6 {
            self.at_once = true;
            return now_charge("charging at once");
        }
        let deadline = since + u64::from(cfg.window_minutes) * 60;
        if inp.now >= deadline {
            self.at_once = true;
            return now_charge("no cheaper quarter-hour in time, charging at once");
        }
        let mut window: Vec<(u64, f64)> = inp
            .prices
            .iter()
            .copied()
            .filter(|&(start, _)| start + SLOT_SECS > inp.now && start < deadline)
            .collect();
        if window.is_empty() {
            self.at_once = true;
            return now_charge("no prices, charging at once");
        }
        let wanted = self.wanted.unwrap_or(1);
        window.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        window.truncate(wanted);
        let in_cheap_slot = window
            .iter()
            .any(|&(start, _)| start <= inp.now && inp.now < start + SLOT_SECS);
        if in_cheap_slot {
            now_charge("charging in one of the cheapest quarter-hours")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_once_latches_until_the_reserve() {
        let mut r = ReserveRecharge::default();
        let c = cfg(); // band 2 %, reserve 15 % in inputs()
        let p = prices([0.9, 0.1, 0.1, 0.1, 0.1, 0.5, 0.5, 0.5]);
        // A hair below the band edge counts as at the edge.
        assert!(r.step(&c, &inputs(13.0 + 1e-9, &p, NOW)).is_some());
        // Back above the edge (reading noise): keeps charging, not waiting
        // for the cheap quarter-hour.
        let d = r.step(&c, &inputs(13.3, &p, NOW + 5)).expect("latched");
        assert!(d.reason.contains("until the reserve"), "{}", d.reason);
        // Reserve reached: the cycle ends and the latch clears.
        assert!(r.step(&c, &inputs(15.0, &p, NOW + 10)).is_none());
        assert!(
            r.step(&c, &inputs(13.5, &p, NOW + 15)).is_none(),
            "new cycle waits for the cheap slot"
        );
    }

    const NOW: u64 = 36_000; // aligned to a quarter-hour

    fn cfg() -> ReserveRechargeConfig {
        ReserveRechargeConfig::default()
    }

    /// Eight quarter-hours from NOW with the given prices.
    fn prices(p: [f64; 8]) -> Vec<(u64, f64)> {
        p.iter()
            .enumerate()
            .map(|(k, v)| (NOW + k as u64 * SLOT_SECS, *v))
            .collect()
    }

    fn inputs(soc: f64, prices: &[(u64, f64)], now: u64) -> Inputs<'_> {
        Inputs {
            reserve_percent: 15.0,
            charge_limit_w: 0,
            soc_percent: soc,
            capacity_wh: 15_000.0,
            prices,
            now,
        }
    }

    #[test]
    fn at_or_above_the_reserve_and_just_below_it_nothing_happens() {
        let mut r = ReserveRecharge::default();
        let p = prices([0.3; 8]);
        assert_eq!(r.step(&cfg(), &inputs(15.5, &p, NOW)), None);
        assert_eq!(
            r.step(&cfg(), &inputs(14.5, &p, NOW)),
            None,
            "0.5 below: let it sink"
        );
    }

    #[test]
    fn one_below_waits_for_the_cheapest_quarter_hour_and_charges_in_it() {
        let mut r = ReserveRecharge::default();
        // 1.2 % of 15 kWh = 180 Wh; 500 W x 0.25 h x 0.7 = 87 Wh a slot: 3 slots.
        let p = prices([0.40, 0.39, 0.30, 0.31, 0.32, 0.38, 0.41, 0.42]);
        assert_eq!(
            r.step(&cfg(), &inputs(13.8, &p, NOW)),
            None,
            "dear now, wait"
        );
        let at = NOW + 2 * SLOT_SECS;
        let d = r
            .step(&cfg(), &inputs(13.8, &p, at))
            .expect("cheapest slot");
        assert_eq!(d.power_w, 500);
        let dearer = NOW + SLOT_SECS;
        assert_eq!(
            r.step(&cfg(), &inputs(13.8, &p, dearer)),
            None,
            "0.39 is not among the cheapest three"
        );
    }

    #[test]
    fn two_below_charges_at_once_whatever_the_price() {
        let mut r = ReserveRecharge::default();
        let p = prices([0.50; 8]);
        let d = r
            .step(&cfg(), &inputs(12.9, &p, NOW))
            .expect("band reached");
        assert_eq!(d.power_w, 500);
        assert!(d.reason.contains("at once"), "{}", d.reason);
    }

    #[test]
    fn missing_prices_or_a_passed_deadline_charge_at_once() {
        let mut r = ReserveRecharge::default();
        let d = r.step(&cfg(), &inputs(13.9, &[], NOW)).expect("no prices");
        assert!(d.reason.contains("no prices"));
        let mut r = ReserveRecharge::default();
        let p = prices([0.50, 0.50, 0.30, 0.30, 0.50, 0.50, 0.50, 0.50]);
        // The cheap quarter-hours are ahead: wait. Two hours after the cycle
        // began, with the battery still low, the fallback takes over.
        assert_eq!(r.step(&cfg(), &inputs(13.9, &p, NOW)), None);
        let d = r
            .step(&cfg(), &inputs(13.9, &p, NOW + 7200))
            .expect("deadline");
        assert!(d.reason.contains("in time"), "{}", d.reason);
    }

    #[test]
    fn a_cycle_runs_to_the_reserve_and_then_resets() {
        let mut r = ReserveRecharge::default();
        let p = prices([0.30; 8]);
        assert!(r.step(&cfg(), &inputs(13.9, &p, NOW)).is_some());
        // Back to 14.6 % (less than a point below): the cycle goes on.
        assert!(r.step(&cfg(), &inputs(14.6, &p, NOW + 60)).is_some());
        assert_eq!(r.step(&cfg(), &inputs(15.0, &p, NOW + 120)), None);
        // 0.5 below again: a new cycle needs a full point first.
        assert_eq!(r.step(&cfg(), &inputs(14.5, &p, NOW + 180)), None);
    }

    #[test]
    fn soc_flapping_across_a_quantization_step_does_not_flip_the_decision() {
        // Live-observed limit cycle: the pack SoC reading alternated between
        // 13.6667 % and 14.0000 % (bank average of integer per-pack
        // percentages) while a cycle was active. The depth change altered
        // how many cheap slots the cycle wanted (3 vs 2), and with the
        // current quarter in the cheapest-3 but not the cheapest-2 the
        // decision flipped every tick. Pinning `wanted` at cycle start
        // keeps it stable for the whole quarter.
        let mut r = ReserveRecharge::default();
        // q0 (now) is the 3rd cheapest of the window: in the cheapest-3
        // (wanted at cycle start, depth 1.33) but not the cheapest-2 (what
        // depth 1.0 would want).
        let p = prices([0.30, 0.28, 0.29, 0.40, 0.41, 0.42, 0.43, 0.44]);
        for (i, soc) in [13.6667_f64, 14.0000].iter().cycle().take(10).enumerate() {
            let d = r.step(&cfg(), &inputs(*soc, &p, NOW + i as u64 * 60));
            assert!(
                d.is_some(),
                "soc {soc} at +{}s: decision must stay stable",
                i * 60
            );
            assert_eq!(d.unwrap().power_w, 500);
        }
    }

    #[test]
    fn power_follows_the_setting_within_the_limits() {
        let p = prices([0.30; 8]);
        let low = ReserveRechargeConfig {
            power_w: 10,
            ..cfg()
        };
        let d = ReserveRecharge::default()
            .step(&low, &inputs(12.0, &p, NOW))
            .unwrap();
        assert_eq!(d.power_w, MIN_POWER_W);
        let mut capped = inputs(12.0, &p, NOW);
        capped.charge_limit_w = 400;
        let d = ReserveRecharge::default().step(&cfg(), &capped).unwrap();
        assert_eq!(d.power_w, 400);
    }

    #[test]
    fn disabled_does_nothing() {
        let off = ReserveRechargeConfig {
            enabled: false,
            ..cfg()
        };
        let p = prices([0.30; 8]);
        assert_eq!(
            ReserveRecharge::default().step(&off, &inputs(5.0, &p, NOW)),
            None
        );
    }
}
