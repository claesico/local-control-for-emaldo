// SPDX-License-Identifier: GPL-3.0-only
//
// Configuration for grid rewards (`driver.gridrewards` in config.json).
// Off by default; enabled together with the single Emaldo cloud switch
// (`driver.vendor_cloud.enabled`) from the Emaldo servers tab (using the
// battery's device token; UAC sign-in optional). All fields have safe serde
// defaults so existing installations are unaffected.

use serde::{Deserialize, Serialize};

use crate::gridrewards::types::{Preparation, RewardMode};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LerConfig {
    /// Minimum endurance (minutes) the bank must sustain at full contracted
    /// power for a product to run unclamped. When remaining energy above/below
    /// the SOC bounds cannot cover `power × endurance`, the LER clamp reduces
    /// the setpoint so the battery never runs empty or full mid-event.
    pub min_endurance_minutes: u32,
    /// Extra SOC percentage points kept above the policy's absolute-min floor
    /// and below the optimizer's max SOC when computing LER power bounds.
    pub soc_margin_percent: f64,
}

impl Default for LerConfig {
    fn default() -> Self {
        Self {
            min_endurance_minutes: 60,
            soc_margin_percent: 2.0,
        }
    }
}

/// Pass/fail tolerances for prequalification rehearsal reports.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PrequalConfig {
    /// Maximum time from a step/ramp onset to reach and hold ≥90 % of target, s.
    pub max_rise_secs: f64,
    /// Maximum steady-state tracking error at full activation, % of target.
    pub max_steady_error_percent: f64,
    /// Minimum share of samples within tolerance, %.
    pub min_availability_percent: f64,
}

impl Default for PrequalConfig {
    fn default() -> Self {
        Self {
            // Live runs score baseline-corrected DC pack power; the BAK BMS
            // filters its current report over ~4–5 s on top of the inverter
            // ramp, so 5 s is too tight for a DC-side rehearsal.
            max_rise_secs: 8.0,
            max_steady_error_percent: 5.0,
            min_availability_percent: 95.0,
        }
    }
}

/// Aggregator contract prices used by AI co-optimisation and settlement.
/// Without Emaldo's cloud, these are the prices from the operator's own
/// aggregator/balance-responsible agreement (all default to 0).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PricingConfig {
    /// FCR capacity reservation payment, EUR per kW reserved per hour.
    pub fcr_capacity_eur_per_kw_h: f64,
    /// FCR activated energy payment, EUR per kWh (net throughput).
    pub fcr_energy_eur_per_kwh: f64,
    /// mFRR capacity reservation payment, EUR per kW per hour.
    pub mfrr_capacity_eur_per_kw_h: f64,
    /// mFRR activated energy payment, EUR per kWh delivered.
    pub mfrr_energy_eur_per_kwh: f64,
    /// Expected |power| during an FCR window for wear estimation, W
    /// (FCR-N micro-cycles around the operating point even at 0 net Wh).
    pub expected_fcr_throughput_w: f64,
}

/// Optional HTTPS/HTTP webhook uplink to an operator's aggregator or TSO
/// settlement endpoint. Off by default; never blocks the control loop.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UplinkConfig {
    pub enabled: bool,
    /// `https://aggregator.example/api/v1/telemetry` (or `http://` on LAN).
    pub url: String,
    /// Optional bearer token (masked as `********` in `/api/v1/config`).
    pub bearer_token: String,
    /// Skip TLS certificate verification (LAN aggregators only).
    pub tls_insecure: bool,
    /// Live telemetry push interval while a task is active, seconds.
    pub interval_secs: u64,
    /// Push each task's settlement record when it completes.
    pub send_on_complete: bool,
}

impl Default for UplinkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            bearer_token: String::new(),
            tls_insecure: false,
            interval_secs: 60,
            send_on_complete: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Effective runtime state, filled from the single Emaldo master switch
    /// (`driver.vendor_cloud.enabled`) before each step. Not persisted as a
    /// separate config field; both the official cloud leg and Grid rewards are
    /// enabled together from the web UI after the Emaldo account sign-in.
    #[serde(skip)]
    pub enabled: bool,
    /// `traditional` (scheduled windows alongside the price planner) or `ai`
    /// (co-optimise SOC headroom and reserved capacity with prices).
    pub reward_mode: RewardMode,
    /// Pause new activations without deleting scheduled tasks.
    pub paused: bool,
    /// Optional whole-bank balancing power cap, W (0 = no extra cap beyond the
    /// task's `max_power_w` and the hardware/policy limits).
    pub max_power_w: i32,
    /// Pause built-in EV *auto* charging sessions while a balancing task is
    /// activated so the car does not distort grid-meter balancing delivery.
    pub preempt_ev: bool,
    /// Default SOC preparation window for tasks that do not specify their own.
    pub preparation: Preparation,
    /// Limited Energy Reservoir bounds.
    pub ler: LerConfig,
    /// Allow fast FCR-N / FCR-D setpoints (and live prequalification runs) to
    /// actuate on hardware. Off by default: fast FCR computes and logs its
    /// droop response without steering the inverters until enabled.
    pub allow_fast_fcr: bool,
    /// How long before activation SOC preparation starts (seconds).
    pub prepare_lead_secs: u32,
    /// Zero-response half-band around 50.00 Hz for FCR-N (Hz).
    pub fcr_deadband_hz: f64,
    /// FCR-D release hysteresis beyond the 49.9 / 50.1 Hz thresholds (Hz).
    pub fcr_hysteresis_hz: f64,
    /// Symmetric dither amplitude on FCR-N (W, 0 = off).
    pub fcr_dither_w: i32,
    /// Controller tick interval when idle / in slow modes, ms (250..=5000).
    pub tick_ms: u64,
    /// Controller, policy and frequency-poll cadence while fast FCR is active,
    /// ms (250..=2000).
    pub fast_tick_ms: u64,
    /// Pass/fail tolerances for prequalification rehearsals.
    pub prequal: PrequalConfig,
    /// Aggregator contract prices (AI co-optimisation + settlement).
    pub pricing: PricingConfig,
    /// Optional aggregator webhook uplink.
    pub uplink: UplinkConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            reward_mode: RewardMode::Traditional,
            paused: false,
            max_power_w: 0,
            preempt_ev: true,
            preparation: Preparation::default(),
            ler: LerConfig::default(),
            allow_fast_fcr: false,
            prepare_lead_secs: 900,
            fcr_deadband_hz: 0.05,
            fcr_hysteresis_hz: 0.02,
            fcr_dither_w: 0,
            tick_ms: 1000,
            fast_tick_ms: 1000,
            prequal: PrequalConfig::default(),
            pricing: PricingConfig {
                expected_fcr_throughput_w: 200.0,
                ..Default::default()
            },
            uplink: UplinkConfig::default(),
        }
    }
}

impl Config {
    pub fn clamp(&mut self) {
        self.max_power_w = self
            .max_power_w
            .clamp(0, crate::config::MAX_BATTERY_POWER_W);
        self.preparation.upper_percent = self.preparation.upper_percent.clamp(1.0, 100.0);
        self.preparation.lower_percent = self.preparation.lower_percent.clamp(0.0, 99.0);
        if self.preparation.lower_percent > self.preparation.upper_percent {
            std::mem::swap(
                &mut self.preparation.lower_percent,
                &mut self.preparation.upper_percent,
            );
        }
        self.ler.min_endurance_minutes = self.ler.min_endurance_minutes.clamp(1, 240);
        self.ler.soc_margin_percent = self.ler.soc_margin_percent.clamp(0.0, 20.0);
        self.prepare_lead_secs = self.prepare_lead_secs.clamp(60, 86_400);
        self.fcr_deadband_hz = self.fcr_deadband_hz.clamp(0.0, 0.09);
        self.fcr_hysteresis_hz = self.fcr_hysteresis_hz.clamp(0.0, 0.1);
        self.fcr_dither_w = self.fcr_dither_w.clamp(0, 200);
        self.tick_ms = self.tick_ms.clamp(250, 5000);
        self.fast_tick_ms = self.fast_tick_ms.clamp(250, 2000);
        self.prequal.max_rise_secs = self.prequal.max_rise_secs.clamp(0.5, 300.0);
        self.prequal.max_steady_error_percent =
            self.prequal.max_steady_error_percent.clamp(0.5, 50.0);
        self.prequal.min_availability_percent =
            self.prequal.min_availability_percent.clamp(50.0, 100.0);
        self.pricing.fcr_capacity_eur_per_kw_h = self.pricing.fcr_capacity_eur_per_kw_h.max(0.0);
        self.pricing.fcr_energy_eur_per_kwh = self.pricing.fcr_energy_eur_per_kwh.max(0.0);
        self.pricing.mfrr_capacity_eur_per_kw_h = self.pricing.mfrr_capacity_eur_per_kw_h.max(0.0);
        self.pricing.mfrr_energy_eur_per_kwh = self.pricing.mfrr_energy_eur_per_kwh.max(0.0);
        self.pricing.expected_fcr_throughput_w =
            self.pricing.expected_fcr_throughput_w.clamp(0.0, 5000.0);
        self.uplink.interval_secs = self.uplink.interval_secs.clamp(10, 3600);
    }
}
