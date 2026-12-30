// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Local translation of the stock on-battery price-tracking rule engine
// (`linpricetrack` / `linrules` in the IoT firmware): `Rule1..Rule4.Match`,
// `handler.calc` winner scoring / fallback, and the `policy.ensure*` post-selection
// Limp mutation chain.
//
// Pure, deterministic functions. Machine-verified offline against the real ELF
// machine code executed in Unicorn; fixture binaries are kept off-git and
// supplied via optional env vars (`LCE_VENDOR_LINRULES_MATCH_FIXTURE` /
// `LCE_VENDOR_LINRULES_CALC_FIXTURE`).

#![allow(dead_code)] // complete engine surface retained for planner & tests

/// `limp.Limp` without the unexported `expiredAt` pointer (always `nil` with
/// `Duration == 0`). `policy` is the RAW byte (`display P(n)` -> `policy = n - 1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limp {
    pub mode: u8,
    pub policy: u8,
    pub flag: u8,
    pub duration: u16,
}

impl Limp {
    pub const fn new(mode: u8, policy: u8, flag: u8) -> Self {
        Self {
            mode,
            policy,
            flag,
            duration: 0,
        }
    }

    /// Display policy number (`Limp.String()` prints `M<Mode>P<Policy+1>`).
    pub fn policy_display(&self) -> u8 {
        self.policy.wrapping_add(1)
    }

    /// Canonical stock display label, e.g. `M2P2`, `M3P3`, `M4P1`.
    pub fn label(&self) -> String {
        format!("M{}P{}", self.mode, self.policy_display())
    }
}

/// Boolean results of the `segments.BuyPriceKind` methods used by `Match`/`calc`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BuyPriceFlags {
    pub is_negative: bool,
    pub greater_than_s1: bool,
    pub greater_than_s2: bool,
    pub less_than_c1: bool,
    pub less_than_c2: bool,
    pub less_than_equal_s1: bool,
    pub less_than_equal_s2: bool,
}

/// Inputs to `Rule*.Match` and `linpricetrack.handler.calc` (combines the 32-byte
/// `linfactors.Result` struct with the interface/capability methods read during
/// `Match` and `calc`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FactorInputs {
    pub buy_price: BuyPriceFlags,
    pub mppt_efficiency: u8,
    pub reserve_kind: u16,
    pub reserve_peak_shaving_kind: u16,
    pub should_peak_shaving_capacity_alert: bool,
    pub m2pv_conditions: bool,
    /// `buyadditioncond.Allowance` int8 (`1` allow charge, `0` disallow, `-1` allow discharge).
    pub buy_addition_cond: i8,
    pub is_sell_back_to_grid_enabled: bool,
    pub is_selling_protect_limited: bool,
    pub is_third_party_pv: bool,
    pub is_soc_additional_condition_satisfied: bool,
    pub is_surplus_additional_condition_satisfied: bool,
    pub is_ev_charging: bool,
    pub is_pv_dist_prefer_load: bool,
    pub is_peak_shaving_enabled: bool,
    pub is_peak_shaving_triggered: bool,
    pub is_actual_soc_allow_charge: bool,
    pub is_actual_soc_allow_discharge: bool,
    pub has_additional_load: bool,

    // Interface / feature methods read during Match and calc:
    /// `ds.HasBSensor()` (`datasource.DataSource` itab slot `+0x18`).
    pub has_bsensor: bool,
    /// `r.spt.Support(3)` (`supports.Supports` itab slot `+0x0c`, feature 3:
    /// IoT hardware version >= "2", or MCU Master >= "2007" with min inverter
    /// software >= "1049").
    pub support_3: bool,
    /// `ds.Pull()` (`datasource.DataSource` itab slot `+0x28`) — early gate in `calc`.
    pub pull: bool,
    /// `feat.BuiltInPv()` (`product.Features` itab slot `+0x10` in `calc`).
    pub has_built_in_pv: bool,
    /// `FeatureSupport.GetIsNegativePriceAdditionalPolicySupported()` (slot `+0x10`).
    pub neg_price_additional_supported: bool,
    /// `FeatureSupport.GetIsPVSupplyCustomizationSupported()` (slot `+0x14`).
    pub pv_supply_custom_supported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleMatchResult {
    pub score: u8,
    pub limp: Limp,
}

/// Exact `reserveKindMap` switch inlined in all four rules (`uint16` -> code).
/// Note: exact single-bit values only — combined bits or `0` map to `0`.
pub const fn reserve_kind_map(rk: u16) -> u16 {
    match rk {
        0x001 => 1,
        0x002 => 2,
        0x400 => 3,
        0x004 => 4,
        0x008 => 5,
        0x010 => 6,
        0x020 => 7,
        0x200 => 8,
        0x100 => 10,
        0x080 => 11,
        0x040 => 12,
        _ => 0,
    }
}

/// `Allowance.AllowCharge` (`0x808b10`): true iff raw byte == 1.
pub const fn allowance_allow_charge(allowance: i8) -> bool {
    allowance == 1
}

/// `Allowance.AllowDischarge` (`0x808b2c`): true iff raw byte == -1.
pub const fn allowance_allow_discharge(allowance: i8) -> bool {
    allowance == -1
}

/// `(*Rule1).Match` (`0xc97574`). Default `Limp` `{1, 1, 0, 0}`.
pub fn rule1_match(f: &FactorInputs) -> RuleMatchResult {
    let mut res = RuleMatchResult {
        score: 0,
        limp: Limp::new(1, 1, 0),
    };
    if !f.is_sell_back_to_grid_enabled || f.buy_price.is_negative {
        return res;
    }
    if f.is_selling_protect_limited {
        return res;
    }
    if f.mppt_efficiency != 3 {
        return res;
    }
    let mrk = reserve_kind_map(f.reserve_kind);
    if mrk < 6 {
        return res;
    }
    res.score = 2;
    if !f.is_actual_soc_allow_discharge {
        return res;
    }
    if mrk < 7 {
        return res;
    }
    if !f.support_3 {
        res.limp.policy = 3;
    }
    res
}

/// `(*Rule2).Match` (`0xc97870`). Default `Limp` `{2, 1, 0, 0}` (never mutated).
pub fn rule2_match(f: &FactorInputs) -> RuleMatchResult {
    let mut res = RuleMatchResult {
        score: 0,
        limp: Limp::new(2, 1, 0),
    };
    if !f.is_actual_soc_allow_charge {
        return res;
    }
    let mrk_ps = reserve_kind_map(f.reserve_peak_shaving_kind);
    if mrk_ps == 11 && !f.is_peak_shaving_triggered && f.buy_price.less_than_equal_s1 {
        res.score = 103;
        return res;
    }
    let mrk = reserve_kind_map(f.reserve_kind);
    if mrk <= 4 && f.buy_price.less_than_equal_s2 {
        res.score = 2;
        return res;
    }
    if !allowance_allow_charge(f.buy_addition_cond) {
        return res;
    }
    if !f.is_soc_additional_condition_satisfied {
        return res;
    }
    if mrk >= 6 && f.mppt_efficiency == 1 && f.buy_price.less_than_c1 {
        res.score = 3;
        return res;
    }
    if mrk == 5 && f.mppt_efficiency <= 2 && f.buy_price.less_than_c2 {
        res.score = 3;
        return res;
    }
    res
}

/// `(*Rule3).Match` (`0xc97d94`). Default `Limp` `{3, 1, 0, 0}`.
pub fn rule3_match(f: &FactorInputs) -> RuleMatchResult {
    let mut res = RuleMatchResult {
        score: 0,
        limp: Limp::new(3, 1, 0),
    };
    if !f.is_actual_soc_allow_discharge {
        return res;
    }
    let mrk = reserve_kind_map(f.reserve_kind);
    if mrk <= 5 && f.mppt_efficiency == 3 {
        res.score = 2;
        return res;
    }

    // Branch A: surplus discharge without SoC additional condition.
    let branch_a = mrk >= 6
        && f.mppt_efficiency <= 2
        && f.is_surplus_additional_condition_satisfied
        && !f.is_soc_additional_condition_satisfied;
    if branch_a {
        if f.has_bsensor && f.has_additional_load {
            res.limp.policy = 2;
        }
        res.score = 3;
        return res;
    }

    let allow_discharge = allowance_allow_discharge(f.buy_addition_cond);
    // Branch B: allowed discharge at price > S1 (plenty/higher reserve).
    if allow_discharge && mrk >= 6 && f.mppt_efficiency <= 2 && f.buy_price.greater_than_s1 {
        if f.has_bsensor && f.has_additional_load {
            res.limp.policy = 2;
        }
        res.score = 3;
        return res;
    }

    // Branch C: allowed discharge at price > S2 (smart reserve).
    if allow_discharge && mrk == 5 && f.mppt_efficiency <= 2 && f.buy_price.greater_than_s2 {
        if f.has_bsensor && f.has_additional_load {
            res.limp.policy = 2;
        }
        res.score = 3;
        return res;
    }

    res
}

/// `(*Rule4).Match` (`0xc98370`). Default `Limp` `{4, 1, 0, 0}` (never mutated).
pub fn rule4_match(f: &FactorInputs) -> RuleMatchResult {
    let mut res = RuleMatchResult {
        score: 0,
        limp: Limp::new(4, 1, 0),
    };
    let mrk = reserve_kind_map(f.reserve_kind);
    if f.is_ev_charging && f.buy_price.less_than_equal_s2 && mrk == 4 {
        res.score = 104;
        return res;
    }
    if reserve_kind_map(f.reserve_peak_shaving_kind) == 11
        && !f.is_peak_shaving_triggered
        && f.buy_price.greater_than_s1
    {
        res.score = 103;
        return res;
    }
    if mrk >= 6 && f.mppt_efficiency <= 2 && f.buy_price.less_than_equal_s1 {
        res.score = 3;
        return res;
    }
    if mrk == 5 && f.mppt_efficiency <= 2 && f.buy_price.less_than_equal_s2 {
        res.score = 3;
        return res;
    }
    if mrk <= 4 && f.buy_price.greater_than_s2 {
        res.score = 2;
        return res;
    }
    res
}

/// `policy.PolicyOption` (11 bools) built by `linpricetrack.handler.calc`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PolicyOption {
    pub is_scheduled_mode: bool,
    pub has_bsensor: bool,
    pub has_built_in_pv: bool,
    pub has_additional_load: bool,
    pub is_actual_soc_allow_discharge: bool,
    pub is_buy_price_negative: bool,
    pub is_pv_dist_prefer_load: bool,
    pub is_sell_back_to_grid_enabled: bool,
    pub is_negative_price_additional_policy_enabled: bool,
    pub is_pv_supply_customization_supported: bool,
    pub m2pv_conditions: bool,
}

/// `policy.ensureM2PV` (`0xc0709c`). Returns `(ret_bool, m2p2f1_active_set)`.
fn ensure_m2pv(l: &mut Limp, opt: &PolicyOption) -> (bool, bool) {
    if !opt.m2pv_conditions {
        return (false, false);
    }
    if (l.mode | 2) == 3 {
        // mode == 1 or mode == 3
        if l.mode == 1 && l.policy == 3 {
            return (false, false);
        }
    } else if l.mode != 4 {
        return (false, false);
    }
    *l = Limp {
        mode: 2,
        policy: 1,
        flag: 1,
        duration: 0,
    };
    (true, true)
}

/// `policy.ensureM3P3` (`0xc07150`).
fn ensure_m3p3(l: &mut Limp, opt: &PolicyOption) -> bool {
    if opt.is_scheduled_mode || !opt.is_actual_soc_allow_discharge {
        return false;
    }
    if l.mode != 3 || l.policy == 2 {
        return false;
    }
    if opt.has_built_in_pv || !opt.has_bsensor || !opt.has_additional_load {
        return false;
    }
    l.policy = 2;
    true
}

/// `policy.ensureP1` (`0xc071f0`) — always returns `false` even after setting `Policy = 0`.
fn ensure_p1(l: &mut Limp, opt: &PolicyOption) -> bool {
    if opt.is_scheduled_mode || l.policy != 1 || l.flag != 0 {
        return false;
    }
    if opt.is_sell_back_to_grid_enabled && !opt.is_buy_price_negative && opt.has_built_in_pv {
        return false;
    }
    l.policy = 0;
    false
}

/// `policy.ensureP5` (`0xc07284`).
fn ensure_p5(l: &mut Limp, opt: &PolicyOption) -> bool {
    if !opt.is_pv_supply_customization_supported
        || !opt.has_built_in_pv
        || !opt.is_pv_dist_prefer_load
    {
        return false;
    }
    if l.mode == 2 || l.policy != 1 {
        return false;
    }
    l.policy = 4;
    true
}

/// `policy.ensureP6` (`0xc0730c`).
fn ensure_p6(l: &mut Limp, opt: &PolicyOption) -> bool {
    if !opt.is_negative_price_additional_policy_enabled || l.mode == 1 || l.policy != 0 {
        return false;
    }
    if opt.is_sell_back_to_grid_enabled && !opt.is_buy_price_negative {
        return false;
    }
    if opt.is_pv_dist_prefer_load && l.mode != 2 {
        return false;
    }
    l.policy = 5;
    true
}

/// `policy.ensureP7` (`0xc073b4`).
fn ensure_p7(l: &mut Limp, opt: &PolicyOption) -> bool {
    if !opt.is_negative_price_additional_policy_enabled
        || l.mode == 1
        || l.mode == 2
        || l.policy != 0
    {
        return false;
    }
    if opt.is_sell_back_to_grid_enabled && !opt.is_buy_price_negative {
        return false;
    }
    if !opt.is_pv_dist_prefer_load {
        return false;
    }
    l.policy = 6;
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriceTrackResult {
    /// Final `SelectResult.Limp` after `ensure*` post-processing.
    pub limp: Limp,
    /// `Explain.Rule`: `None` when `Pull() == false` (`Explain` nil interface),
    /// `"default"` on zero-score fallback, else `"rule1"`/`"rule2"`/`"rule3"`/`"rule4"`.
    pub rule: Option<&'static str>,
    /// Score of the winning rule (0 on fallback or early return).
    pub winner_score: u8,
    /// `Limp` from the winning rule before `ensure*` post-processing (all-zero on
    /// early `Pull()==false` return).
    pub pre_ensure_limp: Limp,
    /// Whether `ensureM2PV` fired and called `linfactors.SetM2P2F1Active()`.
    pub m2p2f1_activated: bool,
}

/// Exact `linpricetrack.handler.calc` (`0xc98980`) with production rule slice
/// order `[Rule3, Rule2, Rule1, Rule4]` and `IsScheduledMode = false`.
pub fn price_track_calc(f: &FactorInputs) -> PriceTrackResult {
    if !f.pull {
        return PriceTrackResult {
            limp: Limp::default(),
            rule: None,
            winner_score: 0,
            pre_ensure_limp: Limp::default(),
            m2p2f1_activated: false,
        };
    }

    let mut best: Option<(&'static str, RuleMatchResult)> = None;
    let mut max_score: u8 = 0;
    for (name, res) in [
        ("rule3", rule3_match(f)),
        ("rule2", rule2_match(f)),
        ("rule1", rule1_match(f)),
        ("rule4", rule4_match(f)),
    ] {
        if res.score > max_score {
            max_score = res.score;
            best = Some((name, res));
        }
    }

    let (rule_name, winner_score, pre) = match best {
        Some((name, r)) => (name, r.score, r.limp),
        None => ("default", 0u8, Limp::new(3, 1, 0)),
    };

    let opt = PolicyOption {
        is_scheduled_mode: false,
        has_bsensor: f.has_bsensor,
        has_built_in_pv: f.has_built_in_pv,
        has_additional_load: f.has_additional_load,
        is_actual_soc_allow_discharge: f.is_actual_soc_allow_discharge,
        is_buy_price_negative: f.buy_price.is_negative,
        is_pv_dist_prefer_load: f.is_pv_dist_prefer_load,
        is_sell_back_to_grid_enabled: f.is_sell_back_to_grid_enabled,
        is_negative_price_additional_policy_enabled: f.neg_price_additional_supported,
        is_pv_supply_customization_supported: f.pv_supply_custom_supported,
        m2pv_conditions: f.m2pv_conditions,
    };

    let mut l = pre;
    let mut m2p2f1_activated = false;
    let (r_m2pv, active) = ensure_m2pv(&mut l, &opt);
    m2p2f1_activated |= active;
    let mut done = r_m2pv;
    if !done {
        done = ensure_m3p3(&mut l, &opt);
    }
    if !done {
        // ensureP1 always returns false; loop continues to ensureP5/P6/P7.
        let _ = ensure_p1(&mut l, &opt);
        done = ensure_p5(&mut l, &opt);
        if !done {
            done = ensure_p6(&mut l, &opt);
        }
        if !done {
            let _ = ensure_p7(&mut l, &opt);
        }
    }

    PriceTrackResult {
        limp: l,
        rule: Some(rule_name),
        winner_score,
        pre_ensure_limp: pre,
        m2p2f1_activated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack_factors(b: &[u8]) -> FactorInputs {
        assert_eq!(b.len(), 10);
        let bp = b[0];
        let ba = b[7];
        let bb = b[8];
        let bc = b[9];
        FactorInputs {
            buy_price: BuyPriceFlags {
                is_negative: bp & 0x01 != 0,
                greater_than_s1: bp & 0x02 != 0,
                greater_than_s2: bp & 0x04 != 0,
                less_than_c1: bp & 0x08 != 0,
                less_than_c2: bp & 0x10 != 0,
                less_than_equal_s1: bp & 0x20 != 0,
                less_than_equal_s2: bp & 0x40 != 0,
            },
            mppt_efficiency: b[1],
            reserve_kind: u16::from_le_bytes([b[2], b[3]]),
            reserve_peak_shaving_kind: u16::from_le_bytes([b[4], b[5]]),
            buy_addition_cond: b[6] as i8,
            is_sell_back_to_grid_enabled: ba & 0x01 != 0,
            is_selling_protect_limited: ba & 0x02 != 0,
            is_third_party_pv: ba & 0x04 != 0,
            is_soc_additional_condition_satisfied: ba & 0x08 != 0,
            is_surplus_additional_condition_satisfied: ba & 0x10 != 0,
            is_ev_charging: ba & 0x20 != 0,
            is_peak_shaving_triggered: ba & 0x40 != 0,
            has_additional_load: ba & 0x80 != 0,
            is_actual_soc_allow_charge: bb & 0x01 != 0,
            is_actual_soc_allow_discharge: bb & 0x02 != 0,
            m2pv_conditions: bb & 0x04 != 0,
            is_pv_dist_prefer_load: bb & 0x08 != 0,
            is_peak_shaving_enabled: bb & 0x10 != 0,
            should_peak_shaving_capacity_alert: bb & 0x20 != 0,
            has_bsensor: bb & 0x40 != 0,
            support_3: bb & 0x80 != 0,
            pull: bc & 0x01 != 0,
            has_built_in_pv: bc & 0x02 != 0,
            neg_price_additional_supported: bc & 0x04 != 0,
            pv_supply_custom_supported: bc & 0x08 != 0,
        }
    }

    #[test]
    fn rule_match_functions_match_optional_elf_golden_vectors() {
        let Ok(path) = std::env::var("LCE_VENDOR_LINRULES_MATCH_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read linrules match fixture");
        assert_eq!(&data[0..4], b"LRM1");
        let count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(count, 15_933);
        let body = &data[8..];
        assert_eq!(body.len(), count * 34);

        for (vi, rec) in body.as_chunks::<34>().0.iter().enumerate() {
            let f = unpack_factors(&rec[..10]);
            for (ri, got) in [
                rule1_match(&f),
                rule2_match(&f),
                rule3_match(&f),
                rule4_match(&f),
            ]
            .into_iter()
            .enumerate()
            {
                let off = 10 + 6 * ri;
                let score = rec[off];
                let limp = Limp {
                    mode: rec[off + 1],
                    policy: rec[off + 2],
                    flag: rec[off + 3],
                    duration: u16::from_le_bytes([rec[off + 4], rec[off + 5]]),
                };
                assert_eq!(
                    got,
                    RuleMatchResult { score, limp },
                    "vector {vi} rule {} mismatch (input {:?})",
                    ri + 1,
                    f
                );
            }
        }
    }

    #[test]
    fn price_track_calc_matches_optional_elf_golden_vectors() {
        let Ok(path) = std::env::var("LCE_VENDOR_LINRULES_CALC_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read linrules calc fixture");
        assert_eq!(&data[0..4], b"LRC1");
        let count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(count, 20_000);
        let body = &data[8..];
        assert_eq!(body.len(), count * 17);

        let mut rules_hit = [0usize; 6];
        let mut limp_modes = std::collections::BTreeMap::new();
        for (vi, rec) in body.as_chunks::<17>().0.iter().enumerate() {
            let f = unpack_factors(&rec[..10]);
            let got = price_track_calc(&f);
            let exp_limp = Limp {
                mode: rec[10],
                policy: rec[11],
                flag: rec[12],
                duration: u16::from_le_bytes([rec[14], rec[15]]),
            };
            assert_eq!(
                got.limp, exp_limp,
                "calc vector {vi} final Limp mismatch (input {:?})",
                f
            );
            let exp_rule = match rec[16] {
                0 => None,
                b'd' => Some("default"),
                b'1' => Some("rule1"),
                b'2' => Some("rule2"),
                b'3' => Some("rule3"),
                b'4' => Some("rule4"),
                other => panic!("unexpected rule code {other}"),
            };
            assert_eq!(got.rule, exp_rule, "calc vector {vi} explain rule mismatch");
            match exp_rule {
                None => rules_hit[0] += 1,
                Some("default") => rules_hit[1] += 1,
                Some("rule1") => rules_hit[2] += 1,
                Some("rule2") => rules_hit[3] += 1,
                Some("rule3") => rules_hit[4] += 1,
                Some("rule4") => rules_hit[5] += 1,
                _ => unreachable!(),
            }
            if exp_rule.is_some() {
                *limp_modes.entry(got.limp.mode).or_insert(0usize) += 1;
            }
        }
        assert!(
            rules_hit.iter().all(|&n| n > 0),
            "coverage gaps: {rules_hit:?}"
        );
        assert!(
            limp_modes.len() >= 3,
            "expected diverse Limp modes, got {limp_modes:?}"
        );
        println!(
            "verified 20,000 ELF calc vectors (None/default/r1/r2/r3/r4 = {rules_hit:?}, modes = {limp_modes:?})"
        );
    }
    #[test]
    fn rule_engine_core_branches_and_roundtrip() {
        // Rule2 smart-reserve charge branch: allow_charge + soc condition +
        // eff <= 2 + Relative < C2 -> score 3, M2P2.
        let f_charge = FactorInputs {
            buy_price: BuyPriceFlags {
                less_than_c2: true,
                less_than_equal_s1: true,
                less_than_equal_s2: true,
                ..Default::default()
            },
            mppt_efficiency: 1,
            reserve_kind: 0x008,
            buy_addition_cond: 1,
            is_soc_additional_condition_satisfied: true,
            is_actual_soc_allow_charge: true,
            is_actual_soc_allow_discharge: true,
            pull: true,
            ..Default::default()
        };
        let r2 = rule2_match(&f_charge);
        assert_eq!((r2.score, r2.limp.mode), (3, 2));
        let calc_charge = price_track_calc(&f_charge);
        assert_eq!(calc_charge.limp.mode, 2);
        assert_eq!(calc_charge.rule, Some("rule2"));

        // Rule3 plenty-reserve discharge branch B.
        let f_discharge = FactorInputs {
            buy_price: BuyPriceFlags {
                greater_than_s1: true,
                ..Default::default()
            },
            mppt_efficiency: 1,
            reserve_kind: 0x010,
            buy_addition_cond: -1,
            is_actual_soc_allow_charge: true,
            is_actual_soc_allow_discharge: true,
            pull: true,
            ..Default::default()
        };
        let r3 = rule3_match(&f_discharge);
        assert_eq!((r3.score, r3.limp.mode), (3, 3));
        let calc_dis = price_track_calc(&f_discharge);
        assert_eq!(calc_dis.limp.mode, 3);
        assert_eq!(calc_dis.rule, Some("rule3"));

        // No rule scores -> fallback M3P2 ("default"); pull=false -> no explain.
        let f_idle = FactorInputs {
            pull: true,
            ..Default::default()
        };
        let fb = price_track_calc(&f_idle);
        assert_eq!(fb.pre_ensure_limp, Limp::new(3, 1, 0));
        assert_eq!(fb.limp.mode, 3);
        assert_eq!(fb.rule, Some("default"));
        let f_nopull = FactorInputs::default();
        assert_eq!(price_track_calc(&f_nopull).rule, None);
    }

    // Derived real-data golden vectors from the correspondent's stock app log
    // (`tredjepartsväxelriktare, SE4`, older firmware pre-2.34.15; timestamps in
    // that log read 2026-03-24 alongside Oct–Dec startup lines). Verifies exact
    // Rule1..4 scores, price_track_calc winners and multiplicity-weighted
    // `ruleX scores Y` log counts. These 10 variants cover a branch subset
    // common to 2.35.7 and 2.36.8 (mrk=5 smart, eff=1 weak, soc_cond=true,
    // surplus_cond=false, non-balancing actual-SoC gates true).

    #[test]
    fn real_explain_lin_variants_match_scores_winners_and_counts() {
        use std::collections::BTreeMap;
        type VariantRow = (
            usize,
            &'static str,
            f64,
            f64,
            f64,
            f64,
            f64,
            f64,
            i8,
            [u8; 4],
            u8,
        );
        let variants: &[VariantRow] = &[
            (
                451usize,
                "rule4",
                -2.01f64,
                0.82f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 0, 3],
                3u8,
            ),
            (
                451usize,
                "rule3",
                17.61f64,
                0.98f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 3, 0],
                3u8,
            ),
            (
                450usize,
                "rule3",
                35.66f64,
                1.14f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 3, 0],
                3u8,
            ),
            (
                450usize,
                "rule4",
                2.17f64,
                0.85f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 0, 3],
                3u8,
            ),
            (
                450usize,
                "rule4",
                1.85f64,
                0.85f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 0, 3],
                3u8,
            ),
            (
                450usize,
                "rule2",
                -12.32f64,
                0.73f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                1i8,
                [0u8, 3, 0, 3],
                3u8,
            ),
            (
                450usize,
                "rule2",
                -11.01f64,
                0.74f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                1i8,
                [0u8, 3, 0, 3],
                3u8,
            ),
            (
                450usize,
                "rule3",
                23.76f64,
                1.04f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 3, 0],
                3u8,
            ),
            (
                428usize,
                "rule3",
                14.5f64,
                0.96f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 3, 0],
                3u8,
            ),
            (
                58usize,
                "rule3",
                30.78f64,
                1.1f64,
                -8.0f64,
                -8.0f64,
                -3.0f64,
                10.0f64,
                -1i8,
                [0u8, 0, 3, 0],
                3u8,
            ),
        ];
        let mut score_counts: BTreeMap<(u8, u8), usize> = BTreeMap::new();
        let mut winner_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        for &(n, expected_rule, rel, abs, c1, c2, s1, s2, allowance, scores, win_score) in variants
        {
            let f = FactorInputs {
                buy_price: BuyPriceFlags {
                    is_negative: abs < 0.0,
                    greater_than_s1: rel > s1,
                    greater_than_s2: rel > s2,
                    less_than_c1: rel < c1,
                    less_than_c2: rel < c2,
                    less_than_equal_s1: rel <= s1,
                    less_than_equal_s2: rel <= s2,
                },
                mppt_efficiency: 1,
                reserve_kind: 0x008,
                reserve_peak_shaving_kind: 0,
                buy_addition_cond: allowance,
                is_sell_back_to_grid_enabled: true,
                is_selling_protect_limited: false,
                is_third_party_pv: true,
                is_soc_additional_condition_satisfied: true,
                is_surplus_additional_condition_satisfied: false,
                is_ev_charging: false,
                is_pv_dist_prefer_load: false,
                is_peak_shaving_enabled: false,
                is_peak_shaving_triggered: false,
                is_actual_soc_allow_charge: true,
                is_actual_soc_allow_discharge: true,
                has_bsensor: true,
                support_3: true,
                pull: true,
                has_built_in_pv: false,
                neg_price_additional_supported: false,
                pv_supply_custom_supported: false,
                ..Default::default()
            };
            let got_scores = [
                rule1_match(&f).score,
                rule2_match(&f).score,
                rule3_match(&f).score,
                rule4_match(&f).score,
            ];
            assert_eq!(
                got_scores, scores,
                "rule scores for variant {:?}",
                expected_rule
            );
            let pt = price_track_calc(&f);
            assert_eq!(pt.rule, Some(expected_rule));
            assert_eq!(pt.winner_score, win_score);
            for (i, sc) in got_scores.iter().enumerate() {
                *score_counts.entry((i as u8 + 1, *sc)).or_insert(0) += n;
            }
            *winner_counts.entry(expected_rule).or_insert(0) += n;
        }
        let expected_score_counts: &[(u8, u8, usize)] = &[
            (1, 0, 4088),
            (2, 0, 3188),
            (2, 3, 900),
            (3, 0, 2251),
            (3, 3, 1837),
            (4, 0, 1837),
            (4, 3, 2251),
        ];
        assert_eq!(score_counts.len(), expected_score_counts.len());
        for &(r, sc, count) in expected_score_counts {
            assert_eq!(
                score_counts.get(&(r, sc)).copied().unwrap_or(0),
                count,
                "rule {} score {}",
                r,
                sc
            );
        }
        assert_eq!(winner_counts.get("rule2").copied().unwrap_or(0), 900);
        assert_eq!(winner_counts.get("rule3").copied().unwrap_or(0), 1837);
        assert_eq!(winner_counts.get("rule4").copied().unwrap_or(0), 1351);
        // Rule4 scored 3 on 2,251 ticks (1,351 wins + 900 ties lost to Rule2).
        assert_eq!(*score_counts.get(&(4, 3)).unwrap(), 2_251);
    }
}
