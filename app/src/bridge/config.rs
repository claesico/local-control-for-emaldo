// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// On-device configuration and identity store.
//
// Two files, both mode 0600, both written atomically (tmp + rename):
//
//   config.json   operator settings (mode switch, ports, TLS, UI users,
//                 price table, polling intervals)
//   identity.json per-installation vendor identity: the module's id/model,
//                 its pinned e2e identity (id/group_id/end_id/end_secret),
//                 the reg token the module replays at login, and the
//                 app/home e2e ends the bridge hands to HA clients.
//
// Nothing device-specific ever goes into git: identity.json is created on the
// device (captured from the vendor leg, or imported at install time), and
// config.json stores paths, not secret values.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Deserializer, Serialize};

use lce_proto::codec::{rand_alnum, rand_hex};
use lce_proto::params::*;

/// Cloud egress policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CloudMode {
    /// No vendor traffic at all. Default: the battery lives on the bridge.
    #[default]
    Off,
    /// Bridge answers the module and HA, while a background leg mirrors the
    /// module's login to the vendor and holds its session on the vendor relay
    /// (keeps the battery registered — this is what re-enables grid-rewards
    /// programs when they are offered again).
    Bridge,
    /// Vendor answers the module verbatim (diagnostics / rollback aid).
    Passthrough,
}

fn default_vendor_hosts() -> Vec<String> {
    VENDOR_API_HOSTS.iter().map(|s| s.to_string()).collect()
}

/// Persisted configs from before `files.emaldo.com` was added keep their saved
/// `dns_hosts`/`vendor_hosts` arrays under `#[serde(default)]`. Merge the new
/// vendor apt/files host in on load (without dropping custom operator hosts or
/// duplicating entries), so bridge local DNS and TLS SANs cover it too.
fn deserialize_vendor_hosts<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut hosts = Vec::<String>::deserialize(deserializer)?;
    for required in ["files.emaldo.com"] {
        if !hosts.iter().any(|h| h == required) {
            hosts.push(required.to_string());
        }
    }
    Ok(hosts)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// `off` = local only, `bridge` = local + vendor leg, `vendor` = passthrough.
    pub mode: CloudMode,
    /// Vendor REST/HTTPS front. Must be reachable on the interface the module
    /// binds (SO_BINDTODEVICE), i.e. never loopback-only.
    pub api_bind: String,
    pub api_port: u16,
    pub relay_bind: String,
    pub relay_port: u16,
    pub util_port: u16,
    /// Bench/serviceability socket: one JSON line per connection
    /// (`{"op":"state"|"rx"|"send"}`). Loopback only.
    /// Address handed to the module and to HA as the e2e/`util` host. Defaults
    /// to the primary interface address detected at startup.
    pub relay_advertise_host: Option<String>,
    pub control_bind: String,
    pub control_port: u16,
    /// Web UI + operator API (LAN only, TLS, authenticated).
    pub ui_bind: String,
    pub ui_port: u16,
    /// Operator-facing boundary: refuse UI/API requests from peers outside
    /// `lan_cidrs`. Binding the UI to all interfaces is not a LAN boundary -
    /// the battery also carries an LTE address - so the peer address is checked.
    pub lan_only: bool,
    /// Prefixes (IPv4 CIDR or exact address) allowed to reach the UI/API.
    /// Loopback is always allowed. Narrow this to the home subnet on install.
    pub lan_cidrs: Vec<String>,
    /// Tear the cellular path down when the box goes local. The LTE interface
    /// is the only way this unit can reach the vendor cloud while the LAN path
    /// is local (the module also resolves through DNS-over-HTTPS there), and
    /// the contract is not paid for. `mode local` closes it; `mode vendor`
    /// restores the modem and lets the app dial again.
    pub lte_off: bool,
    /// Cellular interfaces to flush and take down (the vendor app dials them
    /// through pppd, so the pppd process is stopped as well).
    pub lte_ifaces: Vec<String>,
    /// USB device node of the cellular module (`ls /sys/bus/usb/devices`,
    /// e.g. `1-1.3`). Unbound in local mode so nothing can dial; bound again
    /// in vendor mode. Empty leaves the module alone.
    pub lte_usb_device: String,
    /// Blackhole the vendor front ends and the public DNS-over-HTTPS resolvers
    /// while in local mode. `/etc/hosts` covers the system resolver, but the
    /// module also resolves `api.emaldo.com` through DNS-over-HTTPS, and the
    /// answer is a vendor address; the routing entry is what stops the
    /// connection. (Route entries, not netfilter: this kernel has no nftables,
    /// `nft` and `iptables` both fail with "Protocol not supported".)
    pub block_vendor_egress: bool,
    /// Addresses given a `prohibit` route in local mode: vendor API/relay front
    /// ends plus public DoT/DoH resolvers.
    pub vendor_block_addrs: Vec<String>,
    /// Answer the vendor names locally (the vendor app ignores `/etc/hosts` and
    /// asks the DNS server directly, so the hosts pin alone is not enough).
    /// Local mode starts the resolver and puts it in front of the upstream one;
    /// vendor mode undoes both.
    pub pin_dns: bool,
    pub dns_bind: String,
    pub dns_port: u16,
    /// Server the resolver forwards everything else to. Recorded from
    /// `/etc/resolv.conf` when the local resolver is first installed.
    pub dns_upstream: String,
    /// Names answered with the bridge address. Defaults to the vendor hosts.
    #[serde(
        default = "default_vendor_hosts",
        deserialize_with = "deserialize_vendor_hosts"
    )]
    pub dns_hosts: Vec<String>,
    pub resolv_file: String,
    /// dhclient hook that regenerates `/etc/resolv.conf`; the local resolver is
    /// prepended there too so a lease renewal keeps it. Empty skips the file.
    pub dhclient_conf: String,
    /// Lock the resolver file read-only in the kernel (`chattr +i`) after
    /// pinning it. The vendor network stack runs dhclient (`netctl-supervisor`
    /// keeps it alive and re-owns it), and dhclient rewrites the file on its
    /// own cycle; re-pinning from userspace every couple of seconds works but
    /// leaves a window and a lot of log lines. Vendor mode clears the attribute
    /// again before restoring the file.
    pub resolv_immutable: bool,
    #[serde(
        default = "default_vendor_hosts",
        deserialize_with = "deserialize_vendor_hosts"
    )]
    pub vendor_hosts: Vec<String>,
    /// Extra SANs for the generated certificate (e.g. a takeover domain).
    pub cert_dns_names: Vec<String>,
    /// External certificate to use instead of the generated one (for example
    /// an externally trusted cert for a takeover domain).
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
    pub ca_file: Option<String>,
    /// ACK byte shape ("vendor" | "legacy").
    pub ack_style: String,
    /// Bridge-issued chat secret lifetime; the module re-logs in every ~3 min
    /// and the relay keys sessions by group.
    pub chat_rotate_s: u64,
    /// Vendor endpoints (only used when mode != off).
    pub vendor_api_url: String,
    pub vendor_dp_url: String,
    /// Throttle for the mirrored vendor login (s).
    pub vendor_mirror_s: u64,
    /// Replay the captured iot-online beacon to the vendor (s; 0 = off).
    pub vendor_beacon_s: u64,
    /// e2e status polling for the UI (0 = disabled).
    pub poll_power_flow_s: u64,
    pub poll_settings_s: u64,
    /// Price table used to answer the module's price/forecast calls.
    pub price_percent_today: Vec<f64>,
    pub solar_forecast_kwh: Vec<f64>,
    pub timezone: String,
    /// Web UI users: name -> {salt, hash, iterations}.
    pub users: BTreeMap<String, User>,
    pub session_hours: u64,
    /// Log rotation: bytes per file and number of files kept.
    pub log_max_bytes: u64,
    pub log_keep: usize,
    pub log_level: String,
    /// Paths (relative paths resolve against the state dir).
    pub state_dir: String,
    pub log_dir: String,
    /// Backup of the vendor app state (/root/db) taken before each mode switch.
    pub vendor_db_dir: String,
    pub backup_dir: String,
    /// Hosts file managed by the mode switch.
    pub hosts_file: String,
    /// The vendor app's own config file. The app resolves its API host itself
    /// (DNS plus DNS-over-HTTPS), so local mode also writes the endpoint keys
    /// here; `/etc/hosts` alone never moves it.
    pub app_config_file: String,
    pub pin_app_url: bool,
    /// MQTT telemetry (`[mqtt]` in the driver's TOML, same shape here). Empty
    /// `broker_url` keeps the bridge from publishing anything.
    pub mqtt: crate::config::MqttConfig,
    /// The shared policy engine (see `crate::policy`). In this role its
    /// setpoint reaches the module through the E2E override table instead of
    /// the inverter's register block, and `control.writes_enabled` gates it
    /// exactly the same way: off by default, dry-run until it is turned on.
    pub policy: crate::config::PolicyConfig,
    /// Write gating for the actuator above.
    pub control: crate::config::ControlConfig,
    /// Price feed the optimizer plans against (`prices::start`).
    pub prices: crate::config::PricesConfig,
    /// PV forecast feed (`solar::start`).
    pub solar: crate::config::SolarConfig,
    /// systemd units used by the mode switch.
    pub bridge_unit: String,
    pub monitor_units: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub salt: String,
    pub hash: String,
    pub iterations: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: CloudMode::Off,
            api_bind: "0.0.0.0".into(),
            api_port: 443,
            relay_bind: "0.0.0.0".into(),
            relay_port: E2E_PORT,
            util_port: E2E_UTIL_PORT,
            relay_advertise_host: None,
            control_bind: "127.0.0.1".into(),
            control_port: 1052,
            mqtt: crate::config::MqttConfig::default(),
            policy: crate::config::PolicyConfig::default(),
            control: crate::config::ControlConfig {
                // Bridge role: the vendor app owns the hardware, so the
                // register write path stays dry-run regardless of the
                // driver's default.
                writes_enabled: false,
                ..crate::config::ControlConfig::default()
            },
            prices: crate::config::PricesConfig::default(),
            solar: crate::config::SolarConfig::default(),
            ui_bind: "0.0.0.0".into(),
            ui_port: 4443,
            lan_only: true,
            lan_cidrs: vec!["192.168.0.0/16".into(), "172.16.0.0/12".into()],
            lte_off: true,
            lte_ifaces: vec!["ppp0".into()],
            lte_usb_device: "1-1.3".into(),
            pin_dns: true,
            dns_bind: "127.0.0.1".into(),
            dns_port: 53,
            dns_upstream: String::new(),
            dns_hosts: VENDOR_API_HOSTS.iter().map(|s| s.to_string()).collect(),
            resolv_file: "/etc/resolv.conf".into(),
            resolv_immutable: true,
            dhclient_conf: "/etc/dhcp/dhclient.conf".into(),
            block_vendor_egress: true,
            vendor_block_addrs: vec![
                // api.emaldo.com / dp.emaldo.com and the e2e relay, as captured
                // from the vendor DNS answers. An installation that previously
                // reached a hosted stack through a router DNS override and port
                // forward should add that address here too (in config.json, not
                // in the source), so local mode cannot fall back to it when the
                // resolver pin is momentarily lost.
                "34.53.168.64".into(),
                "35.187.68.18".into(),
                // Public resolvers reachable over DoH (443) and DoT (853).
                "1.1.1.1".into(),
                "1.0.0.1".into(),
                "8.8.8.8".into(),
                "8.8.4.4".into(),
                "9.9.9.9".into(),
                "208.67.222.222".into(),
            ],
            vendor_hosts: VENDOR_API_HOSTS.iter().map(|s| s.to_string()).collect(),
            cert_dns_names: Vec::new(),
            cert_file: None,
            key_file: None,
            ca_file: None,
            ack_style: "vendor".into(),
            chat_rotate_s: 1500,
            vendor_api_url: VENDOR_API_HTTPS.into(),
            vendor_dp_url: VENDOR_DP_HTTPS.into(),
            vendor_mirror_s: 600,
            vendor_beacon_s: 120,
            poll_power_flow_s: 30,
            poll_settings_s: 300,
            price_percent_today: Vec::new(),
            solar_forecast_kwh: Vec::new(),
            timezone: "UTC".into(),
            users: BTreeMap::new(),
            session_hours: 24,
            log_max_bytes: 1_000_000,
            log_keep: 5,
            log_level: "info".into(),
            state_dir: "/root/emaldo-local".into(),
            log_dir: "/root/emaldo-local/logs".into(),
            vendor_db_dir: "/root/db".into(),
            backup_dir: "/root/emaldo-local/backups".into(),
            hosts_file: "/etc/hosts".into(),
            app_config_file: "/root/config.toml".into(),
            pin_app_url: true,
            bridge_unit: "lce.service".into(),
            monitor_units: vec!["monitor.service".into(), "monitor-dog.service".into()],
        }
    }
}

/// Per-installation identity. Created on the device; never committed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Identity {
    /// Module (BMT) id, e.g. the 16-char id in /opt/emaldo/info.
    pub device_id: String,
    pub model: String,
    pub name: String,
    pub home_id: String,
    pub country_code: String,
    pub delivery_area: String,
    /// Reg token the module presents at boot, replayed verbatim in the login
    /// answer (captured from the module's own request).
    pub reg_token: String,
    /// Pinned module e2e identity, as issued by the vendor: the module
    /// validates id/group_id/end_id against its home roster, so this is
    /// captured/imported, never invented.
    pub e2e_id: String,
    pub group_id: String,
    pub end_id: String,
    pub end_secret: String,
    /// App-side end the bridge hands to HA (the "official app" identity). It
    /// lives in the *module's* group, like the vendor's own app clients, which
    /// is what lets its override writes and reads share the relay's store.
    pub app_end: String,
    pub app_end_secret: String,
    /// Home-hub end the bridge hands to HA.
    pub home_end: String,
    pub home_group_id: String,
    pub home_end_secret: String,
    /// Account user id (needed by the sell-back-to-grid command).
    pub user_id: String,
    /// Bridge-issued E2E chat secret for this installation's group. The relay
    /// keys sessions by group, so the chat is rotated on a timer and the
    /// previous value stays accepted for one overlap window.
    pub chat_secret: String,
    pub chat_rotated: u64,
    /// Chat secret the previous session was issued with.
    pub prev_chat_secret: String,
    /// Vendor-issued chat secret last seen (only meaningful in bridge mode).
    pub vendor_chat_secret: String,
    pub vendor_relay_host: String,
    /// Last login timestamp observed from the module (unix s).
    pub last_login: u64,
}

impl Identity {
    /// Fill in the pieces the bridge invents (app/home ends).
    pub fn ensure_generated(&mut self) -> bool {
        let mut changed = false;
        if self.app_end.is_empty() {
            self.app_end = rand_alnum(32);
            changed = true;
        }
        if self.home_end.is_empty() {
            self.home_end = rand_alnum(32);
            changed = true;
        }
        if self.home_group_id.is_empty() {
            self.home_group_id = format!("{}@0", rand_alnum(30));
            changed = true;
        }
        if self.home_end_secret.is_empty() {
            self.home_end_secret = rand_alnum(32);
            changed = true;
        }
        if self.app_end_secret.is_empty() {
            self.app_end_secret = rand_alnum(32);
            changed = true;
        }
        if self.model.is_empty() {
            self.model = DEFAULT_MODEL.into();
            changed = true;
        }
        if self.name.is_empty() {
            self.name = DEFAULT_NAME.into();
            changed = true;
        }
        if self.chat_secret.is_empty() {
            self.chat_secret = rand_alnum(32);
            changed = true;
        }
        changed
    }
}

/// Store with atomic, 0600 writes.
pub struct Store<T> {
    path: PathBuf,
    value: std::sync::Arc<RwLock<T>>,
    /// `(mtime_secs, size)` of the file as we last read or wrote it, plus a
    /// flag for "someone edited it in between".
    inner: std::sync::Arc<StoreState>,
}

#[derive(Default)]
struct StoreState {
    stamp: std::sync::atomic::AtomicU64,
    conflict: std::sync::atomic::AtomicBool,
}

fn stamp_of(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| {
            let secs = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (secs << 20) ^ (m.len() & 0x000f_ffff)
        })
        .unwrap_or(0)
}

/// The bridge's config answers the policy loop's two sections, so the same
/// `policy::Engine` runs in either role.
impl crate::policy::PolicySource for Store<Config> {
    fn policy(&self) -> crate::config::PolicyConfig {
        self.value.read().unwrap().policy.clone()
    }
    fn control(&self) -> crate::config::ControlConfig {
        self.value.read().unwrap().control.clone()
    }
    fn history_dir(&self) -> Option<std::path::PathBuf> {
        self.path.parent().map(|p| p.to_path_buf())
    }
}

/// Cloning a store shares the value: the main loop and the bridge see one
/// config, not copies.
impl<T> Clone for Store<T> {
    fn clone(&self) -> Self {
        Store {
            path: self.path.clone(),
            value: self.value.clone(),
            inner: self.inner.clone(),
        }
    }
}

impl<T: serde::de::DeserializeOwned + Serialize + Default> Store<T> {
    pub fn load(path: &Path) -> std::io::Result<Store<T>> {
        let value: T = match std::fs::read(path) {
            Ok(b) => crate::config::shared::parse(&String::from_utf8_lossy(&b))
                .and_then(|v| serde_json::from_value(v))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => T::default(),
            Err(e) => return Err(e),
        };
        let state = StoreState::default();
        state
            .stamp
            .store(stamp_of(path), std::sync::atomic::Ordering::Relaxed);
        let s = Store {
            path: path.to_path_buf(),
            value: std::sync::Arc::new(RwLock::new(value)),
            inner: std::sync::Arc::new(state),
        };
        if !path.exists() {
            s.save()?;
        }
        Ok(s)
    }

    /// Where this store persists (for logs and the UI).
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> T
    where
        T: Clone,
    {
        self.value.read().unwrap().clone()
    }

    pub fn update<F: FnOnce(&mut T) -> R, R>(&self, f: F) -> std::io::Result<R> {
        let mut guard = self.value.write().unwrap();
        let r = f(&mut guard);
        std::mem::drop(guard);
        self.save()?;
        Ok(r)
    }

    pub fn save(&self) -> std::io::Result<()> {
        // A hand edit to the file while the bridge is running would otherwise be
        // overwritten in silence: the in-memory config is the one written back.
        // The bridge's own copy still wins (identity and pins live there), but
        // the mismatch is flagged for the operator and the log.
        if std::path::Path::new(&self.path).exists() {
            let now = stamp_of(&self.path);
            let last = self.inner.stamp.load(std::sync::atomic::Ordering::Relaxed);
            if now != last {
                self.inner
                    .conflict
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let bytes = self.document()?;
        write_atomic(&self.path, &bytes)?;
        self.inner
            .stamp
            .store(stamp_of(&self.path), std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// The whole shared document: this role's fields plus whatever the other
    /// role keeps under its own key (`driver`, see `crate::config::shared`).
    /// Without this a bridge save would drop the driver's settings and vice
    /// versa, since neither struct knows the other's fields.
    fn document(&self) -> std::io::Result<Vec<u8>> {
        let mut doc: serde_json::Value = serde_json::to_value(&*self.value.read().unwrap())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let base = std::fs::read_to_string(&self.path).unwrap_or_default();
        let other = crate::config::shared::parse(&base)
            .ok()
            .and_then(|d| d.get("driver").cloned());
        if let (Some(obj), Some(other)) = (doc.as_object_mut(), other) {
            obj.insert("driver".into(), other);
        }
        Ok(crate::config::shared::rewrite_owned(&base, &doc).into_bytes())
    }

    /// True when the file on disk changed since the bridge last read or wrote
    /// it, i.e. an edit made by hand (or another tool) has just been replaced by
    /// the bridge's in-memory copy. Cleared on read.
    pub fn conflict(&self) -> bool {
        self.inner
            .conflict
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }
}

/// 0600 atomic write with one `.bak` copy kept.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if path.exists() {
        let bak = path.with_extension("bak");
        let _ = std::fs::rename(path, &bak);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// PBKDF2-HMAC-SHA256 password hashing (no default password: the setup wizard
/// forces the operator to choose one).
pub fn hash_password(password: &str, salt: &str, iterations: u32) -> String {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), salt.as_bytes(), iterations, &mut out);
    lce_proto::codec::hex_encode(&out)
}

pub fn new_user(password: &str) -> User {
    let salt = rand_hex(16);
    let iterations = 100_000;
    User {
        hash: hash_password(password, &salt, iterations),
        salt,
        iterations,
    }
}

pub fn verify_user(u: &User, password: &str) -> bool {
    let got = hash_password(password, &u.salt, u.iterations);
    // constant-time-ish compare
    if got.len() != u.hash.len() {
        return false;
    }
    got.bytes()
        .zip(u.hash.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

pub use crate::util::lan_allowed;

#[cfg(test)]
mod tests {
    use super::*;

    /// The optimizer sections exist in this role too, stay safe by default, and
    /// reach the policy loop through the shared seam.
    #[test]
    fn policy_sections_default_safe_and_round_trip() {
        let dir = std::env::temp_dir().join(format!("emaldo-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let store = Store::<Config>::load(&path).unwrap();
        use crate::policy::PolicySource;
        assert!(
            !store.control().writes_enabled,
            "actuation must be dry-run until someone turns it on"
        );
        store
            .update(|c| {
                c.policy.enabled = true;
                c.policy.mode = "optimize".into();
                c.policy.reserve_percent = 35.0;
                c.prices.enabled = true;
                c.prices.area = "SE4".into();
                c.control.writes_enabled = true;
            })
            .unwrap();
        let again = Store::<Config>::load(&path).unwrap();
        let c = again.get();
        assert_eq!(c.policy.mode, "optimize");
        assert_eq!(c.prices.area, "SE4");
        assert_eq!(again.policy().reserve_percent, 35.0);
        assert!(again.control().writes_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Editing `config.json` by hand while the bridge runs must not be silently
    /// overwritten the next time the bridge saves its in-memory copy.
    #[test]
    fn hand_edit_of_the_file_is_flagged() {
        let dir = std::env::temp_dir().join(format!("emaldo-clobber-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let store = Store::<Config>::load(&path).unwrap();
        assert!(!store.conflict(), "fresh load has nothing to report");
        // Different length, so the stamp moves even within the same clock second.
        std::fs::write(&path, b"{ \"timezone\": \"Europe/Berlin\", \"x\": 1 }").unwrap();
        store.save().unwrap();
        assert!(store.conflict(), "the outside edit has to surface");
        assert!(!store.conflict(), "and is reported once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persisted_vendor_host_lists_gain_files_host_without_losing_custom_entries() {
        let old_hosts = serde_json::json!([
            "api.emaldo.com",
            "dp.emaldo.com",
            "e2e2.emaldo.com",
            "files.digi.iot.emaldo.com",
            "doh.emaldo.com"
        ]);
        let custom_dns = {
            let mut v = old_hosts.as_array().unwrap().clone();
            v.push(serde_json::json!("custom-internal.example"));
            serde_json::Value::Array(v)
        };
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "dns_hosts": custom_dns,
            "vendor_hosts": old_hosts,
        }))
        .unwrap();
        assert_eq!(
            cfg.dns_hosts
                .iter()
                .filter(|h| *h == "files.emaldo.com")
                .count(),
            1
        );
        assert_eq!(
            cfg.vendor_hosts
                .iter()
                .filter(|h| *h == "files.emaldo.com")
                .count(),
            1
        );
        assert!(cfg.dns_hosts.iter().any(|h| h == "custom-internal.example"));
        assert!(cfg.vendor_hosts.iter().any(|h| h == "api.emaldo.com"));

        // Round-trip stays single-entry; absent fields still get full defaults.
        let again: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(again.dns_hosts, cfg.dns_hosts);
        let default_cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(default_cfg
            .dns_hosts
            .iter()
            .any(|h| h == "files.emaldo.com"));
        assert!(default_cfg
            .vendor_hosts
            .iter()
            .any(|h| h == "files.emaldo.com"));
    }

    #[test]
    fn user_hash_verifies_and_rejects() {
        let u = new_user("correct horse");
        assert!(verify_user(&u, "correct horse"));
        assert!(!verify_user(&u, "wrong"));
        // deterministic for the same salt, salted across users
        assert_eq!(
            hash_password("correct horse", &u.salt, u.iterations),
            u.hash
        );
        assert_ne!(
            hash_password("correct horse", "deadbeef", u.iterations),
            u.hash
        );
    }

    #[test]
    fn identity_generates_once() {
        let mut id = Identity::default();
        assert!(id.ensure_generated());
        let before = id.app_end.clone();
        assert!(!id.ensure_generated());
        assert_eq!(before, id.app_end);
    }
}
