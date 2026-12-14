// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// External solar inverter (AC side) over Modbus TCP: SolarEdge / SunSpec here,
// Growatt in extpv/growatt.rs. The user picks the make in the settings.
//
// Read-only by construction: the only function codes ever sent are FC03 and
// FC04 (read holding / input registers). The values are shown to the user;
// they do not enter the battery's own PV or load figures.
//
// SunSpec register addresses are the map at base 40000 (zero-based) that
// SolarEdge inverters publish: common block at 40000, inverter model
// 101/102/103 at 40069.
//
// SolarEdge accepts only a limited number of Modbus TCP connections, so one
// connection is kept open and reused.

mod growatt;

use crate::config::{ExternalPvConfig, ExternalPvKind, Store as ConfigStore};
use crate::telemetry::{now_unix, ExternalPvState};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const BASE: u16 = 40000;
/// 40000..=40109: common block plus the inverter model up to its status.
const BLOCK_LEN: u16 = 110;
const FC_READ_HOLDING: u8 = 0x03;
const FC_READ_INPUT: u8 = 0x04;
const POLL_SECS: u64 = 10;
const RETRY_SECS: u64 = 30;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

// Offsets from BASE.
const MANUFACTURER: std::ops::Range<usize> = 4..20;
const MODEL: std::ops::Range<usize> = 20..36;
const INVERTER_DID: usize = 69;
const AC_POWER: usize = 83;
const AC_ENERGY: usize = 93;
const DC_POWER: usize = 100;
const STATUS: usize = 107;

/// SunSpec "not implemented" markers.
const NOT_AVAILABLE_I16: u16 = 0x8000;

/// One decoded reading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub model: String,
    pub ac_power_w: f64,
    pub dc_power_w: f64,
    pub lifetime_kwh: f64,
    pub status: String,
}

/// Value of an int16 register with its scale factor in the next register.
fn scaled_i16(regs: &[u16], at: usize) -> f64 {
    let (raw, scale) = (regs[at], regs[at + 1]);
    if raw == NOT_AVAILABLE_I16 || scale == NOT_AVAILABLE_I16 {
        return 0.0;
    }
    f64::from(raw as i16) * 10f64.powi(i32::from(scale as i16))
}

fn text(regs: &[u16]) -> String {
    let bytes: Vec<u8> = regs
        .iter()
        .flat_map(|r| r.to_be_bytes())
        .take_while(|b| *b != 0)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn status_name(code: u16) -> String {
    match code {
        1 => "off".into(),
        2 => "sleeping".into(),
        3 => "starting".into(),
        4 => "producing".into(),
        5 => "limited (throttled)".into(),
        6 => "shutting down".into(),
        7 => "fault".into(),
        8 => "standby".into(),
        other => format!("status {other}"),
    }
}

/// Decode the SunSpec register block read from `BASE`.
pub fn decode(regs: &[u16]) -> Result<Reading, String> {
    if regs.len() < BLOCK_LEN as usize {
        return Err("short register block".into());
    }
    if text(&regs[0..2]) != "SunS" {
        return Err("not a SunSpec device (no SunS marker at 40000)".into());
    }
    if !(101..=103).contains(&regs[INVERTER_DID]) {
        return Err(format!("unsupported SunSpec model {}", regs[INVERTER_DID]));
    }
    let energy_wh = (u32::from(regs[AC_ENERGY]) << 16) | u32::from(regs[AC_ENERGY + 1]);
    let energy_scale = i32::from(regs[AC_ENERGY + 2] as i16).clamp(-10, 10);
    Ok(Reading {
        model: format!("{} {}", text(&regs[MANUFACTURER]), text(&regs[MODEL]))
            .trim()
            .to_string(),
        ac_power_w: scaled_i16(regs, AC_POWER),
        dc_power_w: scaled_i16(regs, DC_POWER),
        lifetime_kwh: f64::from(energy_wh) * 10f64.powi(energy_scale) / 1000.0,
        status: status_name(regs[STATUS]),
    })
}

/// Minimal Modbus TCP client for the two register reads.
struct Client {
    stream: TcpStream,
    transaction: u16,
    /// Index into `growatt::MAPS` once one has answered with data; forgotten
    /// with the connection.
    growatt_map: Option<usize>,
}

impl Client {
    fn connect(host: &str, port: u16) -> Result<Client, String> {
        let address = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {host}: {e}"))?
            .next()
            .ok_or_else(|| format!("no address for {host}"))?;
        let stream = TcpStream::connect_timeout(&address, IO_TIMEOUT)
            .map_err(|e| format!("cannot connect to {host}:{port}: {e}"))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .and_then(|_| stream.set_write_timeout(Some(IO_TIMEOUT)))
            .map_err(|e| e.to_string())?;
        Ok(Client {
            stream,
            transaction: 0,
            growatt_map: None,
        })
    }

    fn read(&mut self, function: u8, unit: u8, start: u16, count: u16) -> Result<Vec<u16>, String> {
        self.transaction = self.transaction.wrapping_add(1);
        let mut request = Vec::with_capacity(12);
        request.extend_from_slice(&self.transaction.to_be_bytes());
        request.extend_from_slice(&[0, 0, 0, 6, unit, function]);
        request.extend_from_slice(&start.to_be_bytes());
        request.extend_from_slice(&count.to_be_bytes());
        self.stream
            .write_all(&request)
            .map_err(|e| format!("send failed: {e}"))?;

        let mut header = [0u8; 7];
        self.stream
            .read_exact(&mut header)
            .map_err(|e| format!("no answer: {e}"))?;
        let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
        if header[0..2] != self.transaction.to_be_bytes() || !(2..=254).contains(&length) {
            return Err("malformed answer".into());
        }
        let mut body = vec![0u8; length - 1];
        self.stream
            .read_exact(&mut body)
            .map_err(|e| format!("truncated answer: {e}"))?;
        if body[0] == function | 0x80 {
            return Err(format!(
                "inverter refused the read (exception {})",
                body.get(1).unwrap_or(&0)
            ));
        }
        let expected = usize::from(count) * 2;
        if body[0] != function || body.len() != expected + 2 {
            return Err("unexpected answer".into());
        }
        Ok(body[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect())
    }
}

fn poll(client: &mut Option<Client>, cfg: &ExternalPvConfig) -> Result<Reading, String> {
    if client.is_none() {
        *client = Some(Client::connect(cfg.host.trim(), cfg.port)?);
    }
    let result = read_inverter(client.as_mut().expect("connected above"), cfg);
    if result.is_err() {
        *client = None; // start over with a fresh connection
    }
    result
}

fn read_inverter(client: &mut Client, cfg: &ExternalPvConfig) -> Result<Reading, String> {
    match cfg.kind {
        ExternalPvKind::Sunspec => {
            decode(&client.read(FC_READ_HOLDING, cfg.unit_id, BASE, BLOCK_LEN)?)
        }
        ExternalPvKind::Growatt => read_growatt(client, cfg.unit_id),
    }
}

fn read_growatt_map(client: &mut Client, unit: u8, map: &growatt::Map) -> Result<Reading, String> {
    let regs = client.read(FC_READ_INPUT, unit, map.start, map.len)?;
    growatt::decode(map, &regs)
}

/// Use the map found earlier, or try each until one has data. With none, the
/// first answer stands (a new inverter reads all zeros) and the search is
/// repeated at the next poll. A refusal leaves the connection usable.
fn read_growatt(client: &mut Client, unit: u8) -> Result<Reading, String> {
    if let Some(found) = client.growatt_map {
        return read_growatt_map(client, unit, &growatt::MAPS[found]);
    }
    let mut fallback: Option<Result<Reading, String>> = None;
    for (index, map) in growatt::MAPS.iter().enumerate() {
        if index > 0 {
            std::thread::sleep(growatt::REQUEST_GAP);
        }
        let result = read_growatt_map(client, unit, map);
        if result.as_ref().is_ok_and(growatt::has_data) {
            client.growatt_map = Some(index);
            return result;
        }
        if !matches!(fallback, Some(Ok(_))) {
            fallback = Some(result);
        }
    }
    fallback.expect("there is at least one map")
}

/// Background poller. Settings are re-read every cycle, so changes made in
/// the web UI apply without a restart.
pub fn start(config: Arc<ConfigStore>, telem: Arc<crate::telemetry::Store>) {
    std::thread::Builder::new()
        .name("extpv".into())
        .spawn(move || {
            let mut client = None;
            let mut connected_to = ExternalPvConfig::default();
            let mut was_ok = None;
            loop {
                let cfg = config.get().external_pv;
                if cfg != connected_to {
                    client = None;
                    connected_to = cfg.clone();
                    was_ok = None;
                }
                if !cfg.active() {
                    telem.update(|st| st.external_pv = ExternalPvState::default());
                    std::thread::sleep(Duration::from_secs(POLL_SECS));
                    continue;
                }
                let result = poll(&mut client, &cfg);
                let ok = result.is_ok();
                // Log changes only, not every failed poll.
                if was_ok != Some(ok) {
                    match &result {
                        Ok(r) => {
                            telem.add_event("info", "extpv", format!("connected: {}", r.model))
                        }
                        Err(e) => telem.add_event("warn", "extpv", e.clone()),
                    }
                    was_ok = Some(ok);
                }
                telem.update(|st| publish(&mut st.external_pv, result, now_unix()));
                std::thread::sleep(Duration::from_secs(if ok { POLL_SECS } else { RETRY_SECS }));
            }
        })
        .expect("spawn external PV poller");
}

fn publish(state: &mut ExternalPvState, result: Result<Reading, String>, now: u64) {
    state.enabled = true;
    match result {
        Ok(r) => {
            *state = ExternalPvState {
                enabled: true,
                connected: true,
                updated_at: now,
                model: r.model,
                status: r.status,
                ac_power_w: r.ac_power_w,
                dc_power_w: r.dc_power_w,
                lifetime_kwh: r.lifetime_kwh,
                error: String::new(),
            };
        }
        Err(e) => {
            // Never present an old power figure as current.
            state.connected = false;
            state.ac_power_w = 0.0;
            state.dc_power_w = 0.0;
            state.error = e;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn put_text(regs: &mut [u16], value: &str) {
        for (i, chunk) in value.as_bytes().chunks(2).enumerate() {
            regs[i] = u16::from_be_bytes([chunk[0], *chunk.get(1).unwrap_or(&0)]);
        }
    }

    fn block() -> Vec<u16> {
        let mut regs = vec![0u16; BLOCK_LEN as usize];
        put_text(&mut regs[0..2], "SunS");
        put_text(&mut regs[MANUFACTURER], "SolarEdge");
        put_text(&mut regs[MODEL], "SE10K");
        regs[INVERTER_DID] = 103;
        regs[AC_POWER] = 4321;
        regs[AC_POWER + 1] = 0;
        regs[DC_POWER] = 4400;
        regs[DC_POWER + 1] = 0;
        regs[AC_ENERGY] = 0x0012; // 1 234 567 Wh
        regs[AC_ENERGY + 1] = 0xD687;
        regs[STATUS] = 4;
        regs
    }

    #[test]
    fn decodes_an_inverter_block() {
        let r = decode(&block()).unwrap();
        assert_eq!(r.model, "SolarEdge SE10K");
        assert_eq!((r.ac_power_w, r.dc_power_w), (4321.0, 4400.0));
        assert!((r.lifetime_kwh - 1234.567).abs() < 1e-9);
        assert_eq!(r.status, "producing");
    }

    #[test]
    fn applies_scale_factors_and_missing_markers() {
        let mut regs = block();
        regs[AC_POWER + 1] = (-1i16) as u16;
        regs[DC_POWER] = NOT_AVAILABLE_I16;
        let r = decode(&regs).unwrap();
        assert!((r.ac_power_w - 432.1).abs() < 1e-9);
        assert_eq!(r.dc_power_w, 0.0);
    }

    #[test]
    fn rejects_other_devices() {
        assert!(decode(&vec![0u16; BLOCK_LEN as usize]).is_err());
        let mut regs = block();
        regs[INVERTER_DID] = 203; // a meter, not an inverter
        assert!(decode(&regs).is_err());
    }

    #[test]
    fn reads_over_tcp_with_fc03_only_and_reuses_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            for _ in 0..2 {
                let mut request = [0u8; 12];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(request[6..12], [1, FC_READ_HOLDING, 0x9C, 0x40, 0, 110]);
                let data: Vec<u8> = block().iter().flat_map(|r| r.to_be_bytes()).collect();
                let mut answer = request[0..4].to_vec();
                answer.extend_from_slice(&(data.len() as u16 + 3).to_be_bytes());
                answer.extend_from_slice(&[1, FC_READ_HOLDING, data.len() as u8]);
                answer.extend(data);
                socket.write_all(&answer).unwrap();
            }
        });
        let cfg = ExternalPvConfig {
            enabled: true,
            kind: ExternalPvKind::Sunspec,
            host: "127.0.0.1".into(),
            port,
            ..Default::default()
        };
        let mut client = None;
        assert_eq!(poll(&mut client, &cfg).unwrap().ac_power_w, 4321.0);
        assert_eq!(poll(&mut client, &cfg).unwrap().ac_power_w, 4321.0);
        server.join().unwrap();
    }

    /// What the fake inverter does with a read of one register map.
    #[derive(Clone, Copy)]
    enum Answer {
        Refuse,
        /// Register block whose lifetime energy has this low word (tenths of kWh).
        Energy(u16),
    }

    /// Fake Growatt that serves `polls` polls over one connection and returns
    /// the start address of every request, with the readings.
    fn growatt_polls(
        standard: Answer,
        tl_x: Answer,
        polls: usize,
        requests: usize,
    ) -> (Vec<u16>, Vec<Result<Reading, String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut starts = Vec::new();
            for _ in 0..requests {
                let mut request = [0u8; 12];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(request[7], FC_READ_INPUT);
                let start = u16::from_be_bytes([request[8], request[9]]);
                let words = usize::from(u16::from_be_bytes([request[10], request[11]]));
                starts.push(start);
                let (map, answer) = if start == growatt::STANDARD.start {
                    (growatt::STANDARD, standard)
                } else {
                    (growatt::TL_X, tl_x)
                };
                assert_eq!(words, usize::from(map.len));
                let body = match answer {
                    Answer::Refuse => vec![request[6], FC_READ_INPUT | 0x80, 2],
                    Answer::Energy(low) => {
                        let mut regs = vec![0u16; words];
                        // The energy total is the last pair in both maps.
                        regs[words - 1] = low;
                        let mut body = vec![request[6], FC_READ_INPUT, (words * 2) as u8];
                        body.extend(regs.iter().flat_map(|r| r.to_be_bytes()));
                        body
                    }
                };
                let mut reply = request[0..4].to_vec();
                reply.extend_from_slice(&(body.len() as u16).to_be_bytes());
                reply.extend(body);
                socket.write_all(&reply).unwrap();
            }
            starts
        });
        let cfg = ExternalPvConfig {
            enabled: true,
            kind: ExternalPvKind::Growatt,
            host: "127.0.0.1".into(),
            port,
            unit_id: 1,
        };
        let mut client = None;
        let readings = (0..polls).map(|_| poll(&mut client, &cfg)).collect();
        (server.join().unwrap(), readings)
    }

    fn energies(readings: &[Result<Reading, String>]) -> Vec<f64> {
        readings
            .iter()
            .map(|r| r.as_ref().unwrap().lifetime_kwh)
            .collect()
    }

    #[test]
    fn growatt_uses_the_first_map_when_it_has_data() {
        let (starts, readings) = growatt_polls(Answer::Energy(100), Answer::Refuse, 2, 2);
        assert_eq!(starts, [0, 0]);
        assert_eq!(energies(&readings), [10.0, 10.0]);
    }

    #[test]
    fn growatt_finds_the_other_map_and_remembers_it() {
        for standard in [Answer::Refuse, Answer::Energy(0)] {
            let (starts, readings) = growatt_polls(standard, Answer::Energy(50), 2, 3);
            assert_eq!(starts, [0, 3000, 3000]);
            assert_eq!(energies(&readings), [5.0, 5.0]);
        }
    }

    #[test]
    fn a_new_growatt_reading_zeros_is_shown_and_searched_again() {
        let (starts, readings) = growatt_polls(Answer::Energy(0), Answer::Refuse, 2, 4);
        assert_eq!(starts, [0, 3000, 0, 3000]);
        assert_eq!(energies(&readings), [0.0, 0.0]);
    }

    #[test]
    fn a_failed_poll_clears_the_power() {
        let mut state = ExternalPvState::default();
        publish(&mut state, decode(&block()), 100);
        assert!(state.connected && state.ac_power_w > 0.0);
        publish(&mut state, Err("gone".into()), 110);
        assert!(!state.connected);
        assert_eq!((state.ac_power_w, state.updated_at), (0.0, 100));
    }
}
