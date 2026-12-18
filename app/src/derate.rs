// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Battery-protection derating. A fractional 0..1 charge/discharge level is
// derived per direction from the pack temperature, the lowest cell voltage
// and SOC, and applied as a clamp on whatever the planner/MQTT commands
// computed. Hard blocks stop the unsafe direction entirely (a frozen pack
// must not be charged, a hot/full pack must not be pushed further), and an
// explainable `Verdict` is produced for the operator UI, MQTT and the write
// journal.
//
// It touches nothing but the setpoint: every write still goes through
// control.rs (`RegisterActuator` → `Controller` → `0x0FD8`/`0x0FDD`). The
// two protective paths that are not merely a clamp: a blocked direction
// becomes 0 W, and `mos_open` (all charge MOS open) blocks charging — the
// CAN poller re-closes the MOS.

use crate::config::DerateConfig;

/// Where a setpoint came from. Used so a protective override can explain
/// itself and so a *blocked* direction is distinguished from "the planner
/// asked for 0".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DerateSource {
    /// Policy engine (planner, mode, override table).
    Policy,
    /// MQTT / REST command or manual setpoint.
    User,
}

/// The outcome of the clamp.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    /// Setpoint after derating (W, + = charge).
    pub watts: i32,
    /// 0..1 charge power factor (1 = full power, 0 = blocked).
    pub charge_factor: f64,
    /// 0..1 discharge power factor.
    pub discharge_factor: f64,
    /// Charging is blocked outright (temperature/SOC/MOS).
    pub charge_blocked: bool,
    /// Discharging is blocked outright (temperature/cell voltage/SOC).
    pub discharge_blocked: bool,
    /// Human-readable limit reasons ("charge derated to 70%", "pack too
    /// cold to charge (-3.2 °C < 0 °C)").
    pub reasons: Vec<String>,
    /// The requested setpoint was reduced (or the direction changed to 0).
    pub clamped: bool,
}

impl Verdict {
    /// One short status line for `policy.derate.*` / MQTT.
    pub fn summary(&self) -> String {
        if self.reasons.is_empty() {
            return "no limit".into();
        }
        self.reasons.join("; ")
    }

    /// The binding limit level (0..100 % of the weaker direction), the
    /// The binding limit level (0..100 % of the weaker direction).
    /// 100 = unconstrained.
    pub fn level_percent(&self) -> i32 {
        let f = self.charge_factor.min(self.discharge_factor);
        (f * 100.0).round().clamp(0.0, 100.0) as i32
    }
}

/// Factor as a function of x moving from `full` (factor 1) to `zero`
/// (factor 0). Outside the segment: 1 before, 0 after. Works either way
/// (full > zero or full < zero).
fn ramp(x: f64, full: f64, zero: f64) -> f64 {
    let span = zero - full;
    if span.abs() < f64::EPSILON {
        // Degenerate band: at/after the edge it is fully limited.
        return if x == zero { 0.0 } else { 1.0 };
    }
    (1.0 - (x - full) / span).clamp(0.0, 1.0)
}

/// Compute the derated setpoint.
///
/// `requested` is the setpoint the policy/command computed (W, + = charge).
/// `temp_min_c`/`temp_max_c` are the lowest/highest of the six per-pack
/// channels; `cell_min_mv` the lowest cell of any pack (0 = unknown, no
/// cell derating); `soc` the capacity-weighted bank SOC; `mos_open` the
/// BAK "charge MOS open" flag (the bank accepts no charge at all).
///
/// With `cfg.enabled == false` the request is passed through untouched.
#[allow(clippy::too_many_arguments)]
pub fn apply(
    cfg: &DerateConfig,
    requested: i32,
    soc: f64,
    temp_min_c: f64,
    temp_max_c: f64,
    cell_min_mv: u16,
    mos_open: bool,
    _source: &DerateSource,
) -> Verdict {
    let mut reasons = Vec::new();
    if !cfg.enabled {
        return Verdict {
            watts: requested,
            charge_factor: 1.0,
            discharge_factor: 1.0,
            charge_blocked: false,
            discharge_blocked: false,
            reasons,
            clamped: false,
        };
    }

    // ---- charge protection -------------------------------------------
    let mut charge_factor = 1.0f64;
    let mut charge_blocked = false;
    // Temperature band. Unknown (no temps) reads as a sane 20 °C so the
    // derating does not fire on missing data (the stale-telemetry watchdog
    // covers a dead bus).
    let t_lo = if temp_min_c.is_finite() {
        temp_min_c
    } else {
        20.0
    };
    let t_hi = if temp_max_c.is_finite() {
        temp_max_c
    } else {
        20.0
    };
    if t_lo <= cfg.charge_temp_min_c {
        charge_blocked = true;
        reasons.push(format!(
            "pack too cold to charge ({t_lo:.1} °C ≤ {:.0} °C)",
            cfg.charge_temp_min_c
        ));
    } else if t_lo < cfg.charge_derate_temp_low_c {
        let f = ramp(t_lo, cfg.charge_derate_temp_low_c, cfg.charge_temp_min_c);
        charge_factor = charge_factor.min(f);
        reasons.push(format!("charge derated for low temperature ({t_lo:.1} °C)"));
    }
    if t_hi >= cfg.charge_temp_max_c {
        charge_blocked = true;
        reasons.push(format!(
            "pack too hot to charge ({t_hi:.1} °C ≥ {:.0} °C)",
            cfg.charge_temp_max_c
        ));
    } else if t_hi > cfg.charge_derate_temp_high_c {
        let f = ramp(t_hi, cfg.charge_derate_temp_high_c, cfg.charge_temp_max_c);
        charge_factor = charge_factor.min(f);
        reasons.push(format!(
            "charge derated for high temperature ({t_hi:.1} °C)"
        ));
    }
    // SOC taper + full block.
    if soc >= cfg.soc_hard_stop_percent {
        charge_blocked = true;
        reasons.push(format!("battery full ({soc:.1}%)"));
    } else if soc > cfg.soc_taper_start_percent {
        let f = ramp(soc, cfg.soc_taper_start_percent, cfg.soc_full_percent);
        charge_factor = charge_factor.min(f);
        reasons.push(format!("charge derated near full ({soc:.1}%)"));
    }
    // A bank whose charge MOS are open cannot charge — commanding it only
    // wastes the setpoint (the CAN poller re-asserts the close).
    if mos_open {
        charge_blocked = true;
        reasons.push("charge MOS open (pack refuses charge)".into());
    }

    // ---- discharge protection ----------------------------------------
    let mut discharge_factor = 1.0f64;
    let mut discharge_blocked = false;
    if t_lo <= cfg.discharge_temp_min_c {
        discharge_blocked = true;
        reasons.push(format!(
            "pack too cold to discharge ({t_lo:.1} °C ≤ {:.0} °C)",
            cfg.discharge_temp_min_c
        ));
    }
    if t_hi >= cfg.discharge_temp_max_c {
        discharge_blocked = true;
        reasons.push(format!(
            "pack too hot to discharge ({t_hi:.1} °C ≥ {:.0} °C)",
            cfg.discharge_temp_max_c
        ));
    } else if t_hi > cfg.discharge_derate_temp_high_c {
        let f = ramp(
            t_hi,
            cfg.discharge_derate_temp_high_c,
            cfg.discharge_temp_max_c,
        );
        discharge_factor = discharge_factor.min(f);
        reasons.push(format!(
            "discharge derated for high temperature ({t_hi:.1} °C)"
        ));
    }
    if soc <= cfg.soc_empty_percent {
        discharge_blocked = true;
        reasons.push(format!("battery empty ({soc:.1}%)"));
    } else if soc < cfg.soc_taper_discharge_start_percent {
        let f = ramp(
            soc,
            cfg.soc_taper_discharge_start_percent,
            cfg.soc_empty_percent,
        );
        discharge_factor = discharge_factor.min(f);
        reasons.push(format!("discharge derated near empty ({soc:.1}%)"));
    }
    if cell_min_mv > 0
        && (cell_min_mv as f64) < cfg.cell_derate_high_mv as f64
        && (cfg.cell_empty_mv as f64) < (cfg.cell_derate_high_mv as f64)
    {
        let f = ramp(
            cell_min_mv as f64,
            cfg.cell_derate_high_mv as f64,
            cfg.cell_empty_mv as f64,
        );
        if cell_min_mv as f64 <= cfg.cell_empty_mv as f64 {
            discharge_blocked = true;
            reasons.push(format!(
                "cell voltage too low to discharge ({cell_min_mv} mV)"
            ));
        } else {
            discharge_factor = discharge_factor.min(f);
            reasons.push(format!("discharge derated for low cell ({cell_min_mv} mV)"));
        }
    }

    let mut watts = requested;
    let mut clamped = false;
    // Hard whole-bank ceilings (rated power). Independent of the level
    // factors: they bound a bad request even when nothing is derated.
    let ceiling =
        |w: i32, cap: i32, dir: &str, reasons: &mut Vec<String>, clamped: &mut bool| -> i32 {
            if cap <= 0 || w.unsigned_abs() <= cap as u32 {
                return w;
            }
            *clamped = true;
            reasons.push(format!("{dir} capped at rated {cap} W"));
            if w > 0 {
                cap
            } else {
                -cap
            }
        };
    if requested > 0 {
        if charge_blocked {
            watts = 0;
            clamped = true;
        } else {
            let derated = (requested as f64 * charge_factor).floor() as i32;
            if derated < requested {
                watts = derated;
                clamped = true;
            }
            watts = ceiling(
                watts,
                cfg.max_charge_w,
                "charge",
                &mut reasons,
                &mut clamped,
            );
        }
    } else if requested < 0 {
        if discharge_blocked {
            watts = 0;
            clamped = true;
        } else {
            // NOTE: discharge is negative; scaling toward zero *reduces* it.
            let derated = -((-requested as f64) * discharge_factor).floor() as i32;
            if derated > requested {
                watts = derated;
                clamped = true;
            }
            watts = ceiling(
                watts,
                cfg.max_discharge_w,
                "discharge",
                &mut reasons,
                &mut clamped,
            );
        }
    }
    Verdict {
        watts,
        charge_factor,
        discharge_factor,
        charge_blocked,
        discharge_blocked,
        reasons,
        clamped,
    }
}

/// Battery voltage assumed when the bank voltage is unknown or implausible
/// (low on purpose: a lower voltage gives a lower power cap).
const FALLBACK_BANK_V: f64 = 48.0;
/// Below this bank current the per-pack shares are too noisy to use.
const SHARE_MIN_A: f64 = 10.0;
/// A pack report older than this is not used for the shares.
const PACK_MAX_AGE_SECS: u64 = 60;
/// The setpoint is AC; discharging draws this much more from the pack.
const DISCHARGE_DC_FACTOR: f64 = 1.05;

/// Cap a derated setpoint to the configured bank and per-pack current
/// ceilings (`max_bank_current_a`, `max_pack_current_a`). Runs after
/// [`apply`] on the same verdict, so both share its reasons and level.
pub fn apply_current_caps(
    cfg: &DerateConfig,
    mut v: Verdict,
    st: &crate::telemetry::State,
    now: u64,
) -> Verdict {
    if !cfg.enabled || v.watts == 0 {
        return v;
    }
    let Some((cap_a, why)) = bank_current_cap_a(cfg, st, now, v.watts > 0) else {
        return v;
    };
    let volts = if (40.0..=70.0).contains(&st.battery.voltage_v) {
        st.battery.voltage_v
    } else {
        FALLBACK_BANK_V
    };
    let mut cap_w = volts * cap_a;
    if v.watts < 0 {
        cap_w /= DISCHARGE_DC_FACTOR;
    }
    let cap_w = cap_w.floor().max(0.0) as i32;
    if v.watts.unsigned_abs() > cap_w as u32 {
        v.watts = cap_w * v.watts.signum();
        v.clamped = true;
        v.reasons.push(format!(
            "current cap {cap_a:.0} A ({why}) at {volts:.1} V = {cap_w} W"
        ));
    }
    v
}

/// The bank current (A) the ceilings allow in the asked direction, and which
/// ceiling binds. None when no ceiling is configured.
fn bank_current_cap_a(
    cfg: &DerateConfig,
    st: &crate::telemetry::State,
    now: u64,
    charging: bool,
) -> Option<(f64, String)> {
    let mut best: Option<(f64, String)> = None;
    let mut take = |a: f64, why: String| {
        if best.as_ref().is_none_or(|(b, _)| a < *b) {
            best = Some((a, why));
        }
    };
    if cfg.max_bank_current_a > 0.0 {
        take(cfg.max_bank_current_a, "bank".into());
    }
    if cfg.max_pack_current_a > 0.0 {
        let packs: Vec<f64> = st
            .can
            .batteries
            .iter()
            .filter(|p| now.saturating_sub(p.last_seen) <= PACK_MAX_AGE_SECS)
            .map(|p| p.current_ma as f64 / 1000.0)
            .collect();
        let n = if packs.is_empty() {
            st.battery.modules as usize
        } else {
            packs.len()
        };
        if n > 0 {
            // Current flowing the asked way (+ = charging).
            let along: Vec<f64> = packs
                .iter()
                .map(|a| if charging { *a } else { -*a })
                .collect();
            let total: f64 = along.iter().sum();
            let busiest = along.iter().cloned().fold(0.0f64, f64::max);
            let even = cfg.max_pack_current_a * n as f64;
            let (a, why) = if total >= SHARE_MIN_A && busiest > 0.0 {
                // The busiest pack carries busiest/total of the bank current.
                let a = (cfg.max_pack_current_a * total / busiest).min(even);
                (
                    a,
                    format!(
                        "{:.0} A per pack, busiest pack {busiest:.0} of {total:.0} A",
                        cfg.max_pack_current_a
                    ),
                )
            } else {
                (
                    even,
                    format!("{:.0} A per pack x {n}", cfg.max_pack_current_a),
                )
            };
            take(a, why);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DerateConfig {
        DerateConfig::default()
    }

    fn caps_state(volts: f64, packs_a: &[f64]) -> crate::telemetry::State {
        let mut st = crate::telemetry::State::default();
        st.battery.voltage_v = volts;
        st.battery.modules = packs_a.len() as u32;
        st.can.batteries = packs_a
            .iter()
            .map(|a| crate::telemetry::CanBattery {
                current_ma: (a * 1000.0) as i32,
                last_seen: 1_000,
                ..Default::default()
            })
            .collect();
        st
    }

    fn capped(c: &DerateConfig, w: i32, st: &crate::telemetry::State) -> i32 {
        apply_current_caps(
            c,
            apply(c, w, 50.0, 20.0, 20.0, 3300, false, &DerateSource::Policy),
            st,
            1_000,
        )
        .watts
    }

    #[test]
    fn loaded_cell_voltage_of_a_full_pack_does_not_derate() {
        // Seen live: 3.25 V lowest cell at 92 % SoC under 4 kW cut the
        // discharge to 88 % with the old 3300 mV start.
        let c = cfg();
        let v = apply(
            &c,
            -4234,
            92.0,
            13.0,
            18.0,
            3250,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, -4234, "{:?}", v.reasons);
        // The knee near empty is still protected: half power at 3.00 V,
        // nothing at 2.90 V.
        let v = apply(
            &c,
            -4000,
            50.0,
            13.0,
            18.0,
            3000,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, -2000);
        let v = apply(
            &c,
            -4000,
            50.0,
            13.0,
            18.0,
            2900,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, 0);
    }

    #[test]
    fn current_caps_hold_bank_and_busiest_pack() {
        let mut c = cfg();
        // Off by default: nothing changes.
        assert_eq!(capped(&c, 9000, &caps_state(52.0, &[0.0, 0.0, 0.0])), 9000);
        c.max_bank_current_a = 150.0;
        c.max_pack_current_a = 50.0;
        // Idle bank: even share, 150 A x 52 V.
        assert_eq!(capped(&c, 9000, &caps_state(52.0, &[0.0, 0.0, 0.0])), 7800);
        // Even charging: still the bank cap.
        assert_eq!(
            capped(&c, 9000, &caps_state(52.0, &[40.0, 40.0, 40.0])),
            7800
        );
        // Uneven: the busiest pack takes 60 of 120 A -> bank 100 A.
        assert_eq!(
            capped(&c, 9000, &caps_state(52.0, &[60.0, 30.0, 30.0])),
            5200
        );
        // Under the cap: unchanged.
        assert_eq!(
            capped(&c, 3000, &caps_state(52.0, &[20.0, 20.0, 20.0])),
            3000
        );
        // Discharge: same cap, less the AC/DC margin; pack currents negative.
        assert_eq!(
            capped(&c, -9000, &caps_state(52.0, &[-40.0, -40.0, -40.0])),
            -7428
        );
        // Unknown voltage: the low fallback.
        assert_eq!(capped(&c, 9000, &caps_state(0.0, &[0.0, 0.0, 0.0])), 7200);
        // Two packs reporting: 2 x 50 A.
        assert_eq!(capped(&c, 9000, &caps_state(52.0, &[0.0, 0.0])), 5200);
    }

    #[test]
    fn pass_through_when_healthy() {
        let v = apply(
            &cfg(),
            2500,
            50.0,
            18.0,
            25.0,
            3400,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, 2500);
        assert!(v.reasons.is_empty());
        assert!(!v.clamped);
        assert_eq!(v.level_percent(), 100);
    }

    #[test]
    fn disabled_is_transparent() {
        let mut c = cfg();
        c.enabled = false;
        let v = apply(
            &c,
            -3000,
            0.0,
            -40.0,
            70.0,
            2500,
            true,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, -3000);
        assert!(v.reasons.is_empty());
    }

    #[test]
    fn frozen_pack_cannot_charge() {
        let v = apply(
            &cfg(),
            3000,
            50.0,
            -6.0,
            2.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, 0);
        assert!(v.charge_blocked);
        assert!(!v.discharge_blocked);
        // Discharge at that temperature is fine.
        let v = apply(
            &cfg(),
            -2000,
            50.0,
            -6.0,
            2.0,
            3400,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, -2000);
    }

    #[test]
    fn cold_charge_derates_linearly() {
        // LFP band: 5 °C full, 0 °C zero -> 2.5 °C = half.
        let v = apply(
            &cfg(),
            3000,
            50.0,
            2.5,
            4.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert!((v.watts - 1500).abs() <= 1, "got {}", v.watts);
        assert!(!v.charge_blocked);
        assert!(v.clamped);
    }

    #[test]
    fn hot_pack_blocks_and_derates() {
        let v = apply(
            &cfg(),
            3000,
            50.0,
            40.0,
            56.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert!(v.charge_blocked);
        assert_eq!(v.watts, 0);
        let v = apply(
            &cfg(),
            -3000,
            50.0,
            40.0,
            55.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        // 50 -> 60 band, at 55 = half discharge.
        assert!((v.watts + 1500).abs() <= 1, "got {}", v.watts);
    }

    #[test]
    fn charge_taper_and_full_block() {
        // 95 % full, 100 % zero -> 97.5 % = half.
        let v = apply(
            &cfg(),
            3000,
            97.5,
            20.0,
            25.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert!((v.watts - 1500).abs() <= 1);
        let v = apply(
            &cfg(),
            3000,
            99.6,
            20.0,
            25.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert!(v.charge_blocked);
        assert_eq!(v.watts, 0);
    }

    #[test]
    fn discharge_taper_and_cell_floor() {
        // 10 % start, 3 % empty -> 6.5 % = half discharge.
        let v = apply(
            &cfg(),
            -3000,
            6.5,
            20.0,
            25.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert!((v.watts + 1500).abs() <= 1, "got {}", v.watts);
        let v = apply(
            &cfg(),
            -3000,
            50.0,
            20.0,
            25.0,
            3000,
            false,
            &DerateSource::Policy,
        );
        assert!(
            !v.discharge_blocked && v.watts > -3000 && v.watts < -500,
            "got {}",
            v.watts
        );
        let v = apply(
            &cfg(),
            -3000,
            50.0,
            20.0,
            25.0,
            2890,
            false,
            &DerateSource::Policy,
        );
        assert!(v.discharge_blocked);
        assert_eq!(v.watts, 0);
    }

    #[test]
    fn open_mos_blocks_charge_only() {
        let v = apply(
            &cfg(),
            2000,
            50.0,
            20.0,
            25.0,
            3400,
            true,
            &DerateSource::Policy,
        );
        assert!(v.charge_blocked);
        assert_eq!(v.watts, 0);
        let v = apply(
            &cfg(),
            -2000,
            50.0,
            20.0,
            25.0,
            3400,
            true,
            &DerateSource::Policy,
        );
        assert!(!v.discharge_blocked);
        assert_eq!(v.watts, -2000);
    }

    #[test]
    fn rated_power_ceilings_bound_a_bad_request() {
        let v = apply(
            &cfg(),
            20000,
            50.0,
            20.0,
            25.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, cfg().max_charge_w);
        assert!(v.clamped);
        let v = apply(
            &cfg(),
            -20000,
            50.0,
            20.0,
            25.0,
            3265,
            false,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, -cfg().max_discharge_w);
    }

    #[test]
    fn idle_stays_idle() {
        let v = apply(
            &cfg(),
            0,
            0.0,
            -30.0,
            70.0,
            2000,
            true,
            &DerateSource::Policy,
        );
        assert_eq!(v.watts, 0);
    }
}
