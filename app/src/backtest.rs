// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Offline backtest simulator: replays recorded quarter-hour history through
// the battery's actual flow and compares three strategies on the same data —
//
//   * no battery           (grid serves the whole house load),
//   * greedy planner       (`optimizer::plan`),
//   * DP planner           (`dp::plan`).
//
// The simulator does not re-run the policies online; it takes each recorded
// sample's *actual* load, PV and price, walks the slots in order, and at each
// slot asks the chosen planner what the battery should do given the state so
// far. The plan's current-slot action is applied to the pack (clamped to
// limits / reserve), then the same state feeds the next slot. Cost is the
// grid energy actually bought/sold at the import/export prices.
//
// This is a comparison tool, not a control path: it is deterministic and only
// reads the history file. It answers "would DP have beaten greedy on my own
// data?" before switching `planner = "dp"` on a live unit.

use crate::config::PolicyConfig;
use crate::history::Sample;
use crate::optimizer::{self, Intent};
use crate::tariff::{self, TariffConfig};

/// One strategy's result over a history window.
#[derive(Clone, Debug, Default)]
pub struct Result {
    pub name: String,
    /// Total grid cost in EUR (import cost minus export revenue).
    pub cost_eur: f64,
    /// Energy bought from the grid, kWh.
    pub import_kwh: f64,
    /// Energy sold to the grid, kWh.
    pub export_kwh: f64,
    /// Battery throughput, kWh (charge + discharge).
    pub throughput_kwh: f64,
    /// Number of quarter-hour slots simulated.
    pub slots: usize,
    /// Cost per simulated day (EUR/day), 0 when no slots.
    pub cost_per_day: f64,
}

/// Full comparison output.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub no_battery: Result,
    pub greedy: Result,
    pub dp: Result,
    /// Greedy saving vs. no battery (EUR over the window, positive = cheaper).
    pub greedy_saving_eur: f64,
    /// DP saving vs. no battery.
    pub dp_saving_eur: f64,
    /// DP saving vs. greedy (positive = DP cheaper).
    pub dp_vs_greedy_eur: f64,
}

fn group_by_slot(samples: &[Sample]) -> Vec<Sample> {
    // History is already one sample per 5-min slot; collapse to 15-min slots
    // by averaging the samples that fall in each quarter. The sleep flag is
    // carried as "majority of the quarter slept" so a replay can skip slots
    // the policy spent with the inverters off.
    use std::collections::BTreeMap;
    /// Per slot: (load sum, sample count, pv sum, price sum, veh sum, soc
    /// sum, sleep sample count).
    type SlotAcc = (f64, usize, f64, f64, f64, f64, u32);
    let mut acc: BTreeMap<i64, SlotAcc> = BTreeMap::new();
    for s in samples {
        let slot = s.t - s.t.rem_euclid(900);
        let e = acc.entry(slot).or_insert((0.0, 0, 0.0, 0.0, 0.0, 0.0, 0));
        e.0 += s.load;
        e.1 += 1;
        e.2 += s.pv;
        e.3 += s.price;
        e.4 += s.veh;
        e.5 += s.soc;
        e.6 += u32::from(s.sleep);
    }
    acc.into_iter()
        .map(|(t, (load, n, pv, price, veh, soc, sleep))| {
            let n = n.max(1) as f64;
            Sample {
                t,
                soc: soc / n,
                bat: 0.0,
                grid: 0.0,
                pv: pv / n,
                load: load / n,
                price: price / n,
                keepon: 0.0,
                veh: veh / n,
                sp: 0.0,
                sleep: sleep * 2 > n as u32,
            }
        })
        .collect()
}

/// Fixed inputs shared by every strategy in one backtest run.
struct Sim<'a> {
    policy: &'a PolicyConfig,
    tariff: &'a TariffConfig,
    capacity_wh: f64,
    soc_start: f64,
}

/// Simulate one strategy over the slots. `plan_fn` is the greedy planner,
/// `dp_fn` the DP planner; `strategy` picks which (and the no-battery idle).
fn simulate(
    sim: &Sim,
    name: &str,
    slots: &[Sample],
    plan_fn: impl Fn(&crate::optimizer::Inputs) -> crate::optimizer::Plan,
    dp_fn: &dyn Fn(&crate::dp::Inputs) -> Option<crate::optimizer::Plan>,
    strategy: Strategy,
) -> Result {
    let policy = sim.policy;
    let tariff = sim.tariff;
    let capacity_wh = sim.capacity_wh;
    let soc_start = sim.soc_start;
    let o = &policy.optimizer;
    let slot_h = 0.25;
    let soc_lo = (policy.reserve_percent + o.reserve_margin_percent).clamp(0.0, 100.0);
    let soc_hi = o.max_soc_percent.clamp(soc_lo, 100.0);
    // Per-leg efficiency: `round_trip_eff` is the whole cycle.
    let eta = o.round_trip_eff.clamp(0.5, 1.0).sqrt();
    let floor_wh = capacity_wh * soc_lo / 100.0;
    let cap_wh = capacity_wh * soc_hi / 100.0;
    let charge_w = if policy.charge_limit_w > 0 {
        policy.charge_limit_w as f64
    } else {
        3000.0
    };
    let discharge_w = if policy.discharge_limit_w > 0 {
        policy.discharge_limit_w as f64
    } else {
        3000.0
    };

    let mut wh = capacity_wh * soc_start / 100.0;
    let mut cost = 0.0;
    let mut import_kwh = 0.0;
    let mut export_kwh = 0.0;
    let mut throughput = 0.0;

    for (k, s) in slots.iter().enumerate() {
        let import = tariff.import_price(s.price);
        let export = tariff.export_price(s.price);
        // A short forward window so the planner sees the price shape it would
        // see online (up to 48 slots ahead).
        let end = (k + 48).min(slots.len());
        let window = &slots[k..end];
        let prices: Vec<(i64, f64)> = window
            .iter()
            .map(|w| (w.t, tariff.import_price(w.price)))
            .collect();
        let spots: Vec<(i64, f64)> = window.iter().map(|w| (w.t, w.price)).collect();
        let triples: Vec<(i64, f64, f64)> = tariff::resolve(&spots, tariff);
        let pv: Vec<(i64, f64)> = window.iter().map(|w| (w.t, w.pv)).collect();
        let load: Vec<(i64, f64)> = window.iter().map(|w| (w.t, w.load)).collect();

        let action_w: f64 = if strategy == Strategy::Dp {
            let dp_in = crate::dp::Inputs {
                prices: &triples,
                pv: &pv,
                load: &load,
                load_w: s.load,
                soc: wh * 100.0 / capacity_wh,
                capacity_wh,
                reserve_percent: soc_lo,
                reserve_margin_percent: o.reserve_margin_percent,
                max_soc_percent: soc_hi,
                charge_limit_w: charge_w,
                discharge_limit_w: discharge_w,
                round_trip_eff: eta,
                min_spread: o.min_spread_eur_kwh,
                wear_eur_per_kwh: o.wear_eur_per_kwh,
                self_consumption_w: o.self_consumption_w,
                forced_idle: &[],
                forced: &[],
                ev_slots: if o.ev_no_discharge && s.veh > 500.0 {
                    &[s.t]
                } else {
                    &[]
                },
                sell_from_battery: o.sell_from_battery,
                estimated_from: None,
                now: s.t,
                slot_secs: 900,
                sleep_min_slots: 0,
                idle_cost_w: 0.0,
            };
            match dp_fn(&dp_in) {
                Some(p) => p.now_power_w as f64,
                None => 0.0,
            }
        } else {
            let inp = optimizer::Inputs {
                prices: &prices,
                pv: &pv,
                load: &load,
                load_w: s.load,
                soc: wh * 100.0 / capacity_wh,
                capacity_wh,
                reserve_percent: soc_lo,
                reserve_margin_percent: o.reserve_margin_percent,
                max_soc_percent: soc_hi,
                charge_limit_w: charge_w,
                discharge_limit_w: discharge_w,
                round_trip_eff: eta,
                min_spread: o.min_spread_eur_kwh,
                self_consumption_w: o.self_consumption_w,
                forced_idle: &[],
                forced: &[],
                estimated_from: None,
                sleep_min_slots: 0,
                sell_from_battery: o.sell_from_battery,
                now: s.t,
                slot_secs: 900,
            };
            // Only the current-slot action moves the pack.
            let p = plan_fn(&inp);
            p.now_power_w as f64
        };

        // Apply the battery flow to the pack, clamped to limits and bands.
        let pack = Pack {
            eta,
            floor_wh,
            cap_wh,
            charge_w,
            discharge_w,
            slot_h,
        };
        let (wh2, w) = pack.step(wh, action_w);
        wh = wh2;
        throughput += w.abs() * slot_h / 1000.0;

        // Grid balance this slot: house load minus PV minus battery discharge
        // (or plus charge). Positive = import, negative = export.
        let net_w = s.load - s.pv - (-w);
        if net_w >= 0.0 {
            let kwh = net_w * slot_h / 1000.0;
            import_kwh += kwh;
            cost += kwh * import;
        } else {
            let kwh = -net_w * slot_h / 1000.0;
            export_kwh += kwh;
            cost -= kwh * export;
        }
    }

    let days = slots.len() as f64 * slot_h / 24.0;
    Result {
        name: name.into(),
        cost_eur: cost,
        import_kwh,
        export_kwh,
        throughput_kwh: throughput,
        slots: slots.len(),
        cost_per_day: if days > 0.0 { cost / days } else { 0.0 },
    }
}

/// Pack limits for one simulated slot.
struct Pack {
    /// Per-leg efficiency (sqrt of the round trip).
    eta: f64,
    floor_wh: f64,
    cap_wh: f64,
    charge_w: f64,
    discharge_w: f64,
    slot_h: f64,
}

impl Pack {
    /// Apply a battery setpoint (W at the AC side, + = charge) for one slot,
    /// clamped to the power limits and to the energy above the floor / below
    /// the cap. Returns the new pack energy and the power actually applied.
    fn step(&self, wh: f64, w: f64) -> (f64, f64) {
        if w > 0.0 {
            let w = w
                .min(self.charge_w)
                .min((self.cap_wh - wh).max(0.0) / self.slot_h / self.eta);
            (wh + w * self.slot_h * self.eta, w)
        } else if w < 0.0 {
            // What the pack can deliver after the discharge loss.
            let w = (-w)
                .min(self.discharge_w)
                .min((wh - self.floor_wh).max(0.0) * self.eta / self.slot_h);
            (wh - w * self.slot_h / self.eta, -w)
        } else {
            (wh, 0.0)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Strategy {
    NoBattery,
    Greedy,
    Dp,
}

/// Run the whole comparison on the recorded history.
pub fn run(samples: &[Sample], policy: &PolicyConfig) -> Report {
    let slots = group_by_slot(samples);
    let o = &policy.optimizer;
    let capacity_wh = if o.capacity_wh > 0.0 {
        o.capacity_wh
    } else {
        15000.0
    };
    // Start each simulation from the first recorded sample's SOC, so the three
    // strategies are compared from the same pack state (fallback 50 %).
    let soc_start = samples
        .iter()
        .find(|s| s.soc > 0.0)
        .map(|s| s.soc)
        .unwrap_or(50.0);
    let sim = Sim {
        policy,
        tariff: &o.tariff,
        capacity_wh,
        soc_start,
    };

    let no_battery = simulate(
        &sim,
        "no_battery",
        &slots,
        |_| crate::optimizer::Plan {
            now_intent: Intent::Idle,
            ..Default::default()
        },
        &crate::dp::plan,
        Strategy::NoBattery,
    );
    let greedy = simulate(
        &sim,
        "greedy",
        &slots,
        crate::optimizer::plan,
        &crate::dp::plan,
        Strategy::Greedy,
    );
    let dp = simulate(
        &sim,
        "dp",
        &slots,
        crate::optimizer::plan,
        &crate::dp::plan,
        Strategy::Dp,
    );

    Report {
        greedy_saving_eur: no_battery.cost_eur - greedy.cost_eur,
        dp_saving_eur: no_battery.cost_eur - dp.cost_eur,
        dp_vs_greedy_eur: greedy.cost_eur - dp.cost_eur,
        no_battery,
        greedy,
        dp,
    }
}

/// Convenience for the CLI/web: run on a history directory.
pub fn run_dir(dir: &std::path::Path, policy: &PolicyConfig) -> Report {
    let samples = crate::history::load(dir);
    run(&samples, policy)
}

/// Build a throwaway policy for a manual backtest with a tariff preset.
#[allow(dead_code)]
pub fn preset_policy(preset: &str) -> PolicyConfig {
    PolicyConfig {
        mode: "optimize".into(),
        optimizer: crate::config::OptimizerConfig {
            tariff: TariffConfig::preset_values(preset),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, load: f64, pv: f64, price: f64, soc: f64) -> Sample {
        Sample {
            t,
            soc,
            bat: 0.0,
            grid: 0.0,
            pv,
            load,
            price,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
            sleep: false,
        }
    }

    fn window(n: i64) -> Vec<Sample> {
        // 24 h of quarter-hour slots: cheap night, expensive evening, some PV
        // at midday. Prices alternate so arbitrage is worthwhile.
        let base = 1_700_000_000i64 - (1_700_000_000 % 900);
        (0..n)
            .map(|i| {
                let hod = (i / 4) % 24;
                let price = if hod < 6 {
                    0.08
                } else if (17..21).contains(&hod) {
                    0.45
                } else {
                    0.20
                };
                let pv = if (11..15).contains(&hod) { 2000.0 } else { 0.0 };
                sample(base + i * 900, 400.0, pv, price, 50.0)
            })
            .collect()
    }

    #[test]
    fn report_compares_all_three_and_no_battery_is_priced() {
        let samples = window(4 * 24);
        let mut policy = preset_policy("dk");
        policy.optimizer.sell_from_battery = true; // arbitrage benchmark
        let r = run(&samples, &policy);
        // No battery: imports whenever PV does not cover the load, and exports
        // PV surplus at midday.
        assert!(r.no_battery.import_kwh > 0.0);
        assert!(r.no_battery.export_kwh > 0.0);
        // Battery strategies charge/discharge at least once.
        assert!(r.greedy.throughput_kwh > 0.0, "greedy did nothing");
        assert!(r.dp.throughput_kwh > 0.0, "dp did nothing");
        // Savings are finite numbers.
        assert!(r.greedy_saving_eur.is_finite() && r.dp_saving_eur.is_finite());
    }

    #[test]
    fn pack_cycle_loses_the_round_trip_once() {
        let pack = Pack {
            eta: 0.9f64.sqrt(),
            floor_wh: 1000.0,
            cap_wh: 15000.0,
            charge_w: 4000.0,
            discharge_w: 4000.0,
            slot_h: 0.25,
        };
        // 1 kWh in, then take out everything above the start level.
        let (wh, w_in) = pack.step(5000.0, 4000.0);
        assert!((w_in - 4000.0).abs() < 1e-9);
        let mut e = wh;
        let mut out_wh = 0.0;
        while e > 5000.0 + 1e-6 {
            let want = ((e - 5000.0) * pack.eta / pack.slot_h).min(4000.0);
            let (e2, w) = pack.step(e, -want);
            out_wh += -w * pack.slot_h;
            e = e2;
        }
        assert!(
            (out_wh - 900.0).abs() < 1e-6,
            "got {out_wh} Wh back from 1000"
        );
    }

    #[test]
    fn pack_never_delivers_more_than_it_holds_above_the_floor() {
        let pack = Pack {
            eta: 0.9f64.sqrt(),
            floor_wh: 1000.0,
            cap_wh: 15000.0,
            charge_w: 4000.0,
            discharge_w: 4000.0,
            slot_h: 0.25,
        };
        // 100 Wh above the floor, asked for a full slot at 4 kW.
        let (wh, w) = pack.step(1100.0, -4000.0);
        assert!((wh - 1000.0).abs() < 1e-9);
        assert!(
            (-w * pack.slot_h - 100.0 * pack.eta).abs() < 1e-9,
            "delivered {} Wh",
            -w * pack.slot_h
        );
    }

    #[test]
    fn grouping_collapses_5min_to_15min() {
        let base = 1_700_000_000i64 - (1_700_000_000 % 900);
        let mut samples = Vec::new();
        for i in 0..3 {
            samples.push(sample(base + i * 300, 300.0, 0.0, 0.10, 50.0));
        }
        let slots = group_by_slot(&samples);
        assert_eq!(slots.len(), 1);
        assert!((slots[0].load - 300.0).abs() < 1e-9);
    }
}
