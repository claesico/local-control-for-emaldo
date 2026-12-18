// SPDX-License-Identifier: GPL-3.0-only
//
// WebSocket side of the OCPP central system. The charge point connects to this
// listener (ws://, LAN only), and each connection is served on its own thread.
// The shared link holds the one charge point's state and a queue for commands.
//
// Security: OCPP security profile 1 (HTTP Basic auth) when a password is set.
// Without one any device on the LAN can start and stop charging, so the
// password should be set.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tungstenite::http::StatusCode;
use tungstenite::{Error as WsError, Message};

use crate::ocpp::{self, ChargePoint, Frame, SUBPROTOCOL};

/// How often a session checks its command queue while waiting for the charge point.
const POLL: Duration = Duration::from_millis(200);

/// Sample interval asked of the charge point at boot, s. The Zaptec Go
/// defaults `MeterValueSampleInterval` to 0 (disabled), leaving the fuse
/// watch blind during a session.
pub const METER_SAMPLE_INTERVAL: (&str, &str) = ("MeterValueSampleInterval", "10");
/// What to sample. All four measurands are documented as supported by the
/// Zaptec Go/Go2 and Pro; a charge point that refuses the whole list is
/// logged by the result watcher below.
pub const METER_SAMPLED_DATA: (&str, &str) = (
    "MeterValuesSampledData",
    "Energy.Active.Import.Register,Power.Active.Import,Current.Import,Current.Offered",
);

/// The charge point's state and the way to reach it.
#[derive(Default)]
pub struct Link {
    point: ChargePoint,
    /// Queue of the session that is currently connected, if any.
    outbox: Option<mpsc::Sender<String>>,
    /// Identifies the current session, so that a stale session cannot detach a newer one.
    session: u64,
    next_call: u64,
    /// Open calls by id, to judge the charge point's answers.
    pending: std::collections::HashMap<String, String>,
}

pub type SharedLink = Arc<Mutex<Link>>;

pub fn lock(link: &SharedLink) -> MutexGuard<'_, Link> {
    // A panicked session must not stop the control loop from reading the state.
    link.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Link {
    pub fn connected(&self) -> bool {
        self.outbox.is_some()
    }

    pub fn point(&self) -> &ChargePoint {
        &self.point
    }

    /// Queue a command for the charge point. False when none is connected.
    pub fn command(&mut self, (action, payload): (String, Value)) -> bool {
        let Some(outbox) = &self.outbox else {
            return false;
        };
        self.next_call += 1;
        let id = self.next_call.to_string();
        if self.pending.len() > 64 {
            self.pending.clear(); // answers lost across a flaky link; diagnostics only
        }
        self.pending.insert(id.clone(), action.clone());
        let text = ocpp::encode_call(&id, &action, &payload);
        outbox.send(text).is_ok()
    }

    /// Forgets and returns the action a call id stood for (diagnostics).
    fn take_pending(&mut self, id: &str) -> Option<String> {
        self.pending.remove(id)
    }

    fn attach(&mut self, outbox: mpsc::Sender<String>) -> u64 {
        // A new connection replaces an old one that has not noticed yet.
        self.session += 1;
        self.outbox = Some(outbox);
        self.point = ChargePoint::default();
        self.pending.clear();
        self.session
    }

    fn detach(&mut self, session: u64) {
        if self.session == session {
            self.outbox = None;
        }
    }
}

/// Reports what happens on the link to the driver's event log: a level
/// ("info", "warn") and a message.
pub type Events = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct ServerConfig {
    pub port: u16,
    /// Password for HTTP Basic auth (security profile 1). Empty means no auth.
    pub password: Option<String>,
}

/// Start listening in background threads and return the bound port (useful when
/// the config asks for port 0). Fails only if the port cannot be bound.
pub fn spawn(config: ServerConfig, link: SharedLink, events: Events) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("0.0.0.0", config.port))?;
    let port = listener.local_addr()?.port();
    thread::Builder::new()
        .name("ocpp-accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let link = Arc::clone(&link);
                        let password = config.password.clone();
                        let events = Arc::clone(&events);
                        let spawned = thread::Builder::new()
                            .name("ocpp-session".into())
                            .spawn(move || serve(stream, &link, password.as_deref(), &events));
                        if let Err(e) = spawned {
                            eprintln!("ocpp: cannot start a session thread: {e}");
                        }
                    }
                    Err(e) => eprintln!("ocpp: accept failed: {e}"),
                }
            }
        })?;
    Ok(port)
}

fn serve(stream: std::net::TcpStream, link: &SharedLink, password: Option<&str>, events: &Events) {
    let peer = stream
        .peer_addr()
        .map_or_else(|_| "unknown address".to_string(), |a| a.to_string());
    let mut ws = match tungstenite::accept_hdr(stream, |req: &Request, resp: Response| {
        handshake(req, resp, password, &peer, events)
    }) {
        Ok(ws) => ws,
        Err(e) => {
            events(
                "warn",
                &format!("charge point from {peer}: handshake failed: {e}"),
            );
            eprintln!("ocpp: handshake refused: {e}");
            return;
        }
    };
    let (tx, rx) = mpsc::channel::<String>();
    let session = lock(link).attach(tx);
    if ws.get_mut().set_read_timeout(Some(POLL)).is_err() {
        eprintln!("ocpp: cannot poll the socket; closing");
        lock(link).detach(session);
        return;
    }
    events("info", &format!("charge point connected from {peer}"));
    eprintln!("{} ocpp: charge point connected", now_rfc3339());
    loop {
        // Commands first, so a queued stop is not delayed by a busy charge point.
        let mut outgoing_ok = true;
        while let Ok(text) = rx.try_recv() {
            eprintln!(
                "{} ocpp: sending command to charge point: {text}",
                now_rfc3339()
            );
            if ws.send(Message::Text(text.into())).is_err() {
                outgoing_ok = false;
                break;
            }
        }
        if !outgoing_ok {
            break;
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if !handle_text(&mut ws, link, text.as_str(), events) {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(WsError::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                eprintln!("{} ocpp: connection ended: {e}", now_rfc3339());
                break;
            }
        }
    }
    // Send a WebSocket close frame so the charge point knows the connection
    // ended cleanly. Zaptec Go 2 documents that it will NOT re-send
    // BootNotification on reconnect unless it received a close frame first.
    let _ = ws.send(Message::Close(None));
    lock(link).detach(session);
    events("info", "charge point disconnected");
    eprintln!("{} ocpp: charge point disconnected", now_rfc3339());
}

/// Answer one frame from the charge point. False when the connection must close.
fn handle_text(
    ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
    link: &SharedLink,
    text: &str,
    events: &Events,
) -> bool {
    match ocpp::parse_frame(text) {
        Ok(Frame::Call {
            id,
            action,
            payload,
        }) => {
            // The payload is what the charge point actually said: the status
            // and error fields of a StatusNotification, for instance. Long
            // payloads (MeterValues) are cut so the log stays readable.
            let detail = payload.to_string();
            let detail: String = detail.chars().take(300).collect();
            eprintln!(
                "{} ocpp: received {action} from charge point: {detail}",
                now_rfc3339()
            );
            let (reply, booted) = {
                let mut link = lock(link);
                let now = now_rfc3339();
                match link.point.handle(&action, &payload, &now) {
                    Ok(result) => {
                        let booted = action == "BootNotification"
                            && result.get("status").and_then(Value::as_str) == Some("Accepted");
                        (ocpp::encode_result(&id, &result), booted)
                    }
                    Err(err) => (ocpp::encode_error(&id, err.code, &err.description), false),
                }
            };
            if !ws.send(Message::Text(reply.into())).is_ok() {
                return false;
            }
            if booted {
                // A charge point whose default is silence must be told to
                // sample: without these the fuse watch and the power figures
                // have nothing to work from during a session.
                let mut link = lock(link);
                link.command(ocpp::change_configuration(
                    METER_SAMPLE_INTERVAL.0,
                    METER_SAMPLE_INTERVAL.1,
                ));
                link.command(ocpp::change_configuration(
                    METER_SAMPLED_DATA.0,
                    METER_SAMPLED_DATA.1,
                ));
            }
            true
        }
        Ok(Frame::Result { id, payload }) => {
            // Answer to one of our calls: log anything the charge point
            // refused (a Rejected profile or trigger is invisible otherwise).
            let action = lock(link).take_pending(&id);
            if let (Some(action), Some(status)) =
                (action, payload.get("status").and_then(Value::as_str))
            {
                if status != "Accepted" {
                    events("warn", &format!("charge point answered {action}: {status}"));
                }
            }
            true
        }
        Ok(Frame::Error {
            id,
            code,
            description,
        }) => {
            let action = lock(link)
                .take_pending(&id)
                .unwrap_or_else(|| "call".into());
            events(
                "warn",
                &format!("charge point rejected {action} ({id}): {code} {description}"),
            );
            true
        }
        Err(_) => {
            // A frame we cannot read is ignored: closing would drop a charging session.
            eprintln!("ocpp: ignored a frame that is not OCPP-J");
            true
        }
    }
}

pub(crate) fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Accept the connection. The OCPP 1.6 sub-protocol is selected when the charge
/// point offers it. A charge point that offers none is still accepted (its
/// firmware does this), and the fact is logged. The password is checked when set.
fn handshake(
    req: &Request,
    mut resp: Response,
    password: Option<&str>,
    peer: &str,
    events: &Events,
) -> Result<Response, ErrorResponse> {
    // Zaptec appends the charger serial to the URL in upper case (for example
    // /zaptec/ZAP130375). The path does not select the charge point; logging
    // it shows which device connected and what it asked for.
    events(
        "info",
        &format!(
            "charge point from {peer} requested path {}",
            req.uri().path()
        ),
    );
    let offered: Vec<String> = req
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::to_string)
        .collect();
    let offers_ocpp = offered
        .iter()
        .any(|list| list.split(',').any(|p| p.trim() == SUBPROTOCOL));
    if offers_ocpp {
        resp.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            SUBPROTOCOL.parse().expect("valid header"),
        );
    } else {
        let shown = if offered.is_empty() {
            "nothing".to_string()
        } else {
            offered.join(", ")
        };
        events(
            "warn",
            &format!("charge point from {peer} did not offer {SUBPROTOCOL} (offered: {shown}); accepted anyway"),
        );
    }
    if let Some(expected) = password {
        let presented = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(basic_password);
        if presented.as_deref() != Some(expected) {
            events(
                "warn",
                &format!("charge point from {peer} sent the wrong password; refused"),
            );
            return Err(reject(StatusCode::UNAUTHORIZED));
        }
    }
    Ok(resp)
}

fn reject(status: StatusCode) -> ErrorResponse {
    let mut resp = ErrorResponse::new(None);
    *resp.status_mut() = status;
    resp
}

/// The password from an `Authorization: Basic base64(user:password)` value.
/// The user name is not checked: the charge box identity is not part of the secret.
fn basic_password(header: &str) -> Option<String> {
    let encoded = header.strip_prefix("Basic ")?.trim();
    let decoded = String::from_utf8(base64_decode(encoded)?).ok()?;
    decoded
        .split_once(':')
        .map(|(_, password)| password.to_string())
}

/// Standard base64 with padding. Returns None on any character outside the alphabet.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for c in input.bytes() {
        if c == b'=' {
            break;
        }
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_auth_password_is_read_from_the_header() {
        // "charger:secret" in base64
        assert_eq!(
            basic_password("Basic Y2hhcmdlcjpzZWNyZXQ=").as_deref(),
            Some("secret")
        );
        assert_eq!(basic_password("Bearer abc"), None);
        assert_eq!(basic_password("Basic !!!"), None);
        // No colon: there is no password to compare.
        assert_eq!(basic_password("Basic Y2hhcmdlcg=="), None);
    }

    #[test]
    fn base64_decodes_padding_and_plain_input() {
        assert_eq!(base64_decode("TWFu"), Some(b"Man".to_vec()));
        assert_eq!(base64_decode("TWE="), Some(b"Ma".to_vec()));
        assert_eq!(base64_decode("TQ=="), Some(b"M".to_vec()));
        assert_eq!(base64_decode("T@=="), None);
    }

    #[test]
    fn a_charge_point_boots_and_receives_a_command_over_websocket() {
        use tungstenite::client::IntoClientRequest;
        let link: SharedLink = Arc::new(Mutex::new(Link::default()));
        let port = spawn(
            ServerConfig {
                port: 0,
                password: Some("secret".into()),
            },
            Arc::clone(&link),
            silent(),
        )
        .expect("bind a free port");
        let mut request = format!("ws://127.0.0.1:{port}/CP1")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, SUBPROTOCOL.parse().unwrap());
        request
            .headers_mut()
            .insert(AUTHORIZATION, "Basic Y2hhcmdlcjpzZWNyZXQ=".parse().unwrap());
        let (mut client, response) = tungstenite::connect(request).expect("handshake accepted");
        assert_eq!(
            response.headers().get(SEC_WEBSOCKET_PROTOCOL).unwrap(),
            SUBPROTOCOL
        );

        let boot = r#"[2,"b1","BootNotification",{"chargePointVendor":"Zaptec","chargePointModel":"Go 2"}]"#;
        client.send(Message::Text(boot.into())).unwrap();
        let Message::Text(reply) = client.read().unwrap() else {
            panic!("expected text")
        };
        let reply: Value = serde_json::from_str(reply.as_str()).unwrap();
        assert_eq!(reply[0], 3);
        assert_eq!(reply[2]["status"], "Accepted");
        assert!(lock(&link).connected());
        assert_eq!(lock(&link).point().model, "Go 2");

        // An accepted boot is followed by the sampling the charge point needs.
        let mut asked = Vec::new();
        for _ in 0..2 {
            let Message::Text(cfg) = client.read().unwrap() else {
                panic!("expected text")
            };
            asked.push(cfg.to_string());
        }
        assert!(
            asked.iter().any(|m| m.contains("MeterValueSampleInterval")),
            "{asked:?}"
        );
        assert!(
            asked.iter().any(|m| m.contains("MeterValuesSampledData")),
            "{asked:?}"
        );

        // A command from the control loop reaches the charge point.
        assert!(lock(&link).command(crate::ocpp::set_charging_profile(1, 10, 3, 1)));
        let Message::Text(command) = client.read().unwrap() else {
            panic!("expected text")
        };
        assert!(
            command.as_str().contains("SetChargingProfile"),
            "{}",
            command.as_str()
        );

        // A wrong password is refused before the upgrade.
        let mut bad = format!("ws://127.0.0.1:{port}/CP1")
            .into_client_request()
            .unwrap();
        bad.headers_mut()
            .insert(SEC_WEBSOCKET_PROTOCOL, SUBPROTOCOL.parse().unwrap());
        bad.headers_mut()
            .insert(AUTHORIZATION, "Basic Y2hhcmdlcjp3cm9uZw==".parse().unwrap());
        assert!(tungstenite::connect(bad).is_err());

        client.close(None).ok();
    }

    fn silent() -> Events {
        Arc::new(|_: &str, _: &str| {})
    }

    #[test]
    fn a_refused_call_reaches_the_event_log() {
        let link: SharedLink = Arc::new(Mutex::new(Link::default()));
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&log);
        let events: Events = Arc::new(move |level: &str, message: &str| {
            sink.lock().unwrap().push(format!("{level} {message}"))
        });
        let port = spawn(
            ServerConfig {
                port: 0,
                password: None,
            },
            Arc::clone(&link),
            events,
        )
        .expect("bind a free port");
        use tungstenite::client::IntoClientRequest;
        let (mut client, _) = tungstenite::connect(
            format!("ws://127.0.0.1:{port}/CP")
                .into_client_request()
                .unwrap(),
        )
        .expect("handshake accepted");
        let boot =
            r#"[2,"b1","BootNotification",{"chargePointVendor":"Zaptec","chargePointModel":"Go"}]"#;
        client.send(Message::Text(boot.into())).unwrap();
        client.read().unwrap(); // boot reply
        client.read().unwrap(); // boot-queued ChangeConfiguration
        client.read().unwrap(); // boot-queued ChangeConfiguration
        assert!(lock(&link).command(crate::ocpp::set_charging_profile(1, 10, 3, 1)));
        let Message::Text(command) = client.read().unwrap() else {
            panic!("expected text")
        };
        let id = serde_json::from_str::<Value>(command.as_str()).unwrap()[1]
            .as_str()
            .unwrap()
            .to_string();
        client
            .send(Message::Text(
                format!(r#"[3,"{id}",{{"status":"Rejected"}}]"#).into(),
            ))
            .unwrap();
        let mut refused = false;
        for _ in 0..50 {
            if log
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("SetChargingProfile: Rejected"))
            {
                refused = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(refused, "event log: {:?}", log.lock().unwrap());
        client.close(None).ok();
    }

    #[test]
    fn a_charge_point_that_offers_no_subprotocol_is_still_accepted() {
        let link: SharedLink = Arc::new(Mutex::new(Link::default()));
        let port = spawn(
            ServerConfig {
                port: 0,
                password: None,
            },
            Arc::clone(&link),
            silent(),
        )
        .expect("bind a free port");
        use tungstenite::client::IntoClientRequest;
        let request = format!("ws://127.0.0.1:{port}/zaptec-go")
            .into_client_request()
            .unwrap();
        let (mut client, response) = tungstenite::connect(request).expect("handshake accepted");
        assert!(response.headers().get(SEC_WEBSOCKET_PROTOCOL).is_none());
        let boot =
            r#"[2,"b1","BootNotification",{"chargePointVendor":"Zaptec","chargePointModel":"Go"}]"#;
        client.send(Message::Text(boot.into())).unwrap();
        let Message::Text(reply) = client.read().unwrap() else {
            panic!("expected text")
        };
        assert!(reply.as_str().starts_with("[3,"), "{}", reply.as_str());
        assert!(lock(&link).connected());
        client.close(None).ok();
    }

    #[test]
    fn commands_need_a_connected_charge_point() {
        let mut link = Link::default();
        assert!(!link.command(crate::ocpp::remote_stop(1)));
        let (tx, rx) = mpsc::channel();
        let session = link.attach(tx);
        assert!(link.command(crate::ocpp::remote_stop(1)));
        let sent = rx.try_recv().expect("queued");
        assert!(
            sent.starts_with("[2,\"1\",\"RemoteStopTransaction\""),
            "{sent}"
        );
        // A stale session cannot detach a newer one.
        link.detach(session + 1);
        assert!(link.connected());
        link.detach(session);
        assert!(!link.connected());
    }
}
