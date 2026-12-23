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
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use tungstenite::http::StatusCode;
use tungstenite::{Error as WsError, Message};

use crate::ev_transaction;
use crate::ocpp::{self, CallError, ChargePoint, Frame, TransactionState, SUBPROTOCOL};

/// Writes a log line with the UTC time in front (ported from @klaparp).
macro_rules! logt {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        eprintln!(
            "{} {}",
            $crate::ocpp_server::now_rfc3339(),
            line
        );
        // The same text (without the time) goes to the web log; stderr is unchanged.
        $crate::eventlog::capture(&line);
    }};
}
/// Like `logt!` but only to stderr: for the lines the `Events` closure reports to
/// the web log already (connect / disconnect), so they appear there once.
macro_rules! logt_stderr {
    ($($arg:tt)*) => {
        eprintln!("{} {}", $crate::ocpp_server::now_rfc3339(), format_args!($($arg)*))
    };
}
pub(crate) use logt;
#[allow(unused_imports)]
pub(crate) use logt_stderr;

/// How often a session checks its command queue while waiting for the charge point.
const POLL: Duration = Duration::from_millis(200);
/// Cap on remembered unanswered call ids (diagnostics + pause tracking).
const PENDING_CALLS: usize = 64;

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
    /// The start-up settings were sent on this connection.
    configured: bool,
    /// The charge point's last answer to RemoteStartTransaction was not
    /// "Accepted" (or was an error). Cleared by the next accepted start.
    start_refused: bool,
    /// Ids of the calls sent that set a limit of 0 A (a pause) and are not answered yet.
    pause_calls: Vec<String>,
    /// The charge point answered a 0 A limit with anything but "Accepted" (or an error).
    /// Cleared by the next accepted one, and on a new connection.
    pause_refused: bool,
    /// Where the transaction state is saved; None keeps it in memory only (tests).
    state_dir: Option<PathBuf>,
}

/// Longest payload written to the log; a MeterValues frame can be long.
const LOG_PAYLOAD_CHARS: usize = 400;

fn clip(text: &str) -> String {
    if text.chars().count() <= LOG_PAYLOAD_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(LOG_PAYLOAD_CHARS).collect();
    format!("{head}...")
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

    /// The charge point's state, for tests that set its readings directly.
    #[cfg(test)]
    pub fn point_mut(&mut self) -> &mut ChargePoint {
        &mut self.point
    }

    pub fn start_refused(&self) -> bool {
        self.start_refused
    }

    /// The charge point refused to pause with a 0 A limit, so a pause has to be a stop.
    pub fn pause_refused(&self) -> bool {
        self.pause_refused
    }

    /// For tests: a charge point is connected (its commands go nowhere).
    #[cfg(test)]
    pub fn connect_for_test(&mut self) {
        let (outbox, _inbox) = mpsc::channel();
        self.attach(outbox);
    }

    /// For tests: a charge point is connected, and its commands can be read.
    #[cfg(test)]
    pub fn connect_for_test_rx(&mut self) -> mpsc::Receiver<String> {
        let (outbox, inbox) = mpsc::channel();
        self.attach(outbox);
        inbox
    }

    /// The charge point refused a 0 A limit — either explicitly, or by
    /// answering "Accepted" and keeping the previous current offered.
    pub fn mark_pause_refused(&mut self) {
        self.pause_refused = true;
    }

    /// Takes `id` out of the unanswered pauses; true when it was one.
    fn take_pause_call(&mut self, id: &str) -> bool {
        let Some(at) = self.pause_calls.iter().position(|call| call == id) else {
            return false;
        };
        self.pause_calls.remove(at);
        true
    }

    /// A link that starts from the transaction state saved in `dir`, and saves
    /// every change to it there.
    pub fn with_state_dir(dir: PathBuf) -> Link {
        let state = ev_transaction::load(&dir);
        Link {
            point: ChargePoint::with_transactions(state),
            state_dir: Some(dir),
            ..Link::default()
        }
    }

    /// A link that starts from `state`, without saving it.
    #[cfg(test)]
    pub fn restored(state: TransactionState) -> Link {
        Link {
            point: ChargePoint::with_transactions(state),
            ..Link::default()
        }
    }

    /// Answers a request from the charge point. A change of the transaction
    /// state is saved before the answer is sent, so an id given out is never
    /// lost.
    fn handle_call(
        &mut self,
        action: &str,
        payload: &Value,
        now: &str,
    ) -> Result<Value, CallError> {
        let before = self.point.transactions();
        let result = self.point.handle(action, payload, now);
        self.save_if_changed(before);
        result
    }

    fn save_if_changed(&self, before: TransactionState) {
        let after = self.point.transactions();
        if before == after {
            return;
        }
        if let Some(dir) = &self.state_dir {
            if let Err(err) = ev_transaction::save(dir, after) {
                eprintln!("ocpp: cannot save the transaction state: {err}");
            }
        }
    }

    /// The car has finished its charge in the open transaction. Saved like any
    /// other change of the transaction state, so the wait survives a restart.
    pub fn mark_session_finished(&mut self) {
        let before = self.point.transactions();
        self.point.mark_session_finished();
        self.save_if_changed(before);
    }

    /// Records the charge point's answer to a call we sent.
    fn answered(&mut self, id: &str, payload: &Value) -> Option<(String, Option<String>)> {
        let was_pause = self.take_pause_call(id);
        let action = self.take_pending(id)?;
        let status = payload
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string);
        logt!(
            "ocpp: < {id} {action} result {}",
            clip(&payload.to_string())
        );
        if action == "RemoteStartTransaction" {
            self.start_refused = status.as_deref() != Some("Accepted");
        }
        if was_pause {
            self.pause_refused = status.as_deref() != Some("Accepted");
            if self.pause_refused {
                logt!("ocpp: the charge point refused a 0 A limit: a pause will end the session instead");
            }
        }
        Some((action, status))
    }

    /// Records a call the charge point could not carry out.
    fn failed(&mut self, id: &str, code: &str, description: &str) -> String {
        let was_pause = self.take_pause_call(id);
        let action = self.take_pending(id).unwrap_or_else(|| "call".into());
        if action == "RemoteStartTransaction" {
            self.start_refused = true;
        }
        if was_pause {
            self.pause_refused = true;
            logt!(
                "ocpp: the charge point refused a 0 A limit: a pause will end the session instead"
            );
        }
        format!("charge point rejected {action} (call {id}): {code} {description}")
    }

    /// The settings this driver asks of the charge point once per connection.
    /// Not tied to the BootNotification: a charge point that stays connected
    /// across a driver restart may not send one again.
    pub fn startup_commands(&mut self) -> Vec<(String, Value)> {
        if self.configured || self.outbox.is_none() {
            return Vec::new();
        }
        self.configured = true;
        vec![
            ocpp::change_configuration(METER_SAMPLE_INTERVAL.0, METER_SAMPLE_INTERVAL.1),
            ocpp::change_configuration(METER_SAMPLED_DATA.0, METER_SAMPLED_DATA.1),
        ]
    }

    /// Queue a command for the charge point. False when none is connected.
    pub fn command(&mut self, (action, payload): (String, Value)) -> bool {
        let Some(outbox) = &self.outbox else {
            return false;
        };
        self.next_call += 1;
        let id = self.next_call.to_string();
        if self.pending.len() >= PENDING_CALLS {
            self.pending.clear(); // answers lost across a flaky link; diagnostics only
        }
        if ocpp::profile_limit(&action, &payload) == Some(0) {
            if self.pause_calls.len() >= PENDING_CALLS {
                self.pause_calls.remove(0);
            }
            self.pause_calls.push(id.clone());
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
        // A new connection replaces an old one that has not noticed yet, but
        // the charge point still holds its open transaction.
        self.session += 1;
        self.outbox = Some(outbox);
        self.point.new_connection();
        self.pending.clear();
        self.pause_calls.clear();
        self.configured = false;
        self.start_refused = false;
        self.pause_refused = false;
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
    logt_stderr!("ocpp: charge point connected");
    loop {
        // Commands first, so a queued stop is not delayed by a busy charge point.
        let mut outgoing_ok = true;
        while let Ok(text) = rx.try_recv() {
            logt!("ocpp: sending command to charge point: {text}");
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
    logt_stderr!("ocpp: charge point disconnected");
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
            // and error fields of a StatusNotification, for instance. A
            // MeterValues frame is long and was cut before its energy reading,
            // so log a one-line summary of its newest values instead.
            let detail = if action == "MeterValues" {
                ocpp::meter_summary(&payload)
            } else {
                let raw = payload.to_string();
                raw.chars().take(300).collect()
            };
            logt!("ocpp: received {action} from charge point: {detail}");
            let (reply, startup) = {
                let mut link = lock(link);
                let now = now_rfc3339();
                match link.handle_call(&action, &payload, &now) {
                    Ok(result) => {
                        let booted = action == "BootNotification"
                            && result.get("status").and_then(Value::as_str) == Some("Accepted");
                        let startup = if booted {
                            link.startup_commands()
                        } else {
                            Vec::new()
                        };
                        (ocpp::encode_result(&id, &result), startup)
                    }
                    Err(err) => (
                        ocpp::encode_error(&id, err.code, &err.description),
                        Vec::new(),
                    ),
                }
            };
            if !ws.send(Message::Text(reply.into())).is_ok() {
                return false;
            }
            if !startup.is_empty() {
                let mut link = lock(link);
                for command in startup {
                    link.command(command);
                }
            }
            true
        }
        Ok(Frame::Result { id, payload }) => {
            // Answer to one of our calls: log anything the charge point
            // refused (a Rejected profile or trigger is invisible otherwise).
            let answered = lock(link).answered(&id, &payload);
            if let Some((action, Some(status))) = answered {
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
            let message = lock(link).failed(&id, &code, &description);
            events("warn", &message);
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
        assert!(lock(&link).command(crate::ocpp::set_charging_profile(
            1,
            10,
            3,
            1,
            "2026-12-18T23:00:00Z"
        )));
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
        assert!(lock(&link).command(crate::ocpp::set_charging_profile(
            1,
            10,
            3,
            1,
            "2026-12-18T23:00:00Z"
        )));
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

    #[test]
    fn a_reconnect_keeps_the_open_transaction_in_the_link() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        link.handle_call(
            "StartTransaction",
            &serde_json::json!({"connectorId": 1}),
            "t",
        )
        .unwrap();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert_eq!(link.point().transaction_id, Some(1));
    }

    #[test]
    fn a_saved_transaction_survives_a_driver_restart_and_ids_do_not_repeat() {
        let dir = std::env::temp_dir().join(format!("lce-link-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = Link::with_state_dir(dir.clone());
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        link.handle_call(
            "StartTransaction",
            &serde_json::json!({"connectorId": 1}),
            "t",
        )
        .unwrap();
        drop(link);

        let mut restarted = Link::with_state_dir(dir.clone());
        assert_eq!(
            restarted.point().transaction_id,
            Some(1),
            "the open transaction is known again"
        );
        let (tx, _rx) = mpsc::channel();
        restarted.attach(tx);
        restarted
            .handle_call(
                "StopTransaction",
                &serde_json::json!({"transactionId": 1}),
                "t",
            )
            .unwrap();
        restarted
            .handle_call(
                "StartTransaction",
                &serde_json::json!({"connectorId": 1}),
                "t",
            )
            .unwrap();
        assert_eq!(
            restarted.point().transactions().last_issued,
            2,
            "the id counter continues"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_mark_is_saved_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("lce-link-finished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut link = Link::with_state_dir(dir.clone());
        link.handle_call(
            "StartTransaction",
            &serde_json::json!({"connectorId": 1}),
            "t",
        )
        .unwrap();
        link.mark_session_finished();
        drop(link);

        let restarted = Link::with_state_dir(dir.clone());
        assert_eq!(restarted.point().transaction_id, Some(1));
        assert!(
            restarted.point().session_finished,
            "the wait is known again after a restart"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_remote_start_is_remembered_until_one_is_accepted() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(link.command(crate::ocpp::remote_start(1, "tag")));
        link.answered("1", &serde_json::json!({"status": "Rejected"}));
        assert!(link.start_refused());
        assert!(link.command(crate::ocpp::remote_start(1, "tag")));
        link.answered("2", &serde_json::json!({"status": "Accepted"}));
        assert!(!link.start_refused());
    }

    #[test]
    fn a_call_error_on_remote_start_counts_as_refused() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(link.command(crate::ocpp::remote_start(1, "tag")));
        link.failed("1", "FormationViolation", "bad field");
        assert!(link.start_refused());
    }

    #[test]
    fn a_refused_zero_limit_means_a_pause_has_to_be_a_stop() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(!link.pause_refused());
        // A normal limit that is refused says nothing about pausing.
        assert!(link.command(crate::ocpp::set_charging_profile(
            1,
            10,
            3,
            1,
            "2026-12-20T00:00:00Z"
        )));
        link.answered("1", &serde_json::json!({"status": "Rejected"}));
        assert!(!link.pause_refused());
        // A 0 A limit that is refused does.
        assert!(link.command(crate::ocpp::set_charging_profile(
            1,
            0,
            3,
            1,
            "2026-12-20T00:00:00Z"
        )));
        link.answered("2", &serde_json::json!({"status": "Rejected"}));
        assert!(link.pause_refused());
        // One that is accepted later clears it.
        assert!(link.command(crate::ocpp::set_charging_profile(
            1,
            0,
            3,
            1,
            "2026-12-20T00:00:00Z"
        )));
        link.answered("3", &serde_json::json!({"status": "Accepted"}));
        assert!(!link.pause_refused());
        // A CallError on a 0 A limit sets it, and a new connection clears it.
        assert!(link.command(crate::ocpp::set_charging_profile(
            1,
            0,
            3,
            1,
            "2026-12-20T00:00:00Z"
        )));
        link.failed("4", "FormationViolation", "bad field");
        assert!(link.pause_refused());
        let (tx, _rx2) = mpsc::channel();
        link.attach(tx);
        assert!(!link.pause_refused());
    }

    #[test]
    fn an_answer_to_another_call_does_not_change_the_start_state() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(link.command(crate::ocpp::remote_start(1, "tag")));
        assert!(link.command(crate::ocpp::set_charging_profile(
            1,
            10,
            3,
            1,
            "2026-12-19T00:00:00Z"
        )));
        link.answered("2", &serde_json::json!({"status": "Accepted"}));
        link.answered("1", &serde_json::json!({"status": "Rejected"}));
        assert!(link.start_refused());
    }

    #[test]
    fn a_new_connection_forgets_an_old_refusal() {
        let mut link = Link::default();
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(link.command(crate::ocpp::remote_start(1, "tag")));
        link.answered("1", &serde_json::json!({"status": "Rejected"}));
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert!(!link.start_refused());
    }

    #[test]
    fn start_up_settings_are_sent_once_per_connection() {
        let mut link = Link::default();
        assert!(link.startup_commands().is_empty(), "not connected yet");
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        let sent = link.startup_commands();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "ChangeConfiguration");
        assert_eq!(sent[0].1["key"], "MeterValueSampleInterval");
        assert!(link.startup_commands().is_empty(), "once per connection");
        let (tx, _rx) = mpsc::channel();
        link.attach(tx);
        assert_eq!(link.startup_commands().len(), 2, "re-armed on reconnect");
    }
}
