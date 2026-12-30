// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Local translation of the stock `utils/hysteresis.HysteresisCtrl[int8]`
// (`Update`, `IsLowerThan`, `IsHigherThan`, `IsLowerThanOrEqual`,
// `IsHigherThanOrEqual`, plus the `addThresholdIfNeed` / `checkThresholdArea`
// helpers). Pure, deterministic state machine keeping one hysteresis area per
// `(threshold value, margin, mode)` key exactly like the firmware's Go map.
//
// Machine-verified offline against the real ELF machine code executed in
// Unicorn; the optional local fixture path is supplied via
// `LCE_VENDOR_HYSTERESIS_FIXTURE` (no fixture binary is checked in).

#![allow(dead_code)] // complete surface retained for planner & tests

use std::collections::BTreeMap;

/// Threshold key is `(Value, Delta)` packed as two `i8`s; the firmware map key
/// is a 3-byte struct whose third byte is the caller's `mode` tag (`0` for the
/// `...OrEqual` comparisons, `1` for `IsLowerThan`, `2` for `IsHigherThan`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AreaKey {
    value: i8,
    delta: i8,
    mode: u8,
}

/// `ThresholdArea` (three bytes in memory: `checked`, `involve`, `exclude`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    checked: bool,
    involve: i8,
    exclude: i8,
}

/// Exact `Threshold.High()`: `if Delta > 0 { Value + Delta } else { Value }`
/// with 8-bit wrapping.
pub fn threshold_high(value: i8, delta: i8) -> i8 {
    if delta > 0 {
        value.wrapping_add(delta)
    } else {
        value
    }
}

/// Exact `Threshold.Low()`: `if Delta < 0 { Value + Delta } else { Value }`
/// with 8-bit wrapping.
pub fn threshold_low(value: i8, delta: i8) -> i8 {
    if delta < 0 {
        value.wrapping_add(delta)
    } else {
        value
    }
}

/// Exact `checkThresholdArea` (`0xc09bbc`) for `int8`.
fn check_area_model(
    v: i8,
    checked: bool,
    involve: i8,
    exclude: i8,
    thv: i8,
    thd: i8,
    prev: i8,
) -> Area {
    let high = threshold_high(thv, thd);
    let low = threshold_low(thv, thd);
    if checked {
        let new_exclude = if high < v {
            low
        } else if v >= low {
            exclude
        } else {
            high
        };
        let new_involve = if high > v {
            if v > low {
                involve
            } else {
                high
            }
        } else {
            low
        };
        Area {
            checked: true,
            involve: new_involve,
            exclude: new_exclude,
        }
    } else {
        // `new_exclude` (r5 in the disassembly):
        let new_exclude = if v > high {
            low
        } else if low > v || prev < v {
            high
        } else {
            low
        };
        // `new_involve` (r0 in the disassembly):
        let new_involve = if v >= high {
            low
        } else if v <= low {
            high
        } else if prev >= v {
            low
        } else {
            high
        };
        Area {
            checked: true,
            involve: new_involve,
            exclude: new_exclude,
        }
    }
}

/// `HysteresisCtrl[int8]` instance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HysteresisCtrl {
    value: i8,
    areas: BTreeMap<AreaKey, Area>,
}

impl HysteresisCtrl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn value(&self) -> i8 {
        self.value
    }

    /// `addThresholdIfNeed`: returns the existing area or inserts one with the
    /// `checked = false` initial state chosen from the current value.
    fn add_threshold(&mut self, thv: i8, thd: i8, mode: u8) -> Area {
        let key = AreaKey {
            value: thv,
            delta: thd,
            mode,
        };
        if let Some(area) = self.areas.get(&key) {
            return *area;
        }
        let high = threshold_high(thv, thd);
        let low = threshold_low(thv, thd);
        let init = if self.value >= high { low } else { high };
        let area = Area {
            checked: false,
            involve: init,
            exclude: init,
        };
        self.areas.insert(key, area);
        area
    }

    /// Exact `(*HysteresisCtrl[int8]).Update` (`0xc0a0e8`).
    pub fn update(&mut self, v: i8) {
        let prev = self.value;
        // Iterate over keys; map mutation preserves keys, values only updated.
        let keys: Vec<AreaKey> = self.areas.keys().copied().collect();
        for key in keys {
            let area = self.areas[&key];
            let next = check_area_model(
                v,
                area.checked,
                area.involve,
                area.exclude,
                key.value,
                key.delta,
                prev,
            );
            self.areas.insert(key, next);
        }
        self.value = v;
    }

    /// `IsLowerThan(target Threshold)` (`0xc0a040`), area mode `1`.
    pub fn is_lower_than(&mut self, thv: i8, thd: i8) -> bool {
        let area = self.add_threshold(thv, thd, 1);
        let high = threshold_high(thv, thd);
        if area.exclude == high {
            self.value <= area.exclude
        } else {
            self.value < area.exclude
        }
    }

    /// `IsHigherThan(target Threshold)` (`0xc0a094`), area mode `2`.
    pub fn is_higher_than(&mut self, thv: i8, thd: i8) -> bool {
        let area = self.add_threshold(thv, thd, 2);
        let low = threshold_low(thv, thd);
        if area.exclude == low {
            self.value >= area.exclude
        } else {
            self.value > area.exclude
        }
    }

    /// `IsLowerThanOrEqual(target Threshold)` (`0xc09f98`), area mode `0`.
    pub fn is_lower_than_or_equal(&mut self, thv: i8, thd: i8) -> bool {
        let area = self.add_threshold(thv, thd, 0);
        area.involve >= self.value
    }

    /// `IsHigherThanOrEqual(target Threshold)` (`0xc09fec`), area mode `0`
    /// (shares the `...OrEqual(..., mode 0)` map slot with `is_lower_than_or_equal`,
    /// matching the firmware).
    pub fn is_higher_than_or_equal(&mut self, thv: i8, thd: i8) -> bool {
        let area = self.add_threshold(thv, thd, 0);
        area.involve <= self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_ctrl_update_and_bounds() {
        assert_eq!(threshold_low(10, 3), 10);
        assert_eq!(threshold_high(10, 3), 13);
        assert_eq!(threshold_low(10, -3), 7);
        assert_eq!(threshold_high(10, -3), 10);

        let mut h = HysteresisCtrl::new();
        assert_eq!(h.value(), 0);
        h.update(50);
        assert_eq!(h.value(), 50);
        assert!(h.is_lower_than(100, 3));
        assert!(!h.is_lower_than(10, 3));
        assert!(h.is_higher_than(20, 3));
        assert!(!h.is_higher_than(80, 3));
        let mut le = HysteresisCtrl::new();
        le.update(50);
        assert!(le.is_lower_than_or_equal(50, 3));
        let mut ge = HysteresisCtrl::new();
        ge.update(60);
        assert!(ge.is_higher_than_or_equal(50, 3));

        // Hysteresis memory keeps the state through a small move inside the
        // threshold band until the area boundary is crossed.
        let mut g = HysteresisCtrl::new();
        g.update(80);
        assert!(g.is_higher_than(20, 3));
        g.update(21);
        assert!(g.is_higher_than(20, 3));
        g.update(18);
        assert!(!g.is_higher_than(20, 3));
    }

    #[test]
    fn optional_offline_hysteresis_fixture_matches_elf_when_provided() {
        let Ok(path) = std::env::var("LCE_VENDOR_HYSTERESIS_FIXTURE") else {
            return;
        };
        let data = std::fs::read(path).expect("read hysteresis fixture");
        assert_eq!(&data[0..4], b"HYST");
        let nseq = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        let nops = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        assert_eq!(nseq, 3000);
        assert_eq!(nops, 143_159);
        let body = &data[12..];
        let mut pos = 0usize;
        let mut tags = [0usize; 5];
        let mut updates = 0usize;
        let mut queries = 0usize;
        for s in 0..nseq {
            let len = u16::from_le_bytes(body[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            let mut h = HysteresisCtrl::new();
            for op_i in 0..len {
                let tag = body[pos];
                let a = body[pos + 1] as i8;
                let b = body[pos + 2] as i8;
                let exp = body[pos + 3] != 0;
                pos += 4;
                assert!(tag <= 4, "bad tag {tag}");
                tags[tag as usize] += 1;
                match tag {
                    0 => {
                        h.update(a);
                        assert_eq!(h.value(), a, "seq {s} op {op_i}: Update value");
                        assert!(exp, "seq {s} op {op_i}: update expected marker");
                        updates += 1;
                    }
                    1 => {
                        assert_eq!(
                            h.is_lower_than(a, b),
                            exp,
                            "seq {s} op {op_i}: islower({a},{b})"
                        );
                        queries += 1;
                    }
                    2 => {
                        assert_eq!(
                            h.is_higher_than(a, b),
                            exp,
                            "seq {s} op {op_i}: ishigher({a},{b})"
                        );
                        queries += 1;
                    }
                    3 => {
                        assert_eq!(
                            h.is_lower_than_or_equal(a, b),
                            exp,
                            "seq {s} op {op_i}: islowereq({a},{b})"
                        );
                        queries += 1;
                    }
                    4 => {
                        assert_eq!(
                            h.is_higher_than_or_equal(a, b),
                            exp,
                            "seq {s} op {op_i}: ishighereq({a},{b})"
                        );
                        queries += 1;
                    }
                    _ => unreachable!(),
                }
            }
        }
        assert_eq!(pos, body.len());
        assert!(tags.iter().all(|&n| n > 0), "coverage gaps: {tags:?}");
        assert_eq!(updates + queries, nops);
        println!(
            "verified {nseq} ELF HysteresisCtrl sequences ({updates} updates, {queries} queries)"
        );
    }
}
