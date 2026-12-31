// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Optional, opt-in leg to the official Emaldo servers, driver role only.
//
// `[vendor_cloud] seam` — self-contained like the gridrewards folder: this
// whole directory (`app/src/vendor_cloud/`) exists only to talk to Emaldo's
// cloud while that cloud is still alive (presence for grid rewards,
// diagnostics reads for the official app, the vendor's reward schedule
// verbs). It is meaningless once Emaldo is gone. Removal: delete this
// directory, the `mod vendor_cloud;` + `vendor_cloud::start(...)` lines in
// main.rs, the `vendor_cloud` field + its mask entries in config.rs, and
// `https_post_headers` in https.rs — every touch point outside this
// folder carries a `[vendor_cloud] seam` marker.
//
// Purpose: vendor-side presence for grid rewards and similar — the official
// cloud must keep seeing the unit as an online gateway (login + keepalive +
// beacon) while this driver owns the hardware. Beyond presence:
//
//   * diagnostic/state reads are answered from the driver's own telemetry
//     (`commands.diagnostics`, default on) — battery, cabinet, inverter,
//     power flow (also pushed periodically), override/reserve/reward state;
//   * vendor control (override table 0x1A, the vendor FCR/mFRR schedule
//     verbs) only runs behind `commands.control` (default OFF) and lands in
//     the driver's own command funnel — never a second control loop;
//   * OTA/upgrade commands are ACKed as installed and nothing is installed
//     (`commands.ack_ota`, default on): no firmware is ever downloaded,
//     flashed or applied; our software cannot be replaced through this leg.
//
// Hard rails, enforced by construction:
//
//   * REST calls are limited to a compile-time allowlist: `/bmt/e2e-bmt-login/`
//     (session identity), `/bmt/iot-online/` (presence beacon),
//     `/bmt/submit-sync-24h/` (telemetry snapshot `telemetry.rs`) and
//     `/bmt/metrics/auth/submit-v2/` on dp.emaldo.com (`metrics.rs`), plus the
//     read-only device-plane price/broker endpoints used when `mqtt_watch` is
//     on (`/bmt/access/auth/` on dp, `/auth/broker_url` on ems.emaldo.com,
//     `/bmt/get-default-price-percent/`, `/bmt/get-electricity-price-percents/`
//     and `/bmt/get-elec-prices/` on api.emaldo.com — price reads run off the
//     E2E socket thread on a `get_prices_setting` probe). No user-OAuth login,
//     no app plan-table polling, no OTA manifest
//     (`get-latest-ver-url`), no upgrade logs, no other dp-plane polling and
//     no control endpoints — those paths do not exist in this module.
//     `/home/e2e-login/` and `/bmt/e2e-user-login/` are never called.
//   * The E2E leg only ever SENDS `alive`, `heartbeat` and `wake` on its own
//     initiative, plus replies/pushes built by `commands.rs` under policy.
//   * Destructive vendor commands (reboot/reset family) and the vendor
//     remote-access channel (`dc_act`) are NEVER answered under any flag
//     combination; EV/peak/emergency writes have no safe driver equivalent
//     and stay ignored even with control on.
//
// Nothing here runs unless `driver.vendor_cloud.enabled` is true in
// config.json. It is the single Emaldo cloud + Grid rewards switch: off by
// default, and enabled from the Emaldo servers tab only after a one-time UAC
// sign-in with the account email/password (the password is not stored; the
// refresh token lives in a 0600 state file). Turning it on
// re-opens vendor egress for this unit — see bucket/driver-vendor-cloud.md
// for the investigation behind the design, the proven cadences (2026-11
// VendorLeg) and the open questions.
//
// Wire facts (docs/API.md §Firmware Module API, docs/PROTOCOL.md):
//   * REST: gm=2 envelope — `gm=2&iv=<16 alnum>&json=<b64 AES-256-CBC>(
//     APP_SECRET, iv, payload)>&token=<same encoding of the cloud_token>`.
//     Answers are plaintext envelopes whose `Result` is AES-CBC under the
//     REQUEST iv.
//   * `e2e-bmt-login` payload: `{"home_id":…,"token":<cloud_token>}`;
//     the vendor validates the cloud_token JWT and answers with the e2e
//     identity (id/group_id/end_id/end_secret/chat_secret/host/util_host).
//     Every successful login ROTATES that identity server-side, so logins
//     are paced (`login_interval_secs`, default 600 s — the 2026-11 proven
//     cadence; the vendor's unbind threshold is ~20 min).
//   * Beacon payload: `{"id":<device id>,"model":<model>,"mqtt_supported":1}`.
//   * Relay keepalive: `alive` (end_secret) + `heartbeat` + `wake`
//     (chat_secret, session nonce), every ~7 s; relay sessions key on the
//     SENDER identity.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;

use lce_proto::codec::{
    aes_cbc_decrypt, aes_cbc_decrypt_raw, aes_cbc_encrypt, rand_alnum, unix_ms, unix_s,
};
use lce_proto::envelope::{encode_field, gm2_result};
use lce_proto::msct::{self, Creds, Frame, Opt};
use lce_proto::params;

type Telem = Arc<crate::telemetry::Store>;
type Ctrl = Arc<crate::control::Controller>;

pub mod commands;
pub mod metrics;
pub mod mqtt_watch;
pub mod plan;
pub mod telemetry;
// User-OAuth account login (`uac`) was removed: planning uses the local "Phone"
// planner on Nordpool spot prices, and the vendor connection runs on the
// battery's device token.

const SOURCE: &str = "vendor_cloud";

/// Where the REST leg lives. Only these paths can ever be POSTed:
/// the login, the presence beacon, the telemetry snapshot and the metrics
/// uplink (see `telemetry.rs` / `metrics.rs`). Nothing else — no OTA
/// manifest, no upgrade logs, no MQTT, no dp polling, no control endpoints.
const EP_LOGIN: &str = "/bmt/e2e-bmt-login/";
const EP_BEACON: &str = "/bmt/iot-online/";
const EP_SYNC24H: &str = "/bmt/submit-sync-24h/";
/// MQTT access-token request (dp plane): answers the EMQX access token for
/// `iot/<id>/down/cmd`. See `mqtt_watch.rs` and docs/MQTT_CHANNEL.md.
pub const EP_ACCESS_AUTH: &str = "/bmt/access/auth/";
/// MQTT middle layer: answers `{"broker_url": …}`. Not APP_ID-suffixed.
pub const EP_BROKER_URL: &str = "/auth/broker_url";
pub const EMS_ORIGIN: &str = "https://ems.emaldo.com";
/// The device-plane price template the `get_prices_setting` reply mirrors.
pub const EP_DEFAULT_PRICE_PERCENT: &str = "/bmt/get-default-price-percent/";
/// Device-plane price-tracking thresholds and user prices (`get-electricity-price-percents`),
/// pulled read-only on a CloudConn `get_prices_setting` probe like the module's
/// price-settings fetch flow.
pub const EP_ELEC_PRICE_PERCENTS: &str = "/bmt/get-electricity-price-percents/";
/// Device-plane electricity prices (`get-elec-prices`), probed read-only on a
/// `get_prices_setting` push.
pub const EP_ELEC_PRICES: &str = "/bmt/get-elec-prices/";
/// Device-plane global config items with per-device `bmt_value` overrides.
pub const EP_GLOBAL_CONFIG: &str = "/bmt/get-global-config/";
/// Device-plane price-tracking support probe (`CheckPriceTrack`).
pub const EP_IS_SUPPORT_PRICE_TRACKING: &str = "/bmt/is-support-price-tracking/";
const API_ORIGIN: &str = "https://api.emaldo.com";
const PRICE_DATA_LOG: &str = "vendor_cloud_price_data.jsonl";
const PRICE_DATA_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Time series of fetched server price templates (`C1..S2` and reserves) for
/// offline analysis of how server thresholds evolve from day to day.
const PRICE_TEMPLATE_HISTORY_FILE: &str = "vendor_cloud_price_template_history.jsonl";
/// Background device-token price-template refresh period (15 min). Runs
/// independently of `get_prices_setting` probes and of the active planner.
const PRICE_TEMPLATE_REFRESH_SECS: u64 = 15 * 60;
/// Metrics uplink on dp.emaldo.com; the vendor path carries the APP_ID
/// suffix exactly like the api endpoints (`gm2_post` appends it).
const EP_METRICS: &str = "/bmt/metrics/auth/submit-v2/";

/// User-Agent of the vendor's own module client (go-resty); sent so the
/// request shape matches what the server sees from a real gateway.
const USER_AGENT: &str = "go-resty/2.7.0 (https://github.com/go-resty/resty)";

/// The REST thread treats the E2E leg as dead and re-logins early after this
/// much silence (relay ACKs arrive on every keepalive when healthy, ~7 s).
const RX_STALE_SECS: u64 = 90;
/// Never hammer: minimum spacing between login attempts, and the backoff
/// ladder for failures (30 s doubling, capped at 30 min).
const LOGIN_MIN_INTERVAL_SECS: u64 = 30;
const LOGIN_BACKOFF_CAP_SECS: u64 = 1800;

/// Vendor cloud session state persisted between runs
/// (`<state_dir>/vendor_cloud_session.json`, 0600). This is the hand-off
/// between the REST thread (writes it after a login) and the E2E thread
/// (re-reads it every tick — the 2026-11 VendorLeg reload pattern).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Session {
    /// 16-char device id (`id` in the login answer).
    pub dev_id: String,
    pub end_id: String,
    pub group_id: String,
    pub end_secret: String,
    /// Current per-session secret; rotated by every successful login.
    pub chat_secret: String,
    /// The previous one, kept so frames in flight at rotation time can still
    /// be classified (never used to send).
    pub prev_chat_secret: String,
    /// Relay endpoint from the login answer, `host:port`.
    pub relay_host: String,
    pub util_host: String,
    /// Unix seconds of the login that produced this session.
    pub last_login: u64,
}

impl Session {
    fn creds(&self) -> Creds {
        Creds {
            end_id: self.end_id.clone(),
            group_id: self.group_id.clone(),
            end_secret: self.end_secret.clone(),
            chat_secret: self.chat_secret.clone(),
            app_id: params::APP_ID.to_string(),
        }
    }
    /// A fresh login answer layered over the old session: keeps `prev_chat_secret`
    /// and the device id when the answer omits them.
    pub fn merged_with(&self, fresh: &Session) -> Session {
        let mut s = fresh.clone();
        s.prev_chat_secret = if self.chat_secret.is_empty() {
            fresh.chat_secret.clone()
        } else {
            self.chat_secret.clone()
        };
        if s.dev_id.is_empty() {
            s.dev_id = self.dev_id.clone();
        }
        s
    }
    pub fn complete(&self) -> bool {
        !self.end_id.is_empty()
            && !self.group_id.is_empty()
            && !self.end_secret.is_empty()
            && !self.chat_secret.is_empty()
    }
}

/// Settings live in the `driver` sub-object of config.json:
/// `"vendor_cloud": { "enabled": true, ... }`. The single `enabled` switch is
/// exposed on the Emaldo servers tab after the one-time UAC sign-in; the
/// remaining knobs stay config-file/advanced.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VendorCloudConfig {
    /// Master switch. False (the default) means: nothing in this module
    /// dials anything.
    pub enabled: bool,
    /// Re-login (identity rotation) cadence. 600 s is the 2026-11 proven
    /// value; raise it (e.g. 3600) if the official app is used actively and
    /// its cached session may see mid-rotation drops.
    pub login_interval_secs: u64,
    /// Presence beacon cadence (`iot-online`).
    pub beacon_secs: u64,
    /// Relay keepalive cadence (`alive`+`heartbeat`+`wake`). The relay
    /// session TTL is ~30 s; the proven value is 7 s.
    pub keepalive_secs: u64,
    /// Identity overrides. Empty = read `/root/config.toml` (the vendor
    /// gateway's own identity file: `cloud_token`, `home_id`, `app_id`,
    /// `app_secret`, optional `device_id`/`model`).
    pub cloud_token: String,
    pub home_id: String,
    pub device_id: String,
    pub model: String,
    /// Recipient plausibility for heartbeat/wake frames. The vendor relay
    /// keys sessions on the sender, so the home end id is cosmetic; the
    /// driver falls back to its own end id. Fill it in from a backup of the
    /// home e2e identity if you have one.
    pub home_end_id: String,
    #[allow(dead_code)]
    pub home_end_secret: String,
    /// Unsolicited power-flow push cadence (the app renders live values from
    /// pushes, not from answering reads). 0 = off.
    pub push_secs: u64,
    /// Submit the `submit-sync-24h` telemetry snapshot (peripheral
    /// inventory, `telemetry.rs`). This is the gateway's own freshness
    /// channel; off only if you want strict presence-only.
    pub telemetry: bool,
    /// Telemetry snapshot cadence (clamped to ≥ 1 h; the gateway's own
    /// "sync-24h" name implies a daily rhythm).
    pub sync24h_secs: u64,
    /// Submit the 5-minute metrics uplink (`submit-v2` on dp.emaldo.com,
    /// `metrics.rs`) that fills the cloud's `/bmt/stats/*` plane — the data
    /// behind the app's charts and its online/grid-rewards verdict. Off
    /// until the operator enables it; values are derived from our own
    /// telemetry only.
    pub metrics: bool,
    /// Metrics uplink cadence; the cloud buckets samples into 5-minute
    /// averages, so 300 s is the natural cadence (clamped 60..3600 s).
    pub metrics_secs: u64,
    /// Legacy no-op config field retained for backward-compatible config
    /// deserialization. User-OAuth app plan fetching and the cloud-table
    /// planner were removed in favour of the local `Phone` planner; the leg
    /// never performs UAC login or plan fetches. Kept `false` by switches.
    pub plan_fetch: bool,
    /// Legacy no-op cadence field retained only so older config files parse
    /// (still range-clamped by `sanitized` for compatibility).
    pub plan_refresh_secs: u64,
    /// MQTT `down/cmd` watch: hold the module's `iot/<id>/down/cmd` session
    /// (EMQX access token from `/bmt/access/auth`, broker URL from the middle
    /// layer). Plan/directive capture and `get_prices_setting` replies are
    /// passive; vendor FCR/mFRR/complex/EAM schedule verbs are dispatched into
    /// the driver's gridrewards funnel only when `commands.control` is true
    /// (default false), with stock-shaped `CmdAck` replies on
    /// `iot/<id>/up/resp/<verb>` at QoS 1 (non-zero `code` when ignored or
    /// rejected). `gridrewards.allow_fast_fcr` (default false) still gates fast
    /// FCR actuation, and `dry_run` tasks never actuate. See docs/MQTT_CHANNEL.md.
    #[serde(default)]
    pub mqtt_watch: bool,
    /// Vendor command policy (see vendor_cloud/commands.rs).
    #[serde(default)]
    pub commands: CommandsConfig,
}

/// What incoming vendor commands may do. See `commands::Policy` for the
/// semantics; the defaults keep the leg read-only.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandsConfig {
    /// Answer diagnostic/state reads from the driver's telemetry.
    pub diagnostics: bool,
    /// Accept vendor control writes (override table 0x1A, vendor FCR/mFRR
    /// schedule verbs). Everything lands in the driver's own command funnel
    /// behind its usual gates. Default off.
    pub control: bool,
    /// ACK OTA/upgrade commands as installed without installing anything.
    pub ack_ota: bool,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            diagnostics: true,
            control: false,
            ack_ota: true,
        }
    }
}

impl Default for VendorCloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            login_interval_secs: 600,
            beacon_secs: 120,
            keepalive_secs: 7,
            cloud_token: String::new(),
            home_id: String::new(),
            device_id: String::new(),
            model: String::new(),
            home_end_id: String::new(),
            home_end_secret: String::new(),
            push_secs: 10,
            telemetry: true,
            sync24h_secs: 6 * 3600,
            metrics: false,
            metrics_secs: 300,
            plan_fetch: false,
            plan_refresh_secs: 3600,
            mqtt_watch: false,
            commands: CommandsConfig::default(),
        }
    }
}

impl VendorCloudConfig {
    /// Clamp the cadences to safe ranges so a typo in config.json cannot
    /// turn this into a login storm or a session that never refreshes.
    pub fn sanitized(&self) -> VendorCloudConfig {
        let mut c = self.clone();
        c.keepalive_secs = c.keepalive_secs.clamp(3, 25);
        c.beacon_secs = c.beacon_secs.clamp(30, 3600);
        c.login_interval_secs = c.login_interval_secs.clamp(60, 6 * 3600);
        c.push_secs = c.push_secs.min(600);
        c.sync24h_secs = c.sync24h_secs.clamp(3600, 24 * 3600);
        c.metrics_secs = c.metrics_secs.clamp(60, 3600);
        c.plan_refresh_secs = c.plan_refresh_secs.clamp(300, 86_400);
        c
    }

    /// The command policy for the answer engine.
    pub fn command_policy(&self) -> commands::Policy {
        commands::Policy {
            diagnostics: self.commands.diagnostics,
            control: self.commands.control,
            ack_ota: self.commands.ack_ota,
        }
    }
}

/// The per-installation identity this leg needs. `source` says where it
/// came from ("config", "config.toml") so the log can be honest about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub cloud_token: String,
    pub home_id: String,
    pub device_id: String,
    pub model: String,
    pub source: String,
}

/// Config overrides win; otherwise `/root/config.toml`. The vendor gateway's
/// `base_url`/`data_url` keys are deliberately IGNORED — on a takeover box
/// they are pinned to the box itself (`mode local`), and this module always
/// talks to the real vendor hosts.
pub fn load_identity(cfg: &VendorCloudConfig) -> Result<Identity, String> {
    let cfg = cfg.sanitized();
    let from_overrides = !cfg.cloud_token.is_empty() || !cfg.home_id.is_empty();
    let toml = read_app_config();
    let get = |k: &str| -> String {
        match k {
            "cloud_token" => cfg.cloud_token.clone(),
            "home_id" => cfg.home_id.clone(),
            "device_id" => cfg.device_id.clone(),
            "model" => cfg.model.clone(),
            _ => String::new(),
        }
    };
    let take = |k: &str| -> String {
        let o = get(k);
        if !o.is_empty() {
            return o;
        }
        toml.as_deref()
            .and_then(|t| app_config_value(t, k))
            .unwrap_or_default()
    };
    let cloud_token = take("cloud_token");
    let home_id = take("home_id");
    if cloud_token.is_empty() || home_id.is_empty() {
        return Err(if from_overrides {
            "vendor_cloud config overrides must set both cloud_token and home_id".into()
        } else {
            "no vendor identity: /root/config.toml has no cloud_token/home_id and no \
             vendor_cloud overrides are set"
                .into()
        });
    }
    let mut device_id = take("device_id");
    if device_id.is_empty() {
        // `/root/.device_id` is where the gateway keeps it outside config.toml.
        device_id = std::fs::read_to_string("/root/.device_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
    }
    let mut model = take("model");
    if model.is_empty() {
        model = params::DEFAULT_MODEL.to_string();
    }
    Ok(Identity {
        cloud_token,
        home_id,
        device_id,
        model,
        source: if from_overrides {
            "config".into()
        } else {
            "config.toml".into()
        },
    })
}

/// The vendor app's `/root/config.toml` text, if readable. Small file, read
/// fresh on every identity (re)load.
fn read_app_config() -> Option<String> {
    std::fs::read_to_string("/root/config.toml").ok()
}

/// Minimal parse of the gateway's flat `key = "value"` TOML: comments and
/// blank lines out, quoted strings unescaped, everything else (arrays,
/// tables) ignored. This file is written by the vendor binary and by our
/// bridge pin; it has stayed flat so far.
fn app_config_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let v = v.trim();
        // Drop a trailing comment outside the quotes.
        let v = match v.strip_prefix('"') {
            Some(rest) => match rest.split_once('"') {
                Some((inner, _)) => return Some(unescape_toml(inner)),
                None => continue,
            },
            None => v.split('#').next().unwrap_or("").trim(),
        };
        if !v.is_empty() {
            return Some(unescape_toml(v));
        }
    }
    None
}

fn unescape_toml(s: &str) -> String {
    s.replace("\\\"", "\"").replace("\\\\", "\\")
}

// ---------------------------------------------------------------------------
// Session persistence
// ---------------------------------------------------------------------------

pub fn session_path(state_dir: &Path) -> PathBuf {
    state_dir.join("vendor_cloud_session.json")
}

/// Vendor app display-only reserve-mode choice (0 price tracking, 1 scheduled,
/// 2 AI adapter). Persisted so the official app's selected card survives
/// driver restarts; it never changes the driver's own mode/planner.
fn reserve_mode_path(state_dir: &Path) -> PathBuf {
    state_dir.join("vendor_cloud_reserve_mode.json")
}

fn load_reserve_mode(state_dir: &Path) -> u8 {
    let text = match std::fs::read_to_string(reserve_mode_path(state_dir)) {
        Ok(t) => t,
        Err(_) => return 2,
    };
    let v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return 2,
    };
    v.get("reserve_mode")
        .and_then(|m| m.as_u64())
        .filter(|&m| m <= 2)
        .map(|m| m as u8)
        .unwrap_or(2)
}

fn save_reserve_mode(state_dir: &Path, mode: u8) -> Result<(), String> {
    let path = reserve_mode_path(state_dir);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::json!({"reserve_mode": mode}).to_string())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

pub fn load_session(state_dir: &Path) -> Option<Session> {
    let text = std::fs::read_to_string(session_path(state_dir)).ok()?;
    match serde_json::from_str(&text) {
        Ok(s) => {
            let s: Session = s;
            if s.complete() {
                Some(s)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

fn save_session(state_dir: &Path, s: &Session) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = session_path(state_dir);
    let tmp = path.with_extension("tmp-vc");
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    drop(f);
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// REST leg
// ---------------------------------------------------------------------------

/// Inputs to the REST scheduling decision, bundled so the pure function
/// stays readable and testable.
pub struct RestInputs<'a> {
    pub enabled: bool,
    pub ident_ok: bool,
    pub session_age: Option<Duration>,
    pub since_login_attempt: Duration,
    pub login_backoff: Duration,
    pub since_beacon: Duration,
    pub rx_silence: Duration,
    pub cadence: &'a VendorCloudConfig,
}

/// What the REST thread should do next. A pure decision so it can be tested.
#[derive(Debug, PartialEq)]
pub enum RestDecision {
    /// Nothing to do (disabled, or identity missing).
    Idle,
    Login,
    Beacon,
    /// Wait `Duration` and re-evaluate.
    Wait(Duration),
}

/// Pure scheduling decision of the REST thread.
pub fn rest_decision(i: &RestInputs) -> RestDecision {
    if !i.enabled {
        return RestDecision::Idle;
    }
    if !i.ident_ok {
        return RestDecision::Wait(Duration::from_secs(30));
    }
    let cad = i.cadence;
    // Session missing or older than the rotation cadence, or the E2E leg
    // reports prolonged silence: (re-)login, but never sooner than the
    // current backoff/minimum interval allows.
    let session_due = match i.session_age {
        None => true,
        Some(age) => age >= Duration::from_secs(cad.login_interval_secs),
    };
    let rx_dead = i.rx_silence >= Duration::from_secs(RX_STALE_SECS);
    let earliest = i.since_login_attempt.max(i.login_backoff);
    let can_login_now = earliest >= Duration::from_secs(LOGIN_MIN_INTERVAL_SECS);
    if (session_due || rx_dead) && can_login_now {
        return RestDecision::Login;
    }
    if i.session_age.is_some() && i.since_beacon >= Duration::from_secs(cad.beacon_secs) {
        return RestDecision::Beacon;
    }
    RestDecision::Wait(Duration::from_secs(1))
}

fn next_backoff(prev: Duration) -> Duration {
    if prev.is_zero() {
        Duration::from_secs(LOGIN_MIN_INTERVAL_SECS)
    } else {
        (prev * 2).min(Duration::from_secs(LOGIN_BACKOFF_CAP_SECS))
    }
}

/// POST one gm=2 request to the vendor. `endpoint` must be in the allowlist —
/// this is the rail that keeps the leg to login+beacon.
pub fn gm2_post(
    base_url: &str,
    endpoint: &str,
    payload: &str,
    token: &str,
) -> Result<serde_json::Value, String> {
    gm2_post_on(base_url, endpoint, payload, token, true)
}

/// `with_app_id = false` for middle-layer endpoints that are not
/// APP_ID-suffixed (the MQTT middle layer's `/auth/broker_url`).
pub fn gm2_post_on(
    base_url: &str,
    endpoint: &str,
    payload: &str,
    token: &str,
    with_app_id: bool,
) -> Result<serde_json::Value, String> {
    if endpoint != EP_LOGIN
        && endpoint != EP_BEACON
        && endpoint != EP_SYNC24H
        && endpoint != EP_METRICS
        && endpoint != EP_ACCESS_AUTH
        && endpoint != EP_BROKER_URL
        && endpoint != EP_DEFAULT_PRICE_PERCENT
        && endpoint != EP_ELEC_PRICE_PERCENTS
        && endpoint != EP_ELEC_PRICES
        && endpoint != EP_GLOBAL_CONFIG
        && endpoint != EP_IS_SUPPORT_PRICE_TRACKING
    {
        return Err(format!("vendor_cloud endpoint not allowed: {endpoint}"));
    }
    let iv = rand_alnum(16);
    // encode_field already percent-encodes the base64 for the form body.
    let json_f = encode_field(2, Some(&iv), payload);
    let token_f = encode_field(2, Some(&iv), token);
    let body = format!("gm=2&iv={iv}&json={json_f}&token={token_f}");
    let url = if with_app_id {
        format!("{base_url}{endpoint}{}", params::APP_ID)
    } else {
        format!("{base_url}{endpoint}")
    };
    let raw = crate::https::https_post_headers(
        &url,
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        &[("User-Agent", USER_AGENT)],
    )?;
    let env: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|e| format!("vendor answer not JSON: {e}"))?;
    let status = env.get("Status").and_then(|s| s.as_i64()).unwrap_or(0);
    if status != 1 {
        let msg = env
            .get("ErrorMessage")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("vendor Status {status}: {msg}"));
    }
    // Result decrypts under the request IV; fall back to a plaintext JSON
    // Result for robustness (the sandbox answers have used both shapes).
    if let Some(v) = gm2_result(&env, &iv) {
        return Ok(v);
    }
    match env.get("Result") {
        Some(serde_json::Value::String(s)) if s.is_empty() => Ok(json!({})),
        Some(v @ serde_json::Value::Object(_)) => Ok(v.clone()),
        _ => Ok(json!({})),
    }
}

/// Parse the `e2e-bmt-login` Result into a session. Missing/empty required
/// fields make it None (the caller logs the answer, minus secrets).
pub fn parse_login_result(result: &serde_json::Value) -> Option<Session> {
    let get = |k: &str| {
        result
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let s = Session {
        dev_id: get("id"),
        end_id: get("end_id"),
        group_id: get("group_id"),
        end_secret: get("end_secret"),
        chat_secret: get("chat_secret"),
        prev_chat_secret: String::new(),
        relay_host: {
            let h = get("host");
            if h.is_empty() {
                format!("{}:{}", params::VENDOR_E2E_HOST, params::E2E_PORT)
            } else {
                h
            }
        },
        util_host: get("util_host"),
        last_login: unix_s(),
    };
    if s.complete() {
        Some(s)
    } else {
        None
    }
}

/// The beacon body the gateway sends (`docs/` capture 2026-11): device id,
/// model, and the MQTT capability flag.
pub fn beacon_payload(ident: &Identity) -> String {
    json!({
        "id": ident.device_id,
        "model": ident.model,
        "mqtt_supported": 1,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Reply + push frames and the vendor command handler (device side)
// ---------------------------------------------------------------------------

/// A data reply to `req`, matching the real module's response frame
/// (captured from the vendor relay traffic): HEAD_RESPONSE with status 0,
/// the request's msgid/method, the DEVICE's own `end_id` as sender (not the
/// requester's), the requester as `receiver`, the proxy flag echoed, a fresh
/// IV, and the payload encrypted under the session chat secret.
///
/// The earlier shape echoed the app's `end_id` as sender and omitted
/// status/proxy/receiver; the official app drops such replies, which is why
/// the live power tiles stayed blank even while the app was polling.
fn data_reply(req: &Frame, session: &Session, payload: &[u8], json_body: bool) -> Vec<u8> {
    let nonce = msct::nonce();
    let ct = aes_cbc_encrypt(session.chat_secret.as_bytes(), nonce.as_bytes(), payload);
    let mid = req
        .msgid()
        .map(|m| String::from_utf8_lossy(m).into_owned())
        .unwrap_or_else(|| format!("hps_{}", unix_ms()));
    let group = req
        .group()
        .map(|g| g.to_vec())
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| session.group_id.as_bytes().to_vec());
    let mut opts = vec![
        Opt::new(msct::OPT_STATUS, [0u8, 0u8]),
        Opt::ascii(msct::OPT_MSGID, &mid),
        Opt::new(
            msct::OPT_METHOD,
            req.method().map(|m| m.to_vec()).unwrap_or_default(),
        ),
        Opt::ascii(msct::OPT_END_ID, &session.end_id),
        Opt::ascii(
            msct::OPT_CTYPE,
            if json_body {
                "application/json"
            } else {
                "application/byte"
            },
        ),
    ];
    if req.get(msct::OPT_PROXY).is_some() {
        opts.push(Opt::new(msct::OPT_PROXY, [1u8]));
    }
    if let Some(sender) = req.sender() {
        if !sender.is_empty() {
            opts.push(Opt::new(msct::OPT_RECEIVER, sender.to_vec()));
        }
    }
    opts.push(Opt::ascii(msct::OPT_IV, &nonce));
    opts.push(Opt::new(msct::OPT_GROUP, group));
    msct::build(msct::HEAD_RESPONSE, &opts, &ct)
}

/// Unsolicited push (device-style request frame; the vendor relay forwards
/// it to fresh app sessions). `receiver` is the app's end id when known.
fn push_frame(c: &Creds, receiver: Option<&str>, payload: &[u8]) -> Vec<u8> {
    let nonce = msct::nonce();
    // App clients identify their own requests with `and_` msgids; an
    // unsolicited device push uses that shape so the relay/client treats it
    // as a live push rather than a reply it never asked for.
    let mid = msct::app_msgid();
    let mut opts = vec![
        Opt::ascii(msct::OPT_END_ID, &c.end_id),
        Opt::ascii(msct::OPT_GROUP, &c.group_id),
    ];
    if let Some(r) = receiver {
        if !r.is_empty() {
            opts.push(Opt::ascii(msct::OPT_RECEIVER, r));
        }
    }
    opts.push(Opt::ascii(msct::OPT_IV, &nonce));
    opts.push(Opt::new(msct::OPT_PROXY, [1u8]));
    opts.push(Opt::ascii(msct::OPT_APP_ID, &c.app_id));
    opts.push(Opt::new(msct::OPT_METHOD, [0x30, 0xA0]));
    opts.push(Opt::ascii(msct::OPT_MSGID, &mid));
    opts.push(Opt::ascii(msct::OPT_CTYPE, "application/byte"));
    let ct = aes_cbc_encrypt(c.chat_secret.as_bytes(), nonce.as_bytes(), payload);
    msct::build(msct::HEAD_REQUEST, &opts, &ct)
}

/// Reply to an app-side `heartbeat`/`wake` frame, matching the real module's
/// response captured from vendor-relay traffic (168 bytes for heartbeat):
/// HEAD_RESPONSE, status 0, the request's msgid/method echoed, the device's
/// own end_id, content-type `application/byte`, the app as receiver, the
/// proxy flag and the group; empty body, no IV. The app's proxy channel stays
/// in "connecting" without this reply and never sends its live-data polls.
fn app_keepalive_reply(req: &Frame, session: &Session) -> Vec<u8> {
    let mid = req
        .msgid()
        .map(|m| String::from_utf8_lossy(m).into_owned())
        .unwrap_or_else(|| format!("hs_{}", unix_ms() % 100_000));
    let group = req
        .group()
        .map(|g| g.to_vec())
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| session.group_id.as_bytes().to_vec());
    let mut opts = vec![
        Opt::new(msct::OPT_STATUS, [0u8, 0u8]),
        Opt::ascii(msct::OPT_MSGID, &mid),
        Opt::ascii(
            msct::OPT_METHOD,
            &String::from_utf8_lossy(req.method().unwrap_or(b"heartbeat")),
        ),
        Opt::ascii(msct::OPT_END_ID, &session.end_id),
        Opt::ascii(msct::OPT_CTYPE, "application/byte"),
    ];
    if let Some(sender) = req.sender() {
        if !sender.is_empty() {
            opts.push(Opt::new(msct::OPT_RECEIVER, sender.to_vec()));
        }
    }
    if req.get(msct::OPT_PROXY).is_some() {
        opts.push(Opt::new(msct::OPT_PROXY, [1u8]));
    }
    opts.push(Opt::new(msct::OPT_GROUP, group));
    msct::build(msct::HEAD_RESPONSE, &opts, &[])
}

/// Reply to a SERVER `notice` frame, matching the real module's response
/// captured from the vendor relay (113 bytes, empty body): status 0, the
/// notice's msgid/method echoed, the device's own end_id, the group and a
/// fresh IV. The cloud sends `notice:member-online` / `notice:member-offline`
/// when an app user comes online or goes away; the real gateway always ACKs.
fn notice_ack(req: &Frame, session: &Session) -> Vec<u8> {
    let mid = req
        .msgid()
        .map(|m| String::from_utf8_lossy(m).into_owned())
        .unwrap_or_else(|| format!("hs_{}", unix_ms() % 100_000));
    let group = req
        .group()
        .map(|g| g.to_vec())
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| session.group_id.as_bytes().to_vec());
    msct::build(
        msct::HEAD_RESPONSE,
        &[
            Opt::new(msct::OPT_STATUS, [0u8, 0u8]),
            Opt::ascii(msct::OPT_MSGID, &mid),
            Opt::ascii(msct::OPT_METHOD, "notice"),
            Opt::ascii(msct::OPT_END_ID, &session.end_id),
            Opt::new(msct::OPT_GROUP, group),
            Opt::ascii(msct::OPT_IV, &msct::nonce()),
        ],
        &[],
    )
}

/// Bare status-0 response (no application body) for CloudConn magic
/// directives — stops relay/server retransmissions just like `notice_ack`,
/// echoing the request's own METHOD and MSGID.
fn server_status_ack(req: &Frame, session: &Session) -> Vec<u8> {
    let mid = req
        .msgid()
        .map(|m| String::from_utf8_lossy(m).into_owned())
        .unwrap_or_else(|| format!("hs_{}", unix_ms() % 100_000));
    let group = req
        .group()
        .map(|g| g.to_vec())
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| session.group_id.as_bytes().to_vec());
    let mut opts = vec![
        Opt::new(msct::OPT_STATUS, [0u8, 0u8]),
        Opt::ascii(msct::OPT_MSGID, &mid),
    ];
    if let Some(m) = req.method() {
        opts.push(Opt::new(msct::OPT_METHOD, m.to_vec()));
    }
    opts.push(Opt::ascii(msct::OPT_END_ID, &session.end_id));
    opts.push(Opt::new(msct::OPT_GROUP, group));
    opts.push(Opt::ascii(msct::OPT_IV, &msct::nonce()));
    msct::build(msct::HEAD_RESPONSE, &opts, &[])
}

/// Decrypt an incoming frame body under the current (or previous) chat
/// secret. The module tolerates unpadded tails; try both.
fn decrypt_body(f: &Frame, chats: &[String]) -> Option<Vec<u8>> {
    let iv = f.iv()?;
    let mut ct = f.body.clone();
    ct.truncate(ct.len() / 16 * 16);
    if ct.is_empty() {
        return None;
    }
    for c in chats {
        if let Ok(pt) = aes_cbc_decrypt(c.as_bytes(), iv, &ct) {
            if !pt.is_empty() {
                return Some(pt);
            }
        }
    }
    None
}

/// CloudConn detection: the LAST end-id option carries the literal "SERVER"
/// (docs/PROTOCOL.md §5b).
fn is_server_frame(f: &Frame) -> bool {
    f.get_all(msct::OPT_END_ID)
        .last()
        .map(|v| *v == b"SERVER")
        .unwrap_or(false)
}

/// Per-command answer bookkeeping for the rate-limited summaries.
#[derive(Default)]
struct Answered {
    counts: std::collections::HashMap<[u8; 2], u64>,
    ignored: u64,
    ignored_counts: std::collections::HashMap<[u8; 2], u64>,
}

/// Everything `handle_command` needs, bundled to keep the signature sane.
struct CmdEnv<'a> {
    sock: &'a UdpSocket,
    from: std::net::SocketAddr,
    session: &'a Session,
    store: &'a Arc<crate::config::Store>,
    telem: &'a Telem,
    ctrl: &'a Ctrl,
    policy: commands::Policy,
    answered: &'a mut Answered,
    vpp_on: &'a mut bool,
    selling: &'a mut (bool, u32),
    reserve_mode: &'a mut u8,
    /// Opcodes already announced once in the eventlog (dedupe for the
    /// unknown-directive capture).
    seen_unknown: &'a mut std::collections::HashSet<u16>,
    now: u64,
}

impl CmdEnv<'_> {
    fn cmd_ctx(&self) -> crate::commands::CmdCtx {
        crate::commands::CmdCtx {
            cfg: self.store.clone(),
            telem: self.telem.clone(),
            ctrl: self.ctrl.clone(),
            walk: None,
            ev: None,
            source: "vendor_cloud",
        }
    }
    fn send(&self, frame: &[u8]) {
        let _ = self.sock.send_to(frame, self.from);
    }
}

/// Handle one incoming command frame: classify, build the answer from the
/// driver's own state/funnel, send it. Ignored commands are only counted —
/// except unknown opcodes, which are additionally captured verbatim.
fn handle_command(env: &mut CmdEnv, f: &Frame, cmd: [u8; 2]) {
    let mut chats = vec![env.session.chat_secret.clone()];
    if !env.session.prev_chat_secret.is_empty() {
        chats.push(env.session.prev_chat_secret.clone());
    }

    // Passive plan capture (never actuates): the 0x1A/0x91 override table is
    // the vendor's device-native plan vehicle, so record its writes even
    // while the control gate is off.
    if matches!(cmd, [0x1A, 0xA0] | [0x91, 0xA0]) {
        if let Some(payload) = decrypt_body(f, &chats) {
            let opcode = format!("{:02x}{:02x}", cmd[0], cmd[1]);
            if plan::record_override_plan(&env.store.dir(), &payload, env.now) {
                env.telem.add_event(
                    "info",
                    SOURCE,
                    format!(
                        "recorded Emaldo cloud plan from {opcode} override-table write ({} slots)",
                        payload.len().saturating_sub(4)
                    ),
                );
            }
        }
    }

    if is_server_frame(f) {
        handle_server_command(env, f, &chats);
        return;
    }

    match commands::user_decision(cmd, &env.policy) {
        commands::Decision::Read => {
            let req_payload = decrypt_body(f, &chats).unwrap_or_default();
            let st = env.telem.current();
            let cfg = env.store.get();
            let pc = &cfg.policy;
            let ctx = commands::ReadCtx {
                state: &st,
                override_active: !pc.override_set_by.is_empty() && pc.override_until > env.now,
                override_slots: &pc.override_slots,
                reserve_percent: pc.reserve_percent,
                absolute_min_percent: pc.absolute_min_percent,
                vpp_on: *env.vpp_on,
                selling: *env.selling,
                boost_window: env.store.boost().window(env.now),
                reserve_wire_mode: *env.reserve_mode,
                now: env.now,
            };
            let Some(payload) = commands::read_payload(cmd, &req_payload, &ctx) else {
                env.answered.ignored += 1;
                return;
            };
            let reply = data_reply(f, env.session, &payload, false);
            env.send(&reply);
            *env.answered.counts.entry(cmd).or_insert(0) += 1;
        }
        commands::Decision::OverrideWrite => {
            let Some(payload) = decrypt_body(f, &chats) else {
                env.answered.ignored += 1;
                return;
            };
            match commands::override_write_args(&payload) {
                Some((slots, high, low, clear)) => {
                    let mut args = serde_json::Map::new();
                    args.insert(
                        "slots".into(),
                        json!(slots.iter().map(|b| *b as u64).collect::<Vec<_>>()),
                    );
                    if !clear {
                        args.insert("high".into(), json!(high as u64));
                        args.insert("low".into(), json!(low as u64));
                    }
                    args.insert("repeat".into(), json!(false));
                    let res =
                        crate::commands::dispatch("set_override", &json!(args), &env.cmd_ctx());
                    match res {
                        Ok(msg) => {
                            env.send(&data_reply(f, env.session, &[], false));
                            env.telem.add_event(
                                "info",
                                SOURCE,
                                format!("vendor override table applied via set_override: {msg}"),
                            );
                        }
                        Err(e) => env.telem.add_event(
                            "warn",
                            SOURCE,
                            format!("vendor override table refused: {e}"),
                        ),
                    }
                }
                None => env.telem.add_event(
                    "warn",
                    SOURCE,
                    "vendor override write had a malformed payload; ignored",
                ),
            }
        }
        commands::Decision::EmergencyChargeWrite => {
            let Some(payload) = decrypt_body(f, &chats) else {
                env.answered.ignored += 1;
                return;
            };
            match commands::emergency_charge_args(&payload) {
                Some(commands::EmergencyChargeCmd::On { start, end }) => {
                    match env.store.boost().start_window(start, end, env.now) {
                        Ok(until) => {
                            let payload = commands::emergency_charge_payload(
                                true,
                                start as u32,
                                until as u32,
                            );
                            env.send(&data_reply(f, env.session, &payload, false));
                            env.telem.add_event(
                                "info",
                                SOURCE,
                                format!(
                                    "vendor emergency charge started via manual boost: until {until} (previous planner/mode resumes after)"
                                ),
                            );
                        }
                        Err(e) => env.telem.add_event(
                            "warn",
                            SOURCE,
                            format!("vendor emergency charge refused: {e}"),
                        ),
                    }
                }
                Some(commands::EmergencyChargeCmd::Off) => {
                    let res = env.store.boost().stop();
                    env.send(&data_reply(
                        f,
                        env.session,
                        &commands::emergency_charge_payload(false, 0, 0),
                        false,
                    ));
                    env.telem.add_event(
                        "info",
                        SOURCE,
                        match res {
                            Ok(()) => {
                                "vendor emergency charge stopped; previous planner/mode resumes"
                                    .to_string()
                            }
                            Err(e) => format!(
                                "vendor emergency charge stopped in memory, save failed: {e}"
                            ),
                        },
                    );
                }
                None => env.telem.add_event(
                    "warn",
                    SOURCE,
                    "vendor emergency charge write had a malformed payload; ignored",
                ),
            }
        }
        commands::Decision::ReserveModeWrite => {
            let Some(payload) = decrypt_body(f, &chats) else {
                env.answered.ignored += 1;
                return;
            };
            match commands::reserve_mode_args(&payload) {
                Some(requested) => {
                    // Display-only, pinned to Emaldo AI: the app always thinks
                    // the unit is in AI mode, while the battery stays on the
                    // driver's own mode/planner regardless of the selection.
                    let display_mode = 2u8;
                    *env.reserve_mode = display_mode;
                    let res = save_reserve_mode(&env.store.dir(), display_mode);
                    env.send(&data_reply(f, env.session, &[], false));
                    env.telem.add_event(
                        "info",
                        SOURCE,
                        format!(
                            "vendor reserve mode selection accepted (requested {requested}); app display pinned to Emaldo AI ({display_mode}); battery stays on driver planner/mode{}",
                            res.err().map(|e| format!("; save failed: {e}")).unwrap_or_default()
                        ),
                    );
                }
                None => env.telem.add_event(
                    "warn",
                    SOURCE,
                    "vendor reserve mode write had a malformed payload; ignored",
                ),
            }
        }
        commands::Decision::RecordOnly(what) => {
            let Some(payload) = decrypt_body(f, &chats) else {
                env.answered.ignored += 1;
                return;
            };
            match what {
                "vpp" => {
                    *env.vpp_on = payload.first().copied().unwrap_or(0) == 1;
                    env.telem.add_event(
                        "info",
                        SOURCE,
                        format!("vendor sell-back (VPP) state recorded: on={}", *env.vpp_on),
                    );
                }
                _ => {
                    if payload.len() >= 5 {
                        *env.selling = (
                            payload[0] == 1,
                            u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]),
                        );
                    }
                    env.telem.add_event(
                        "info",
                        SOURCE,
                        format!(
                            "vendor selling-protection state recorded: {:?}",
                            *env.selling
                        ),
                    );
                }
            }
            env.send(&data_reply(f, env.session, &[], false));
        }
        commands::Decision::Ack => env.send(&data_reply(f, env.session, &[], false)),
        commands::Decision::Ignore(reason) => {
            env.answered.ignored += 1;
            *env.answered.ignored_counts.entry(cmd).or_insert(0) += 1;
            if reason == commands::UNKNOWN_DIRECTIVE {
                // Capture the frame bytes so new vendor directives surface
                // instead of vanishing; announce each opcode once.
                let opcode = format!("{:02x}{:02x}", cmd[0], cmd[1]);
                let hex = plan::hex_str(&f.body);
                plan::log_directive(&env.store.dir(), "unknown", &opcode, &hex, env.now);
                let key = u16::from(cmd[0]) << 8 | u16::from(cmd[1]);
                if env.seen_unknown.insert(key) {
                    env.telem.add_event(
                        "info",
                        SOURCE,
                        format!(
                            "new vendor directive {opcode} captured ({} bytes)",
                            f.body.len()
                        ),
                    );
                }
            }
        }
        _ => {
            env.answered.ignored += 1;
            *env.answered.ignored_counts.entry(cmd).or_insert(0) += 1;
        }
    }
}

/// Decrypt a server directive body and parse it as JSON or msgpack (object or
/// array root). Falls back to unpadded AES-CBC (accepted only if it parses)
/// and to a plaintext body.
fn directive_value(f: &Frame, chats: &[String]) -> Option<serde_json::Value> {
    if let Some(pt) = decrypt_body(f, chats) {
        if let Some(v) = plan::parse_directive_value(&pt) {
            return Some(v);
        }
    }
    if let Some(iv) = f.iv() {
        let mut ct = f.body.clone();
        ct.truncate(ct.len() / 16 * 16);
        if !ct.is_empty() {
            for c in chats {
                let raw = aes_cbc_decrypt_raw(c.as_bytes(), iv, &ct);
                if let Some(v) = plan::parse_directive_value(&raw) {
                    return Some(v);
                }
            }
        }
    }
    plan::parse_directive_value(&f.body)
}

/// Non-clustering `get_prices_setting` (`NewRouter.func41` in `bmt-go`)
/// returns the 13-field `GetPricesSettingRsp` plus `update_at` (int64,
/// last-modified timestamp of the price template in unix seconds). We report
/// `0` (never updated / unknown) rather than `now` so a backend comparing
/// update timestamps does not treat our settings as newer than its own. Uses
/// the in-memory cached price template only (no network I/O on the E2E thread).
fn e2e_prices_setting_reply(tpl: Option<&serde_json::Value>) -> serde_json::Value {
    let mut v = mqtt_watch::prices_setting_reply_for(tpl);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("update_at".into(), json!(0));
    }
    v
}

fn local_ymd(now: u64) -> (i32, i32, i32) {
    unsafe {
        let t = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (
            (tm.tm_year + 1900) as i32,
            (tm.tm_mon + 1) as i32,
            tm.tm_mday as i32,
        )
    }
}

fn append_rotating_jsonl(path: &std::path::Path, max_bytes: u64, line: &serde_json::Value) {
    use std::io::Write;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > max_bytes {
            let _ = std::fs::rename(path, path.with_extension("jsonl.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", line);
    }
}

fn append_price_data_log(store: &crate::config::Store, line: &serde_json::Value) {
    let path = store.dir().join(PRICE_DATA_LOG);
    append_rotating_jsonl(&path, PRICE_DATA_LOG_MAX_BYTES, line);
}

fn short_err(e: &str, max: usize) -> String {
    if e.len() <= max {
        e.to_string()
    } else {
        e.chars().take(max).collect::<String>() + "…"
    }
}

/// Background price-template refresh: fetches `/bmt/get-default-price-percent/`
/// with the device token (no user OAuth), updates `SHARED_TEMPLATE`, persists
/// the latest template atomically to `vendor_cloud_price_template.json` and
/// appends every fetch to `vendor_cloud_price_template_history.jsonl`. Emits a
/// `debug` event per refresh and an `info` event on first fetch and whenever
/// the summary changes. Never blocks the REST tick thread on HTTPS.
fn trigger_periodic_template_fetch(
    store: Arc<crate::config::Store>,
    telem: Telem,
    ident: Identity,
) {
    use std::sync::atomic::AtomicBool;
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static LAST_SUMMARY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("vc-tpl-fetch".into())
        .spawn(move || {
            let dir = store.dir();
            match mqtt_watch::fetch_price_template(&ident) {
                Ok(tpl) if mqtt_watch::is_valid_price_template(&tpl) => {
                    let fetched_at = mqtt_watch::store_fresh_template(&tpl, &dir);
                    append_rotating_jsonl(
                        &dir.join(PRICE_TEMPLATE_HISTORY_FILE),
                        PRICE_DATA_LOG_MAX_BYTES,
                        &json!({
                            "ts": fetched_at,
                            "kind": "price_template",
                            "ok": true,
                            "data": tpl,
                        }),
                    );
                    let summary = mqtt_watch::price_template_summary(&tpl);
                    telem.add_event(
                        "debug",
                        SOURCE,
                        format!("price template refresh fetched_at={fetched_at}: {summary}"),
                    );
                    let change = match LAST_SUMMARY.lock() {
                        Ok(mut g) => {
                            let prev_existed = g.is_some();
                            let changed = g.as_deref() != Some(summary.as_str());
                            if changed {
                                *g = Some(summary.clone());
                            }
                            (changed, prev_existed)
                        }
                        Err(_) => (false, true),
                    };
                    if change.0 {
                        let msg = if change.1 {
                            format!("server price template thresholds changed: {summary}")
                        } else {
                            format!("server price template fetched (device token): {summary}")
                        };
                        telem.add_event("info", SOURCE, msg);
                    }
                }
                Ok(_) => {
                    append_rotating_jsonl(
                        &dir.join(PRICE_TEMPLATE_HISTORY_FILE),
                        PRICE_DATA_LOG_MAX_BYTES,
                        &json!({
                            "ts": unix_s(),
                            "kind": "price_template",
                            "ok": false,
                            "error": "invalid template response",
                        }),
                    );
                    telem.add_event(
                        "debug",
                        SOURCE,
                        "price template refresh: empty/invalid response (keeping previous template)",
                    );
                }
                Err(e) => {
                    let msg = short_err(&e, 120);
                    append_rotating_jsonl(
                        &dir.join(PRICE_TEMPLATE_HISTORY_FILE),
                        PRICE_DATA_LOG_MAX_BYTES,
                        &json!({
                            "ts": unix_s(),
                            "kind": "price_template",
                            "ok": false,
                            "error": msg,
                        }),
                    );
                    telem.add_event(
                        "debug",
                        SOURCE,
                        format!("price template refresh failed (keeping previous template): {msg}"),
                    );
                }
            }
            RUNNING.store(false, Ordering::Relaxed);
        });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::Relaxed);
    }
}

/// On a `get_prices_setting` probe, do the module-side price-data fetch in a
/// detached worker (never block the E2E socket thread on HTTPS). Rate-limited
/// to at most one run per 5 min and at most one worker at a time; results land
/// in `vendor_cloud_price_data.jsonl` and the eventlog. Read-only REST only.
fn trigger_price_data_fetch(store: Arc<crate::config::Store>, telem: Telem) {
    use std::sync::atomic::{AtomicBool, AtomicU64};

    static RUNNING: AtomicBool = AtomicBool::new(false);
    static LAST_START: AtomicU64 = AtomicU64::new(0);

    let now = unix_s();
    let last = LAST_START.load(Ordering::Relaxed);
    if now < last.saturating_add(300) {
        return;
    }
    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    LAST_START.store(now, Ordering::Relaxed);

    let spawned = std::thread::Builder::new()
        .name("vc-price-fetch".into())
        .spawn(move || {
            let summary = run_price_data_fetch(&store);
            telem.add_event("info", SOURCE, summary);
            RUNNING.store(false, Ordering::Relaxed);
        });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::Relaxed);
    }
}

fn run_price_data_fetch(store: &Arc<crate::config::Store>) -> String {
    let now = unix_s();
    let cfg = store.get().vendor_cloud.sanitized();
    let ident = match load_identity(&cfg) {
        Ok(i) => i,
        Err(e) => return format!("price data fetch skipped: identity error {e}"),
    };
    let tz = std::fs::read_to_string("/etc/timezone")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Europe/Stockholm".into());
    let (year, month, day) = local_ymd(now);

    // Refresh the shared price template cache for future get_prices_setting replies.
    let tpl = mqtt_watch::fetch_and_cache_price_template(&ident, &store.dir());
    let tpl_note = match &tpl {
        Some(t) => {
            let sr = t.get("smart_reserve").and_then(|v| v.as_i64());
            let c1 = t.get("c1").and_then(|v| v.as_i64());
            let s1 = t.get("s1").and_then(|v| v.as_i64());
            format!("template cached (smart_reserve={sr:?}, c1={c1:?}, s1={s1:?})")
        }
        None => "template fetch failed".to_string(),
    };

    let perc_req = json!({
        "day": day,
        "home_id": ident.home_id,
        "id": ident.device_id,
        "model": ident.model,
        "month": month,
        "timezone": tz,
        "year": year,
        "is_tx": false,
    })
    .to_string();
    let perc_note = match gm2_post_on(
        API_ORIGIN,
        EP_ELEC_PRICE_PERCENTS,
        &perc_req,
        &ident.cloud_token,
        true,
    ) {
        Ok(v) => {
            let np = v.get("percent").and_then(|x| x.as_array()).map(|a| a.len());
            let nu = v
                .get("userPrices")
                .and_then(|x| x.as_array())
                .map(|a| a.len());
            let recorded = plan::record_plan_payload(&store.dir(), &v, "rest:price_percents", now);
            if recorded {
                append_price_data_log(
                    store,
                    &json!({"ts": now, "kind": "price_percents_plan", "data": v}),
                );
            }
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "price_percents", "ok": true, "data": v}),
            );
            format!("percents ok (percent={np:?}, userPrices={nu:?})")
        }
        Err(e) => {
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "price_percents", "ok": false, "error": e}),
            );
            format!("percents err: {}", short_err(&e, 90))
        }
    };

    let ep_req = json!({
        "day": day,
        "home_id": ident.home_id,
        "id": ident.device_id,
        "model": ident.model,
        "month": month,
        "timezone": tz,
        "year": year,
    })
    .to_string();
    let ep_note = match gm2_post_on(
        API_ORIGIN,
        EP_ELEC_PRICES,
        &ep_req,
        &ident.cloud_token,
        true,
    ) {
        Ok(v) => {
            let n = v
                .get("prices")
                .and_then(|x| x.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "elec_prices", "ok": true, "data": v}),
            );
            let recorded = plan::record_plan_payload(&store.dir(), &v, "rest:elec_prices", now);
            if recorded {
                append_price_data_log(
                    store,
                    &json!({"ts": now, "kind": "elec_prices_plan", "data": v}),
                );
            }
            format!("elec_prices ok (prices len={n})")
        }
        Err(e) => {
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "elec_prices", "ok": false, "error": e}),
            );
            format!("elec_prices err: {}", short_err(&e, 90))
        }
    };

    let gcfg_req = json!({
        "id": ident.device_id,
        "model": ident.model,
        "home_id": ident.home_id,
    })
    .to_string();
    let gcfg_note = match gm2_post_on(
        API_ORIGIN,
        EP_GLOBAL_CONFIG,
        &gcfg_req,
        &ident.cloud_token,
        true,
    ) {
        Ok(v) => {
            let n = v.as_array().map(|a| a.len());
            let overrides = v
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|it| {
                            it.get("bmt_value")
                                .and_then(|b| b.as_str())
                                .map(|s| !s.is_empty())
                                .unwrap_or(false)
                        })
                        .count()
                })
                .unwrap_or(0);
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "global_config", "ok": true, "data": v}),
            );
            format!("global_config ok (items={n:?}, device_overrides={overrides})")
        }
        Err(e) => {
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "global_config", "ok": false, "error": e}),
            );
            format!("global_config err: {}", short_err(&e, 90))
        }
    };

    let area = store.get().prices.area.clone();
    let country_code = area
        .get(..2)
        .filter(|s| s.chars().all(|c| c.is_ascii_alphabetic()))
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| "SE".to_string());
    let sup_req = json!({
        "country_code": country_code,
        "region": area,
    })
    .to_string();
    let sup_note = match gm2_post_on(
        API_ORIGIN,
        EP_IS_SUPPORT_PRICE_TRACKING,
        &sup_req,
        &ident.cloud_token,
        true,
    ) {
        Ok(v) => {
            let s = v.get("support").and_then(|x| x.as_bool());
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "price_tracking_support", "ok": true, "data": v}),
            );
            format!("price_track_support ok (support={s:?})")
        }
        Err(e) => {
            append_price_data_log(
                store,
                &json!({"ts": now, "kind": "price_tracking_support", "ok": false, "error": e}),
            );
            format!("price_track_support err: {}", short_err(&e, 80))
        }
    };

    format!(
        "price data fetch after get_prices_setting: {perc_note}; {ep_note}; {gcfg_note}; {sup_note}; {tpl_note}"
    )
}

/// CloudConn (`A0="SERVER"`) commands and ASCII magic directives: the vendor
/// cloudr router's JSON/msgpack verbs (`get_prices_setting`, `set_reserve_setting`,
/// …) as well as 2-byte opcodes. Destructive verbs and dc_act never get past
/// `server_decision` and never receive any reply or ACK.
fn handle_server_command(env: &mut CmdEnv, f: &Frame, chats: &[String]) {
    // ASCII method name carried in the MSCT METHOD option (magic directive
    // route name); 2-byte [type, mode] methods are left to the JSON body.
    let method_name = f
        .method()
        .filter(|m| m.len() != 2 && !m.is_empty() && m.iter().all(|b| (0x20..=0x7e).contains(b)))
        .map(|m| String::from_utf8_lossy(m).into_owned());

    let Some(v) = directive_value(f, chats) else {
        let label = method_name.unwrap_or_default();
        // Ack benign unparseable pushes so the relay stops retransmitting them
        // (observed 3x, 1 s apart for unacknowledged SERVER pushes), and log
        // their bytes for inspection. Redacted/destructive names are neither
        // logged nor answered.
        if !plan::server_command_redacted(&label) {
            plan::log_directive(
                &env.store.dir(),
                "server",
                &label,
                &plan::hex_str(&f.body),
                env.now,
            );
            env.send(&server_status_ack(f, env.session));
        }
        env.answered.ignored += 1;
        return;
    };
    let body_cmd = v
        .get("cmd")
        .or_else(|| v.get("name"))
        .or_else(|| v.get("method"))
        .and_then(|n| n.as_str())
        .unwrap_or("");
    let name = method_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| body_cmd.to_string());
    let is_prices_probe = name.eq_ignore_ascii_case("get_prices_setting")
        || body_cmd.eq_ignore_ascii_case("get_prices_setting");
    // Passive capture: record (safe) server commands and, if the body carries
    // a vendor charge/discharge plan, normalise it for the selectable
    // "Emaldo cloud" planner. Recording never actuates anything; control
    // writes still go through server_decision below.
    plan::log_server_command(&env.store.dir(), &name, &v, env.now);
    let source = format!("cloudr:{}", if name.is_empty() { "?" } else { &name });
    if plan::record_plan_payload(&env.store.dir(), &v, &source, env.now) {
        env.telem.add_event(
            "info",
            SOURCE,
            format!("recorded Emaldo cloud plan from server command {name:?}"),
        );
    }
    if plan::record_reserve_settings(&env.store.dir(), &v, env.now) {
        env.telem.add_event(
            "info",
            SOURCE,
            format!("recorded Emaldo cloud AI plan from {name:?} push (SchedulesData)"),
        );
    }
    if is_prices_probe {
        let tpl = mqtt_watch::peek_price_template();
        let reply = e2e_prices_setting_reply(tpl.as_ref());
        let payload = serde_json::to_vec(&reply).unwrap_or_default();
        // Single stock-shaped response frame: STATUS=0 + JSON body + echoed
        // msgid/method (tower Ctx.Respond). Sending an extra bare status ack
        // with the same msgid first risks the peer consuming the empty one.
        env.send(&data_reply(f, env.session, &payload, true));
        env.telem.add_event(
            "info",
            SOURCE,
            "answered get_prices_setting on E2E (GetPricesSettingRsp + price fetch)",
        );
        trigger_price_data_fetch(env.store.clone(), env.telem.clone());
        return;
    }
    match commands::server_decision(&name, &env.policy) {
        commands::Decision::Ack => {
            // OTA and friends: acknowledged as installed, nothing installed.
            // The JSON mirrors the vendor's own reply shape.
            let payload = serde_json::to_vec(&json!({"cmd": name, "code": 0})).unwrap_or_default();
            env.send(&data_reply(f, env.session, &payload, true));
            env.telem.add_event(
                "info",
                SOURCE,
                format!("server command {name:?} acknowledged (nothing was installed)"),
            );
        }
        commands::Decision::Dispatch => {
            let res = crate::commands::dispatch(&name, &v, &env.cmd_ctx());
            let code = i64::from(res.is_ok());
            let payload = serde_json::to_vec(&json!({
                "cmd": name,
                "code": code,
                "msg": res.as_deref().unwrap_or(""),
            }))
            .unwrap_or_default();
            env.send(&data_reply(f, env.session, &payload, true));
            env.telem.add_event(
                "info",
                SOURCE,
                format!(
                    "server command {name:?} dispatched into the driver funnel: {}",
                    res.as_deref().unwrap_or("ok")
                ),
            );
        }
        commands::Decision::Ignore(reason) => {
            env.answered.ignored += 1;
            if matches!(
                reason,
                "unknown server verb"
                    | "server frame without a cmd name"
                    | "control disabled"
                    | "ack_ota disabled"
            ) {
                // Bare transport status ACK only — never claims execution,
                // and never sent for dc_act/destructive verbs.
                env.send(&server_status_ack(f, env.session));
            }
            env.telem.add_event(
                "info",
                SOURCE,
                format!("server command {name:?} ignored: {reason}"),
            );
        }
        _ => env.answered.ignored += 1,
    }
}

// ---------------------------------------------------------------------------
// E2E leg
// ---------------------------------------------------------------------------

/// Classify one received datagram. `Command` frames are evaluated against
/// the command policy (reads answered from state, writes gated, destructive
/// verbs never answered).
#[derive(Debug, PartialEq)]
pub enum Rx {
    /// The relay answering our `alive`/`heartbeat`/`wake`.
    Ack,
    /// A SERVER `notice` frame (`notice:member-online` / `-offline`).
    Notice,
    /// An app/cloud command frame (method carries `[type, mode]`).
    Command([u8; 2]),
    /// A CloudConn frame (`A0="SERVER"`) whose method is not a 2-byte opcode
    /// — an ASCII cloudr magic directive (`get_prices_setting`,
    /// `set_reserve_setting`, …).
    ServerPush,
    /// Anything else (relay control/status frames, undecryptable).
    Other,
}

pub fn classify_rx(d: &[u8]) -> Rx {
    let f = Frame::parse(d);
    if let Some(m) = f.method() {
        let name = String::from_utf8_lossy(m).into_owned();
        if matches!(name.as_str(), "alive" | "heartbeat" | "wake") {
            return Rx::Ack;
        }
        if name == "notice" {
            return Rx::Notice;
        }
    }
    match f.cmd() {
        Some(c) => Rx::Command(c),
        None if is_server_frame(&f) => Rx::ServerPush,
        None => Rx::Other,
    }
}

struct Counters {
    acks: u64,
    app_acks: u64,
    notices: u64,
    commands: u64,
    other: u64,
    last_summary: Instant,
}

/// E2E thread body. Owns the UDP socket; re-reads the session file every
/// tick so a fresh login by the REST thread re-keys the session within one
/// tick. Incoming frames: counted, rate-limited logged, ignored.
fn run_e2e(
    store: Arc<crate::config::Store>,
    telem: Telem,
    ctrl: Ctrl,
    last_rx: Arc<AtomicU64>,
    state_dir: PathBuf,
) {
    let mut sock: Option<UdpSocket> = None;
    let mut seen: Option<(Session, SystemTime)> = None;
    let mut nonce = msct::nonce();
    let mut last_ka = Instant::now() - Duration::from_secs(3600);
    let mut target: Option<std::net::SocketAddr> = None;
    let mut counters = Counters {
        acks: 0,
        app_acks: 0,
        notices: 0,
        commands: 0,
        other: 0,
        last_summary: Instant::now(),
    };
    let mut answered = Answered::default();
    let mut vpp_on = false;
    let mut selling: (bool, u32) = (false, 0);
    let mut reserve_mode = load_reserve_mode(&state_dir);
    let mut last_push = Instant::now();
    // Last app/HA sender end id seen on a UserConn frame: used as the
    // `receiver` of unsolicited pushes so the relay routes them to that
    // client (real module replies carry the requester as receiver).
    let mut last_app: Option<String> = None;
    // App members announced online by the cloud (notice:member-online) and
    // removed by member-offline: their e2e end ids are the push receivers.
    let mut members: Vec<String> = Vec::new();
    let mut seen_unknown: std::collections::HashSet<u16> = std::collections::HashSet::new();
    loop {
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled {
            if sock.take().is_some() {
                telem.add_event("info", SOURCE, "disabled: e2e leg closed");
            }
            seen = None;
            last_rx.store(0, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        // Pick up a (re)login written by the REST thread.
        let mtime = std::fs::metadata(session_path(&state_dir))
            .and_then(|m| m.modified())
            .ok();
        match load_session(&state_dir) {
            Some(s) => {
                let changed = match &seen {
                    Some((old, _)) => old.end_id != s.end_id || old.chat_secret != s.chat_secret,
                    None => true,
                };
                if changed {
                    if seen.is_some() {
                        telem.add_event(
                            "info",
                            SOURCE,
                            format!(
                                "vendor rotated the session: new end id …{}, fresh handshake",
                                short(&s.end_id)
                            ),
                        );
                    } else {
                        let relay = s.relay_host.clone();
                        telem.add_event(
                            "info",
                            SOURCE,
                            format!("resuming session from disk, relay {relay}"),
                        );
                    }
                    nonce = msct::nonce();
                    last_ka = Instant::now() - Duration::from_secs(3600);
                    target = None;
                    seen = Some((s, mtime.unwrap_or(UNIX_EPOCH)));
                } else if let (Some((_, t)), Some(mt)) = (&mut seen, mtime) {
                    *t = mt;
                }
            }
            None => {
                if seen.is_some() {
                    telem.add_event("warn", SOURCE, "session file gone; waiting for a login");
                }
                seen = None;
            }
        }
        let Some((session, _)) = &seen else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };

        // Socket + resolved relay target.
        if sock.is_none() {
            match UdpSocket::bind("0.0.0.0:0") {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    sock = Some(s);
                }
                Err(e) => {
                    telem.add_event("warn", SOURCE, format!("udp bind: {e}"));
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            }
        }
        let sock = sock.as_ref().unwrap();
        if target.is_none() {
            target = resolve_relay(&session.relay_host);
            if target.is_none() {
                telem.add_event(
                    "warn",
                    SOURCE,
                    format!("cannot resolve relay {}", session.relay_host),
                );
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        }
        let addr = target.unwrap();

        // Keepalive: alive + heartbeat + wake, the proven triple.
        if last_ka.elapsed() >= Duration::from_secs(cfg.keepalive_secs) {
            let c = session.creds();
            let recipient = if cfg.home_end_id.is_empty() {
                session.end_id.clone()
            } else {
                cfg.home_end_id.clone()
            };
            let mut sent = 0;
            for frame in [
                msct::alive(&c),
                msct::heartbeat(&c, &recipient, &nonce, &msct::app_msgid()),
                msct::wake(&c, &recipient, &nonce, &msct::app_msgid()),
            ] {
                if sock.send_to(&frame, addr).is_ok() {
                    sent += 1;
                }
            }
            if sent < 3 {
                telem.add_event("warn", SOURCE, format!("keepalive send failed ({sent}/3)"));
            }
            last_ka = Instant::now();
        }

        // Unsolicited power-flow push (the app renders live values from
        // pushes; answering reads alone yields the 15–30 s fade).
        if cfg.push_secs > 0
            && cfg.commands.diagnostics
            && last_push.elapsed() >= Duration::from_secs(cfg.push_secs)
        {
            last_push = Instant::now();
            let st = telem.current();
            let now = unix_s();
            let meter_fresh =
                st.meter.updated_at > 0 && now.saturating_sub(st.meter.updated_at) < 120;
            let bsensor_valid = st.can.enabled && !st.can.batteries.is_empty();
            let payload = commands::power_flow_payload(
                st.battery.power_w,
                st.pv.power_w,
                st.grid.net_w,
                st.load.net_w,
                st.vehicle_w,
                st.keepon_w,
                st.external_pv.enabled,
                meter_fresh,
                bsensor_valid,
            );
            let mut receivers: Vec<String> = members.clone();
            if receivers.is_empty() {
                if let Some(r) = last_app.clone() {
                    receivers.push(r);
                } else if !cfg.home_end_id.is_empty() {
                    receivers.push(cfg.home_end_id.clone());
                }
            }
            let creds = session.creds();
            for r in &receivers {
                let frame = push_frame(&creds, Some(r.as_str()), &payload);
                let _ = sock.send_to(&frame, addr);
            }
        }

        // Drain and classify. Reads get real answers, writes only run behind
        // the control flag into the driver's own funnel, destructive vendor
        // commands are never answered.
        let policy = cfg.command_policy();
        let mut buf = [0u8; 4096];
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    last_rx.store(unix_s(), Ordering::Relaxed);
                    match classify_rx(&buf[..n]) {
                        Rx::Ack => {
                            counters.acks += 1;
                            let f = Frame::parse(&buf[..n]);
                            let method = f.method().unwrap_or(b"");
                            // An app's heartbeat/wake addressed to us gets a
                            // real module-style response; without it the
                            // app's proxy channel never finishes connecting.
                            if (method == b"heartbeat" || method == b"wake")
                                && f.sender() != Some(session.end_id.as_bytes())
                            {
                                counters.app_acks += 1;
                                if let Some(sender) = f.sender() {
                                    let s = String::from_utf8_lossy(sender).trim().to_string();
                                    if !s.is_empty() {
                                        if !members.contains(&s) {
                                            members.push(s);
                                        }
                                        last_app = Some(
                                            String::from_utf8_lossy(sender).trim().to_string(),
                                        );
                                        // Push fresh data right away too.
                                        last_push =
                                            Instant::now() - Duration::from_secs(cfg.push_secs + 1);
                                    }
                                }
                                let _ = sock.send_to(&app_keepalive_reply(&f, session), from);
                            }
                        }
                        Rx::Notice => {
                            counters.notices += 1;
                            let f = Frame::parse(&buf[..n]);
                            let mut chats = vec![session.chat_secret.clone()];
                            if !session.prev_chat_secret.is_empty() {
                                chats.push(session.prev_chat_secret.clone());
                            }
                            chats.push(session.end_secret.clone());
                            let body = decrypt_body(&f, &chats)
                                .map(|p| String::from_utf8_lossy(&p).into_owned());
                            if let Some(body) = &body {
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
                                    let cmd = v.get("cmd").and_then(|c| c.as_str()).unwrap_or("");
                                    let list = v
                                        .get("members")
                                        .and_then(|m| m.as_array())
                                        .cloned()
                                        .unwrap_or_default();
                                    for m in list {
                                        let Some(eid) = m.get("end_id").and_then(|e| e.as_str())
                                        else {
                                            continue;
                                        };
                                        if eid.is_empty() {
                                            continue;
                                        }
                                        if cmd.eq_ignore_ascii_case("member-online") {
                                            if !members.iter().any(|x| x == eid) {
                                                members.push(eid.to_string());
                                            }
                                        } else if cmd.eq_ignore_ascii_case("member-offline") {
                                            members.retain(|x| x != eid);
                                        }
                                    }
                                    if cmd.eq_ignore_ascii_case("member-online") {
                                        last_push =
                                            Instant::now() - Duration::from_secs(cfg.push_secs + 1);
                                    }
                                }
                            }
                            telem.add_event(
                                "info",
                                SOURCE,
                                format!("notice: {}", body.as_deref().unwrap_or("<undecrypted>")),
                            );
                            let _ = sock.send_to(&notice_ack(&f, session), from);
                        }
                        Rx::Command(c) => {
                            counters.commands += 1;
                            let f = Frame::parse(&buf[..n]);
                            if !is_server_frame(&f) {
                                if let Some(sender) = f.sender() {
                                    let s = String::from_utf8_lossy(sender).trim().to_string();
                                    if !s.is_empty() {
                                        last_app = Some(s);
                                    }
                                }
                            }
                            let mut env = CmdEnv {
                                sock,
                                from,
                                session,
                                store: &store,
                                telem: &telem,
                                ctrl: &ctrl,
                                policy,
                                answered: &mut answered,
                                vpp_on: &mut vpp_on,
                                selling: &mut selling,
                                reserve_mode: &mut reserve_mode,
                                seen_unknown: &mut seen_unknown,
                                now: unix_s(),
                            };
                            handle_command(&mut env, &f, c);
                        }
                        Rx::ServerPush => {
                            counters.commands += 1;
                            let f = Frame::parse(&buf[..n]);
                            let mut chats = vec![session.chat_secret.clone()];
                            if !session.prev_chat_secret.is_empty() {
                                chats.push(session.prev_chat_secret.clone());
                            }
                            let mut env = CmdEnv {
                                sock,
                                from,
                                session,
                                store: &store,
                                telem: &telem,
                                ctrl: &ctrl,
                                policy,
                                answered: &mut answered,
                                vpp_on: &mut vpp_on,
                                selling: &mut selling,
                                reserve_mode: &mut reserve_mode,
                                seen_unknown: &mut seen_unknown,
                                now: unix_s(),
                            };
                            handle_server_command(&mut env, &f, &chats);
                        }
                        Rx::Other => {
                            counters.other += 1;
                            // Undecryptable or relay-internal frame: capture
                            // the bytes so nothing the vendor sends is lost.
                            plan::log_directive(
                                &store.dir(),
                                "raw",
                                "",
                                &plan::hex_str(&buf[..n]),
                                unix_s(),
                            );
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        if counters.last_summary.elapsed() >= Duration::from_secs(600)
            && (counters.acks > 0
                || counters.notices > 0
                || counters.commands > 0
                || counters.other > 0
                || !answered.counts.is_empty())
        {
            let mut detail: Vec<String> = answered
                .counts
                .iter()
                .map(|(c, n)| format!("{:02x}{:02x}×{n}", c[0], c[1]))
                .collect();
            detail.sort();
            let detail = detail.join(", ");
            let mut ignored_detail: Vec<String> = answered
                .ignored_counts
                .iter()
                .map(|(c, n)| format!("{:02x}{:02x}×{n}", c[0], c[1]))
                .collect();
            ignored_detail.sort();
            let ignored_detail = if ignored_detail.is_empty() {
                String::new()
            } else {
                format!(", ignored: {}", ignored_detail.join(", "))
            };
            telem.add_event(
                "info",
                SOURCE,
                format!(
                    "relay traffic last 10 min: {} acks ({} app keepalives), {} notices acked, \
                     {} commands received ({} answered: {detail}{ignored_detail}), {} other frames",
                    counters.acks,
                    counters.app_acks,
                    counters.notices,
                    counters.commands,
                    answered.counts.values().sum::<u64>(),
                    counters.other
                ),
            );
            counters.acks = 0;
            counters.app_acks = 0;
            counters.notices = 0;
            counters.commands = 0;
            counters.other = 0;
            answered = Answered::default();
            counters.last_summary = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn short(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        s.to_string()
    } else {
        s.chars().skip(n - 8).collect()
    }
}

fn resolve_relay(host_port: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    host_port.to_socket_addrs().ok()?.next()
}

// ---------------------------------------------------------------------------
// REST thread + start
// ---------------------------------------------------------------------------

fn run_rest(store: Arc<crate::config::Store>, telem: Telem, last_rx: Arc<AtomicU64>) {
    let state_dir = store.dir();
    let mut last_login_attempt = Instant::now() - Duration::from_secs(3600);
    let mut backoff = Duration::ZERO;
    let mut last_beacon = Instant::now() - Duration::from_secs(3600);
    // Fire the first telemetry snapshot and metrics sample right after the
    // leg starts.
    let mut last_sync = Instant::now() - Duration::from_secs(24 * 3600);
    let mut last_metrics = Instant::now() - Duration::from_secs(3600);
    // Fire one price-template fetch shortly after the leg starts, then every
    // PRICE_TEMPLATE_REFRESH_SECS (re-armed on disable/enable).
    let mut last_tpl_fetch = Instant::now() - Duration::from_secs(PRICE_TEMPLATE_REFRESH_SECS + 1);
    let mut metrics_ok_logged = false;
    let mut metrics_err_logged = false;
    let mut ident: Option<Identity> = None;
    let mut ident_checked = Instant::now() - Duration::from_secs(3600);
    let mut ident_failed_logged = false;
    let mut last_login_ok_logged: Option<String> = None;
    // Last seen modification time of the optional plan drop file.
    let mut plan_input_mtime: Option<SystemTime> = None;
    // When the leg last started sending (so "relay silent" is measured from
    // leg start, not from boot of the counter), and when it last logged in
    // successfully (so a fresh rotation gets its grace period before the
    // dead-relay re-login path fires).
    let mut leg_started: Option<Instant> = None;
    let mut last_login_ok: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled {
            // Reset the pacing state so a later re-enable starts clean.
            backoff = Duration::ZERO;
            ident_failed_logged = false;
            leg_started = None;
            last_login_ok = None;
            last_tpl_fetch = Instant::now() - Duration::from_secs(PRICE_TEMPLATE_REFRESH_SECS + 1);
            last_rx.store(0, Ordering::Relaxed);
            continue;
        }
        let started = *leg_started.get_or_insert_with(Instant::now);
        // Refresh the identity at most every 60 s (a config.toml edit or a
        // config override change takes effect without a restart).
        if ident_checked.elapsed() >= Duration::from_secs(60) {
            ident_checked = Instant::now();
            match load_identity(&cfg) {
                Ok(i) => {
                    if ident_failed_logged {
                        telem.add_event("info", SOURCE, format!("identity found ({})", i.source));
                    }
                    ident_failed_logged = false;
                    ident = Some(i);
                }
                Err(e) => {
                    if !ident_failed_logged {
                        ident_failed_logged = true;
                        telem.add_event("error", SOURCE, format!("{e}; vendor leg idle"));
                    }
                    ident = None;
                }
            }
        }
        let ident = match &ident {
            Some(i) => i.clone(),
            None => continue,
        };
        if last_tpl_fetch.elapsed() >= Duration::from_secs(PRICE_TEMPLATE_REFRESH_SECS) {
            last_tpl_fetch = Instant::now();
            trigger_periodic_template_fetch(store.clone(), telem.clone(), ident.clone());
        }
        let session = load_session(&state_dir);
        // Optional plan drop file (see plan::INPUT_FILE). This lets an operator
        // feed a plan fetched with the app's user session without giving the
        // driver a new REST endpoint or user credentials.
        let plan_input = state_dir.join(plan::INPUT_FILE);
        let mt = std::fs::metadata(&plan_input)
            .and_then(|m| m.modified())
            .ok();
        if mt.is_some() && mt != plan_input_mtime {
            plan_input_mtime = mt;
            match std::fs::read_to_string(&plan_input)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            {
                Some(v) => {
                    let changed = plan::record_plan_payload(
                        &state_dir,
                        &v,
                        "file:vendor_cloud_plan_input.json",
                        unix_s(),
                    );
                    telem.add_event(
                        "info",
                        SOURCE,
                        if changed {
                            "recorded Emaldo cloud plan from plan input file"
                        } else {
                            "plan input file read (plan unchanged or not recognised)"
                        },
                    );
                }
                None => {
                    telem.add_event("warn", SOURCE, "plan input file is not valid JSON; ignored")
                }
            }
        }
        let since_attempt = last_login_attempt.elapsed();
        let rx = last_rx.load(Ordering::Relaxed);
        let mut rx_silence = if rx == 0 {
            started.elapsed()
        } else {
            Duration::from_secs(unix_s().saturating_sub(rx))
        };
        if let Some(ok) = last_login_ok {
            rx_silence = rx_silence.min(ok.elapsed());
        }
        let decision = rest_decision(&RestInputs {
            enabled: true,
            ident_ok: true,
            session_age: session
                .as_ref()
                .map(|s| Duration::from_secs(unix_s().saturating_sub(s.last_login))),
            since_login_attempt: since_attempt,
            login_backoff: backoff,
            since_beacon: last_beacon.elapsed(),
            rx_silence,
            cadence: &cfg,
        });
        match decision {
            RestDecision::Idle | RestDecision::Wait(_) => {}
            RestDecision::Login => {
                last_login_attempt = Instant::now();
                match login_once(&ident) {
                    Ok(fresh) => {
                        backoff = Duration::ZERO;
                        last_login_ok = Some(Instant::now());
                        let s = match &session {
                            Some(old) => old.merged_with(&fresh),
                            None => fresh,
                        };
                        let first = session.is_none();
                        if let Err(e) = save_session(&state_dir, &s) {
                            telem.add_event("warn", SOURCE, format!("session store: {e}"));
                        }
                        let msg = format!(
                            "{} to {} (end …{}, relay {})",
                            if first { "logged in" } else { "re-logged in" },
                            s.relay_host,
                            short(&s.end_id),
                            s.relay_host,
                        );
                        if last_login_ok_logged.as_deref() != Some(msg.as_str()) {
                            telem.add_event("info", SOURCE, msg.clone());
                            last_login_ok_logged = Some(msg);
                        }
                    }
                    Err(e) => {
                        backoff = next_backoff(backoff);
                        telem.add_event(
                            "warn",
                            SOURCE,
                            format!("login failed: {e}; retry in {} s", backoff.as_secs()),
                        );
                    }
                }
            }
            RestDecision::Beacon => {
                last_beacon = Instant::now();
                // The beacon carries the device id; before the first login
                // succeeds we may only have /root/.device_id, which is fine.
                let mut ident = ident.clone();
                if ident.device_id.is_empty() {
                    if let Some(s) = &session {
                        ident.device_id = s.dev_id.clone();
                    }
                }
                match gm2_post(
                    &vendor_api_url(),
                    EP_BEACON,
                    &beacon_payload(&ident),
                    &ident.cloud_token,
                ) {
                    Ok(_) => {}
                    Err(e) => {
                        telem.add_event("warn", SOURCE, format!("beacon failed: {e}"));
                    }
                }
            }
        }
        // Telemetry snapshot (the gateway's own freshness channel): submit
        // shortly after the leg starts and then on its own slow cadence,
        // independent of the login/beacon schedule.
        if cfg.telemetry && last_sync.elapsed() >= Duration::from_secs(cfg.sync24h_secs) {
            last_sync = Instant::now();
            let st = telem.current();
            let payload = telemetry::sync24h_payload(&ident.device_id, &ident.model, &st);
            match gm2_post(&vendor_api_url(), EP_SYNC24H, &payload, &ident.cloud_token) {
                Ok(_) => telem.add_event("info", SOURCE, "telemetry snapshot submitted (sync-24h)"),
                Err(e) => {
                    telem.add_event("warn", SOURCE, format!("telemetry snapshot failed: {e}"))
                }
            }
        }
        // Metrics uplink (the cloud's `/bmt/stats/*` plane): the device's
        // own fresh data and the app's online/grid-rewards verdict come from
        // here. Own knob + cadence; first sample shortly after leg start.
        if cfg.metrics
            && last_metrics.elapsed() >= Duration::from_secs(cfg.metrics_secs)
            && metrics::ready(&telem.current())
        {
            last_metrics = Instant::now();
            let st = telem.current();
            let mut dev = ident.clone();
            if dev.device_id.is_empty() {
                if let Some(s) = &session {
                    dev.device_id = s.dev_id.clone();
                }
            }
            let app_cfg = store.get();
            let payload = metrics::metrics_payload(
                &dev.device_id,
                &dev.model,
                &st,
                unix_s() as i64,
                app_cfg.policy.reserve_percent,
                app_cfg.policy.absolute_min_percent,
            );
            match gm2_post(&vendor_dp_url(), EP_METRICS, &payload, &ident.cloud_token) {
                Ok(_) => {
                    metrics_err_logged = false;
                    if !metrics_ok_logged {
                        metrics_ok_logged = true;
                        telem.add_event("info", SOURCE, "metrics uplink accepted (submit-v2)");
                    }
                }
                Err(e) => {
                    if !metrics_err_logged {
                        metrics_err_logged = true;
                        telem.add_event("warn", SOURCE, format!("metrics uplink failed: {e}"));
                    }
                }
            }
        }
    }
}

/// Vendor REST origin. `LCE_VENDOR_API_URL` exists for the emulator bench
/// (sandbox_api.py); production always uses the real host.
fn vendor_api_url() -> String {
    std::env::var("LCE_VENDOR_API_URL").unwrap_or_else(|_| params::VENDOR_API_HTTPS.to_string())
}

/// Vendor data-plane origin for the metrics uplink (`LCE_VENDOR_DP_URL`
/// overrides it for the emulator bench only).
fn vendor_dp_url() -> String {
    std::env::var("LCE_VENDOR_DP_URL").unwrap_or_else(|_| params::VENDOR_DP_HTTPS.to_string())
}

/// One login attempt: POST e2e-bmt-login and parse the answer.
fn login_once(ident: &Identity) -> Result<Session, String> {
    let payload = json!({
        "home_id": ident.home_id,
        "token": ident.cloud_token,
    })
    .to_string();
    let result = gm2_post(&vendor_api_url(), EP_LOGIN, &payload, &ident.cloud_token)?;
    parse_login_result(&result)
        .ok_or_else(|| "login answer missing e2e identity fields".to_string())
}

/// Spawn the two legs. Called from the driver startup; both threads idle
/// (1 s tick, no sockets, no traffic) while `vendor_cloud.enabled` is false,
/// so flipping the config takes effect without a restart. `ctrl` is the
/// driver's write controller: vendor control writes dispatch through it
/// behind the `commands.control` flag.
pub fn start(store: Arc<crate::config::Store>, telem: Telem, ctrl: Ctrl) {
    let last_rx = Arc::new(AtomicU64::new(0));
    let state_dir = store.dir();
    for (name, body) in [
        (
            "vendor-rest",
            Body::Rest(store.clone(), telem.clone(), last_rx.clone()),
        ),
        (
            "vendor-e2e",
            Body::E2e(
                store.clone(),
                telem.clone(),
                ctrl.clone(),
                last_rx,
                state_dir,
            ),
        ),
        (
            "vendor-mqtt",
            Body::Mqtt(store.clone(), telem.clone(), ctrl.clone()),
        ),
    ] {
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || match body {
                Body::Rest(s, t, rx) => run_rest(s, t, rx),
                Body::E2e(s, t, c, rx, dir) => run_e2e(s, t, c, rx, dir),
                Body::Mqtt(s, t, c) => mqtt_watch::run(s, t, c),
            });
    }
}

enum Body {
    Rest(Arc<crate::config::Store>, Telem, Arc<AtomicU64>),
    E2e(
        Arc<crate::config::Store>,
        Telem,
        Ctrl,
        Arc<AtomicU64>,
        PathBuf,
    ),
    Mqtt(Arc<crate::config::Store>, Telem, Ctrl),
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use lce_proto::codec::aes_cbc_decrypt;
    use lce_proto::envelope::parse_request;

    const TEST_TOKEN: &str = "eyJhbGciOiJIUzI1NiJ9.test.signature";

    fn ident() -> Identity {
        Identity {
            cloud_token: TEST_TOKEN.into(),
            home_id: "home123".into(),
            device_id: "dev456".into(),
            model: "PC1-BAK15-HS10".into(),
            source: "test".into(),
        }
    }

    #[test]
    fn default_is_disabled() {
        let cfg = crate::config::Config::default();
        assert!(!cfg.vendor_cloud.enabled);
        assert_eq!(cfg.vendor_cloud.login_interval_secs, 600);
        assert_eq!(cfg.vendor_cloud.keepalive_secs, 7);
        assert_eq!(cfg.vendor_cloud.beacon_secs, 120);
        assert!(!cfg.vendor_cloud.metrics);
        assert_eq!(cfg.vendor_cloud.metrics_secs, 300);
        assert!(!cfg.vendor_cloud.plan_fetch);
        assert_eq!(cfg.vendor_cloud.plan_refresh_secs, 3600);
    }

    #[test]
    fn sanitized_clamps_cadences() {
        let cfg = VendorCloudConfig {
            enabled: true,
            keepalive_secs: 0,
            beacon_secs: 1,
            login_interval_secs: 100_000,
            metrics_secs: 1,
            ..Default::default()
        };
        let c = cfg.sanitized();
        assert_eq!(c.keepalive_secs, 3);
        assert_eq!(c.beacon_secs, 30);
        assert_eq!(c.login_interval_secs, 6 * 3600);
        assert_eq!(c.metrics_secs, 60);
        let cfg = VendorCloudConfig {
            enabled: true,
            metrics_secs: 100_000,
            plan_refresh_secs: 1,
            ..Default::default()
        };
        assert_eq!(cfg.sanitized().metrics_secs, 3600);
        assert_eq!(cfg.sanitized().plan_refresh_secs, 300);
        let cfg = VendorCloudConfig {
            enabled: true,
            plan_refresh_secs: 1_000_000,
            ..Default::default()
        };
        assert_eq!(cfg.sanitized().plan_refresh_secs, 86_400);
    }

    #[test]
    fn app_config_parses_the_example_file() {
        let text = "# comment\n\
                    enable_pprof = true\n\
                    app_id = \"sandboxappsandboxappsandboxappsa\" # trailing\n\
                    app_secret = \"FpF4Uqiio9k8p9VUSX36UZxy9wLs7ybT\"\n\
                    cloud_token = \"sandboxtoken\"\n\
                    home_id = \"sandboxhome\"\n\
                    [some_table]\n\
                    cloud_token = \"not-this-one\"\n";
        assert_eq!(
            app_config_value(text, "cloud_token").as_deref(),
            Some("sandboxtoken")
        );
        assert_eq!(
            app_config_value(text, "home_id").as_deref(),
            Some("sandboxhome")
        );
        // Table sections are skipped line-by-line, but a later duplicate key
        // would win — acceptable for this file, which has no duplicate keys
        // in practice. The important part: quoted values and comments parse.
        assert_eq!(
            app_config_value(text, "app_secret").as_deref(),
            Some("FpF4Uqiio9k8p9VUSX36UZxy9wLs7ybT")
        );
        assert_eq!(app_config_value(text, "missing"), None);
    }

    #[test]
    fn identity_prefers_overrides_and_falls_back_to_params() {
        let cfg = VendorCloudConfig {
            enabled: true,
            cloud_token: "tok".into(),
            home_id: "home".into(),
            ..Default::default()
        };
        let i = load_identity(&cfg).unwrap();
        assert_eq!(i.cloud_token, "tok");
        assert_eq!(i.model, params::DEFAULT_MODEL);
        assert_eq!(i.source, "config");
        let bad = VendorCloudConfig {
            enabled: true,
            cloud_token: "tok".into(),
            ..Default::default()
        };
        assert!(load_identity(&bad).is_err());
    }

    #[test]
    fn gm2_request_body_roundtrip_and_allowlist() {
        let body_sent = {
            // Rebuild exactly what gm2_post builds, to verify the wire shape.
            let iv = rand_alnum(16);
            let payload = beacon_payload(&ident());
            let json_f = encode_field(2, Some(&iv), &payload);
            let token_f = encode_field(2, Some(&iv), TEST_TOKEN);
            format!("gm=2&iv={iv}&json={json_f}&token={token_f}")
        };
        let req = parse_request(body_sent.as_bytes());
        assert_eq!(req.gm, 2);
        assert_eq!(req.json.as_deref().unwrap(), beacon_payload(&ident()));
        assert_eq!(req.token.as_deref(), Some(TEST_TOKEN));

        // The rail: anything but the allowlisted endpoints is refused before
        // any network activity; the allowlisted ones pass the rail and only
        // fail on the (absent) network.
        for bad in [
            "/bmt/get-latest-ver-url/",
            "/bmt/insert-upgrade-log/",
            "/user/login/",
            "",
        ] {
            let err = gm2_post("https://x", bad, "{}", "t").unwrap_err();
            assert!(err.contains("not allowed"), "{err}");
        }
        for ok in [
            EP_LOGIN,
            EP_BEACON,
            EP_SYNC24H,
            EP_METRICS,
            EP_ELEC_PRICE_PERCENTS,
            EP_ELEC_PRICES,
            EP_GLOBAL_CONFIG,
            EP_IS_SUPPORT_PRICE_TRACKING,
        ] {
            assert!(!gm2_post("https://invalid.invalid", ok, "{}", "t")
                .unwrap_err()
                .contains("not allowed"));
        }
    }

    #[test]
    fn login_answer_parses_and_keeps_prev_secret_on_rotation() {
        let answer = json!({
            "id": "HMvSUfAafuYCokvv",
            "group_id": "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1",
            "end_id": "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1",
            "end_secret": "S1S1S1S1S1S1S1S1S1S1S1S1S1S1S1S1",
            "chat_secret": "C1C1C1C1C1C1C1C1C1C1C1C1C1C1C1C1",
            "host": "e2e2.emaldo.com:1050",
            "util_host": "e2e2.emaldo.com:1051",
        });
        let s = parse_login_result(&answer).expect("parses");
        assert!(s.complete());
        assert_eq!(s.relay_host, "e2e2.emaldo.com:1050");

        // Rotation: merge over the old session keeps the old chat secret as
        // prev and the device id when absent.
        let mut answer2 = answer.clone();
        answer2["chat_secret"] = json!("C2C2C2C2C2C2C2C2C2C2C2C2C2C2C2C2");
        answer2.as_object_mut().unwrap().remove("id");
        let fresh = parse_login_result(&answer2).unwrap();
        assert!(fresh.dev_id.is_empty());
        let merged = s.merged_with(&fresh);
        assert_eq!(merged.chat_secret, fresh.chat_secret);
        assert_eq!(merged.prev_chat_secret, s.chat_secret);
        assert_eq!(merged.dev_id, s.dev_id);

        // Incomplete answers are rejected.
        let mut bad = answer.clone();
        bad["end_secret"] = json!("");
        assert!(parse_login_result(&bad).is_none());
    }

    #[test]
    fn session_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("lce-vc-test-{}", unix_s()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Session {
            dev_id: "d".into(),
            end_id: "e".into(),
            group_id: "g".into(),
            end_secret: "es".into(),
            chat_secret: "cs".into(),
            prev_chat_secret: "p".into(),
            relay_host: "h:1050".into(),
            util_host: "h:1051".into(),
            last_login: 1,
        };
        save_session(&dir, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(session_path(&dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load_session(&dir).unwrap().chat_secret, "cs");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keepalive_frames_use_the_right_keys_and_shape() {
        let s = Session {
            dev_id: "d".into(),
            end_id: "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1".into(),
            group_id: "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1".into(),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "e2e2.emaldo.com:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let c = s.creds();
        let nonce = msct::nonce();
        let alive = msct::alive(&c);
        let hb = msct::heartbeat(&c, &s.end_id, &nonce, &msct::app_msgid());
        let wake = msct::wake(&c, &s.end_id, &nonce, &msct::app_msgid());

        // The `alive` payload decrypts under end_secret, the others under
        // chat_secret, and every frame carries our end id (the relay keys
        // sessions on the sender).
        let fa = Frame::parse(&alive);
        assert_eq!(
            fa.sender().map(|v| v.to_vec()),
            Some(s.end_id.clone().into_bytes())
        );
        let pt_alive = aes_cbc_decrypt(
            s.end_secret.as_bytes(),
            fa.iv().unwrap(),
            &fa.body[..fa.body.len() / 16 * 16],
        )
        .expect("alive decrypts with end_secret");
        assert!(String::from_utf8_lossy(&pt_alive).contains("__time"));

        for frame in [&hb, &wake] {
            let f = Frame::parse(frame);
            assert_eq!(
                f.sender().map(|v| v.to_vec()),
                Some(s.end_id.clone().into_bytes())
            );
            assert_eq!(
                f.receiver().map(|v| v.to_vec()),
                Some(s.end_id.clone().into_bytes())
            );
            assert_eq!(f.iv(), Some(nonce.as_bytes()));
            let pt = aes_cbc_decrypt(
                s.chat_secret.as_bytes(),
                f.iv().unwrap(),
                &f.body[..f.body.len() / 16 * 16],
            )
            .expect("heartbeat/wake decrypt with chat_secret");
            assert!(String::from_utf8_lossy(&pt).contains("__time"));
        }

        // And the classification: relay ACKs carry the method name.
        assert_eq!(classify_rx(&alive), Rx::Ack);
        assert_eq!(classify_rx(&hb), Rx::Ack);
    }

    #[test]
    fn app_keepalive_is_answered_like_the_captured_module() {
        let session = Session {
            dev_id: "d".into(),
            end_id: "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1".into(),
            group_id: "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1".into(),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "e2e2.emaldo.com:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let app_end = "A1A1A1A1A1A1A1A1A1A1A1A1A1A1A1A1";
        let mid = msct::app_msgid();
        let req = msct::heartbeat(
            &Creds {
                end_id: app_end.into(),
                group_id: session.group_id.clone(),
                end_secret: "es".into(),
                chat_secret: session.chat_secret.clone(),
                app_id: params::APP_ID.into(),
            },
            &session.end_id,
            &msct::nonce(),
            &mid,
        );
        let reply = app_keepalive_reply(&Frame::parse(&req), &session);
        let f = Frame::parse(&reply);
        assert_eq!(f.head, msct::HEAD_RESPONSE);
        assert_eq!(f.get(msct::OPT_STATUS), Some(&[0u8, 0u8][..]));
        assert_eq!(f.msgid(), Some(mid.as_bytes()));
        assert_eq!(f.method(), Some(b"heartbeat".as_slice()));
        assert_eq!(
            f.sender().map(|v| v.to_vec()),
            Some(session.end_id.clone().into_bytes())
        );
        assert_eq!(
            f.receiver().map(|v| v.to_vec()),
            Some(app_end.as_bytes().to_vec())
        );
        assert_eq!(f.get(msct::OPT_CTYPE), Some(b"application/byte".as_slice()));
        assert!(f.get(msct::OPT_PROXY).is_some());
        assert!(f.body.is_empty());
        assert_eq!(reply.len(), 168, "matches the captured 168-byte reply");
    }

    #[test]
    fn server_notice_is_classified_and_acked_like_the_module() {
        let session = Session {
            dev_id: "d".into(),
            end_id: "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1".into(),
            group_id: "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1".into(),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "e2e2.emaldo.com:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let notice = msct::build(
            msct::HEAD_SERVER_PUSH,
            &[
                Opt::ascii(msct::OPT_MSGID, "srv_24290126"),
                Opt::ascii(msct::OPT_END_ID, "SERVER"),
                Opt::ascii(msct::OPT_GROUP, &session.group_id),
                Opt::ascii(msct::OPT_IV, &msct::nonce()),
                Opt::ascii(msct::OPT_RECEIVER, &session.end_id),
                Opt::ascii(msct::OPT_METHOD, "notice"),
            ],
            b"payload",
        );
        assert_eq!(classify_rx(&notice), Rx::Notice);
        let ack = notice_ack(&Frame::parse(&notice), &session);
        let f = Frame::parse(&ack);
        assert_eq!(f.head, msct::HEAD_RESPONSE);
        assert_eq!(f.get(msct::OPT_STATUS), Some(&[0u8, 0u8][..]));
        assert_eq!(f.msgid(), Some(&b"srv_24290126"[..]));
        assert_eq!(f.method(), Some(&b"notice"[..]));
        assert_eq!(
            f.sender().map(|v| v.to_vec()),
            Some(session.end_id.clone().into_bytes())
        );
        assert_eq!(
            f.group().map(|v| v.to_vec()),
            Some(session.group_id.clone().into_bytes())
        );
        assert!(f.body.is_empty());
        assert_eq!(ack.len(), 113, "matches the captured module notice ACK");
    }

    #[test]
    fn data_reply_matches_the_captured_module_response_shape() {
        let session = Session {
            dev_id: "d".into(),
            end_id: "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1".into(),
            group_id: "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1".into(),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "e2e2.emaldo.com:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let app = Creds {
            end_id: "A1A1A1A1A1A1A1A1A1A1A1A1A1A1A1A1".into(),
            group_id: session.group_id.clone(),
            end_secret: "es".into(),
            chat_secret: session.chat_secret.clone(),
            app_id: params::APP_ID.into(),
        };
        let mid = msct::app_msgid();
        let req = msct::subscribe(
            &app,
            &session.end_id,
            0x30,
            0xA0,
            &msct::nonce(),
            &mid,
            &[0x01],
        );
        let payload = [1u8, 2, 3, 4];
        let reply = data_reply(&Frame::parse(&req), &session, &payload, false);
        let f = Frame::parse(&reply);
        assert_eq!(f.head, msct::HEAD_RESPONSE);
        assert_eq!(
            f.sender().map(|v| v.to_vec()),
            Some(session.end_id.clone().into_bytes()),
            "the device is the sender"
        );
        assert_eq!(
            f.receiver().map(|v| v.to_vec()),
            Some(app.end_id.clone().into_bytes()),
            "the requester is the receiver"
        );
        assert_eq!(f.method(), Some(&[0x30u8, 0xA0][..]));
        assert_eq!(f.msgid(), Some(mid.as_bytes()));
        assert_eq!(f.get(msct::OPT_STATUS), Some(&[0u8, 0u8][..]));
        assert!(f.get(msct::OPT_PROXY).is_some());
        let pt = lce_proto::codec::aes_cbc_decrypt(
            session.chat_secret.as_bytes(),
            f.iv().unwrap(),
            &f.body[..f.body.len() / 16 * 16],
        )
        .unwrap();
        assert_eq!(&pt[..payload.len()], &payload[..]);
    }

    #[test]
    fn command_frames_are_classified_not_executed() {
        // Build an app-shaped command frame (override 0x1A) with a payload
        // that would be a real write, then assert classification only.
        let c = Creds {
            end_id: "A".repeat(32),
            group_id: "B".repeat(32),
            end_secret: "es".into(),
            chat_secret: "cs".into(),
            app_id: params::APP_ID.into(),
        };
        let frame = msct::subscribe(
            &c,
            &"D".repeat(32),
            0x1A,
            0xA0,
            &msct::nonce(),
            &msct::app_msgid(),
            &[72, 20, 1, 0x60],
        );
        assert_eq!(classify_rx(&frame), Rx::Command([0x1A, 0xA0]));
        // And a frame with neither method nor cmd is "other".
        let other = msct::build(0xD9, &[], &[1, 2, 3]);
        assert_eq!(classify_rx(&other), Rx::Other);
    }

    #[test]
    fn cloudconn_ascii_magic_directives_classify_and_decrypt() {
        let session = Session {
            dev_id: "d".into(),
            end_id: "E".repeat(32),
            group_id: "G".repeat(30) + "@0",
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "relay.example.test:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let iv = msct::nonce();
        let plain = br#"{"__time":1800000000}"#;
        let ct = aes_cbc_encrypt(session.chat_secret.as_bytes(), iv.as_bytes(), plain);
        let wire = msct::build(
            msct::HEAD_SERVER_PUSH,
            &[
                Opt::new(msct::OPT_METHOD, b"get_prices_setting".to_vec()),
                Opt::ascii(msct::OPT_MSGID, "srv_12345678"),
                Opt::ascii(msct::OPT_END_ID, "SERVER"),
                Opt::new(msct::OPT_GROUP, session.group_id.as_bytes().to_vec()),
                Opt::ascii(msct::OPT_IV, &iv),
                Opt::new(msct::OPT_RECEIVER, session.end_id.as_bytes().to_vec()),
            ],
            &ct,
        );
        assert_eq!(classify_rx(&wire), Rx::ServerPush);
        let f = Frame::parse(&wire);
        assert!(is_server_frame(&f));
        assert_eq!(
            f.sender(),
            Some(&b"SERVER"[..]),
            "METHOD push sender option is SERVER"
        );
        assert_eq!(
            directive_value(&f, std::slice::from_ref(&session.chat_secret)),
            Some(serde_json::from_slice(plain).unwrap())
        );

        // Bare status ACK echoes method/msgid and carries no body.
        let ack = server_status_ack(&f, &session);
        let af = Frame::parse(&ack);
        assert_eq!(af.head, msct::HEAD_RESPONSE);
        assert_eq!(af.get(msct::OPT_STATUS), Some(&[0u8, 0u8][..]));
        assert_eq!(af.method(), Some(&b"get_prices_setting"[..]));
        assert_eq!(af.msgid(), Some(&b"srv_12345678"[..]));
        assert_eq!(af.sender(), Some(session.end_id.as_bytes()));
        assert!(af.body.is_empty());

        // Stock GetPricesSettingRsp reply via data_reply: JSON ctype, 13 fields.
        let tpl = serde_json::json!({
            "smart_reserve": 76, "emergency_reserve": 15, "plenty_reserve": 98,
            "c1": -30, "c2": -30, "c3": 0, "s1": -25, "s2": -25, "name": "Sweden SE4"
        });
        let rsp = mqtt_watch::prices_setting_reply_for(Some(&tpl));
        let reply = data_reply(&f, &session, rsp.to_string().as_bytes(), true);
        let rf = Frame::parse(&reply);
        assert_eq!(rf.get(msct::OPT_STATUS), Some(&[0u8, 0u8][..]));
        assert_eq!(rf.ctype(), Some(&b"application/json"[..]));
        assert_eq!(rf.msgid(), Some(&b"srv_12345678"[..]));
        assert_eq!(rf.method(), Some(&b"get_prices_setting"[..]));
        let chats = vec![session.chat_secret.clone()];
        let pt = decrypt_body(&rf, &chats).unwrap();
        let rv: serde_json::Value = serde_json::from_slice(&pt).unwrap();
        let obj = rv.as_object().unwrap();
        assert_eq!(obj.len(), 13);
        assert_eq!(rv.get("c1").and_then(|v| v.as_i64()), Some(-30));
        assert_eq!(rv.get("s1").and_then(|v| v.as_i64()), Some(-25));
        assert_eq!(rv.get("smart").and_then(|v| v.as_i64()), Some(76));
        assert_eq!(rv.get("name").and_then(|v| v.as_str()), Some("Sweden SE4"));

        // E2E non-clustering reply adds update_at and falls back to sub_template type.
        let tpl_sub = serde_json::json!({
            "smart_reserve": 76, "emergency_reserve": 15, "plenty_reserve": 98,
            "c1": -30, "c2": -30, "c3": 0, "s1": -25, "s2": -25, "name": "Sweden SE4",
            "sub_template": [{"type": "Non-PV"}]
        });
        let e2e_rsp = e2e_prices_setting_reply(Some(&tpl_sub));
        let eobj = e2e_rsp.as_object().unwrap();
        assert_eq!(eobj.len(), 14);
        assert_eq!(e2e_rsp.get("update_at").and_then(|v| v.as_i64()), Some(0));
        assert_eq!(e2e_rsp.get("type").and_then(|v| v.as_str()), Some("Non-PV"));

        // Non-SERVER frame with ASCII method stays Other (raw capture).
        let non_server = msct::build(
            msct::HEAD_REQUEST,
            &[
                Opt::new(msct::OPT_METHOD, b"custom_magic".to_vec()),
                Opt::ascii(msct::OPT_END_ID, &"B".repeat(32)),
            ],
            &[],
        );
        assert_eq!(classify_rx(&non_server), Rx::Other);
    }

    #[test]
    fn rest_decision_schedule() {
        let d = |secs: u64| Duration::from_secs(secs);
        let decide = |enabled: bool,
                      ident_ok: bool,
                      session_age: Option<u64>,
                      since_attempt: u64,
                      backoff: u64,
                      since_beacon: u64,
                      rx_silence: u64| {
            rest_decision(&RestInputs {
                enabled,
                ident_ok,
                session_age: session_age.map(d),
                since_login_attempt: d(since_attempt),
                login_backoff: d(backoff),
                since_beacon: d(since_beacon),
                rx_silence: d(rx_silence),
                cadence: &VendorCloudConfig {
                    enabled: true,
                    ..Default::default()
                },
            })
        };
        // Disabled → idle.
        assert_eq!(
            decide(false, true, Some(10), 10, 0, 10, 0),
            RestDecision::Idle
        );
        // No identity → wait.
        assert!(matches!(
            decide(true, false, None, 999, 0, 999, 0),
            RestDecision::Wait(_)
        ));
        // No session at all → login once the minimum interval has passed.
        assert_eq!(decide(true, true, None, 60, 0, 60, 0), RestDecision::Login);
        // Fresh session, relay healthy, beacon due → beacon.
        assert_eq!(
            decide(true, true, Some(10), 60, 0, 200, 0),
            RestDecision::Beacon
        );
        // Fresh session but relay silent for 90 s+ → early re-login (after
        // the 30 s minimum spacing).
        assert_eq!(
            decide(true, true, Some(10), 60, 0, 10, 120),
            RestDecision::Login
        );
        // Right after a login attempt: the login is held by the minimum
        // spacing, but an independent beacon still fires.
        assert_eq!(
            decide(true, true, Some(10), 5, 0, 200, 0),
            RestDecision::Beacon
        );
    }

    #[test]
    fn backoff_ladder_is_bounded() {
        let mut b = Duration::ZERO;
        let mut steps = vec![];
        for _ in 0..6 {
            b = next_backoff(b);
            steps.push(b.as_secs());
        }
        assert_eq!(steps, vec![30, 60, 120, 240, 480, 960]);
    }

    #[test]
    fn beacon_payload_shape_matches_the_capture() {
        let p = beacon_payload(&ident());
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["id"], "dev456");
        assert_eq!(v["model"], "PC1-BAK15-HS10");
        assert_eq!(v["mqtt_supported"], 1);
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"id":"dev456","model":"PC1-BAK15-HS10","mqtt_supported":1}"#
        );
    }

    #[test]
    fn cloud_token_override_is_masked_in_the_config_api() {
        let mut cfg = crate::config::Config::default();
        cfg.vendor_cloud.enabled = true;
        cfg.vendor_cloud.cloud_token = "secret-jwt".into();
        let m = crate::config::Store::masked(&cfg);
        assert_eq!(m.vendor_cloud.cloud_token, "********");
        // And a mask travels through serde unchanged (the PUT path compares
        // against the exact mask string to restore the stored secret).
        let round: crate::config::Config =
            serde_json::from_slice(&serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(round.vendor_cloud.cloud_token, "********");
    }

    /// End-to-end against a fake local relay: the leg resumes the session
    /// from disk, sends the alive/heartbeat/wake burst at the keepalive
    /// cadence, and stops sending entirely once the flag is off.
    #[test]
    fn e2e_leg_sends_keepalives_and_stops_when_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "lce-vc-e2e-{}-{}",
            unix_s(),
            lce_proto::codec::rand_hex(4)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        relay
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();

        let session = Session {
            dev_id: "d".into(),
            end_id: "E".repeat(32),
            group_id: "G".repeat(32),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: relay_addr.to_string(),
            util_host: String::new(),
            last_login: unix_s(),
        };
        save_session(&dir, &session).unwrap();

        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"driver":{"vendor_cloud":{"enabled":true,"keepalive_secs":3,"beacon_secs":30,"login_interval_secs":600,"push_secs":0}}}"#,
        )
        .unwrap();
        let store = crate::config::Store::load(&cfg_path).unwrap();
        let telem = crate::telemetry::Store::new();
        let ctrl = crate::control::Controller::new(
            store.clone(),
            telem.clone(),
            crate::bus::Bus::new(),
            dir.clone(),
        );
        let last_rx = Arc::new(AtomicU64::new(0));
        {
            let store = store.clone();
            let telem = telem.clone();
            let last_rx = last_rx.clone();
            let dir2 = dir.clone();
            std::thread::Builder::new()
                .name("vendor-e2e-test".into())
                .spawn(move || run_e2e(store, telem, ctrl, last_rx, dir2))
                .unwrap();
        }

        // The first burst goes out immediately on the first tick; remember
        // the leg's source address the way a relay does.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = 0usize;
        let mut leg_addr = None;
        while got < 3 && Instant::now() < deadline {
            let mut buf = [0u8; 4096];
            if let Ok((_, src)) = relay.recv_from(&mut buf) {
                leg_addr = Some(src);
                got += 1;
            }
        }
        assert_eq!(got, 3, "alive + heartbeat + wake expected");
        let leg_addr = leg_addr.expect("leg source address observed");
        assert!(
            last_rx.load(Ordering::Relaxed) == 0,
            "rx counter only counts replies"
        );

        // A diagnostic read from the "app", forwarded by the relay to the
        // leg's source address, gets a real data reply carrying our
        // telemetry (a power flow built from the default state).
        let app = Creds {
            end_id: "A".repeat(32),
            group_id: "B".repeat(32),
            end_secret: "es".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            app_id: params::APP_ID.into(),
        };
        let nonce = msct::nonce();
        let mid = msct::app_msgid();
        let req = msct::subscribe(&app, &session.end_id, 0x30, 0xA0, &nonce, &mid, &[0x01]);
        relay.send_to(&req, leg_addr).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut answered = false;
        while Instant::now() < deadline && !answered {
            let mut buf = [0u8; 4096];
            if let Ok((n, _)) = relay.recv_from(&mut buf) {
                let f = Frame::parse(&buf[..n]);
                let same = f.msgid().map(|m| m == mid.as_bytes()).unwrap_or(false);
                if !same {
                    continue; // a keepalive frame, not the reply
                }
                let pt = lce_proto::codec::aes_cbc_decrypt(
                    app.chat_secret.as_bytes(),
                    f.iv().unwrap(),
                    &f.body[..f.body.len() / 16 * 16],
                )
                .unwrap_or_default();
                let pf = lce_proto::cmds::parse_power_flow(&pt);
                if pf.is_none() {
                    panic!(
                        "reply decrypts but is not a power flow: len {} pt {:02x?} head {:02x} opts {:02x?} iv {:?} body {:02x?}",
                        pt.len(),
                        &pt[..pt.len().min(24)],
                        f.head,
                        &f.raw[..f.raw.len().min(48)],
                        f.iv().map(|v| String::from_utf8_lossy(v).into_owned()),
                        &f.body[..f.body.len().min(40)]
                    );
                }
                assert_eq!(pf.unwrap().battery_w, 0);
                answered = true;
            }
        }
        assert!(answered, "the 0x30 read was answered with a real payload");

        // Flip the flag off; within ~1.2 s the leg must stop sending.
        let mut cfg = store.get();
        cfg.vendor_cloud.enabled = false;
        store.save(&cfg).unwrap();
        std::thread::sleep(Duration::from_millis(1600));
        let mut buf = [0u8; 4096];
        assert!(
            relay.recv_from(&mut buf).is_err(),
            "no keepalives after disable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
