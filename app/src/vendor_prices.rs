// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Local price-derived quantities for the "Vendor" on-battery planner.
//
// Cloud `Relative` (`percent`, `prices_data_v6`) is empirically and exactly
// `round4(100 * tanh(userPrice / M - 1))` where `userPrice` is `Absolute`
// (spot * FX in currency/kWh) and `M` is a reference mean price on the server.
// Because `tanh(p/M - 1)` is scale-invariant, the local planner computes
// `100 * tanh(spot_local / M_local - 1)` directly from local spot prices and a
// local reference mean `M_local`, with zero cloud inputs.

#![allow(dead_code)]

use std::cmp::Ordering;

/// Exact functional form of `Relative` (`percent`): `100 * tanh(p / m - 1)`.
/// Returns `0.0` if `m` is non-positive or inputs are non-finite (neutral band).
pub fn relative_percent(price: f64, m: f64) -> f64 {
    if !price.is_finite() || !m.is_finite() || m <= 0.0 {
        return 0.0;
    }
    100.0 * (price / m - 1.0).tanh()
}

/// Stock local time offset from local midnight:
/// `hour * slice_per_hour + minute / int(tu.Minutes())`
/// (integer division of non-negative minute by positive minutes per slot).
pub fn time_unit_offset(hour: i64, minute: i64, slice_per_hour: i64, slot_secs: i64) -> i64 {
    let minutes_per_slot = (slot_secs / 60).max(1);
    hour * slice_per_hour + minute / minutes_per_slot
}

/// Mean over `[start, end)` on the `slot_secs` lattice only when every slot
/// is present and finite in `spot` (sorted by timestamp). Returns `None` on
/// any gap instead of substituting a different window's mean. Zero and
/// negative spot prices are valid observations.
pub fn complete_window_mean(
    spot: &[(i64, f64)],
    start: i64,
    end: i64,
    slot_secs: i64,
) -> Option<f64> {
    if slot_secs <= 0 || end <= start {
        return None;
    }
    let mut sum = 0.0;
    let mut n = 0usize;
    let mut t = start;
    while t < end {
        let i = spot.binary_search_by_key(&t, |s| s.0).ok()?;
        let p = spot[i].1;
        if !p.is_finite() {
            return None;
        }
        sum += p;
        n += 1;
        t = t.saturating_add(slot_secs);
    }
    if n > 0 {
        Some(sum / n as f64)
    } else {
        None
    }
}

/// Mean local spot over `[yesterday 13:30 local, today 24:00 local)` — the phone
/// planner's segment-1 reference window. On the persisted `2026-11-25` snapshot
/// this local mean gives `Relative_local` with `RMSE ≈ 0.11` percentage points
/// against cloud `percent` (and `corr ≈ 1.0`). Falls back to today's 24 h spot
/// mean if the wider window has gaps; returns `None` if no prices at all.
/// Callers wanting pure-spot means without fallback should call
/// `complete_window_mean` first.
pub fn local_reference_mean(
    spot: &[(i64, f64)],
    m_today: i64,
    m_tomorrow: i64,
    slot_secs: i64,
    local_offset_at: impl Fn(i64) -> i64,
) -> Option<f64> {
    if slot_secs <= 0 {
        return None;
    }
    // Local wall-clock 13:30 yesterday converted back to an absolute UNIX
    // timestamp. `m_today` is the absolute timestamp of local midnight; adding
    // the local offset yields a naive wall-clock timestamp, then subtracting
    // the offset at the target instant converts the civil time back to UTC
    // (iterated once for DST transition days, matching the phone planner).
    let naive_today = m_today + local_offset_at(m_today);
    let t1330_wall = (naive_today - 86_400) + 13 * 3600 + 30 * 60;
    let t1330 = t1330_wall - local_offset_at(t1330_wall);
    let t1330 = t1330_wall - local_offset_at(t1330);
    let day_secs = m_tomorrow - m_today;

    let mean_range = |start: i64, end: i64| -> (f64, usize, usize) {
        let mut sum = 0.0;
        let mut n = 0usize;
        let mut expected = 0usize;
        let mut t = start;
        while t < end {
            expected += 1;
            if let Ok(i) = spot.binary_search_by_key(&t, |s| s.0) {
                let p = spot[i].1;
                if p.is_finite() {
                    sum += p;
                    n += 1;
                }
            }
            t += slot_secs;
        }
        (sum, n, expected)
    };

    if day_secs >= 23 * 3600 {
        let (sum, n, exp) = mean_range(t1330, m_tomorrow);
        if n == exp && n > 0 {
            return Some(sum / n as f64);
        }
    }
    let (sum, n, _) = mean_range(m_today, m_tomorrow);
    if n > 0 {
        Some(sum / n as f64)
    } else {
        None
    }
}

/// Build local `Relative` (`percent`) for each `(start_unix, spot_price)` entry
/// given a reference mean `m_ref` (same units as `spot`).
pub fn relative_series(spot: &[(i64, f64)], m_ref: f64) -> Vec<(i64, f64)> {
    let mut out: Vec<(i64, f64)> = spot
        .iter()
        .filter(|(_, p)| p.is_finite())
        .map(|(t, p)| (*t, relative_percent(*p, m_ref)))
        .collect();
    out.sort_by_key(|s| s.0);
    out.dedup_by_key(|s| s.0);
    out
}

/// Look up a value in a sorted `(timestamp, value)` series, tolerating coarser
/// slots (up to 1 h spacing) that cover `ts`.
pub fn lookup_at(series: &[(i64, f64)], ts: i64) -> Option<f64> {
    if series.is_empty() {
        return None;
    }
    if let Ok(i) = series.binary_search_by_key(&ts, |s| s.0) {
        return Some(series[i].1);
    }
    let i = series.partition_point(|s| s.0 < ts);
    if i == 0 {
        return None;
    }
    let (s0, v0) = series[i - 1];
    let next_s = series.get(i).map(|s| s.0).unwrap_or(s0 + 3600);
    if ts < next_s && next_s - s0 <= 3600 {
        Some(v0)
    } else {
        None
    }
}

/// Stable price-rank comparison matching Go `sort.SliceStable` `<` float order.
pub fn go_f64_cmp(a: f64, b: f64) -> Ordering {
    if a < b {
        Ordering::Less
    } else if b < a {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_percent_is_exact_scaled_tanh_and_scale_invariant() {
        let m = 3.052732369235_f64;
        for &p in &[0.0, 0.5, 1.0, 2.2802, m, 4.1685, 10.0] {
            let expected = 100.0 * (p / m - 1.0).tanh();
            assert!((relative_percent(p, m) - expected).abs() < 1e-12);
            // Relative depends only on the price/reference ratio.
            assert!((relative_percent(p * 11.2326, m * 11.2326) - expected).abs() < 1e-9);
        }
        assert_eq!(relative_percent(1.0, 1.0), 0.0);
        assert!(relative_percent(2.0, 1.0) > 70.0);
        assert!((relative_percent(0.5, 1.0) - 100.0 * (-0.5_f64).tanh()).abs() < 1e-9);
        // Invalid/non-positive reference falls back to the neutral band.
        assert_eq!(relative_percent(1.0, 0.0), 0.0);
        assert_eq!(relative_percent(f64::NAN, 1.0), 0.0);
    }

    #[test]
    fn optional_offline_relative_fixture_matches_formula_when_provided() {
        let Ok(path) = std::env::var("LCE_VENDOR_RELATIVE_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read relative fixture");
        assert_eq!(&data[0..4], b"RPN1");
        let n = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        let m_true = 3.052732369235_f64;
        for i in 0..n {
            let off = 8 + 16 * i;
            let ab = f64::from_le_bytes(data[off..off + 8].try_into().unwrap());
            let rel = f64::from_le_bytes(data[off + 8..off + 16].try_into().unwrap());
            let pred = (relative_percent(ab, m_true) * 10_000.0).round() / 10_000.0;
            assert!(
                (pred - rel).abs() < 1e-9,
                "slot {i}: pred {pred} != stored rel {rel}"
            );
        }
    }

    #[test]
    fn local_reference_mean_uses_local_1330_to_midnight_window() {
        // Fixed UTC+1; build 15-min spot values equal to local hour-of-day so
        // the expected mean of [yesterday 13:30 local, today 24:00 local) is
        // directly computable (10.5 yesterday hours + 24 today hours).
        let off = 3600i64;
        let ts0 = 1_700_000_000i64;
        let day = (ts0 + off).div_euclid(86_400);
        let m_today = day * 86_400 - off;
        let m_tomorrow = m_today + 86_400;
        let mut spot = Vec::new();
        let t_start = m_today - 86_400;
        let mut t = t_start;
        let mut sum = 0.0;
        let mut n = 0usize;
        while t < m_tomorrow {
            // value = local hour + minute/60 (>=0)
            let local = t + off;
            let hour = (local.rem_euclid(86_400)) as f64 / 3600.0;
            spot.push((t, hour));
            if t >= t_start + 13 * 3600 + 1800 {
                sum += hour;
                n += 1;
            }
            t += 900;
        }
        let got = local_reference_mean(&spot, m_today, m_tomorrow, 900, |_| off).unwrap();
        assert!((got - sum / n as f64).abs() < 1e-9);
    }

    #[test]
    fn complete_window_mean_requires_every_slot_and_allows_negative_prices() {
        let start = 1_700_000_000i64;
        let end = start + 4 * 900;
        let spot = vec![
            (start, -20.0),
            (start + 900, 0.0),
            (start + 1800, 30.0),
            (start + 2700, 40.0),
        ];
        let got = complete_window_mean(&spot, start, end, 900).unwrap();
        assert!((got - 12.5).abs() < 1e-12);
        // Any missing quarter returns None (no partial/today-mean substitution).
        let gapped = vec![(start, -20.0), (start + 1800, 30.0), (start + 2700, 40.0)];
        assert_eq!(complete_window_mean(&gapped, start, end, 900), None);
        assert_eq!(complete_window_mean(&spot, start, end, 0), None);
        assert_eq!(complete_window_mean(&spot, end, start, 900), None);
    }

    #[test]
    fn time_unit_offset_matches_stock_examples() {
        // 15-min slots: SlicePerHour=4, slot_secs=900.
        assert_eq!(time_unit_offset(0, 0, 4, 900), 0);
        assert_eq!(time_unit_offset(13, 30, 4, 900), 54);
        assert_eq!(time_unit_offset(23, 45, 4, 900), 95);
        // Non-divisor slot length 7m, SlicePerHour=3: hour*3 + minute/7 (B1 cross-check 01:13 -> 4):
        assert_eq!(time_unit_offset(1, 13, 3, 7 * 60), 4);
    }

    // Real cloud `prices_data_v6` Relative check on Dec 5 2026
    // (`tredjepartsväxelriktare, SE4, firmware 2.35.7`). The segment boundary is
    // slot k = 59 (14:45 local), not 13:30 (slot 54): M2 is exact mean(A[59:192])
    // and M1 is midpoint of the rounding-consistent interval from slots 0..58.
    // Raw prices DB is not committed; only selected derived (index, Absolute,
    // Relative) samples are embedded here.
    #[test]
    fn real_dec5_relative_uses_tanh_with_1445_split_not_1330() {
        const M1: f64 = 3.901223672273;
        const M2: f64 = 2.967478947368;
        let samples: &[(usize, f64, f64)] = &[
            (0usize, 2.8458f64, -26.4124f64),
            (1usize, 2.7904f64, -27.7284f64),
            (12usize, 2.6239f64, -31.6197f64),
            (27usize, 2.6854f64, -30.1939f64),
            (54usize, 2.8432f64, -26.4744f64),
            (57usize, 3.0181f64, -22.2582f64),
            (58usize, 3.13f64, -19.5152f64),
            (59usize, 3.2211f64, 8.5259f64),
            (60usize, 3.2054f64, 8.0005f64),
            (65usize, 3.3986f64, 14.4268f64),
            (66usize, 3.3928f64, 14.2354f64),
            (95usize, 2.4715f64, -16.5599f64),
            (96usize, 2.2928f64, -22.3519f64),
            (120usize, 2.4718f64, -16.5501f64),
            (150usize, 2.919f64, -1.6335f64),
            (180usize, 3.3771f64, 13.7167f64),
            (190usize, 2.8296f64, -4.643f64),
            (191usize, 2.7742f64, -6.504f64),
        ];
        for &(i, abs_price, expected_rel) in samples {
            let m = if i < 59 { M1 } else { M2 };
            let got = relative_percent(abs_price, m);
            assert!(
                (got - expected_rel).abs() < 0.00005,
                "slot {i}: got {got}, expected {expected_rel}"
            );
        }
        // Adjacent slots around the 14:45 split: using 13:30 boundary M1 for slot 59
        // or M2 for slot 58 moves Relative by tens of percentage points.
        let a58 = samples.iter().find(|s| s.0 == 58).unwrap().1;
        let a59 = samples.iter().find(|s| s.0 == 59).unwrap().1;
        assert!((relative_percent(a58, M1) - relative_percent(a58, M2)).abs() > 10.0);
        assert!((relative_percent(a59, M1) - relative_percent(a59, M2)).abs() > 10.0);
    }
}
