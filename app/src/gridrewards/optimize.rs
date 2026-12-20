// SPDX-License-Identifier: GPL-3.0-only
//
// Bridge between scheduled balancing tasks and the shared planner contract
// (`lce_planner_api::BalancingWindow`), so the DP planner (and third-party
// planners) can co-optimise spot arbitrage, PV and EV around reserved
// balancing capacity and mFRR energy blocks.

use crate::config::PolicyConfig;
use crate::gridrewards::config::Config;
use crate::gridrewards::ler::soc_band;
use crate::gridrewards::types::{FcrKind, Task};
use lce_planner_api::BalancingWindow;

/// Convert active and upcoming tasks into planner balancing windows.
/// Returns an empty vector when grid rewards is disabled or paused.
pub fn windows_for_planner(
    tasks: &[Task],
    cfg: &Config,
    policy: &PolicyConfig,
    now: i64,
) -> Vec<BalancingWindow> {
    if !cfg.enabled || cfg.paused {
        return Vec::new();
    }
    let (floor_percent, ceil_percent) = soc_band(policy, &cfg.ler);
    let horizon = now + 48 * 3600;
    tasks
        .iter()
        .filter(|t| {
            !t.aborted
                && !t.stop
                && t.kind.is_balancing()
                && t.end_unix > now
                && t.start_unix < horizon
        })
        .map(|t| {
            let (up_w, down_w) = match t.kind {
                FcrKind::FcrDComplex => (
                    t.max_power_w.max(0) as f64,
                    t.down_power_w.unwrap_or(t.max_power_w).max(0) as f64,
                ),
                k if k.needs_discharge_headroom() && !k.needs_charge_headroom() => {
                    (t.max_power_w.max(0) as f64, 0.0)
                }
                k if k.needs_charge_headroom() && !k.needs_discharge_headroom() => {
                    (0.0, t.max_power_w.max(0) as f64)
                }
                _ => (t.max_power_w.max(0) as f64, t.max_power_w.max(0) as f64),
            };
            let (cap_price, energy_price) = if t.kind.is_fcr() {
                (
                    cfg.pricing.fcr_capacity_eur_per_kw_h,
                    cfg.pricing.fcr_energy_eur_per_kwh,
                )
            } else {
                (
                    cfg.pricing.mfrr_capacity_eur_per_kw_h,
                    cfg.pricing.mfrr_energy_eur_per_kwh,
                )
            };
            BalancingWindow {
                id: t.id.clone(),
                start: t.effective_activation().max(t.start_unix),
                end: t.end_unix,
                kind: t.kind.label().into(),
                up_power_w: up_w,
                down_power_w: down_w,
                fixed_power_w: if t.kind.is_mfrr() {
                    Some(if t.kind == FcrKind::MfrrUp {
                        -(up_w as i32)
                    } else {
                        down_w as i32
                    })
                } else {
                    None
                },
                capacity_eur_per_kw_h: cap_price,
                energy_eur_per_kwh: energy_price,
                min_soc_percent: if t.preparation.enabled {
                    t.preparation.lower_percent.max(floor_percent)
                } else {
                    floor_percent
                },
                max_soc_percent: if t.preparation.enabled {
                    t.preparation.upper_percent.min(ceil_percent)
                } else {
                    ceil_percent
                },
                endurance_minutes: cfg.ler.min_endurance_minutes,
                expected_throughput_w: if t.kind.is_fcr() {
                    cfg.pricing.expected_fcr_throughput_w
                } else {
                    0.0
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gridrewards::types::Preparation;

    #[test]
    fn windows_carry_direction_prices_and_soc_bounds() {
        let cfg = Config {
            enabled: true,
            pricing: crate::gridrewards::config::PricingConfig {
                mfrr_energy_eur_per_kwh: 0.4,
                fcr_capacity_eur_per_kw_h: 1.5,
                ..Default::default()
            },
            ..Default::default()
        };
        let pol = PolicyConfig {
            reserve_percent: 15.0,
            absolute_min_percent: 10.0,
            ..Default::default()
        };
        let tasks = vec![
            Task {
                id: "up".into(),
                kind: FcrKind::MfrrUp,
                max_power_w: 2000,
                down_power_w: None,
                start_unix: 1000,
                end_unix: 1900,
                activation_unix: 1000,
                ramp_up_secs: 0,
                ramp_down_secs: 0,
                preparation: Preparation {
                    enabled: true,
                    upper_percent: 85.0,
                    lower_percent: 30.0,
                },
                stop: false,
                dry_run: false,
                aborted: false,
                created_unix: 0,
                metering: Default::default(),
                settled: false,
                latch: Default::default(),
            },
            Task {
                id: "cx".into(),
                kind: FcrKind::FcrDComplex,
                max_power_w: 1500,
                down_power_w: Some(1000),
                start_unix: 2000,
                end_unix: 5600,
                activation_unix: 2000,
                ramp_up_secs: 0,
                ramp_down_secs: 0,
                preparation: Preparation::default(),
                stop: false,
                dry_run: false,
                aborted: false,
                created_unix: 0,
                metering: Default::default(),
                settled: false,
                latch: Default::default(),
            },
        ];
        let w = windows_for_planner(&tasks, &cfg, &pol, 0);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].fixed_power_w, Some(-2000));
        assert_eq!(w[0].energy_eur_per_kwh, 0.4);
        assert!(w[0].min_soc_percent >= 30.0);
        assert!(w[0].max_soc_percent <= 85.0);
        assert_eq!(w[1].up_power_w, 1500.0);
        assert_eq!(w[1].down_power_w, 1000.0);
        assert_eq!(w[1].capacity_eur_per_kw_h, 1.5);
        assert_eq!(w[1].fixed_power_w, None);
        // Paused or disabled emits nothing.
        let mut paused = cfg.clone();
        paused.paused = true;
        assert!(windows_for_planner(&tasks, &paused, &pol, 0).is_empty());
    }
}
