// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Prices for a time span, past days included, for the Plan graph.

use crate::config::Config;
use std::path::Path;

/// `spot` is the market price; `import` is what the planner assumes a bought
/// kWh costs (tariff and VAT applied when that model is on). Both per kWh in
/// the market currency. `rate` converts them to `display_currency` using Nord
/// Pool's rate for that delivery day, and is null when it could not be had.
pub fn range_json(
    cfg: &Config,
    dir: &Path,
    span: (i64, i64),
    mut fetcher: impl FnMut(&str) -> Result<String, String>,
) -> serde_json::Value {
    let prices = &cfg.prices;
    let shown = prices.shown_currency();
    let tariff = &cfg.policy.optimizer.tariff;
    let (slots, missing) = if prices.enabled {
        crate::prices::range(
            dir,
            &prices.area,
            &prices.currency,
            prices.tz_offset_secs,
            span,
            &mut fetcher,
        )
    } else {
        Default::default()
    };
    let date_of = |start: i64| crate::timectl::date_string(start, prices.tz_offset_secs);
    let rates = if shown == prices.currency {
        Default::default()
    } else {
        let mut dates: Vec<String> = slots.iter().map(|s| date_of(s.start)).collect();
        dates.dedup();
        crate::prices::day_rates(dir, &prices.area, shown, &dates, &mut fetcher)
    };
    let slots: Vec<_> = slots
        .iter()
        .map(|s| {
            let spot = s.eur_kwh();
            let hour = crate::policy::local_hour(s.start);
            let rate = if shown == prices.currency {
                Some(1.0)
            } else {
                rates.get(&date_of(s.start)).copied()
            };
            serde_json::json!({
                "start": s.start,
                "spot": spot,
                "import": tariff.import_price_at(spot, Some(hour)),
                "rate": rate,
            })
        })
        .collect();
    serde_json::json!({
        "currency": prices.currency,
        "display_currency": shown,
        "slots": slots,
        "missing": missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_currency_follows_the_area_unless_chosen() {
        let mut cfg = Config::default();
        assert_eq!(cfg.prices.shown_currency(), "SEK");
        cfg.prices.display_currency = "EUR".into();
        assert_eq!(cfg.prices.shown_currency(), "EUR");
        cfg.prices.display_currency = String::new();
        cfg.prices.area = "FI".into();
        assert_eq!(cfg.prices.shown_currency(), "EUR");
    }

    #[test]
    fn disabled_prices_fetch_nothing() {
        let mut cfg = Config::default();
        cfg.prices.enabled = false;
        let reply = range_json(
            &cfg,
            Path::new("/nonexistent"),
            (0, 86_400),
            |_| unreachable!(),
        );
        assert_eq!(reply["slots"].as_array().map(Vec::len), Some(0));
    }
}
