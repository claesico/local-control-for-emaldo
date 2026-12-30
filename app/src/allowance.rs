// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Local translation of the stock price-additional allowance logic
// (`buyadditioncond` in the on-battery firmware): time-block construction from
// relative prices (`C2`/`S1` thresholds), price-rank budget gating, and energy
// duration allowance budgets. Pure functions, machine-verified against ELF
// machine code via Unicorn golden vectors (see `vendor_fixtures/README.md`).

#![allow(dead_code)] // full surface kept complete; planner uses subset per config

pub const REASON_NO_BLOCK: i8 = 1;
pub const REASON_ZERO_DURATION: i8 = 2;
pub const REASON_RANK_EXCLUDED: i8 = 3;
pub const REASON_ALLOW: i8 = 4;
pub const REASON_OFFSET_NOT_IN_BLOCK: i8 = 5;

pub const ALLOW_DISCHARGE: i8 = -1;
pub const DISALLOW: i8 = 0;
pub const ALLOW_CHARGE: i8 = 1;

/// Mirrors `buyadditioncond.TimeBlocker` (28-byte Go struct).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeBlocker {
    /// `-1` allow_discharge, `1` allow_charge (never `0` from `Update`).
    pub allowance: i8,
    /// Slot offsets from local midnight today, ranked by price attractiveness
    /// (cheapest-first for charge blocks, highest-price-first for discharge).
    pub allow_times: Vec<i32>,
    /// Same slot offsets sorted numerically ascending (chronological order).
    pub allow_times_serial: Vec<i32>,
}

impl TimeBlocker {
    /// Offset suffix in `AllowTimesSerial` starting at `time_unit_offset`
    /// (`GetBlockerRemainingTimeUnitOffsetByNow`). Returns empty vec when the
    /// offset is not in `AllowTimesSerial`.
    pub fn remaining_offsets(&self, time_unit_offset: i32) -> Vec<i32> {
        // Go loop keeps the LAST index with v == time_unit_offset (offsets unique).
        let mut idx: Option<usize> = None;
        for (i, &v) in self.allow_times_serial.iter().enumerate() {
            if v == time_unit_offset {
                idx = Some(i);
            }
        }
        match idx {
            Some(i) => self.allow_times_serial[i..].to_vec(),
            None => Vec::new(),
        }
    }

    /// Exact `calcAllowance` (`0x80ab80`) with externally supplied
    /// `ChargeAllowTimes`/`DischargeAllowTimes` results.
    ///
    /// Returns `(allowance, reason, discharge_remaining_arg)` where
    /// `discharge_remaining_arg` is `Some(remaining)` iff the discharge branch
    /// called `DischargeAllowTimes(tu, offset, remaining)` (even when its budget
    /// result was `<= 0`), and `None` on charge/other branches.
    pub fn calc_allowance_with_budgets(
        &self,
        time_unit_offset: i32,
        charge_allow_times: i32,
        discharge_allow_times: i32,
    ) -> (i8, i8, Option<Vec<i32>>) {
        let mut discharge_remaining = None;
        let allow_times: i32 = if self.allowance == ALLOW_DISCHARGE {
            let rem = self.remaining_offsets(time_unit_offset);
            discharge_remaining = Some(rem);
            discharge_allow_times
        } else if self.allowance == ALLOW_CHARGE {
            charge_allow_times
        } else {
            0
        };

        if allow_times <= 0 {
            return (DISALLOW, REASON_ZERO_DURATION, discharge_remaining);
        }

        let mut count: i32 = 0;
        for &v in &self.allow_times {
            if time_unit_offset == v {
                return (self.allowance, REASON_ALLOW, discharge_remaining);
            }
            if time_unit_offset > v {
                continue;
            }
            count += 1;
            if allow_times <= count {
                return (DISALLOW, REASON_RANK_EXCLUDED, discharge_remaining);
            }
        }
        (DISALLOW, REASON_OFFSET_NOT_IN_BLOCK, discharge_remaining)
    }
}

/// Mirrors `buyadditioncond.TimeBlockers`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimeBlockers {
    pub list: Vec<TimeBlocker>,
}

impl TimeBlockers {
    /// Exact `TimeBlockers.Update` (`0x80af58`).
    ///
    /// - `prices` empty: returns immediately WITHOUT clearing `self.list`.
    /// - `p > s1` -> discharge block (`-1`); `p < c2` -> charge block (`1`);
    ///   middle band `c2 <= p <= s1` is skipped WITHOUT breaking the current
    ///   block segment (so non-contiguous indices can share one `TimeBlocker`).
    pub fn update(&mut self, prices: &[f64], c2: f64, s1: f64) {
        if prices.is_empty() {
            return;
        }
        let mut blockers: Vec<TimeBlocker> = Vec::new();
        let mut cur_kind: i8 = 0;
        let mut cur_allow: Vec<i32> = Vec::new();

        for (i, &p) in prices.iter().enumerate() {
            let kind: i8 = if p > s1 {
                ALLOW_DISCHARGE
            } else if c2 > p {
                ALLOW_CHARGE
            } else {
                // Middle price band: skip without flushing cur_allow/cur_kind.
                continue;
            };

            if kind != cur_kind {
                append_time_block(&mut blockers, cur_kind, &mut cur_allow, prices);
                cur_allow = Vec::new();
                cur_kind = kind;
            }
            if cur_kind != 0 {
                cur_allow.push(i as i32);
            }
        }
        append_time_block(&mut blockers, cur_kind, &mut cur_allow, prices);
        self.list = blockers;
    }

    /// `GetByTimeOffset` (`0x80b694`): first block whose `AllowTimes` contains
    /// `time_offset` (linear scan of `AllowTimes`, not `AllowTimesSerial`).
    pub fn get_by_time_offset(&self, time_offset: i32) -> Option<&TimeBlocker> {
        self.list
            .iter()
            .find(|b| b.allow_times.contains(&time_offset))
    }

    /// Full `GetAllowance` decision at `time_offset` given precomputed budget
    /// counts for the current block (`charge_allow_times` and
    /// `discharge_allow_times` computed by the caller with current SoC/power
    /// data). Returns `Allowance` (`1`, `-1`, or `0`) — ignores `Reason`.
    pub fn get_allowance(
        &self,
        time_offset: i32,
        charge_allow_times: i32,
        discharge_allow_times: i32,
    ) -> i8 {
        match self.get_by_time_offset(time_offset) {
            Some(tb) => {
                tb.calc_allowance_with_budgets(
                    time_offset,
                    charge_allow_times,
                    discharge_allow_times,
                )
                .0
            }
            None => DISALLOW,
        }
    }
}

/// `appendTimeBlock` (`0x80b338`).
fn append_time_block(
    blockers: &mut Vec<TimeBlocker>,
    kind: i8,
    cur_allow: &mut Vec<i32>,
    prices: &[f64],
) {
    if cur_allow.is_empty() {
        return;
    }
    // Go sort.SliceStable: charge (kind==1) ascending price, else descending price.
    // Rust slice::sort_by is stable; preserve exact equality order (no index tie-break).
    let mut price_sorted = cur_allow.clone();
    price_sorted.sort_by(|&a, &b| {
        let pa = prices[a as usize];
        let pb = prices[b as usize];
        if kind == ALLOW_CHARGE {
            // ascending price: pa < pb first
            cmp_f64_go(pa, pb)
        } else {
            // descending price: pb < pa first (pa > pb first)
            cmp_f64_go(pb, pa)
        }
    });
    let mut serial = cur_allow.clone();
    serial.sort_unstable();
    blockers.push(TimeBlocker {
        allowance: kind,
        allow_times: price_sorted,
        allow_times_serial: serial,
    });
    cur_allow.clear();
}

/// Go `<` semantics: `a < b` -> Less, `b < a` -> Greater, else Equal (ties/NaN).
fn cmp_f64_go(a: f64, b: f64) -> std::cmp::Ordering {
    if a < b {
        std::cmp::Ordering::Less
    } else if b < a {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

/// Shared math of `calcEnergyChargeAllowTimes` (`0x80a1dc`) and
/// `calcEnergyDischargeAllowTimes` (`0x80a4dc`).
/// - Charge: `threshold` = `float64(MaxSoc())`, `soc` = raw SoC, `power` = max charge W.
/// - Discharge: `threshold` = `GetPeakShavingC()`, `power` = `DisChargePower(...)` W.
pub fn calc_energy_allow_times(
    is_charge: bool,
    threshold: f64,
    power: f64,
    soc: f64,
    full_energy_wh: f64,
    max_soc_guideline: f64,
    time_unit_ns: i64,
) -> i32 {
    let delta_soc = if is_charge {
        threshold - soc
    } else {
        soc - threshold
    };
    let hours: f64 = if delta_soc > 0.0 {
        // Go: d1 = maxSocGuideline; if !(deltaSoc > maxSocG) { d1 = deltaSoc }
        let capped = if delta_soc > max_soc_guideline {
            max_soc_guideline
        } else {
            delta_soc
        };
        let energy_wh = capped * full_energy_wh / 100.0;
        if power > 0.0 {
            energy_wh / power
        } else {
            0.0
        }
    } else {
        0.0
    };

    if time_unit_ns <= 0 {
        return 0;
    }
    // Go runtime.float64toint64 truncates toward zero; Rust `as i64` also truncates
    // toward zero and saturates on overflow / NaN -> 0.
    let dur_ns = (hours * 3_600_000_000_000.0) as i64;
    // Go int64 division truncates toward zero; remainder sign follows dividend.
    let q = dur_ns / time_unit_ns;
    let r = dur_ns % time_unit_ns;
    let n = if r != 0 { q.wrapping_add(1) } else { q };
    // Firmware takes the low 32-bit word of int64 quotient into `int` (32-bit ARM).
    n as i32
}

/// `powerDataSource.DisChargePower` (`0x806fac`):
/// averages `ForecastDisChargePower` over `remaining` slots, rounds mean power to
/// 2 decimals (`math.Round(x*100)/100`), and multiplies by discount coefficient
/// when positive; otherwise falls back to `100.0` W.
pub fn discharge_power_for_block(
    remaining_offsets: &[i32],
    tu_ns: i64,
    forecast_power_w: impl Fn(i32) -> f64,
    discount_coefficient_raw: f64,
) -> f64 {
    if remaining_offsets.is_empty() || tu_ns == 0 {
        return 0.0;
    }
    let tu_hours = (tu_ns as f64) / 3_600_000_000_000.0;
    let mut sum_energy = 0.0_f64;
    for &off in remaining_offsets {
        let pf = forecast_power_w(off);
        sum_energy += pf * tu_hours;
    }
    let total_ns = tu_ns.wrapping_mul(remaining_offsets.len() as i64);
    let delta_time = (total_ns as f64) / 3_600_000_000_000.0;
    let avg_power = if delta_time > 0.0 {
        ((sum_energy / delta_time) * 100.0).round() / 100.0
    } else {
        0.0
    };
    if avg_power > 0.0 {
        forecast_discount_coefficient(discount_coefficient_raw) * avg_power
    } else {
        100.0
    }
}

/// `ForecastDiscountCoefficient` (`0x5e4cc0`): `c == 0 || c > 1 -> 1.0`, else `c`.
pub fn forecast_discount_coefficient(c: f64) -> f64 {
    if c == 0.0 || c > 1.0 {
        1.0
    } else {
        c
    }
}

/// `ForecastDisChargePower` (`0x5e4a68`) value lookup for a local hour:
/// `DisChargePower[hour]` if non-zero, else `1000` W when EV feature is present,
/// else `0` W.
pub fn forecast_discharge_power_hour(
    discharge_power: &[u64],
    hour: usize,
    ev_feature: bool,
) -> f64 {
    let v = discharge_power.get(hour).copied().unwrap_or(0);
    if v == 0 {
        if ev_feature {
            1000.0
        } else {
            0.0
        }
    } else {
        v as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::io::Read;

    struct Reader<'a> {
        cur: Cursor<&'a [u8]>,
    }

    impl<'a> Reader<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self {
                cur: Cursor::new(data),
            }
        }
        fn read_exact(&mut self, n: usize) -> Vec<u8> {
            let mut b = vec![0u8; n];
            self.cur.read_exact(&mut b).unwrap();
            b
        }
        fn u8(&mut self) -> u8 {
            self.read_exact(1)[0]
        }
        fn i8(&mut self) -> i8 {
            self.u8() as i8
        }
        fn u16(&mut self) -> u16 {
            u16::from_le_bytes(self.read_exact(2).try_into().unwrap())
        }
        fn u32(&mut self) -> u32 {
            u32::from_le_bytes(self.read_exact(4).try_into().unwrap())
        }
        fn i32(&mut self) -> i32 {
            i32::from_le_bytes(self.read_exact(4).try_into().unwrap())
        }
        fn i64(&mut self) -> i64 {
            i64::from_le_bytes(self.read_exact(8).try_into().unwrap())
        }
        fn f64(&mut self) -> f64 {
            f64::from_bits(self.i64() as u64)
        }
        fn done(&self) -> bool {
            self.cur.position() as usize == self.cur.get_ref().len()
        }
    }

    #[test]
    fn energy_allow_times_matches_optional_elf_golden_vectors() {
        let Ok(path) = std::env::var("LCE_VENDOR_BAC_ENERGY_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read bac_energy fixture");
        assert_eq!(&data[0..4], b"BAC1");
        let mut r = Reader::new(&data[4..]);
        let count = r.u32();
        assert_eq!(count, 4000);
        for i in 0..count {
            let is_charge = r.u8() == 1;
            let threshold = r.f64();
            let power = r.f64();
            let soc = r.f64();
            let full_e = r.f64();
            let max_soc_g = r.f64();
            let tu_ns = r.i64();
            let exp = r.i32();
            let got =
                calc_energy_allow_times(is_charge, threshold, power, soc, full_e, max_soc_g, tu_ns);
            assert_eq!(
                got, exp,
                "vector {i} mismatch: is_charge={is_charge} th={threshold} p={power} soc={soc} fe={full_e} maxg={max_soc_g} tu={tu_ns}"
            );
        }
        assert!(r.done());
    }

    #[test]
    fn time_blockers_and_calc_allowance_match_optional_elf_golden_stream() {
        let Ok(path) = std::env::var("LCE_VENDOR_BAC_BLOCKS_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read bac_blocks fixture");
        assert_eq!(&data[0..4], b"BACB");
        let mut r = Reader::new(&data[4..]);
        let n_ops = r.u32();
        assert!(n_ops > 20_000);
        let mut tb = TimeBlockers::default();
        let mut updates = 0usize;
        let mut queries = 0usize;
        let mut empty_preserving_updates = 0usize;
        let mut reasons_seen = [0usize; 8];
        for op_i in 0..n_ops {
            match r.u8() {
                1 => {
                    updates += 1;
                    let c2_s = r.i32();
                    let s1_s = r.i32();
                    let c2 = (c2_s as f64) / 10000.0;
                    let s1 = (s1_s as f64) / 10000.0;
                    let np = r.u32() as usize;
                    let prices: Vec<f64> = (0..np).map(|_| (r.i32() as f64) / 10000.0).collect();
                    tb.update(&prices, c2, s1);
                    if np == 0 {
                        empty_preserving_updates += 1;
                    }
                    let nb = r.u16() as usize;
                    assert_eq!(
                        tb.list.len(),
                        nb,
                        "op {op_i}: block count mismatch (got {}, want {nb})",
                        tb.list.len()
                    );
                    for bi in 0..nb {
                        let b = &tb.list[bi];
                        assert_eq!(b.allowance, r.i8(), "op {op_i} block {bi} kind");
                        let nat = r.u16() as usize;
                        let exp_at: Vec<i32> = (0..nat).map(|_| r.i32()).collect();
                        assert_eq!(b.allow_times, exp_at, "op {op_i} block {bi} allow_times");
                        let nser = r.u16() as usize;
                        let exp_ser: Vec<i32> = (0..nser).map(|_| r.i32()).collect();
                        assert_eq!(
                            b.allow_times_serial, exp_ser,
                            "op {op_i} block {bi} allow_times_serial"
                        );
                    }
                }
                2 => {
                    queries += 1;
                    let t_off = r.i32();
                    let cn = r.i32();
                    let dn = r.i32();
                    let exp_allow = r.i8();
                    let exp_reason = r.i8();
                    let rem_called = r.u8() == 1;
                    let nrem = r.u16() as usize;
                    let exp_rem: Vec<i32> = (0..nrem).map(|_| r.i32()).collect();

                    match tb.get_by_time_offset(t_off) {
                        None => {
                            assert_eq!(
                                (exp_allow, exp_reason, rem_called),
                                (0, REASON_NO_BLOCK, false)
                            );
                            assert!(exp_rem.is_empty());
                            assert_eq!(tb.get_allowance(t_off, cn, dn), DISALLOW);
                            reasons_seen[REASON_NO_BLOCK as usize] += 1;
                        }
                        Some(block) => {
                            let (allow, reason, rem_opt) =
                                block.calc_allowance_with_budgets(t_off, cn, dn);
                            assert_eq!(allow, exp_allow, "op {op_i} allowance");
                            assert_eq!(reason, exp_reason, "op {op_i} reason");
                            assert_eq!(rem_opt.is_some(), rem_called, "op {op_i} rem_called");
                            let got_rem = rem_opt.unwrap_or_default();
                            assert_eq!(got_rem, exp_rem, "op {op_i} remaining offsets");
                            // Also check top-level get_allowance agrees on Allowance:
                            assert_eq!(tb.get_allowance(t_off, cn, dn), exp_allow);
                            if (0..=7).contains(&reason) {
                                reasons_seen[reason as usize] += 1;
                            }
                        }
                    }
                }
                tag => panic!("unknown op tag {tag} at op {op_i}"),
            }
        }
        assert!(r.done());
        assert!(empty_preserving_updates > 50);
        // Reasons 1..4 are reachable via GetByTimeOffset; reason 5
        // (OFFSET_NOT_IN_BLOCK) cannot occur via GetByTimeOffset because every
        // returned block has time_offset in AllowTimes (tested directly below).
        for (rcode, &cnt) in reasons_seen.iter().enumerate().take(5).skip(1) {
            assert!(cnt > 0, "reason {rcode} never exercised");
        }
        let tb_off = TimeBlocker {
            allowance: ALLOW_CHARGE,
            allow_times: vec![10, 20, 30],
            allow_times_serial: vec![10, 20, 30],
        };
        // Offset 25 is not in block; predecessors > 25 is just {30} (count=1).
        assert_eq!(
            tb_off.calc_allowance_with_budgets(25, 1, 0),
            (DISALLOW, REASON_RANK_EXCLUDED, None)
        );
        assert_eq!(
            tb_off.calc_allowance_with_budgets(25, 5, 0),
            (DISALLOW, REASON_OFFSET_NOT_IN_BLOCK, None)
        );
        println!(
            "verified {updates} ELF TimeBlockers.Update calls and {queries} calcAllowance queries (reasons counts: {:?})",
            &reasons_seen[1..=5]
        );
    }

    #[test]
    fn discharge_power_and_discount_coefficient_rules() {
        assert_eq!(forecast_discount_coefficient(0.0), 1.0);
        assert_eq!(forecast_discount_coefficient(1.2), 1.0);
        assert_eq!(forecast_discount_coefficient(0.8), 0.8);
        // Zero forecast -> avgPower == 0 -> fallback 100 W:
        assert_eq!(
            discharge_power_for_block(&[1, 2, 3], 900_000_000_000, |_| 0.0, 1.0),
            100.0
        );
        // Non-zero forecast -> discount * avg (avg of equal powers = that power):
        let p = discharge_power_for_block(&[1, 2, 3], 900_000_000_000, |_| 2000.0, 0.5);
        assert!((p - 1000.0).abs() < 1e-9);
        assert_eq!(forecast_discharge_power_hour(&[0; 24], 5, true), 1000.0);
        assert_eq!(forecast_discharge_power_hour(&[0; 24], 5, false), 0.0);
    }
    #[test]
    fn energy_duration_and_ranked_block_allowance_semantics() {
        // 50% SoC -> 100% at 5 kW on a 15 kWh pack takes 1.5 h = 6 slots.
        assert_eq!(
            calc_energy_allow_times(true, 100.0, 5000.0, 50.0, 15_000.0, 100.0, 900_000_000_000),
            6
        );
        assert_eq!(
            calc_energy_allow_times(true, 100.0, 5000.0, 100.0, 15_000.0, 100.0, 900_000_000_000),
            0
        );

        // Non-contiguous charge block: middle band is skipped without flushing.
        let mut tb = TimeBlockers::default();
        tb.update(&[-15.0, 0.0, -20.0], -10.0, 20.0);
        assert_eq!(tb.list.len(), 1);
        let b = &tb.list[0];
        assert_eq!(b.allowance, ALLOW_CHARGE);
        assert_eq!(b.allow_times, vec![2, 0]); // cheapest-first
        assert_eq!(b.allow_times_serial, vec![0, 2]);
        // Offset 0 has cheaper future slot 2 in the same block: budget 1 excludes it.
        assert_eq!(
            b.calc_allowance_with_budgets(0, 1, 0),
            (DISALLOW, REASON_RANK_EXCLUDED, None)
        );
        assert_eq!(
            b.calc_allowance_with_budgets(0, 2, 0),
            (ALLOW_CHARGE, REASON_ALLOW, None)
        );
        // Empty update preserves the old block list.
        tb.update(&[], -10.0, 20.0);
        assert_eq!(tb.list.len(), 1);
        assert_eq!(tb.get_allowance(2, 1, 0), ALLOW_CHARGE);
        assert_eq!(tb.get_allowance(99, 100, 100), DISALLOW);
    }
}
