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

    // Derived real-data golden vectors from a correspondent's stock LevelDB
    // (`tredjepartsväxelriktare, SE4, firmware 2.35.7`; snapshot 2026-12-05).
    // Raw database/log exports are intentionally not committed. Expected block
    // tables and budget counts below are verbatim persisted/logged outputs;
    // our Rust translations must reproduce them exactly.
    #[test]
    fn real_se4_192_slot_blocks_match_timeblockers_update() {
        let relative: [f64; 192] = [
            -26.4124, -27.7284, -28.0853, -29.4068, -29.1326, -28.1868, -28.4084, -29.4934,
            -28.7427, -29.4489, -30.3732, -30.2778, -31.6197, -30.6684, -31.9607, -30.6847,
            -32.5991, -31.1969, -30.8077, -29.6899, -30.0517, -31.7788, -29.9211, -32.9469,
            -33.3097, -34.6519, -29.8838, -30.1939, -28.0452, -27.3826, -27.7307, -26.3742,
            -25.8464, -24.5983, -24.244, -24.0871, -22.3629, -21.8778, -22.0583, -24.5092,
            -19.9611, -20.9827, -21.9217, -24.8438, -23.0728, -24.8654, -24.2295, -23.8841,
            -24.2681, -25.1514, -24.1595, -25.8392, -25.5304, -25.2546, -26.4744, -26.0185,
            -24.7042, -22.2582, -19.5152, 8.5259, 8.0005, 12.4946, 13.3329, 13.6638, 13.4355,
            14.4268, 14.2354, 14.9577, 11.2387, 12.2955, 13.5678, 13.8291, 11.2953, 11.5414,
            11.4316, 11.7874, 11.0989, 10.5561, 8.9841, 7.7158, 9.7423, 8.3386, 6.9986, 0.031,
            3.652, 2.3929, -1.5897, -6.9234, -1.4819, -2.7821, -3.5059, -6.8999, -6.0106, -10.2547,
            -11.4435, -16.5599, -22.3519, -28.6413, -11.6397, -13.0269, -11.4768, -19.1891,
            -19.4907, -19.9118, -14.2538, -16.3599, -17.9886, -18.5976, -19.6528, -20.093,
            -20.2934, -18.0733, -19.0462, -19.1111, -17.9005, -17.2016, -17.1983, -16.081,
            -16.0482, -17.1623, -16.5501, -17.0086, -18.8805, -17.6394, -16.537, -15.884, -15.723,
            -12.7618, -12.3903, -10.148, -9.0595, -7.5, -5.6345, -6.5275, -5.5606, -6.7993,
            -4.6497, -6.9334, -6.2053, -7.0709, -6.0106, -5.5068, -5.6445, -5.611, -4.9792,
            -5.9233, -4.764, -5.4497, -5.1338, -5.3422, -1.6335, -0.8485, -8.4911, -3.4419, 1.6518,
            6.3276, 0.8836, 8.2716, 13.2435, 18.1301, 11.558, 17.8725, 21.6542, 24.8796, 26.0801,
            24.8416, 23.2574, 21.9559, 22.7819, 22.0778, 21.2041, 20.7853, 18.7519, 21.0206,
            20.5789, 22.5389, 23.6363, 19.4986, 17.2912, 15.3988, 13.7167, 10.7993, 7.4645, 2.9485,
            9.9859, 7.2433, 2.0594, -2.2971, 1.6855, -3.1861, -4.643, -6.504,
        ];
        let expected: &[(i8, &[i32], &[i32])] = &[
            (
                1i8,
                &[
                    25, 24, 23, 16, 14, 21, 12, 17, 18, 15, 13, 10, 11, 27, 20, 22, 26, 19, 7, 9,
                    3, 4, 8, 6, 5, 2, 28, 30, 1, 29, 54, 0, 31, 55, 32, 51, 52, 53, 49, 45, 43, 56,
                    33, 39, 48, 34, 46, 50, 35, 47, 44, 36, 57, 38, 42, 37, 41, 40, 58,
                ],
                &[
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41,
                    42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58,
                ],
            ),
            (
                -1i8,
                &[
                    67, 65, 66, 71, 63, 70, 64, 62, 61, 69, 75, 73, 74, 72, 68, 76, 77, 80, 78, 59,
                    81, 60, 79, 82, 84, 85, 83, 88, 86, 89, 90, 92, 91, 87, 93, 94,
                ],
                &[
                    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78,
                    79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94,
                ],
            ),
            (1i8, &[97, 96], &[96, 97]),
            (-1i8, &[100, 98, 99], &[98, 99, 100]),
            (1i8, &[103, 102, 101], &[101, 102, 103]),
            (-1i8, &[104], &[104]),
            (
                1i8,
                &[110, 109, 108, 113, 112, 122, 107, 111],
                &[107, 108, 109, 110, 111, 112, 113, 122],
            ),
            (
                -1i8,
                &[
                    164, 163, 165, 176, 166, 168, 175, 169, 167, 162, 170, 173, 171, 174, 177, 172,
                    159, 161, 178, 179, 180, 158, 160, 181, 184, 157, 182, 185, 155, 183, 186, 188,
                    154, 156, 151, 150, 187, 189, 153, 190, 136, 146, 144, 148, 149, 147, 141, 134,
                    143, 132, 142, 145, 140, 138, 191, 133, 135, 137, 139, 131, 152, 130, 129, 128,
                    127, 126, 125,
                ],
                &[
                    125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140,
                    141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156,
                    157, 158, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172,
                    173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188,
                    189, 190, 191,
                ],
            ),
        ];
        let mut tb = TimeBlockers::default();
        tb.update(&relative, -18.0, -16.0);
        assert_eq!(tb.list.len(), expected.len());
        for (i, (got, exp)) in tb.list.iter().zip(expected.iter()).enumerate() {
            assert_eq!(got.allowance, exp.0, "block {i} allowance");
            assert_eq!(got.allow_times, exp.1, "block {i} allow_times");
            assert_eq!(
                got.allow_times_serial, exp.2,
                "block {i} allow_times_serial"
            );
        }
        // 13 middle-band offsets (all strictly -18 < Relative < -16) belong to
        // no block at all -> NO_BLOCK (Allowance = 0).
        let skipped = [
            95, 105, 106, 114, 115, 116, 117, 118, 119, 120, 121, 123, 124,
        ];
        for off in skipped {
            assert!(
                relative[off] > -18.0 && relative[off] < -16.0,
                "offset {off} not middle band"
            );
            assert!(tb.get_by_time_offset(off as i32).is_none());
            assert_eq!(tb.get_allowance(off as i32, 9999, 9999), DISALLOW);
        }
        // Non-contiguous serial union across a middle-band gap (block 6).
        assert!(tb.list[6].allow_times_serial.ends_with(&[113, 122]));
    }

    // Derived real-data golden vectors from a Finnish correspondent's stock
    // LevelDB (Finland, FI area, firmware 2.36.8; snapshot 2026-12-10 on 2.36.8 —
    // "Finnish correspondent, FI, firmware 2.36.8"). Raw DB exports are not
    // committed. Persisted `st_price_track` had TemplateType `"Non-PV"` and
    // RelativePrice C1/C2/C3/S1/S2 = 35/35/0/40/40; `buy_addi_cond_timeblocks_v2`
    // had 15 blocks (148 charge slots, 34 discharge slots, 10 skipped in the
    // inclusive middle band [35, 40]). Expected tables below are verbatim
    // persisted outputs (ranked `allow_times` and sorted `allow_times_serial`).
    #[test]
    fn real_fi_192_slot_blocks_match_timeblockers_update() {
        let relative: [f64; 192] = [
            -35.6073, -41.9043, -44.3825, -52.5737, -44.2761, -46.3800, -51.8998, -57.1966,
            -44.9126, -49.9384, -55.5711, -58.6048, -50.9257, -52.6695, -53.5252, -54.5563,
            -53.9020, -53.9020, -51.6090, -51.9965, -54.2767, -53.9020, -52.0930, -50.2360,
            -53.9020, -47.1044, -39.0258, -33.2734, -40.5857, -34.5623, -27.3848, -18.4859,
            -32.5651, -32.5651, -32.5651, -32.5651, -30.6583, -32.5651, -32.5651, -32.5651,
            -32.5651, -34.5623, -36.8725, -38.0109, -33.3911, -33.5087, -33.9780, -35.6073,
            -40.9170, -41.5763, -40.5857, -38.1241, -51.8664, -48.3626, -48.9310, -47.5435,
            -49.0118, -47.7080, -47.4611, -43.6693, -41.7562, -38.0000, -35.7948, -23.4964,
            -42.9781, -34.6768, -29.9144, -29.1376, -43.6693, -43.6693, -42.2818, -40.0736,
            -43.6693, -43.6693, -43.6693, -37.8178, -43.6693, -43.6693, -43.6693, -29.8175,
            -43.6693, -40.0736, -27.9652, -27.3758, -28.5525, -34.6768, -35.0506, -40.3411,
            -34.3019, -40.7854, -34.6768, -32.4113, -25.0978, -33.5489, -40.3411, -41.3161,
            -25.5955, -30.8798, -37.3611, -42.2818, -11.6576, -19.0285, -21.7808, -28.4547,
            -16.3495, -25.2971, -28.4547, -28.2591, -19.8473, -24.6987, -29.7205, -30.3013,
            -26.8831, -25.8935, -26.9818, -25.3966, -28.3569, -29.3322, -25.2971, -15.4164,
            -11.6576, -2.8811, 12.8954, 14.1485, 13.9399, 26.3706, 36.4251, 46.6174, 38.0741,
            45.8647, 53.3902, 53.3902, 18.8043, 51.3838, 53.3141, 53.3902, 24.3802, 29.7995,
            53.3902, 53.3902, 15.6047, 25.7758, 40.5914, 53.3902, 36.7015, 44.2541, 52.4714,
            53.3902, 36.5173, 39.8782, 39.8782, 42.0906, 38.7993, 41.0347, 42.9620, 45.3593,
            30.8619, 44.1685, 44.8509, 45.0207, 32.9637, 34.8465, 42.8752, 53.1617, 31.2464,
            43.4810, 46.3672, 48.0207, 44.4250, 46.3672, 53.3141, 53.3141, 48.8350, 45.3593,
            37.1609, 42.7014, 35.7775, 41.7399, 33.5313, 16.8475, 38.6184, 19.6239, 11.3232,
            2.5425, -2.6686, 0.3092, 3.4990, 6.9992, -11.0276, -18.0013, -33.1707, -35.2370,
        ];
        let expected: &[(i8, &[i32], &[i32])] = &[
            (
                1i8,
                &[
                    11, 7, 10, 15, 20, 16, 17, 21, 24, 14, 13, 3, 22, 19, 6, 52, 18, 12, 23, 9, 56,
                    54, 53, 57, 55, 58, 25, 5, 8, 2, 4, 59, 68, 69, 72, 73, 74, 76, 77, 78, 80, 64,
                    70, 99, 1, 60, 49, 95, 48, 89, 28, 50, 87, 94, 71, 81, 26, 51, 43, 61, 75, 98,
                    42, 62, 0, 47, 86, 65, 85, 90, 29, 41, 88, 46, 93, 45, 44, 27, 32, 33, 34, 35,
                    37, 38, 39, 40, 91, 97, 36, 111, 66, 79, 110, 117, 67, 84, 103, 106, 116, 107,
                    82, 30, 83, 114, 112, 113, 96, 115, 105, 118, 92, 109, 63, 102, 108, 101, 31,
                    104, 119, 100, 120, 121, 122, 124, 123, 125,
                ],
                &[
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41,
                    42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61,
                    62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81,
                    82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100,
                    101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116,
                    117, 118, 119, 120, 121, 122, 123, 124, 125,
                ],
            ),
            (-1i8, &[130, 131, 127, 129], &[127, 129, 130, 131]),
            (1i8, &[132], &[132]),
            (-1i8, &[135, 134, 133], &[133, 134, 135]),
            (1i8, &[136, 137], &[136, 137]),
            (-1i8, &[138, 139], &[138, 139]),
            (1i8, &[140, 141], &[140, 141]),
            (
                -1i8,
                &[143, 147, 146, 155, 145, 154, 151, 153, 142],
                &[142, 143, 145, 146, 147, 151, 153, 154, 155],
            ),
            (1i8, &[156], &[156]),
            (-1i8, &[159, 158, 157], &[157, 158, 159]),
            (1i8, &[160, 161], &[160, 161]),
            (-1i8, &[163, 162], &[162, 163]),
            (1i8, &[164], &[164]),
            (
                -1i8,
                &[170, 171, 172, 167, 166, 169, 173, 168, 165, 175, 177],
                &[165, 166, 167, 168, 169, 170, 171, 172, 173, 175, 177],
            ),
            (
                1i8,
                &[
                    191, 190, 189, 188, 184, 185, 183, 186, 187, 182, 179, 181, 178,
                ],
                &[
                    178, 179, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191,
                ],
            ),
        ];
        let mut tb = TimeBlockers::default();
        tb.update(&relative, 35.0, 40.0);
        assert_eq!(tb.list.len(), expected.len());
        for (i, (exp_ty, exp_times, exp_serial)) in expected.iter().enumerate() {
            assert_eq!(tb.list[i].allowance, *exp_ty, "block {i} allowance");
            assert_eq!(&tb.list[i].allow_times, exp_times, "block {i} allow_times");
            assert_eq!(
                &tb.list[i].allow_times_serial, exp_serial,
                "block {i} allow_times_serial"
            );
        }
        let charge_cnt: usize = expected
            .iter()
            .filter(|(t, _, _)| *t == 1)
            .map(|(_, _, s)| s.len())
            .sum();
        let dis_cnt: usize = expected
            .iter()
            .filter(|(t, _, _)| *t == -1)
            .map(|(_, _, s)| s.len())
            .sum();
        assert_eq!((charge_cnt, dis_cnt), (148, 34));
        // Consistent threshold intervals from membership:
        // C2 in (34.8465, 35.7775] (35 inside), S1 in [39.8782, 40.5914) (40 inside).
    }

    // Budget vectors below are from that same correspondent unit's older
    // pre-2.34.15 app log section (not the 2.35.7 Dec 5 snapshot above).
    #[test]
    fn real_budget_log_vectors_match_energy_duration_allow_times() {
        // (is_charge, delta_soc, full_energy_wh, power_w, logged_hours_2dp, allow_times_counts, multiplicity)
        let cases: &[(bool, i32, i32, f64, &str, i32, usize)] = &[
            (false, 11i32, 15808i32, 1263.2f64, "1.38", 6i32, 1458usize),
            (false, 31i32, 15808i32, 301.92f64, "16.23", 65i32, 352usize),
            (false, 12i32, 15808i32, 1263.2f64, "1.50", 7i32, 330usize),
            (false, 32i32, 15808i32, 351.65f64, "14.39", 58i32, 325usize),
            (false, 33i32, 15808i32, 395.53f64, "13.19", 53i32, 276usize),
            (false, 33i32, 15808i32, 351.65f64, "14.83", 60i32, 155usize),
            (false, 13i32, 15808i32, 1263.2f64, "1.63", 7i32, 135usize),
            (false, 34i32, 16112i32, 395.53f64, "13.85", 56i32, 117usize),
            (false, 34i32, 15808i32, 395.53f64, "13.59", 55i32, 87usize),
            (false, 13i32, 15808i32, 1291.04f64, "1.59", 7i32, 59usize),
            (false, 32i32, 15808i32, 301.92f64, "16.75", 68i32, 58usize),
            (true, 67i32, 16416i32, 10800.0f64, "1.02", 5i32, 51usize),
            (true, 62i32, 16416i32, 10800.0f64, "0.94", 4i32, 51usize),
            (true, 61i32, 16416i32, 10800.0f64, "0.93", 4i32, 49usize),
            (true, 54i32, 16416i32, 10800.0f64, "0.82", 4i32, 49usize),
            (true, 56i32, 16416i32, 10800.0f64, "0.85", 4i32, 48usize),
            (true, 55i32, 16416i32, 10800.0f64, "0.84", 4i32, 48usize),
            (true, 71i32, 15808i32, 10800.0f64, "1.04", 5i32, 47usize),
            (false, 30i32, 15808i32, 301.92f64, "15.71", 63i32, 46usize),
            (true, 68i32, 16416i32, 10800.0f64, "1.03", 5i32, 45usize),
            (true, 69i32, 16416i32, 10800.0f64, "1.05", 5i32, 42usize),
            (true, 60i32, 16416i32, 10800.0f64, "0.91", 4i32, 42usize),
            (true, 63i32, 16416i32, 10800.0f64, "0.96", 4i32, 40usize),
            (true, 53i32, 16416i32, 10800.0f64, "0.81", 4i32, 40usize),
            (true, 50i32, 16416i32, 10800.0f64, "0.76", 4i32, 40usize),
            (true, 52i32, 16416i32, 10800.0f64, "0.79", 4i32, 39usize),
            (true, 66i32, 16416i32, 10800.0f64, "1.00", 5i32, 37usize),
            (true, 59i32, 16416i32, 10800.0f64, "0.90", 4i32, 37usize),
            (true, 57i32, 16416i32, 10800.0f64, "0.87", 4i32, 37usize),
            (true, 51i32, 16416i32, 10800.0f64, "0.78", 4i32, 37usize),
            (true, 49i32, 16416i32, 10800.0f64, "0.74", 3i32, 37usize),
            (true, 65i32, 16416i32, 10800.0f64, "0.99", 4i32, 36usize),
            (true, 64i32, 16416i32, 10800.0f64, "0.97", 4i32, 36usize),
            (true, 58i32, 16416i32, 10800.0f64, "0.88", 4i32, 36usize),
            (true, 48i32, 16416i32, 10800.0f64, "0.73", 3i32, 26usize),
            (true, 70i32, 16416i32, 10800.0f64, "1.06", 5i32, 23usize),
            (true, 70i32, 16112i32, 10800.0f64, "1.04", 5i32, 17usize),
            (true, 71i32, 16112i32, 10800.0f64, "1.06", 5i32, 16usize),
            (true, 49i32, 15808i32, 10800.0f64, "0.72", 3i32, 13usize),
            (true, 50i32, 15808i32, 10800.0f64, "0.73", 3i32, 12usize),
        ];
        let mut total_lines = 0usize;
        for &(is_charge, ds, fe, pw, hrs_s, a_log, n) in cases {
            let (threshold, soc) = if is_charge {
                (ds as f64, 0.0)
            } else {
                (0.0, ds as f64)
            };
            let a = calc_energy_allow_times(
                is_charge,
                threshold,
                pw,
                soc,
                fe as f64,
                100.0,
                900_000_000_000,
            );
            assert_eq!(
                a, a_log,
                "allowTimesCounts mismatch for {is_charge} ds={ds} fe={fe} pw={pw}"
            );
            let delta_soc = if is_charge {
                threshold - soc
            } else {
                soc - threshold
            };
            let energy_wh = delta_soc.min(100.0) * fe as f64 / 100.0;
            let hours = if delta_soc > 0.0 && pw > 0.0 {
                energy_wh / pw
            } else {
                0.0
            };
            assert_eq!(format!("{:.2}", hours), hrs_s, "logged hours mismatch");
            total_lines += n;
        }
        assert_eq!(total_lines, 4_429);
    }
}
