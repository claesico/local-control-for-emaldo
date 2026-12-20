// SPDX-License-Identifier: GPL-3.0-only
//
// Optional aggregator / TSO webhook uplink.
//
// Replaces Emaldo's cloud reporting for operators who have their own
// aggregator or balance-responsible agreement. Off by default. Runs on its
// own thread with a bounded in-memory backlog and exponential backoff, so a
// slow or unreachable endpoint can never delay the control loop. Reuses the
// driver's shared HTTP/1.1 + rustls POST helper (`logship::post`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Store as ConfigStore;
use crate::gridrewards::config::UplinkConfig;
use crate::gridrewards::settlement::{SettlementLog, SettlementRecord};
use crate::telemetry::Store as TelemStore;

const MAX_BACKLOG: usize = 500;

#[derive(Clone, Debug, Default, Serialize)]
pub struct UplinkStatus {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_unix: Option<u64>,
    #[serde(default)]
    pub sent_batches: u64,
    #[serde(default)]
    pub queued: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone)]
enum Item {
    Settlement(Box<SettlementRecord>),
    Live(serde_json::Value),
}

pub struct Uplink {
    status: Arc<Mutex<UplinkStatus>>,
}

impl Uplink {
    pub fn start(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>, device_id: String) -> Arc<Self> {
        let u = Arc::new(Self {
            status: Arc::new(Mutex::new(UplinkStatus::default())),
        });
        let u2 = u.clone();
        std::thread::Builder::new()
            .name("gr-uplink".into())
            .spawn(move || {
                let mut queue: VecDeque<Item> = VecDeque::new();
                let mut seen_settled: std::collections::HashSet<String> =
                    SettlementLog::new(&cfg.dir())
                        .load_all()
                        .into_iter()
                        .map(|r| r.task_id)
                        .collect();
                let mut last_live = Instant::now() - Duration::from_secs(3600);
                let mut retry_at: Option<Instant> = None;
                let mut backoff = Duration::from_secs(5);
                loop {
                    let dcfg = cfg.get();
                    let uc = dcfg.gridrewards.uplink.clone();
                    let now = crate::telemetry::now_unix();
                    if !uc.enabled || uc.url.trim().is_empty() {
                        queue.clear();
                        u2.publish(&uc, &queue);
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    // Newly settled tasks.
                    if uc.send_on_complete {
                        for rec in SettlementLog::new(&cfg.dir()).load_all() {
                            if seen_settled.insert(rec.task_id.clone()) {
                                if queue.len() >= MAX_BACKLOG {
                                    queue.pop_front();
                                }
                                queue.push_back(Item::Settlement(Box::new(rec)));
                            }
                        }
                    }
                    // Periodic live telemetry while a balancing task runs.
                    let gr = telem.current().gridrewards;
                    if gr.enabled
                        && (gr.active_task_id.is_some() || gr.prequal.is_some())
                        && last_live.elapsed()
                            >= Duration::from_secs(uc.interval_secs.clamp(10, 3600))
                    {
                        let st = telem.current();
                        last_live = Instant::now();
                        if queue.len() >= MAX_BACKLOG {
                            queue.pop_front();
                        }
                        queue.push_back(Item::Live(serde_json::json!({
                            "ts": now,
                            "grid_freq_hz": st.grid_freq_hz,
                            "battery_soc_percent": st.battery.soc_percent,
                            "battery_power_w": st.battery.power_w,
                            "grid_import_w": st.grid.import_w,
                            "grid_export_w": st.grid.export_w,
                            "gridrewards": gr,
                        })));
                    }
                    u2.publish(&uc, &queue);
                    if !queue.is_empty() && !retry_at.is_some_and(|t| Instant::now() < t) {
                        let batch: Vec<&Item> = queue.iter().take(50).collect();
                        match send_batch(&uc, &device_id, env!("CARGO_PKG_VERSION"), &batch) {
                            Ok(()) => {
                                for _ in 0..batch.len() {
                                    queue.pop_front();
                                }
                                retry_at = None;
                                backoff = Duration::from_secs(5);
                                let mut s = u2.status.lock().unwrap();
                                s.last_success_unix = Some(now);
                                s.last_attempt_unix = Some(now);
                                s.sent_batches += 1;
                                s.last_error = None;
                            }
                            Err(e) => {
                                let mut s = u2.status.lock().unwrap();
                                s.last_attempt_unix = Some(now);
                                s.last_error = Some(e);
                                retry_at = Some(Instant::now() + backoff);
                                backoff = (backoff * 2).min(Duration::from_secs(300));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .expect("spawn gridrewards uplink");
        u
    }

    pub fn status(&self) -> UplinkStatus {
        self.status.lock().unwrap().clone()
    }

    fn publish(&self, cfg: &UplinkConfig, queue: &VecDeque<Item>) {
        let mut s = self.status.lock().unwrap();
        s.enabled = cfg.enabled && !cfg.url.trim().is_empty();
        s.queued = queue.len();
    }
}

/// Operator-triggered connectivity test (`gridrewards_uplink_test`).
pub fn send_test(cfg: &UplinkConfig, device_id: &str) -> Result<(), String> {
    let body = serde_json::json!({
        "device_id": device_id,
        "source": "lce-gridrewards",
        "version": env!("CARGO_PKG_VERSION"),
        "sent_unix": crate::telemetry::now_unix(),
        "test": true,
        "settlements": [],
        "live": [],
    })
    .to_string();
    let target = crate::logship::Target::parse(&cfg.url)
        .ok_or_else(|| "invalid uplink url (expected http:// or https://)".to_string())?;
    let mut headers = vec![("X-LCE-Device".to_string(), device_id.to_string())];
    if !cfg.bearer_token.is_empty() {
        if cfg.bearer_token.contains(['\r', '\n']) {
            return Err("bearer_token contains newline".into());
        }
        headers.push((
            "Authorization".to_string(),
            format!("Bearer {}", cfg.bearer_token),
        ));
    }
    crate::logship::post(
        &target,
        "",
        "application/json",
        &headers,
        &body,
        cfg.tls_insecure,
    )
}

fn send_batch(
    cfg: &UplinkConfig,
    device_id: &str,
    version: &str,
    items: &[&Item],
) -> Result<(), String> {
    let target = crate::logship::Target::parse(&cfg.url)
        .ok_or_else(|| "invalid uplink url (expected http:// or https://)".to_string())?;
    let mut settlements = Vec::new();
    let mut live = Vec::new();
    for item in items {
        match item {
            Item::Settlement(r) => settlements.push(r.as_ref()),
            Item::Live(v) => live.push(v),
        }
    }
    let body = serde_json::json!({
        "device_id": device_id,
        "source": "lce-gridrewards",
        "version": version,
        "sent_unix": crate::telemetry::now_unix(),
        "settlements": settlements,
        "live": live,
    })
    .to_string();
    let mut headers = vec![("X-LCE-Device".to_string(), device_id.to_string())];
    if !cfg.bearer_token.is_empty() {
        // Reject CR/LF in tokens so a malformed token cannot inject headers.
        if cfg.bearer_token.contains(['\r', '\n']) {
            return Err("bearer_token contains newline".into());
        }
        headers.push((
            "Authorization".to_string(),
            format!("Bearer {}", cfg.bearer_token),
        ));
    }
    crate::logship::post(
        &target,
        "",
        "application/json",
        &headers,
        &body,
        cfg.tls_insecure,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn posts_settlement_batch_with_bearer_token_over_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if String::from_utf8_lossy(&buf).contains("\r\n\r\n")
                            && String::from_utf8_lossy(&buf).contains("st-1")
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = sock.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            String::from_utf8_lossy(&buf).into_owned()
        });
        let cfg = UplinkConfig {
            enabled: true,
            url: format!("http://127.0.0.1:{port}/ingest"),
            bearer_token: "secret-token".into(),
            ..Default::default()
        };
        let rec = SettlementRecord {
            task_id: "st-1".into(),
            kind: "mfrr-up".into(),
            start_unix: 100,
            end_unix: 1000,
            completed_unix: 1000,
            aborted: false,
            max_power_w: 2000,
            measured_wh: -100.0,
            commanded_wh: -100.0,
            throughput_wh: 100.0,
            activated_secs: 900.0,
            availability_percent: Some(99.0),
            capacity_revenue_eur: 1.0,
            energy_revenue_eur: 0.5,
            gross_revenue_eur: 1.5,
            wear_cost_eur: 0.1,
            net_revenue_eur: 1.4,
        };
        let items = [Item::Settlement(Box::new(rec))];
        let refs: Vec<&Item> = items.iter().collect();
        send_batch(&cfg, "HMvTEST1", "0.32.0", &refs).unwrap();
        let req = srv.join().unwrap();
        assert!(req.starts_with("POST /ingest HTTP/1.1"), "{req}");
        assert!(
            req.contains("Authorization: Bearer secret-token\r\n"),
            "{req}"
        );
        assert!(req.contains("\"task_id\":\"st-1\""), "{req}");
    }
}
