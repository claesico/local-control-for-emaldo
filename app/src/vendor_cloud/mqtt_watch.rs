// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Vendor MQTT downlink watch: the module's `iot/<id>/down/cmd` session.
//
// The vendor module holds a permanent MQTT session on the vendor broker; the
// cloud pushes per-device commands there — FCR/mFRR grid-rewards schedule
// dispatch, AI schedule / plan directives (`set_reserve_setting`-style
// payloads carrying the `sd` slot table), and prices-settings probes. This
// watcher replicates that session so the driver sees the same pushes:
// every frame lands in the directives log, plan-shaped payloads are recorded
// for the selectable "Emaldo cloud" planner, FCR/mFRR schedule verbs are
// routed into the driver's gridrewards funnel ONLY when `commands.control`
// is true (default false) and acknowledged at QoS 1 on both `iot/<id>/up/resp`
// (stock fallback topic) and `iot/<id>/up/resp/<verb>` with a stock-shaped
// `model.CmdAck` body (non-zero `code` on ignore or
// rejection, so the cloud never mistakes an unexecuted command for success).
// Fast FCR actuation additionally requires `gridrewards.allow_fast_fcr`
// (default false), and `dry_run` tasks never emit a bus directive.
// `get_prices_setting` requests are answered stock-style on
// `iot/<id>/up/resp/get_prices_setting` from the device-plane price template
// (stock 2.36.8 registers `get_prices_setting` on E2E `cloudr`, not MQTT
// `down/cmd` — string ref only in `cloudr.init` `0xcfe144` — so keeping our
// existing MQTT reply causes no conflict with a stock handler).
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
use crate::config::Store;
use crate::gridrewards::commands::TaskOutcome;
use crate::mqtt;

const TOKEN_REFRESH_MARGIN_SECS: u64 = 600;
const BROKER_URL_REFRESH_SECS: u64 = 6 * 3600;
const SESSION_TICK_SECS: u64 = 30;
const DP_ORIGIN: &str = "https://dp.emaldo.com";
const API_ORIGIN: &str = "https://api.emaldo.com";

/// Vendor grid-rewards schedule verbs handled on `down/cmd` by `lce`:
/// stock 2.36.8 `CmdDomain.Register` (`0x84468c`) registers exactly four on
/// `iot/%s/down/cmd`: `set_fcr_schedule`, `set_complex_fcr_schedule`,
/// `set_mfrr_schedule`, `set_mfrr_eam_schedule`. We also handle `del_fcr_tasks`
/// (a `cloudr`/local route in stock, kept for existing controllers) and the
/// `set_fcr_complex_schedule` alias.
const FCR_MFRR_VERBS: [&str; 6] = [
    "set_fcr_schedule",
    "set_complex_fcr_schedule",
    "set_mfrr_schedule",
    "set_mfrr_eam_schedule",
    "set_fcr_complex_schedule",
    "del_fcr_tasks",
];

const VENDOR_ACK_UNMAPPED_CODE: i64 = 65_535;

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
fn session(store: &Arc<Store>, telem: &Telem, _ctrl: &super::Ctrl) -> Result<(), String> {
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
    if let Some(tpl) = price_template_cached(&ident, &store.dir()) {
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

/// File name (inside the config/local-cache directory) of the persisted latest
/// server price template. Non-secret JSON: `{"fetched_at": <unix>, "template": {...}}`.
/// Read offline by local planners; never contains tokens or device IDs added here.
pub(crate) const PRICE_TEMPLATE_FILE: &str = "vendor_cloud_price_template.json";

/// True when a decoded response carries real main `c1..s2` thresholds. The
/// `gm=2` envelope decoder maps an empty `Result` to `{}`, which must never
/// overwrite a valid cached template on disk.
pub(super) fn is_valid_price_template(tpl: &serde_json::Value) -> bool {
    let num = |k: &str| {
        tpl.get(k)
            .and_then(|v| v.as_f64())
            .is_some_and(f64::is_finite)
    };
    num("c1") && num("c2") && num("s1") && num("s2")
}

/// Store a freshly fetched, validated template in `SHARED_TEMPLATE` and persist
/// it atomically to `<dir>/vendor_cloud_price_template.json`. Returns the
/// `fetched_at` unix timestamp recorded for this fetch.
pub(super) fn store_fresh_template(tpl: &serde_json::Value, dir: &std::path::Path) -> u64 {
    let now = unix_s();
    let slot = SHARED_TEMPLATE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        *g = Some((now, tpl.clone()));
    }
    let doc = json!({ "fetched_at": now, "template": tpl });
    if let Ok(txt) = serde_json::to_string(&doc) {
        let _ = std::fs::create_dir_all(dir);
        let tmp = dir.join(format!("{PRICE_TEMPLATE_FILE}.tmp.{}", std::process::id()));
        let dst = dir.join(PRICE_TEMPLATE_FILE);
        if std::fs::write(&tmp, txt.as_bytes()).is_ok() && std::fs::rename(&tmp, &dst).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    now
}

fn i64_field(v: &serde_json::Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| x.as_i64()).or_else(|| {
        v.get(key)
            .and_then(|x| x.as_f64())
            .map(|f| f.round() as i64)
    })
}

fn fmt_template_entry(label: &str, t: &serde_json::Value) -> String {
    let thresh: Vec<String> = ["c1", "c2", "c3", "s1", "s2"]
        .iter()
        .map(|k| {
            i64_field(t, k)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into())
        })
        .collect();
    let res: Vec<String> = ["smart_reserve", "plenty_reserve", "emergency_reserve"]
        .iter()
        .map(|k| {
            i64_field(t, k)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into())
        })
        .collect();
    format!(
        "{label} C1/C2/C3/S1/S2={} smart/plenty/emerg={}",
        thresh.join("/"),
        res.join("/")
    )
}

/// Compact, non-secret summary of main and sub-template thresholds for event
/// log lines (no IDs, tokens or home identifiers).
pub(crate) fn price_template_summary(tpl: &serde_json::Value) -> String {
    let mut out = fmt_template_entry("main", tpl);
    if let Some(arr) = tpl.get("sub_template").and_then(|v| v.as_array()) {
        for s in arr {
            let ty = s.get("type").and_then(|v| v.as_str()).unwrap_or("?");
            out.push_str(" | ");
            out.push_str(&fmt_template_entry(ty, s));
        }
    }
    out
}

static SHARED_TEMPLATE: std::sync::OnceLock<std::sync::Mutex<Option<(u64, serde_json::Value)>>> =
    std::sync::OnceLock::new();

/// Cached device-plane price template (1 h TTL), shared by the MQTT and E2E
/// `get_prices_setting` replies so both mirror the same settings. On a fetch
/// error returns a previously cached copy if one exists.
pub(super) fn price_template_cached(
    ident: &super::Identity,
    dir: &std::path::Path,
) -> Option<serde_json::Value> {
    let slot = SHARED_TEMPLATE.get_or_init(|| std::sync::Mutex::new(None));
    let now = unix_s();
    if let Some((ts, tpl)) = slot.lock().unwrap().as_ref() {
        if now < ts.saturating_add(3600) {
            return Some(tpl.clone());
        }
    }
    fetch_and_cache_price_template(ident, dir)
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
/// cache and on disk. Call off the E2E socket thread (network I/O). Falls back
/// to a stale cached copy on error or an empty/invalid response.
pub(super) fn fetch_and_cache_price_template(
    ident: &super::Identity,
    dir: &std::path::Path,
) -> Option<serde_json::Value> {
    let slot = SHARED_TEMPLATE.get_or_init(|| std::sync::Mutex::new(None));
    match fetch_price_template(ident) {
        Ok(tpl) if is_valid_price_template(&tpl) => {
            store_fresh_template(&tpl, dir);
            Some(tpl)
        }
        Ok(_) | Err(_) => slot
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
        // Vendor MQTT schedule verbs: only a JSON object whose `cmd` field
        // matches a handled verb is executed/ACKed (stock envelope uses `cmd`).
        if let Some(cmd_verb) = v
            .get("cmd")
            .and_then(|x| x.as_str())
            .filter(|cv| FCR_MFRR_VERBS.contains(cv))
        {
            let policy = self.store.get().vendor_cloud.command_policy();
            let decision = server_decision(cmd_verb, &policy);
            let mut dispatched = None;
            match &decision {
                Decision::Dispatch => {
                    let res = crate::gridrewards::commands::dispatch_vendor(
                        cmd_verb,
                        &v,
                        self.store.gridrewards(),
                    );
                    match &res {
                        Ok(out) => self.telem.add_event(
                            "info",
                            super::SOURCE,
                            format!(
                                "mqtt down/cmd verb {cmd_verb:?} executed (task_ids {:?}): {}",
                                out.task_ids, out.message
                            ),
                        ),
                        Err(e) => self.telem.add_event(
                            "warn",
                            super::SOURCE,
                            format!("mqtt down/cmd verb {cmd_verb:?} rejected (not executed): {e}"),
                        ),
                    }
                    dispatched = Some(res);
                }
                Decision::Ignore(reason) => self.telem.add_event(
                    "warn",
                    super::SOURCE,
                    format!(
                        "mqtt down/cmd verb {cmd_verb:?} NOT executed ({reason}; set vendor_cloud.commands.control=true to allow vendor schedule dispatch)"
                    ),
                ),
                _ => {}
            }
            let publishes = vendor_publish_for(&self.device_id, cmd_verb, &decision, dispatched);
            if !publishes.is_empty() {
                for (topic, bytes, qos) in &publishes {
                    client.publish(topic, bytes, *qos);
                }
                self.telem.add_event(
                    "info",
                    super::SOURCE,
                    format!(
                        "published vendor MQTT ACK for {cmd_verb} on up/resp and up/resp/{cmd_verb} ({} topics, QoS 1)",
                        publishes.len()
                    ),
                );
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

/// Stock error codes from `base/error.GetCodeByError` (`0x6248b8` in 2.36.8),
/// extracted from the 19 global `errors.errorString` values mapped 1..19:
///   1 "task is busy", 2 "task is overlaping", 3 "task id exists",
///   4 "fcr kind is unknown", 5 "unknown complex task", 6 "not supported",
///   7 "activation time must be at quarter hour (0, 15, 30, 45 minutes)",
///   8 "task conflict", 9 "the start time is not 5 minutes earlier",
///   10 "task save failed", 11 "not signed", 12 "task is activated",
///   13 "forced setting error", 14 "invalid mfrr time config",
///   15 "cm task is overlaping", 16 "invalid task duration",
///   17 "cm window conflict", 18 "invalid delete fcr task param",
///   19 "maximum bid capacity cannot be zero".
///
/// Map `lce`'s validation rejection strings onto the matching stock category
/// where one is clear, else stock's unmapped code: stock does `uxth` of `-1`
/// (`mvn r1, #0` at `0x840fd8` / `0x843644`) which yields unsigned `65535`,
/// stored into `CmdAck.Code` (`int`) — so it serializes as positive `65535`.
fn vendor_error_code(err: &str) -> i64 {
    if err.contains("overlaps") {
        2
    } else if err.contains("already exists") {
        3
    } else if err.contains("complex sub-task")
        || err.contains("complex FCR requires")
        || err.contains("complex schedule requires")
        || err.contains("unknown complex task")
    {
        5
    } else if err.contains("unknown balancing kind")
        || err.contains("not an FCR product")
        || err.contains("not an mFRR product")
    {
        4
    } else if err.contains("unsupported") || err.contains("not supported") {
        6
    } else if err.contains("15-minute boundary") || err.contains("quarter hour") {
        7
    } else if err.contains("too soon") {
        9
    } else if err.contains("missing task id") {
        18
    } else if err.contains("invalid task duration")
        || err.contains("end_time must be after")
        || err.contains("minutes must be")
    {
        16
    } else if err.contains("ramp duration") {
        14
    } else {
        VENDOR_ACK_UNMAPPED_CODE
    }
}

/// Stock-shaped `model.CmdAck` JSON body (`{cmd, code, result: {bmt_id, task_ids}}`)
/// and QoS 1 (`Helper.Publish` hardcodes QoS 1 at `0x83f514`).
///
/// Verified in 2.36.8 handlers (`mfrrEamScheduleCmdHandler.handle` success
/// path `0x843760..0x843870`, `mfrrScheduleCmdHandler.handle` `0x8428f8..0x842a08`,
/// `fcrScheduleCmdHandler.handle` `0x8410f4..0x841204`): `CmdAck` fields are
/// `cmd` (envelope `cmd`), `code` (zero on success, `GetCodeByError` uint16 on
/// error) and `result` = `FcrScheduleResult{bmt_id: handler.deviceID, task_ids}`.
fn vendor_mqtt_ack(
    verb: &str,
    res: &Result<Vec<String>, (i64, String)>,
    device_id: &str,
) -> (Vec<u8>, u8) {
    let (code, task_ids) = match res {
        Ok(ids) => (0i64, ids.clone()),
        Err((code, _)) => (*code, Vec::new()),
    };
    let body = json!({
        "cmd": verb,
        "code": code,
        "result": {
            "bmt_id": device_id,
            "task_ids": task_ids,
        },
    });
    (serde_json::to_vec(&body).unwrap_or_default(), 1)
}

/// Pure publish decision for a handled vendor schedule push (unit-testable
/// without a broker): list of `(topic, payload_bytes, qos)` to publish, empty
/// for verbs outside the vendor schedule set.
///
/// Topic choice: stock passes `msg.GetResponseTopic()` (MQTT v5 Response Topic
/// property) when non-empty, else `fallbackAckTopic` = `"iot/<id>/up/resp"`
/// (`CmdDomain.Register` `0x84473c`, format `"iot/%s/up/resp"` len 14, and
/// `types.Helper.Publish` at `0x83f4d0` passes that string straight to client
/// `Publish` with no `/<verb>` suffix appended). Our `mqtt::Client` speaks MQTT
/// 3.1.1 (protocol level 4), so an EMQX broker strips v5 Response Topic
/// properties on delivery — we cannot see the v5 Response Topic today. We
/// therefore publish to the stock fallback `iot/<id>/up/resp` AND also to
/// per-verb `iot/<id>/up/resp/<verb>` (for wildcard/legacy per-verb listeners).
fn vendor_publish_for(
    device_id: &str,
    verb: &str,
    decision: &Decision,
    dispatched: Option<Result<TaskOutcome, String>>,
) -> Vec<(String, Vec<u8>, u8)> {
    if !FCR_MFRR_VERBS.contains(&verb) {
        return Vec::new();
    }
    let res: Result<Vec<String>, (i64, String)> = match decision {
        Decision::Dispatch => match dispatched {
            Some(Ok(out)) => Ok(out.task_ids),
            Some(Err(e)) => Err((vendor_error_code(&e), e)),
            None => Err((VENDOR_ACK_UNMAPPED_CODE, "not dispatched".into())),
        },
        // `control` off: non-zero code so the cloud knows it was NOT executed.
        Decision::Ignore(reason) => Err((VENDOR_ACK_UNMAPPED_CODE, reason.to_string())),
        _ => return Vec::new(),
    };
    let (bytes, qos) = vendor_mqtt_ack(verb, &res, device_id);
    vec![
        (format!("iot/{device_id}/up/resp"), bytes.clone(), qos),
        (format!("iot/{device_id}/up/resp/{verb}"), bytes, qos),
    ]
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
    fn price_template_persistence_validation_and_summary() {
        assert!(is_valid_price_template(
            &json!({"c1": 0, "c2": 0, "s1": 5, "s2": 5})
        ));
        assert!(!is_valid_price_template(&json!({})));
        assert!(!is_valid_price_template(&json!({"c1": 0, "s1": 5})));

        let dir = temp_dir("tpl-store");
        let tpl = json!({
            "c1": -30, "c2": -30, "c3": 0, "s1": -25, "s2": -25,
            "smart_reserve": 76, "plenty_reserve": 98, "emergency_reserve": 15,
            "name": "Sweden SE4", "token": "SECRET_TOKEN_NEVER_IN_SUMMARY",
            "sub_template": [{
                "type": "Non-PV", "c1": 35, "c2": 35, "c3": 0, "s1": 40, "s2": 40,
                "smart_reserve": 81, "plenty_reserve": 98, "emergency_reserve": 15
            }]
        });
        let ts = store_fresh_template(&tpl, &dir);
        let raw = std::fs::read_to_string(dir.join(PRICE_TEMPLATE_FILE)).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc.get("fetched_at").and_then(|v| v.as_u64()), Some(ts));
        assert_eq!(doc["template"]["sub_template"][0]["s1"].as_i64(), Some(40));
        assert_eq!(
            peek_price_template().and_then(|v| v.get("c1").and_then(|c| c.as_i64())),
            Some(-30)
        );
        let sum = price_template_summary(&tpl);
        assert!(
            sum.contains("main C1/C2/C3/S1/S2=-30/-30/0/-25/-25"),
            "{sum}"
        );
        assert!(sum.contains("Non-PV C1/C2/C3/S1/S2=35/35/0/40/40"), "{sum}");
        assert!(!sum.contains("SECRET_TOKEN_NEVER_IN_SUMMARY"), "{sum}");
        assert!(sum.chars().count() < crate::eventlog::MAX_MSG_CHARS);
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn fcr_mfrr_verb_list_covers_stock_four_plus_extensions() {
        for stock_verb in [
            "set_fcr_schedule",
            "set_complex_fcr_schedule",
            "set_mfrr_schedule",
            "set_mfrr_eam_schedule",
        ] {
            assert!(FCR_MFRR_VERBS.contains(&stock_verb), "missing {stock_verb}");
        }
        assert!(FCR_MFRR_VERBS.contains(&"set_fcr_complex_schedule"));
        assert!(FCR_MFRR_VERBS.contains(&"del_fcr_tasks"));
    }

    #[test]
    fn vendor_ack_topic_qos_and_json_shape_on_success_and_control_off() {
        let pubs = vendor_publish_for(
            "BMT_TEST_001",
            "set_mfrr_eam_schedule",
            &Decision::Dispatch,
            Some(Ok(TaskOutcome {
                message: "scheduled eam-1".into(),
                task_ids: vec!["eam-1".into()],
            })),
        );
        assert_eq!(pubs.len(), 2);
        assert_eq!(pubs[0].0, "iot/BMT_TEST_001/up/resp");
        assert_eq!(pubs[1].0, "iot/BMT_TEST_001/up/resp/set_mfrr_eam_schedule");
        assert_eq!(pubs[0].2, 1);
        assert_eq!(pubs[0].1, pubs[1].1);
        let v: serde_json::Value = serde_json::from_slice(&pubs[0].1).unwrap();
        assert_eq!(v["cmd"], "set_mfrr_eam_schedule");
        assert_eq!(v["code"], 0);
        assert_eq!(v["result"]["bmt_id"], "BMT_TEST_001");
        assert_eq!(v["result"]["task_ids"], json!(["eam-1"]));

        // control off -> non-zero code, keys still present, nothing claimed.
        let pubs = vendor_publish_for(
            "BMT_TEST_001",
            "set_mfrr_eam_schedule",
            &Decision::Ignore("control disabled"),
            None,
        );
        assert_eq!(pubs.len(), 2);
        assert_eq!(pubs[0].0, "iot/BMT_TEST_001/up/resp");
        assert_eq!(pubs[1].0, "iot/BMT_TEST_001/up/resp/set_mfrr_eam_schedule");
        assert_eq!(pubs[0].2, 1);
        let v: serde_json::Value = serde_json::from_slice(&pubs[0].1).unwrap();
        assert_eq!(v["cmd"], "set_mfrr_eam_schedule");
        assert_ne!(v["code"].as_i64().unwrap(), 0);
        assert_eq!(v["code"].as_i64().unwrap(), VENDOR_ACK_UNMAPPED_CODE);
        assert_eq!(v["result"]["bmt_id"], "BMT_TEST_001");
        assert!(v["result"]["task_ids"].is_array());

        // Non-schedule verbs are never answered by this path.
        assert!(vendor_publish_for("BMT_TEST_001", "ping", &Decision::Dispatch, None).is_empty());
    }

    #[test]
    fn vendor_ack_on_bad_payload_and_testcase_rejection_is_nonzero() {
        let store = temp_store("ackbad");
        let payload = json!({"cmd": "set_fcr_schedule", "payload": {"id": "bad-1", "kind": 1}});
        let res = crate::gridrewards::commands::dispatch_vendor(
            "set_fcr_schedule",
            &payload,
            store.gridrewards(),
        );
        assert!(res.is_err());
        let pubs = vendor_publish_for(
            "BMT_TEST_001",
            "set_fcr_schedule",
            &Decision::Dispatch,
            Some(res),
        );
        assert_eq!(pubs.len(), 2);
        let qos = pubs[0].2;
        assert_eq!(qos, 1);
        let v: serde_json::Value = serde_json::from_slice(&pubs[0].1).unwrap();
        assert_eq!(v["cmd"], "set_fcr_schedule");
        assert_ne!(v["code"].as_i64().unwrap(), 0);
        assert_eq!(v["result"]["bmt_id"], "BMT_TEST_001");
        assert!(v["result"]["task_ids"].is_array());

        // Stock category mappings verified from GetCodeByError globals.
        assert_eq!(vendor_error_code("overlaps existing task \"x\""), 2);
        assert_eq!(vendor_error_code("task id \"x\" already exists"), 3);
        assert_eq!(
            vendor_error_code("unknown balancing kind 99 (0,1,2,3,11,12,100)"),
            4
        );
        assert_eq!(vendor_error_code("unsupported vendor testCase 3: ..."), 6);
        assert_eq!(
            vendor_error_code("mFRR activation_time must fall on a 15-minute boundary"),
            7
        );
        assert_eq!(vendor_error_code("missing task id for kind=0 stop"), 18);
        assert_eq!(vendor_error_code("some lce-only failure"), 65_535);
        let _ = std::fs::remove_dir_all(temp_dir("ackbad"));
    }
}
