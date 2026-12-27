// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Passive MQTT downlink observer: the module's `iot/<id>/down/cmd` session.
//
// The vendor module holds a permanent MQTT session on the vendor broker; the
// cloud pushes per-device commands there — FCR/mFRR grid-rewards schedule
// dispatch, and (should the backend send them) AI schedule / plan
// directives. This observer replicates that session so the driver sees the
// same pushes: every frame lands in the directives log
// (`vendor_cloud_directives.jsonl`), plan-shaped payloads are recorded for
// the selectable "Emaldo cloud" planner, and first deliveries raise an
// eventlog entry. It never actuates anything.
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
use std::sync::Arc;
use std::time::Duration;

use lce_proto::codec::unix_s;
use serde_json::json;

use super::{load_identity, plan, Telem};
use crate::config::Store;
use crate::mqtt;

const TOKEN_REFRESH_MARGIN_SECS: u64 = 600;
const BROKER_URL_REFRESH_SECS: u64 = 6 * 3600;
const SESSION_TICK_SECS: u64 = 30;
const DP_ORIGIN: &str = "https://dp.emaldo.com";

/// Observer thread body: open a `down/cmd` session whenever the vendor leg
/// and the watch flag are on; back off on errors; close when disabled.
pub fn run(store: Arc<Store>, telem: Telem) {
    loop {
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled || !cfg.mqtt_watch {
            std::thread::sleep(Duration::from_secs(15));
            continue;
        }
        match session(&store, &telem) {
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
fn session(store: &Arc<Store>, telem: &Telem) -> Result<(), String> {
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

    let client = mqtt::Client::new(
        &url,
        &ident.device_id,
        &token,
        &ident.device_id,
        false,
        None,
    );
    let store2 = store.clone();
    let telem2 = telem.clone();
    let first = AtomicBool::new(true);
    client.subscribe(
        &topic,
        Arc::new(move |m| handle_message(&store2, &telem2, &m.topic, &m.payload, &first)),
    );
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

/// One down/cmd delivery: capture the bytes, record the payload when it is
/// plan-shaped, and surface first deliveries in the eventlog.
fn handle_message(
    store: &Arc<Store>,
    telem: &Telem,
    topic: &str,
    payload: &[u8],
    first: &AtomicBool,
) {
    let now = unix_s();
    match std::str::from_utf8(payload) {
        Ok(text) => {
            plan::log_directive(&store.dir(), "mqtt", topic, text, now);
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
                if plan::record_plan_payload(&store.dir(), &v, "mqtt:down/cmd", now) {
                    telem.add_event(
                        "info",
                        super::SOURCE,
                        "recorded Emaldo cloud plan from mqtt down/cmd push",
                    );
                }
            }
        }
        Err(_) => plan::log_directive(&store.dir(), "mqtt", topic, &plan::hex_str(payload), now),
    }
    if first.swap(false, Ordering::Relaxed) {
        telem.add_event(
            "info",
            super::SOURCE,
            format!(
                "mqtt down/cmd: first push captured on {topic} ({} bytes)",
                payload.len()
            ),
        );
    }
}

/// Testable core of `handle_message`: what the payload does.
#[cfg(test)]
fn process_payload(store: &Arc<Store>, topic: &str, payload: &[u8], now: u64) -> (bool, bool) {
    match std::str::from_utf8(payload) {
        Ok(text) => {
            plan::log_directive(&store.dir(), "mqtt", topic, text, now);
            let recorded = serde_json::from_str::<serde_json::Value>(text)
                .map(|v| plan::record_plan_payload(&store.dir(), &v, "mqtt:down/cmd", now))
                .unwrap_or(false);
            (true, recorded)
        }
        Err(_) => {
            plan::log_directive(&store.dir(), "mqtt", topic, &plan::hex_str(payload), now);
            (true, false)
        }
    }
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
    fn plan_payloads_record_and_others_only_log() {
        let cfg = temp_dir("payload");
        let store = Arc::new(crate::config::Store::load(&cfg.join("config.json")).unwrap());
        // A vendor plan payload: recorded for the "Emaldo cloud" planner.
        let plan_body = json!({
            "smart": 72,
            "emergency": 20,
            "start_time": 1_800_000_000,
            "gap": 15,
            "hope_charge_discharges": [0, 100, -20],
        })
        .to_string();
        let (logged, recorded) = process_payload(
            &store,
            "iot/d/down/cmd",
            plan_body.as_bytes(),
            1_800_000_000,
        );
        assert!(logged && recorded);
        // Non-plan JSON: logged, not recorded.
        let (logged, recorded) = process_payload(
            &store,
            "iot/d/down/cmd",
            br#"{"cmd":"ping"}"#,
            1_800_000_005,
        );
        assert!(logged && !recorded);
        // Binary junk: logged as hex.
        let (logged, recorded) =
            process_payload(&store, "iot/d/down/cmd", &[0xff, 0x00, 0xff], 1_800_000_010);
        assert!(logged && !recorded);
        let _ = std::fs::remove_dir_all(&cfg);
    }
}
