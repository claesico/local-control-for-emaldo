// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// External solar inverter (AC side) over Modbus TCP: SolarEdge / SunSpec here,
// Huawei SUN2000 here, Growatt in extpv/growatt.rs.
//
// Read-only by construction: the only function codes ever sent are FC03 and
// FC04 (read holding / input registers). Optional planning history uses a
// complete AC snapshot, without rewriting the battery's telemetry.
//
// SunSpec starts at 40000 (zero-based). The inverter may follow other models.
//
// SolarEdge accepts only a limited number of Modbus TCP connections, so one
// connection is kept open and reused.

mod growatt;

use crate::config::{ExternalPvConfig, ExternalPvKind, Store as ConfigStore};
use crate::telemetry::{now_unix, ExternalPvState};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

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

/// Decode SunSpec fields in the conventional 65-register common layout.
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
        if header[0..2] != self.transaction.to_be_bytes()
            || header[2..4] != [0, 0]
            || header[6] != unit
            || !(2..=254).contains(&length)
        {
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
        if body[0] != function || body.len() != expected + 2 || usize::from(body[1]) != expected {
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
        ExternalPvKind::Sunspec => read_sunspec(client, cfg),
        ExternalPvKind::Growatt => read_growatt(client, cfg.unit_id),
        ExternalPvKind::Huawei => {
            let power = client.read(FC_READ_HOLDING, cfg.unit_id, 32080, 2)?;
            let energy = client.read(FC_READ_HOLDING, cfg.unit_id, 32106, 2)?;
            decode_huawei(&power, &energy)
        }
    }
}

// SUN2000 active power is signed W; lifetime yield is in 0.01 kWh.
fn decode_huawei(power: &[u16], energy: &[u16]) -> Result<Reading, String> {
    let pair = |v: &[u16]| match v {
        [hi, lo] => Ok((u32::from(*hi) << 16) | u32::from(*lo)),
        _ => Err("invalid Huawei register pair".to_string()),
    };
    let watts = pair(power)? as i32;
    let yield_raw = pair(energy)?;
    if matches!(watts, i32::MIN | i32::MAX) || yield_raw >= u32::MAX - 1 {
        return Err("Huawei AC measurement unavailable".into());
    }
    Ok(Reading {
        model: "Huawei SUN2000".into(),
        ac_power_w: f64::from(watts),
        lifetime_kwh: f64::from(yield_raw) / 100.0,
        ..Default::default()
    })
}

/// Walk the model chain by declared length. Some devices reject reads
/// spanning models, or even gaps between supported fields within a model.
fn read_sunspec(client: &mut Client, cfg: &ExternalPvConfig) -> Result<Reading, String> {
    let mut read = |start, count| client.read(FC_READ_HOLDING, cfg.unit_id, start, count);
    let mut regs = read(BASE, 2)?;
    if text(&regs) != "SunS" {
        return Err("not a SunSpec device (no SunS marker at 40000)".into());
    }
    regs.extend(read(BASE + 2, 2)?);
    if regs[2] != 1 || regs[3] < 32 {
        return Err("invalid SunSpec common model".into());
    }
    regs.extend(read(BASE + 4, 32)?);
    let mut at = (BASE + 4)
        .checked_add(regs[3])
        .ok_or("SunSpec register overflow")?;
    // Bound the number of requests even for a broken map.
    for _ in 0..64 {
        let data = at.checked_add(2).ok_or("SunSpec register overflow")?;
        let header = read(at, 2)?;
        let (did, len) = (header[0], header[1]);
        if did == u16::MAX || len == 0 {
            break;
        }
        let next = data.checked_add(len).ok_or("SunSpec register overflow")?;
        if (101..=103).contains(&did) {
            // Place only the fields used by decode in its conventional layout.
            regs.resize(BLOCK_LEN as usize, 0);
            regs[INVERTER_DID] = did;
            let fields = [(AC_POWER, 2), (AC_ENERGY, 3), (DC_POWER, 2), (STATUS, 1)];
            for (index, count) in fields {
                let offset = (index - INVERTER_DID - 2) as u16;
                if offset + count > len {
                    return Err("short SunSpec inverter model".into());
                }
                regs[index..index + count as usize].copy_from_slice(&read(data + offset, count)?);
            }
            return sunspec_reading(&regs, cfg.planning_mode());
        }
        at = next;
    }
    Err("SunSpec inverter model not found".into())
}

fn sunspec_reading(regs: &[u16], mode: crate::config::AcPlanning) -> Result<Reading, String> {
    let reading = decode(regs)?;
    // Legacy display can still show the night counter without watts.
    if mode != crate::config::AcPlanning::Off
        && (regs[AC_POWER] == NOT_AVAILABLE_I16
            || !(-10..=10).contains(&(regs[AC_POWER + 1] as i16)))
    {
        return Err("SunSpec AC measurement unavailable".into());
    }
    Ok(reading)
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

// Read each configured source exactly once. Never mix a new reading with a
// cached value from a previous cycle or publish an incomplete sum.
fn collect(
    cfg: &ExternalPvConfig,
    mut read: impl FnMut(usize, &ExternalPvConfig) -> Result<Reading, String>,
) -> Result<Reading, String> {
    let start = Instant::now();
    let mut total = read(0, cfg)?;
    check_power(cfg, total.ac_power_w)?;
    for (index, source) in cfg.additional.iter().enumerate() {
        let mut device = source.as_config();
        device.planning = cfg.planning_mode();
        device.topology_confirmed = cfg.topology_confirmed;
        device.external_limit_w = cfg.external_limit_w;
        let next = read(index + 1, &device).map_err(|e| format!("inverter {}: {e}", index + 2))?;
        check_power(cfg, next.ac_power_w)?;
        total.model.push_str(" + ");
        total.model.push_str(&next.model);
        total.status = format!("{} inverters", index + 2);
        total.ac_power_w += next.ac_power_w;
        total.dc_power_w += next.dc_power_w;
        total.lifetime_kwh += next.lifetime_kwh;
    }
    if !total.ac_power_w.is_finite() || start.elapsed() > Duration::from_secs(POLL_SECS) {
        return Err("invalid or stale external PV snapshot".into());
    }
    check_power(cfg, total.ac_power_w)?;
    Ok(total)
}

fn check_power(cfg: &ExternalPvConfig, w: f64) -> Result<(), String> {
    // Display-only keeps signed AC readings (e.g. Huawei night standby draw);
    // planning requires non-negative generation within the confirmed limit.
    if !w.is_finite()
        || (cfg.planning_mode() != crate::config::AcPlanning::Off
            && (w < 0.0
                || !(1..=1_000_000).contains(&cfg.external_limit_w)
                || w > cfg.external_limit_w as f64))
    {
        return Err("external AC source/total outside configured limit".into());
    }
    Ok(())
}
// Canonical socket identity uses the already established connection; no DNS.
fn claim_peer(
    seen: &mut std::collections::HashSet<(std::net::IpAddr, u16, u8)>,
    peer: std::net::SocketAddr,
    unit: u8,
) -> Result<(), String> {
    let ip = match peer.ip() {
        std::net::IpAddr::V6(v) => v
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(peer.ip()),
        ip => ip,
    };
    if !seen.insert((ip, peer.port(), unit)) {
        return Err("duplicate external PV peer IP/port/unit (alias)".into());
    }
    Ok(())
}

/// Background poller. Settings are re-read every cycle, so changes made in
/// the web UI apply without a restart.
pub fn start(config: Arc<ConfigStore>, telem: Arc<crate::telemetry::Store>) {
    crate::acsolar::register(config.clone());
    std::thread::Builder::new()
        .name("extpv".into())
        .spawn(move || {
            let mut clients = Vec::new();
            let mut connected_to = ExternalPvConfig::default();
            let mut was_ok = None;
            loop {
                let cfg = config.get().external_pv;
                crate::acsolar::configure(&cfg);
                if cfg != connected_to {
                    clients.clear();
                    crate::acsolar::publish(cfg.planning_mode(), None);
                    telem.update(|st| st.external_pv = ExternalPvState::default());
                    connected_to = cfg.clone();
                    was_ok = None;
                }
                if !cfg.active() || !cfg.valid() {
                    if cfg.planning_mode() != crate::config::AcPlanning::Off {
                        crate::acsolar::publish_checked(&cfg, None, true);
                        telem.update(|st| {
                            publish(
                                &mut st.external_pv,
                                Err("invalid external PV topology/configuration".into()),
                                now_unix(),
                            )
                        });
                        if was_ok != Some(false) {
                            telem.add_event(
                                "warn",
                                "extpv",
                                "invalid external PV topology/configuration",
                            );
                        }
                        was_ok = Some(false);
                    } else {
                        telem.update(|st| st.external_pv = ExternalPvState::default());
                    }
                    std::thread::sleep(Duration::from_secs(POLL_SECS));
                    continue;
                }
                clients.resize_with(1 + cfg.additional.len(), || None);
                let mut peers = std::collections::HashSet::new();
                let mut result = collect(&cfg, |i, device| {
                    // Connect first, reject an alias before reading its registers.
                    if clients[i].is_none() {
                        clients[i] = Some(Client::connect(device.host.trim(), device.port)?);
                    }
                    let peer = clients[i]
                        .as_ref()
                        .unwrap()
                        .stream
                        .peer_addr()
                        .map_err(|e| e.to_string())?;
                    claim_peer(&mut peers, peer, device.unit_id)?;
                    let r = poll(&mut clients[i], device)?;
                    if cfg.planning_mode() != crate::config::AcPlanning::Off {
                        let st = telem.current();
                        if let Some(e) = crate::acsolar::measurement_reason(
                            st.load.net_w,
                            st.pv.power_w,
                            r.ac_power_w,
                            0.5,
                            cfg.external_limit_w,
                        ) {
                            return Err(e.into());
                        }
                    }
                    Ok(r)
                });
                if cfg.planning_mode() != crate::config::AcPlanning::Off {
                    let mut st = telem.current();
                    if let Err(e) = crate::acsolar::eligibility(&cfg) {
                        result = Err(e.into());
                    }
                    if let Ok(r) = &result {
                        crate::telemetry::derive_load_with_external(&mut st, r.ac_power_w);
                        let restore = if cfg.planning_mode() == crate::config::AcPlanning::Net {
                            1.0
                        } else {
                            0.0
                        };
                        if let Some(e) = crate::acsolar::derived_reason(&st, restore, r.ac_power_w)
                            .or_else(|| {
                                crate::acsolar::measurement_reason(
                                    st.load.net_w,
                                    st.pv.power_w,
                                    r.ac_power_w,
                                    restore,
                                    cfg.external_limit_w,
                                )
                            })
                        {
                            result = Err(e.into());
                        }
                    }
                }
                let current = config.get().external_pv;
                if current != cfg {
                    crate::acsolar::publish(current.planning_mode(), None);
                    continue;
                }
                crate::acsolar::publish_checked(
                    &cfg,
                    result.as_ref().ok().map(|r| r.ac_power_w),
                    result.is_err(),
                );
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
                telem.update(|st| {
                    publish(&mut st.external_pv, result, now_unix());
                    crate::telemetry::derive_load(st);
                });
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

    // Replay a single day without inventing training history. Counter
    // differences in Wh are converted to quarter-average W for fake registers.
    #[test]
    fn guard_peer_alias_and_source_total_limits() {
        use crate::config::AcPlanning;
        let mut seen = std::collections::HashSet::new();
        claim_peer(&mut seen, "127.0.0.1:502".parse().unwrap(), 1).unwrap();
        assert!(claim_peer(&mut seen, "[::ffff:127.0.0.1]:502".parse().unwrap(), 1).is_err());
        claim_peer(&mut seen, "127.0.0.1:502".parse().unwrap(), 2).unwrap();
        claim_peer(&mut seen, "127.0.0.1:503".parse().unwrap(), 1).unwrap();
        let mut cfg = ExternalPvConfig {
            enabled: true,
            host: "offline.invalid".into(),
            planning: AcPlanning::Net,
            topology_confirmed: true,
            external_limit_w: 5000,
            ..Default::default()
        };
        for w in [f64::NAN, f64::INFINITY, -1.0, 5001.0] {
            assert!(check_power(&cfg, w).is_err());
        }
        assert!(check_power(&cfg, 5000.0).is_ok());
        cfg.additional.push(crate::config::ExternalPvSource {
            host: "second.invalid".into(),
            port: 502,
            unit_id: 1,
            kind: ExternalPvKind::Huawei,
        });
        assert!(collect(&cfg, |_, _| Ok(Reading {
            ac_power_w: 3000.0,
            ..decode(&block()).unwrap()
        }))
        .is_err());
        assert!(collect(&cfg, |i, _| Ok(Reading {
            ac_power_w: if i == 0 { 5001.0 } else { 0.0 },
            ..decode(&block()).unwrap()
        }))
        .is_err());
        assert_eq!(
            collect(&cfg, |_, _| Ok(Reading {
                ac_power_w: 2500.0,
                ..decode(&block()).unwrap()
            }))
            .unwrap()
            .ac_power_w,
            5000.0
        );
    }

    #[test]
    #[ignore = "requires an offline comparison CSV and isolated process"]
    fn solar039_single_day_from_registers() {
        let _guard = crate::acsolar::test_guard();
        use crate::config::{AcPlanning, ExternalPvSource};
        use crate::{acsolar, history, loadforecast};
        let csv =
            std::fs::read_to_string(std::env::var("SOLAR039_COMPARISON_CSV").unwrap()).unwrap();
        let dir = std::env::temp_dir().join(format!("ac-replay-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let cfg = ExternalPvConfig {
            host: "one.invalid".into(),
            enabled: true,
            kind: ExternalPvKind::Sunspec,
            planning: AcPlanning::Net,
            topology_confirmed: true,
            external_limit_w: 20000,
            additional: vec![ExternalPvSource {
                host: "two.invalid".into(),
                kind: ExternalPvKind::Huawei,
                port: 502,
                unit_id: 1,
            }],
            ..Default::default()
        };
        acsolar::configure(&cfg);
        let mut rows = Vec::new();
        let mut sum = 0.0;
        for line in csv.lines().skip(1) {
            let c: Vec<_> = line.split(',').collect();
            let watts = |i: usize| c[i].parse::<f64>().unwrap() * 4.0;
            let t = c[0].parse::<i64>().unwrap();
            let missing = c[6].eq_ignore_ascii_case("true");
            let result = collect(&cfg, |i, device| {
                if missing && i == 1 {
                    return Err("unconfirmed last interval".into());
                }
                if i == 0 {
                    let mut regs = block();
                    regs[AC_POWER] = watts(1) as u16;
                    sunspec_reading(&regs, device.planning_mode())
                } else {
                    decode_huawei(&[0, watts(2) as u16], &[0, 0])
                }
            });
            assert_eq!(result.is_err(), missing);
            let power = result.ok().map(|r| r.ac_power_w);
            acsolar::publish(cfg.planning_mode(), power);
            let s: history::Sample = serde_json::from_value(serde_json::json!({
                "t":t, "load":watts(4), "pv":0, "soc":50, "price":0, "grid":0, "bat":0
            }))
            .unwrap();
            history::append_with_ac(&dir, &s, acsolar::snapshot());
            sum += power.unwrap_or_default() / 4.0;
            rows.push((t, watts(4), watts(5), missing));
        }
        // Stop supplying live watts without changing the configured topology.
        acsolar::publish(cfg.planning_mode(), None);
        let records = history::learning::records(&dir);
        assert_eq!(records.len(), rows.len());
        let f = loadforecast::from_dir_with(&dir, &Default::default());
        assert!(!f.learned);
        let times: Vec<_> = rows.iter().map(|r| r.0).collect();
        let (load, solar) =
            loadforecast::ac_series(Some(&f), &times, 0.0, 0.0, 1.0, &[(times[0], 9999.0)])
                .unwrap();
        for (i, r) in records.iter().enumerate() {
            let (t, net, gross, missing) = rows[i];
            assert_eq!(r.sample.t, t);
            assert!((load[i].1 - solar[i].1 - net).abs() < 0.001);
            if missing {
                assert!(r.corrected().is_none());
            } else {
                assert!((r.corrected().unwrap().load - gross).abs() < 0.001);
            }
        }
        acsolar::configure(&ExternalPvConfig::default());
        println!(
            "single-day replay: {} slots, {sum} Wh, net preserved",
            rows.len()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn planning_distinguishes_unavailable_sunspec_from_zero() {
        use crate::config::AcPlanning;
        let mut regs = block();
        regs[AC_POWER] = 0;
        assert_eq!(
            sunspec_reading(&regs, AcPlanning::Net).unwrap().ac_power_w,
            0.0
        );
        for field in [AC_POWER, AC_POWER + 1] {
            let mut missing = regs.clone();
            missing[field] = NOT_AVAILABLE_I16;
            assert!(sunspec_reading(&missing, AcPlanning::Off).is_ok());
            assert!(sunspec_reading(&missing, AcPlanning::Net).is_err());
            assert!(sunspec_reading(&missing, AcPlanning::Gross).is_err());
        }
    }

    #[test]
    fn huawei_signed_watts_and_yield() {
        let r = decode_huawei(&[0xffff, 0xfffc], &[0x0012, 0x0b10]).unwrap();
        assert_eq!(r.ac_power_w, -4.0);
        assert_eq!(r.lifetime_kwh, 11824.8);
        assert!(decode_huawei(&[0x7fff, 0xffff], &[0, 0]).is_err());
        assert!(decode_huawei(&[0x8000, 0], &[0, 0]).is_err());
        assert!(decode_huawei(&[0, 0], &[0xffff, 0xffff]).is_err());
        assert!(decode_huawei(&[0], &[0, 0]).is_err());
    }

    #[test]
    fn display_allows_negative_standby_power_while_planning_rejects_it() {
        use crate::config::AcPlanning;
        let mut cfg = ExternalPvConfig {
            enabled: true,
            host: "display.invalid".into(),
            planning: AcPlanning::Off,
            ..Default::default()
        };
        assert!(check_power(&cfg, -4.0).is_ok());
        assert!(check_power(&cfg, f64::NAN).is_err());
        assert!(check_power(&cfg, f64::INFINITY).is_err());
        let display = collect(&cfg, |_, _| decode_huawei(&[0xffff, 0xfffc], &[0, 1])).unwrap();
        assert_eq!(display.ac_power_w, -4.0);
        cfg.planning = AcPlanning::Net;
        cfg.topology_confirmed = true;
        cfg.external_limit_w = 10_000;
        assert!(check_power(&cfg, -4.0).is_err());
        assert!(collect(&cfg, |_, _| decode_huawei(&[0xffff, 0xfffc], &[0, 1])).is_err());
    }

    #[test]
    fn complete_ac_snapshot_or_no_sum() {
        use crate::config::{AcPlanning, ExternalPvSource};
        let cfg = ExternalPvConfig {
            host: "garage".into(),
            enabled: true,
            kind: ExternalPvKind::Sunspec,
            planning: AcPlanning::Net,
            topology_confirmed: true,
            external_limit_w: 20000,
            additional: vec![ExternalPvSource {
                host: "house".into(),
                kind: ExternalPvKind::Huawei,
                port: 502,
                unit_id: 1,
            }],
            ..Default::default()
        };
        let mut calls = 0;
        let total = collect(&cfg, |i, device| {
            assert_eq!(i, calls);
            calls += 1;
            assert_eq!(device.planning_mode(), AcPlanning::Net);
            match device.kind {
                ExternalPvKind::Sunspec => decode(&block()),
                ExternalPvKind::Huawei => decode_huawei(&[0, 1000], &[0, 100]),
                _ => panic!("unexpected source"),
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(total.ac_power_w, 5321.0);
        assert!((total.lifetime_kwh - 1235.567).abs() < 1e-9);
        for missing in 0..2 {
            assert!(collect(&cfg, |i, _| {
                if missing == i {
                    Err("offline".into())
                } else {
                    decode(&block())
                }
            })
            .is_err());
        }
    }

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

    // Serve the same map with or without a ban on reads spanning models.
    fn sunspec_polls(regs: Vec<u16>, boundaries: &[usize]) -> Result<Reading, String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let boundaries = boundaries.to_vec();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 12];
            while socket.read_exact(&mut request).is_ok() {
                assert_eq!(&request[6..8], &[1, FC_READ_HOLDING]);
                let start = usize::from(u16::from_be_bytes([request[8], request[9]]) - BASE);
                let end = start + usize::from(u16::from_be_bytes([request[10], request[11]]));
                let body = if end > regs.len() || boundaries.iter().any(|&b| start < b && b < end) {
                    vec![FC_READ_HOLDING | 0x80, 2]
                } else {
                    let mut data = vec![FC_READ_HOLDING, ((end - start) * 2) as u8];
                    data.extend(regs[start..end].iter().flat_map(|r| r.to_be_bytes()));
                    data
                };
                let mut answer = request[..4].to_vec();
                answer.extend_from_slice(&(body.len() as u16 + 1).to_be_bytes());
                answer.push(1);
                answer.extend(body);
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
        let result = poll(&mut client, &cfg).and_then(|first| {
            let second = poll(&mut client, &cfg)?;
            assert_eq!(first, second);
            Ok(second)
        });
        drop(client);
        server.join().unwrap();
        result
    }

    fn map(did: u16) -> Vec<u16> {
        let mut regs = block();
        regs[2..4].copy_from_slice(&[1, 65]);
        regs[69..71].copy_from_slice(&[did, 50]);
        regs.resize(121, 0);
        regs.extend([0xffff, 0]);
        regs
    }

    #[test]
    fn reads_over_tcp_with_fc03_only_and_reuses_the_connection() {
        for did in 101..=103 {
            assert_eq!(
                sunspec_polls(map(did), &[]).unwrap(),
                decode(&block()).unwrap()
            );
        }
    }

    #[test]
    fn respects_model_boundaries() {
        assert_eq!(
            sunspec_polls(map(101), &[2, 69, 121]).unwrap().ac_power_w,
            4321.0
        );
    }

    #[test]
    fn reads_inverter_after_communications_models() {
        let mut regs = map(103);
        regs[3] = 66;
        regs.splice(69..69, [0; 116]);
        regs[70..72].copy_from_slice(&[11, 13]);
        regs[85..87].copy_from_slice(&[12, 98]);
        regs[199] = NOT_AVAILABLE_I16;
        regs[209..212].copy_from_slice(&[0x2b, 0x3141, 1]);
        for boundaries in [&[][..], &[2, 70, 85, 185, 237]] {
            let r = sunspec_polls(regs.clone(), boundaries).unwrap();
            assert!((r.lifetime_kwh - 28_306.57).abs() < 1e-8);
            assert_eq!(r.ac_power_w, 0.0);
        }
    }

    #[test]
    fn night_counter_survives_missing_watts() {
        let mut regs = map(102);
        regs[AC_POWER] = NOT_AVAILABLE_I16;
        let r = sunspec_polls(regs, &[]).unwrap();
        assert!((r.lifetime_kwh - 1234.567).abs() < 1e-9);
    }

    #[test]
    fn rejects_short_model_and_invalid_chain() {
        for (id, len) in [(103, 36), (11, 0), (12, u16::MAX), (0xffff, 0)] {
            let mut regs = map(103);
            regs[69..71].copy_from_slice(&[id, len]);
            assert!(sunspec_polls(regs, &[]).is_err());
        }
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
            ..Default::default()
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
