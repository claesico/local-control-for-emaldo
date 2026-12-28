// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Buy/sell price model: turns a raw spot price (EUR/kWh) into the price the
// house actually pays for importing a kWh and receives for exporting one.
//
//   import = (spot + import_markup + import_markup_spot_share * spot) * (1 + vat)
//   export = (spot * (1 + export_markup_spot_share) - export_fee)
//            .max(export_floor) * (vat_on_export ? 1 + vat : 1)
//
// `markup` bundles the fixed per-kWh layers a retailer/grid adds on top of the
// spot price: netselskab tariff, systemtarif, elafgift (energy tax), and the
// retailer's own margin. `vat` is the Danish 25 %; it applies to the taxable
// part of the import price (markup + spot), while the elafgift refund and
// feed-in revenue differ per retailer — so both are plain flags/numbers the
// user can set to match their bill, not hard-coded assumptions.
//
// The country presets only pre-fill *typical* values so a new install is not
// silently wrong; the user is expected to type their actual netselskab and
// retailer markup. No network calls: all values are static/configured.

use serde::{Deserialize, Serialize};

/// Sane bounds for the configured numbers, enforced by the config API (see
/// `validation_error`) and mirrored by the web form: per-kWh amounts in EUR
/// (a real tariff is cents; ±5 covers any bill many times over), the spot
/// shares as fractions within −1..=1 (the UI edits them as percentages), and
/// the VAT rate within 0..=1.
const MAX_EUR_KWH: f64 = 5.0;
const MAX_SPOT_SHARE: f64 = 1.0;
const MAX_VAT_RATE: f64 = 1.0;

/// Price layers. Monetary values are EUR/kWh; `*_spot_share`, `hourly_grid_share`
/// and `vat_rate` are unitless fractions (0.05 = 5 %).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TariffConfig {
    /// Enabled: apply the markup/VAT/export model. Off: import == export ==
    /// spot (the historical behaviour).
    pub enabled: bool,
    /// Country preset used only to seed defaults in the UI / docs:
    /// "dk" | "se" | "fi" | "custom".
    pub preset: String,
    /// Flat per-kWh cost added to the spot price on import (before VAT):
    /// grid tariff + energy tax + retailer margin.
    ///
    /// Sweden (Kraftringen Nät + Bixia spotpåslag): grid transfer fee
    /// 0.20 SEK/kWh, energy tax 0.36 SEK/kWh, Bixia margin ~0.05 SEK/kWh →
    /// ~0.61 SEK/kWh ≈ 0.056 EUR/kWh. VAT (25 %) is added separately by the
    /// price model; the markup itself is quoted before VAT.
    pub import_markup_eur_kwh: f64,
    /// Fraction of the spot (ex VAT) charged as part of the *flat* import
    /// markup, e.g. Kraftringen's transfer fee has a 5 % spot component.
    #[serde(default)]
    pub import_markup_spot_share: f64,
    /// Fraction of the spot (ex VAT) charged as part of the *hourly* grid
    /// tariff (see `hourly_grid_eur`).
    #[serde(default)]
    pub hourly_grid_share: f64,
    /// VAT/tax rate applied on top of (spot + import markup), e.g. 0.25 for
    /// Denmark. 0 disables.
    pub vat_rate: f64,
    /// Whether VAT is added to the import price. Some business setups recover
    /// it; households do not. Default true.
    pub vat_on_import: bool,
    /// Fixed fee per kWh subtracted from the spot price on export (grid
    /// operator handling). 0 = none.
    pub export_fee_eur_kwh: f64,
    /// Fraction of the spot (ex VAT) added to export revenue, before fee and floor.
    pub export_markup_spot_share: f64,
    /// Floor the export price may not fall below after the fee (e.g. a
    /// guaranteed minimum feed-in). May be negative to model a cost to export.
    pub export_floor_eur_kwh: f64,
    /// Whether VAT is added to feed-in revenue. Households typically do not
    /// pay VAT on sold energy, so this defaults to false.
    pub vat_on_export: bool,
    /// Optional hourly grid-tariff overlay (EUR/kWh), typically fetched from
    /// Energi Data Service for DK. Index = local hour (0..23). When set and
    /// `enabled`, it replaces the flat `import_markup_eur_kwh` on import.
    /// Empty = use the flat markup.
    #[serde(default)]
    pub hourly_grid_eur: Vec<f64>,
    /// Per-kWh charges added on top of `hourly_grid_eur` while it is set:
    /// everything except the netselskab tariff (in DK: Energinet's system and
    /// transmission tariffs, elafgift, the retailer's margin). Without the
    /// hourly overlay the flat `import_markup_eur_kwh` already covers them.
    pub hourly_extra_eur_kwh: f64,
    /// The grid company (netselskab, elnätsföretag, verkkoyhtiö) as the user
    /// named it: picked from a list or typed. For Denmark it is the owner
    /// whose hourly tariff was fetched; elsewhere it is for the overview.
    pub grid_company: String,
}

impl Default for TariffConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: "custom".into(),
            import_markup_eur_kwh: 0.0,
            import_markup_spot_share: 0.0,
            hourly_grid_share: 0.0,
            vat_rate: 0.0,
            vat_on_import: true,
            export_fee_eur_kwh: 0.0,
            export_markup_spot_share: 0.0,
            export_floor_eur_kwh: 0.0,
            vat_on_export: false,
            hourly_grid_eur: Vec::new(),
            hourly_extra_eur_kwh: 0.0,
            grid_company: String::new(),
        }
    }
}

impl TariffConfig {
    /// Import price (EUR/kWh, VAT-inclusive) for a spot price, using the flat
    /// markup. Callers that know the local hour should prefer
    /// `import_price_at` so an hourly grid-tariff overlay applies.
    pub fn import_price(&self, spot: f64) -> f64 {
        self.import_price_at(spot, None)
    }

    /// Import price at a given local hour (0..23), applying the hourly grid
    /// tariff when configured. `hour = None` uses the flat markup.
    pub fn import_price_at(&self, spot: f64, hour: Option<usize>) -> f64 {
        if !self.enabled {
            return spot;
        }
        // The day-ahead market price is wholesale, without VAT, like the
        // markups and grid tariffs configured here. VAT goes on their sum.
        // (Fix ported from Hannes Westman's fork: we used to assume the feed
        // quoted the spot VAT-inclusive, which left the energy component
        // without any VAT.)
        if self.vat_on_import && !self.vat_rate.is_finite() {
            return finite_price_or_spot(f64::NAN, spot);
        }
        let vat = if self.vat_on_import {
            self.vat_rate.max(0.0)
        } else {
            0.0
        };
        let (flat, share) = match hour {
            Some(h) if self.hourly_grid_eur.len() == 24 => {
                // The hourly grid tariff replaces the flat markup; the other
                // per-kWh charges come from `hourly_extra_eur_kwh`.
                (
                    self.hourly_grid_eur[h.min(23)] + self.hourly_extra_eur_kwh,
                    self.hourly_grid_share,
                )
            }
            _ => (self.import_markup_eur_kwh, self.import_markup_spot_share),
        };
        let price = (spot + flat + share * spot) * (1.0 + vat);
        // A config file edited by hand bypasses the API's validation: if the
        // model would come out non-finite, fall back to the spot (as a
        // disabled tariff would) instead of poisoning the plan with inf/NaN.
        finite_price_or_spot(price, spot)
    }

    /// Export price (EUR/kWh received) for a spot price.
    pub fn export_price(&self, spot: f64) -> f64 {
        if !self.enabled {
            return spot;
        }
        if !self.export_markup_spot_share.is_finite()
            || !self.export_fee_eur_kwh.is_finite()
            || !self.export_floor_eur_kwh.is_finite()
            || (self.vat_on_export && !self.vat_rate.is_finite())
        {
            return finite_price_or_spot(f64::NAN, spot);
        }
        let uncapped = spot + self.export_markup_spot_share * spot - self.export_fee_eur_kwh;
        if !uncapped.is_finite() {
            return finite_price_or_spot(uncapped, spot);
        }
        let base = uncapped.max(self.export_floor_eur_kwh);
        let price = if self.vat_on_export {
            base * (1.0 + self.vat_rate.max(0.0))
        } else {
            base
        };
        // Same guard as `import_price_at`: never hand out inf/NaN.
        finite_price_or_spot(price, spot)
    }

    /// Sensible starting values for a country, applied by the UI when the
    /// preset changes. These are rough guides, not billing advice; the user
    /// overrides them with their own netselskab/retailer numbers.
    pub fn preset_values(preset: &str) -> Self {
        match preset {
            // Denmark, 2026 rates (DKK/kWh ex VAT): Energinet system tariff
            // 0.072 + transmission tariff 0.043 + elafgift 0.008 (cut to the
            // EU minimum for 2026-27) = 0.123, plus a mean netselskab tariff
            // of ~0.25; 25 % VAT. The retailer's margin is the user's own.
            "dk" => Self {
                enabled: true,
                preset: "dk".into(),
                import_markup_eur_kwh: 0.05,
                import_markup_spot_share: 0.0,
                hourly_grid_share: 0.0,
                vat_rate: 0.25,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_markup_spot_share: 0.0,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0165,
                grid_company: String::new(),
            },
            // Sweden: energy tax + grid tariff; 25 % VAT.
            "se" => Self {
                enabled: true,
                preset: "se".into(),
                // Kraftringen Nät: 0.20 SEK transfer + 0.36 SEK energy tax
                // + ~0.05 SEK Bixia margin ≈ 0.61 SEK ≈ 0.056 EUR (before
                // VAT), of which the transfer fee adds 5 % of the spot.
                import_markup_eur_kwh: 0.056,
                import_markup_spot_share: 0.05,
                hourly_grid_share: 0.0,
                vat_rate: 0.25,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_markup_spot_share: 0.0,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0,
                grid_company: String::new(),
            },
            // Finland: electricity tax (class I, 2.253 c/kWh with the
            // security-of-supply fee) + the DSO's transfer fee (a few cents)
            // ≈ 0.04 EUR/kWh before VAT; 25.5 % VAT. Was 0.40, ten times too
            // high: as a flat per-kWh cost it overstates every round-trip
            // loss tenfold and kills ordinary price arbitrage.
            "fi" => Self {
                enabled: true,
                preset: "fi".into(),
                import_markup_eur_kwh: 0.04,
                import_markup_spot_share: 0.0,
                hourly_grid_share: 0.0,
                vat_rate: 0.255,
                vat_on_import: true,
                export_fee_eur_kwh: 0.01,
                export_markup_spot_share: 0.0,
                export_floor_eur_kwh: 0.0,
                vat_on_export: false,
                hourly_grid_eur: Vec::new(),
                hourly_extra_eur_kwh: 0.0,
                grid_company: String::new(),
            },
            _ => Self::default(),
        }
    }

    /// Why the config API must refuse this tariff, or `None` when its values
    /// can produce sane prices: every number finite and within the bounds
    /// above. Refused rather than clamped, so a broken client cannot slip a
    /// NaN share or a tenfold VAT into the planner unnoticed.
    pub fn validation_error(&self) -> Option<String> {
        fn check(name: &str, v: f64, min: f64, max: f64) -> Option<String> {
            if !v.is_finite() {
                Some(format!("{name} must be a finite number"))
            } else if v < min || v > max {
                Some(format!("{name} must be within {min}..={max}"))
            } else {
                None
            }
        }
        for (name, v) in [
            ("import_markup_eur_kwh", self.import_markup_eur_kwh),
            ("hourly_extra_eur_kwh", self.hourly_extra_eur_kwh),
            ("export_fee_eur_kwh", self.export_fee_eur_kwh),
            ("export_floor_eur_kwh", self.export_floor_eur_kwh),
        ] {
            if let Some(why) = check(name, v, -MAX_EUR_KWH, MAX_EUR_KWH) {
                return Some(why);
            }
        }
        for (name, v) in [
            ("import_markup_spot_share", self.import_markup_spot_share),
            ("hourly_grid_share", self.hourly_grid_share),
            ("export_markup_spot_share", self.export_markup_spot_share),
        ] {
            if let Some(why) = check(name, v, -MAX_SPOT_SHARE, MAX_SPOT_SHARE) {
                return Some(why);
            }
        }
        if let Some(why) = check("vat_rate", self.vat_rate, 0.0, MAX_VAT_RATE) {
            return Some(why);
        }
        for (h, v) in self.hourly_grid_eur.iter().enumerate() {
            if let Some(why) = check(
                &format!("hourly_grid_eur[{h}]"),
                *v,
                -MAX_EUR_KWH,
                MAX_EUR_KWH,
            ) {
                return Some(why);
            }
        }
        None
    }
}

/// Keep computed prices finite even when a hand-edited config overflows or
/// contains NaN; a non-finite spot falls back to 0 rather than into a planner.
fn finite_price_or_spot(price: f64, spot: f64) -> f64 {
    if price.is_finite() {
        price
    } else if spot.is_finite() {
        spot
    } else {
        0.0
    }
}

/// Resolve every (start, spot) slot into import/export prices, for callers
/// that want both directions in one shot (e.g. a future backtest).
pub fn resolve(slots: &[(i64, f64)], t: &TariffConfig) -> Vec<(i64, f64, f64)> {
    slots
        .iter()
        .map(|(s, spot)| (*s, t.import_price(*spot), t.export_price(*spot)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_is_passthrough() {
        let t = TariffConfig::default();
        assert_eq!(t.import_price(0.30), 0.30);
        assert_eq!(t.export_price(0.30), 0.30);
    }

    #[test]
    fn import_adds_markup_and_vat() {
        let mut t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.80,
            vat_rate: 0.25,
            ..Default::default()
        };
        // VAT on the spot and the markup alike: (0.30 + 0.80) * 1.25
        assert!((t.import_price(0.30) - 1.375).abs() < 1e-9);
        // Without VAT on import.
        t.vat_on_import = false;
        assert!((t.import_price(0.30) - 1.10).abs() < 1e-9);
        // A spot-proportional grid charge is added before VAT.
        t.vat_on_import = true;
        t.import_markup_spot_share = 0.05;
        // (0.30 + 0.80 + 0.05 * 0.30) * 1.25
        assert!((t.import_price(0.30) - 1.39375).abs() < 1e-9);
    }

    #[test]
    fn export_subtracts_fee_and_floors() {
        let t = TariffConfig {
            enabled: true,
            export_fee_eur_kwh: 0.05,
            export_floor_eur_kwh: 0.02,
            ..Default::default()
        };
        assert!((t.export_price(0.30) - 0.25).abs() < 1e-9);
        // Spot below the floor+fee clamps at the floor.
        assert!((t.export_price(0.01) - 0.02).abs() < 1e-9);
    }

    #[test]
    fn presets_are_enabled_with_vat() {
        let dk = TariffConfig::preset_values("dk");
        assert!(dk.enabled);
        assert!((dk.vat_rate - 0.25).abs() < 1e-9);
        assert!(dk.import_markup_eur_kwh > 0.0);
        let se = TariffConfig::preset_values("se");
        assert!(se.enabled);
        let fi = TariffConfig::preset_values("fi");
        assert!((fi.vat_rate - 0.255).abs() < 1e-9);
        // Each country's flat markup is cents per kWh, not tens of cents.
        for p in [&dk, &se, &fi] {
            assert!(p.import_markup_eur_kwh > 0.01 && p.import_markup_eur_kwh < 0.15);
        }
    }

    #[test]
    fn resolve_maps_each_slot() {
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            ..Default::default()
        };
        let out = resolve(&[(0, 0.20), (900, 0.40)], &t);
        assert_eq!(out.len(), 2);
        assert!((out[0].1 - 0.30).abs() < 1e-9); // import
        assert!((out[0].2 - 0.20).abs() < 1e-9); // export passthrough (no fee)
    }

    #[test]
    fn hourly_grid_tariff_overrides_markup() {
        // An hourly profile (e.g. DK grid tariff) replaces the flat markup.
        let mut hourly = vec![0.05f64; 24];
        hourly[17] = 0.40; // evening peak
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            hourly_grid_eur: hourly,
            ..Default::default()
        };
        // Hour 17 uses its hourly value; a cheap hour uses its own.
        assert!((t.import_price_at(0.20, Some(17)) - 0.60).abs() < 1e-9);
        assert!((t.import_price_at(0.20, Some(3)) - 0.25).abs() < 1e-9);
        // Without an hour, the flat markup applies.
        assert!((t.import_price(0.20) - 0.30).abs() < 1e-9);
        // A malformed (non-24) hourly list falls back to the flat markup.
        let t2 = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.10,
            hourly_grid_eur: vec![0.05, 0.06],
            ..Default::default()
        };
        assert!((t2.import_price_at(0.20, Some(1)) - 0.30).abs() < 1e-9);
    }

    #[test]
    fn hourly_grid_tariff_keeps_the_other_charges() {
        // DK: the netselskab tariff comes hourly from Energi Data Service,
        // but system/transmission tariffs and elafgift still apply.
        let mut hourly = vec![0.0103f64; 24];
        hourly[18] = 0.0928;
        let t = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.05,
            vat_rate: 0.25,
            hourly_grid_eur: hourly,
            hourly_extra_eur_kwh: 0.0165,
            ..Default::default()
        };
        // (0.10 + 0.0928 + 0.0165) * 1.25
        assert!((t.import_price_at(0.10, Some(18)) - 0.261625).abs() < 1e-9);
        // The hourly share adds a fraction of the spot as well.
        let mut th = t.clone();
        th.hourly_grid_share = 0.05;
        // (0.10 + 0.0928 + 0.0165 + 0.05 * 0.10) * 1.25
        assert!((th.import_price_at(0.10, Some(18)) - 0.267875).abs() < 1e-9);
        // An old config without the field keeps its old prices.
        let old: TariffConfig = serde_json::from_str(
            r#"{"enabled":true,"hourly_grid_eur":[0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1,0.1]}"#,
        )
        .unwrap();
        assert!((old.import_price_at(0.10, Some(3)) - 0.20).abs() < 1e-9);
    }

    #[test]
    fn dk_preset_is_in_eur_not_dkk() {
        // The non-spot part of a Danish kWh is ~0.1-0.9 DKK (0.01-0.12 EUR)
        // ex VAT; 0.85 EUR would be ~6.3 DKK.
        let dk = TariffConfig::preset_values("dk");
        assert!(dk.import_markup_eur_kwh > 0.01 && dk.import_markup_eur_kwh < 0.15);
        assert!(
            dk.hourly_extra_eur_kwh > 0.0 && dk.hourly_extra_eur_kwh < dk.import_markup_eur_kwh
        );
    }

    #[test]
    fn older_config_without_grid_company_loads_with_default() {
        // Configs written before the grid-company pick list have no
        // grid_company key; the container-level serde default fills it with
        // the empty string while the rest keeps its saved values.
        let t: TariffConfig = serde_json::from_str(
            r#"{"enabled":true,"preset":"dk","vat_rate":0.25,"import_markup_eur_kwh":0.05}"#,
        )
        .unwrap();
        assert!(t.enabled);
        assert_eq!(t.preset, "dk");
        assert_eq!(t.grid_company, "");
    }
    #[test]
    fn spot_shares_vat_fee_floor_and_hourly_precedence() {
        for spot in [-0.20, 0.0, 0.30] {
            for import_vat in [false, true] {
                for export_vat in [false, true] {
                    let t = TariffConfig {
                        enabled: true,
                        import_markup_eur_kwh: 0.04,
                        import_markup_spot_share: 0.12,
                        export_markup_spot_share: 0.08,
                        export_fee_eur_kwh: 0.01,
                        export_floor_eur_kwh: -0.15,
                        vat_rate: 0.25,
                        vat_on_import: import_vat,
                        vat_on_export: export_vat,
                        hourly_grid_eur: vec![0.06; 24],
                        hourly_extra_eur_kwh: 0.02,
                        hourly_grid_share: 0.03,
                        ..Default::default()
                    };
                    let iv = if import_vat { 1.25 } else { 1.0 };
                    let ev = if export_vat { 1.25 } else { 1.0 };
                    assert!((t.import_price(spot) - (spot * 1.12 + 0.04) * iv).abs() < 1e-12);
                    assert!(
                        (t.import_price_at(spot, Some(12)) - (spot * 1.03 + 0.08) * iv).abs()
                            < 1e-12
                    );
                    assert!(
                        (t.export_price(spot) - (spot * 1.08 - 0.01).max(-0.15) * ev).abs() < 1e-12
                    );
                    let mut disabled = t.clone();
                    disabled.enabled = false;
                    assert_eq!(disabled.export_price(spot), spot);
                    assert_eq!(disabled.import_price(spot), spot);
                }
            }
        }
    }

    #[test]
    fn export_share_defaults_and_json_roundtrip() {
        let old: TariffConfig = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(old.export_markup_spot_share, 0.0);
        for preset in ["dk", "se", "fi", "custom"] {
            assert_eq!(
                TariffConfig::preset_values(preset).export_markup_spot_share,
                0.0
            );
        }
        let t = TariffConfig {
            export_markup_spot_share: 0.072,
            import_markup_spot_share: 0.0735,
            ..old
        };
        let restored: TariffConfig =
            serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(restored.export_markup_spot_share, 0.072);
        assert_eq!(restored.import_markup_spot_share, 0.0735);
        for spot in [-0.2, 0.0, 0.3] {
            assert_eq!(restored.export_price(spot), t.export_price(spot));
        }
    }

    #[test]
    fn validation_accepts_real_tariffs_and_refuses_broken_numbers() {
        // The presets and a realistic custom tariff pass, boundaries included.
        for p in ["dk", "se", "fi", "custom"] {
            assert_eq!(TariffConfig::preset_values(p).validation_error(), None);
        }
        let real = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: 0.056,
            import_markup_spot_share: 0.05,
            export_markup_spot_share: -0.05,
            export_fee_eur_kwh: -0.02, // a premium to export
            export_floor_eur_kwh: -0.15,
            vat_rate: 0.25,
            hourly_grid_eur: vec![0.06; 24],
            ..Default::default()
        };
        assert_eq!(real.validation_error(), None);
        let edges = TariffConfig {
            import_markup_eur_kwh: 5.0,
            hourly_extra_eur_kwh: -5.0,
            export_fee_eur_kwh: -5.0,
            export_floor_eur_kwh: 5.0,
            import_markup_spot_share: 1.0,
            hourly_grid_share: -1.0,
            export_markup_spot_share: 1.0,
            vat_rate: 1.0,
            ..Default::default()
        };
        assert_eq!(edges.validation_error(), None);
        // Non-finite and out-of-range values are refused, with the field named.
        let mut t = real.clone();
        for share in [f64::NAN, f64::INFINITY, 1.5, -1.5] {
            t.import_markup_spot_share = share;
            assert!(
                t.validation_error()
                    .unwrap()
                    .contains("import_markup_spot_share"),
                "{share}"
            );
        }
        t = real.clone();
        t.export_markup_spot_share = 1.01;
        assert!(t
            .validation_error()
            .unwrap()
            .contains("export_markup_spot_share"));
        t = real.clone();
        t.hourly_grid_share = f64::NEG_INFINITY;
        assert!(t.validation_error().unwrap().contains("hourly_grid_share"));
        t = real.clone();
        t.vat_rate = -0.1;
        assert!(t.validation_error().unwrap().contains("vat_rate"));
        t.vat_rate = 1.5;
        assert!(t.validation_error().unwrap().contains("vat_rate"));
        t = real.clone();
        t.export_fee_eur_kwh = 6.0;
        assert!(t.validation_error().unwrap().contains("export_fee_eur_kwh"));
        t = real.clone();
        t.export_floor_eur_kwh = f64::NAN;
        assert!(t
            .validation_error()
            .unwrap()
            .contains("export_floor_eur_kwh"));
        t = real.clone();
        t.hourly_grid_eur = vec![0.06, f64::NAN];
        assert!(t.validation_error().unwrap().contains("hourly_grid_eur"));
        // A short list keeps its tolerated fallback behaviour.
        t.hourly_grid_eur = vec![0.06; 23];
        assert_eq!(t.validation_error(), None);
    }

    #[test]
    fn a_broken_tariff_falls_back_to_spot_instead_of_inf_or_nan() {
        // A config file edited by hand bypasses the API's validation, so the
        // price model itself must never return a non-finite price: it falls
        // back to the spot, like a disabled tariff would.
        let huge = TariffConfig {
            enabled: true,
            import_markup_spot_share: f64::MAX,
            export_markup_spot_share: f64::MAX,
            export_fee_eur_kwh: -f64::MAX,
            ..Default::default()
        };
        for spot in [0.30, 1e300] {
            assert!(huge.import_price(spot).is_finite());
            assert!(huge.export_price(spot).is_finite());
        }
        // Finite inputs whose product overflows must fall back to spot.
        let overflowing = TariffConfig {
            enabled: true,
            import_markup_spot_share: 1e308,
            export_markup_spot_share: 1e308,
            ..Default::default()
        };
        assert_eq!(overflowing.import_price(1e300), 1e300);
        assert_eq!(overflowing.export_price(1e300), 1e300);
        let nan = TariffConfig {
            enabled: true,
            import_markup_eur_kwh: f64::NAN,
            export_fee_eur_kwh: f64::NAN,
            ..Default::default()
        };
        assert_eq!(nan.import_price(0.30), 0.30);
        assert_eq!(nan.export_price(0.30), 0.30);
        for t in [&huge, &nan] {
            assert!(t.import_price(f64::INFINITY).is_finite());
            assert!(t.export_price(f64::NAN).is_finite());
            assert!(t.import_price_at(0.30, Some(0)).is_finite());
        }
        let nan_vat = TariffConfig {
            enabled: true,
            vat_rate: f64::NAN,
            vat_on_import: true,
            vat_on_export: true,
            ..Default::default()
        };
        assert_eq!(nan_vat.import_price(0.30), 0.30);
        assert_eq!(nan_vat.export_price(0.30), 0.30);
    }
}
