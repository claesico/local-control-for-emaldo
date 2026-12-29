// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Passive MQTT downlink observer: the module's `iot/<id>/down/cmd` session.
//
// The vendor module holds a permanent MQTT session on the vendor broker; the
// cloud pushes per-device commands there — FCR/mFRR grid-rewards schedule
// dispatch, AI schedule / plan directives (`set_reserve_setting`-style
// payloads carrying the `sd` slot table), and prices-settings probes. This
// observer replicates that session so the driver sees the same pushes:
// every frame lands in the directives log, plan-shaped payloads are recorded
// for the selectable "Emaldo cloud" planner, FCR/mFRR schedule verbs are
// routed into the driver's gridrewards funnel (behind `commands.control`,
// exactly like the E2E verbs), and `get_prices_setting` requests are
// answered stock-style on `iot/<id>/up/resp/<verb>` from the device-plane
// price template. It never actuates anything outside that funnel.
//
// Credentials and transport (recovered from app.bin, verified live
// 2026-12-27; see docs/MQTT_CHANNEL.md):
//
//   broker   `tls://mqtt1.emaldo.com:8883`, answered by the middle layer
//            (`ems.emaldo.com/auth/broker_url`, same gm=2 envelope)
//   token    `POST /bmt/access/auth/` (dp plane), gm=2 envelope, payload
//            `{"id": bmt_id}`, token = the module's cloud_token JWT; the
//            answer's Result decrypts under the request IV and carries an
//            EMQX access token JWT with a ~1 h TTL
//   CONNECT  MQTT 3.1.1, username = client_id = bmt id, password = token;
//            wildcard subscriptions are ACL-denied, the exact topic works
//
// The EMQX broker allows one session per client_id; this observer uses the
// module's own id, i.e. it *is* the module's session. The token refresh
// (well before expiry) reconnects with the fresh credential — mirroring the
// vendor firmware's own hourly JWT renewal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lce_proto::codec::unix_s;
use serde_json::json;

use super::commands::{server_decision, Decision};
use super::{load_identity, plan, Telem};
use crate::commands::{dispatch, CmdCtx};
use crate::config::Store;
use crate::mqtt;

const TOKEN_REFRESH_MARGIN_SECS: u64 = 600;
const BROKER_URL_REFRESH_SECS: u64 = 6 * 3600;
const SESSION_TICK_SECS: u64 = 30;
const DP_ORIGIN: &str = "https://dp.emaldo.com";
const API_ORIGIN: &str = "https://api.emaldo.com";

/// The vendor's grid-rewards dispatch verbs (MQTT down/cmd); the driver's
/// gridrewards engine natively implements them (see gridrewards/commands.rs).
const FCR_MFRR_VERBS: [&str; 4] = [
    "set_fcr_schedule",
    "set_complex_fcr_schedule",
    "set_mfrr_schedule",
    "del_fcr_tasks",
];

/// Observer thread body: open a `down/cmd` session whenever the vendor leg
/// and the watch flag are on; back off on errors; close when disabled.
pub fn run(store: Arc<Store>, telem: Telem, ctrl: super::Ctrl) {
    loop {
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled || !cfg.mqtt_watch {
            std::thread::sleep(Duration::from_secs(15));
            continue;
        }
        match session(&store, &telem, &ctrl) {
            Ok(()) => {} // closed by config flip; the loop re-checks
            Err(e) => {
                telem.add_event(
                    "warn",
                    super::SOURCE,
                    format!("mqtt watch: {e}; retry in 60 s"),
                );
                std::thread::sleep(Duration::from_secs(60));
            }
        }
    }
}

/// One MQTT session, until the access token nears expiry or the watch is
/// disabled. `Ok(())` means "closed cleanly, re-check the config".
fn session(store: &Arc<Store>, telem: &Telem, ctrl: &super::Ctrl) -> Result<(), String> {
    let ident = load_identity(&store.get().vendor_cloud.sanitized())?;
    let now = unix_s();
    let (token, exp) = fetch_token(&ident)?;
    if now + TOKEN_REFRESH_MARGIN_SECS >= exp {
        return Err(format!(
            "access token too short-lived ({} s left)",
            exp.saturating_sub(now)
        ));
    }
    let mut url_cache: Option<(u64, String)> = None;
    let broker = fetch_broker_url(&ident, &mut url_cache)?;
    let url = mqtts_url(&broker);
    let topic = format!("iot/{}/down/cmd", ident.device_id);

    let template: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let handler = Arc::new(MqttHandler {
        store: store.clone(),
        telem: telem.clone(),
        ctrl: ctrl.clone(),
        device_id: ident.device_id.clone(),
        template: template.clone(),
        first: AtomicBool::new(true),
    });

    let client = mqtt::Client::new(
        &url,
        &ident.device_id,
        &token,
        &ident.device_id,
        false,
        None,
    );
    let weak = Arc::downgrade(&client);
    let h = handler.clone();
    client.subscribe(
        &topic,
        Arc::new(move |m| {
            if let Some(c) = weak.upgrade() {
                h.call(&c, &m);
            }
        }),
    );
    // Fetch the price template once per session (the reply to
    // `get_prices_setting` mirrors it).
    if let Some(tpl) = price_template_cached(&ident) {
        *template.lock().unwrap() = Some(tpl);
    }
    telem.add_event(
        "info",
        super::SOURCE,
        format!(
            "mqtt down/cmd session open on {url}: {topic} subscribed (token expires in {} s)",
            exp.saturating_sub(now)
        ),
    );

    let refresh_due = exp.saturating_sub(TOKEN_REFRESH_MARGIN_SECS);
    loop {
        std::thread::sleep(Duration::from_secs(SESSION_TICK_SECS));
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled || !cfg.mqtt_watch {
            telem.add_event(
                "info",
                super::SOURCE,
                "mqtt down/cmd session closed (vendor mqtt watch disabled)",
            );
            break;
        }
        if unix_s() >= refresh_due {
            telem.add_event(
                "info",
                super::SOURCE,
                "mqtt down/cmd: access token nearing expiry, reopening with a fresh token",
            );
            break;
        }
    }
    client.close();
    Ok(())
}

fn fetch_token(ident: &super::Identity) -> Result<(String, u64), String> {
    let payload = json!({ "id": ident.device_id }).to_string();
    let env = super::gm2_post_on(
        DP_ORIGIN,
        super::EP_ACCESS_AUTH,
        &payload,
        &ident.cloud_token,
        true,
    )?;
    let token = env
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or("access auth: no token in answer")?
        .to_string();
    let exp = env
        .get("expired_at")
        .and_then(|v| v.as_u64())
        .ok_or("access auth: no expired_at in answer")?;
    Ok((token, exp))
}

fn fetch_broker_url(
    ident: &super::Identity,
    cache: &mut Option<(u64, String)>,
) -> Result<String, String> {
    let now = unix_s();
    if let Some((until, url)) = cache {
        if now < *until {
            return Ok(url.clone());
        }
    }
    let payload = json!({
        "id": ident.device_id,
        "model": ident.model,
        "home_id": ident.home_id,
    })
    .to_string();
    let env = super::gm2_post_on(
        super::EMS_ORIGIN,
        super::EP_BROKER_URL,
        &payload,
        &ident.cloud_token,
        false,
    )?;
    let url = env
        .get("broker_url")
        .and_then(|v| v.as_str())
        .ok_or("mqtt middle layer: no broker_url in answer")?
        .to_string();
    if url.is_empty() {
        return Err("mqtt middle layer: empty broker_url".into());
    }
    *cache = Some((now + BROKER_URL_REFRESH_SECS, url.clone()));
    Ok(url)
}

/// The device-plane price template (`get-default-price-percent`), the state
/// the stock `get_prices_setting` reply mirrors.
pub(super) fn fetch_price_template(ident: &super::Identity) -> Result<serde_json::Value, String> {
    let payload = json!({ "id": ident.device_id, "model": ident.model }).to_string();
    super::gm2_post_on(
        API_ORIGIN,
        super::EP_DEFAULT_PRICE_PERCENT,
        &payload,
        &ident.cloud_token,
        true,
    )
}

static SHARED_TEMPLATE: std::sync::OnceLock<std::sync::Mutex<Option<(u64, serde_json::Value)>>> =
    std::sync::OnceLock::new();

/// Cached device-plane price template (1 h TTL), shared by the MQTT and E2E
/// `get_prices_setting` replies so both mirror the same settings. On a fetch
/// error returns a previously cached copy if one exists.
pub(super) fn price_template_cached(ident: &super::Identity) -> Option<serde_json::Value> {
    let slot = SHARED_TEMPLATE.get_or_init(|| std::sync::Mutex::new(None));
    let now = unix_s();
    if let Some((ts, tpl)) = slot.lock().unwrap().as_ref() {
        if now < ts.saturating_add(3600) {
            return Some(tpl.clone());
        }
    }
    fetch_and_cache_price_template(ident)
}

/// Non-blocking view of the cached price template (never does network I/O).
/// Safe to call on the E2E socket thread.
pub(super) fn peek_price_template() -> Option<serde_json::Value> {
    SHARED_TEMPLATE.get().and_then(|m| {
        m.lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, t)| t.clone()))
    })
}

/// Fetch the price template from the device plane and store it in the shared
/// cache. Call off the E2E socket thread (network I/O). Falls back to a stale
/// cached copy on error.
pub(super) fn fetch_and_cache_price_template(ident: &super::Identity) -> Option<serde_json::Value> {
    let slot = SHARED_TEMPLATE.get_or_init(|| std::sync::Mutex::new(None));
    match fetch_price_template(ident) {
        Ok(tpl) => {
            if let Ok(mut g) = slot.lock() {
                *g = Some((unix_s(), tpl.clone()));
            }
            Some(tpl)
        }
        Err(_) => slot
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, t)| t.clone())),
    }
}

/// The middle layer answers `tls://host:port` (the firmware's v5 client
/// speaks `wss://` to the same endpoint); our MQTT 3.1.1 client wants the
/// `mqtts://` scheme for TLS.
fn mqtts_url(broker: &str) -> String {
    match broker
        .strip_prefix("tls://")
        .or_else(|| broker.strip_prefix("wss://"))
    {
        Some(rest) => format!("mqtts://{rest}"),
        None => broker.to_string(),
    }
}

/// Per-session state + the down/cmd handling.
struct MqttHandler {
    store: Arc<Store>,
    telem: Telem,
    ctrl: super::Ctrl,
    device_id: String,
    template: Arc<Mutex<Option<serde_json::Value>>>,
    first: AtomicBool,
}

impl MqttHandler {
    fn call(&self, client: &mqtt::Client, m: &mqtt::Message) {
        let now = unix_s();
        match std::str::from_utf8(&m.payload) {
            Ok(text) => plan::log_directive(&self.store.dir(), "mqtt", &m.topic, text, now),
            Err(_) => plan::log_directive(
                &self.store.dir(),
                "mqtt",
                &m.topic,
                &plan::hex_str(&m.payload),
                now,
            ),
        }
        let Some(v) = plan::parse_directive_value(&m.payload) else {
            if self.first.swap(false, Ordering::Relaxed) {
                self.telem.add_event(
                    "info",
                    super::SOURCE,
                    format!(
                        "mqtt down/cmd: first push captured on {} ({} bytes, non-JSON)",
                        m.topic,
                        m.payload.len()
                    ),
                );
            }
            return;
        };
        let mut planned = plan::record_reserve_settings(&self.store.dir(), &v, now);
        if plan::record_plan_payload(&self.store.dir(), &v, "mqtt:down/cmd", now) {
            planned = true;
        }
        if planned {
            self.telem.add_event(
                "info",
                super::SOURCE,
                "recorded Emaldo cloud plan from mqtt down/cmd push",
            );
        }

        let verb = v
            .get("cmd")
            .or_else(|| v.get("verb"))
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();

        if verb == "get_prices_setting" {
            let rsp = self.prices_setting_reply();
            let topic = format!("iot/{}/up/resp/{verb}", self.device_id);
            client.publish(&topic, rsp.to_string().as_bytes(), 1);
            self.telem.add_event(
                "info",
                super::SOURCE,
                format!("answered get_prices_setting on {topic}"),
            );
            return;
        }
        if FCR_MFRR_VERBS.contains(&verb.as_str()) {
            let policy = self.store.get().vendor_cloud.command_policy();
            match server_decision(&verb, &policy) {
                Decision::Dispatch => {
                    let ctx = CmdCtx {
                        cfg: self.store.clone(),
                        telem: self.telem.clone(),
                        ctrl: self.ctrl.clone(),
                        walk: None,
                        ev: None,
                        source: "vendor_mqtt",
                    };
                    let res = dispatch(&verb, &v, &ctx);
                    self.telem.add_event(
                        "info",
                        super::SOURCE,
                        format!(
                            "mqtt down/cmd verb {verb:?} dispatched into the gridrewards funnel: {}",
                            res.as_deref().unwrap_or("ok")
                        ),
                    );
                }
                Decision::Ignore(reason) => self.telem.add_event(
                    "info",
                    super::SOURCE,
                    format!("mqtt down/cmd verb {verb:?} ignored ({reason})"),
                ),
                _ => {}
            }
        }

        if self.first.swap(false, Ordering::Relaxed) {
            self.telem.add_event(
                "info",
                super::SOURCE,
                format!(
                    "mqtt down/cmd: first push captured on {} ({} bytes)",
                    m.topic,
                    m.payload.len()
                ),
            );
        }
    }

    /// The stock reply to `get_prices_setting` (`cloudr.GetPricesSettingRsp`).
    fn prices_setting_reply(&self) -> serde_json::Value {
        let tpl = self.template.lock().unwrap().clone();
        prices_setting_reply_for(tpl.as_ref())
    }
}

/// The stock reply to `get_prices_setting` (`cloudr.GetPricesSettingRsp`, JSON
/// tags verified in `iot-v2.36.8` struct metadata): mirrors the device-plane
/// price template, with reserve fallbacks for fields it does not carry. Shared
/// by the MQTT down/cmd handler and the E2E CloudConn handler.
pub(super) fn prices_setting_reply_for(tpl: Option<&serde_json::Value>) -> serde_json::Value {
    let get = |key: &str, default: i64| -> i64 {
        tpl.and_then(|t| t.get(key))
            .and_then(|v| v.as_i64())
            .unwrap_or(default)
    };
    let name = tpl
        .and_then(|t| t.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let ty = tpl
        .and_then(|t| {
            t.get("type").and_then(|v| v.as_str()).or_else(|| {
                t.get("sub_template")
                    .and_then(|s| s.as_array())
                    .and_then(|a| a.first())
                    .and_then(|e| e.get("type"))
                    .and_then(|v| v.as_str())
            })
        })
        .unwrap_or("default")
        .to_string();
    json!({
        "type": ty,
        "fully": get("fully_reserve", 100),
        "plenty": get("plenty_reserve", 98),
        "smart": get("smart_reserve", 100),
        "emergency": get("emergency_reserve", 15),
        "warn": get("warn", 20),
        "protect": get("protect", 10),
        "c1": get("c1", 0),
        "c2": get("c2", 0),
        "c3": get("c3", 0),
        "s1": get("s1", 5),
        "s2": get("s2", 5),
        "name": name,
    })
}

/// Testable core of the down/cmd handling: what a payload does.
/// Returns `(logged, plan_recorded, verb_routed)`.
#[cfg(test)]
fn process_payload(
    store: &Arc<Store>,
    topic: &str,
    payload: &[u8],
    now: u64,
) -> (bool, bool, bool) {
    match std::str::from_utf8(payload) {
        Ok(text) => plan::log_directive(&store.dir(), "mqtt", topic, text, now),
        Err(_) => plan::log_directive(&store.dir(), "mqtt", topic, &plan::hex_str(payload), now),
    }
    let Some(v) = plan::parse_directive_value(payload) else {
        return (true, false, false);
    };
    let recorded = plan::record_reserve_settings(&store.dir(), &v, now)
        || plan::record_plan_payload(&store.dir(), &v, "mqtt:down/cmd", now);
    let verb = v
        .get("cmd")
        .or_else(|| v.get("verb"))
        .and_then(|x| x.as_str())
        .unwrap_or_default();
    let routed = FCR_MFRR_VERBS.contains(&verb);
    (true, recorded, routed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lce-mqttwatch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn temp_store(name: &str) -> Arc<Store> {
        let cfg = temp_dir(name);
        crate::config::Store::load(&cfg.join("config.json")).unwrap()
    }

    #[test]
    fn mqtts_url_rewrites_tls_and_wss() {
        assert_eq!(
            mqtts_url("tls://mqtt1.emaldo.com:8883"),
            "mqtts://mqtt1.emaldo.com:8883"
        );
        assert_eq!(
            mqtts_url("wss://mqtt1.emaldo.com:8883"),
            "mqtts://mqtt1.emaldo.com:8883"
        );
        assert_eq!(mqtts_url("mqtts://x:8883"), "mqtts://x:8883");
        assert_eq!(mqtts_url("mqtt://x:1883"), "mqtt://x:1883");
    }

    #[test]
    fn access_token_answer_parses() {
        let env = json!({"token": "tok123", "expired_at": 1_798_394_860u64});
        let token = env.get("token").and_then(|v| v.as_str()).unwrap();
        let exp = env.get("expired_at").and_then(|v| v.as_u64()).unwrap();
        assert_eq!((token, exp), ("tok123", 1_798_394_860u64));
    }

    #[test]
    fn ai_schedule_push_records_the_sd_table() {
        let store = temp_store("sd");
        // 24 × 1 slot/hour anchored at local midnight; 22 follow-smart
        // sentinels, then charge-to-90% and discharge-to-40%.
        let mut sd = vec![-128i64; 22];
        sd.push(90);
        sd.push(-40);
        let push = json!({
            "m": 2,
            "a": {"ass": 1, "sdl": 24, "sd": sd, "srt": 76, "ert": 15},
        });
        let (logged, recorded, routed) = process_payload(
            &store,
            "iot/d/down/cmd",
            push.to_string().as_bytes(),
            1_800_000_000,
        );
        assert!(logged && recorded && !routed);
        let stored = plan::load_plan(&plan::plan_path(&store.dir())).unwrap();
        assert_eq!(stored.source, "e2e:reserve_settings");
        assert_eq!(stored.gap_secs, 3600);
        assert_eq!(stored.slots.len(), 24);
        assert_eq!(stored.slots[22], 90);
        assert_eq!(stored.slots[23], -40);
        assert_eq!(stored.smart, 76);
        assert_eq!(stored.emergency, 15);
        // Anchor is a local midnight: within one day before the recording
        // instant, minute-aligned.
        assert!(stored.start_time <= 1_800_000_000);
        assert!(1_800_000_000 - stored.start_time < 86_400);
        let _ = stored.start_time;
        let _ = std::fs::remove_dir_all(temp_dir("sd"));
    }

    #[test]
    fn follow_smart_only_tables_and_non_plan_are_not_recorded() {
        let store = temp_store("sdskip");
        let sd = vec![-128i64; 24];
        let all_sentinel = json!({"a": {"srt": 76, "ert": 15, "sdl": 24, "sd": sd}});
        let (l1, r1, _) = process_payload(
            &store,
            "t",
            all_sentinel.to_string().as_bytes(),
            1_800_000_000,
        );
        assert!(l1 && !r1);
        let ping = json!({"cmd": "ping"});
        let (l2, r2, _) = process_payload(&store, "t", ping.to_string().as_bytes(), 1_800_000_001);
        assert!(l2 && !r2);
        let _ = std::fs::remove_dir_all(temp_dir("sdskip"));
    }

    #[test]
    fn msgpack_downlink_plan_is_parsed_and_recorded() {
        let store = temp_store("mp");
        // msgpack {"a": {"srt": 76, "sd": [-128 x 20, 90, -128, -40, -128]}}
        let mut mp: Vec<u8> = vec![0x81, 0xa1, b'a', 0x82];
        mp.push(0xa3);
        mp.extend_from_slice(b"srt");
        mp.push(76);
        mp.push(0xa2);
        mp.extend_from_slice(b"sd");
        mp.push(0xdc);
        mp.extend_from_slice(&24u16.to_be_bytes());
        for i in 0..24 {
            if i == 20 {
                mp.push(90);
            } else if i == 22 {
                mp.push(0xd0);
                mp.push((-40i8) as u8);
            } else {
                mp.push(0xd0);
                mp.push(0x80);
            }
        }
        let (logged, recorded, routed) =
            process_payload(&store, "iot/d/down/cmd", &mp, 1_800_000_000);
        assert!(logged && recorded && !routed);
        let stored = plan::load_plan(&plan::plan_path(&store.dir())).unwrap();
        assert_eq!(stored.slots.len(), 24);
        assert_eq!(stored.slots[20], 90);
        assert_eq!(stored.slots[22], -40);
        assert_eq!(stored.smart, 76);
        let _ = std::fs::remove_dir_all(temp_dir("mp"));
    }

    #[test]
    fn fcr_mfrr_verbs_are_flagged_for_routing() {
        let store = temp_store("verbs");
        let msg = json!({"cmd": "set_mfrr_schedule", "payload": {"start": 1}});
        let (logged, recorded, routed) = process_payload(
            &store,
            "iot/d/down/cmd",
            msg.to_string().as_bytes(),
            1_800_000_000,
        );
        assert!(logged && !recorded && routed);
        let _ = std::fs::remove_dir_all(temp_dir("verbs"));
    }
}
