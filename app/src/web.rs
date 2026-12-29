// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Web UI + REST API. Hand-rolled HTTP/1.1 over TLS (rustls) or plain TCP.
// Auth: bearer token or session cookie; everything except
// /api/v1/setup (first boot only) and /api/v1/login requires auth once the
// admin password is set. Phase 1 is read-only: /api/v1/cmd only accepts
// diagnostic commands (slave walk); there are no control actions.

use crate::config::{self, Store as ConfigStore};
use crate::telemetry::Store as TelemStore;
use crate::util;
mod accounts_api;
mod auth;
mod live_api;
mod ocpp_api;
mod price_api;
mod safety_api;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// One page for both roles; the bridge embeds the very same file.
static INDEX_HTML: &[u8] = include_bytes!("web/index.html");
// The page loads its script as `/app.js`; without this route the document
// renders and the script 404s (driver mode showed an empty page).
static APP_JS: &str = include_str!("web/app.js");
static MANIFEST: &[u8] = include_bytes!("../static/manifest.webmanifest");
static SW_JS: &[u8] = include_bytes!("../static/sw.js");
static ICON_SVG: &[u8] = include_bytes!("../static/icon.svg");
/// Swedish and Finnish grid companies (scripts/grid_companies.py).
static GRID_COMPANIES: &[u8] = include_bytes!("../static/grid_companies.json");

/// Pictures for the illustrated power-flow diagram. Public like icon.svg (the
/// sign-in page shows the diagram) and served by both roles.
pub(crate) fn flow_image(path: &str) -> Option<&'static [u8]> {
    Some(match path {
        "/flow/battery.webp" => &include_bytes!("../static/flow/battery.webp")[..],
        "/flow/solar.webp" => &include_bytes!("../static/flow/solar.webp")[..],
        "/flow/grid.webp" => &include_bytes!("../static/flow/grid.webp")[..],
        "/flow/house.webp" => &include_bytes!("../static/flow/house.webp")[..],
        "/flow/ev_charger.webp" => &include_bytes!("../static/flow/ev_charger.webp")[..],
        _ => return None,
    })
}

/// Command handler shared by the REST API and MQTT cmd topics.
pub type CmdHandler = Arc<dyn Fn(&str, &serde_json::Value) -> Result<String, String> + Send + Sync>;

pub struct WebServer {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
    sessions: auth::Sessions,
    accounts: crate::accounts::AccountStore,
    /// The software updater (GitHub releases, with automatic rollback).
    pub updater: std::sync::Arc<crate::update::Updater>,
    started: Instant,
    on_config_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_cmd: Mutex<Option<CmdHandler>>,
    /// External car charger control, set once the driver has started it.
    ocpp: std::sync::OnceLock<Arc<crate::ev_driver::EvHub>>,
    tls: Option<Arc<rustls::ServerConfig>>,
    /// Whether the Emaldo cloud / Grid rewards UI is shown (single master
    /// switch `vendor_cloud.enabled`). Atomic so config reloads can flip it.
    emaldo_enabled: std::sync::atomic::AtomicBool,
    /// Last external-call time per rate-limit bucket (key = route/host), so the
    /// keyless upstreams (EDS, Nominatim, MET Norway, Open-Meteo) are not
    /// hammered. Their terms forbid aggressive polling.
    ext_calls: Mutex<HashMap<&'static str, Instant>>,
}

impl WebServer {
    pub fn new(
        cfg: Arc<ConfigStore>,
        telem: Arc<TelemStore>,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Arc<WebServer> {
        let accounts = crate::accounts::AccountStore::load(&cfg.dir());
        // One-time: units that ran the bridge role keep their users in the
        // shared config document; bring them into users.json (legacy hashes
        // still verify). A users.json that already exists wins.
        for (name, salt, hash, iterations) in cfg.legacy_users() {
            if let Err(e) = accounts.import_legacy(
                &name,
                crate::accounts::Access::Admin,
                &salt,
                &hash,
                iterations,
            ) {
                eprintln!("user import: {name}: {e}");
            }
        }
        Arc::new(WebServer {
            cfg: cfg.clone(),
            telem,
            sessions: auth::Sessions::default(),
            accounts,
            updater: std::sync::Arc::new(crate::update::Updater::new(
                cfg.dir(),
                env!("CARGO_PKG_VERSION"),
            )),
            started: Instant::now(),
            on_config_change: Mutex::new(None),
            on_cmd: Mutex::new(None),
            ocpp: std::sync::OnceLock::new(),
            tls,
            emaldo_enabled: std::sync::atomic::AtomicBool::new(false),
            ext_calls: Mutex::new(HashMap::new()),
        })
    }

    /// Rate-limit an external call bucket. Returns `Ok(())` and records the
    /// call when allowed, or `Err(seconds_remaining)` when too soon.
    fn allow_ext_call(&self, bucket: &'static str, min: Duration) -> Result<(), u64> {
        let mut map = self.ext_calls.lock().unwrap();
        let now = Instant::now();
        if let Some(&last) = map.get(bucket) {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < min {
                let wait = (min - elapsed).as_secs().max(1);
                return Err(wait);
            }
        }
        map.insert(bucket, now);
        Ok(())
    }

    pub fn set_on_config_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_config_change.lock().unwrap() = Some(f);
    }

    pub fn set_on_cmd(&self, f: CmdHandler) {
        *self.on_cmd.lock().unwrap() = Some(f);
    }

    pub fn start(self: &Arc<Self>, addr: &str) -> Result<(), String> {
        let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let me = self.clone();
        std::thread::Builder::new()
            .name("web".into())
            .spawn(move || loop {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        // Same boundary as the bridge role: an operator page is
                        // for the LAN, and the CELLULAR address counts as
                        // outside it.
                        let web = me.cfg.get().web.clone();
                        if web.lan_only && !crate::util::lan_allowed(&web.lan_cidrs, peer.ip()) {
                            me.telem.add_event(
                                "warn",
                                "web",
                                format!("refused {peer}: outside lan_cidrs"),
                            );
                            drop(stream);
                            continue;
                        }
                        let me = me.clone();
                        std::thread::spawn(move || me.handle_conn(stream));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn handle_conn(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_nodelay(true);
        if let Some(tls_cfg) = &self.tls {
            if let Ok(conn) = rustls::ServerConnection::new(tls_cfg.clone()) {
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                // Drive the handshake explicitly so a broken client
                // doesn't hang the reader.
                while tls_stream.conn.is_handshaking() {
                    match tls_stream.conn.complete_io(&mut tls_stream.sock) {
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
                self.serve(&mut tls_stream, true);
            }
        } else {
            self.serve(&mut stream, false);
        }
    }

    /// Plain-HTTP listener for LAN use (`web.http_listen_addr`). Always
    /// enforces the loopback/`lan_cidrs` boundary, whatever `lan_only`
    /// says: a credential-carrying page without TLS stays on the LAN.
    pub fn set_emaldo_enabled(&self, on: bool) {
        self.emaldo_enabled
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Standard ports for `http://<name>.local` / `https://<name>.local`:
    /// the UI again on 443 and a redirect-only listener on 80. Each bind
    /// failure is reported and skipped (the bridge role may own 443).
    /// Returns the messages to log.
    pub fn start_standard(self: &Arc<Self>, listen_addr: &str) -> Vec<String> {
        let mut notes = Vec::new();
        let https_ok = match self.start("0.0.0.0:443") {
            Ok(()) => {
                notes.push("web: HTTPS also on standard port 443".to_string());
                true
            }
            Err(e) => {
                notes.push(format!("web: standard HTTPS port skipped: {e}"));
                false
            }
        };
        let https_port: u16 = if https_ok {
            443
        } else {
            listen_addr
                .rsplit(':')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(4443)
        };
        match TcpListener::bind("0.0.0.0:80") {
            Err(e) => notes.push(format!(
                "web: standard HTTP port skipped: bind 0.0.0.0:80: {e}"
            )),
            Ok(listener) => {
                let me = self.clone();
                let spawned = std::thread::Builder::new()
                    .name("web-redirect".into())
                    .spawn(move || loop {
                        match listener.accept() {
                            Ok((stream, peer)) => {
                                let web = me.cfg.get().web.clone();
                                if !crate::util::lan_allowed(&web.lan_cidrs, peer.ip()) {
                                    drop(stream);
                                    continue;
                                }
                                std::thread::spawn(move || redirect_to_https(stream, https_port));
                            }
                            Err(_) => std::thread::sleep(Duration::from_millis(100)),
                        }
                    });
                match spawned {
                    Ok(_) => notes.push(format!(
                        "web: HTTP on port 80 redirects to HTTPS (port {https_port})"
                    )),
                    Err(e) => notes.push(format!("web: standard HTTP port skipped: {e}")),
                }
            }
        }
        notes
    }

    pub fn start_http(self: &Arc<Self>, addr: &str) -> Result<(), String> {
        let listener = TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        let me = self.clone();
        std::thread::Builder::new()
            .name("web-http".into())
            .spawn(move || loop {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        let web = me.cfg.get().web.clone();
                        if !crate::util::lan_allowed(&web.lan_cidrs, peer.ip()) {
                            me.telem.add_event(
                                "warn",
                                "web",
                                format!("http: refused {peer}: outside lan_cidrs"),
                            );
                            drop(stream);
                            continue;
                        }
                        let me = me.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                            let _ = stream.set_nodelay(true);
                            let mut s = stream;
                            me.serve(&mut s, false);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `secure` = the connection is TLS; it only controls the cookie's
    /// `Secure` attribute (browsers refuse Secure cookies over HTTP).
    fn serve<S: Read + Write>(&self, stream: &mut S, secure: bool) {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        // Headers
        let mut headers = HashMap::new();
        let mut content_len = 0usize;
        loop {
            let mut h = String::new();
            match reader.read_line(&mut h) {
                Ok(0) => return,
                Err(_) => return,
                Ok(_) => {}
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                if k == "content-length" {
                    content_len = v.parse().unwrap_or(0);
                }
                headers.insert(k, v);
            }
        }
        if content_len > 64 * 1024 {
            let _ = respond(
                reader.get_mut(),
                413,
                "application/json",
                br#"{"error":"too large"}"#,
            );
            return;
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        // Route on the path without its query string; keep the query for the
        // handlers that take parameters (history ranges).
        let (route, query) = match path.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (path.clone(), String::new()),
        };
        let query_of = |k: &str| -> Option<String> {
            query
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(kk, _)| *kk == k)
                .map(|(_, v)| v.replace("%3A", ":").replace("%2B", "+"))
        };

        let stream = reader.get_mut();
        // One gate for every route; each route still requires a session itself.
        if let Some(user) = self.current_user(&headers) {
            if !auth::permits(user.access, &method, &route) {
                let _ = respond_json(
                    stream,
                    403,
                    &serde_json::json!({"error": "your account can only view"}),
                );
                return;
            }
        }
        match (method.as_str(), route.as_str()) {
            ("GET", "/") | ("GET", "/index.html") => {
                let _ = respond(stream, 200, "text/html; charset=utf-8", INDEX_HTML);
            }
            // SPA sub-pages: the settings area is split into /settings/setup/
            // (the setup guide and overview), /settings/base/ (the settings
            // form), /settings/solar/ (panels, coordinates, forecast),
            // /settings/ev-charger/ (EV charger and OCPP) and
            // /settings/authentication/ (password, accounts); the shell serves
            // all of them, app.js picks the pane from the path.
            ("GET", "/settings")
            | ("GET", "/settings/")
            | ("GET", "/settings/setup")
            | ("GET", "/settings/setup/")
            | ("GET", "/settings/solar")
            | ("GET", "/settings/solar/")
            | ("GET", "/settings/ev-charger")
            | ("GET", "/settings/ev-charger/")
            | ("GET", "/settings/base")
            | ("GET", "/settings/base/")
            | ("GET", "/settings/authentication")
            | ("GET", "/settings/authentication/") => {
                let _ = respond(stream, 200, "text/html; charset=utf-8", INDEX_HTML);
            }
            ("GET", "/app.js") => {
                let _ = respond(stream, 200, "application/javascript", APP_JS.as_bytes());
            }
            ("GET", "/grid_companies.json") => {
                let _ = respond(stream, 200, "application/json", GRID_COMPANIES);
            }
            ("GET", "/manifest.webmanifest") | ("GET", "/manifest.json") => {
                let _ = respond(stream, 200, "application/manifest+json", MANIFEST);
            }
            ("GET", "/sw.js") => {
                let _ = respond(stream, 200, "text/javascript", SW_JS);
            }
            ("GET", "/icon.svg") => {
                let _ = respond(stream, 200, "image/svg+xml", ICON_SVG);
            }
            ("GET", path) if path.starts_with("/flow/") => match flow_image(path) {
                Some(img) => {
                    let _ = respond(stream, 200, "image/webp", img);
                }
                None => {
                    let _ = respond(stream, 404, "text/plain", b"not found");
                }
            },
            // Shared surface: the same paths answer in both roles so one page
            // serves either. The bridge role implements them in bridge/ui.rs.
            ("GET", "/api/v1/config") => self.api_config(stream, &headers, b"{}"),
            ("POST", "/api/v1/config") => self.api_config(stream, &headers, &body),
            ("POST", "/api/v1/boost") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.handle_boost(stream, &body);
            }
            ("GET", "/api/v1/hardware") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let report = crate::hardware::live(&self.telem.current(), self.started.elapsed());
                let _ = respond_json(stream, 200, &report);
            }
            ("GET", "/api/v1/hardware/info") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &crate::hardware::info());
            }
            ("GET", "/api/v1/role") => {
                let user = self.current_user(&headers);
                let body = serde_json::json!({
                    "role": "driver",
                    "brand": self.cfg.get().web.brand_name,
                    "flow_style": self.cfg.get().web.flow_style,
                    "flow_unit": self.cfg.get().web.flow_unit,
                    "theme": self.cfg.get().web.theme,
                    "show_savings": self.cfg.get().web.show_savings,
                    "update_check_at_login": self.cfg.get().web.update_check_at_login,
                    "setup_required": self.cfg.get().admin.password_hash.is_empty(),
                    "authed": user.is_some(),
                    "user": user.as_ref().map(|u| &u.name),
                    "access": user.as_ref().map(|u| u.access),
                    "emaldo_enabled": self.emaldo_enabled.load(std::sync::atomic::Ordering::Relaxed),
                });
                let _ = respond_json(stream, 200, &body);
            }
            ("GET", "/api/v1/emaldo") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.emaldo_status_json());
            }
            ("POST", "/api/v1/emaldo/connect") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.emaldo_connect(stream, &body);
            }
            ("POST", "/api/v1/emaldo/enable") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                match self.apply_emaldo_switch(true) {
                    Ok(v) => {
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({"ok": true, "status": v}),
                        );
                    }
                    Err((status, error)) => {
                        let _ = respond_json(
                            stream,
                            status,
                            &serde_json::json!({"ok": false, "error": error}),
                        );
                    }
                }
            }
            ("POST", "/api/v1/emaldo/disable") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                match self.apply_emaldo_switch(false) {
                    Ok(v) => {
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({"ok": true, "status": v}),
                        );
                    }
                    Err((status, error)) => {
                        let _ = respond_json(
                            stream,
                            status,
                            &serde_json::json!({"ok": false, "error": error}),
                        );
                    }
                }
            }
            ("POST", "/api/v1/login") => self.handle_login(stream, &body, secure),
            ("GET", "/api/v1/live") => {
                // No session needed, see live_api.
                match live_api::live_json(&self.cfg.get(), &self.telem.current()) {
                    Some(reply) => {
                        let _ = respond_json(stream, 200, &reply);
                    }
                    None => {
                        let _ =
                            respond(stream, 404, "application/json", br#"{"error":"not found"}"#);
                    }
                }
            }
            ("POST", "/api/v1/setup") => self.handle_setup(stream, &body),
            ("GET", "/api/v1/schedule") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let p = self.cfg.get().policy;
                let (high, low) = (p.override_high, p.override_low);
                let slots: Vec<u8> = if p.override_slots.is_empty() {
                    vec![lce_proto::cmds::SLOT_NONE; lce_proto::cmds::SLOTS_PER_DAY]
                } else {
                    p.override_slots.clone()
                };
                let labels: Vec<String> = slots
                    .iter()
                    .map(|s| lce_proto::cmds::slot_label(*s, low, high))
                    .collect();
                let body = serde_json::json!({
                    "high": high,
                    "low": low,
                    "enable": if p.override_slots.is_empty() { 0 } else { 1 },
                    "repeat": p.override_repeat,
                    "until": p.override_until,
                    "slots": slots,
                    "labels": labels,
                    "updated": null,
                    "source": "driver policy",
                    "manual": p.manual_schedule,
                    "mode": p.mode,
                    "set_by": p.override_set_by,
                    "set_at": p.override_set_at,
                    "actions": ["none", "idle", "charge-low", "charge-high", "charge-100", "discharge-low", "discharge-high"],
                });
                let _ = respond_json(stream, 200, &body);
            }
            ("POST", "/api/v1/schedule") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(_) => {
                        let _ =
                            respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                        return;
                    }
                };
                let high = req["high"].as_u64().unwrap_or(72) as u8;
                let low = req["low"].as_u64().unwrap_or(20) as u8;
                let enable = req["enable"].as_u64().unwrap_or(0) != 0;
                // One-shot by default: the table runs 24 h (every slot once),
                // then the policy loop clears it. repeat=1 keeps it daily.
                let repeat = req["repeat"]
                    .as_bool()
                    .unwrap_or_else(|| req["repeat"].as_u64().unwrap_or(0) != 0);
                if high > 100 || low > 100 || high < low {
                    let _ = respond(
                        stream,
                        400,
                        "application/json",
                        br#"{"ok":false,"error":"markers must be 0-100 with high >= low"}"#,
                    );
                    return;
                }
                // Same input shape as the bridge: raw slot bytes or named
                // actions resolved against the markers. Disabling
                // (enable=0) may omit the table entirely.
                let raw = req["slots"].as_array().cloned().unwrap_or_default();
                let slots: Vec<u8> = raw
                    .iter()
                    .map(|s| match s {
                        serde_json::Value::Number(n) => n.as_u64().unwrap_or(0x80) as u8,
                        serde_json::Value::String(t) => lce_proto::cmds::slot_action(t, low, high)
                            .unwrap_or(lce_proto::cmds::SLOT_NONE),
                        _ => lce_proto::cmds::SLOT_NONE,
                    })
                    .collect();
                if enable && slots.len() != lce_proto::cmds::SLOTS_PER_DAY {
                    let _ = respond(
                        stream,
                        400,
                        "application/json",
                        format!(
                            r#"{{"ok":false,"error":"{} slots: expected 96"}}"#,
                            slots.len()
                        )
                        .as_bytes(),
                    );
                    return;
                }
                let mut cfg = self.cfg.get();
                cfg.policy.override_high = high;
                cfg.policy.override_low = low;
                cfg.policy.override_slots = if enable { slots.clone() } else { Vec::new() };
                cfg.policy.override_repeat = repeat;
                cfg.policy.override_set_by = if enable { "web".into() } else { String::new() };
                cfg.policy.override_set_at = if enable {
                    crate::telemetry::now_unix()
                } else {
                    0
                };
                cfg.policy.override_until = if !enable || repeat {
                    0
                } else {
                    crate::telemetry::now_unix() + 24 * 3600
                };
                match self.cfg.save(&cfg) {
                    Ok(()) => {
                        self.telem.add_event(
                            "info",
                            "config",
                            format!(
                                "schedule {} ({} slots, high {high}% low {low}%, {})",
                                if enable { "written" } else { "cleared" },
                                slots.len(),
                                if repeat {
                                    "repeats daily"
                                } else {
                                    "one-shot, 24 h"
                                }
                            ),
                        );
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!(
                            {"ok": true, "result": {"slots": slots.len(), "enable": enable, "repeat": repeat}}),
                        );
                    }
                    Err(e) => {
                        let _ = respond(
                            stream,
                            500,
                            "application/json",
                            format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#).as_bytes(),
                        );
                    }
                }
            }
            ("GET", "/api/v1/ocpp") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.ocpp_api(stream, "GET", &[]);
            }
            ("POST", "/api/v1/ocpp") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.ocpp_api(stream, "POST", &body);
            }
            ("GET", "/api/v1/ev") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let st = self.telem.current();
                let _ = respond_json(stream, 200, &serde_json::json!({ "ev": st.ev }));
            }
            // [gridrewards] seam: settlement history (JSON) and CSV export.
            ("GET", "/api/v1/gridrewards/settlement") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let records =
                    crate::gridrewards::settlement::SettlementLog::new(&self.cfg.dir()).load_all();
                let sum = |f: fn(&crate::gridrewards::settlement::SettlementRecord) -> f64| -> f64 {
                    records.iter().map(f).sum()
                };
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "count": records.len(),
                        "throughput_wh": sum(|r| r.throughput_wh),
                        "capacity_revenue_eur": sum(|r| r.capacity_revenue_eur),
                        "energy_revenue_eur": sum(|r| r.energy_revenue_eur),
                        "gross_revenue_eur": sum(|r| r.gross_revenue_eur),
                        "wear_cost_eur": sum(|r| r.wear_cost_eur),
                        "net_revenue_eur": sum(|r| r.net_revenue_eur),
                        "records": records,
                    }),
                );
            }
            ("GET", "/api/v1/gridrewards/settlement.csv") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let records =
                    crate::gridrewards::settlement::SettlementLog::new(&self.cfg.dir()).load_all();
                let csv = crate::gridrewards::settlement::SettlementLog::to_csv(&records);
                let _ = respond(stream, 200, "text/csv; charset=utf-8", csv.as_bytes());
            }
            // [gridrewards] seam: read-only snapshot; changes go through
            // POST /api/v1/cmd (admin-gated like every other command).
            ("GET", "/api/v1/gridrewards") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let cfg = self.cfg.get();
                let tasks = self.cfg.gridrewards().list();
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "server_time": crate::telemetry::now_unix(),
                        "status": self.telem.current().gridrewards,
                        "config": cfg.gridrewards,
                        "tasks": tasks,
                    }),
                );
            }
            ("POST", "/api/v1/ev") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let cmd = req["cmd"].as_str().unwrap_or("");
                let cmd = match cmd {
                    "start" => "ev_start",
                    "stop" => "ev_stop",
                    "current" => "ev_set_current",
                    "mode" => "ev_mode",
                    "charge_now" => "ev_charge_now",
                    other => {
                        let _ = respond_json(
                            stream,
                            400,
                            &serde_json::json!({"error": format!("unknown ev cmd {other:?} (start|stop|current|mode|charge_now)")}),
                        );
                        return;
                    }
                };
                match self.on_cmd.lock().unwrap().clone() {
                    Some(f) => match f(cmd, &req) {
                        Ok(msg) => {
                            let _ = respond_json(
                                stream,
                                200,
                                &serde_json::json!({"ok": true, "result": msg}),
                            );
                        }
                        Err(e) => {
                            let _ = respond_json(stream, 400, &serde_json::json!({"error": e}));
                        }
                    },
                    None => {
                        let _ = respond(
                            stream,
                            409,
                            "application/json",
                            br#"{"error":"command handler not ready"}"#,
                        );
                    }
                }
            }
            ("GET", "/api/v1/status") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                // Same envelope the bridge role answers: the state under
                // `telemetry`, itself under the role tag, so one page can
                // render either.
                let mut v =
                    serde_json::to_value(self.telem.current()).unwrap_or(serde_json::json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("role".into(), serde_json::json!("driver"));
                    obj.insert(
                        "version".into(),
                        serde_json::json!(env!("CARGO_PKG_VERSION")),
                    );
                    obj.insert(
                        "uptime_s".into(),
                        serde_json::json!(self.started.elapsed().as_secs()),
                    );
                    obj.insert("devices".into(), live_api::devices_json(&self.cfg.get()));
                    obj.insert(
                        "ev_dual_warning".into(),
                        serde_json::json!(crate::ev_control::dual_charger_warning(&self.cfg.get())),
                    );
                }
                let _ = respond_json(stream, 200, &v);
            }
            ("GET", "/api/v1/stream") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.handle_sse(stream);
            }
            ("GET", "/api/v1/events") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.telem.events());
            }
            ("GET", "/api/v1/log") => {
                // Admin only: not on the viewer whitelist in auth.rs, so the
                // gate above answers a viewer 403 before this runs. Polling
                // uses `after=<seq>`; the filter rules live in `eventlog`.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let filter = crate::eventlog::Filter::from_query(&query);
                let _ = respond_json(stream, 200, &self.telem.log().query(&filter));
            }
            ("GET", p) if p.starts_with("/api/v1/prices/range") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let time_of = |k: &str| query_of(k).and_then(|v| v.parse::<i64>().ok());
                let (Some(from), Some(to)) = (time_of("from"), time_of("to")) else {
                    let _ = respond_json(
                        stream,
                        400,
                        &serde_json::json!({"error": "from and to are required"}),
                    );
                    return;
                };
                // Never ask the market for days it cannot have published.
                let horizon = crate::telemetry::now_unix() as i64 + 2 * 86_400;
                let reply = price_api::range_json(
                    &self.cfg.get(),
                    &self.history_dir(),
                    (from, to.min(horizon)),
                    crate::prices::fetch_url,
                );
                let _ = respond_json(stream, 200, &reply);
            }
            ("GET", p) if p.starts_with("/api/v1/history/range") => {
                // Older data on demand: `?from=<unix>&to=<unix>` returns the
                // raw samples in that span (bounded by the raw window) and the
                // daily roll-ups that fall in it, so the chart can show ranges
                // without the browser pulling the whole history up front.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let from: i64 = query_of("from").and_then(|v| v.parse().ok()).unwrap_or(0);
                let to: i64 = query_of("to")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(i64::MAX);
                let h = self.cfg.get().history;
                let raw_days = if h.raw_days == 0 {
                    crate::history::DEFAULT_RAW_DAYS
                } else {
                    h.raw_days
                };
                let dir = self.history_dir();
                let samples: Vec<_> = crate::history::load_window(&dir, raw_days)
                    .into_iter()
                    .filter(|s| s.t >= from && s.t <= to)
                    .collect();
                let rollups: Vec<_> = crate::history::load_rollups(&dir)
                    .into_iter()
                    .filter(|r| r.t >= from && r.t <= to)
                    .collect();
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({ "from": from, "to": to, "samples": samples, "rollups": rollups }),
                );
            }
            ("GET", "/api/v1/grid/slots") => {
                // Grid energy per settlement slot (quarter-hour), last 48 h,
                // with the buying and selling price of each slot so the page
                // can put a value on what a slot ended away from zero.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let tariff = self.cfg.get().policy.optimizer.tariff;
                let slots: Vec<_> = crate::slotnet::snapshot()
                    .into_iter()
                    .map(|s| {
                        let hour = crate::policy::local_hour(s.start);
                        serde_json::json!({
                            "start": s.start,
                            "import_wh": s.import_wh,
                            "export_wh": s.export_wh,
                            "net_wh": s.net_wh(),
                            "secs": s.secs,
                            "aim_secs": s.aim_secs,
                            "buy_eur_kwh": if s.spot != 0.0 { tariff.import_price_at(s.spot, Some(hour)) } else { 0.0 },
                            "sell_eur_kwh": if s.spot != 0.0 { tariff.export_price(s.spot) } else { 0.0 },
                        })
                    })
                    .collect();
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({ "slot_secs": crate::slotnet::SLOT_SECS, "slots": slots }),
                );
            }
            ("GET", "/api/v1/history/rollups") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let rollups = crate::history::load_rollups(&self.history_dir());
                let today = crate::history::today_totals(&self.history_dir());
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({ "rollups": rollups, "today": today }),
                );
            }
            ("GET", "/api/v1/history") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let h = self.cfg.get().history;
                let samples = crate::history::load_window(
                    &self.history_dir(),
                    if h.raw_days == 0 {
                        crate::history::DEFAULT_RAW_DAYS
                    } else {
                        h.raw_days
                    },
                );
                let _ = respond_json(stream, 200, &serde_json::json!({ "samples": samples }));
            }
            ("GET", "/api/v1/history/export") => {
                // Whole history (raw window + daily roll-up) as one JSONL
                // download, so a user can keep or upload it before/after a
                // takeover. Nothing leaves the unit unless the user asks.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let h = self.cfg.get().history;
                let body = crate::history::export_jsonl(
                    &self.history_dir(),
                    if h.raw_days == 0 {
                        crate::history::DEFAULT_RAW_DAYS
                    } else {
                        h.raw_days
                    },
                );
                let _ = respond(stream, 200, "application/x-ndjson", body.as_bytes());
            }
            ("GET", "/api/v1/backtest") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                // Replay the recorded history through no-battery / greedy / DP
                // and compare costs. Read-only; uses the current policy.
                let cfg = self.cfg.get();
                let report = crate::backtest::run_dir(&self.history_dir(), &cfg.policy);
                let res = |r: &crate::backtest::Result| {
                    serde_json::json!({
                        "name": r.name,
                        "cost_eur": r.cost_eur,
                        "cost_per_day": r.cost_per_day,
                        "import_kwh": r.import_kwh,
                        "export_kwh": r.export_kwh,
                        "throughput_kwh": r.throughput_kwh,
                        "slots": r.slots,
                    })
                };
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "no_battery": res(&report.no_battery),
                        "greedy": res(&report.greedy),
                        "dp": res(&report.dp),
                        "greedy_saving_eur": report.greedy_saving_eur,
                        "dp_saving_eur": report.dp_saving_eur,
                        "dp_vs_greedy_eur": report.dp_vs_greedy_eur,
                    }),
                );
            }
            ("GET", "/api/v1/planners") => {
                // The registered planning models (built-in + any third-party
                // feature-gated models), for the Plan-page selector.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let list: Vec<serde_json::Value> = crate::planners::registry()
                    .iter()
                    .map(|e| {
                        serde_json::json!({
                            "id": e.id,
                            "label": e.label,
                            "description": e.description(),
                            "order": e.order,
                            "settings": e.settings(),
                        })
                    })
                    .collect();
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "planners": list,
                        "recommended": self.cfg.get().web.recommended_planner,
                    }),
                );
            }
            ("POST", "/api/v1/preview") => {
                // Compute what a given model (greedy/dp) or "auto" would plan
                // for the next ~48 h, WITHOUT applying it. The Plan page uses
                // this to show the graph for the option the user is hovering /
                // has selected but not yet saved.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let planner = req["planner"].as_str().unwrap_or("greedy").to_string();
                let mode = req["mode"].as_str().unwrap_or("optimize");
                if mode != "optimize" {
                    // Auto (and the manual modes) have no price-driven plan.
                    let _ = respond_json(
                        stream,
                        200,
                        &serde_json::json!({
                            "ok": true, "plannable": false, "planner": planner, "mode": mode,
                        }),
                    );
                    return;
                }
                let cfg = self.cfg.get();
                // Planner-specific settings edited on the Plan page can be
                // previewed before they are applied. Only the selected
                // planner's map is overridden for this one preview call.
                let mut policy = cfg.policy.clone();
                if let Some(obj) = req.get("settings").and_then(|v| v.as_object()) {
                    let mut map = lce_planner_api::Settings::new();
                    for (k, v) in obj {
                        if let Ok(val) =
                            serde_json::from_value::<lce_planner_api::SettingValue>(v.clone())
                        {
                            map.insert(k.clone(), val);
                        }
                    }
                    policy
                        .optimizer
                        .planner_settings
                        .insert(planner.clone(), map);
                }
                let st = self.telem.current();
                // Learned inputs, same as the live engine (rebuilt here per
                // request; the preview is user-initiated, not per tick).
                let forecast = crate::loadforecast::from_dir_with(
                    &self.history_dir(),
                    &policy.optimizer.load_temp,
                );
                let solar_cal = crate::solarcal::learn_dir(&self.history_dir());
                let ctx = crate::policy::PlannerContext {
                    history_dir: Some(self.history_dir()),
                    site: crate::policy::site_of(&cfg.solar),
                    running_w: None,
                    balancing: crate::policy::PolicySource::balancing_windows(
                        self.cfg.as_ref(),
                        crate::telemetry::now_unix() as i64,
                    ),
                };
                let planned = crate::planners::with_preview_lock(|| {
                    crate::policy::preview_plan_with_inputs(
                        &policy,
                        &st,
                        &planner,
                        Some(&forecast),
                        Some(&solar_cal),
                        &ctx,
                    )
                });
                let plan = match planned {
                    Ok(plan) => plan,
                    Err(crate::planners::PlannerBusy) => {
                        // Another planner is running (policy tick or another
                        // preview). Never queue CPU-heavy previews on the
                        // module; tell the UI to retry if still selected.
                        let _ = respond_json(
                            stream,
                            409,
                            &serde_json::json!({
                                "ok": false, "busy": true,
                                "error": "another planner preview is running — retry shortly"
                            }),
                        );
                        return;
                    }
                };
                match plan {
                    Some(plan) => {
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({
                                "ok": true, "plannable": true, "planner": planner, "mode": mode,
                                "plan": plan,
                            }),
                        );
                    }
                    None => {
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({
                                "ok": true, "plannable": false, "planner": planner, "mode": mode,
                                "note": "no prices / PV yet",
                            }),
                        );
                    }
                }
            }
            ("POST", "/api/v1/geocode") => {
                // Address -> lat/long (Nominatim, keyless). Writes the resolved
                // coordinates into the solar config so the PV forecast uses
                // them; the user only types an address.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let query = req["address"].as_str().unwrap_or("");
                let apply = req["apply"].as_bool().unwrap_or(true);
                // Nominatim allows ~1 request/second; keep a 2 s gap.
                if let Err(wait) = self.allow_ext_call("nominatim", Duration::from_secs(2)) {
                    let _ = respond(
                        stream,
                        429,
                        "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#)
                            .as_bytes(),
                    );
                    return;
                }
                match crate::geo::geocode(query) {
                    Ok(Some(loc)) => {
                        if apply {
                            let mut cfg = self.cfg.get();
                            cfg.solar.latitude = loc.latitude;
                            cfg.solar.longitude = loc.longitude;
                            // Keep the typed address with the coordinates so
                            // the setup guide and the location fields can
                            // pre-fill themselves later.
                            cfg.solar.address = query.trim().to_string();
                            if let Err(e) = self.cfg.save(&cfg) {
                                let _ = respond(
                                    stream,
                                    500,
                                    "application/json",
                                    format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#)
                                        .as_bytes(),
                                );
                                return;
                            }
                            if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                                f();
                            }
                        }
                        self.telem.add_event(
                            "info",
                            "geo",
                            format!(
                                "geocoded {:?} -> {:.4},{:.4}",
                                query, loc.latitude, loc.longitude
                            ),
                        );
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({
                            "ok": true, "result": {
                                "latitude": loc.latitude, "longitude": loc.longitude,
                                "display_name": loc.display_name, "applied": apply,
                            }}),
                        );
                    }
                    Ok(None) => {
                        let _ = respond(
                            stream,
                            404,
                            "application/json",
                            br#"{"ok":false,"error":"no match"}"#,
                        );
                    }
                    Err(e) => {
                        let _ = respond(
                            stream,
                            502,
                            "application/json",
                            format!(r#"{{"ok":false,"error":"geocode failed: {e}"}}"#).as_bytes(),
                        );
                    }
                }
            }
            ("GET", "/api/v1/tariff/dk/owners") => {
                // The netselskab names the tariff fetch needs exactly, for a
                // pick list. One upstream request, kept for a day.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                static OWNERS: std::sync::Mutex<Option<(u64, Vec<String>)>> =
                    std::sync::Mutex::new(None);
                let now = crate::telemetry::now_unix();
                let cached = OWNERS
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|(at, _)| now < at + 86_400);
                let list = match cached {
                    Some((_, v)) => Ok(v),
                    None => {
                        if let Err(wait) = self.allow_ext_call("eds_list", Duration::from_secs(60))
                        {
                            let _ = respond(
                                stream,
                                429,
                                "application/json",
                                format!(
                                    r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#
                                )
                                .as_bytes(),
                            );
                            return;
                        }
                        let since = crate::timectl::date_string(now as i64 - 730 * 86_400, 0);
                        crate::eds::owners(&since)
                    }
                };
                match list {
                    Ok(v) => {
                        *OWNERS.lock().unwrap() = Some((now, v.clone()));
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({ "ok": true, "owners": v }),
                        );
                    }
                    Err(e) => {
                        let _ = respond_json(
                            stream,
                            502,
                            &serde_json::json!({ "ok": false, "error": e }),
                        );
                    }
                }
            }
            ("POST", "/api/v1/tariff/dk") => {
                // Fetch the DK grid tariff (Energi Data Service, keyless) for
                // a netselskab and store its hourly profile in the tariff
                // model. Rate-limited upstream: intended for a manual refresh.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let owner = req["owner"].as_str().unwrap_or("").trim().to_string();
                if owner.is_empty() {
                    let _ = respond(
                        stream,
                        400,
                        "application/json",
                        br#"{"ok":false,"error":"owner required"}"#,
                    );
                    return;
                }
                // Only meaningful for a Danish price area (DK1/DK2): the
                // Energi Data Service tariffs are DK netselskab tariffs.
                let area = self.cfg.get().prices.area;
                if !area_is_dk(&area) {
                    let _ = respond(stream, 400, "application/json",
                        format!(r#"{{"ok":false,"error":"DK tariff requires a DK price area (current: {area})"}}"#).as_bytes());
                    return;
                }
                // Energi Data Service rate-limits hard; keep a 60 s gap.
                if let Err(wait) = self.allow_ext_call("eds", Duration::from_secs(60)) {
                    let _ = respond(
                        stream,
                        429,
                        "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#)
                            .as_bytes(),
                    );
                    return;
                }
                let today = crate::timectl::date_string(
                    crate::telemetry::now_unix() as i64,
                    self.cfg.get().prices.tz_offset_now(),
                );
                match crate::eds::fetch(&owner, &today) {
                    Ok(Some(t)) => {
                        let mut cfg = self.cfg.get();
                        cfg.policy.optimizer.tariff.hourly_grid_eur = t.eur_kwh.to_vec();
                        cfg.policy.optimizer.tariff.grid_company = t.owner.clone();
                        cfg.policy.optimizer.tariff.enabled = true;
                        if let Err(e) = self.cfg.save(&cfg) {
                            let _ = respond(
                                stream,
                                500,
                                "application/json",
                                format!(r#"{{"ok":false,"error":"save failed: {e}"}}"#).as_bytes(),
                            );
                            return;
                        }
                        if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                            f();
                        }
                        self.telem.add_event(
                            "info",
                            "tariff",
                            format!(
                                "DK grid tariff for {} (code {}, valid from {}) mean {:.4} EUR/kWh",
                                t.owner,
                                t.code,
                                t.valid_from,
                                t.mean()
                            ),
                        );
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({
                            "ok": true, "result": {
                                "owner": t.owner, "code": t.code, "valid_from": t.valid_from,
                                "mean_eur_kwh": t.mean(), "hourly_eur_kwh": t.eur_kwh,
                            }}),
                        );
                    }
                    Ok(None) => {
                        let _ = respond(
                            stream,
                            404,
                            "application/json",
                            br#"{"ok":false,"error":"no tariff for that owner/date"}"#,
                        );
                    }
                    Err(e) => {
                        let _ = respond(
                            stream,
                            502,
                            "application/json",
                            format!(r#"{{"ok":false,"error":"tariff fetch failed: {e}"}}"#)
                                .as_bytes(),
                        );
                    }
                }
            }
            ("GET", "/api/v1/weather/metno") => {
                // Second weather opinion (MET Norway, keyless): air temp and
                // cloud for cross-checking the Open-Meteo PV model.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let cfg = self.cfg.get();
                // MET Norway requires identifying requests and forbids
                // aggressive polling; keep a 5 min gap.
                if let Err(wait) = self.allow_ext_call("metno", Duration::from_secs(300)) {
                    let _ = respond(
                        stream,
                        429,
                        "application/json",
                        format!(r#"{{"ok":false,"error":"rate limited","retry_after":{wait}}}"#)
                            .as_bytes(),
                    );
                    return;
                }
                match crate::metno::fetch(cfg.solar.latitude, cfg.solar.longitude) {
                    Ok(pts) => {
                        let out: Vec<serde_json::Value> = pts.iter().take(48).map(|p| serde_json::json!({
                            "time": p.time, "air_temp_c": p.air_temp_c, "cloud_pct": p.cloud_pct,
                        })).collect();
                        let _ = respond_json(stream, 200, &serde_json::json!({ "points": out }));
                    }
                    Err(e) => {
                        let _ = respond(
                            stream,
                            502,
                            "application/json",
                            format!(r#"{{"ok":false,"error":"metno failed: {e}"}}"#).as_bytes(),
                        );
                    }
                }
            }
            ("POST", "/api/v1/role") => {
                // Hand the box to the other role, the same one-command switch
                // the bridge exposes: enable the target unit (Conflicts=
                // stops the other) and let systemd do the transition.
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let target = match req["role"].as_str().unwrap_or("") {
                    "bridge" => {
                        #[cfg(feature = "bridge")]
                        {
                            "lce.service"
                        }
                        #[cfg(not(feature = "bridge"))]
                        {
                            let _ = respond(
                                stream,
                                400,
                                "application/json",
                                br#"{"error":"bridge role is not included in this driver-only build"}"#,
                            );
                            return;
                        }
                    }
                    "driver" => "lce-driver.service",
                    other => {
                        let _ = respond(
                            stream,
                            400,
                            "application/json",
                            format!(r#"{{"error":"unknown role {other}"}}"#).as_bytes(),
                        );
                        return;
                    }
                };
                let out = std::process::Command::new("systemctl")
                    .args(["enable", "--now", target])
                    .output();
                let ok = out.map(|o| o.status.success()).unwrap_or(false);
                self.telem.add_event(
                    if ok { "warn" } else { "error" },
                    "mode",
                    format!(
                        "role switch to {target}: {}",
                        if ok { "started" } else { "failed" }
                    ),
                );
                let msg = serde_json::json!({"ok": ok, "unit": target});
                let _ = respond_json(stream, 200, &msg);
                if ok {
                    std::thread::sleep(Duration::from_millis(500));
                    std::process::exit(0);
                }
            }
            ("GET", "/api/v1/broker") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.discover_broker());
            }
            ("GET", "/api/v1/day") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let _ = respond_json(stream, 200, &self.day_summary());
            }
            ("GET", "/api/v1/savings/today") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let cfg = self.cfg.get();
                if !cfg.web.show_savings {
                    let _ = respond_json(
                        stream,
                        404,
                        &serde_json::json!({"error": "web.show_savings is off"}),
                    );
                    return;
                }
                let now = crate::telemetry::now_unix() as i64;
                let from = crate::savings::local_midnight(now);
                let samples = crate::history::load_span(&self.history_dir(), from, now + 1);
                let day = crate::savings::day(
                    &samples,
                    from,
                    &cfg.policy.optimizer.tariff,
                    crate::policy::local_hour,
                );
                let _ = respond_json(
                    stream,
                    200,
                    &serde_json::json!({ "currency": cfg.prices.currency, "day": day }),
                );
            }
            ("POST", "/api/v1/walk") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                match self.on_cmd.lock().unwrap().clone() {
                    Some(f) => {
                        // The driver's cmd hook takes (cmd, args); a walk is sync, so
                        // hand it the armed command and report the acceptance.
                        match f("walk", &serde_json::Value::Null) {
                            Ok(msg) => {
                                let _ = respond_json(
                                    stream,
                                    200,
                                    &serde_json::json!({"ok": true, "result": msg}),
                                );
                            }
                            Err(e) => {
                                let _ = respond_json(stream, 400, &serde_json::json!({"error": e}));
                            }
                        }
                    }
                    None => {
                        let _ = respond(
                            stream,
                            409,
                            "application/json",
                            br#"{"error":"command handler not ready"}"#,
                        );
                    }
                }
            }
            ("POST", "/api/v1/cmd") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let cmd = req["cmd"].as_str().unwrap_or("").to_string();
                let args = req["args"].clone();
                match self.on_cmd.lock().unwrap().clone() {
                    Some(f) => match f(&cmd, &args) {
                        Ok(msg) => {
                            let _ = respond_json(
                                stream,
                                200,
                                &serde_json::json!({"ok": true, "result": msg}),
                            );
                        }
                        Err(e) => {
                            let _ = respond_json(stream, 400, &serde_json::json!({"error": e}));
                        }
                    },
                    None => {
                        let _ = respond(
                            stream,
                            409,
                            "application/json",
                            br#"{"error":"command handler not ready"}"#,
                        );
                    }
                }
            }
            ("POST", "/api/v1/password") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                self.handle_password(stream, &headers, &body);
            }
            ("POST", "/api/v1/logout") => self.handle_logout(stream, &headers, secure),
            // Hard limits and software update (both ported from Hannes
            // Westman's fork): every change re-asks for the user's password.
            (method, path)
                if path.starts_with("/api/v1/hardlimits") || path.starts_with("/api/v1/update") =>
            {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                if let Some(user) = self.current_user(&headers) {
                    self.safety_api(stream, &user.name, method, path, &body);
                }
            }
            ("POST", "/api/v1/users") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                if let Some(user) = self.current_user(&headers) {
                    self.users_api(stream, &user, "POST", &body);
                }
            }
            ("GET", "/api/v1/users") => {
                if !self.check_auth(stream, &headers) {
                    return;
                }
                if let Some(user) = self.current_user(&headers) {
                    self.users_api(stream, &user, "GET", &body);
                }
            }
            ("GET", path) if !path.starts_with("/api/") => {
                // The SPA shell: any URL that is not an API route (the static
                // files above matched first) serves the app; the client reads
                // the path itself.
                let _ = respond(stream, 200, "text/html; charset=utf-8", INDEX_HTML);
            }
            _ => {
                let _ = respond(stream, 404, "application/json", br#"{"error":"not found"}"#);
            }
        }
    }

    /// Start (`{"minutes": 60}`) or stop (`{"minutes": 0}`) a manual charge.
    fn handle_boost(&self, stream: &mut impl Write, body: &[u8]) {
        let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let Some(minutes) = request["minutes"].as_u64() else {
            let _ = respond_json(
                stream,
                400,
                &serde_json::json!({"error": "minutes is required"}),
            );
            return;
        };
        let boost = self.cfg.boost();
        let outcome = if minutes == 0 {
            boost.stop().map(|_| 0)
        } else {
            boost.start(minutes, crate::telemetry::now_unix())
        };
        match outcome {
            Ok(until) => {
                self.telem.add_event(
                    "info",
                    "boost",
                    if until > 0 {
                        format!("manual charge until {}", until)
                    } else {
                        "manual charge stopped".to_string()
                    },
                );
                let _ = respond_json(stream, 200, &serde_json::json!({"until": until}));
            }
            Err(error) => {
                let _ = respond_json(stream, 400, &serde_json::json!({"error": error}));
            }
        }
    }

    /// Where the 48-hour series lives: the role that recorded it does not
    /// matter, so both read the shared `paths.state_dir` when set.
    fn history_dir(&self) -> std::path::PathBuf {
        let sd = self.cfg.get().paths.state_dir;
        if sd.is_empty() {
            self.cfg.dir()
        } else {
            std::path::PathBuf::from(sd)
        }
    }

    fn emaldo_status_json(&self) -> serde_json::Value {
        let cfg = self.cfg.get();
        let st = crate::vendor_cloud::uac::status(&self.cfg.dir());
        let device_ready = crate::vendor_cloud::load_identity(&cfg.vendor_cloud).is_ok();
        serde_json::json!({
            "enabled": cfg.vendor_cloud.enabled,
            "connected": st.connected,
            "email": st.email,
            "expires_at": st.expires_at,
            "plan_fetch": cfg.vendor_cloud.plan_fetch,
            "metrics": cfg.vendor_cloud.metrics,
            "device_ready": device_ready,
        })
    }

    fn apply_emaldo_switch(&self, on: bool) -> Result<serde_json::Value, (u16, String)> {
        let mut cfg = self.cfg.get();
        let mut plan_fetch = false;
        if on {
            // The E2E relay, MQTT watch, metrics uplink and telemetry snapshot
            // all authenticate with the module's own cloud_token from
            // /root/config.toml (load_identity) — no user account needed.
            // Only plan_fetch (the app's plan table on dp.emaldo.com) uses
            // UAC user OAuth, so it is enabled only when an account is linked.
            let has_uac = crate::vendor_cloud::uac::has_credentials(&self.cfg.dir());
            let device_ok = crate::vendor_cloud::load_identity(&cfg.vendor_cloud).is_ok();
            if !device_ok && !has_uac {
                return Err((
                    400,
                    "No device cloud token found in /root/config.toml (or vendor_cloud identity overrides)."
                        .into(),
                ));
            }
            cfg.vendor_cloud.enabled = true;
            cfg.vendor_cloud.metrics = true;
            // Open the module's MQTT `down/cmd` session too. Plan capture stays
            // passive and vendor schedule execution stays gated by
            // `commands.control` (and `gridrewards.allow_fast_fcr` for fast FCR);
            // neither of those actuation flags is enabled here.
            cfg.vendor_cloud.mqtt_watch = true;
            cfg.vendor_cloud.plan_fetch = has_uac;
            plan_fetch = cfg.vendor_cloud.plan_fetch;
        } else {
            cfg.vendor_cloud.enabled = false;
        }
        self.cfg
            .save(&cfg)
            .map_err(|e| (500, format!("save failed: {e}")))?;
        if let Some(f) = self.on_config_change.lock().unwrap().clone() {
            f();
        }
        self.telem.add_event(
            "info",
            "vendor_cloud",
            if on {
                if plan_fetch {
                    "Emaldo cloud and Grid rewards enabled (device token + linked account)"
                } else {
                    "Emaldo cloud and Grid rewards enabled (device token)"
                }
            } else {
                "Emaldo cloud and Grid rewards disabled"
            },
        );
        Ok(self.emaldo_status_json())
    }

    fn emaldo_connect(&self, stream: &mut impl Write, body: &[u8]) {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let email = req["email"].as_str().unwrap_or("");
        let password = req["password"].as_str().unwrap_or("");
        if email.trim().is_empty() || password.is_empty() {
            let _ = respond_json(
                stream,
                400,
                &serde_json::json!({"ok": false, "error": "Emaldo email and password are required"}),
            );
            return;
        }
        let now = crate::telemetry::now_unix();
        match crate::vendor_cloud::uac::login(&self.cfg.dir(), email, password, now) {
            Ok(()) => {
                self.telem.add_event(
                    "info",
                    "vendor_cloud",
                    format!("Emaldo account connected ({})", email.trim()),
                );
                match self.apply_emaldo_switch(true) {
                    Ok(v) => {
                        let _ = respond_json(
                            stream,
                            200,
                            &serde_json::json!({"ok": true, "status": v}),
                        );
                    }
                    Err((status, error)) => {
                        let _ = respond_json(
                            stream,
                            status,
                            &serde_json::json!({"ok": false, "error": error}),
                        );
                    }
                }
            }
            Err(e) => {
                self.telem
                    .add_event("warn", "vendor_cloud", "Emaldo account sign-in failed");
                let _ = respond_json(stream, 400, &serde_json::json!({"ok": false, "error": e}));
            }
        }
    }

    /// The whole config document (secrets masked) for the settings pane, and
    /// a whole-document save when the request carries `{"config": {...}}`.
    fn api_config(&self, stream: &mut impl Write, headers: &HashMap<String, String>, body: &[u8]) {
        if !self.check_auth(stream, headers) {
            return;
        }
        let req: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        // The per-phase split changes how power is dispatched over the three
        // phases (and a wrong phase map or a swinging gain shows up at the
        // grid meter), so changing it asks for the signed-in user's password
        // again on top of the session, as with the hard limits and the
        // software update.
        if self.request_touches_phase_balance(&req) {
            match self.current_user(headers) {
                Some(user) => {
                    if let Err((status, error)) =
                        self.require_password(&user.name, req["password"].as_str().unwrap_or(""))
                    {
                        let _ =
                            respond_json(stream, status, &serde_json::json!({ "error": error }));
                        return;
                    }
                }
                None => {
                    let _ =
                        respond_json(stream, 401, &serde_json::json!({ "error": "unauthorized" }));
                    return;
                }
            }
        }
        if let Some(c) = req.get("config") {
            self.handle_config_put(stream, &serde_json::to_vec(c).unwrap_or_default());
            return;
        }
        // Dotted-key partial update, e.g. {"policy.optimizer.planner": "dp"}.
        // Lets the Plan page change one field without round-tripping the
        // whole (secret-masked) document. Keys without a dot are not config
        // paths (the password field travels here too) and are ignored.
        if let Some(obj) = req.as_object() {
            if obj.keys().any(|k| k.contains('.')) {
                let mut val = serde_json::to_value(self.cfg.get()).unwrap_or_default();
                for (k, v) in obj.iter().filter(|(k, _)| k.contains('.')) {
                    set_dotted(&mut val, k, v.clone());
                }
                self.handle_config_put(stream, &serde_json::to_vec(&val).unwrap_or_default());
                return;
            }
        }
        let masked = config::Store::masked(&self.cfg.get());
        let _ = respond_json(stream, 200, &masked);
    }

    /// True when a config request would change `policy.phase_balance` —
    /// either a dotted-key patch into that group or a whole document whose
    /// split differs from the one stored (a stale page trying to revert it).
    /// See the password gate in `api_config`.
    fn request_touches_phase_balance(&self, req: &serde_json::Value) -> bool {
        if let Some(c) = req.get("config") {
            let current =
                serde_json::to_value(self.cfg.get().policy.phase_balance).unwrap_or_default();
            return c["policy"]["phase_balance"] != current;
        }
        req.as_object()
            .is_some_and(|o| o.keys().any(|k| k.starts_with("policy.phase_balance.")))
    }

    /// Returns true when the request may proceed; otherwise writes the
    /// error response and returns false.
    fn check_auth(&self, stream: &mut impl Write, headers: &HashMap<String, String>) -> bool {
        if self.cfg.get().admin.password_hash.is_empty() {
            let _ = respond(
                stream,
                200,
                "application/json",
                br#"{"setup_required":true}"#,
            );
            return false;
        }
        if self.current_user(headers).is_none() {
            let _ = respond(
                stream,
                401,
                "application/json",
                br#"{"error":"unauthorized"}"#,
            );
            return false;
        }
        true
    }

    fn handle_setup(&self, stream: &mut impl Write, body: &[u8]) {
        if !self.cfg.get().admin.password_hash.is_empty() {
            let _ = respond(
                stream,
                403,
                "application/json",
                br#"{"error":"setup already completed"}"#,
            );
            return;
        }
        let req: serde_json::Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                let _ = respond(stream, 400, "application/json", br#"{"error":"bad json"}"#);
                return;
            }
        };
        let pw = req["password"].as_str().unwrap_or("");
        if pw.len() < 8 {
            let _ = respond(
                stream,
                400,
                "application/json",
                br#"{"error":"password required (min 8 chars)"}"#,
            );
            return;
        }
        let mut cfg = self.cfg.get();
        let salt = util::new_salt();
        cfg.admin.password_salt = salt.clone();
        cfg.admin.password_hash = util::hash_password(pw, &salt);
        if let Some(v) = req["broker_url"].as_str() {
            cfg.mqtt.broker_url = v.to_string();
        }
        if let Some(v) = req["username"].as_str() {
            cfg.mqtt.username = v.to_string();
        }
        if let Some(v) = req["mqtt_password"].as_str() {
            cfg.mqtt.password = v.to_string();
        }
        if let Some(v) = req["device_name"].as_str() {
            cfg.device.name = v.to_string();
        }
        match self.cfg.save(&cfg) {
            Ok(()) => {
                self.telem.add_event("info", "config", "setup completed");
                if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                    f();
                }
                let _ = respond(stream, 200, "application/json", br#"{"ok":true}"#);
            }
            Err(e) => {
                let _ = respond(
                    stream,
                    500,
                    "application/json",
                    format!(r#"{{"error":"save failed: {e}"}}"#).as_bytes(),
                );
            }
        }
    }

    /// Compact read-only daily summary (REST API / HA consumers): current
    /// power flows, SOC, prices, PV forecast, grid energy counters.
    fn day_summary(&self) -> serde_json::Value {
        let st = self.telem.current();
        let planner = self.cfg.get().policy.optimizer.planner;
        // Current-quarter-hour price (EUR/kWh) and next few.
        let now = crate::telemetry::now_unix() as i64;
        let cur_price = st
            .prices
            .next_slots
            .iter()
            .rfind(|s| (s.start as i64) <= now + 900)
            .map(|s| s.eur_kwh);
        serde_json::json!({
            "timestamp": now,
            "soc_percent": st.battery.soc_percent,
            "battery_power_w": st.battery.power_w,     // + charge / - discharge
            "grid_power_w": st.grid.net_w,             // + import / - export
            "pv_power_w": st.pv.power_w,
            "load_power_w": st.load.net_w,
            "grid_import_today_kwh": st.meter.import_kwh,
            "grid_export_today_kwh": st.meter.export_kwh,
            "price_now_eur_kwh": cur_price,
            "price_today_mean_eur_kwh": st.prices.today_mean_eur_mwh.map(|v| v / 1000.0),
            "pv_forecast_today_kwh": st.solar.today_kwh,
            "optimizer": {
                "mode": st.policy.mode,
                "setpoint_w": st.policy.setpoint_w,
                "intent": format!("{:?}", st.policy.plan.now_intent).to_lowercase(),
                "planner": planner,
            },
            "batteries": st.can.batteries.iter().map(|b| serde_json::json!({
                "cabinet": b.cabinet, "position": b.position,
                "soc_percent": b.soc_percent, "voltage_mv": b.voltage_mv,
                "current_ma": b.current_ma, "temp_min_c": b.temp_min_c, "temp_max_c": b.temp_max_c,
            })).collect::<Vec<_>>(),
        })
    }

    /// Best-effort MQTT broker discovery: probe common local hostnames/ports.
    /// Returns a suggested broker_url (empty if nothing found). Blocking is
    /// bounded to ~1 s total so the API stays responsive.
    fn discover_broker(&self) -> serde_json::Value {
        use std::net::{TcpStream, ToSocketAddrs};
        let candidates = [
            "127.0.0.1:1883",
            "192.0.2.1:1883",
            "homeassistant.local:1883",
            "mqtt.local:1883",
            "mosquitto.local:1883",
            "core-mosquitto.local:1883",
            "localhost:8883",
        ];
        for cand in candidates {
            if let Ok(mut addrs) = cand.to_socket_addrs() {
                if let Some(a) = addrs.next() {
                    if TcpStream::connect_timeout(&a, std::time::Duration::from_millis(200)).is_ok()
                    {
                        let scheme = if cand.ends_with(":8883") {
                            "mqtts"
                        } else {
                            "mqtt"
                        };
                        return serde_json::json!({
                            "found": true,
                            "broker_url": format!("{scheme}://{cand}"),
                            "candidate": cand,
                        });
                    }
                }
            }
        }
        serde_json::json!({ "found": false, "broker_url": "", "suggested": "mqtt://192.0.2.1:1883" })
    }

    fn handle_config_put(&self, stream: &mut impl Write, body: &[u8]) {
        let mut in_cfg: config::Config = match serde_json::from_slice(body) {
            Ok(c) => c,
            Err(e) => {
                let _ = respond(
                    stream,
                    400,
                    "application/json",
                    format!(r#"{{"error":"bad json: {e}"}}"#).as_bytes(),
                );
                return;
            }
        };
        self.cfg.merge_secrets(&mut in_cfg);
        // Enabling the single Emaldo cloud / Grid rewards switch works on the
        // battery's own device token (/root/config.toml) or with a linked UAC
        // account; only the optional app plan-table pull needs UAC.
        if in_cfg.vendor_cloud.enabled && !self.cfg.get().vendor_cloud.enabled {
            let device_ok = crate::vendor_cloud::load_identity(&in_cfg.vendor_cloud).is_ok();
            let has_uac = crate::vendor_cloud::uac::has_credentials(&self.cfg.dir());
            if !device_ok && !has_uac {
                let _ = respond_json(
                    stream,
                    400,
                    &serde_json::json!({
                        "error": "No device cloud token in /root/config.toml and no Emaldo account connected."
                    }),
                );
                return;
            }
        }
        // The fuse guard protects the installation: out-of-range values are
        // rejected, not silently widened, so a broken client cannot raise
        // the limit unnoticed.
        if !in_cfg.policy.fuse_guard.valid() {
            let _ = respond(
                stream,
                400,
                "application/json",
                format!(
                    r#"{{"error":"invalid policy.fuse_guard: main_fuse_a must be within {:?} and limit_percent within {:?}"}}"#,
                    crate::config::MAIN_FUSE_A_RANGE,
                    crate::config::FUSE_LIMIT_PERCENT_RANGE
                )
                .as_bytes(),
            );
            return;
        }
        // Refuse rather than silently cap, so the user sees what happened.
        if !in_cfg.policy.power_limits_valid() {
            let error = format!(
                r#"{{"error":"max charge and discharge must be 0..{} W"}}"#,
                config::MAX_BATTERY_POWER_W
            );
            let _ = respond(stream, 400, "application/json", error.as_bytes());
            return;
        }
        if let Some(why) = self
            .cfg
            .limits()
            .current()
            .new_violation(&self.cfg.get().policy, &in_cfg.policy)
        {
            let _ = respond_json(stream, 400, &serde_json::json!({"error": why}));
            return;
        }
        if !in_cfg.external_pv.valid() {
            let _ = respond(
                stream,
                400,
                "application/json",
                br#"{"error":"invalid external_pv: host too long or bad characters, port must be > 0, unit_id 1..=247"}"#,
            );
            return;
        }
        // A non-finite or out-of-range tariff would poison every computed
        // price and the plan built on them: refuse like the fuse guard above
        // instead of clamping silently.
        if let Some(why) = in_cfg.policy.optimizer.tariff.validation_error() {
            let _ = respond_json(
                stream,
                400,
                &serde_json::json!({"error": format!("invalid policy.optimizer.tariff: {why}")}),
            );
            return;
        }
        // A DK grid-tariff overlay only makes sense for a DK price area; clear
        // it when the area changes away from DK so it is never misapplied.
        let new_dk = area_is_dk(&in_cfg.prices.area);
        let old_dk = area_is_dk(&self.cfg.get().prices.area);
        if old_dk && !new_dk && !in_cfg.policy.optimizer.tariff.hourly_grid_eur.is_empty() {
            in_cfg.policy.optimizer.tariff.hourly_grid_eur.clear();
            self.telem.add_event(
                "info",
                "tariff",
                "price area left DK — cleared the DK hourly grid-tariff overlay",
            );
        }
        match self.cfg.save(&in_cfg) {
            Ok(()) => {
                self.telem
                    .add_event("info", "config", "configuration updated");
                if let Some(f) = self.on_config_change.lock().unwrap().clone() {
                    f();
                }
                let masked = config::Store::masked(&in_cfg);
                let _ = respond_json(stream, 200, &masked);
            }
            Err(e) => {
                let _ = respond(
                    stream,
                    500,
                    "application/json",
                    format!(r#"{{"error":"save failed: {e}"}}"#).as_bytes(),
                );
            }
        }
    }

    /// Server-sent events of state updates; a comment ping every 15 s
    /// detects dead clients.
    fn handle_sse(&self, stream: &mut impl Write) {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let rx = self.telem.subscribe();
        let mut last_ping = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(st) => {
                    // `kind` lets the page route the frame: a bare state is
                    // not a vendor status snapshot.
                    let mut v = serde_json::to_value(&st).unwrap_or(serde_json::json!({}));
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("kind".into(), serde_json::json!("state"));
                        obj.insert("role".into(), serde_json::json!("driver"));
                    }
                    if let Ok(b) = serde_json::to_vec(&v) {
                        let mut frame = b"data: ".to_vec();
                        frame.extend_from_slice(&b);
                        frame.extend_from_slice(b"\n\n");
                        if stream.write_all(&frame).is_err() {
                            return;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if last_ping.elapsed() > Duration::from_secs(15) {
                        if stream.write_all(b": ping\n\n").is_err() {
                            return;
                        }
                        last_ping = Instant::now();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// True when a Nordpool price area is Danish (DK1/DK2), for which the Energi
/// Data Service grid-tariff feed applies.
fn area_is_dk(area: &str) -> bool {
    area.trim().to_ascii_uppercase().starts_with("DK")
}

/// Set `path` (dot-separated, e.g. "policy.optimizer.planner") in a JSON
/// object to `v`, creating intermediate objects as needed.
fn set_dotted(root: &mut serde_json::Value, path: &str, v: serde_json::Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        if !cur.is_object() {
            *cur = serde_json::json!({});
        }
        let map = cur.as_object_mut().unwrap();
        if last {
            map.insert((*part).to_string(), v);
            return;
        }
        cur = map
            .entry((*part).to_string())
            .or_insert(serde_json::json!({}));
    }
}

fn respond(stream: &mut impl Write, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let status = match code {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    // no-cache: the UI is tiny and served from the box itself; a stale
    // cached app.js surviving a firmware upgrade is worse than a refetch.
    let head = format!(
        "HTTP/1.1 {code} {status}\r\nContent-Type: {ctype}\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// Where a plain-HTTP request for `host` + `path` should go. `None` when the
/// Host header is missing or holds anything but a plain host name or address
/// (it ends up in a Location header, so no header injection).
fn https_location(host_header: &str, path: &str, https_port: u16) -> Option<String> {
    let host_header = host_header.trim();
    let host = if let Some(rest) = host_header.strip_prefix('[') {
        let end = rest.find(']')?;
        format!("[{}]", &rest[..end])
    } else {
        host_header.split(':').next()?.to_string()
    };
    let name = host.trim_start_matches('[').trim_end_matches(']');
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
    {
        return None;
    }
    if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    let port = if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    };
    Some(format!("https://{host}{port}{path}"))
}

fn redirect_to_https(stream: TcpStream, https_port: u16) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut host = String::new();
    for _ in 0..64 {
        let mut h = String::new();
        match reader.read_line(&mut h) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("host") {
                host = v.trim().to_string();
            }
        }
    }
    let out = reader.get_mut();
    match https_location(&host, &path, https_port) {
        Some(loc) => {
            let head = format!(
                "HTTP/1.1 308 Permanent Redirect\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = out.write_all(head.as_bytes());
        }
        None => {
            let _ = respond(out, 400, "text/plain", b"Bad request: use https://");
        }
    }
}

fn respond_json(
    stream: &mut impl Write,
    code: u16,
    v: &impl serde::Serialize,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    respond(stream, code, "application/json", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_redirect_targets() {
        assert_eq!(
            https_location("remaldo.local", "/", 443).as_deref(),
            Some("https://remaldo.local/")
        );
        assert_eq!(
            https_location("remaldo.local:80", "/a?b=1", 443).as_deref(),
            Some("https://remaldo.local/a?b=1")
        );
        assert_eq!(
            https_location("192.168.74.192", "/", 4443).as_deref(),
            Some("https://192.168.74.192:4443/")
        );
        assert_eq!(
            https_location("[fe80::1]:80", "/", 443).as_deref(),
            Some("https://[fe80::1]/")
        );
        assert_eq!(https_location("", "/", 443), None);
        assert_eq!(https_location("evil.com\r\nX: y", "/", 443), None);
        assert_eq!(https_location("a.local", "//x y", 443), None);
        assert_eq!(https_location("a.local", "x", 443), None);
    }

    #[test]
    fn dk_price_area_detection() {
        assert!(area_is_dk("DK1"));
        assert!(area_is_dk("dk2"));
        assert!(area_is_dk(" DK1 "));
        assert!(!area_is_dk("SE4"));
        assert!(!area_is_dk("FI"));
        assert!(!area_is_dk("NO1"));
        assert!(!area_is_dk(""));
    }

    #[test]
    fn flow_images_are_webp_and_unknown_names_are_refused() {
        for name in ["battery", "solar", "grid", "house", "ev_charger"] {
            let img = flow_image(&format!("/flow/{name}.webp")).expect(name);
            assert_eq!(&img[0..4], b"RIFF", "{name}");
            assert_eq!(&img[8..12], b"WEBP", "{name}");
        }
        assert!(flow_image("/flow/../config.toml").is_none());
        assert!(flow_image("/flow/sun.webp").is_none());
        assert!(flow_image("/icon.svg").is_none());
    }
}
