// Optional shipping of the driver's events to an OpenTelemetry collector.
//
// Every event that goes through `telemetry::Store::add_event` (the lines in
// driver-stderr.log) is also offered here. With `logging.otlp_url` set, a
// background thread posts them in batches as OTLP/HTTP with JSON encoding to
// `/v1/logs`, accepted by any OpenTelemetry Collector and by the backends
// that speak OTLP (SigNoz, Grafana Alloy/Loki, Elastic, ...). Each record
// carries the level and the source subsystem; the device and the version are
// resource attributes, so the log can be searched and filtered remotely.
//
// Shipping never slows the caller: `emit` only does a non-blocking send into
// a bounded queue, and while the collector is unreachable the oldest lines
// are dropped once the backlog is full.

use std::collections::VecDeque;
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Lines waiting in the channel before `emit` starts dropping.
const QUEUE: usize = 2000;
/// Lines kept across failed posts before the oldest are dropped.
const BACKLOG: usize = 5000;
/// Most lines in one post.
const BATCH: usize = 500;
/// A batch is sent this long after its first line at the latest.
const FLUSH: Duration = Duration::from_secs(3);
/// Wait after a failed post (doubles up to the max).
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

struct Line {
    time: time::OffsetDateTime,
    level: String,
    source: String,
    message: String,
}

static SINK: OnceLock<SyncSender<Arc<Line>>> = OnceLock::new();

/// Offer one event to the shipper. A no-op until `start` ran.
pub fn emit(level: &str, source: &str, message: &str) {
    if let Some(tx) = SINK.get() {
        let _ = tx.try_send(Arc::new(Line {
            time: time::OffsetDateTime::now_utc(),
            level: level.into(),
            source: source.into(),
            message: message.into(),
        }));
    }
}

/// Start the shipper thread. The settings are re-read for every line, so
/// setting or clearing `logging.otlp_url` takes effect without a restart.
pub fn start(cfg: Arc<crate::config::Store>, device: String, version: &'static str) {
    let (tx, rx) = sync_channel(QUEUE);
    if SINK.set(tx).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("logship".into())
        .spawn(move || run(rx, cfg, Meta { device, version }));
}

struct Meta {
    device: String,
    version: &'static str,
}

/// What the sink needs from the config, re-read every round.
struct Settings {
    target: Option<Target>,
    min_level: String,
    /// Extra request headers (API key, Authorization, ...).
    headers: Vec<(String, String)>,
    /// Resource attributes added to the built-in ones.
    resource: Vec<(String, String)>,
}

fn settings(c: &crate::config::LoggingConfig) -> Settings {
    Settings {
        target: Target::parse(&c.otlp_url),
        min_level: c.otlp_min_level.clone(),
        headers: parse_pairs(&c.otlp_headers),
        resource: parse_pairs(&c.otlp_resource_attributes),
    }
}

struct Sink {
    backlog: VecDeque<Arc<Line>>,
    first_at: Option<Instant>,
    retry_at: Option<Instant>,
    backoff: Duration,
    failing: bool,
}

impl Sink {
    fn new() -> Self {
        Sink {
            backlog: VecDeque::new(),
            first_at: None,
            retry_at: None,
            backoff: BACKOFF_MIN,
            failing: false,
        }
    }

    fn offer(&mut self, s: &Settings, line: Option<&Arc<Line>>) {
        if s.target.is_none() {
            // Off (or unusable URL): nothing is kept.
            self.backlog.clear();
            self.first_at = None;
            return;
        }
        if let Some(l) = line {
            if rank(&l.level) >= rank(&s.min_level) {
                self.backlog.push_back(l.clone());
                self.first_at.get_or_insert_with(Instant::now);
                while self.backlog.len() > BACKLOG {
                    self.backlog.pop_front();
                }
            }
        }
    }

    fn flush(&mut self, s: &Settings, meta: &Meta) {
        let Some(target) = &s.target else { return };
        let due =
            self.first_at.is_some_and(|t| t.elapsed() >= FLUSH) || self.backlog.len() >= BATCH;
        if !due || self.backlog.is_empty() || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let n = self.backlog.len().min(BATCH);
        let lines: Vec<&Line> = self.backlog.iter().take(n).map(|l| l.as_ref()).collect();
        let body = otlp_body(&lines, meta, &s.resource);
        match post(
            target,
            "/v1/logs",
            "application/json",
            &s.headers,
            &body,
            false,
        ) {
            Ok(()) => {
                self.backlog.drain(..n);
                self.first_at = if self.backlog.is_empty() {
                    None
                } else {
                    Some(Instant::now() - FLUSH)
                };
                self.retry_at = None;
                self.backoff = BACKOFF_MIN;
                if self.failing {
                    self.failing = false;
                    eprintln!("info [otlp] shipping to {} again", target.host);
                }
            }
            Err(e) => {
                // Not through add_event: that would queue a line about every
                // failed post of the lines before it.
                if !self.failing {
                    eprintln!(
                        "warn [otlp] post to {} failed: {e}; keeping up to {BACKLOG} lines",
                        target.host
                    );
                }
                self.failing = true;
                self.retry_at = Some(Instant::now() + self.backoff);
                self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

fn run(rx: Receiver<Arc<Line>>, cfg: Arc<crate::config::Store>, meta: Meta) {
    let mut sink = Sink::new();
    loop {
        let line = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(l) => Some(l),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let c = cfg.get().logging;
        let s = settings(&c);
        sink.offer(&s, line.as_ref());
        sink.flush(&s, &meta);
    }
}

/// Order of the driver's levels, for `otlp_min_level`.
fn rank(level: &str) -> u8 {
    match level {
        "debug" => 0,
        "info" => 1,
        "warn" | "warning" => 2,
        "error" => 3,
        _ => 1,
    }
}

/// OTLP SeverityNumber and SeverityText for a driver level.
fn otlp_severity(level: &str) -> (u8, &'static str) {
    match level {
        "debug" => (5, "DEBUG"),
        "warn" | "warning" => (13, "WARN"),
        "error" => (17, "ERROR"),
        _ => (9, "INFO"),
    }
}

fn attr(key: &str, value: &str) -> serde_json::Value {
    serde_json::json!({"key": key, "value": {"stringValue": value}})
}

/// An OTLP `ExportLogsServiceRequest` in the protobuf-JSON mapping: one
/// resource (the driver) and one scope holding the batch.
fn otlp_body(lines: &[&Line], meta: &Meta, extra: &[(String, String)]) -> String {
    let mut resource = vec![
        attr("service.name", "emaldo-lce"),
        attr("service.version", meta.version),
        attr("host.name", &meta.device),
    ];
    for (k, v) in extra {
        resource.retain(|a| a["key"] != k.as_str());
        resource.push(attr(k, v));
    }
    let records: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| {
            let (num, text) = otlp_severity(&l.level);
            // 64-bit nanoseconds go as a decimal string in OTLP/JSON.
            let ns = l.time.unix_timestamp_nanos().to_string();
            serde_json::json!({
                "timeUnixNano": ns,
                "observedTimeUnixNano": ns,
                "severityNumber": num,
                "severityText": text,
                "body": {"stringValue": format!("[{}] {}", l.source, l.message)},
                "attributes": [attr("source", &l.source)],
            })
        })
        .collect();
    serde_json::json!({
        "resourceLogs": [{
            "resource": {"attributes": resource},
            "scopeLogs": [{
                "scope": {"name": "emaldo-lce", "version": meta.version},
                "logRecords": records,
            }],
        }],
    })
    .to_string()
}

/// `k=v,k2=v2` (the OTEL_EXPORTER_OTLP_HEADERS / _RESOURCE_ATTRIBUTES form).
/// Values may contain `=` (base64); empty keys are skipped.
fn parse_pairs(s: &str) -> Vec<(String, String)> {
    s.split(',')
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            let k = k.trim();
            if k.is_empty() {
                None
            } else {
                Some((k.to_string(), v.trim().to_string()))
            }
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    tls: bool,
    host: String,
    port: u16,
    /// Base path (no trailing slash), for a server behind a sub-path.
    base: String,
}

impl Target {
    pub(crate) fn parse(url: &str) -> Option<Target> {
        let url = url.trim();
        let (tls, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
            (Some(r), _) => (true, r),
            (_, Some(r)) => (false, r),
            _ => return None,
        };
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (hostport, if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return None;
        }
        Some(Target {
            tls,
            host: host.into(),
            port,
            base: path.trim_end_matches('/').into(),
        })
    }
}

pub(crate) fn post(
    t: &Target,
    path: &str,
    content_type: &str,
    headers: &[(String, String)],
    body: &str,
    tls_insecure: bool,
) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let ip = crate::dns::resolve(&t.host).map_err(|e| format!("resolve {}: {e}", t.host))?;
    let addr = SocketAddr::new(ip, t.port);
    let sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(15)));
    let extra: String = headers
        .iter()
        .filter(|(k, v)| !k.contains(['\r', '\n']) && !v.contains(['\r', '\n']))
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let host_header = if (t.tls && t.port == 443) || (!t.tls && t.port == 80) {
        t.host.clone()
    } else {
        format!("{}:{}", t.host, t.port)
    };
    let req = format!(
        "POST {}{path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: emaldo-driver\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        t.base,
        body.len()
    );
    let mut resp = Vec::new();
    if t.tls {
        let conn = rustls::ClientConnection::new(
            crate::tls::client_config(tls_insecure),
            crate::tls::server_name(&t.host)?,
        )
        .map_err(|e| format!("tls: {e}"))?;
        let mut s = rustls::StreamOwned::new(conn, sock);
        s.write_all(req.as_bytes())
            .and_then(|_| s.write_all(body.as_bytes()))
            .map_err(|e| format!("write: {e}"))?;
        // A server may close without a TLS close_notify; what was read counts.
        let _ = s.read_to_end(&mut resp);
    } else {
        let mut s = sock;
        s.write_all(req.as_bytes())
            .and_then(|_| s.write_all(body.as_bytes()))
            .map_err(|e| format!("write: {e}"))?;
        let _ = s.read_to_end(&mut resp);
    }
    let head = String::from_utf8_lossy(&resp[..resp.len().min(200)]);
    let status = head.lines().next().unwrap_or("").to_string();
    match status
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
    {
        Some(code) if (200..300).contains(&code) => Ok(()),
        Some(_) => Err(format!("http: {status}")),
        None => Err("no http response".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(level: &str, source: &str, message: &str) -> Line {
        Line {
            time: time::OffsetDateTime::from_unix_timestamp(1_797_069_600).unwrap(),
            level: level.into(),
            source: source.into(),
            message: message.into(),
        }
    }

    fn meta() -> Meta {
        Meta {
            device: "Power Core".into(),
            version: "0.24.0",
        }
    }

    #[test]
    fn urls_parse_with_defaults_and_sub_paths() {
        assert_eq!(
            Target::parse("https://otel.example.org"),
            Some(Target {
                tls: true,
                host: "otel.example.org".into(),
                port: 443,
                base: String::new()
            })
        );
        assert_eq!(
            Target::parse("http://10.0.0.5:4318/otel/"),
            Some(Target {
                tls: false,
                host: "10.0.0.5".into(),
                port: 4318,
                base: "/otel".into()
            })
        );
        assert_eq!(Target::parse(""), None);
        assert_eq!(Target::parse("otel.example.org"), None);
        assert_eq!(Target::parse("https://:443"), None);
    }

    #[test]
    fn otlp_body_is_an_export_logs_request() {
        let a = line("error", "control", "write failed");
        let b = line("info", "sleep", "inverters off");
        let extra = parse_pairs("deployment.environment=home, host.name=garage");
        let v: serde_json::Value =
            serde_json::from_str(&otlp_body(&[&a, &b], &meta(), &extra)).unwrap();
        let rl = &v["resourceLogs"][0];
        let res = rl["resource"]["attributes"].as_array().unwrap();
        let get = |k: &str| {
            res.iter()
                .find(|a| a["key"] == k)
                .map(|a| a["value"]["stringValue"].clone())
        };
        assert_eq!(get("service.name").unwrap(), "emaldo-lce");
        assert_eq!(get("service.version").unwrap(), "0.24.0");
        assert_eq!(get("deployment.environment").unwrap(), "home");
        // A configured attribute replaces the built-in one, not duplicates it.
        assert_eq!(get("host.name").unwrap(), "garage");
        assert_eq!(res.iter().filter(|a| a["key"] == "host.name").count(), 1);
        let recs = rl["scopeLogs"][0]["logRecords"].as_array().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0]["timeUnixNano"], "1797069600000000000");
        assert_eq!(recs[0]["severityNumber"], 17);
        assert_eq!(recs[0]["severityText"], "ERROR");
        assert_eq!(recs[0]["body"]["stringValue"], "[control] write failed");
        assert_eq!(recs[0]["attributes"][0]["key"], "source");
        assert_eq!(recs[1]["severityNumber"], 9);
    }

    #[test]
    fn header_pairs_keep_base64_padding() {
        assert_eq!(
            parse_pairs("Authorization=Basic dXNlcjpwdw==, x-key = abc ,=skip,bad"),
            vec![
                (
                    "Authorization".to_string(),
                    "Basic dXNlcjpwdw==".to_string()
                ),
                ("x-key".to_string(), "abc".to_string())
            ]
        );
        assert!(parse_pairs("").is_empty());
    }

    /// Posts a sample batch with the real HTTP code to a live collector:
    /// `OTLP_TEST_URL=http://127.0.0.1:4318 cargo test -- --ignored live_otlp`.
    #[test]
    #[ignore]
    fn live_otlp_collector_accepts_the_batch() {
        let url = std::env::var("OTLP_TEST_URL").expect("OTLP_TEST_URL");
        let t = Target::parse(&url).expect("url");
        let a = line("warn", "can", "pack 1-1: charge MOS open");
        let b = line("info", "sleep", "inverters off");
        let body = otlp_body(
            &[&a, &b],
            &meta(),
            &parse_pairs("deployment.environment=test"),
        );
        post(&t, "/v1/logs", "application/json", &[], &body, false)
            .expect("collector accepts the batch");
    }

    #[test]
    fn min_level_orders_the_driver_levels() {
        assert!(rank("error") > rank("warn"));
        assert!(rank("warn") > rank("info"));
        assert!(rank("info") > rank("debug"));
    }

    #[test]
    fn an_unset_sink_keeps_nothing_and_a_set_one_filters_by_level() {
        let off = Settings {
            target: None,
            min_level: "info".into(),
            headers: vec![],
            resource: vec![],
        };
        let on = Settings {
            target: Target::parse("http://127.0.0.1:9"),
            min_level: "warn".into(),
            headers: vec![],
            resource: vec![],
        };
        let mut s = Sink::new();
        s.offer(&off, Some(&Arc::new(line("error", "x", "y"))));
        assert!(s.backlog.is_empty());
        s.offer(&on, Some(&Arc::new(line("info", "x", "dropped"))));
        s.offer(&on, Some(&Arc::new(line("warn", "x", "kept"))));
        assert_eq!(s.backlog.len(), 1);
        s.offer(&off, None);
        assert!(s.backlog.is_empty());
    }
}
