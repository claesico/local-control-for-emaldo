// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Device-local configuration for the Rust driver.
//
// The config file lives at /root/emaldo-driver.toml on the module. It is
// deliberately NOT /root/config.toml: that file belongs to the vendor app
// and must stay untouched so vendor-mode rollback keeps working.
// Writes are atomic (tmp + rename) and keep one .bak. Secrets are masked
// in API responses; an all-stars password means "keep existing".

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// One MQTT-steered setting: `topic` (no wildcards) sets the config field at
/// `path`, a JSON pointer such as `/policy/emergency_charge_enabled`.
/// (Ported from Hannes Westman's fork.)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MqttOverride {
    pub topic: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MqttConfig {
    /// mqtt://host:1883 or mqtts://host:8883. Empty = MQTT disabled.
    #[serde(default)]
    pub broker_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// External topics that steer config fields (`mqtt_override.rs`). Each
    /// payload is applied before the next policy tick when it differs from
    /// the one last applied from that topic. Empty = nothing is steered.
    /// Wildcard topics and the mqtt/web/admin/control/paths/hardware
    /// sections are refused; applied and refused values are logged.
    #[serde(default)]
    pub overrides: Vec<MqttOverride>,
    /// Default: emaldo/powercore
    #[serde(default = "default_topic_prefix")]
    pub topic_prefix: String,
    #[serde(default = "default_true")]
    pub ha_discovery: bool,
    #[serde(default = "default_discovery_prefix")]
    pub discovery_prefix: String,
    /// Namespace of the Home Assistant unique ids (`<prefix>:<device>:<object>`).
    /// Bump this after entities were deleted in the HA UI: Home Assistant keeps
    /// deleted unique ids and ignores (and cleans up) their discovery configs
    /// forever, so re-publishing the same ids never brings the entities back.
    #[serde(default = "default_unique_prefix")]
    pub unique_prefix: String,
    /// Skip TLS certificate verification for mqtts (LAN brokers).
    #[serde(default)]
    pub tls_insecure: bool,
    /// Optional shared secret for the `cmd/#` topics: when set, every command
    /// must carry `"token": "<secret>"` in its JSON payload or it is refused
    /// (the refusal is answered on `resp/<cmd>` and logged to Events). Empty
    /// = accept, in which case the broker's ACLs are the only gate — on an
    /// open broker anyone who can publish can steer the battery (`set_mode`,
    /// limits, overrides).
    #[serde(default)]
    pub command_token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebConfig {
    /// Default: 0.0.0.0:4443 (TLS), the address the bridge role uses too.
    /// LAN-only by deployment; the server binds exactly this address.
    #[serde(default = "default_listen")]
    pub listen_addr: String,
    /// Optional plain-HTTP listener for LAN use (e.g. "0.0.0.0:8080";
    /// empty = off). Unlike `listen_addr` this one ALWAYS refuses peers
    /// outside loopback/`lan_cidrs`, whatever `lan_only` says — a
    /// credential-carrying page without TLS has no business leaving the
    /// LAN. Note: service workers (PWA install) require the HTTPS port.
    #[serde(default)]
    pub http_listen_addr: String,
    /// PEM paths. Empty = generate a self-signed cert on first start and
    /// persist it next to the config file (web-cert.pem / web-key.pem).
    #[serde(default)]
    pub tls_cert: String,
    #[serde(default)]
    pub tls_key: String,
    /// Operator boundary, the same rule the bridge role applies: a peer
    /// outside `lan_cidrs` is refused before any route runs. Loopback is
    /// always allowed, which keeps the local probe scripts working.
    #[serde(default = "default_true")]
    pub lan_only: bool,
    /// Also answer on the standard ports so `http://<name>.local` and
    /// `https://<name>.local` work without typing a port: HTTPS on 443 (the
    /// same UI as `listen_addr`) and HTTP on 80, which only redirects to
    /// HTTPS. A port that is already taken is logged and skipped. The LAN
    /// boundary applies to both. (Ported from Hannes Westman's fork.)
    #[serde(default = "default_true")]
    pub standard_ports: bool,
    #[serde(default = "default_lan_cidrs")]
    pub lan_cidrs: Vec<String>,
    /// Whether `/api/v1/live` answers without a session, which is what puts
    /// the power-flow diagram on the sign-in page. Off: the figures — the
    /// house load and the car as much as the solar — appear only behind the
    /// login. `/live` is already closed to non-LAN peers and before a
    /// password exists; this switch closes it for the LAN too.
    #[serde(default = "default_true")]
    pub live_without_login: bool,
    /// Name shown as the logo on every page. Served without a login (the
    /// sign-in page needs it), so it must not hold anything private.
    /// (Ported from Hannes Westman's fork; default name is ours.)
    #[serde(default = "default_brand_name")]
    pub brand_name: String,
    /// Overview power-flow diagram: "illustrated" (pictures, the default) or
    /// "simple" (line icons). Served without a login, like `brand_name`.
    #[serde(default = "default_flow_style")]
    pub flow_style: String,
    /// The flow diagram's numbers: "watt" (the default), "ampere" (at 230 V)
    /// or "cost" (what the flow costs per hour at the current price, in the
    /// shown currency). Served without a login, like `flow_style`.
    #[serde(default = "default_flow_unit")]
    pub flow_unit: String,
    /// Colour scheme: "system" (follow the OS's prefers-color-scheme, the
    /// default), "dark" or "light" (forced). Served without a login, like
    /// `brand_name` — the sign-in page follows the theme too.
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Overview card "Saved today": what the house paid for grid power since
    /// local midnight against what it would have paid without the battery.
    /// Off by default; while off the page never asks for it and the unit
    /// never computes it. Served without a login, like `flow_style`.
    #[serde(default)]
    pub show_savings: bool,
    /// Check GitHub for a newer release when an admin signs in and show an
    /// update banner with the changelog. Off by default: manual checks in
    /// Updates & Logs still work either way.
    #[serde(default)]
    pub update_check_at_login: bool,
    /// Planner id the Plan tab marks "(recommended)", e.g. "dp" (default) or
    /// a plugin's id. Chosen by whoever builds or runs the unit, not by the
    /// planner itself. Empty, or an id that is not registered: no mark.
    #[serde(default = "default_recommended_planner")]
    pub recommended_planner: String,
}

fn default_brand_name() -> String {
    "Local Control for Emaldo".into()
}

fn default_flow_style() -> String {
    "illustrated".into()
}

fn default_flow_unit() -> String {
    "watt".into()
}

fn default_theme() -> String {
    "system".into()
}

fn default_recommended_planner() -> String {
    "dp".into()
}

fn default_lan_cidrs() -> Vec<String> {
    vec!["192.168.0.0/16".into(), "172.16.0.0/12".into()]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HardwareConfig {
    /// Hardware profile supplying the fixed ports/baud/slaves/sysfs for a
    /// known model. "powercore2" (default) = the live HiSolar unit:
    /// inverters USB3/USB0/USB2 @9600 slave 1, b-sensor USB1 @9600 slave 1,
    /// MCU sysfs /sys/class/mcu/mcu1, CAN can0. "powerstore" = the BST Power
    /// Store: inverters USB0/USB2/USB3 @9600 slave 0xFF, family pinned to
    /// "bst", b-sensor meter on, CAN_BMS polling on (battery truth is the CAN
    /// bus). Explicit fields below still override the profile.
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Inverter register family: "auto" (default — one probe at startup
    /// picks HiSolar or BST), "hisolar" (Power Core: 0x0FA0 telemetry,
    /// 0x0FD8 setpoint via FC16) or "bst" (Power Store: 0xFE06 telemetry,
    /// 0xFE1D setpoint via FC06, sign-inverted; see regs.rs). Anything else
    /// is normalized to "auto" on load.
    #[serde(default = "default_inv_family")]
    pub inverter_family: String,
    #[serde(default = "default_serial_port")]
    pub serial_port: String,
    #[serde(default = "default_baud")]
    pub serial_baud: u32,
    #[serde(default = "default_inv_slave")]
    pub inverter_slave_id: u8,
    #[serde(default = "default_bms_slave")]
    pub battery_slave_id: u8,
    #[serde(default = "default_poll")]
    pub poll_interval_secs: u64,
    /// Synthetic telemetry instead of the serial bus. Demos/dev only.
    #[serde(default)]
    pub simulate: bool,
    /// Apply the provisional (unvalidated) register->field mapping to live
    /// reads. Bench only; on real hardware the raw windows are exposed
    /// without interpretation until the map is validated.
    #[serde(default)]
    pub map_unvalidated: bool,
    /// false = never open the serial port; telemetry comes from the MCU
    /// sysfs only. This is the mode for running next to the vendor app on
    /// the live battery (Modbus is single-master).
    #[serde(default = "default_true")]
    pub bus_enabled: bool,
    #[serde(default = "default_mcu_sysfs")]
    pub mcu_sysfs: String,
    /// Re-assert inverter_0..2 = 1 in the MCU sysfs (keeps the three
    /// inverter outputs switched on). Off by default.
    #[serde(default)]
    pub inverter_switches: bool,
    /// Inverter Modbus ports, one per inverter (A/B/C). Empty = use the
    /// single `serial_port`. On HiSolar live: USB3, USB0, USB2.
    #[serde(default)]
    pub inverter_ports: Vec<String>,
    /// Read-only Bmtp polling over the housekeeping MCU's UART
    /// (`/dev/ttymxc2`). Off by default: the MCU is single-master and the
    /// vendor app owns it while the vendor stack runs. Only enable in a
    /// controlled window. Ignored while `mcu_port` is the `mcu_driver` node
    /// (`/dev/mcu1` on live), where every write goes out as a LoRa packet.
    #[serde(default)]
    pub mcu_protocol: bool,
    /// The node held open so that the MCU sysfs accepts writes, and the port
    /// for Bmtp when `mcu_protocol` is on.
    #[serde(default = "default_mcu_port")]
    pub mcu_port: String,
    /// Only applied to a tty; /dev/mcu1 is a char device whose UART is
    /// configured by the MCU kernel driver.
    #[serde(default = "default_mcu_baud")]
    pub mcu_baud: u32,
    #[serde(default = "default_mcu_timeout_ms")]
    pub mcu_timeout_ms: u64,
    /// Send the sidecar control writes (`0xFF11`, `0x0008 EvGunControl`,
    /// `0x0006 LInControl`) that the vendor app uses to keep peripherals —
    /// notably the EV gun — enabled. Off by default; only meaningful where the
    /// sidecar answers (it hangs soon after boot). See docs/EV_PROTOCOL.md.
    #[serde(default)]
    pub mcu_control: bool,
    /// Read-only SocketCAN listener for the DIN cabinet/BMS bus.
    #[serde(default)]
    pub can_listen: bool,
    /// Active CAN_BMS polling (discovery + BAK tunnel) instead of the passive
    /// listener. Needed when the vendor app is retired (packs only answer
    /// polls). Requires exclusive CAN; use for the takeover mode.
    #[serde(default)]
    pub can_poll: bool,
    /// Optional required (cabinet, seat) pairs for active polling at startup.
    /// A seat missing from the first discovery cannot otherwise be known.
    #[serde(default)]
    pub expected_bak_seats: Vec<(u8, u8)>,
    #[serde(default = "default_can_iface")]
    pub can_iface: String,
    /// b-sensor (grid/load energy meter) sampling.
    #[serde(default)]
    pub meter_enabled: bool,
    #[serde(default = "default_meter_port")]
    pub meter_port: String,
    #[serde(default = "default_meter_baud")]
    pub meter_baud: u32,
    #[serde(default = "default_meter_slave")]
    pub meter_slave: u8,
    #[serde(default = "default_meter_interval")]
    pub meter_interval_secs: u64,
    /// An EV charger is present (the toggle on the EV tab / Settings). This is
    /// the single visibility + polling switch: when off the EV tab, the
    /// overview EV node and the e-ink Vehicle row are hidden and the gun is not
    /// polled. Default **on** (a charger is assumed present).
    #[serde(default = "default_true")]
    pub ev_enabled: bool,
    #[serde(default = "default_ev_port")]
    pub ev_port: String,
    #[serde(default = "default_ev_baud")]
    pub ev_baud: u32,
    #[serde(default = "default_ev_timeout_ms")]
    pub ev_timeout_ms: u64,
    /// Gun polling interval, seconds. Bounded to 1..=30 on load/resolve; the
    /// water-leak EV stop runs on its own faster loop check independent of
    /// this interval so a long poll interval cannot delay a water stop.
    #[serde(default = "default_ev_interval")]
    pub ev_poll_interval_secs: u64,
    #[serde(default = "default_ev_voltage")]
    pub ev_voltage_v: u32,
    #[serde(default = "default_ev_phases")]
    pub ev_phases: u32,
    #[serde(default)]
    pub ev_max_grid_import_w: u32,
    /// Seconds the fuse guard holds back the unmet part of the car's target
    /// current after a start or a raised target, so the battery charge does
    /// not run into a car that is still ramping up. After the window the
    /// meter's own reading holds the car. Default 45 s; 0 disables the
    /// window (the main fuse guard's `limit_percent` margin still applies).
    #[serde(default = "default_ev_ramp_reserve_secs")]
    pub ev_ramp_reserve_secs: u32,
    #[serde(default)]
    pub ev_window: String,
    #[serde(default = "default_ev_require_inverters")]
    pub ev_require_inverters: bool,
    /// How the EV charges when nothing is commanded by hand.
    /// - `manual`: idle until a Start; holds the set current (fuse-capped).
    /// - `pv_excess`: only charge from PV surplus (never import from grid for
    ///   the car); current tracks surplus, capped by the fuse.
    /// - `cheapest`: charge in the cheapest hours so `ev_target_kwh` is
    ///   delivered by `ev_ready_by` (prices required).
    /// - `scheduled`: charge inside `ev_window` subject to price rules
    ///   (`ev_sched_mode` inside, `ev_outside_mode` outside), like the
    ///   external OCPP charger's Scheduled mode. Empty window: the price
    ///   rule applies at all times.
    #[serde(default = "default_ev_charge_mode")]
    pub ev_charge_mode: String,
    /// `scheduled` mode: which prices may charge inside the window
    /// (cheap_only | avoid_high | follow_schedule).
    #[serde(default = "default_ev_sched_mode")]
    pub ev_sched_mode: String,
    /// `scheduled` mode: which prices may charge outside the window
    /// (low | not_high | off).
    #[serde(default = "default_ev_outside_mode")]
    pub ev_outside_mode: String,
    /// Start automatically once a car is plugged in and the mode allows,
    /// versus waiting for the operator to press Start in the web UI.
    #[serde(default = "default_true")]
    pub ev_auto_start: bool,
    /// Front-panel **IoT button** action. "off" ignores it; "charge" starts an
    /// EV charging session (manual) when the button is held for
    /// `ev_iot_hold_s`. The button is GPIO `gpiochip0` line 27 (libgpiod), the
    /// same line the vendor `monitor` used for its factory reset — which has
    /// been removed, so pressing it now does nothing unless this is enabled.
    #[serde(default = "default_ev_iot_button")]
    pub ev_iot_button: String,
    /// Minimum press time (s) on the IoT button to trigger `ev_iot_button`'s
    /// action; shorter taps are ignored so an accidental brush does nothing.
    #[serde(default = "default_ev_iot_hold")]
    pub ev_iot_hold_s: f64,
    /// `cheapest` mode: be ready (target delivered) by this local time,
    /// `HH:MM`. Empty = no deadline (charge the cheapest hours greedily).
    #[serde(default)]
    pub ev_ready_by: String,
    /// `cheapest` mode: kWh to deliver to the car by `ev_ready_by`.
    #[serde(default)]
    pub ev_target_kwh: f64,
    /// Hard cap on the EV current (A), independent of the car and fuse. 0 =
    /// no extra cap (charger/fuse limit applies).
    #[serde(default)]
    pub ev_max_current_a: u32,
    /// Lowest current the built-in gun charges at (6..=16 A). Below it an
    /// automatic session waits instead of trickle-charging.
    #[serde(default = "default_ev_min_current")]
    pub ev_min_current_a: u32,
    /// How long a "Charge now" session on the built-in gun runs, hours.
    #[serde(default = "default_ev_charge_now_hours")]
    pub ev_charge_now_hours: u32,
    /// Allow the built-in gun and an external OCPP charger to charge at the
    /// same time. Off by default: only one runs at a time.
    #[serde(default)]
    pub ev_allow_both: bool,
    #[serde(default = "default_fb")]
    pub framebuffer: String,
    #[serde(default = "default_true")]
    pub display_enabled: bool,
    /// Wipe the panel once at start (full white, two passes). On by default in
    /// the driver role, which owns the screen; the bridge leaves the vendor
    /// app's drawing alone unless this is set. Stale e-ink pixels from an
    /// earlier renderer only go away when something clears them.
    #[serde(default)]
    pub display_clear_on_start: bool,
    /// Panel transport: "fb" (default) drives /dev/fb0 through the kernel's
    /// vendor fb_uc8276 driver (mmap + fsync); "spidev" takes over spi3.0
    /// with our userspace UC8276 driver (app/src/panel.rs) — unbinds the
    /// built-in fb driver, binds spidev, and drives reset/dc/busy GPIOs
    /// directly, gating every submission on the BUSY line. Driver role
    /// only: the bridge role must leave the panel to the vendor app.
    #[serde(default = "default_display_backend")]
    pub display_backend: String,
    /// Seconds between intentional full-refresh (de-ghosting) updates,
    /// 0 = never. Full updates replay the panel's full waveform (longer
    /// than a diff; on the fb backend they use the vendor driver's own
    /// full-refresh mode byte).
    #[serde(default = "default_display_full_every")]
    pub display_full_every: u64,
    /// EXPERIMENTAL (off by default; spidev userspace panel backend only):
    /// put the UC8276 into deep sleep (`0x07 0xA5`) after each completed
    /// update to cut panel idle power, waking it on the next update with a
    /// hardware reset + init sequence and a full-class refresh. Must be
    /// validated live on SE0420NQN23 glass before enabling on battery units.
    #[serde(default)]
    pub display_deep_sleep: bool,
    /// EXPERIMENTAL (off by default; spidev userspace panel backend only):
    /// write an all-white (`0xFF`) old-image plane via `0x10` once after panel
    /// bring-up reset/init before the first new-plane stream (same two-plane
    /// initialization U-Boot's `PIC_display_clean` performs), aligning the
    /// controller's old-plane RAM baseline with white paper.
    #[serde(default)]
    pub display_old_plane_init: bool,
    /// Show the KeepOn (UPS/backup line output) row on the e-ink panel.
    /// False (default): the unit has no backup circuits — the raw 0x0FBF
    /// register only ever shows standby noise (~1 W per inverter), so the
    /// row is hidden and KeepOn counts as 0 in the Addition balance.
    /// Toggleable from the web UI (settings); the display loop picks the
    /// change up on its next pass, no restart needed.
    #[serde(default)]
    pub display_ups_installed: bool,
    /// IANA timezone for the panel clock, e.g. "Europe/Berlin". "UTC"
    /// (default) shows UTC. Also localizes this process's log timestamps.
    #[serde(default = "default_display_timezone")]
    pub display_timezone: String,
    /// Front-panel backlight (`/sys/class/backlight/backlight-display`) while
    /// the front light is on, 0-100 (the vendor app's "set brightness and
    /// sound" slider uses the same range). The driver writes it once at start
    /// and whenever it changes here; the kernel backs it with the pwm-backlight
    /// device, so it survives restarts. 50 is the device-tree default.
    #[serde(default = "default_display_brightness")]
    pub display_brightness: u8,
    /// Seconds an idle screen stays lit before the driver switches the
    /// backlight off (the vendor app's "turn off backlight" power-save path).
    /// Turning off is skipped while the panel shows a fault or is upgrading.
    /// 0 keeps the backlight always on.
    #[serde(default = "default_display_backlight_timeout")]
    pub display_backlight_timeout_secs: u64,
}

fn default_display_timezone() -> String {
    "UTC".to_string()
}

fn default_display_brightness() -> u8 {
    50
}

fn default_display_backlight_timeout() -> u64 {
    60
}

fn default_display_backend() -> String {
    "fb".to_string()
}

fn default_display_full_every() -> u64 {
    900
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeviceConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub location: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AdminConfig {
    #[serde(default)]
    pub password_hash: String,
    #[serde(default)]
    pub password_salt: String,
}

/// Reserve recharge: let the battery sink a little below the reserve, then
/// bring it back at a higher power instead of holding it with a trickle (see
/// `reserve.rs`). (Ported from Hannes Westman's fork.)
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ReserveRechargeConfig {
    pub enabled: bool,
    /// Below reserve - this: look for the cheapest quarter-hours in the window.
    pub start_percent: f64,
    /// Below reserve - this: charge at once.
    pub band_percent: f64,
    /// Charge power, W in total.
    pub power_w: i32,
    /// How long the cheapest quarter-hour may be waited for.
    pub window_minutes: u32,
}

impl Default for ReserveRechargeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            start_percent: 1.0,
            band_percent: 2.0,
            power_w: 500,
            window_minutes: 120,
        }
    }
}

/// Phase-2 policy engine. Owns the app-level state the vendor kept in
/// leveldb (mode, reserve, limits, override slots) and translates it to
/// hardware setpoints. Everything here is computed and journaled even
/// when writes are disabled (dry-run visibility).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// Run the policy loop (computes setpoints; writes only when
    /// control.writes_enabled is also true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// auto | idle | charge | discharge
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Never discharge below this SOC %.
    #[serde(default = "default_reserve")]
    pub reserve_percent: f64,
    /// Absolute minimum SOC %, defended under all circumstances: at or
    /// below it no discharge is ever commanded (whatever the mode, plan
    /// or price) and any non-charging setpoint is raised to a hold that
    /// buys the housekeeping bleed from the grid, so the battery stops
    /// losing energy. Only mode "auto" (hands off) and the stale-
    /// telemetry watchdog override it. Unlike `reserve_percent` this
    /// also covers the bleed, which no discharge clamp can stop.
    #[serde(default = "default_absolute_min")]
    pub absolute_min_percent: f64,

    /// Emergency recharge: when the SoC sits *below* `absolute_min_percent`
    /// (e.g. after a long outage, a recalibrated BMS, or a cold spell that ate
    /// the reserve), charge back up to it at any price, capped by
    /// `charge_limit_w`. This is a last-resort safety floor, not a planning
    /// behaviour: the normal defend logic only *stops* discharge. Off by
    /// default (0 = disabled) so a deliberate deep-discharge evening is not
    /// turned into an expensive import.
    #[serde(default)]
    pub emergency_charge_enabled: bool,
    #[serde(default)]
    pub reserve_recharge: ReserveRechargeConfig,
    /// Headroom above `absolute_min_percent` to recharge to, in percent
    /// (default 1 %), so the cycle does not sit exactly on the line.
    #[serde(default = "default_emergency_charge_margin")]
    pub emergency_charge_margin_percent: f64,
    /// Charge power limit in watts (0 = vendor default / no policy limit).
    #[serde(default)]
    pub charge_limit_w: i32,
    /// Discharge power limit in watts (0 = no policy limit).
    #[serde(default)]
    pub discharge_limit_w: i32,
    /// Enable the EV transient battery assist: when the car is charging and
    /// grid import would exceed the main fuse guard's limit (`fuse_guard`),
    /// the battery briefly discharges the shortfall so the house stays under
    /// the fuse while the EV current ramps down.
    #[serde(default)]
    pub ev_fuse_assist: bool,
    /// Anti-reflux: cap battery discharge when grid export would exceed
    /// this many watts (0 = disabled). Basic implementation — not a
    /// substitute for a certified anti-reflux device.
    #[serde(default)]
    pub grid_limit_w: i32,
    /// e2e-compatible override: 96 slots x 15 min (PROTOCOL.md §8):
    /// 0x80 = no override, 0 = idle, 1..100 = charge to N%, 129..255 =
    /// discharge to (256-N)%. Empty = no override table.
    #[serde(default)]
    pub override_slots: Vec<u8>,
    /// Repeat the override table every day (the vendor behavior). Default
    /// false: the table is one-shot — valid for 24 h from the moment it
    /// was set, so every quarter-hour slot runs exactly once, and it is
    /// then cleared by the policy loop.
    #[serde(default)]
    pub override_repeat: bool,
    /// Unix time a one-shot table expires (set time + 24 h); 0 = no
    /// expiry (repeating table, or no table).
    #[serde(default)]
    pub override_until: u64,
    #[serde(default = "default_marker_high")]
    pub override_high: u8,
    #[serde(default = "default_marker_low")]
    pub override_low: u8,
    /// What an empty override table — or a 0x80 ("no override") quarter —
    /// means in auto mode: 0x80 = idle (today's behaviour), 101 = cover the
    /// house (self-use: battery supplies the house's own demand). Lets a
    /// controller hand back to "cover the house" without a daily 96-slot
    /// table. Applied only in auto mode; otherwise the mode decides.
    #[serde(default = "default_override_default")]
    pub override_default: u8,
    /// The UI's "Manual schedule" choice: auto mode where the override table
    /// is the plan. Only tells the page which choice to show; the engine
    /// runs it as auto mode.
    #[serde(default)]
    pub manual_schedule: bool,
    /// Who wrote the current override table ("web", "mqtt/api"; "" = unknown
    /// or no table), and when (unix). Shown on the Schedule and Plan tabs.
    #[serde(default)]
    pub override_set_by: String,
    #[serde(default)]
    pub override_set_at: u64,
    /// Cost-aware optimizer settings (used when mode = "optimize").
    #[serde(default)]
    pub optimizer: OptimizerConfig,
    /// Inverter sleep mode (used when mode = "optimize"): in slots the
    /// planner marks `sleep`, the inverters are switched off through the
    /// housekeeping MCU (`/sys/class/mcu/mcu1/inverter_*`), which removes
    /// the entire housekeeping bleed (live-verified: packs read 0.00 A).
    #[serde(default)]
    pub sleep: SleepConfig,
    /// Cabinet water-leak protection over CAN type-9 status polls (requires
    /// `hardware.can_poll`). Reads sensors always when active; all setpoint,
    /// switch, EV and CAN control writes still honour `control.writes_enabled`.
    #[serde(default)]
    pub water: WaterConfig,
    /// Battery-protection derating: measured pack temperature, lowest cell
    /// voltage and SOC reduce the charge/discharge power that actually
    /// reaches the inverter, and hard blocks stop the unsafe direction
    /// entirely before anything is written.
    #[serde(default)]
    pub derate: DerateConfig,
    /// Battery heat-film (cell warming) control: the driver's replacement for
    /// the vendor app's temperature balancer. The "Battery is outside" switch
    /// (`battery_outdoors`) masters the cold-weather temperature guard.
    #[serde(default)]
    pub heat_film: HeatFilmConfig,
    /// Protects the facility's main fuses by lowering the charge power
    /// (see fuse.rs).
    #[serde(default)]
    pub fuse_guard: FuseGuardConfig,
    /// External car charger over OCPP 1.6J (see ocpp.rs): a wall box such as
    /// a Zaptec Go/Pro that connects to this driver on the LAN. Off by
    /// default; while off, no OCPP port is opened at all.
    #[serde(default)]
    pub ocpp_charger: OcppChargerConfig,
    /// Share the setpoint over the phases by where the load is (see
    /// `PhaseBalanceConfig`, phasebal.rs).
    #[serde(default)]
    pub phase_balance: PhaseBalanceConfig,
    /// The house-following control loop (`FollowConfig`, policy.rs). With
    /// `enabled: false` the previous damped loop runs instead.
    #[serde(default)]
    pub follow: FollowConfig,
    /// End each settlement slot near zero at the grid meter (see
    /// `SlotBalanceConfig`).
    #[serde(default)]
    pub slot_balance: SlotBalanceConfig,
}

/// Fork feature: the house-following loop, tuned to how many inverters
/// answer. A full bank gets the fast loop (1 s tick, gain 0.85, 3 s wait);
/// with a silent inverter the plant is slower and less predictable, so gain
/// goes down and the wait up instead of ringing. The 3-inverter setting is
/// only used after the bank has been complete for three ticks in a row;
/// fewer inverters switch at once. With `enabled: false` the previous
/// damped loop (fixed 5 s tick, gain 0.3) runs instead.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FollowConfig {
    /// House-following control loop: false = the previous damped loop.
    pub enabled: bool,
    pub inverters_3: FollowProfile,
    pub inverters_2: FollowProfile,
    pub inverters_1: FollowProfile,
}

impl Default for FollowConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inverters_3: FollowProfile {
                tick_ms: 1000,
                gain: 0.85,
                settle_ms: 3000,
                fast_settle_ms: 0,
                lag_delay_ms: 1200,
                lag_tau_ms: 900,
            },
            inverters_2: FollowProfile::default(),
            inverters_1: FollowProfile {
                tick_ms: 1000,
                gain: 0.35,
                settle_ms: 6000,
                fast_settle_ms: 0,
                lag_delay_ms: 0,
                lag_tau_ms: 0,
            },
        }
    }
}

impl FollowConfig {
    /// The profile for `answering` inverters, limits applied.
    pub fn profile(&self, answering: usize) -> FollowProfile {
        let p = match answering {
            0 | 1 => self.inverters_1,
            2 => self.inverters_2,
            _ => self.inverters_3,
        };
        FollowProfile {
            tick_ms: p.tick_ms.clamp(1000, 5000),
            gain: p.gain.clamp(0.05, 1.0),
            settle_ms: p.settle_ms.min(15_000),
            fast_settle_ms: p.fast_settle_ms.min(p.settle_ms),
            lag_delay_ms: p.lag_delay_ms.min(10_000),
            lag_tau_ms: p.lag_tau_ms.min(10_000),
        }
    }
}

/// Tuning of the house-following control loop for one inverter count
/// (ported from Joel Agrell's fork).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FollowProfile {
    /// Policy tick, ms (1000..=5000).
    pub tick_ms: u32,
    /// Share of the grid error corrected per step (0.05..=1.0).
    pub gain: f64,
    /// Wait after a step for the inverters to deliver it, ms (0..=15000).
    pub settle_ms: u32,
    /// Shorter wait while the grid error is above 300 W, ms (0 = none; off
    /// by default: it rang on the HIL plant).
    pub fast_settle_ms: u32,
    /// Plant model for the follower, ms (0 = off): dead time and time
    /// constant of the inverters' answer to a step, as measured live
    /// 2026-12-21 (about 2 s / 1 s through MQTT; 1.2 s / 0.9 s is used, the
    /// cautious end, because a model that is too slow costs more on a fast
    /// plant than it gains). With both set, the loop subtracts the part of
    /// its own last step that the plant has not delivered yet from the grid
    /// error, so a short load pulse is not corrected twice.
    pub lag_delay_ms: u32,
    pub lag_tau_ms: u32,
}

impl Default for FollowProfile {
    fn default() -> Self {
        Self {
            tick_ms: 1000,
            gain: 0.6,
            settle_ms: 4000,
            fast_settle_ms: 0,
            lag_delay_ms: 0,
            lag_tau_ms: 0,
        }
    }
}
/// Per-phase split of the setpoint (phasebal.rs). On by default; off, the
/// three inverters get the same third each, as the vendor writes it. With it
/// on (the fork method): in discharge each inverter covers its own phase's
/// load, in charge the thirds are limited by what the fuse guard leaves each
/// phase. Needs the grid meter and all three inverters; with a silent
/// inverter the equal split over the answering ones is used.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PhaseBalanceConfig {
    /// Whether the split is applied at all.
    pub enabled: bool,
    /// The meter phase (0 = L1, 1 = L2, 2 = L3) each inverter port feeds,
    /// in the order of `hardware.inverter_ports`.
    pub inverter_phases: [u8; 3],
    /// Share of the change toward the measured split taken per meter sample
    /// (0.05..1). 1 corrects fully per sample, which is tuned for Joel
    /// Agrell's follower; with our damped follower — and always when the
    /// battery exports at full power (see the split's export stand-down in
    /// `policy.rs`) — large gains swing. 0.5 is a good default.
    pub gain: f64,
}

impl Default for PhaseBalanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inverter_phases: [0, 1, 2],
            gain: 0.5,
        }
    }
}

/// Within-slot balancing. Where import and export inside one settlement
/// period (quarter-hour) are netted on the bill, only the net of the slot
/// costs anything. While the policy steers the grid toward zero (covering the
/// house, or storing the PV surplus), a load step is imported for the few
/// seconds the battery needs to follow, and that import stays on the bill
/// unless the same slot exports as much. With this on, the setpoint gets a
/// small offset that spreads the slot's net energy so far over the time left
/// in it: `-net_wh / hours_left`, limited to `max_correction_w`. It acts
/// from `start_after_secs` into the slot (early errors often cancel by
/// themselves) until `stop_before_secs` before its end (the grid company's
/// meter clock is not ours, and the divisor gets small). Off by default:
/// it only pays where the settlement nets per quarter-hour.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SlotBalanceConfig {
    pub enabled: bool,
    /// Seconds into the slot before the correction starts.
    pub start_after_secs: u32,
    /// Seconds before the end of the slot at which it stops.
    pub stop_before_secs: u32,
    /// Largest offset added to the setpoint, W (either direction).
    pub max_correction_w: u32,
}

impl Default for SlotBalanceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_after_secs: 300,
            stop_before_secs: 30,
            max_correction_w: 1000,
        }
    }
}

pub const MAIN_FUSE_A_RANGE: std::ops::RangeInclusive<u32> = 6..=125;
pub const FUSE_LIMIT_PERCENT_RANGE: std::ops::RangeInclusive<u32> = 50..=100;
/// Highest battery charge or discharge power the system can handle (whole
/// bank, all phases together). The hard safety limits never allow more.
pub const MAX_BATTERY_POWER_W: i32 = 10_000;

// (The fuse guard, external PV and hard-limit config shapes below are ported
// from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)

/// Main fuse guard (see fuse.rs). On by default with a small fuse, so an
/// installation that never set its size errs on the safe side.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FuseGuardConfig {
    pub enabled: bool,
    /// Rating of each phase's main fuse, A.
    pub main_fuse_a: u32,
    /// Share of the rating at which charging is limited, %.
    pub limit_percent: u32,
}

impl Default for FuseGuardConfig {
    fn default() -> Self {
        FuseGuardConfig {
            enabled: true,
            main_fuse_a: 16,
            limit_percent: 80,
        }
    }
}

impl FuseGuardConfig {
    /// Highest current per phase the guard allows, A.
    pub fn limit_a(&self) -> f64 {
        f64::from(self.main_fuse_a) * f64::from(self.limit_percent) / 100.0
    }

    pub fn valid(&self) -> bool {
        MAIN_FUSE_A_RANGE.contains(&self.main_fuse_a)
            && FUSE_LIMIT_PERCENT_RANGE.contains(&self.limit_percent)
    }

    pub fn clamp(&mut self) {
        self.main_fuse_a = self
            .main_fuse_a
            .clamp(*MAIN_FUSE_A_RANGE.start(), *MAIN_FUSE_A_RANGE.end());
        self.limit_percent = self.limit_percent.clamp(
            *FUSE_LIMIT_PERCENT_RANGE.start(),
            *FUSE_LIMIT_PERCENT_RANGE.end(),
        );
    }
}

/// External car charger over OCPP 1.6J (see `ocpp.rs`): charge limits and
/// priorities for one charge point that connects to the driver's OCPP server
/// on the LAN. This is for an external wall box (Zaptec Go / Pro and other
/// OCPP 1.6J chargers) — not the Emaldo's own EV gun.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OcppChargerConfig {
    /// The charger is used at all. Off by default: nothing listens until on.
    pub enabled: bool,
    /// Charging is paused by the user; resumes only when set back to false.
    pub paused: bool,
    /// TCP port the central system listens on (ws://, LAN). Change needs a restart.
    pub ocpp_port: u16,
    /// HTTP Basic password the charge point must send. Empty: no check (LAN only).
    pub ocpp_password: String,
    /// Highest current the car may draw ("charge speed"), A per phase.
    pub max_current_a: u32,
    /// Phases the car charges on: 1 or 3.
    pub phases: u32,
    /// Which charging gets the grid room first: "battery" or "ev".
    pub priority: crate::ev_control::Priority,
    /// Allow the car to charge while the battery is discharging. Off by default.
    pub charge_from_battery_discharge: bool,
    /// True when the charger's draw is visible to the grid meter the driver
    /// reads (the usual wiring: the box sits behind the same meter). False
    /// for a charger on a separate metering point or circuit the meter does
    /// not see: its own reported current is then added to the fuse watch,
    /// and its power added to the shown grid and load figures.
    pub in_grid_meter: bool,
    /// Lowest current the car is charged at, A. Below it the car waits, since
    /// a car at a trickle is not worth the session.
    pub min_current_a: u32,
    /// Start of the night window, "HH:MM" local time.
    pub night_start: String,
    /// End of the night window, "HH:MM" local time; may be before the start.
    pub night_end: String,
    /// Inside the night window: which prices may charge.
    pub schedule_mode: crate::ev_schedule::ScheduleMode,
    /// Outside the night window: which price level may still charge.
    pub outside_mode: crate::ev_schedule::OutsideMode,
    /// How long one "Charge now" overrides the schedule and prices, hours.
    pub charge_now_hours: u32,
    /// When the charger starts on its own: schedule | cheapest | pv_excess | manual.
    #[serde(default)]
    pub charge_mode: crate::ev_control::OcppChargeMode,
    /// `cheapest` mode: be ready (target delivered) by this local time, "HH:MM".
    #[serde(default = "default_ocpp_ready_by")]
    pub ready_by: String,
    /// `cheapest` mode: kWh to deliver to the car by `ready_by`.
    #[serde(default)]
    pub target_kwh: f64,
}

fn default_ocpp_ready_by() -> String {
    "07:00".into()
}

pub const OCPP_PORT_RANGE: std::ops::RangeInclusive<u16> = 1024..=65535;

impl Default for OcppChargerConfig {
    fn default() -> Self {
        OcppChargerConfig {
            enabled: false,
            paused: false,
            ocpp_port: 8887,
            ocpp_password: String::new(),
            max_current_a: 16,
            phases: 3,
            priority: crate::ev_control::Priority::Battery,
            charge_from_battery_discharge: false,
            in_grid_meter: true,
            min_current_a: crate::ev_control::MIN_CURRENT_A,
            night_start: "23:00".into(),
            night_end: "06:00".into(),
            schedule_mode: crate::ev_schedule::ScheduleMode::FollowSchedule,
            outside_mode: crate::ev_schedule::OutsideMode::NotHigh,
            charge_now_hours: crate::ev_charge_now::DEFAULT_CHARGE_NOW_HOURS,
            charge_mode: crate::ev_control::OcppChargeMode::default(),
            ready_by: "07:00".into(),
            target_kwh: 0.0,
        }
    }
}

impl OcppChargerConfig {
    /// Keep the numbers the charger can take; a value outside is pulled in, not rejected.
    fn clamp(&mut self) {
        self.max_current_a = self.max_current_a.clamp(
            crate::ev_control::MIN_CURRENT_A,
            crate::ev_control::MAX_CURRENT_A,
        );
        self.min_current_a = self
            .min_current_a
            .clamp(crate::ev_control::MIN_CURRENT_A, self.max_current_a);
        self.charge_now_hours = self
            .charge_now_hours
            .clamp(1, crate::ev_charge_now::MAX_CHARGE_NOW_HOURS);
        // A ready-by time that does not parse falls back to the default.
        if crate::ev_schedule::parse_hhmm(&self.ready_by).is_none() {
            self.ready_by = "07:00".into();
        }
        // The car cannot store an arbitrary amount: cap the target.
        if !self.target_kwh.is_finite() || self.target_kwh < 0.0 {
            self.target_kwh = 0.0;
        }
        self.target_kwh = self.target_kwh.min(100.0);
        // Times that do not parse fall back to the default window.
        let defaults = OcppChargerConfig::default();
        if crate::ev_schedule::parse_hhmm(&self.night_start).is_none() {
            self.night_start = defaults.night_start;
        }
        if crate::ev_schedule::parse_hhmm(&self.night_end).is_none() {
            self.night_end = defaults.night_end;
        }
        if self.phases != 1 {
            self.phases = 3;
        }
        if !OCPP_PORT_RANGE.contains(&self.ocpp_port) {
            self.ocpp_port = OcppChargerConfig::default().ocpp_port;
        }
    }
}

/// Battery-protection derating. A 0..1 level per direction is derived from
/// the pack's temperature, lowest cell voltage and SOC; the setpoint is
/// clamped to it and the unsafe direction is blocked outright. The factory
/// defaults are conservative (they stop charging below 0 °C and above
/// 55 °C, which the LFP packs forbid anyway).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DerateConfig {
    /// Master switch. Off = no clamping (not recommended with control on).
    pub enabled: bool,
    /// Below this pack temperature (lowest of the six per-pack channels)
    /// charging is blocked.
    pub charge_temp_min_c: f64,
    /// ≥ this temperature charging is blocked.
    pub charge_temp_max_c: f64,
    /// Below this temperature discharge is blocked; above it discharge is
    /// blocked too. Discharging a frozen pack is the most damaging case.
    pub discharge_temp_min_c: f64,
    pub discharge_temp_max_c: f64,
    /// Start derating charge at this pack temperature (full power to
    /// `charge_temp_min_c`, 0 at it).
    pub charge_derate_temp_low_c: f64,
    /// Start derating charge above this temperature (full power up to it,
    /// 0 at `charge_temp_max_c`).
    pub charge_derate_temp_high_c: f64,
    /// Start derating discharge above this temperature (0 at
    /// `discharge_temp_max_c`).
    pub discharge_derate_temp_high_c: f64,
    /// Charge at full power to this SOC, linearly to 0 at `soc_full_percent`
    /// (charge taper — protects the pack near the top).
    pub soc_taper_start_percent: f64,
    pub soc_full_percent: f64,
    /// Charge derating at the highest SOC. Below this the top-up is fully
    /// blocked; the taper above it is a power limit only.
    pub soc_hard_stop_percent: f64,
    /// Discharge at full power to this SOC, linearly to 0 at
    /// `soc_empty_percent`. This is the *protection* taper — it may defend
    /// below `absolute_min_percent`, policy floors remain the user choice.
    pub soc_taper_discharge_start_percent: f64,
    pub soc_empty_percent: f64,
    /// Discharge derating from the lowest cell voltage: full power above
    /// `cell_derate_high_mv`, linearly to 0 at `cell_empty_mv`.
    pub cell_derate_high_mv: u16,
    pub cell_empty_mv: u16,
    /// Hard ceiling on the whole-bank charge power (W, 0 = no ceiling beyond
    /// the per-inverter register range). Bounds a planner/command bug below
    /// the rated power of the model.
    pub max_charge_w: i32,
    /// Hard ceiling on the whole-bank discharge power (W, 0 = none).
    pub max_discharge_w: i32,
    /// Proactive current limiting: while `|battery current|` stays above
    /// `current_limit_trip_a`, ask the packs to cap their own current at
    /// ~20 A (BAK `7E D3 01 07`), released at `current_limit_release_a`
    /// with a fixed hold-off (hysteresis). Protective, pack-local; the
    /// packs refuse it when they cannot comply.
    pub proactive_current_limit: bool,
    pub current_limit_trip_a: f64,
    pub current_limit_release_a: f64,
    /// Hold the limiter on this many seconds after the current falls
    /// below the release threshold before asking for it off.
    pub current_limit_holdoff_s: u64,
    /// Whole-bank battery current ceiling (A, 0 = none), both directions:
    /// the setpoint is capped at bank voltage x this.
    pub max_bank_current_a: f64,
    /// Per-pack battery current ceiling (A, 0 = none). The setpoint is capped
    /// so the busiest pack stays under it: from the measured share of the
    /// busiest pack while current flows, else assuming an even share.
    pub max_pack_current_a: f64,
}

impl Default for DerateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            charge_temp_min_c: 0.0,
            charge_temp_max_c: 55.0,
            discharge_temp_min_c: -20.0,
            discharge_temp_max_c: 60.0,
            charge_derate_temp_low_c: 5.0,
            charge_derate_temp_high_c: 45.0,
            discharge_derate_temp_high_c: 50.0,
            soc_taper_start_percent: 95.0,
            soc_full_percent: 100.0,
            // The raw per-pack BMS SOC stalls at ~99%; treat 99.5 as "full".
            soc_hard_stop_percent: 99.5,
            soc_taper_discharge_start_percent: 10.0,
            soc_empty_percent: 3.0,
            // LFP cells sit at 3.20-3.25 V under a few kW of load even
            // when nearly full, so a 3300 mV start cut every discharge
            // (seen live: 88 % at 92 % SoC). Below 3.10 V the cell is on
            // the knee near empty, which is what this protects.
            cell_derate_high_mv: 3100,
            cell_empty_mv: 2900,
            // Three inverters at 3.6 kW each: the whole-bank ceiling.
            max_charge_w: 10800,
            max_discharge_w: 10800,
            proactive_current_limit: true,
            current_limit_trip_a: 45.0,
            current_limit_release_a: 25.0,
            current_limit_holdoff_s: 60,
            max_bank_current_a: 0.0,
            max_pack_current_a: 0.0,
        }
    }
}

/// Battery heat-film (cell warming) control.
///
/// Each pack carries a resistive heat film (Emaldo documents up to ~200 W per
/// battery "briefly ... in cold weather"). Under the vendor app its
/// `temperatureBalancer` decides when to run the films; under the **driver**
/// that app is stopped and nothing commands them, so an outdoor battery in
/// winter would never warm itself — LFP cells cannot be charged below 0 °C
/// (`derate.charge_temp_min_c`) and degrade quickly underneath. This module is
/// the driver's replacement for that balancer.
///
/// The web app's **"Battery is outside"** switch is `battery_outdoors`: the
/// master enable for the temperature guard. An outside installation is cold,
/// so the guard heats the films while the packs are cold and releases them
/// once warm; an inside installation (heated garage) stays warm, so the guard
/// idles and the films are only ever driven by an explicit manual `mode`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HeatFilmConfig {
    /// Web app "Battery is outside" switch — the temperature guard's master
    /// enable. When `true` and `mode == "auto"`, the guard turns the heat
    /// films on while the coldest pack temperature is below `on_below_c` and
    /// releases them above `off_above_c`. Defaults to `true`: the guard only
    /// ever heats when the packs are genuinely cold, so it is harmless for an
    /// inside, warm installation (it stays idle) and protects an outside one
    /// out of the box. An inside installation that does not want the packs
    /// warmed switches it off; the guard then stays idle and no film is ever
    /// commanded automatically.
    pub battery_outdoors: bool,
    /// Control mode. `"auto"` follows the temperature guard (`battery_outdoors`
    /// decides whether it is live). `"on"` / `"off"` force the films regardless
    /// of temperature — a manual override for testing and maintenance. A manual
    /// `"on"`/`"off"` is still gated by `control.writes_enabled` (dry-run when
    /// writes are not armed), like every other control write.
    pub mode: String,
    /// Start heating while the coldest pack temperature (BAK block 5) is below
    /// this °C. Default 5: LFP charging is blocked below 0 °C, so warming starts
    /// above that and the pack is ready to charge before it is needed.
    pub on_below_c: f64,
    /// Release heating once the coldest pack temperature rises above this °C.
    /// Hysteresis over `on_below_c` keeps the film from cycling every degree.
    pub off_above_c: f64,
    /// Minimum seconds between heat-film on/off transitions. The film draws
    /// real power from the pack, so the guard rate-limits itself rather than
    /// chattering around the thresholds.
    pub min_interval_s: u64,
}

impl Default for HeatFilmConfig {
    fn default() -> Self {
        Self {
            battery_outdoors: true,
            mode: "auto".into(),
            on_below_c: 5.0,
            off_above_c: 10.0,
            min_interval_s: 120,
        }
    }
}

/// Cabinet water-leak protection settings (`policy.water`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WaterConfig {
    /// Monitor cabinet water sensors via CAN type-9 polls (`hardware.can_poll`
    /// must also be on for any cabinet status to arrive). Default true.
    pub enabled: bool,
    /// Cabinet IDs explicitly declared absent by the operator (e.g. a
    /// permanently removed or broken cabinet): they are not polled for type-9
    /// status, their old telemetry entry is pruned, and their silence or last
    /// reading does not block startup wake or reset the 10-minute dry timer.
    /// Every other expected cabinet must still report fresh dry. Empty by
    /// default — never silently drop a cabinet on silence alone.
    pub allow_absent_cabinets: Vec<u8>,
    /// Explicit operator override for fail-closed startup: allow waking
    /// switches that were off at startup (and non-zero setpoints) before every
    /// expected cabinet has reported fresh dry. Default false (fail closed —
    /// a wet cabinet with no CAN reply can otherwise be woken blindly).
    pub allow_unmonitored_wake: bool,
}

impl Default for WaterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_absent_cabinets: Vec::new(),
            allow_unmonitored_wake: false,
        }
    }
}

/// Sleep-mode settings. The switches auto-revert ~15-20 s after a single
/// write, so while sleeping the controller re-asserts them every
/// `reassert_secs`; a dead-man switch wakes the inverters if the policy
/// loop stops updating the desired state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SleepConfig {
    /// Master switch for the feature (optimize mode only).
    pub enabled: bool,
    /// Minimum consecutive planner slots before a sleep run is used
    /// (1 slot = 15 min). Each sleep run costs one inverter off/on cycle,
    /// so short naps both wear the contactors and spend more in boot
    /// energy than they save; 4 slots (1 h) keeps the typical day at
    /// 1-3 cycles.
    pub min_slots: u32,
    /// Re-assert the off state this often (the MCU re-powers the
    /// inverters ~15-20 s after a single write).
    pub reassert_secs: u64,
    /// Minimum time between sleep/wake toggles (anti-pendling, ported from
    /// Joel Agrell's fork): a flapping request must not churn the
    /// contactors. The dead-man, the EV rail and a battery at the
    /// absolute-minimum SoC bypass it. 0 = off.
    pub min_toggle_cooldown_secs: u64,
    /// Housekeeping-MCU sysfs directory holding `inverter_0..N`.
    pub mcu_dir: String,
    /// Wake this many seconds before a non-sleep slot starts, so the
    /// inverters have booted (takes ~15-25 s) when the slot begins.
    pub prewake_secs: u64,
    /// A planned sleep while the sun is up (needs the solar site):
    /// "probe" wakes the inverters for `probe_secs` once an hour to read
    /// the PV, and stays awake storing the surplus while PV is at least
    /// `wake_pv_w`; "awake" never sleeps while the sun is up; "sleep"
    /// follows the plan. Asleep, the PV cannot be measured (the MPPTs are
    /// in the inverters), so a plan that slept on a wrong "no sun" forecast
    /// would otherwise lose the PV that comes.
    /// "meter" replaces hourly probes for AC-only sites with a live grid
    /// meter. Optimal can store sustained daytime export from Idle or Sleep.
    pub daylight: String,
    pub wake_pv_w: f64,
    pub probe_secs: u64,
    /// Dynamic PV-underrun doze (see `policy::DaylightGate`): by day, when
    /// the plan is idle and PV has stayed below `doze_pv_w` — under the
    /// inverters' own ~170 W overhead — for `doze_delay_secs`, the
    /// inverters switch off even outside planned sleep slots: staying
    /// awake then costs (overhead − PV) for nothing. While dozed off, an
    /// hourly probe wakes them for `probe_secs` to re-measure; PV at
    /// `wake_pv_w` or above ends the doze, as does any plan activity or
    /// the pre-wake window of the next non-sleep slot.
    /// The DP planner also uses this as its awake-slot standby hurdle — but
    /// only until a settled bleed measurement exists (see
    /// `optimizer.self_consumption_w`); the measurement then replaces it.
    pub doze_pv_w: f64,
    pub doze_delay_secs: u64,
}

impl Default for SleepConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_slots: 4,
            reassert_secs: 3,
            min_toggle_cooldown_secs: 30,
            mcu_dir: "/sys/class/mcu/mcu1".into(),
            prewake_secs: 60,
            daylight: "probe".into(),
            wake_pv_w: 300.0,
            probe_secs: 120,
            doze_pv_w: 150.0,
            doze_delay_secs: 300,
        }
    }
}

/// On-box optimizer: charge at cheap/PV-surplus slots, discharge at
/// expensive slots, within reserve and power limits.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct OptimizerConfig {
    /// Capacity used for planning, Wh (0 = derive from telemetry capacity).
    pub capacity_wh: f64,
    /// Minimum price spread (EUR/kWh) between charge and discharge to act.
    pub min_spread_eur_kwh: f64,
    /// Energy efficiency of round-trip, 0..1 (warehouse of losses).
    pub round_trip_eff: f64,
    /// Gap (%) the optimizer keeps between its planning floor and the absolute
    /// minimum: floor = max(reserve, absolute_min − margin). Keep it positive
    /// so the planner stops *above* the defence line and the +bleed hold is
    /// never entered in normal operation (e.g. absolute min 10 with a 5%
    /// margin → plan down to 15%, hold only below 10%). A negative value plans
    /// *into* the defence band (floor below the absolute min).
    pub reserve_margin_percent: f64,
    /// Upper SOC to charge toward (%). The raw per-pack BMS SOC stalls at
    /// ~99% (charge taper/balancing; the vendor masks this with a separate
    /// display SOC, MCU 0x102E), so a 100% target is practically
    /// unreachable and only buys a phantom top-up — default 95.
    pub max_soc_percent: f64,
    /// Housekeeping bleed of the power electronics (W the battery loses at
    /// setpoint 0). 0 = measure it live (EMA of -battery power at setpoint
    /// 0, shown as policy.self_consumption_w); >0 = fixed override. The
    /// optimizer uses it to buy the bleed directly from the grid in cheap
    /// slots ("hold") instead of round-tripping it through the battery.
    /// The DP planner plans on the measurement only once it has settled
    /// (about a quarter-hour after the first sample); until then
    /// `sleep.doze_pv_w` stays its standby hurdle. A fixed override always
    /// counts as settled.
    #[serde(default)]
    pub self_consumption_w: f64,
    /// Periodic balancing charge (the vendor's `full_charge_interval`):
    /// every N days the charge cap rises to 100% for up to 24 h so the BMS
    /// can balance near the top — running permanently below `max_soc_percent`
    /// means balancing rarely completes. 0 disables. Default 14.
    #[serde(default = "default_full_charge_interval")]
    pub full_charge_interval_days: u32,
    /// Unix time the last balancing window ended (state, like
    /// `policy.override_until`). 0 = never; the first tick after install
    /// stamps it so the first balance runs one interval later.
    #[serde(default)]
    pub full_charge_last: i64,
    /// Planner to use in optimize mode: "greedy" (default, heuristic) or
    /// "dp" (dynamic programming, cost-optimal over the horizon). Greedy is
    /// always the fallback when the DP planner cannot produce a plan.
    #[serde(default = "default_planner")]
    pub planner: String,
    /// Buy/sell price model: import markup, VAT and export fee/floor layered
    /// on the spot price. Off by default (import == export == spot).
    #[serde(default)]
    pub tariff: crate::tariff::TariffConfig,
    /// Do not discharge the battery while the car is charging: the car's pack
    /// is far bigger than the house battery, so powering it from the house pack
    /// would only drain it. Default on (Martin's standard). The planner still
    /// charges from surplus PV in EV slots.
    #[serde(default = "default_true")]
    pub ev_no_discharge: bool,
    /// Allow battery-to-grid export for profit (simplest form: a switch).
    /// Off by default: discharge serves the house only.
    #[serde(default)]
    pub sell_from_battery: bool,
    /// Let the plan decide where PV surplus goes. On: a self-use slot the
    /// planner leaves at 0 W exports the surplus, so the pack can fill from
    /// the cheapest PV hours of the day instead of the first ones. Off: a
    /// self-use slot always stores the measured surplus. Off by default until
    /// confirmed on a unit with PV: what the inverters do with PV at a 0 W
    /// setpoint has not been measured.
    #[serde(default)]
    pub pv_routing: bool,
    /// Wear cost per kWh of battery throughput (EUR/kWh), so the DP planner
    /// does not cycle the pack for amounts too small to beat degradation.
    /// A planning threshold: the DP skips a cycle unless it earns this much
    /// per kWh. Default 0.013 (~0.1 DKK): over a year of 15-min data it saved
    /// the most for any real wear up to ~0.03 EUR per kWh moved; 0.04 only
    /// pays above that. Use 0 to ignore wear.
    #[serde(default)]
    pub wear_eur_per_kwh: f64,
    /// Median spot-price profile from the last N complete published delivery
    /// days, used for the planning horizon's not-yet-published quarters (in
    /// place of today's curve mirrored +24 h) and, level-adjusted to the
    /// horizon's mean, for up to `price_extend_hours` beyond the last known
    /// price. 0 disables both. Needs the per-day price cache (`price_cache_days`
    /// retention, always ≥ 31 days); with fewer than three cached days the
    /// planner falls back to the mirrored curve.
    #[serde(default = "default_price_profile_days")]
    pub price_profile_days: u32,
    /// Hours of profile-estimated price horizon planned beyond the last
    /// published/estimated slot, so the DP can hold a charge for a cheaper
    /// day after tomorrow. 0 keeps the horizon at the published prices.
    #[serde(default = "default_price_extend_hours")]
    pub price_extend_hours: u32,
    /// Plan for this many percent more house load than forecast (0 = plan on
    /// the forecast). Running short in the evening peak costs more than
    /// energy left over, which keeps its value for the next day.
    #[serde(default)]
    pub load_margin_percent: f64,
    /// Outdoor-temperature term of the house-load forecast (heating).
    #[serde(default)]
    pub load_temp: LoadTempConfig,
    /// Values of the settings planners declare (`Planner::settings`), per
    /// planner id. The planner gets them checked against its declaration.
    #[serde(default)]
    pub planner_settings: std::collections::BTreeMap<String, lce_planner_api::Settings>,
}

/// How the house load follows the outdoor temperature: `w_per_degree` watts
/// more for every degree the outdoor air is below `below_c`, nothing above it.
/// With it on, the learned weekday profile is built from the recorded load
/// with that heating share taken out, and the forecast temperature of each
/// planned quarter-hour puts it back in — so a cold snap raises tomorrow's
/// planned load and a mild spell lowers it. Off by default: a house without
/// electric heating has nothing to gain. The location is `solar.latitude` /
/// `solar.longitude` (used whether or not the PV forecast is enabled).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LoadTempConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Extra house load per degree below `below_c` (W/°C, whole-day average).
    #[serde(default)]
    pub w_per_degree: f64,
    /// Outdoor temperature above which the load no longer depends on it (°C).
    #[serde(default = "default_load_temp_below")]
    pub below_c: f64,
}

fn default_load_temp_below() -> f64 {
    15.0
}

impl Default for LoadTempConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            w_per_degree: 0.0,
            below_c: default_load_temp_below(),
        }
    }
}

fn default_planner() -> String {
    "greedy".into()
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            capacity_wh: 0.0,
            min_spread_eur_kwh: 0.03,
            round_trip_eff: 0.90,
            reserve_margin_percent: 0.0,
            max_soc_percent: 95.0,
            self_consumption_w: 0.0,
            full_charge_interval_days: default_full_charge_interval(),
            full_charge_last: 0,
            planner: default_planner(),
            tariff: crate::tariff::TariffConfig::default(),
            ev_no_discharge: true,
            sell_from_battery: false,
            pv_routing: false,
            wear_eur_per_kwh: 0.013,
            price_profile_days: default_price_profile_days(),
            price_extend_hours: default_price_extend_hours(),
            load_margin_percent: 0.0,
            load_temp: LoadTempConfig::default(),
            planner_settings: Default::default(),
        }
    }
}

fn default_price_profile_days() -> u32 {
    7
}

fn default_price_extend_hours() -> u32 {
    24
}

fn default_full_charge_interval() -> u32 {
    14
}

/// Phase-2 write control. THE MASTER SWITCH for bus writes is
/// `writes_enabled`. In the **driver** role it defaults to on (that role owns
/// the hardware it runs on); `lce driver --read-only` or
/// `control.writes_enabled=false` turns every write into a journaled
/// WOULD-WRITE. The **bridge** role keeps it off: there the vendor app is the
/// controller and only the E2E override table moves the battery. The
/// controller re-reads the config per write, so the switch needs no restart.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlConfig {
    /// false = read-only: every write is validated + journaled as
    /// WOULD-WRITE but nothing reaches the bus. Absent in the file, the
    /// default depends on the role (driver: true, `app::main` applies it;
    /// the serde default stays false for the bridge's own `Default`).
    #[serde(default)]
    pub writes_enabled: bool,
    /// Minimum interval between writes to the same register.
    #[serde(default = "default_min_write_ms")]
    pub min_write_interval_ms: u64,
    /// Global write budget per minute.
    #[serde(default = "default_max_writes")]
    pub max_writes_per_minute: u32,
    /// In the real-time (`fast`) lane, do a full read-modify-write block
    /// verification at least this often (seconds); between verifications
    /// fast writes use the cached block template without a pre-read.
    #[serde(default = "default_fast_verify_secs")]
    pub fast_verify_secs: u64,
    /// If telemetry is stale longer than this while a non-auto policy is
    /// active, revert to safe setpoints (writes enabled) / alarm (dry-run).
    #[serde(default = "default_watchdog")]
    pub watchdog_secs: u64,
    /// Setpoint dead-man: if no policy/API setpoint decision arrives for this
    /// long while a non-zero setpoint is latched, zero `0x0FD8`. Covers a
    /// process that stays up but stops deciding (the telemetry watchdog only
    /// fires on stale *input*; this catches a wedged decision loop). 0 = off.
    #[serde(default = "default_deadman")]
    pub deadman_secs: u64,
    /// Do not send an FC16 when the register already holds the wanted
    /// value (verified by read-back instead). Real inverters may not
    /// acknowledge a no-op write.
    #[serde(default = "default_true")]
    pub skip_noop_writes: bool,
    /// Modbus response budget (ms) for one request on the inverters. The
    /// budget starts after the request has left the UART. Real inverters
    /// are slower than the bench fakes; 1500 ms is generous for 9600 baud.
    #[serde(default = "default_inverter_timeout_ms")]
    pub inverter_timeout_ms: u64,
    /// Re-send the current setpoint this often as a keepalive even when
    /// unchanged (the register latches, but an external writer could
    /// change it). Was a fixed 30 s, which produced ~2900 writes/day and
    /// ~1 MB/day of journal for no benefit.
    #[serde(default = "default_keepalive_secs")]
    pub keepalive_secs: u64,
}

fn default_keepalive_secs() -> u64 {
    300
}

fn default_inverter_timeout_ms() -> u64 {
    1500
}

fn default_mode() -> String {
    "auto".into()
}
fn default_reserve() -> f64 {
    15.0
}
// Below this the battery is defended at +bleed in every mode. 10% leaves the
// packs ~1.5 kWh above the BMS's own 5% cut-out (~4 h of the ~180 W
// housekeeping bleed at this bank's ~15 kWh), so the defence has room to act
// and the reserve above it can still be planned with — the old 20% default
// equalled the reserve, which left the Cost optimizer no room at all.
fn default_emergency_charge_margin() -> f64 {
    1.0
}

fn default_absolute_min() -> f64 {
    10.0
}
fn default_marker_high() -> u8 {
    72
}
fn default_marker_low() -> u8 {
    20
}
fn default_override_default() -> u8 {
    0x80
}
fn default_min_write_ms() -> u64 {
    5000
}
fn default_max_writes() -> u32 {
    12
}
fn default_fast_verify_secs() -> u64 {
    10
}
fn default_watchdog() -> u64 {
    60
}
fn default_deadman() -> u64 {
    120
}

impl Default for PolicyConfig {
    fn default() -> Self {
        PolicyConfig {
            emergency_charge_enabled: false,
            reserve_recharge: ReserveRechargeConfig::default(),
            follow: FollowConfig::default(),
            emergency_charge_margin_percent: 1.0,
            enabled: true,
            mode: default_mode(),
            reserve_percent: default_reserve(),
            absolute_min_percent: default_absolute_min(),
            charge_limit_w: 0,
            discharge_limit_w: 0,
            ev_fuse_assist: false,
            grid_limit_w: 0,
            override_slots: Vec::new(),
            override_repeat: false,
            override_until: 0,
            override_high: default_marker_high(),
            override_low: default_marker_low(),
            override_default: default_override_default(),
            manual_schedule: false,
            override_set_by: String::new(),
            override_set_at: 0,
            optimizer: OptimizerConfig::default(),
            sleep: SleepConfig::default(),
            water: WaterConfig::default(),
            derate: DerateConfig::default(),
            heat_film: HeatFilmConfig::default(),
            fuse_guard: FuseGuardConfig::default(),
            ocpp_charger: OcppChargerConfig::default(),
            phase_balance: PhaseBalanceConfig::default(),
            slot_balance: SlotBalanceConfig::default(),
        }
    }
}

impl Default for ControlConfig {
    fn default() -> Self {
        ControlConfig {
            // The driver's default; the bridge constructor sets `false`.
            writes_enabled: true,
            min_write_interval_ms: default_min_write_ms(),
            max_writes_per_minute: default_max_writes(),
            fast_verify_secs: default_fast_verify_secs(),
            watchdog_secs: default_watchdog(),
            deadman_secs: default_deadman(),
            skip_noop_writes: true,
            inverter_timeout_ms: default_inverter_timeout_ms(),
            keepalive_secs: default_keepalive_secs(),
        }
    }
}

fn effective_power_limit(watts: i32) -> i32 {
    if watts <= 0 {
        MAX_BATTERY_POWER_W
    } else {
        watts.min(MAX_BATTERY_POWER_W)
    }
}

impl PolicyConfig {
    /// Keep both power limits within what the hardware can handle (0 stays
    /// "no limit"). Applied on load and save, so no source can exceed it.
    pub fn clamp_power_limits(&mut self) {
        self.charge_limit_w = self.charge_limit_w.clamp(0, MAX_BATTERY_POWER_W);
        self.discharge_limit_w = self.discharge_limit_w.clamp(0, MAX_BATTERY_POWER_W);
        self.fuse_guard.clamp();
        self.ocpp_charger.clamp();
    }

    /// The charge power limit in force, W. 0 in the settings means "no
    /// limit", which is the most the hardware takes; every reader goes
    /// through here so that 0 means the same to the planners and to the
    /// code that runs a slot.
    pub fn charge_limit(&self) -> i32 {
        effective_power_limit(self.charge_limit_w)
    }

    /// The discharge power limit in force, W (0 = no limit, as for charge).
    pub fn discharge_limit(&self) -> i32 {
        effective_power_limit(self.discharge_limit_w)
    }

    pub fn power_limits_valid(&self) -> bool {
        let range = 0..=MAX_BATTERY_POWER_W;
        range.contains(&self.charge_limit_w) && range.contains(&self.discharge_limit_w)
    }
}

/// Day-ahead price feed (Nordpool, keyless).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PricesConfig {
    pub enabled: bool,
    /// Nordpool delivery area, e.g. "SE4".
    pub area: String,
    pub currency: String,
    /// Currency the web UI shows prices in: "EUR", "SEK", or empty to choose by
    /// area. Display only; `currency` above is what the planner calculates in.
    #[serde(default)]
    pub display_currency: String,
    /// Background refresh interval (seconds); day-ahead changes once a day.
    pub refresh_secs: u64,
    /// Price forecast for the quarters the day-ahead auction has not
    /// published yet. Empty = none: the planner uses the median of the last
    /// days. "nordpool-predict-fi" = the open Finnish forecast (area FI
    /// only; fetched from GitHub every few hours). See `price_forecast`.
    #[serde(default)]
    pub forecast: String,
}

impl PricesConfig {
    /// The currency to show. Conversion is only offered from a EUR market.
    pub fn shown_currency(&self) -> &str {
        if self.currency != "EUR" {
            return &self.currency;
        }
        match self.display_currency.as_str() {
            "SEK" => "SEK",
            "DKK" => "DKK",
            "" if self.area.starts_with("SE") => "SEK",
            "" if self.area.starts_with("DK") => "DKK",
            _ => "EUR",
        }
    }

    /// The local UTC offset now (summer time included), from the process time
    /// zone set to `hardware.display_timezone` — the single timezone setting.
    pub fn tz_offset_now(&self) -> i64 {
        crate::timectl::local_offset_secs(crate::timectl::now_unix())
    }
}

impl Default for PricesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            area: "SE4".into(),
            currency: "EUR".into(),
            display_currency: String::new(),
            refresh_secs: 6 * 3600,
            forecast: String::new(),
        }
    }
}

/// PV array description for the own-model forecast (Open-Meteo driven).
/// Multiple strings, each with its own orientation; total kWp is the sum.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SolarConfig {
    pub enabled: bool,
    /// The street address the setup guide geocoded — kept so the guide and
    /// the location fields pre-fill themselves on later visits.
    pub address: String,
    pub latitude: f64,
    pub longitude: f64,
    /// System performance ratio (0..1). 0.8 is a safe default before tuning.
    pub performance_ratio: f64,
    /// Which inverter MPPT inputs are wired (informational, 1-based).
    pub connected_mppts: Vec<u8>,
    pub strings: Vec<SolarString>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SolarString {
    pub name: String,
    pub panels: u32,
    /// STC watt-peak per panel.
    pub panel_wp: u32,
    /// Tilt from horizontal, degrees (0 = flat, 90 = vertical).
    pub tilt_deg: f64,
    /// Azimuth degrees clockwise from North (90 = east, 180 = south, 270 = west).
    pub azimuth_deg: f64,
    /// Bifacial panels collect rear-side gain; the model applies a modest bonus.
    pub bifacial: bool,
}

impl Default for SolarString {
    fn default() -> Self {
        Self {
            name: String::new(),
            panels: 0,
            panel_wp: 0,
            tilt_deg: 30.0,
            azimuth_deg: 180.0,
            bifacial: false,
        }
    }
}

impl SolarString {
    pub fn kwp(&self) -> f64 {
        self.panels as f64 * self.panel_wp as f64 / 1000.0
    }
}

impl Default for SolarConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            address: String::new(),
            latitude: 55.72486,
            longitude: 13.17030,
            performance_ratio: 0.8,
            connected_mppts: vec![1, 2],
            strings: vec![
                SolarString {
                    name: "East".into(),
                    panels: 5,
                    panel_wp: 435,
                    tilt_deg: 16.0,
                    azimuth_deg: 90.0,
                    bifacial: true,
                },
                SolarString {
                    name: "West".into(),
                    panels: 5,
                    panel_wp: 435,
                    tilt_deg: 16.0,
                    azimuth_deg: 270.0,
                    bifacial: true,
                },
            ],
        }
    }
}

/// Where the driver keeps its mutable state (logs, journal, caches, TLS, id).
/// Default: next to the config file. Set this to a dedicated folder to keep
/// the config directory tidy.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    /// Override for all state files. Empty = the directory both roles share,
    /// `/root/emaldo-local`, so the 48-hour chart survives a role switch
    /// (the bridge role already writes its state there).
    pub state_dir: String,
    /// Delete per-day price cache files older than this many days.
    pub price_cache_days: u64,
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            state_dir: String::new(),
            price_cache_days: 3,
        }
    }
}

/// Local history retention. Raw samples are 5-minute JSON lines in one file
/// per day; when a day leaves the raw window it is folded into one roll-up
/// line (means over the day, kWh in/out) in `history-daily.jsonl`. The cost of
/// a write never grows with the retained history (only today's file is
/// touched), and a year of roll-ups is a few hundred KiB.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// Days of raw 5-minute samples to keep (the window the learned load/PV
    /// models and the backtest read). ~40 KiB/day.
    pub raw_days: u64,
    /// Days of daily roll-up lines to keep after that; 0 = forever.
    pub rollup_days: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            raw_days: 30,
            rollup_days: 0,
        }
    }
}

/// Which external inverter the poller speaks to (see extpv.rs). Modbus has no
/// login: the address, port and unit id are all it takes. New brands decode
/// their own register map behind this enum, chosen in the settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalPvKind {
    /// Growatt input registers (FC04); the poller finds the map that answers.
    #[default]
    Growatt,
    /// SunSpec over Modbus TCP (SolarEdge and most others).
    Sunspec,
    /// Huawei SUN2000 holding registers.
    Huawei,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcPlanning {
    #[default]
    Off,
    Net,
    Gross,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalPvSource {
    pub kind: ExternalPvKind,
    pub host: String,
    pub port: u16,
    pub unit_id: u8,
}

impl ExternalPvSource {
    pub fn as_config(&self) -> ExternalPvConfig {
        ExternalPvConfig {
            enabled: true,
            kind: self.kind,
            host: self.host.clone(),
            port: self.port,
            unit_id: self.unit_id,
            ..Default::default()
        }
    }
}

/// External solar inverter read over Modbus TCP (see extpv.rs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalPvConfig {
    /// Maintained by Rust saves; prevents reviving profiles after A -> B -> A.
    #[serde(rename = "_learning_epoch")]
    pub(crate) learning_epoch: String,
    pub topology_confirmed: bool,
    pub external_limit_w: u32,
    pub planning: AcPlanning,
    pub additional: Vec<ExternalPvSource>,
    pub enabled: bool,
    pub kind: ExternalPvKind,
    /// IP address or host name of the inverter (or of the Modbus TCP gateway).
    pub host: String,
    pub port: u16,
    pub unit_id: u8,
}

impl Default for ExternalPvConfig {
    fn default() -> Self {
        ExternalPvConfig {
            learning_epoch: String::new(),
            topology_confirmed: false,
            external_limit_w: 0,
            planning: AcPlanning::Off,
            additional: Vec::new(),
            enabled: false,
            kind: ExternalPvKind::default(),
            host: String::new(),
            // Modbus TCP's standard port; Growatt RS-485 gateways forward it.
            port: 502,
            unit_id: 1,
        }
    }
}

impl ExternalPvConfig {
    pub fn planning_mode(&self) -> AcPlanning {
        if self.enabled {
            self.planning
        } else {
            AcPlanning::Off
        }
    }

    pub fn active(&self) -> bool {
        self.enabled && !self.host.trim().is_empty()
    }

    pub fn valid(&self) -> bool {
        if self.additional.len() > 7
            || !self.valid_endpoint()
            || (self.enabled
                && (self.planning != AcPlanning::Off || !self.additional.is_empty())
                && !self.active())
        {
            return false;
        }
        let key = |host: &str, port, unit| {
            (
                host.trim().trim_end_matches('.').to_ascii_lowercase(),
                port,
                unit,
            )
        };
        let mut seen = std::collections::HashSet::new();
        seen.insert(key(&self.host, self.port, self.unit_id));
        self.additional.iter().all(|s| {
            !s.host.trim().is_empty()
                && s.as_config().valid_endpoint()
                && seen.insert(key(&s.host, s.port, s.unit_id))
        })
    }

    fn valid_endpoint(&self) -> bool {
        let host = self.host.trim();
        let host_ok = host.len() <= 253
            && (host.is_empty() || host.chars().any(|c| c.is_ascii_alphanumeric()))
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
        host_ok && self.port > 0 && (1..=247).contains(&self.unit_id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub mqtt: MqttConfig,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub hardware: HardwareConfig,
    #[serde(default)]
    pub device: DeviceConfig,
    #[serde(default)]
    pub admin: AdminConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub control: ControlConfig,
    #[serde(default)]
    pub prices: PricesConfig,
    #[serde(default)]
    pub solar: SolarConfig,
    #[serde(default)]
    pub paths: PathsConfig,
    #[serde(default)]
    pub history: HistoryConfig,
    #[serde(default)]
    pub external_pv: ExternalPvConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    // [vendor_cloud] seam: opt-in leg to the official Emaldo servers
    // (vendor_cloud.rs): presence, diagnostics reads from our own state,
    // control writes behind `commands.control` (default off). Remove this
    // field with the app/src/vendor_cloud/ directory.
    #[serde(default)]
    pub vendor_cloud: crate::vendor_cloud::VendorCloudConfig,
    // [gridrewards] seam: self-contained grid-rewards settings.
    #[serde(default)]
    pub gridrewards: crate::gridrewards::Config,
}

/// Remote log shipping over OTLP (logship.rs).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// OpenTelemetry collector base URL (OTLP/HTTP, JSON), e.g.
    /// `http://collector:4318`; logs go to `<url>/v1/logs`. Empty = off.
    pub otlp_url: String,
    /// Extra request headers as `k=v,k2=v2` (the OTEL_EXPORTER_OTLP_HEADERS
    /// form), e.g. `Authorization=Basic <base64>` or an ingestion key.
    pub otlp_headers: String,
    /// Resource attributes added to (or replacing) the built-in
    /// service.name/service.version/host.name, as `k=v,k2=v2`, e.g.
    /// `deployment.environment=home`.
    pub otlp_resource_attributes: String,
    /// Lowest level shipped over OTLP: debug, info, warn or error.
    pub otlp_min_level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            otlp_url: String::new(),
            otlp_headers: String::new(),
            otlp_resource_attributes: String::new(),
            otlp_min_level: "info".into(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_ev_iot_button() -> String {
    "off".into()
}
fn default_ev_iot_hold() -> f64 {
    1.0
}
fn default_topic_prefix() -> String {
    "emaldo/powercore".into()
}
fn default_discovery_prefix() -> String {
    "homeassistant".into()
}

fn default_unique_prefix() -> String {
    "emaldo-local".into()
}
/// Present `/dev/ttyCH9344USB*` nodes, numerically ordered.
pub fn ch9344_ports() -> Vec<String> {
    let mut out: Vec<(u32, String)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/dev") {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(n) = name
                .strip_prefix("ttyCH9344USB")
                .and_then(|n| n.parse::<u32>().ok())
            {
                out.push((n, format!("/dev/{name}")));
            }
        }
    }
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

fn default_listen() -> String {
    // The same address the bridge role serves its page on: one page, one URL,
    // whichever role is running.
    "0.0.0.0:4443".into()
}
fn default_serial_port() -> String {
    "/dev/ttymxc2".into()
}
fn default_baud() -> u32 {
    9600
}
fn default_inv_slave() -> u8 {
    1
}
fn default_bms_slave() -> u8 {
    247
}
fn default_poll() -> u64 {
    5
}
fn default_mcu_sysfs() -> String {
    "/sys/class/mcu/mcu1".into()
}
fn default_mcu_port() -> String {
    "/dev/mcu1".into()
}
fn default_mcu_baud() -> u32 {
    115200
}
fn default_mcu_timeout_ms() -> u64 {
    crate::mcu_proto::DEFAULT_TIMEOUT_MS
}
fn default_can_iface() -> String {
    "can0".into()
}
fn default_meter_port() -> String {
    "/dev/ttyCH9344USB1".into()
}
fn default_meter_baud() -> u32 {
    9600
}
fn default_meter_slave() -> u8 {
    1
}
fn default_meter_interval() -> u64 {
    2
}
fn default_ev_port() -> String {
    "/dev/ttyCH9344USB4".into()
}
fn default_ev_baud() -> u32 {
    9600
}
fn default_ev_timeout_ms() -> u64 {
    400
}
fn default_ev_interval() -> u64 {
    6
}
fn default_ev_voltage() -> u32 {
    230
}
fn default_ev_phases() -> u32 {
    1
}
fn default_ev_ramp_reserve_secs() -> u32 {
    45
}
fn default_ev_charge_mode() -> String {
    "manual".to_string()
}
fn default_ev_sched_mode() -> String {
    "follow_schedule".to_string()
}
fn default_ev_outside_mode() -> String {
    "not_high".to_string()
}
fn default_ev_min_current() -> u32 {
    6
}
fn default_ev_charge_now_hours() -> u32 {
    crate::ev_charge_now::DEFAULT_CHARGE_NOW_HOURS
}
fn default_ev_require_inverters() -> bool {
    true
}
fn default_fb() -> String {
    "/dev/fb0".into()
}

impl Default for MqttConfig {
    fn default() -> Self {
        MqttConfig {
            broker_url: String::new(),
            username: String::new(),
            password: String::new(),
            overrides: Vec::new(),
            topic_prefix: default_topic_prefix(),
            ha_discovery: true,
            discovery_prefix: default_discovery_prefix(),
            unique_prefix: default_unique_prefix(),
            tls_insecure: false,
            command_token: String::new(),
        }
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            listen_addr: default_listen(),
            http_listen_addr: String::new(),
            lan_only: true,
            standard_ports: true,
            lan_cidrs: default_lan_cidrs(),
            live_without_login: true,
            brand_name: default_brand_name(),
            flow_style: default_flow_style(),
            flow_unit: default_flow_unit(),
            theme: default_theme(),
            show_savings: false,
            update_check_at_login: false,
            recommended_planner: default_recommended_planner(),
            tls_cert: String::new(),
            tls_key: String::new(),
        }
    }
}

/// Fixed values for a known model. Returns None for unknown profiles.
fn profile_fixed(profile: &str) -> Option<ProfileFixed> {
    match profile {
        "powercore2" | "" => Some(ProfileFixed {
            inverter_ports: vec![
                "/dev/ttyCH9344USB3".into(), // A
                "/dev/ttyCH9344USB0".into(), // B
                "/dev/ttyCH9344USB2".into(), // C
            ],
            baud: 9600,
            inv_slave: 1,
            mcu_sysfs: "/sys/class/mcu/mcu1".into(),
            meter_port: "/dev/ttyCH9344USB1".into(),
            meter_baud: 9600,
            meter_slave: 1,
            can_iface: "can0".into(),
            family: "auto",
            can_poll: false,
            meter_enabled: false,
        }),
        // Power Store (BST family): inverters on USB0/USB2/USB3 at slave 0xFF,
        // b-sensor grid meter on USB1 slave 1, battery truth over the CAN BMS
        // (no MCU sysfs on this unit). Pin the family to `bst` so a Store needs
        // no expert config to "just work"; explicit fields still win. The three
        // ports are listed positionally (port i -> phase i via the default
        // inverter_phases [0,1,2]); the Store's physical phase wiring is not
        // yet confirmed on a live unit, so a mismatch is corrected with
        // policy.phase_balance.inverter_phases, not by editing this list.
        "powerstore" => Some(ProfileFixed {
            inverter_ports: vec![
                "/dev/ttyCH9344USB0".into(), // L1 (phase 0)
                "/dev/ttyCH9344USB2".into(), // L2 (phase 1)
                "/dev/ttyCH9344USB3".into(), // L3 (phase 2)
            ],
            baud: 9600,
            inv_slave: 0xFF,
            mcu_sysfs: "/sys/class/mcu/mcu1".into(),
            meter_port: "/dev/ttyCH9344USB1".into(),
            meter_baud: 9600,
            meter_slave: 1,
            can_iface: "can0".into(),
            family: "bst",
            can_poll: true,
            meter_enabled: true,
        }),
        _ => None,
    }
}

pub struct ProfileFixed {
    pub inverter_ports: Vec<String>,
    pub baud: u32,
    pub inv_slave: u8,
    pub mcu_sysfs: String,
    pub meter_port: String,
    pub meter_baud: u32,
    pub meter_slave: u8,
    pub can_iface: String,
    /// Register family to pin when the user left `inverter_family` at the
    /// "auto" default ("" / "auto" = leave auto-detect on).
    pub family: &'static str,
    /// Turn CAN_BMS polling on for models whose battery truth is the CAN bus.
    pub can_poll: bool,
    /// Turn b-sensor grid-meter sampling on for models that ship one wired.
    pub meter_enabled: bool,
}

impl HardwareConfig {
    /// Apply the profile's fixed values where the user left the defaults.
    /// Explicit non-default values always win. Idempotent.
    pub fn resolve(&mut self) {
        self.ev_min_current_a = self.ev_min_current_a.clamp(6, 16);
        self.ev_max_current_a = self.ev_max_current_a.min(16);
        self.ev_ramp_reserve_secs = self.ev_ramp_reserve_secs.min(600);
        self.ev_charge_now_hours = self
            .ev_charge_now_hours
            .clamp(1, crate::ev_charge_now::MAX_CHARGE_NOW_HOURS);
        self.ev_poll_interval_secs = self.ev_poll_interval_secs.clamp(1, 30);
        let Some(fx) = profile_fixed(&self.profile) else {
            return;
        };
        // The CH9344 renumbers its ttys across replugs (seen live 2026-11-27:
        // USB0-3 became USB4-7) and the fixed profile paths then point at
        // nodes that no longer exist - every read times out. When the
        // configured ports are absent, use the nodes that are present, in
        // numeric order, so the mapping stays the same relative layout.
        // The binding varies with the OS: 0-3 on this kernel, 4-7 after the
        // CH9344 re-plugged, and it will move back after a battery reboot. So
        // nothing here counts on a number: the configured layout is re-mapped
        // onto however many nodes exist, keeping the same *relative* order
        // (the last three are the inverters, the one before them the meter in
        // the profile's own layout).
        let present = ch9344_ports();
        if !present.is_empty() {
            let missing = |ps: &Vec<String>| ps.iter().any(|p| !std::path::Path::new(p).exists());
            let remap =
                missing(&self.inverter_ports) || !std::path::Path::new(&self.meter_port).exists();
            if remap {
                let n_inv = self.inverter_ports.len().max(1).min(present.len());
                let split = present.len().saturating_sub(n_inv);
                let (head, tail) = present.split_at(split);
                if missing(&self.inverter_ports) {
                    self.inverter_ports = tail.to_vec();
                }
                if !std::path::Path::new(&self.meter_port).exists() {
                    if let Some(m) = head.last() {
                        self.meter_port = m.clone();
                    }
                }
                if !std::path::Path::new(&self.serial_port).exists() {
                    self.serial_port = self
                        .inverter_ports
                        .first()
                        .cloned()
                        .unwrap_or_else(|| tail.first().cloned().unwrap_or_default());
                }
            }
        }
        if self.inverter_ports.is_empty() {
            self.inverter_ports = fx.inverter_ports.clone();
            if self.serial_port == default_serial_port() {
                self.serial_port = fx.inverter_ports[0].clone();
            }
        }
        if self.serial_baud == default_baud() {
            self.serial_baud = fx.baud;
        }
        if self.inverter_slave_id == default_inv_slave() {
            self.inverter_slave_id = fx.inv_slave;
        }
        // Unknown family strings fall back to auto-detect (the probe then
        // picks hisolar on a Core, bst on a Store). A profile may pin the
        // family for its model, but only when the user left it at the "auto"
        // default — an explicit family always wins.
        if self.inverter_family == default_inv_family() && fx.family != "auto" {
            self.inverter_family = fx.family.to_string();
        }
        if !matches!(self.inverter_family.as_str(), "bst" | "hisolar" | "auto") {
            self.inverter_family = "auto".into();
        }
        if self.mcu_sysfs == default_mcu_sysfs() {
            self.mcu_sysfs = fx.mcu_sysfs;
        }
        if self.meter_port == default_meter_port() {
            self.meter_port = fx.meter_port;
        }
        if self.meter_baud == default_meter_baud() {
            self.meter_baud = fx.meter_baud;
        }
        if self.meter_slave == default_meter_slave() {
            self.meter_slave = fx.meter_slave;
        }
        if self.can_iface == default_can_iface() {
            self.can_iface = fx.can_iface;
        }
        // Turn on the features a model needs by default; an explicit false is
        // never seen (serde default is false, indistinguishable from unset), so
        // this only flips a field up, never down.
        if fx.can_poll {
            self.can_poll = true;
        }
        if fx.meter_enabled {
            self.meter_enabled = true;
        }
    }
}

fn default_profile() -> String {
    "powercore2".into()
}

fn default_inv_family() -> String {
    "auto".into()
}

impl Default for HardwareConfig {
    fn default() -> Self {
        let mut hw = HardwareConfig {
            profile: default_profile(),
            inverter_family: default_inv_family(),
            serial_port: default_serial_port(),
            serial_baud: default_baud(),
            inverter_slave_id: default_inv_slave(),
            battery_slave_id: default_bms_slave(),
            poll_interval_secs: default_poll(),
            simulate: false,
            map_unvalidated: false,
            bus_enabled: true,
            mcu_sysfs: default_mcu_sysfs(),
            inverter_switches: false,
            inverter_ports: Vec::new(),
            mcu_protocol: false,
            mcu_port: default_mcu_port(),
            mcu_baud: default_mcu_baud(),
            mcu_timeout_ms: default_mcu_timeout_ms(),
            mcu_control: false,
            can_listen: false,
            can_poll: false,
            expected_bak_seats: Vec::new(),
            can_iface: default_can_iface(),
            meter_enabled: false,
            meter_port: default_meter_port(),
            meter_baud: default_meter_baud(),
            meter_slave: default_meter_slave(),
            meter_interval_secs: default_meter_interval(),
            ev_enabled: true,
            ev_port: default_ev_port(),
            ev_baud: default_ev_baud(),
            ev_timeout_ms: default_ev_timeout_ms(),
            ev_poll_interval_secs: default_ev_interval(),
            ev_voltage_v: default_ev_voltage(),
            ev_phases: default_ev_phases(),
            ev_max_grid_import_w: 0,
            ev_ramp_reserve_secs: default_ev_ramp_reserve_secs(),
            ev_window: String::new(),
            ev_require_inverters: default_ev_require_inverters(),
            ev_charge_mode: default_ev_charge_mode(),
            ev_sched_mode: default_ev_sched_mode(),
            ev_outside_mode: default_ev_outside_mode(),
            ev_auto_start: true,
            ev_iot_button: default_ev_iot_button(),
            ev_iot_hold_s: default_ev_iot_hold(),
            ev_ready_by: String::new(),
            ev_target_kwh: 0.0,
            ev_max_current_a: 0,
            ev_min_current_a: default_ev_min_current(),
            ev_charge_now_hours: default_ev_charge_now_hours(),
            ev_allow_both: false,
            framebuffer: default_fb(),
            display_enabled: true,
            // The driver owns the panel; the bridge sets this false.
            display_clear_on_start: true,
            display_backend: default_display_backend(),
            display_full_every: default_display_full_every(),
            display_deep_sleep: false,
            display_old_plane_init: false,
            display_ups_installed: false,
            display_timezone: default_display_timezone(),
            display_brightness: default_display_brightness(),
            display_backlight_timeout_secs: default_display_backlight_timeout(),
        };
        hw.resolve();
        hw
    }
}

pub struct Store {
    inner: RwLock<Config>,
    path: PathBuf,
    boost: crate::boost::BoostStore,
    limits: crate::hardlimits::LimitStore,
    /// The car's "Charge now" override, also in its own file.
    charge_now: crate::ev_charge_now::ChargeNow,
    // [gridrewards] seam: balancing task list in its own file.
    gridrewards: crate::gridrewards::TaskStore,
    /// Latest payloads of the `mqtt.overrides` topics, applied by the policy
    /// tick through `PolicySource::sync_external`.
    external: crate::mqtt_override::Overrides,
    /// Serializes save() end to end (read-modify-write). Web handlers,
    /// MQTT/HA commands and the policy engine all save; without this lock two
    /// concurrent "read current, change one field, write" sequences can
    /// interleave and the later write silently undoes the earlier change
    /// (e.g. Apply policy sets dp, then an earlier in-flight charge-limit save
    /// lands with the old "greedy").
    save_lock: std::sync::Mutex<()>,
}

/// The shared document: one JSON object, `driver` holding this struct. The
/// bridge's own fields are the other keys; neither side rewrites the other.
pub mod shared {
    use super::Config;
    use serde_json::Value;

    /// The `driver` table of a shared document. `None` only when the text is
    /// not a JSON object at all (an empty file is an empty document).
    pub fn driver_table(text: &str) -> Option<Value> {
        match parse(text) {
            // A `"driver"` object overrides; without one the whole document
            // is the driver's config. Returning empty defaults here used to
            // discard every hardware setting in a file that carried them at
            // the top level (the shape the bridge reads), so the driver role
            // silently ran with `mcu_port`/`mcu_protocol` unset and never
            // opened the MCU.
            Ok(Value::Object(doc)) => Some(match doc.get("driver") {
                None | Some(Value::Null) => Value::Object(doc),
                Some(v) => v.clone(),
            }),
            _ => None,
        }
    }

    /// Parse the config as JSON with `//` line comments, so the file can carry
    /// notes like `"max_soc_percent": 100  // leave headroom in summer`.
    /// Comments are stripped on read and not written back: a save keeps the
    /// operator's text out of the way of the values it rewrites, and the old
    /// file survives as `.bak`. `//` inside a string is untouched.
    pub fn parse(text: &str) -> Result<Value, serde_json::Error> {
        serde_json::from_str(&strip_comments(text))
    }

    /// Drop `//` comments while respecting string literals and escapes.
    pub fn strip_comments(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        let mut in_string = false;
        let mut escaped = false;
        while let Some(c) = chars.next() {
            if in_string {
                out.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
                continue;
            }
            if c == '"' {
                in_string = true;
                out.push(c);
            } else if c == '/' && chars.peek() == Some(&'/') {
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    chars.next();
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Rewrite the *text* of a document: `base` (as read from disk) with
    /// `new` merged in, touching only the owned top-level keys.
    ///
    /// Whole-document serialisation erases the operator's `//` notes on every
    /// save. Here the original text is kept byte for byte except the values of
    /// keys in `new`: each such value is replaced in place, an owned key that
    /// disappeared loses its value but keeps its own line's comment prefix,
    /// and a new key is inserted before the closing brace with the indentation
    /// of its neighbours. The result is re-parsed and compared with `new`; on
    /// any disagreement the caller's value is serialised instead, so a corrupt
    /// file can never reach disk.
    pub fn rewrite_owned(base: &str, new: &Value) -> String {
        let fallback = || serde_json::to_string_pretty(new).unwrap_or_else(|_| "{}".into());
        let Some(new_obj) = new.as_object() else {
            return fallback();
        };
        // The root object starts at the first `{` that is outside comments and
        // strings: scanning the raw text would anchor on `{` inside a comment.
        let chars: Vec<char> = strip_comments(base).chars().collect();
        let Some(spans) = top_level_spans(&chars) else {
            return fallback();
        };
        // (start of value, end of value) in byte offsets, from char offsets.
        let byte_at = |i: usize| {
            chars[..i.min(chars.len())]
                .iter()
                .map(|c| c.len_utf8())
                .sum::<usize>()
        };
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut seen: Vec<&String> = Vec::new();
        for sp in &spans {
            let Some(v) = new_obj.get(&sp.key) else {
                continue;
            };
            seen.push(&sp.key);
            if sp.start == sp.end {
                // A key whose value is absent cannot occur in valid JSON.
                return fallback();
            }
            edits.push((
                byte_at(sp.start),
                byte_at(sp.end),
                render_value(v, sp.indent),
            ));
        }
        // Any key of `new` that the file does not have yet is appended.
        let missing: Vec<&String> = new_obj.keys().filter(|k| !seen.contains(k)).collect();
        if !missing.is_empty() {
            // New keys: insert before the closing brace, one per line.
            let insert_at = byte_at(root_close(&chars));
            let mut tail = String::new();
            for (k, v) in new_obj {
                if seen.contains(&k) {
                    continue;
                }
                let comma = if spans.is_empty() && tail.is_empty() {
                    ""
                } else {
                    ","
                };
                tail.push_str(&format!(
                    "{comma}\n  \"{}\": {}",
                    escape_key(k),
                    render_value(v, 2)
                ));
            }
            if !tail.is_empty() {
                edits.push((insert_at, insert_at, tail));
            }
        }
        edits.sort_by_key(|(a, b, _)| (*a, *b));
        // Offsets were measured on the comment-stripped text; map each one
        // back to its place in the original so the comments around it stay.
        let plain: String = base.chars().collect();
        let mut out = String::with_capacity(plain.len() + 256);
        let mut at = 0;
        for (a, b, text) in edits {
            let (Some(oa), Some(ob)) = (strip_offset(base, a), strip_offset(base, b)) else {
                return fallback();
            };
            if oa < at || ob < oa || ob > plain.len() {
                return fallback();
            }
            out.push_str(&plain[at..oa]);
            out.push_str(&text);
            at = ob;
        }
        out.push_str(&plain[at..]);
        // Re-parsed and compared: a patcher bug can never write a config the
        // next start would not read back as the same values.
        match parse(&out) {
            Ok(v) if &v == new => out,
            _ => fallback(),
        }
    }

    /// Byte offset in `original` of the character at byte offset `stripped_at`
    /// in `strip_comments(original)`.
    fn strip_offset(original: &str, stripped_at: usize) -> Option<usize> {
        let target = stripped_at;
        let mut produced = 0usize;
        let mut i = 0usize;
        let bytes = original.as_bytes();
        let mut in_string = false;
        let mut escaped = false;
        while i < bytes.len() {
            if produced == target {
                return Some(i);
            }
            let rest = &original[i..];
            let c = rest.chars().next()?;
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
                produced += c.len_utf8();
                i += c.len_utf8();
            } else if c == '"' {
                in_string = true;
                produced += 1;
                i += 1;
            } else if rest.starts_with("//") {
                // Skip the comment and its line break: neither is produced.
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else {
                produced += c.len_utf8();
                i += c.len_utf8();
            }
        }
        if produced == target {
            Some(bytes.len())
        } else {
            None
        }
    }

    struct Span {
        key: String,
        /// Char offsets of the value, exclusive end.
        start: usize,
        end: usize,
        indent: usize,
    }

    fn escape_key(k: &str) -> String {
        k.chars()
            .map(|c| match c {
                '"' => "\\\"".to_string(),
                '\\' => "\\\\".to_string(),
                c => c.to_string(),
            })
            .collect()
    }

    fn render_value(v: &Value, indent: usize) -> String {
        let pad = " ".repeat(indent);
        serde_json::to_string_pretty(v)
            .unwrap_or_default()
            .replace('\n', &format!("\n{pad}"))
    }

    /// Index of the root object's closing brace.
    fn root_close(chars: &[char]) -> usize {
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        for (i, &c) in chars.iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false
                } else if c == '\\' {
                    escaped = true
                } else if c == '"' {
                    in_string = false
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        0
    }

    /// End char offset (exclusive) of the JSON value starting at `i`.
    fn skip_value(chars: &[char], mut i: usize, close: usize) -> usize {
        while i < close && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= close {
            return i;
        }
        match chars[i] {
            '"' => {
                i += 1;
                while i < close {
                    if chars[i] == '\\' {
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' {
                        return i + 1;
                    }
                    i += 1;
                }
                i
            }
            '{' | '[' => {
                let mut depth = 0i32;
                while i < close {
                    match chars[i] {
                        '"' => {
                            i += 1;
                            while i < close {
                                if chars[i] == '\\' {
                                    i += 1;
                                    continue;
                                }
                                if chars[i] == '"' {
                                    break;
                                }
                                i += 1;
                            }
                        }
                        '{' | '[' => depth += 1,
                        '}' | ']' => {
                            depth -= 1;
                            if depth == 0 {
                                return i + 1;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                i
            }
            _ => {
                while i < close && chars[i] != ',' {
                    i += 1;
                }
                i
            }
        }
    }

    /// Key -> value spans of the root object, with each value's indent depth.
    fn top_level_spans(chars: &[char]) -> Option<Vec<Span>> {
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut start_root = None;
        let mut end_root = None;
        for (i, &c) in chars.iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false
                } else if c == '\\' {
                    escaped = true
                } else if c == '"' {
                    in_string = false
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                '{' => {
                    depth += 1;
                    if depth == 1 {
                        start_root = Some(i);
                    }
                }
                '}' => {
                    if depth == 1 {
                        end_root = Some(i);
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        let (open, close) = (start_root?, end_root?);
        let mut out = Vec::new();
        let mut i = open + 1;
        while i < close {
            // A top-level key starts at depth 1.
            while i < close && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= close || chars[i] != '"' {
                break;
            }
            let key_start = i + 1;
            let mut j = key_start;
            while j < close {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j] == '"' {
                    break;
                }
                j += 1;
            }
            let key: String = chars[key_start..j].iter().collect();
            let mut k = j + 1;
            while k < close && chars[k].is_whitespace() {
                k += 1;
            }
            if k >= close || chars[k] != ':' {
                return None;
            }
            let mut v = k + 1;
            while v < close && chars[v].is_whitespace() {
                v += 1;
            }
            let vend = skip_value(chars, v, close);
            // Indentation of the value's own line (its column).
            let line_start = chars[..v]
                .iter()
                .rposition(|c| *c == '\n')
                .map(|p| p + 1)
                .unwrap_or(0);
            let indent = v.saturating_sub(line_start);
            out.push(Span {
                key,
                start: v,
                end: vend,
                indent,
            });
            i = vend;
            while i < close && chars[i].is_whitespace() {
                i += 1;
            }
            if i < close && chars[i] == ',' {
                i += 1;
            }
        }
        Some(out)
    }

    /// Rewrite `old` with `driver` replaced by `cfg`, keeping every other key
    /// (the bridge's mode, ports, users, ...) as it stands.
    pub fn merge_driver_doc(old: &str, cfg: &Config) -> Result<String, String> {
        let mut doc: Value = if old.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            match parse(old) {
                Ok(v) => v,
                // Unreadable: it stays on disk as the .bak and the document
                // starts from what this role knows.
                Err(_) => Value::Object(Default::default()),
            }
        };
        let obj = doc
            .as_object_mut()
            .ok_or("config document is not an object")?;
        obj.insert(
            "driver".into(),
            serde_json::to_value(cfg).map_err(|e| e.to_string())?,
        );
        Ok(rewrite_owned(old, &doc))
    }
}

/// The driver's config store answers the policy loop's two sections.
impl crate::policy::PolicySource for Store {
    fn sync_external(&self, telem: &crate::telemetry::Store) {
        Store::sync_external(self, telem);
    }
    fn ev_uses_surplus(&self) -> bool {
        let cfg = self.inner.read().unwrap();
        cfg.hardware.ev_enabled && cfg.hardware.ev_charge_mode == "pv_excess"
    }
    fn boost(&self) -> Option<&crate::boost::BoostStore> {
        Some(Store::boost(self))
    }
    // [gridrewards] seam
    fn external_directive(&self, now: u64) -> Option<crate::policy::ExternalDirective> {
        self.gridrewards
            .directive(now, crate::gridrewards::engine::DIRECTIVE_TTL_SECS)
            .map(Into::into)
    }
    // [gridrewards] seam
    fn fast_tick_ms(&self) -> Option<u64> {
        self.gridrewards.fast_tick_ms()
    }
    // [gridrewards] seam
    fn balancing_windows(&self, now: i64) -> Vec<lce_planner_api::BalancingWindow> {
        let cfg = self.get();
        let mut gr = cfg.gridrewards;
        gr.enabled = cfg.vendor_cloud.enabled;
        crate::gridrewards::optimize::windows_for_planner(
            &self.gridrewards.list(),
            &gr,
            &self.policy(),
            now,
        )
    }
    fn hard_limits(&self) -> Option<&crate::hardlimits::LimitStore> {
        Some(Store::limits(self))
    }
    fn policy(&self) -> PolicyConfig {
        self.inner.read().unwrap().policy.clone()
    }
    fn control(&self) -> ControlConfig {
        self.inner.read().unwrap().control.clone()
    }
    fn history_dir(&self) -> Option<std::path::PathBuf> {
        Some(self.dir())
    }
    fn site(&self) -> Option<lce_planner_api::Site> {
        crate::policy::site_of(&self.get().solar)
    }
    fn expire_override(&self, now: u64) -> bool {
        let mut cfg = self.get();
        if cfg.policy.override_slots.is_empty()
            || cfg.policy.override_repeat
            || cfg.policy.override_until == 0
            || now < cfg.policy.override_until
        {
            return false;
        }
        cfg.policy.override_slots.clear();
        cfg.policy.override_until = 0;
        self.save(&cfg).is_ok()
    }
    fn mark_full_charge(&self, now: u64) -> bool {
        let mut cfg = self.get();
        cfg.policy.optimizer.full_charge_last = now as i64;
        self.save(&cfg).is_ok()
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn a_config_saved_before_flow_style_gets_the_illustrated_diagram() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("flow_style");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert_eq!(web.flow_style, "illustrated");
    }

    #[test]
    fn a_config_saved_before_flow_unit_keeps_watts() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("flow_unit");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert_eq!(web.flow_unit, "watt");
    }

    #[test]
    fn a_config_saved_before_theme_follows_the_system() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("theme");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert_eq!(web.theme, "system");
    }

    #[test]
    fn a_forced_theme_round_trips() {
        let web = WebConfig {
            theme: "light".into(),
            ..WebConfig::default()
        };
        let back: WebConfig = serde_json::from_value(serde_json::to_value(&web).unwrap()).unwrap();
        assert_eq!(back.theme, "light");
    }

    #[test]
    fn a_config_saved_before_show_savings_does_not_load_the_savings_card() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("show_savings");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert!(!web.show_savings);
    }

    #[test]
    fn a_config_saved_before_live_without_login_still_shows_the_signin_figures() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("live_without_login");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert!(web.live_without_login);
    }

    #[test]
    fn a_config_saved_before_update_check_at_login_does_not_auto_check() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("update_check_at_login");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert!(!web.update_check_at_login);
    }

    #[test]
    fn a_config_saved_before_recommended_planner_recommends_optimal() {
        let mut old = serde_json::to_value(WebConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("recommended_planner");
        let web: WebConfig = serde_json::from_value(old).unwrap();
        assert_eq!(web.recommended_planner, "dp");
    }

    #[test]
    fn powercore2_fills_fixed_values() {
        let hw = HardwareConfig::default();
        assert_eq!(hw.profile, "powercore2");
        assert_eq!(
            hw.inverter_ports,
            vec![
                "/dev/ttyCH9344USB3",
                "/dev/ttyCH9344USB0",
                "/dev/ttyCH9344USB2"
            ]
        );
        assert_eq!(hw.serial_baud, 9600);
        assert_eq!(hw.inverter_slave_id, 1);
        assert_eq!(hw.meter_port, "/dev/ttyCH9344USB1");
        assert_eq!(hw.can_iface, "can0");
    }

    #[test]
    fn the_remap_works_for_any_node_numbering() {
        // 0-3 on one boot, 4-7 after a re-plug: the layout is positional, so
        // both must produce three inverters and one meter from what exists.
        for base in [0u32, 4] {
            let nodes: Vec<String> = (base..base + 4)
                .map(|i| format!("/dev/ttyCH9344USB{i}"))
                .collect();
            let mut hw = HardwareConfig {
                inverter_ports: nodes[..3].to_vec(),
                meter_port: nodes[3].clone(),
                serial_port: nodes[0].clone(),
                ..Default::default()
            };
            hw.resolve();
            assert_eq!(hw.inverter_ports.len(), 3);
            assert_eq!(hw.meter_port, nodes[3], "the meter is its own node");
        }
    }

    #[test]
    fn absent_ch9344_ports_fall_back_to_the_present_ones() {
        let mut hw = HardwareConfig {
            inverter_ports: vec!["/dev/ttyCH9344USB3".into(), "/dev/ttyCH9344USB0".into()],
            serial_port: "/dev/ttyCH9344USB3".into(),
            meter_port: "/dev/ttyCH9344USB1".into(),
            ..Default::default()
        };
        hw.resolve();
        // On a host without the CH9344 nothing is invented; where the nodes
        // exist the mapping is re-derived from what is present.
        let present = std::path::Path::new("/dev/ttyCH9344USB3").exists();
        if !present {
            assert_eq!(
                hw.inverter_ports.len(),
                2,
                "no ports on this host: config untouched"
            );
        } else {
            assert!(std::path::Path::new(&hw.inverter_ports[0]).exists());
        }
    }

    #[test]
    fn explicit_override_wins() {
        let mut hw = HardwareConfig {
            inverter_ports: vec!["/tmp/ttyW".into()],
            ..Default::default()
        };
        hw.resolve(); // must not clobber the explicit single-port bench setup
        assert_eq!(hw.inverter_ports, vec!["/tmp/ttyW"]);
    }

    #[test]
    fn each_profile_supplies_one_port_per_phase() {
        // `phase_balance.inverter_phases` is indexed positionally by
        // `hardware.inverter_ports`, and its default [0, 1, 2] means port i
        // drives phase i (L1/L2/L3). Every known profile must therefore list
        // exactly three ports in that order; reordering a profile's ports
        // would silently re-assign phases.
        for profile in ["powercore2", "powerstore"] {
            let fx = profile_fixed(profile).expect("known profile");
            assert_eq!(fx.inverter_ports.len(), 3, "{profile}: one port per phase");
            let default_phases = PhaseBalanceConfig::default().inverter_phases;
            assert_eq!(default_phases, [0, 1, 2], "{profile}: port index == phase");
        }
    }

    #[test]
    fn powerstore_profile_pins_bst_and_enables_can_and_meter() {
        let mut hw = HardwareConfig {
            profile: "powerstore".into(),
            ..Default::default()
        };
        hw.resolve();
        assert_eq!(hw.inverter_family, "bst");
        assert_eq!(hw.inverter_slave_id, 0xFF);
        assert!(hw.can_poll, "Store battery truth is the CAN BMS");
        assert!(hw.meter_enabled, "Store ships a wired grid CT");
    }

    #[test]
    fn powerstore_profile_still_lets_explicit_fields_win() {
        let mut hw = HardwareConfig {
            profile: "powerstore".into(),
            inverter_slave_id: 7,
            ..Default::default()
        };
        hw.resolve();
        // The profile pins family/slave only where the user left defaults.
        assert_eq!(hw.inverter_family, "bst");
        assert_eq!(hw.inverter_slave_id, 7, "an explicit slave wins over 0xFF");
    }

    #[test]
    fn powercore2_profile_leaves_can_and_meter_off_by_default() {
        let mut hw = HardwareConfig {
            profile: "powercore2".into(),
            ..Default::default()
        };
        hw.resolve();
        assert_eq!(hw.inverter_family, "auto");
        assert!(!hw.can_poll);
        assert!(!hw.meter_enabled);
    }

    #[test]
    fn explicit_hisolar_family_survives_load_and_save() {
        for (profile, saved, expected) in [
            ("powercore2", "hisolar", "hisolar"),
            ("powercore2", "bst", "bst"),
            ("powercore2", "auto", "auto"),
            ("powercore2", "mystery", "auto"),
            ("powerstore", "hisolar", "hisolar"),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "emaldo-inv-family-{profile}-{saved}-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("config.json");
            let doc = serde_json::json!({
                "driver": {"hardware": {"profile": profile, "inverter_family": saved}}
            });
            std::fs::write(&path, doc.to_string()).unwrap();

            let store = Store::load(&path).unwrap();
            assert_eq!(
                store.get().hardware.inverter_family,
                expected,
                "loaded {profile} / {saved}"
            );
            if saved == "hisolar" {
                // Saving an unrelated setting must not drop the pin, and the
                // next Driver restart must still load it (issue #66).
                let mut cfg = store.get();
                cfg.hardware.poll_interval_secs = 3;
                store.save(&cfg).unwrap();
                let again = Store::load(&path).unwrap();
                assert_eq!(again.get().hardware.inverter_family, "hisolar");
                let on_disk: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                assert_eq!(
                    on_disk["driver"]["hardware"]["inverter_family"],
                    serde_json::json!("hisolar")
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn unknown_profile_ignored() {
        let mut hw = HardwareConfig {
            profile: "mystery".into(),
            ..Default::default()
        };
        hw.inverter_ports.clear();
        hw.resolve();
        assert!(hw.inverter_ports.is_empty());
    }
}

/// Both roles read one file: JSON (the bridge's format), which also holds a
/// TOML table under `driver` with this struct. Every save rewrites the whole
/// document, so the bridge's keys travel through untouched instead of being
/// dropped by a TOML rewrite.
impl Store {
    /// Where the MQTT client drops the payloads of `mqtt.overrides` topics.
    pub fn external(&self) -> &crate::mqtt_override::Overrides {
        &self.external
    }

    /// Apply settings steered from outside (MQTT overrides) before the tick
    /// reads its config: each pending rule is written like a web save and
    /// logged; invalid values are logged and skipped.
    pub fn sync_external(&self, telem: &crate::telemetry::Store) {
        let rules = self.get().mqtt.overrides;
        for (rule, payload) in self.external.take_pending(&rules) {
            match crate::mqtt_override::apply(&self.get(), &rule.path, &payload) {
                Ok(None) => {}
                Ok(Some((cfg, value))) => match self.save(&cfg) {
                    Ok(()) => telem.add_event(
                        "info",
                        "mqtt-override",
                        format!("{} = {value} (from {})", rule.path, rule.topic),
                    ),
                    Err(e) => telem.add_event(
                        "warn",
                        "mqtt-override",
                        format!("{} from {}: save failed: {e}", rule.path, rule.topic),
                    ),
                },
                Err(e) => telem.add_event(
                    "warn",
                    "mqtt-override",
                    format!(
                        "{} from {}: {payload:?} ignored: {e}",
                        rule.path, rule.topic
                    ),
                ),
            }
        }
    }

    pub fn load(path: &Path) -> Result<Arc<Store>, String> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let mut cfg: Config = match shared::driver_table(&text) {
            Some(table) => serde_json::from_value(table)
                .map_err(|e| format!("parse {} [driver]: {e}", path.display()))?,
            None if text.trim().is_empty() => Config::default(),
            None => return Err(format!("parse {}: not a JSON object", path.display())),
        };
        cfg.hardware.resolve();
        cfg.policy.clamp_power_limits();
        if let Some(w) = crate::ev_control::dual_charger_warning(&cfg) {
            eprintln!("warn: {w}");
        }
        Ok(Arc::new(Store {
            inner: RwLock::new(cfg),
            path: path.to_path_buf(),
            boost: crate::boost::BoostStore::load(path.parent().unwrap_or_else(|| Path::new("."))),
            limits: crate::hardlimits::LimitStore::load(
                path.parent().unwrap_or_else(|| Path::new(".")),
            ),
            charge_now: crate::ev_charge_now::ChargeNow::load(
                path.parent().unwrap_or_else(|| Path::new(".")),
            ),
            // [gridrewards] seam
            gridrewards: crate::gridrewards::TaskStore::load(
                path.parent().unwrap_or_else(|| Path::new(".")),
            ),
            external: crate::mqtt_override::Overrides::default(),
            save_lock: std::sync::Mutex::new(()),
        }))
    }

    /// Directory holding the config (and our state files: journal, history).
    pub fn dir(&self) -> std::path::PathBuf {
        self.path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }

    pub fn get(&self) -> Config {
        self.inner.read().unwrap().clone()
    }

    /// The manual "charge now" timer (its own file: it survives a restart,
    /// and saving settings cannot revive or cancel it).
    pub fn boost(&self) -> &crate::boost::BoostStore {
        &self.boost
    }

    /// The hard safety limits (their own file, so no settings save can
    /// loosen them).
    pub fn limits(&self) -> &crate::hardlimits::LimitStore {
        &self.limits
    }

    /// The car's "Charge now" override.
    pub fn charge_now(&self) -> &crate::ev_charge_now::ChargeNow {
        &self.charge_now
    }

    // [gridrewards] seam
    /// The grid-rewards balancing task list and live directive.
    pub fn gridrewards(&self) -> &crate::gridrewards::TaskStore {
        &self.gridrewards
    }

    /// Accounts from the bridge role's legacy user table in the shared
    /// config document (name, salt, hash, iterations), for the one-time
    /// import into `users.json`. Driver-pure installs have none.
    pub fn legacy_users(&self) -> Vec<(String, String, String, u32)> {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Vec::new();
        };
        let Some(users) = doc.get("users").and_then(|u| u.as_object()) else {
            return Vec::new();
        };
        users
            .iter()
            .filter_map(|(name, u)| {
                let salt = u["salt"].as_str()?.to_string();
                let hash = u["hash"].as_str()?.to_string();
                let iterations = u["iterations"].as_u64()?.try_into().ok()?;
                Some((name.clone(), salt, hash, iterations))
            })
            .collect()
    }

    /// Replace the in-memory config without writing the file (runtime-only
    /// CLI overrides such as --mcu-port / --can-iface).
    pub fn set_runtime(&self, mut cfg: Config) {
        crate::acsolar::preserve_epoch(&self.get().external_pv, &mut cfg.external_pv);
        *self.inner.write().unwrap() = cfg;
    }

    /// Atomically writes the config, keeping one .bak. The bridge's keys in
    /// the same document are preserved verbatim; our struct goes under
    /// `driver`.
    pub fn save(&self, cfg: &Config) -> Result<(), String> {
        let _serial = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = self.path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let mut cfg = cfg.clone();
        crate::acsolar::preserve_epoch(&self.get().external_pv, &mut cfg.external_pv);
        cfg.policy.clamp_power_limits();
        let old = fs::read_to_string(&self.path).unwrap_or_default();
        let text = shared::merge_driver_doc(&old, &cfg)?;
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        }
        let _ = fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        if let Ok(old) = fs::read(&self.path) {
            let bak = self.path.with_extension("bak");
            let _ = fs::write(&bak, old);
            let _ = fs::set_permissions(&bak, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
        *self.inner.write().unwrap() = cfg;
        Ok(())
    }

    /// Secrets safe to expose via the API.
    pub fn masked(cfg: &Config) -> Config {
        let mut m = cfg.clone();
        if !m.mqtt.password.is_empty() {
            m.mqtt.password = "********".into();
        }
        if !m.policy.ocpp_charger.ocpp_password.is_empty() {
            m.policy.ocpp_charger.ocpp_password = "********".into();
        }
        if !m.logging.otlp_headers.is_empty() {
            m.logging.otlp_headers = "********".into();
        }
        // [gridrewards] seam
        if !m.gridrewards.uplink.bearer_token.is_empty() {
            m.gridrewards.uplink.bearer_token = "********".into();
        }
        // [vendor_cloud] seam
        if !m.vendor_cloud.cloud_token.is_empty() {
            m.vendor_cloud.cloud_token = "********".into();
        }
        m.admin.password_hash = String::new();
        m.admin.password_salt = String::new();
        m
    }

    /// Restore secrets the client could not see (sent back as all-stars).
    pub fn merge_secrets(&self, cfg: &mut Config) {
        let cur = self.inner.read().unwrap();
        if cfg.mqtt.password == "********" {
            cfg.mqtt.password = cur.mqtt.password.clone();
        }
        if cfg.policy.ocpp_charger.ocpp_password == "********" {
            cfg.policy.ocpp_charger.ocpp_password = cur.policy.ocpp_charger.ocpp_password.clone();
        }
        if cfg.logging.otlp_headers == "********" {
            cfg.logging.otlp_headers = cur.logging.otlp_headers.clone();
        }
        // [gridrewards] seam
        if cfg.gridrewards.uplink.bearer_token == "********" {
            cfg.gridrewards.uplink.bearer_token = cur.gridrewards.uplink.bearer_token.clone();
        }
        // [vendor_cloud] seam
        if cfg.vendor_cloud.cloud_token == "********" {
            cfg.vendor_cloud.cloud_token = cur.vendor_cloud.cloud_token.clone();
        }
        cfg.admin = cur.admin.clone(); // never via API
    }
}

#[cfg(test)]
mod shared_doc_tests {
    use super::*;

    #[test]
    fn rewriting_the_drivers_table_leaves_every_other_value_alone() {
        let base = r#"{
 // shared config
 "mode": "local",          // cloud leg off
 "users": {"op": {"salt": "a", "hash": "b", "iterations": 100000}},
 "ui_port": 4443,
 "driver": {"device": {"name": "old"}, "web": {"listen_addr": "0.0.0.0:4443"}}
}"#;
        let before = shared::parse(base).unwrap();
        let mut doc = before.clone();
        doc["driver"]["device"]["name"] = serde_json::json!("new name");
        let text = shared::rewrite_owned(base, &doc);
        let after = shared::parse(&text).unwrap();
        assert_eq!(after, doc, "every value must survive the rewrite: {text}");
        assert!(text.contains("new name"));
        // The operator's notes survive a save; only values change.
        assert!(
            text.contains("// shared config"),
            "header comment lost: {text}"
        );
        assert!(
            text.contains("// cloud leg off"),
            "inline comment lost: {text}"
        );
        assert!(
            text.contains("\"ui_port\": 4443"),
            "untouched value rewritten: {text}"
        );
        assert_eq!(text.matches("\"mode\"").count(), 1, "duplicate key: {text}");
    }

    #[test]
    fn a_new_key_is_inserted_and_comments_stay() {
        let base = "{\n // keep me\n \"a\": 1\n}\n";
        let doc = serde_json::json!({"a": 1, "b": {"c": 2}});
        let text = shared::rewrite_owned(base, &doc);
        assert_eq!(shared::parse(&text).unwrap(), doc);
        assert!(text.contains("// keep me"), "{text}");
        assert!(text.contains("\"b\""), "{text}");
    }

    #[test]
    fn an_absent_owned_key_drops_its_value_but_not_others() {
        let base = "{\n \"a\": 1,\n \"gone\": \"x\"   // note about gone\n}\n";
        let doc = serde_json::json!({"a": 1});
        let text = shared::rewrite_owned(base, &doc);
        assert_eq!(shared::parse(&text).unwrap(), doc, "{text}");
        assert!(!text.contains("\"gone\""), "{text}");
    }

    #[test]
    fn the_driver_clears_the_panel_and_the_bridge_adopts_it() {
        // The driver owns the screen; the bridge must not erase the vendor
        // app's drawing unless the operator asks for it.
        assert!(HardwareConfig::default().display_clear_on_start);
        // Absent from a config file (the bridge's own document has no
        // `hardware` section), the flag reads as off.
        let hw: HardwareConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!hw.display_clear_on_start);
    }

    #[cfg(feature = "bridge")]
    #[test]
    fn the_driver_writes_by_default_and_the_bridge_does_not() {
        // The driver owns the hardware it runs on; the bridge leaves the
        // register path to the vendor app.
        assert!(ControlConfig::default().writes_enabled);
        assert!(
            !crate::bridge::config::Config::default()
                .control
                .writes_enabled
        );
    }

    #[test]
    fn derate_and_deadman_defaults_and_parse() {
        let d = DerateConfig::default();
        assert!(d.enabled && d.proactive_current_limit);
        assert_eq!(d.soc_hard_stop_percent, 99.5);
        assert_eq!(d.max_charge_w, 10800);
        // A partial section keeps the rest of the defaults.
        let p: PolicyConfig = serde_json::from_value(
            serde_json::json!({"derate": {"enabled": false, "max_charge_w": 5000}}),
        )
        .unwrap();
        assert!(!p.derate.enabled);
        assert_eq!(p.derate.max_charge_w, 5000);
        assert_eq!(p.derate.max_discharge_w, 10800);
        let c: ControlConfig =
            serde_json::from_value(serde_json::json!({"deadman_secs": 30})).unwrap();
        assert_eq!(c.deadman_secs, 30);
        assert_eq!(ControlConfig::default().deadman_secs, 120);
    }

    #[test]
    fn optimizer_planner_defaults_to_greedy_and_parses_dp() {
        assert_eq!(OptimizerConfig::default().planner, "greedy");
        let o: OptimizerConfig =
            serde_json::from_value(serde_json::json!({"planner": "dp"})).unwrap();
        assert_eq!(o.planner, "dp");
        let o: OptimizerConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(o.planner, "greedy");
    }

    #[cfg(feature = "bridge")]
    #[test]
    fn the_bridge_store_reads_a_true_gate_from_the_file() {
        let dir = std::env::temp_dir().join(format!("emaldo-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"control": {"writes_enabled": true, "power_scale": 10}}"#,
        )
        .unwrap();
        let store =
            crate::bridge::config::Store::<crate::bridge::config::Config>::load(&path).unwrap();
        assert!(store.get().control.writes_enabled, "the file said true");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_absent_gate_reads_as_closed_from_the_shared_document() {
        // A file that predates the gate must not silently enable bus writes
        // in the bridge: the bridge constructor applies its own default.
        let text = r#"{"control": {"power_scale": 10}}"#;
        let cfg: Config = serde_json::from_value(shared::parse(text).unwrap()).unwrap();
        assert!(!cfg.control.writes_enabled);
    }

    #[test]
    fn comments_are_allowed_and_strings_are_untouched() {
        let text = r#"{
  // the battery keeps 3 kWh in reserve
  "policy": {"reserve_percent": 21.0},
  "api_bind": "0.0.0.0",        // not used when the token is set
  "url": "https://example.test//path",
  "note": "trailing // kept"
}"#;
        let v = shared::parse(text).unwrap();
        assert_eq!(v["policy"]["reserve_percent"], serde_json::json!(21.0));
        assert_eq!(v["url"], serde_json::json!("https://example.test//path"));
        assert_eq!(v["note"], serde_json::json!("trailing // kept"));
    }

    #[test]
    fn a_quote_inside_a_string_does_not_end_it() {
        let text = r#"{"s": "he said \"a // b\"", "n": 1}"#;
        let v = shared::parse(text).unwrap();
        assert_eq!(v["n"], serde_json::json!(1));
    }

    #[test]
    fn a_commented_file_loads_and_a_save_keeps_the_values() {
        let dir = std::env::temp_dir().join(format!("emaldo-comments-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        std::fs::write(&path, "{\n  // bridge keys\n  \"mode\": \"local\",\n  \"driver\": {\"device\": {\"name\": \"commented\"}}\n}\n").unwrap();
        let store = Store::load(&path).unwrap();
        assert_eq!(store.get().device.name, "commented");
        let mut cfg = store.get();
        cfg.policy.reserve_percent = 44.0;
        store.save(&cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = shared::parse(&text).unwrap();
        assert_eq!(doc["mode"], serde_json::json!("local"));
        assert_eq!(
            doc["driver"]["policy"]["reserve_percent"],
            serde_json::json!(44.0)
        );
        assert!(
            text.contains("// bridge keys"),
            "the operator's note must survive the save: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn driver_save_keeps_the_bridges_keys() {
        let dir = std::env::temp_dir().join(format!("emaldo-shared-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            r#"{"mode":"local","users":{"op":{"salt":"s","hash":"h","iterations":1}}}"#,
        )
        .unwrap();

        let store = Store::load(&path).unwrap();
        let mut cfg = store.get();
        cfg.device.name = "Power Core".into();
        cfg.policy.reserve_percent = 27.0;
        store.save(&cfg).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["mode"], serde_json::json!("local"));
        assert_eq!(doc["users"]["op"]["hash"], serde_json::json!("h"));
        assert_eq!(
            doc["driver"]["device"]["name"],
            serde_json::json!("Power Core")
        );

        // Round trip: what we wrote is what the next start reads.
        let again = Store::load(&path).unwrap().get();
        assert_eq!(again.device.name, "Power Core");
        assert_eq!(again.policy.reserve_percent, 27.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tz_offset_now_follows_the_process_time_zone() {
        let saved = crate::timectl::tests::saved_tz();
        let _g = crate::timectl::tests::TZ_LOCK.lock().unwrap();
        let p = PricesConfig::default();
        crate::timectl::tests::set_tz(Some("UTC"));
        assert_eq!(p.tz_offset_now(), 0);
        crate::timectl::tests::set_tz(Some("Europe/Stockholm"));
        assert_eq!(
            p.tz_offset_now(),
            crate::timectl::local_offset_secs(crate::timectl::now_unix())
        );
        match saved {
            Some(z) => crate::timectl::tests::set_tz(Some(&z)),
            None => crate::timectl::tests::set_tz(None),
        }
    }
}

#[cfg(test)]
mod driver_config_shape {
    use super::shared;

    // The driver role must see hardware settings that live at the top level.
    // They used to be dropped, which left `mcu_port` unset and the MCU never
    // opened - the driver ran happily with no readings at all.
    #[test]
    fn top_level_hardware_reaches_the_driver() {
        let text = r#"{
            "ui_port": 4443,
            "hardware": {"mcu_protocol": true, "mcu_port": "/dev/mcu1"}
        }"#;
        let t = shared::driver_table(text).expect("object");
        assert_eq!(t["hardware"]["mcu_protocol"], serde_json::json!(true));
        assert_eq!(t["hardware"]["mcu_port"], serde_json::json!("/dev/mcu1"));
    }

    // An explicit "driver" object still wins, and the rest is then ignored.
    #[test]
    fn driver_object_overrides_the_top_level() {
        let text = r#"{
            "hardware": {"mcu_port": "/dev/top"},
            "driver": {"hardware": {"mcu_port": "/dev/inner"}}
        }"#;
        let t = shared::driver_table(text).expect("object");
        assert_eq!(t["hardware"]["mcu_port"], serde_json::json!("/dev/inner"));
    }
}

#[cfg(test)]
mod solar_address_tests {
    use super::*;

    /// Configs written before `solar.address` existed (everything up to
    /// v0.24.1) must parse with the field defaulting to empty.
    #[test]
    fn legacy_solar_config_parses_without_an_address() {
        let legacy = r#"{
            "enabled": true,
            "latitude": 55.72486,
            "longitude": 13.1703,
            "performance_ratio": 0.8,
            "connected_mppts": [1, 2],
            "strings": []
        }"#;
        let so: SolarConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(so.address, "");
        assert!(so.enabled);
    }

    /// A stored address survives the serialize/deserialize round trip.
    #[test]
    fn solar_address_round_trips() {
        let addr = "Harpasset 2, Nöbbelöv, 226 52 Lund";
        let so = SolarConfig {
            address: addr.into(),
            ..Default::default()
        };
        let back: SolarConfig = serde_json::from_str(&serde_json::to_string(&so).unwrap()).unwrap();
        assert_eq!(back.address, addr);
    }
}
