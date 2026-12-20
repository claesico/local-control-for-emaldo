// SPDX-License-Identifier: GPL-3.0-only
//
// SOC preparation and Limited Energy Reservoir (LER) power bounds.
//
// Before a balancing window opens, optional SOC preparation moves the bank
// into a state where it can sustain the contracted direction. While activated,
// the LER clamp caps charge/discharge power so remaining energy lasts for the
// configured endurance window without crossing the reserve or max-SOC limits.

use crate::config::PolicyConfig;
use crate::gridrewards::config::LerConfig;
use crate::gridrewards::types::{FcrKind, Preparation};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LerBounds {
    /// Lowest SOC (%) balancing may discharge to.
    pub floor_percent: f64,
    /// Highest SOC (%) balancing may charge to.
    pub ceil_percent: f64,
    /// Largest sustainable discharge magnitude (W, positive number).
    pub max_discharge_w: f64,
    /// Largest sustainable charge power (W, positive number).
    pub max_charge_w: f64,
}

/// The SOC floor/ceiling (%) balancing may use, from policy + LER margin.
pub fn soc_band(policy: &PolicyConfig, ler: &LerConfig) -> (f64, f64) {
    let floor = (policy.absolute_min_percent + ler.soc_margin_percent)
        .max(policy.reserve_percent)
        .clamp(0.0, 99.0);
    let ceil = (policy.optimizer.max_soc_percent - ler.soc_margin_percent).clamp(floor, 100.0);
    (floor, ceil)
}

/// Compute LER bounds for the current SOC. `endurance_minutes` comes from
/// `LerConfig::min_endurance_minutes`.
pub fn bounds(
    soc_percent: f64,
    capacity_wh: f64,
    policy: &PolicyConfig,
    ler: &LerConfig,
) -> LerBounds {
    let (floor, ceil) = soc_band(policy, ler);
    let hours = (ler.min_endurance_minutes.max(1) as f64) / 60.0;
    let cap = capacity_wh.max(0.0);
    let dis_wh = (cap * (soc_percent - floor) / 100.0).max(0.0);
    let chg_wh = (cap * (ceil - soc_percent) / 100.0).max(0.0);
    LerBounds {
        floor_percent: floor,
        ceil_percent: ceil,
        max_discharge_w: dis_wh / hours,
        max_charge_w: chg_wh / hours,
    }
}

impl LerBounds {
    /// Clamp a balancing setpoint (+ = charge, − = discharge) to the
    /// sustainable power in each direction.
    pub fn clamp_power(&self, watts: i32) -> i32 {
        let limit = if watts < 0 {
            self.max_discharge_w
        } else {
            self.max_charge_w
        };
        let mag = (watts.unsigned_abs() as f64).min(limit).round() as i32;
        if watts < 0 {
            -mag
        } else {
            mag
        }
    }
}

/// Setpoint (+ = charge, − = discharge) to condition SOC before a task starts.
/// Returns `None` when preparation is disabled (the normal price planner keeps
/// running until activation) or when SOC is already inside the target window
/// (`Some(0)` holds the bank ready so it does not drift away again).
pub fn preparation_setpoint(
    kind: FcrKind,
    prep: &Preparation,
    soc_percent: f64,
    capacity_wh: f64,
    policy: &PolicyConfig,
    ler: &LerConfig,
) -> Option<(i32, String)> {
    if !prep.enabled || !kind.is_balancing() {
        return None;
    }
    let b = bounds(soc_percent, capacity_wh, policy, ler);
    let lo = prep.lower_percent.max(b.floor_percent);
    let hi = prep.upper_percent.min(b.ceil_percent).max(lo);
    let charge_w = policy.charge_limit().min(b.max_charge_w.round() as i32);
    let discharge_w = policy
        .discharge_limit()
        .min(b.max_discharge_w.round() as i32);

    // Symmetric products (FCR-N, FCR-D Complex) aim for the middle of the
    // window; one-directional products aim for the end that gives headroom.
    let symmetric = matches!(kind, FcrKind::FcrN | FcrKind::FcrDComplex);
    let want_charge = if symmetric {
        soc_percent < (lo + hi) / 2.0 - 1.0
    } else {
        kind.needs_discharge_headroom() && soc_percent < hi - 0.5
    };
    let want_discharge = if symmetric {
        soc_percent > (lo + hi) / 2.0 + 1.0
    } else {
        kind.needs_charge_headroom() && !kind.needs_discharge_headroom() && soc_percent > lo + 0.5
    };

    if want_charge && charge_w > 0 {
        Some((
            charge_w,
            format!(
                "pre-fcr SOC {soc_percent:.1}% < {hi:.0}%: charging for {}",
                kind.label()
            ),
        ))
    } else if want_discharge && discharge_w > 0 {
        Some((
            -discharge_w,
            format!(
                "pre-fcr SOC {soc_percent:.1}% > {lo:.0}%: discharging for {}",
                kind.label()
            ),
        ))
    } else {
        Some((
            0,
            format!("pre-fcr SOC {soc_percent:.1}% ready for {}", kind.label()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gridrewards::config::LerConfig;

    fn policy() -> PolicyConfig {
        PolicyConfig {
            reserve_percent: 15.0,
            absolute_min_percent: 10.0,
            charge_limit_w: 3000,
            discharge_limit_w: 3000,
            optimizer: crate::config::OptimizerConfig {
                max_soc_percent: 95.0,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn ler_clamps_discharge_near_floor_and_charge_near_ceiling() {
        let ler = LerConfig {
            min_endurance_minutes: 60,
            soc_margin_percent: 2.0,
        };
        // SOC 20% on a 10 kWh bank: floor = max(10+2, 15) = 15% -> 500 Wh -> 500 W for 1 h.
        let b = bounds(20.0, 10_000.0, &policy(), &ler);
        assert_eq!(b.floor_percent, 15.0);
        assert!((b.max_discharge_w - 500.0).abs() < 1e-6);
        assert_eq!(b.clamp_power(-3000), -500);
        // With a lower policy reserve, the LER margin raises the floor.
        let p2 = PolicyConfig {
            reserve_percent: 10.0,
            ..policy()
        };
        assert_eq!(bounds(20.0, 10_000.0, &p2, &ler).floor_percent, 12.0);
        // Charge side: ceil = 95-2 = 93% -> 7300 Wh available.
        assert_eq!(b.clamp_power(2000), 2000);
        let full = bounds(93.0, 10_000.0, &policy(), &ler);
        assert_eq!(full.clamp_power(2000), 0);
        let empty = bounds(15.0, 10_000.0, &policy(), &ler);
        assert_eq!(empty.clamp_power(-2000), 0);
    }

    #[test]
    fn preparation_charges_for_up_discharges_for_down_and_holds_when_ready() {
        let ler = LerConfig::default();
        let prep = Preparation {
            enabled: true,
            upper_percent: 80.0,
            lower_percent: 40.0,
        };
        let (w, _) =
            preparation_setpoint(FcrKind::MfrrUp, &prep, 55.0, 15_000.0, &policy(), &ler).unwrap();
        assert_eq!(w, 3000);
        let (w, _) =
            preparation_setpoint(FcrKind::MfrrUp, &prep, 82.0, 15_000.0, &policy(), &ler).unwrap();
        assert_eq!(w, 0);
        let (w, _) =
            preparation_setpoint(FcrKind::MfrrDown, &prep, 65.0, 15_000.0, &policy(), &ler)
                .unwrap();
        assert_eq!(w, -3000);
        let (w, _) =
            preparation_setpoint(FcrKind::MfrrDown, &prep, 38.0, 15_000.0, &policy(), &ler)
                .unwrap();
        assert_eq!(w, 0);
        // FCR-N aims for the midpoint (60%): 59% is inside ±1%, 45% charges.
        let (w, _) =
            preparation_setpoint(FcrKind::FcrN, &prep, 59.0, 15_000.0, &policy(), &ler).unwrap();
        assert_eq!(w, 0);
        let (w, _) =
            preparation_setpoint(FcrKind::FcrN, &prep, 45.0, 15_000.0, &policy(), &ler).unwrap();
        assert_eq!(w, 3000);
        // Disabled preparation leaves control to the planner.
        let off = Preparation {
            enabled: false,
            ..prep
        };
        assert!(
            preparation_setpoint(FcrKind::MfrrUp, &off, 10.0, 15_000.0, &policy(), &ler).is_none()
        );
    }
}
