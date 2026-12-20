// SPDX-License-Identifier: GPL-3.0-only
//
// Domain types for grid rewards / frequency regulation (FCR / mFRR).
// Everything in `app/src/gridrewards/` is specific to grid rewards and can be
// deleted as a unit (see `mod.rs` for the exact removal steps).

use serde::{Deserialize, Serialize};

/// Balancing product kind. Numeric values match the vendor firmware's
/// `frr/const.FcrKind` / `MCUFcrKind` (`uint16`) and the MQTT
/// `set_fcr_schedule` / `set_mfrr_schedule` `kind` field.
///
/// Direction note (verified against `DUpFcrEntity.calcNormalActivatePower`
/// @ 0x5b59e8 and `DDownFcrEntity.calcNormalActivatePower` @ 0x5b4ea8):
/// - **Up** (`FcrDUp = 3`, `MfrrUp = 11`): frequency *below* the deadband →
///   **discharge** into the grid (negative watts in `lce`'s `+ = charge` convention).
/// - **Down** (`FcrDDown = 2`, `MfrrDown = 12`): frequency *above* the deadband →
///   **charge** from the grid (positive watts in `lce`).
///
/// Caveat from `docs/GRID_REWARDS.md`: the vendor's `FcrKind.ToFcrState` maps
/// `2 → 3 (FcrDUp)` and `3 → 4 (FcrDDown)` while `FcrKind.String()` labels
/// `2 = "fcr-d down"` and `3 = "fcr-d up"`. The physical power direction is
/// unambiguous in the disassembly; the APK's `RegulateFrequencyStateType` names
/// (`3 = FcrDUp`, `4 = FcrDDown`) follow upward/downward *frequency* deviation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FcrKind {
    #[default]
    Off,
    FcrN,
    FcrDDown,
    FcrDUp,
    MfrrUp,
    MfrrDown,
    FcrDComplex,
}

impl FcrKind {
    pub fn from_vendor_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => FcrKind::Off,
            1 => FcrKind::FcrN,
            2 => FcrKind::FcrDDown,
            3 => FcrKind::FcrDUp,
            11 => FcrKind::MfrrUp,
            12 => FcrKind::MfrrDown,
            100 => FcrKind::FcrDComplex,
            _ => return None,
        })
    }

    pub fn vendor_u8(self) -> u8 {
        match self {
            FcrKind::Off => 0,
            FcrKind::FcrN => 1,
            FcrKind::FcrDDown => 2,
            FcrKind::FcrDUp => 3,
            FcrKind::MfrrUp => 11,
            FcrKind::MfrrDown => 12,
            FcrKind::FcrDComplex => 100,
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-")
            .as_str()
        {
            "off" | "none" | "stop" => Some(FcrKind::Off),
            "fcr-n" | "fcrn" | "n" => Some(FcrKind::FcrN),
            "fcr-d-down" | "fcrddown" | "ddown" | "down" => Some(FcrKind::FcrDDown),
            "fcr-d-up" | "fcr-dup" | "dup" | "up" => Some(FcrKind::FcrDUp),
            "mfrr-up" | "mfrrup" => Some(FcrKind::MfrrUp),
            "mfrr-down" | "mfrrdown" => Some(FcrKind::MfrrDown),
            "fcr-d-complex" | "fcr-d-up-down" | "complex" => Some(FcrKind::FcrDComplex),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FcrKind::Off => "off",
            FcrKind::FcrN => "fcr-n",
            FcrKind::FcrDDown => "fcr-d down",
            FcrKind::FcrDUp => "fcr-d up",
            FcrKind::MfrrUp => "mfrr-up",
            FcrKind::MfrrDown => "mfrr-down",
            FcrKind::FcrDComplex => "fcr-d complex",
        }
    }

    pub fn is_fcr(self) -> bool {
        matches!(
            self,
            FcrKind::FcrN | FcrKind::FcrDDown | FcrKind::FcrDUp | FcrKind::FcrDComplex
        )
    }

    pub fn is_mfrr(self) -> bool {
        matches!(self, FcrKind::MfrrUp | FcrKind::MfrrDown)
    }

    pub fn is_balancing(self) -> bool {
        self.is_fcr() || self.is_mfrr()
    }

    /// Whether this product needs discharge headroom (energy above the floor)
    /// to deliver its service.
    pub fn needs_discharge_headroom(self) -> bool {
        matches!(
            self,
            FcrKind::FcrN | FcrKind::FcrDUp | FcrKind::FcrDComplex | FcrKind::MfrrUp
        )
    }

    /// Whether this product needs charge headroom (room below the ceiling)
    /// to absorb energy.
    pub fn needs_charge_headroom(self) -> bool {
        matches!(
            self,
            FcrKind::FcrN | FcrKind::FcrDDown | FcrKind::FcrDComplex | FcrKind::MfrrDown
        )
    }
}

/// Lifecycle state of the balancing controller (mirrors the vendor's
/// `fcrctrl.Status`: Off / Idle / Preparing / Activated / Busy / Error).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalancingState {
    #[default]
    Off,
    Idle,
    Preparing,
    Activated,
    Busy,
    Error,
}

impl BalancingState {
    pub fn label(self) -> &'static str {
        match self {
            BalancingState::Off => "off",
            BalancingState::Idle => "idle",
            BalancingState::Preparing => "preparing",
            BalancingState::Activated => "activated",
            BalancingState::Busy => "busy",
            BalancingState::Error => "error",
        }
    }

    /// E2E `0x45` `RegulateFrequencyStateType` value (APK `Mcu.java`) for
    /// compatibility with vendor-shaped consumers.
    pub fn e2e_state(self, kind: FcrKind, has_error: bool) -> u16 {
        if has_error || self == BalancingState::Error {
            return 0;
        }
        match self {
            BalancingState::Off | BalancingState::Idle => 0,
            BalancingState::Preparing | BalancingState::Busy => 1, // OnHold
            BalancingState::Error => 0,
            BalancingState::Activated => match kind {
                FcrKind::FcrN => 2,
                FcrKind::FcrDDown => 3,
                FcrKind::FcrDUp => 4,
                FcrKind::FcrDComplex => 5,
                FcrKind::MfrrUp => 6,
                FcrKind::MfrrDown => 7,
                FcrKind::Off => 0,
            },
        }
    }
}

/// Reward programme mode (`settings.FcrRewardsModeType` in the vendor app).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewardMode {
    /// Execute scheduled balancing windows alongside the normal price planner.
    #[default]
    Traditional,
    /// Reserve headroom/capacity for balancing and co-optimise with prices.
    Ai,
}

/// Optional pre-activation SOC conditioning (`PreVppPowerParams` /
/// `PreparationUpperLimit` / `PreparationLowerLimit` in the vendor firmware).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Preparation {
    pub enabled: bool,
    /// Target upper SOC bound (%) for products that discharge (Up / FCR-N).
    pub upper_percent: f64,
    /// Target lower SOC bound (%) for products that charge (Down).
    pub lower_percent: f64,
}

impl Default for Preparation {
    fn default() -> Self {
        Self {
            enabled: false,
            upper_percent: 80.0,
            lower_percent: 40.0,
        }
    }
}

/// A scheduled balancing task (FCR window or mFRR activation).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub kind: FcrKind,
    /// Contracted power, whole-bank watts (> 0). For `FcrDComplex`, total
    /// symmetric capacity unless `down_power_w` is given.
    pub max_power_w: i32,
    /// Separate downward (charge) capacity for `FcrDComplex`, W.
    #[serde(default)]
    pub down_power_w: Option<i32>,
    /// Window start (unix seconds). For mFRR, the quarter-hour delivery start
    /// (`start_time`); defaults to `activation_unix` when omitted.
    pub start_unix: i64,
    /// Window end (unix seconds).
    pub end_unix: i64,
    /// mFRR activation time (`activation_time`, unix seconds). When 0, uses
    /// `start_unix`. Must be ≥ 6 minutes ahead when the task is created so the
    /// unit can prepare, matching the vendor's quarter-hour activation rule.
    #[serde(default)]
    pub activation_unix: i64,
    #[serde(default)]
    pub ramp_up_secs: u32,
    #[serde(default)]
    pub ramp_down_secs: u32,
    #[serde(default)]
    pub preparation: Preparation,
    /// Abort/stop an mFRR task (`kind = 0` in the vendor's mFRR command).
    #[serde(default)]
    pub stop: bool,
    /// Compute and journal without actuating (overrides nothing; useful for
    /// rehearsing a schedule while `dry_run` is observed in Status).
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub aborted: bool,
    #[serde(default)]
    pub created_unix: u64,
    /// Settlement accumulator (persisted so a restart does not lose delivered Wh).
    #[serde(default)]
    pub metering: crate::gridrewards::metering::TaskMetering,
    /// True once the finished/aborted task has been written to the
    /// append-only settlement log (so it is settled exactly once).
    #[serde(default)]
    pub settled: bool,
    /// Runtime FCR-D activation hysteresis latch (reset on restart).
    #[serde(skip)]
    pub latch: crate::gridrewards::fcr::FcrLatch,
}

impl Task {
    pub fn effective_activation(&self) -> i64 {
        if self.activation_unix > 0 {
            self.activation_unix
        } else {
            self.start_unix
        }
    }

    pub fn is_finished(&self, now: i64) -> bool {
        self.aborted || now >= self.end_unix
    }
}

/// What the grid-rewards controller asks the shared policy engine to do right
/// now. Consumed through `policy::PolicySource::external_directive`; the
/// policy engine remains the single writer to the bus and still applies fuse,
/// hard-limit and protection-derate gates on top.
#[derive(Clone, Debug)]
pub struct Directive {
    pub watts: i32,
    pub reason: String,
    pub inhibit_sleep: bool,
    pub preempt_ev: bool,
    pub updated_unix: u64,
    /// Use the actuator's real-time write lane (FCR droop modulation).
    pub fast: bool,
}

/// Serialisable status mirrored into `telemetry::State.gridrewards` for the
/// web UI, SSE, REST `/api/v1/status` and MQTT/Home Assistant discovery.
/// When the feature is disabled, optional fields stay `None` (skipped in JSON)
/// so an installation that never uses grid rewards publishes no extra topics.
impl From<Directive> for crate::policy::ExternalDirective {
    fn from(d: Directive) -> Self {
        Self {
            source: "gridrewards".into(),
            watts: d.watts,
            reason: d.reason,
            inhibit_sleep: d.inhibit_sleep,
            updated_unix: d.updated_unix,
            fast: d.fast,
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward_mode: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_start_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setpoint_w: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub preempt_ev: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soc_lower_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soc_upper_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2e_state: Option<u16>,
    /// Whether the active task is a fast frequency-droop product (FCR).
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast: bool,
    /// True while a fast-FCR window (or live prequalification run) is
    /// actively modulating the inverters on the fast lane.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast_active: bool,
    /// Policy/poll cadence requested while `fast_active`, ms (0 = normal).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub fast_tick_ms: u64,
    /// Active task's on-target availability so far, %.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_freq_hz: Option<f64>,
    /// Duration of the most recent 3-phase setpoint write, ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_write_ms: Option<f64>,
    /// Prequalification rehearsal status/report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prequal: Option<crate::gridrewards::prequal::PrequalStatus>,
    /// Aggregator uplink status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uplink: Option<crate::gridrewards::uplink::UplinkStatus>,
    /// Cumulative settled net revenue across the settlement log, EUR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_net_eur: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
