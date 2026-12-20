// SPDX-License-Identifier: GPL-3.0-only
//
// OCPP 1.6J (JSON over WebSocket) for a central system that controls one
// charge point, such as a Zaptec Go or Pro. This module is the protocol only:
// frames, the charge point's messages and the central system's commands. The
// WebSocket transport is in `ocpp_server.rs`.
//
// Units follow the OCPP defaults where the charge point omits a unit: power
// in W, current in A, energy in Wh. Everything stored here is in kWh, W and A.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The only sub-protocol this central system speaks.
pub const SUBPROTOCOL: &str = "ocpp1.6";

/// Heartbeat interval told to the charge point, s. Zaptec's own default is
/// 120-240 s; the charge point is only ever considered offline after a missed
/// heartbeat, so the exact value is not critical.
pub const HEARTBEAT_INTERVAL_S: u64 = 120;

/// One OCPP frame, as in the spec: [2, id, action, payload] for a call,
/// [3, id, payload] for a result, [4, id, code, description, details] for an error.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Call {
        id: String,
        action: String,
        payload: Value,
    },
    Result {
        id: String,
        payload: Value,
    },
    Error {
        id: String,
        code: String,
        description: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum ParseError {
    NotJson,
    NotAFrame,
}

pub fn parse_frame(text: &str) -> Result<Frame, ParseError> {
    let v: Value = serde_json::from_str(text).map_err(|_| ParseError::NotJson)?;
    let arr = v.as_array().ok_or(ParseError::NotAFrame)?;
    let id = arr
        .get(1)
        .and_then(Value::as_str)
        .ok_or(ParseError::NotAFrame)?
        .to_string();
    match (arr.first().and_then(Value::as_u64), arr.len()) {
        (Some(2), 4) => Ok(Frame::Call {
            id,
            action: arr[2].as_str().ok_or(ParseError::NotAFrame)?.to_string(),
            payload: arr[3].clone(),
        }),
        (Some(3), 3) => Ok(Frame::Result {
            id,
            payload: arr[2].clone(),
        }),
        (Some(4), 4..=5) => Ok(Frame::Error {
            id,
            code: arr[2].as_str().unwrap_or("GenericError").to_string(),
            description: arr[3].as_str().unwrap_or("").to_string(),
        }),
        _ => Err(ParseError::NotAFrame),
    }
}

pub fn encode_call(id: &str, action: &str, payload: &Value) -> String {
    json!([2, id, action, payload]).to_string()
}

pub fn encode_result(id: &str, payload: &Value) -> String {
    json!([3, id, payload]).to_string()
}

pub fn encode_error(id: &str, code: &str, description: &str) -> String {
    json!([4, id, code, description, {}]).to_string()
}

/// A failed request: the OCPP error code and a short reason.
#[derive(Debug, PartialEq)]
pub struct CallError {
    pub code: &'static str,
    pub description: String,
}

/// The transaction state that must outlive a reconnect and a driver restart.
/// `last_issued` is the highest transaction id given out, so new ids never
/// repeat; `open` is the transaction the charge point still holds, if any.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionState {
    pub last_issued: i64,
    pub open: Option<i64>,
    /// The car has finished its charge in the open transaction. Saved, so the
    /// wait survives a driver restart.
    #[serde(default)]
    pub finished: bool,
}

/// What the central system knows about its charge point, from its messages.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ChargePoint {
    pub vendor: String,
    pub model: String,
    pub serial_number: String,
    pub firmware_version: String,
    pub booted: bool,
    /// Status of connector 0, the box itself (OCPP 1.6 reports it too).
    pub main_status: String,
    pub connector_status: String,
    pub transaction_id: Option<i64>,
    /// The car has finished its charge in the open transaction (see
    /// `mark_session_finished`).
    pub session_finished: bool,
    pub meter: Meter,
    next_transaction_id: i64,
}

/// The latest readings of the charge point during the session.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Meter {
    /// Power drawn by the car, W.
    pub power_w: Option<f64>,
    /// Energy since the start of the charge point's register, kWh.
    pub energy_kwh: Option<f64>,
    /// Current per phase L1-L3, A.
    pub current_a: [Option<f64>; 3],
    /// What the charge point is currently allowed to draw, A.
    pub current_offered_a: Option<f64>,
    /// Power the charge point is allowed to draw, W.
    pub power_offered_w: Option<f64>,
}

impl ChargePoint {
    /// A charge point that starts from a saved transaction state.
    pub fn with_transactions(state: TransactionState) -> ChargePoint {
        ChargePoint {
            transaction_id: state.open,
            session_finished: state.finished,
            next_transaction_id: state.last_issued,
            ..ChargePoint::default()
        }
    }

    pub fn transactions(&self) -> TransactionState {
        TransactionState {
            last_issued: self.next_transaction_id,
            open: self.transaction_id,
            finished: self.session_finished,
        }
    }

    /// The car has finished its charge. The transaction stays open, so the
    /// charge point can deliver again when the car asks (a preheat, say)
    /// without a new start. The mark ends with the transaction.
    pub fn mark_session_finished(&mut self) {
        if self.transaction_id.is_some() {
            self.session_finished = true;
        }
    }

    /// A new connection keeps the open transaction and the id counter: the
    /// charge point still holds the transaction after a reconnect. Meter
    /// readings belong to the old connection and are cleared.
    pub fn new_connection(&mut self) {
        self.meter = Meter::default();
    }

    /// Answer a request from the charge point. `now_rfc3339` is the current
    /// UTC time, passed in so the logic stays testable.
    pub fn handle(
        &mut self,
        action: &str,
        payload: &Value,
        now_rfc3339: &str,
    ) -> Result<Value, CallError> {
        match action {
            "BootNotification" => {
                self.vendor = str_field(payload, "chargePointVendor");
                self.model = str_field(payload, "chargePointModel");
                self.serial_number = str_field(payload, "chargePointSerialNumber");
                self.firmware_version = str_field(payload, "firmwareVersion");
                self.booted = true;
                Ok(json!({
                    "currentTime": now_rfc3339,
                    "interval": HEARTBEAT_INTERVAL_S,
                    "status": "Accepted",
                }))
            }
            "Heartbeat" => Ok(json!({ "currentTime": now_rfc3339 })),
            "StatusNotification" => {
                // Connector 0 is the box itself (Zaptec sends both); keep its
                // status apart so it cannot mask the charging connector's.
                let connector = payload
                    .get("connectorId")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                let status = str_field(payload, "status");
                if connector == 0 {
                    self.main_status = status;
                } else {
                    self.connector_status = status;
                }
                Ok(json!({}))
            }
            "Authorize" => Ok(json!({ "idTagInfo": { "status": "Accepted" } })),
            "StartTransaction" => {
                self.next_transaction_id += 1;
                let id = self.next_transaction_id;
                self.transaction_id = Some(id);
                self.session_finished = false;
                self.meter = Meter::default();
                Ok(json!({
                    "transactionId": id,
                    "idTagInfo": { "status": "Accepted" },
                }))
            }
            "StopTransaction" => {
                // Only the transaction we know about may end the session.
                if payload.get("transactionId").and_then(Value::as_i64) == self.transaction_id {
                    self.transaction_id = None;
                    self.session_finished = false;
                    self.clear_live_readings();
                }
                Ok(json!({ "idTagInfo": { "status": "Accepted" } }))
            }
            "MeterValues" => {
                self.record_meter_values(payload);
                Ok(json!({}))
            }
            // Informational only: acknowledge it so the charge point does not
            // retry the event over and over (a CallError makes it resend).
            "SecurityEventNotification" => Ok(json!({})),
            other => Err(CallError {
                code: "NotImplemented",
                description: format!("{other} is not supported by this central system"),
            }),
        }
    }

    /// Power, current and offered current only mean something while a charge
    /// runs. The charge point sends its closing readings just before it stops
    /// the transaction and then nothing more, so without this the last power
    /// would stay on screen, and in the fuse calculation (house load = grid
    /// minus the car), until the next start. The energy register is a running
    /// total, not a live value, and stays.
    fn clear_live_readings(&mut self) {
        self.meter = Meter {
            energy_kwh: self.meter.energy_kwh,
            ..Meter::default()
        };
    }

    /// Keep the newest reading of each measurand. Values without a
    /// recognised measurand or unit are ignored, not guessed at.
    fn record_meter_values(&mut self, payload: &Value) {
        let Some(blocks) = payload.get("meterValue").and_then(Value::as_array) else {
            return;
        };
        for block in blocks {
            let Some(samples) = block.get("sampledValue").and_then(Value::as_array) else {
                continue;
            };
            for sample in samples {
                self.apply_sample(sample);
            }
        }
    }

    fn apply_sample(&mut self, sample: &Value) {
        let Some(raw) = sample.get("value").and_then(Value::as_str) else {
            return;
        };
        let Ok(value) = raw.trim().parse::<f64>() else {
            return;
        };
        let measurand = sample
            .get("measurand")
            .and_then(Value::as_str)
            .unwrap_or("Energy.Active.Import.Register");
        let unit = sample.get("unit").and_then(Value::as_str);
        let phase = sample.get("phase").and_then(Value::as_str);
        match measurand {
            "Power.Active.Import" if phase.is_none() => {
                // Default unit W; some charge points send kW.
                if let Some(w) = to_watts(value, unit) {
                    self.meter.power_w = Some(w);
                }
            }
            "Energy.Active.Import.Register" => {
                if let Some(kwh) = to_kwh(value, unit) {
                    self.meter.energy_kwh = Some(kwh);
                }
            }
            "Current.Import" => {
                if let Some(index) = phase.and_then(phase_index) {
                    if unit_is(unit, "A") {
                        self.meter.current_a[index] = Some(value);
                    }
                }
            }
            "Current.Offered" => {
                if unit_is(unit, "A") {
                    self.meter.current_offered_a = Some(value);
                }
            }
            "Power.Offered" => {
                if let Some(w) = to_watts(value, unit) {
                    self.meter.power_offered_w = Some(w);
                }
            }
            _ => {}
        }
    }
}

fn str_field(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// `L1-N`, `L2-N`, `L3-N` (or plain `L1`..`L3`) to an index 0..=2.
fn phase_index(phase: &str) -> Option<usize> {
    match phase.trim_end_matches("-N") {
        "L1" => Some(0),
        "L2" => Some(1),
        "L3" => Some(2),
        _ => None,
    }
}

/// True when the unit is missing (OCPP default) or is `want`. Any other unit is
/// refused, so a value in an unknown unit is never stored as if it were `want`.
fn unit_is(unit: Option<&str>, want: &str) -> bool {
    unit.is_none_or(|u| u == want)
}

fn to_watts(value: f64, unit: Option<&str>) -> Option<f64> {
    match unit {
        None | Some("W") => Some(value),
        Some("kW") => Some(value * 1000.0),
        Some(_) => None,
    }
}

fn to_kwh(value: f64, unit: Option<&str>) -> Option<f64> {
    match unit {
        None | Some("Wh") => Some(value / 1000.0),
        Some("kWh") => Some(value),
        Some(_) => None,
    }
}

/// Limit the charge point to `limit_a` per phase. `TxDefaultProfile` applies
/// without a transaction and holds until replaced. `start` is the RFC-3339
/// time the schedule starts: the Zaptec rejects a profile without it
/// (FormationViolation), although OCPP 1.6 makes it optional.
pub fn set_charging_profile(
    connector_id: u32,
    limit_a: u32,
    phases: u32,
    profile_id: i32,
    start: &str,
) -> (String, Value) {
    (
        "SetChargingProfile".into(),
        json!({
            "connectorId": connector_id,
            "csChargingProfiles": {
                "chargingProfileId": profile_id,
                "stackLevel": 0,
                "chargingProfilePurpose": "TxDefaultProfile",
                "chargingProfileKind": "Absolute",
                "chargingSchedule": {
                    "startSchedule": start,
                    "chargingRateUnit": "A",
                    "chargingSchedulePeriod": [
                        { "startPeriod": 0, "limit": limit_a, "numberPhases": phases }
                    ],
                },
            },
        }),
    )
}

pub fn remote_start(connector_id: u32, id_tag: &str) -> (String, Value) {
    (
        "RemoteStartTransaction".into(),
        json!({ "connectorId": connector_id, "idTag": id_tag }),
    )
}

/// Stops the session the central system knows about, if any.
pub fn remote_stop(transaction_id: i64) -> (String, Value) {
    (
        "RemoteStopTransaction".into(),
        json!({ "transactionId": transaction_id }),
    )
}

/// The limit, A, a SetChargingProfile call sets in its first period; None for
/// any other call. A limit of 0 is how the driver pauses a charge.
/// (Ported from @klaparp.)
pub fn profile_limit(action: &str, payload: &Value) -> Option<u32> {
    if action != "SetChargingProfile" {
        return None;
    }
    let limit = payload
        .pointer("/csChargingProfiles/chargingSchedule/chargingSchedulePeriod/0/limit")?
        .as_f64()?;
    Some(limit.max(0.0).round() as u32)
}

/// A short log line for a MeterValues call: the time and the newest value of
/// each measurand, with its phase and unit. The raw frame is long and gets
/// clipped in the log before the energy reading, so the session's energy
/// could not be read from it. (Ported from @klaparp.)
pub fn meter_summary(payload: &Value) -> String {
    let mut time = String::new();
    let mut parts: Vec<(String, String)> = Vec::new();
    for block in payload
        .get("meterValue")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(t) = block.get("timestamp").and_then(Value::as_str) {
            time = t.to_string();
        }
        for sample in block
            .get("sampledValue")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = sample
                .get("measurand")
                .and_then(Value::as_str)
                .unwrap_or("Energy.Active.Import.Register");
            let label = match sample.get("phase").and_then(Value::as_str) {
                Some(phase) => format!("{name}.{phase}"),
                None => name.to_string(),
            };
            let value = sample.get("value").and_then(Value::as_str).unwrap_or("?");
            let unit = sample.get("unit").and_then(Value::as_str).unwrap_or("");
            let text = format!("{value}{unit}");
            match parts.iter_mut().find(|(l, _)| *l == label) {
                Some(part) => part.1 = text,
                None => parts.push((label, text)),
            }
        }
    }
    let values: Vec<String> = parts
        .iter()
        .map(|(label, text)| format!("{label}={text}"))
        .collect();
    format!("t={time} {}", values.join(" "))
}

/// Sets one OCPP configuration key (Core profile). Zaptec's Go defaults
/// `MeterValueSampleInterval` to 0: nothing but transaction events arrives
/// unless the central system asks for a sample interval.
pub fn change_configuration(key: &str, value: &str) -> (String, Value) {
    (
        "ChangeConfiguration".into(),
        json!({ "key": key, "value": value }),
    )
}

/// Asks the charge point to send one message now (RemoteTrigger profile,
/// which the Zaptec Go/Go2 and Pro support). Used to pull fresh
/// `MeterValues` while a session runs.
pub fn trigger_message(connector_id: u32, message: &str) -> (String, Value) {
    (
        "TriggerMessage".into(),
        json!({ "connectorId": connector_id, "requestedMessage": message }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-10T12:00:00Z";

    #[test]
    fn a_meter_values_call_is_summarised_with_its_energy() {
        let payload = json!({
            "connectorId": 1,
            "meterValue": [{
                "timestamp": "2026-12-20T00:51:21Z",
                "sampledValue": [
                    { "context": "Sample.Periodic", "measurand": "Power.Active.Import", "unit": "W", "value": "1712.5" },
                    { "context": "Sample.Periodic", "measurand": "Current.Import", "phase": "L1", "unit": "A", "value": "6.9" },
                    { "context": "Sample.Periodic", "measurand": "Current.Offered", "unit": "A", "value": "13" },
                    { "context": "Sample.Periodic", "measurand": "Energy.Active.Import.Register", "unit": "Wh", "value": "18407872" },
                ]
            }]
        });
        let line = meter_summary(&payload);
        assert!(line.starts_with("t=2026-12-20T00:51:21Z "), "{line}");
        for part in [
            "Power.Active.Import=1712.5W",
            "Current.Import.L1=6.9A",
            "Current.Offered=13A",
            "Energy.Active.Import.Register=18407872Wh",
        ] {
            assert!(line.contains(part), "{part} missing from {line}");
        }
        assert!(line.len() < 200, "short enough for one log line: {line}");
    }

    #[test]
    fn only_a_charging_profile_has_a_limit() {
        let profile = set_charging_profile(1, 0, 3, 1, "2026-12-20T00:51:41Z");
        assert_eq!(profile_limit(&profile.0, &profile.1), Some(0));
        let profile = set_charging_profile(1, 13, 3, 1, "2026-12-20T00:51:41Z");
        assert_eq!(profile_limit(&profile.0, &profile.1), Some(13));
        let stop = remote_stop(7);
        assert_eq!(profile_limit(&stop.0, &stop.1), None);
    }

    #[test]
    fn parses_call_result_and_error_frames() {
        let call = parse_frame(r#"[2,"42","Heartbeat",{}]"#).unwrap();
        assert_eq!(
            call,
            Frame::Call {
                id: "42".into(),
                action: "Heartbeat".into(),
                payload: json!({})
            }
        );
        assert_eq!(
            parse_frame(r#"[3,"42",{"currentTime":"x"}]"#).unwrap(),
            Frame::Result {
                id: "42".into(),
                payload: json!({ "currentTime": "x" })
            }
        );
        assert_eq!(
            parse_frame(r#"[4,"42","NotImplemented","nope",{}]"#).unwrap(),
            Frame::Error {
                id: "42".into(),
                code: "NotImplemented".into(),
                description: "nope".into()
            }
        );
    }

    #[test]
    fn rejects_bad_frames() {
        assert_eq!(parse_frame("not json"), Err(ParseError::NotJson));
        assert_eq!(parse_frame(r#"{"a":1}"#), Err(ParseError::NotAFrame));
        assert_eq!(parse_frame(r#"[2,"1"]"#), Err(ParseError::NotAFrame));
        assert_eq!(parse_frame(r#"[9,"1",{}]"#), Err(ParseError::NotAFrame));
    }

    #[test]
    fn encodes_frames_that_parse_back() {
        let text = encode_call("7", "Heartbeat", &json!({}));
        assert!(matches!(parse_frame(&text), Ok(Frame::Call { .. })));
        let text = encode_result("7", &json!({ "status": "Accepted" }));
        assert!(matches!(parse_frame(&text), Ok(Frame::Result { .. })));
        let text = encode_error("7", "InternalError", "boom");
        assert!(matches!(parse_frame(&text), Ok(Frame::Error { .. })));
    }

    #[test]
    fn boot_is_accepted_with_heartbeat_interval() {
        let mut cp = ChargePoint::default();
        let reply = cp
            .handle(
                "BootNotification",
                &json!({ "chargePointVendor": "Zaptec", "chargePointModel": "Go" }),
                NOW,
            )
            .unwrap();
        assert_eq!(reply["status"], "Accepted");
        assert_eq!(reply["interval"], HEARTBEAT_INTERVAL_S);
        assert!(cp.booted);
        assert_eq!(cp.vendor, "Zaptec");
        assert_eq!(cp.model, "Go");
    }

    #[test]
    fn transactions_get_increasing_ids_and_stop_only_the_known_one() {
        let mut cp = ChargePoint::default();
        let first = cp
            .handle("StartTransaction", &json!({ "connectorId": 1 }), NOW)
            .unwrap();
        assert_eq!(first["transactionId"], 1);
        assert_eq!(cp.transaction_id, Some(1));
        // A stop for another transaction leaves this one running.
        cp.handle("StopTransaction", &json!({ "transactionId": 99 }), NOW)
            .unwrap();
        assert_eq!(cp.transaction_id, Some(1));
        cp.handle("StopTransaction", &json!({ "transactionId": 1 }), NOW)
            .unwrap();
        assert_eq!(cp.transaction_id, None);
        let second = cp
            .handle("StartTransaction", &json!({ "connectorId": 1 }), NOW)
            .unwrap();
        assert_eq!(second["transactionId"], 2);
    }

    #[test]
    fn meter_values_are_stored_in_app_units() {
        let mut cp = ChargePoint::default();
        cp.handle(
            "MeterValues",
            &json!({
                "connectorId": 1,
                "meterValue": [{
                    "timestamp": NOW,
                    "sampledValue": [
                        { "value": "6200", "measurand": "Power.Active.Import", "unit": "W" },
                        { "value": "1.5", "measurand": "Power.Active.Import", "unit": "kW" },
                        { "value": "12345", "measurand": "Energy.Active.Import.Register", "unit": "Wh" },
                        { "value": "9.1", "measurand": "Current.Import", "phase": "L1-N", "unit": "A" },
                        { "value": "9.0", "measurand": "Current.Import", "phase": "L2-N", "unit": "A" },
                        { "value": "8.8", "measurand": "Current.Offered", "unit": "A" },
                        { "value": "6000", "measurand": "Power.Offered", "unit": "W" }
                    ]
                }]
            }),
            NOW,
        )
        .unwrap();
        // The later sample of the same measurand wins: 1.5 kW.
        assert_eq!(cp.meter.power_w, Some(1500.0));
        assert_eq!(cp.meter.energy_kwh, Some(12.345));
        assert_eq!(cp.meter.current_a, [Some(9.1), Some(9.0), None]);
        assert_eq!(cp.meter.current_offered_a, Some(8.8));
        assert_eq!(cp.meter.power_offered_w, Some(6000.0));
    }

    #[test]
    fn unknown_units_are_not_guessed() {
        let mut cp = ChargePoint::default();
        let sample = json!({ "value": "5", "measurand": "Power.Active.Import", "unit": "Wh" });
        cp.apply_sample(&sample);
        assert_eq!(cp.meter.power_w, None);
        let sample =
            json!({ "value": "5", "measurand": "Current.Import", "phase": "L1-N", "unit": "kA" });
        cp.apply_sample(&sample);
        assert_eq!(cp.meter.current_a, [None, None, None]);
    }

    #[test]
    fn connector_zero_status_does_not_mask_the_charging_connector() {
        let mut cp = ChargePoint::default();
        cp.handle(
            "StatusNotification",
            &json!({ "connectorId": 1, "status": "Charging" }),
            NOW,
        )
        .unwrap();
        cp.handle(
            "StatusNotification",
            &json!({ "connectorId": 0, "status": "Available" }),
            NOW,
        )
        .unwrap();
        assert_eq!(cp.connector_status, "Charging");
        assert_eq!(cp.main_status, "Available");
    }

    #[test]
    fn unsupported_actions_get_not_implemented() {
        let mut cp = ChargePoint::default();
        let err = cp.handle("DataTransfer", &json!({}), NOW).unwrap_err();
        assert_eq!(err.code, "NotImplemented");
    }

    #[test]
    fn charging_profile_limits_current_per_phase() {
        let (action, payload) = set_charging_profile(1, 10, 3, 5, "2026-12-18T23:00:00Z");
        assert_eq!(action, "SetChargingProfile");
        let schedule = &payload["csChargingProfiles"]["chargingSchedule"];
        assert_eq!(
            schedule["startSchedule"], "2026-12-18T23:00:00Z",
            "required by Zaptec"
        );
        assert_eq!(schedule["chargingRateUnit"], "A");
        assert_eq!(schedule["chargingSchedulePeriod"][0]["limit"], 10);
        assert_eq!(schedule["chargingSchedulePeriod"][0]["numberPhases"], 3);
        assert_eq!(
            payload["csChargingProfiles"]["chargingProfilePurpose"],
            "TxDefaultProfile"
        );
    }

    #[test]
    fn remote_commands_carry_their_ids() {
        assert_eq!(
            remote_start(1, "tag").1,
            json!({ "connectorId": 1, "idTag": "tag" })
        );
        assert_eq!(remote_stop(4).1, json!({ "transactionId": 4 }));
    }

    #[test]
    fn a_reconnect_keeps_the_open_transaction_and_the_id_counter() {
        let mut cp = ChargePoint::default();
        cp.handle("StartTransaction", &json!({"connectorId": 1}), NOW)
            .unwrap();
        cp.new_connection();
        assert_eq!(
            cp.transactions(),
            TransactionState {
                last_issued: 1,
                open: Some(1),
                finished: false
            }
        );
    }

    #[test]
    fn transaction_ids_continue_after_a_restore() {
        let mut cp = ChargePoint::with_transactions(TransactionState {
            last_issued: 5,
            open: None,
            finished: false,
        });
        let reply = cp
            .handle("StartTransaction", &json!({"connectorId": 1}), NOW)
            .unwrap();
        assert_eq!(reply["transactionId"], 6);
        assert_eq!(
            cp.transactions(),
            TransactionState {
                last_issued: 6,
                open: Some(6),
                finished: false
            }
        );
    }

    #[test]
    fn a_finished_session_stays_open_until_its_transaction_ends() {
        let mut cp = ChargePoint::default();
        cp.handle("StartTransaction", &json!({"connectorId": 1}), NOW)
            .unwrap();
        cp.mark_session_finished();
        assert_eq!(
            cp.transactions(),
            TransactionState {
                last_issued: 1,
                open: Some(1),
                finished: true
            }
        );
        cp.new_connection();
        assert!(cp.session_finished, "a reconnect keeps the mark");
        cp.handle("StopTransaction", &json!({"transactionId": 1}), NOW)
            .unwrap();
        assert!(!cp.session_finished, "the mark ends with the transaction");
        assert_eq!(
            cp.transactions(),
            TransactionState {
                last_issued: 1,
                open: None,
                finished: false
            }
        );
    }

    #[test]
    fn nothing_is_finished_without_an_open_transaction_or_after_a_new_start() {
        let mut cp = ChargePoint::default();
        cp.mark_session_finished();
        assert!(
            !cp.session_finished,
            "no open transaction, nothing to finish"
        );
        cp.handle("StartTransaction", &json!({"connectorId": 1}), NOW)
            .unwrap();
        assert!(!cp.session_finished, "a new transaction starts unfinished");
    }

    #[test]
    fn a_saved_finished_mark_is_restored_and_an_old_file_reads_as_unfinished() {
        let cp = ChargePoint::with_transactions(TransactionState {
            last_issued: 3,
            open: Some(3),
            finished: true,
        });
        assert!(cp.session_finished);
        let old: TransactionState = serde_json::from_str(r#"{"last_issued":2,"open":2}"#).unwrap();
        assert_eq!(
            old,
            TransactionState {
                last_issued: 2,
                open: Some(2),
                finished: false
            }
        );
    }

    /// Closing samples followed by StopTransaction: power 1556 W must not stay
    /// on screen (or in the house-load balance) after the session ends.
    fn closing_readings() -> Value {
        json!({
            "connectorId": 1,
            "meterValue": [{
                "timestamp": NOW,
                "sampledValue": [
                    { "context": "Transaction.End", "value": "1556.4", "measurand": "Power.Active.Import", "unit": "W" },
                    { "context": "Transaction.End", "value": "6.8", "measurand": "Current.Import", "phase": "L1", "unit": "A" },
                    { "context": "Transaction.End", "value": "12", "measurand": "Current.Offered", "unit": "A" },
                    { "context": "Transaction.End", "value": "6000", "measurand": "Power.Offered", "unit": "W" },
                    { "context": "Transaction.End", "value": "18402", "measurand": "Energy.Active.Import.Register", "unit": "Wh" }
                ]
            }]
        })
    }

    #[test]
    fn live_readings_end_with_the_transaction_but_the_energy_total_stays() {
        let mut cp = ChargePoint::default();
        cp.handle("StartTransaction", &json!({ "connectorId": 1 }), NOW)
            .unwrap();
        cp.handle("MeterValues", &closing_readings(), NOW).unwrap();
        assert_eq!(cp.meter.power_w, Some(1556.4));
        cp.handle("StopTransaction", &json!({ "transactionId": 1 }), NOW)
            .unwrap();
        assert_eq!(cp.meter.power_w, None);
        assert_eq!(cp.meter.current_a, [None, None, None]);
        assert_eq!(cp.meter.current_offered_a, None);
        assert_eq!(cp.meter.power_offered_w, None);
        assert_eq!(cp.meter.energy_kwh, Some(18.402));
    }

    #[test]
    fn a_stop_for_another_transaction_keeps_the_readings() {
        let mut cp = ChargePoint::default();
        cp.handle("StartTransaction", &json!({ "connectorId": 1 }), NOW)
            .unwrap();
        cp.handle("MeterValues", &closing_readings(), NOW).unwrap();
        cp.handle("StopTransaction", &json!({ "transactionId": 99 }), NOW)
            .unwrap();
        assert_eq!(cp.meter.power_w, Some(1556.4));
        assert_eq!(cp.meter.current_offered_a, Some(12.0));
    }

    #[test]
    fn security_events_are_acknowledged_not_rejected() {
        let mut cp = ChargePoint::default();
        let payload = json!({ "type": "FirmwareUpdated", "timestamp": NOW });
        assert_eq!(
            cp.handle("SecurityEventNotification", &payload, NOW)
                .unwrap(),
            json!({})
        );
    }
}
