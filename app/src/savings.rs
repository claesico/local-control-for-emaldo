// SPDX-License-Identifier: GPL-3.0-only
//
// "Saved today": what the house paid for grid power since local midnight,
// against what the same day would have cost without the battery. Both sides
// use the recorded 5-minute samples and the price each sample carries, run
// through the tariff model, so they cost energy the way the planner does.
//
// Without the battery the grid would have carried load − PV in every sample
// (the backtest's "no battery" case). Battery losses therefore count against
// the battery, as they do on the bill. A sample missing from the history
// (unit off) is missing from both sides alike.
//
// Energy the battery holds at the end that it did not hold at midnight was
// paid for but not used yet, so it is counted back at what it cost to put
// there today: each charging sample at the import price when the house was
// importing, else at the export price the surplus would have earned. Without
// this, a night's cheap charge reads as a loss until the evening uses it.
//
// Only computed when `web.show_savings` is on and the page asks for it.

use crate::history::{Sample, SAMPLE_SECS};
use crate::tariff::TariffConfig;
use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Day {
    /// Start of the span (local midnight), unix seconds.
    pub from: i64,
    /// First and last sample counted (0 when none).
    pub first_sample: i64,
    pub last_sample: i64,
    pub samples: usize,
    /// Net grid cost, market currency: imports at the import price minus
    /// exports at the export price.
    pub paid: f64,
    /// The same with the battery taken out.
    pub without_battery: f64,
    /// Net energy into the battery since midnight, kWh (negative: it gave
    /// back more than it took today).
    pub stored_kwh: f64,
    /// What that stored energy is counted at, per kWh: the mean cost of
    /// today's charging, or the mean import price when it did not charge.
    pub stored_price: f64,
    /// `without_battery − paid + stored_kwh × stored_price`; negative when
    /// the battery cost money.
    pub saved: f64,
    pub import_kwh: f64,
    pub export_kwh: f64,
    pub import_kwh_without_battery: f64,
    pub export_kwh_without_battery: f64,
    /// Whether the tariff model was on; off means both sides use spot.
    pub tariff: bool,
}

/// Cost one grid flow in watts held for one sample.
fn cost(grid_w: f64, spot: f64, hour: usize, t: &TariffConfig) -> (f64, f64, f64) {
    let kwh = grid_w * SAMPLE_SECS as f64 / 3600.0 / 1000.0;
    if kwh >= 0.0 {
        (kwh * t.import_price_at(spot, Some(hour)), kwh, 0.0)
    } else {
        (kwh * t.export_price(spot), 0.0, -kwh)
    }
}

/// `hour_of` gives the local hour of a timestamp, for hourly grid tariffs.
pub fn day(
    samples: &[Sample],
    from: i64,
    tariff: &TariffConfig,
    hour_of: impl Fn(i64) -> usize,
) -> Day {
    let mut d = Day {
        from,
        tariff: tariff.enabled,
        ..Default::default()
    };
    let (mut charged_kwh, mut charge_cost) = (0.0, 0.0);
    let mut import_price_sum = 0.0;
    for s in samples {
        let h = hour_of(s.t);
        let import_price = tariff.import_price_at(s.price, Some(h));
        import_price_sum += import_price;
        let bat_kwh = s.bat * SAMPLE_SECS as f64 / 3600.0 / 1000.0;
        d.stored_kwh += bat_kwh;
        if bat_kwh > 0.0 {
            let unit = if s.grid > 0.0 {
                import_price
            } else {
                tariff.export_price(s.price)
            };
            charged_kwh += bat_kwh;
            charge_cost += bat_kwh * unit;
        }
        let (paid, imp, exp) = cost(s.grid, s.price, h, tariff);
        let (alone, imp_nb, exp_nb) = cost(s.load - s.pv, s.price, h, tariff);
        d.paid += paid;
        d.without_battery += alone;
        d.import_kwh += imp;
        d.export_kwh += exp;
        d.import_kwh_without_battery += imp_nb;
        d.export_kwh_without_battery += exp_nb;
        if d.samples == 0 {
            d.first_sample = s.t;
        }
        d.last_sample = s.t;
        d.samples += 1;
    }
    d.stored_price = if charged_kwh > 0.0 {
        charge_cost / charged_kwh
    } else if d.samples > 0 {
        import_price_sum / d.samples as f64
    } else {
        0.0
    };
    d.saved = d.without_battery - d.paid + d.stored_kwh * d.stored_price;
    d
}

/// Local midnight before `now`, from the system time zone (the one the
/// planner's hourly tariff uses), so a clock-change day starts at 00:00 too.
pub fn local_midnight(now: i64) -> i64 {
    unsafe {
        let t = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let m = libc::mktime(&mut tm) as i64;
        if m <= 0 || m > now {
            now - now.rem_euclid(86400)
        } else {
            m
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: i64, grid: f64, bat: f64, pv: f64, load: f64, price: f64) -> Sample {
        Sample {
            t,
            soc: 50.0,
            bat,
            grid,
            pv,
            load,
            price,
            keepon: 0.0,
            veh: 0.0,
            sp: 0.0,
            sleep: false,
        }
    }

    #[test]
    fn shifting_load_to_a_cheap_hour_is_the_saving() {
        // One hour (12 samples) charging 1.2 kW at 0.10, one hour covering a
        // 1.2 kW load from the pack at 0.50: 1.2 kWh moved from 0.50 to 0.10.
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(s(i * 300, 1200.0, 1200.0, 0.0, 0.0, 0.10));
        }
        for i in 12..24 {
            v.push(s(i * 300, 0.0, -1200.0, 0.0, 1200.0, 0.50));
        }
        let d = day(&v, 0, &TariffConfig::default(), |_| 0);
        assert!((d.paid - 0.12).abs() < 1e-9, "{d:?}");
        assert!((d.without_battery - 0.60).abs() < 1e-9, "{d:?}");
        assert!((d.saved - 0.48).abs() < 1e-9, "{d:?}");
        // Charged 1.2, gave back 1.2: nothing left over to count.
        assert!(d.stored_kwh.abs() < 1e-9);
        assert!((d.import_kwh - 1.2).abs() < 1e-9);
        assert!((d.import_kwh_without_battery - 1.2).abs() < 1e-9);
        assert_eq!(
            (d.samples, d.first_sample, d.last_sample),
            (24, 0, 23 * 300)
        );
    }

    #[test]
    fn storing_solar_counts_the_lost_export_and_the_avoided_import() {
        // 12 samples of 2.4 kW surplus stored instead of sold at 0.05, then
        // 12 samples where the pack covers a 2.4 kW load bought at 0.40.
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            vat_rate: 0.25,
            ..Default::default()
        };
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(s(i * 300, 0.0, 2400.0, 2400.0, 0.0, 0.05));
        }
        for i in 12..24 {
            v.push(s(i * 300, 0.0, -2400.0, 0.0, 2400.0, 0.40));
        }
        let d = day(&v, 0, &t, |_| 12);
        assert!(d.paid.abs() < 1e-9);
        // Without it: sell 2.4 kWh at 0.05, buy 2.4 kWh at (0.40 + 0.10) × 1.25.
        let alone = 2.4 * 0.625 - 2.4 * 0.05;
        assert!((d.without_battery - alone).abs() < 1e-9, "{d:?}");
        assert!((d.saved - alone).abs() < 1e-9);
        // The stored solar cost the export it replaced.
        assert!((d.stored_price - 0.05).abs() < 1e-9);
        assert!((d.export_kwh_without_battery - 2.4).abs() < 1e-9);
        assert!(d.tariff);
    }

    #[test]
    fn cycling_at_a_flat_price_saves_nothing() {
        // 1.2 kWh in, 1.0 kWh back out to the house, 0.2 kWh left in the
        // pack: all at 0.30, so there is nothing to gain or lose.
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(s(i * 300, 1200.0, 1200.0, 0.0, 0.0, 0.30));
        }
        for i in 12..24 {
            v.push(s(i * 300, 0.0, -1000.0, 0.0, 1000.0, 0.30));
        }
        let d = day(&v, 0, &TariffConfig::default(), |_| 0);
        assert!((d.stored_kwh - 0.2).abs() < 1e-9, "{d:?}");
        assert!(d.saved.abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn a_charge_still_in_the_pack_counts_at_what_it_cost() {
        // A night charge of 2.4 kWh at 0.10, nothing used yet, then a dear
        // hour bought from the grid: no loss shown for the unused charge.
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(s(i * 300, 2400.0, 2400.0, 0.0, 0.0, 0.10));
        }
        for i in 12..24 {
            v.push(s(i * 300, 600.0, 0.0, 0.0, 600.0, 0.50));
        }
        let d = day(&v, 0, &TariffConfig::default(), |_| 0);
        assert!((d.stored_kwh - 2.4).abs() < 1e-9, "{d:?}");
        assert!((d.stored_price - 0.10).abs() < 1e-9, "{d:?}");
        assert!(d.saved.abs() < 1e-9, "{d:?}");
        // Gave back what was stored yesterday: counted at today's import price.
        let mut v = Vec::new();
        for i in 0..12 {
            v.push(s(i * 300, 0.0, -1200.0, 0.0, 1200.0, 0.40));
        }
        let d = day(&v, 0, &TariffConfig::default(), |_| 0);
        assert!((d.stored_kwh + 1.2).abs() < 1e-9);
        assert!((d.stored_price - 0.40).abs() < 1e-9);
        assert!(d.saved.abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn no_samples_is_zero_not_nan() {
        let d = day(&[], 100, &TariffConfig::default(), |_| 0);
        assert_eq!((d.samples, d.from), (0, 100));
        assert_eq!(d.saved, 0.0);
    }

    #[test]
    fn local_midnight_is_at_most_a_day_back() {
        let now = crate::telemetry::now_unix() as i64;
        let m = local_midnight(now);
        assert!(m <= now && now - m < 25 * 3600, "{m} vs {now}");
    }
}
