// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Metrics uplink payloads for the vendor_cloud leg (`submit-v2`).
//
// The official phone app's charts and the vendor's "online / eligible for
// grid rewards" verdict are built server-side from `/bmt/stats/*`, which the
// cloud fills from the gateway's periodic metrics upload:
//
//   POST https://dp.emaldo.com/bmt/metrics/auth/submit-v2/<APP_ID>
//   (gm=2 form envelope — same wire shape as the other vendor REST calls;
//    the module binary v2.36.8 builds this with `jsonUnEncryptedPoster` only
//    for the unrelated report endpoint, while `NewBHData` — which owns
//    `AuthMetricsSubmitV2` — uses the gm=2 `urlEncodedPoster`. The earlier
//    Status-0 probes were missing the `/<APP_ID>` path suffix.)
//
// The request body is `bhsdk.MetricsSubmitV2Req`:
//   {"id": device, "model": model, "data": [MetricsItemV2...], "fce": uint32}
//
// The `MetricsItemV2` layout below was recovered from the v2.36.8 firmware
// (`scripts/gotypes.py`-style type-metadata dump; the field set and array
// sizes are unchanged from v2.35.3 except for the added `eec` slice):
//
//   t int64, b [][3]uint16, bid []string, brt [11]int16, fm [15]int16,
//   m [15]int16, mm [23]int16, ac [16]int64, is [4]int64, cl [10]int64,
//   gf float32, bct uint16, bh uint16, p float64, sp uint32,
//   eec []string, pm [2]int, v int64
//
// Slot meaning, verified against the v2.36.8 builder
// `internal/collector.(*DataFactory).Item` and live marker submissions read
// back through `/bmt/stats/*` as the phone session:
//
//   * `t` is Unix seconds; the cloud buckets samples into 5-minute averages.
//   * `fm` is `iostate.Powers.Filtered` (15 int16) and `m` its unfiltered
//     twin. Indices 0..10 come from `collector.setPowers`:
//       0 = EV load, 1 = keep-on/backup, 2 = addition (balance residual),
//       3 = battery discharge, 4 = battery charge, 5..7 = MPPT 1..3,
//       8 = SoC %, 9 = grid import, 10 = grid export.
//     Indices 13/14 are `state.InputLIn` / `state.OutputLIn`.
//     Powers are in 100 W units (docs/REGISTERS.md: "Power fields ... are in
//     100 W units; the vendor iostate stores them directly") — the cloud
//     multiplies by 100 when it stores the stats rows in W.
//   * `mm` is the mixed state array. Verified slots used here:
//       1 = B-sensor installed, 2 = limp mode, 5 = battery temperature
//       (0.1 °C, rendered in battery-v2), 7 = FCR state (rendered in
//       mppt-v2; 0 = not participating). The remaining slots are sent as
//       neutral zeroes until their semantics are verified.
//   * `bct` = max pack discharge/cycle count, `bh` = min pack health %
//     (both from the per-pack CAN telemetry).
//   * `gf` = grid frequency Hz.
//   * `b` = per-pack `[mosTemp, cellATemp, cellBTemp]` triple from the
//     vendor `batteries.UsableBattery` struct (three `uint16` deci-Kelvin
//     temperatures). `bid` (barcode/serial) is still omitted: our CAN
//     telemetry has no vendor barcode and inventing ids could create
//     phantom pack records server-side (same rationale as `telemetry.rs`).
//   * `brt` = balance/reserve thresholds from `segments.Segments`
//     (`[S2, S1, C2, C1, plenty, smart, emergency, balanceBottom,
//     balanceTop, peakShavingUPS, peakShavingC]`). We fill the battery
//     reserve thresholds we own (`plenty=98`, `smart=reserve_percent`,
//     `emergency=absolute_min_percent`); vendor price-template/peak-shaving
//     thresholds we do not have stay neutral zero.
//   * `ac`/`is`/`cl`/`pm` (limit-reason/FCR energy counters and parallel
//     mode state) remain neutral zero/empty until their vendor values can
//     be mapped honestly; `p`/`sp` stay neutral; `v` is the constant 301 the
//     vendor builder writes.
//
// Deliberately conservative: only values derived from the driver's own
// telemetry are submitted, unknown arrays are zero, and the whole channel is
// behind `vendor_cloud.metrics` (default off).

use serde::Serialize;

use crate::telemetry::State;

/// Firmware protocol version byte the vendor builder always writes to `v`.
const ITEM_VERSION: i64 = 301;
/// Power fields in `iostate`/`MetricsItemV2` are in 100 W units.
const POWER_UNIT_W: f64 = 100.0;
/// Battery temperatures in `mm[5]` are tenths of a degree Celsius.
const TEMP_DECI_C: f64 = 10.0;

#[derive(Serialize)]
struct MetricsSubmitV2<'a> {
    id: &'a str,
    model: &'a str,
    data: Vec<MetricsItemV2>,
    fce: u32,
}

#[derive(Serialize)]
struct MetricsItemV2 {
    t: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    b: Vec<[u16; 3]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bid: Vec<String>,
    brt: [i16; 11],
    fm: [i16; 15],
    m: [i16; 15],
    mm: [i16; 23],
    ac: [i64; 16],
    is: [i64; 4],
    cl: [i64; 10],
    gf: f32,
    #[serde(skip_serializing_if = "is_zero_u16")]
    bct: u16,
    #[serde(skip_serializing_if = "is_zero_u16")]
    bh: u16,
    #[serde(skip_serializing_if = "is_zero_f64")]
    p: f64,
    #[serde(skip_serializing_if = "is_zero_u32")]
    sp: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    eec: Vec<String>,
    pm: [i32; 2],
    v: i64,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}
fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

/// Convert watts to the vendor's 100 W unit, clamped to the non-negative
/// int16 range the powers arrays carry (charge/discharge are split slots).
fn power_hw(w: f64) -> i16 {
    if !w.is_finite() {
        return 0;
    }
    (w / POWER_UNIT_W).round().clamp(0.0, i16::MAX as f64) as i16
}

/// One metrics item built from the driver's live state.
fn build_item(
    st: &State,
    now_s: i64,
    reserve_percent: f64,
    absolute_min_percent: f64,
) -> MetricsItemV2 {
    // `fm`/`m` powers layout (collector.setPowers + Item extras). Our driver
    // keeps a single reading per channel, so the filtered and original arrays
    // carry the same values.
    let mut powers = [0i16; 15];
    let grid = if st.grid.net_w.is_finite() {
        st.grid.net_w
    } else {
        0.0
    };
    let battery = if st.battery.power_w.is_finite() {
        st.battery.power_w
    } else {
        0.0
    };
    let pv = if st.pv.power_w.is_finite() {
        st.pv.power_w
    } else {
        0.0
    };
    let vehicle = if st.vehicle_w.is_finite() {
        st.vehicle_w
    } else {
        0.0
    };
    let keepon = if st.keepon_w.is_finite() {
        st.keepon_w
    } else {
        0.0
    };
    // "Addition": balance residual PV + Grid − Battery − Vehicle − KeepOn.
    let addition = (pv + grid - battery - vehicle - keepon).max(0.0);
    powers[0] = power_hw(vehicle.abs());
    powers[1] = power_hw(keepon.abs());
    powers[2] = power_hw(addition);
    // Discharge first: in uploads captured from a real unit, load = import +
    // [3] - [4] holds in every sample.
    powers[3] = power_hw((-battery).max(0.0)); // discharging
    powers[4] = power_hw(battery.max(0.0)); // charging
    powers[5] = power_hw(pv.max(0.0)); // MPPT 1 (aggregate; per-string split unavailable)
    powers[6] = 0;
    powers[7] = 0;
    powers[8] = st.battery.soc_percent.round().clamp(0.0, 100.0) as i16;
    powers[9] = power_hw(grid.max(0.0)); // grid import
    powers[10] = power_hw((-grid).max(0.0)); // grid export

    // Extras beyond setPowers: 11/12 are derived status values we do not
    // have (neutral); 13/14 mirror state.InputLIn / state.OutputLIn.
    powers[11] = 0;
    powers[12] = 0;
    powers[13] = power_hw(grid.max(0.0));
    powers[14] = power_hw((-grid).max(0.0));

    // Mixed state array.
    let mut mm = [0i16; 23];
    mm[1] = if st.meter.available { 1 } else { 0 };
    mm[2] = 0; // limp mode: not reported by the driver
    mm[5] = battery_temp_deci_c(st);
    mm[7] = 0; // FCR state: driver does not participate in vendor FCR

    // Battery aggregate: max cycle count, min health.
    let packs: Vec<&crate::telemetry::CanBattery> = st
        .can
        .batteries
        .iter()
        .filter(|p| p.last_seen > 0 || p.voltage_mv > 0 || p.soc_percent > 0)
        .collect();
    let bct = if !packs.is_empty() {
        packs.iter().map(|p| p.discharges).max().unwrap_or(0)
    } else {
        st.battery.cycle_count.min(u16::MAX as u32) as u16
    };
    // Vendor `batteries.UsableBattery` per-pack triple: MosTemp, CellATemp,
    // CellBTemp, all uint16 deci-Kelvin (same unit as the 0x06/0x30 records).
    let temp_dk = |c: f64| -> u16 {
        if c.is_finite() {
            ((c + 273.15) * 10.0).round().clamp(0.0, u16::MAX as f64) as u16
        } else {
            0
        }
    };
    let b: Vec<[u16; 3]> = packs
        .iter()
        .map(|p| {
            let avg = if p.temps_c.is_empty() {
                (p.temp_min_c + p.temp_max_c) / 2.0
            } else {
                p.temps_c
                    .iter()
                    .copied()
                    .filter(|t| t.is_finite())
                    .sum::<f64>()
                    / p.temps_c.iter().filter(|t| t.is_finite()).count().max(1) as f64
            };
            [temp_dk(avg), temp_dk(p.temp_min_c), temp_dk(p.temp_max_c)]
        })
        .collect();
    let mut brt = [0i16; 11];
    brt[4] = 98; // plenty reserve (vendor default, also our price-track reply)
    brt[5] = reserve_percent.round().clamp(0.0, 100.0) as i16;
    brt[6] = absolute_min_percent.round().clamp(0.0, 100.0) as i16;
    let pack_health = packs
        .iter()
        .map(|p| p.health_percent)
        .filter(|&h| h > 0)
        .min()
        .unwrap_or(0);
    let bh = if pack_health > 0 {
        pack_health
    } else if st.battery.soh_percent > 0.0 {
        st.battery.soh_percent.round().clamp(0.0, 100.0) as u16
    } else {
        0
    };

    let freq = if st.grid_freq_hz.is_finite() && st.grid_freq_hz > 0.0 {
        st.grid_freq_hz
    } else if st.meter.freq_hz.is_finite() && st.meter.freq_hz > 0.0 {
        st.meter.freq_hz
    } else {
        0.0
    };
    let gf = (freq * 100.0).round() as f32 / 100.0;

    MetricsItemV2 {
        t: now_s,
        b,
        bid: Vec::new(),
        brt,
        fm: powers,
        m: powers,
        mm,
        ac: [0; 16],
        is: [0; 4],
        cl: [0; 10],
        gf,
        bct,
        bh,
        p: 0.0,
        sp: 0,
        eec: Vec::new(),
        pm: [0; 2],
        v: ITEM_VERSION,
    }
}

/// Average pack temperature in 0.1 °C for `mm[5]`; falls back to the
/// aggregated `state.battery.temp_c`.
fn battery_temp_deci_c(st: &State) -> i16 {
    let mut samples: Vec<f64> = Vec::new();
    for p in &st.can.batteries {
        if p.last_seen == 0 && p.soc_percent == 0 && p.temps_c.is_empty() {
            continue;
        }
        if !p.temps_c.is_empty() {
            samples.extend(p.temps_c.iter().copied().filter(|t| t.is_finite()));
        } else if p.temp_min_c.is_finite() && p.temp_max_c.is_finite() && p.temp_min_c != 0.0 {
            samples.push((p.temp_min_c + p.temp_max_c) / 2.0);
        }
    }
    if samples.is_empty() && st.battery.temp_c.is_finite() && st.battery.temp_c != 0.0 {
        samples.push(st.battery.temp_c);
    }
    if samples.is_empty() {
        return 0;
    }
    let avg = samples.iter().sum::<f64>() / samples.len() as f64;
    (avg * TEMP_DECI_C).round().clamp(-400.0, 1250.0) as i16
}

/// False until the first battery reading after a start. A sample sent before
/// that would put a 0 % state of charge into the vendor's charts.
pub fn ready(st: &State) -> bool {
    st.battery.soc_percent > 0.0 || st.battery.capacity_wh > 0.0
}

/// Full `submit-v2` request payload as JSON for the gm=2 envelope.
pub fn metrics_payload(
    device_id: &str,
    model: &str,
    st: &State,
    now_s: i64,
    reserve_percent: f64,
    absolute_min_percent: f64,
) -> String {
    let req = MetricsSubmitV2 {
        id: device_id,
        model,
        data: vec![build_item(st, now_s, reserve_percent, absolute_min_percent)],
        fce: 0,
    };
    serde_json::to_string(&req).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn payload_shape_matches_the_vendor_schema() {
        let st = State::default();
        let p = metrics_payload(
            "HMvSUfAafuYCokvv",
            "PC1-BAK15-HS10",
            &st,
            1_798_280_000,
            30.0,
            10.0,
        );
        let v: Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["id"], "HMvSUfAafuYCokvv");
        assert_eq!(v["model"], "PC1-BAK15-HS10");
        assert_eq!(v["fce"], 0);
        let item = &v["data"][0];
        assert_eq!(item["t"], 1_798_280_000i64);
        assert_eq!(item["v"], 301);
        assert_eq!(item["fm"].as_array().unwrap().len(), 15);
        assert_eq!(item["m"].as_array().unwrap().len(), 15);
        assert_eq!(item["mm"].as_array().unwrap().len(), 23);
        assert_eq!(item["brt"].as_array().unwrap().len(), 11);
        assert_eq!(item["ac"].as_array().unwrap().len(), 16);
        assert_eq!(item["is"].as_array().unwrap().len(), 4);
        assert_eq!(item["cl"].as_array().unwrap().len(), 10);
        assert_eq!(item["pm"].as_array().unwrap().len(), 2);
        // Empty/zero optional fields are omitted, like the Go `omitempty` tags.
        assert!(item.get("b").is_none());
        assert!(item.get("bid").is_none());
        assert!(item.get("eec").is_none());
        assert!(item.get("p").is_none());
        assert!(item.get("sp").is_none());
        assert!(item.get("bct").is_none());
        assert!(item.get("bh").is_none());
    }

    /// Two samples a real unit uploaded (2026-12-10): 200 W discharge and
    /// 1300 W charge.
    #[test]
    fn battery_slots_match_a_real_unit() {
        for (grid, battery, load, discharge, charge) in
            [(2900.0, -200.0, 31, 2, 0), (4400.0, 1300.0, 31, 0, 13)]
        {
            let mut st = State::default();
            st.grid.net_w = grid;
            st.battery.power_w = battery;
            let fm = build_item(&st, 0, 30.0, 10.0).fm;
            assert_eq!((fm[2], fm[3], fm[4]), (load, discharge, charge));
        }
    }

    #[test]
    fn no_sample_before_the_battery_has_been_read() {
        let mut st = State::default();
        st.grid.net_w = 1800.0;
        assert!(!ready(&st));
        st.battery.soc_percent = 96.0;
        assert!(ready(&st));
        st.battery.soc_percent = 0.0; // really empty
        st.battery.capacity_wh = 14_500.0;
        assert!(ready(&st));
    }

    #[test]
    fn telemetry_maps_into_the_power_and_state_slots() {
        let mut st = State::default();
        st.grid.net_w = 1500.0; // import 1500 W -> 15
        st.battery.power_w = 800.0; // charging -> fm[4]
        st.battery.soc_percent = 55.4;
        st.pv.power_w = 2300.0; // MPPT 1
        st.vehicle_w = 120.0; // EV
        st.keepon_w = 50.0; // keep-on
        st.grid_freq_hz = 50.02;
        st.meter.available = true;
        st.can.batteries = vec![
            crate::telemetry::CanBattery {
                voltage_mv: 52_000,
                soc_percent: 55,
                discharges: 12,
                health_percent: 95,
                temps_c: vec![21.0, 22.0],
                last_seen: 1,
                ..Default::default()
            },
            crate::telemetry::CanBattery {
                voltage_mv: 52_000,
                soc_percent: 55,
                discharges: 3,
                health_percent: 98,
                temps_c: vec![23.0],
                last_seen: 1,
                ..Default::default()
            },
        ];

        let p = metrics_payload("dev", "model", &st, 1_798_280_000, 30.0, 10.0);
        let v: Value = serde_json::from_str(&p).unwrap();
        let item = &v["data"][0];
        let fm: Vec<i64> = item["fm"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect();
        // addition = 2300 + 1500 - 800 - 120 - 50 = 2830 W -> 28
        assert_eq!(fm.len(), 15);
        assert_eq!(fm[0], 1); // 120 W -> round(1.2) = 1
        assert_eq!(fm[1], 1); // 50 W -> round(0.5) = 1
        assert_eq!(fm[2], 28);
        assert_eq!(fm[3], 0); // discharging
        assert_eq!(fm[4], 8); // charging
        assert_eq!(fm[5], 23); // MPPT 1
        assert_eq!(fm[6], 0);
        assert_eq!(fm[7], 0);
        assert_eq!(fm[8], 55); // SoC
        assert_eq!(fm[9], 15); // import
        assert_eq!(fm[10], 0); // export
        assert_eq!(fm[13], 15); // InputLIn
        assert_eq!(fm[14], 0); // OutputLIn
        assert_eq!(item["m"], item["fm"]); // m mirrors fm (single reading)

        let mm: Vec<i64> = item["mm"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect();
        assert_eq!(mm[1], 1); // B-sensor installed
        assert_eq!(mm[5], 220); // (21+22+23)/3 = 22.0 C -> 220 deci-C
        assert_eq!(mm[7], 0); // FCR idle
        let b = item["b"].as_array().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].as_array().unwrap().len(), 3);
        // First pack: avg (21+22)/2 = 21.5 C -> 2946 deci-Kelvin; min 2941;
        // max 2951 (v2.36.8 vendor battery triple).
        assert!(b[0][0].as_u64().unwrap() >= 2945);
        let brt: Vec<i64> = item["brt"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect();
        assert_eq!(brt.len(), 11);
        assert_eq!((brt[4], brt[5], brt[6]), (98, 30, 10));
        assert_eq!(item["bid"], serde_json::json!(null)); // omitted: no pack barcode

        assert_eq!(item["bct"], 12); // max cycles
        assert_eq!(item["bh"], 95); // min health
        assert_eq!(item["gf"], 50.02);
    }

    #[test]
    fn discharge_and_export_go_to_their_own_slots() {
        let mut st = State::default();
        st.grid.net_w = -600.0;
        st.battery.power_w = -900.0;
        st.battery.soc_percent = 42.0;
        st.pv.power_w = 100.0;
        let p = metrics_payload("d", "m", &st, 0, 30.0, 10.0);
        let v: Value = serde_json::from_str(&p).unwrap();
        let fm = v["data"][0]["fm"].as_array().unwrap();
        assert_eq!(fm[4], 0); // no charge
        assert_eq!(fm[3], 9); // 900 W discharge
        assert_eq!(fm[9], 0); // no import
        assert_eq!(fm[10], 6); // 600 W export
        assert_eq!(fm[8], 42);
        assert_eq!(fm[14], 6); // OutputLIn mirrors export
    }

    #[test]
    fn battery_aggregate_falls_back_to_summary_state() {
        let mut st = State::default();
        st.battery.cycle_count = 321;
        st.battery.soh_percent = 91.6;
        st.battery.temp_c = 25.0;
        let p = metrics_payload("d", "m", &st, 0, 30.0, 10.0);
        let v: Value = serde_json::from_str(&p).unwrap();
        let item = &v["data"][0];
        assert_eq!(item["bct"], 321);
        assert_eq!(item["bh"], 92);
        assert_eq!(item["mm"][5], 250);
    }
}
