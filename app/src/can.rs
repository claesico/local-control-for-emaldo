// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Read-only SocketCAN listener for the DIN cabinet/BMS bus.
//
// The vendor `cabinet` process (real canapp) bridges the packs to the app.
// This listener is deliberately passive: it binds a CAN_RAW socket, never
// transmits, and reassembles the multi-page DIN frames. It is enough to get
// pack cell voltages without touching the vendor stack.
//
// DIN extended CAN id (see emulator/README.md + firmware/CANAPP_RE.md):
//   bits 25-28 type   bit 24 complete/first flag   bits 16-23 page
//   bits  8-15 source (cabinet<<4 | battery)       bits 0-7 destination
//
// Multi-page messages: the flag=1 frame carries page = total page count and
// the first 8 bytes; flag=0 frames carry pages 2..N, the last one short.
// A single-page message is flag=1, page=1.

use crate::telemetry::{CanBattery, Store as TelemStore};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const CAN_EFF_FLAG: u32 = 0x8000_0000;
const AF_CAN: libc::c_int = 29;
const CAN_RAW: libc::c_int = 1;
const SIOCGIFINDEX: libc::c_ulong = 0x8933;

#[repr(C)]
struct SockAddrCan {
    family: u16,
    ifindex: i32,
    rx_id: u32,
    tx_id: u32,
}

#[repr(C)]
struct IfReq {
    name: [u8; 16],
    data: [u8; 24],
}

pub(crate) struct CanSocket {
    fd: libc::c_int,
}

impl CanSocket {
    pub(crate) fn open(iface: &str) -> Result<CanSocket, String> {
        let fd = unsafe { libc::socket(AF_CAN, libc::SOCK_RAW, CAN_RAW) };
        if fd < 0 {
            return Err(format!(
                "socket(AF_CAN): {}",
                std::io::Error::last_os_error()
            ));
        }
        let sock = CanSocket { fd };
        let ifindex = ifindex(fd, iface)?;
        let addr = SockAddrCan {
            family: AF_CAN as u16,
            ifindex,
            rx_id: 0,
            tx_id: 0,
        };
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const SockAddrCan as *const libc::sockaddr,
                std::mem::size_of::<SockAddrCan>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(format!("bind {iface}: {}", std::io::Error::last_os_error()));
        }
        Ok(sock)
    }

    pub(crate) fn recv(&self, timeout: Duration) -> Result<Option<(u32, Vec<u8>)>, String> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            pfd.revents = 0;
            let rc = unsafe { libc::poll(&mut pfd, 1, left.as_millis() as libc::c_int) };
            if rc >= 0 {
                break;
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(format!("poll: {e}"));
            }
            if left.is_zero() {
                return Ok(None);
            }
        }
        // Timeout, or a poll wake without readable data: do not call a
        // non-blocking recv that could fail immediately and spin callers.
        if pfd.revents & libc::POLLIN == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; 16];
        let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted
                || e.kind() == std::io::ErrorKind::WouldBlock
            {
                return Ok(None);
            }
            return Err(format!("recv: {e}"));
        }
        if n < 8 {
            return Ok(None);
        }
        let id = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let dlc = (buf[4] as usize).min(8);
        Ok(Some((id, buf[8..8 + dlc].to_vec())))
    }
}

impl CanSocket {
    /// Send one extended CAN frame (DIN packing). `data` <= 8 bytes (one page).
    pub(crate) fn send(&self, can_id: u32, data: &[u8]) -> Result<(), String> {
        let mut buf = [0u8; 16];
        buf[..4].copy_from_slice(&can_id.to_le_bytes());
        let dlc = data.len().min(8);
        buf[4] = dlc as u8;
        buf[8..8 + dlc].copy_from_slice(&data[..dlc]);
        let n = unsafe { libc::send(self.fd, buf.as_ptr() as *const libc::c_void, 16, 0) };
        if n < 0 {
            return Err(format!("send: {}", std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for CanSocket {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

fn ifindex(fd: libc::c_int, iface: &str) -> Result<i32, String> {
    if iface.len() >= 16 {
        return Err("interface name too long".into());
    }
    let mut req = IfReq {
        name: [0; 16],
        data: [0; 24],
    };
    req.name[..iface.len()].copy_from_slice(iface.as_bytes());
    let rc = unsafe { libc::ioctl(fd, SIOCGIFINDEX, &mut req) };
    if rc != 0 {
        return Err(format!(
            "SIOCGIFINDEX {iface}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(i32::from_ne_bytes([
        req.data[0],
        req.data[1],
        req.data[2],
        req.data[3],
    ]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DinFrame {
    pub typ: u8,
    pub complete: bool,
    pub page: u8,
    pub src: u8,
    pub dst: u8,
    pub data: Vec<u8>,
}

pub fn parse_din(can_id: u32, data: &[u8]) -> Option<DinFrame> {
    if can_id & CAN_EFF_FLAG == 0 {
        return None; // DIN uses 29-bit IDs
    }
    let id = can_id & 0x1FFF_FFFF;
    Some(DinFrame {
        typ: ((id >> 25) & 0x0F) as u8,
        complete: ((id >> 24) & 1) != 0,
        page: ((id >> 16) & 0xFF) as u8,
        src: ((id >> 8) & 0xFF) as u8,
        dst: (id & 0xFF) as u8,
        data: data.to_vec(),
    })
}

#[derive(Clone, Debug)]
pub struct DinMessage {
    pub typ: u8,
    pub src: u8,
    pub dst: u8,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct Pending {
    pages: usize,
    chunks: Vec<Option<Vec<u8>>>,
    got: usize,
}

/// Reassembles multi-page DIN messages. The first flag=1 frame declares the
/// total page count; the remaining pages arrive with flag=0 (including the
/// final short page).
#[derive(Default)]
pub struct Assembler {
    pending: HashMap<(u8, u8), Pending>,
}

impl Assembler {
    pub fn new() -> Self {
        Assembler::default()
    }

    pub fn push(&mut self, f: DinFrame) -> Option<DinMessage> {
        let key = (f.typ, f.src);
        if f.complete {
            if f.page == 1 {
                return Some(DinMessage {
                    typ: f.typ,
                    src: f.src,
                    dst: f.dst,
                    data: f.data,
                });
            }
            if f.page == 0 || f.page > 64 {
                return None;
            }
            let pages = f.page as usize;
            let mut chunks = vec![None; pages + 1];
            chunks[1] = Some(f.data);
            self.pending.insert(
                key,
                Pending {
                    pages,
                    chunks,
                    got: 1,
                },
            );
            return None;
        }
        let p = self.pending.get_mut(&key)?;
        let page = f.page as usize;
        if page < 2 || page > p.pages || p.chunks[page].is_some() {
            return None;
        }
        p.chunks[page] = Some(f.data);
        p.got += 1;
        if p.got == p.pages {
            let done = self.pending.remove(&key)?;
            let mut out = Vec::new();
            for c in done.chunks.into_iter().skip(1) {
                out.extend_from_slice(&c?);
            }
            return Some(DinMessage {
                typ: f.typ,
                src: f.src,
                dst: f.dst,
                data: out,
            });
        }
        None
    }
}

/// Decoded BAK battery report (vendor `bak.parseBatteryBasicData`).
/// The report body is a sequence of records: `type u8, len_words u8,
/// len_words * 2 data bytes`, with big-endian u16 values.
#[derive(Clone, Debug, Default)]
pub struct BakData {
    pub has_current: bool,
    pub has_soc: bool,
    pub protection_clear: Option<bool>,
    pub cells_mv: Vec<u16>,
    /// (30000 - raw) * 10 mA; + = charging
    pub current_ma: i32,
    pub soc_hundredths: u16,
    pub full_charge: u16,
    pub discharges: u16,
    /// raw * 10 mV
    pub voltage_mv: u16,
    pub health_percent: u16,
    pub temps_c: Vec<f64>,
    /// Block 6 (state), 10 raw bytes. Byte[2] bit map (emulator/README.md):
    /// 0x40 charging, 0x80 charging via limiter, 0x20 discharge MOS off,
    /// 0x10 charge MOS open ("ChargeMOS -1"), 0x08 limiting MOS.
    pub state: Vec<u8>,
}

impl BakData {
    /// Charge path open: the pack accepts no charge current at all
    /// (discharge keeps working — separate MOS).
    pub fn charge_mos_open(&self) -> bool {
        self.state.get(2).map(|b| b & 0x10 != 0).unwrap_or(false)
    }
    /// Discharge path open: the pack gives no current.
    pub fn discharge_mos_open(&self) -> bool {
        self.state.get(2).map(|b| b & 0x20 != 0).unwrap_or(false)
    }
    pub fn charging(&self) -> bool {
        self.state.get(2).map(|b| b & 0x40 != 0).unwrap_or(false)
    }
    /// Proactive current-limiting mode (BAK state block 6 byte[3], read by
    /// the vendor `GetCurrentLimitingMode`): 1 = limiter on (20 A cap), 0 =
    /// off. None when the state block was not in the report.
    pub fn current_limiting(&self) -> Option<bool> {
        self.state.get(3).map(|b| *b != 0)
    }
    /// The heat film is actively warming the cells. BAK state block 6
    /// byte[5] bit 0x10 = `HeatedFilmStatusHeatingUp` (the vendor's own enum);
    /// bit clear / block absent = not heating. Mapped against the vendor app's
    /// decode in emulator/fake_bak.py (`ST5_HEATING`) and emulator/README.md.
    /// The pack reports this; the driver only commands it (`7E E3 01/02`).
    pub fn heat_film_heating(&self) -> bool {
        self.state.get(5).map(|b| b & 0x10 != 0).unwrap_or(false)
    }
}

fn be16(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*d.get(o)?, *d.get(o + 1)?]))
}

/// For BAK basic reports, validate the envelope before decoding any cells.
/// Other tunnel layouts retain the existing offset and permissive TLV parser.
pub(crate) fn parse_bak_report(data: &[u8], offset: usize) -> Option<BakData> {
    let [0x7C, _, 0x01, len, ..] = data else {
        return parse_bak_tlv(data.get(offset..)?);
    };
    let end = 4 + usize::from(*len);
    if data.len() != end + 2 || data[end + 1] != 0x0D {
        return None;
    }
    // Same CHK as bak_control_frame and emulator/fake_bak.py.
    let (xor, sum) = data[..end]
        .iter()
        .fold((0u8, 0u8), |(x, s), &b| (x ^ b, s.wrapping_add(b)));
    if data[end] != (xor ^ sum) {
        return None;
    }
    decode_bak_tlv(&data[4..end], true)
}

pub fn parse_bak_tlv(data: &[u8]) -> Option<BakData> {
    decode_bak_tlv(data, false)
}

// Stop at unknown extensions. A framed basic report must contain complete
// known records before that point.
fn decode_bak_tlv(data: &[u8], framed: bool) -> Option<BakData> {
    let mut out = BakData::default();
    let mut pos = 0usize;
    while pos + 2 <= data.len() {
        let typ = data[pos];
        let words = data[pos + 1] as usize;
        let n = words * 2;
        let start = pos + 2;
        if start + n > data.len() {
            if framed && matches!(typ, 1..=11) {
                return None;
            }
            break;
        }
        let d = &data[start..start + n];
        match typ {
            1 => {
                out.cells_mv = d
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
            }
            2 => {
                let v = be16(d, 0)?;
                out.has_current = true;
                out.current_ma = (30000i32 - v as i32) * 10;
            }
            3 => {
                let raw = be16(d, 0)?;
                if framed && raw > 10_000 {
                    return None;
                }
                out.has_soc = true;
                out.soc_hundredths = raw;
            }
            4 => {
                out.full_charge = be16(d, 0)?;
            }
            5 => {
                // Six temperatures; the vendor parser takes the low byte of
                // each big-endian word: deciK = (b - 50)*10 + 2731.
                for i in 0..6 {
                    if let Some(&b) = d.get(1 + 2 * i) {
                        out.temps_c.push(b as f64 - 50.05);
                    }
                }
            }
            7 => {
                out.discharges = be16(d, 0)?;
            }
            8 => {
                out.voltage_mv = be16(d, 0)?.saturating_mul(10);
            }
            9 => {
                out.health_percent = be16(d, 0)? / 100;
            }
            6 => {
                out.state = d.to_vec();
            }
            // The protection block may contain multiple words. Do not
            // discard the report for telemetry if reassertion is unsafe.
            10 => {
                let clear = !d.is_empty() && d.iter().all(|v| *v == 0);
                out.protection_clear = Some(out.protection_clear.unwrap_or(true) && clear);
            }
            11 => {}
            _ => break,
        }
        pos = start + n;
    }
    if out.cells_mv.is_empty() && out.voltage_mv == 0 {
        return None;
    }
    Some(out)
}

/// Type-7 battery reports carry the BAK record stream after a 4-byte header.
/// Returns None for cabinet reports (src low nibble 0) or unexpected layouts.
pub fn parse_battery_cells(m: &DinMessage) -> Option<CanBattery> {
    if m.typ != 7 {
        return None;
    }
    let position = m.src & 0x0F;
    if position == 0 {
        return None; // cabinet report
    }
    let d = &m.data;
    if d.len() < 8 || d[4] != 0x01 {
        return None;
    }
    let bak = parse_bak_report(d, 4)?;
    if bak.cells_mv.is_empty() {
        return None;
    }
    let min = *bak.cells_mv.iter().min()?;
    let max = *bak.cells_mv.iter().max()?;
    let sum: u32 = bak.cells_mv.iter().map(|v| *v as u32).sum();
    let (tmin, tmax) = if bak.temps_c.is_empty() {
        (0.0, 0.0)
    } else {
        (
            bak.temps_c.iter().cloned().fold(f64::INFINITY, f64::min),
            bak.temps_c
                .iter()
                .cloned()
                .fold(f64::NEG_INFINITY, f64::max),
        )
    };
    Some(CanBattery {
        cabinet: m.src >> 4,
        position,
        cell_count: bak.cells_mv.len() as u8,
        cell_min_mv: min,
        cell_max_mv: max,
        cell_avg_mv: (sum / bak.cells_mv.len() as u32) as u16,
        voltage_mv: bak.voltage_mv,
        current_ma: bak.current_ma,
        soc_percent: bak.soc_hundredths / 100,
        soc_hundredths: Some(bak.soc_hundredths),
        full_charge: bak.full_charge,
        discharges: bak.discharges,
        health_percent: bak.health_percent,
        temp_min_c: tmin,
        temp_max_c: tmax,
        // Passive samples never authorize an active MOS request.
        mos_clear: false,
        reassert_data: false,
        state_byte2: bak.state.get(2).copied(),
        charge_mos_open: bak.charge_mos_open(),
        discharge_mos_open: bak.discharge_mos_open(),
        charging: bak.charging(),
        current_limiting: bak.current_limiting().unwrap_or(false),
        heat_film_heating: bak.heat_film_heating(),
        last_seen: crate::telemetry::now_unix(),
        // Per-cell voltages and per-sensor temperatures for the Batteries
        // tab (ported from Hannes Westman's fork).
        cells_mv: bak.cells_mv,
        temps_c: bak.temps_c,
    })
}

/// Per-pack usable capacity weight. BAK record 4 (`full_charge`) is the
/// pack capacity in 10 mAh units — the same unit family as the emd
/// battery's 0x1008/0x1009 registers (docs/REGISTERS.md): ~9860 raw ≈
/// 98.6 Ah ≈ 5.1 kWh at the ~52 V pack voltage, matching the 4938 Wh/pack
/// the vendor reports. Treating the raw value as Wh overstated the bank
/// 2x (29.6 kWh instead of ~15 kWh) and the optimizer planned discharge
/// energy that does not exist.
/// Keep capacity in 10 mAh * mV until division to avoid rounding at SOC limits.
fn pack_weight(p: &CanBattery) -> f64 {
    let mv = if p.voltage_mv > 0 {
        p.voltage_mv
    } else {
        51_200
    };
    f64::from(p.full_charge) * f64::from(mv)
}

/// Aggregate the BAK packs into the driver's single battery bank. This is
/// the live telemetry source until an inverter/MCU power path exists:
/// SOC is capacity-weighted (as the vendor uses usable pack capacity),
/// voltage/current are the measured pack values summed/averaged, and the
/// discharge power is V*I when the pack current is known.
pub fn apply_bank(b: &mut crate::telemetry::BatteryState, packs: &[CanBattery]) {
    if packs.is_empty() {
        return;
    }
    let n = packs.len() as f64;
    let hundredths = |p: &CanBattery| {
        p.soc_hundredths
            .map_or_else(|| f64::from(p.soc_percent) * 100.0, f64::from)
    };
    let weight: f64 = packs.iter().map(pack_weight).sum();
    let weighted: f64 = packs.iter().map(|p| hundredths(p) * pack_weight(p)).sum();
    b.soc_percent = if weight > 0.0 {
        weighted / (weight * 100.0)
    } else {
        packs.iter().map(hundredths).sum::<f64>() / (n * 100.0)
    };
    b.voltage_v = packs.iter().map(|p| p.voltage_mv as f64).sum::<f64>() / 1000.0 / n;
    let current_a = packs.iter().map(|p| p.current_ma as f64).sum::<f64>() / 1000.0;
    b.current_a = current_a;
    b.power_w = b.voltage_v * current_a;
    b.charge_blocked = packs.iter().any(|p| p.charge_mos_open);
    b.heat_film_active = packs.iter().any(|p| p.heat_film_heating);
    let tmin = packs
        .iter()
        .map(|p| p.temp_min_c)
        .fold(f64::INFINITY, f64::min);
    let tmax = packs
        .iter()
        .map(|p| p.temp_max_c)
        .fold(f64::NEG_INFINITY, f64::max);
    if tmin.is_finite() && tmax.is_finite() && tmax > 0.0 {
        b.temp_c = (tmin + tmax) / 2.0;
    }
    if tmin.is_finite() {
        b.temp_min_c = tmin;
    }
    if tmax.is_finite() {
        b.temp_max_c = tmax;
    }
    let cells: Vec<u16> = packs
        .iter()
        .flat_map(|p| [p.cell_min_mv, p.cell_max_mv])
        .filter(|v| *v > 0)
        .collect();
    if let (Some(mn), Some(mx)) = (cells.iter().min(), cells.iter().max()) {
        b.cell_min_mv = *mn;
        b.cell_max_mv = *mx;
    }
    let soh: f64 = packs.iter().map(|p| p.health_percent as f64).sum::<f64>() / n;
    b.soh_percent = soh;
    b.cycle_count = packs.iter().map(|p| p.discharges as u32).max().unwrap_or(0);
    b.modules = packs.len() as u32;
    b.capacity_wh = weight / 100_000.0;
    b.remaining_wh = b.capacity_wh * b.soc_percent / 100.0;
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Summary {
    pub iface: String,
    pub seconds: u64,
    pub frames: u64,
    pub messages: u64,
    /// type:source -> reassembled messages
    pub by_type: BTreeMap<String, u64>,
    /// Every raw 29-bit id seen (hex -> frame count), independent of whether it
    /// reassembled. Lets a silent node (a module that dropped off the bus) be
    /// told apart from one that is present but not sending cell reports.
    pub by_id: BTreeMap<String, u64>,
    pub batteries: Vec<CanBattery>,
    /// Hex of the first reassembled battery report (for the docs/bench).
    pub sample: String,
    /// A bounded per-source sample of raw frames (`"<id8hex>:<data hex>"`, up to
    /// 6 each). Payload bytes separate an alive-but-stuck module (app/bootloader
    /// payloads) from one that only the cabinet bridge answers for (no real data).
    pub raw: BTreeMap<String, Vec<String>>,
    pub errors: Vec<String>,
}

const RAW_PER_SRC: usize = 6;

/// Passive one-shot capture, used by `--can-probe` and the emulator bench.
pub fn probe(iface: &str, duration: Duration) -> Result<Summary, String> {
    let sock = CanSocket::open(iface)?;
    let mut asm = Assembler::new();
    let mut s = Summary {
        iface: iface.to_string(),
        seconds: duration.as_secs(),
        ..Default::default()
    };
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        match sock.recv(Duration::from_millis(200)) {
            Ok(Some((id, data))) => {
                s.frames += 1;
                *s.by_id.entry(format!("{id:08x}")).or_insert(0) += 1;
                if id & CAN_EFF_FLAG != 0 {
                    let src = ((id & 0x1FFF_FFFF) >> 8) & 0xFF;
                    let bucket = s.raw.entry(format!("{src:02x}")).or_default();
                    if bucket.len() < RAW_PER_SRC {
                        let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
                        bucket.push(format!("{id:08x}:{hex}"));
                    }
                }
                if let Some(f) = parse_din(id, &data) {
                    if let Some(m) = asm.push(f) {
                        s.messages += 1;
                        let k = format!("{}:{}", m.typ, m.src);
                        *s.by_type.entry(k).or_insert(0) += 1;
                        if let Some(b) = parse_battery_cells(&m) {
                            if let Some(old) = s
                                .batteries
                                .iter_mut()
                                .find(|x| x.cabinet == b.cabinet && x.position == b.position)
                            {
                                *old = b;
                            } else {
                                s.batteries.push(b);
                            }
                            if s.sample.is_empty() {
                                s.sample = m.data.iter().map(|x| format!("{x:02x}")).collect();
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                s.errors.push(e);
                break;
            }
        }
    }
    s.batteries.sort_by_key(|b| (b.cabinet, b.position));
    Ok(s)
}

/// Continuous passive listener used by the service when
/// `hardware.can_listen=true`. Publishes a snapshot at most once a second so
/// a busy 500 kbit bus does not flood the state store.
pub fn start(iface: String, telem: Arc<TelemStore>) {
    std::thread::Builder::new()
        .name("can".into())
        .spawn(move || loop {
            if let Err(e) = listen_loop(&iface, &telem) {
                telem.add_event("warn", "can", format!("{iface}: {e} (retrying in 5s)"));
                std::thread::sleep(Duration::from_secs(5));
            }
        })
        .expect("spawn can listener");
}

fn listen_loop(iface: &str, telem: &TelemStore) -> Result<(), String> {
    let sock = CanSocket::open(iface)?;
    telem.update(|s| {
        s.can.enabled = true;
        s.can.iface = iface.to_string();
        s.can.frames = 0;
        s.can.messages = 0;
        s.can.batteries.clear();
    });
    telem.add_event("info", "can", format!("listening on {iface} (read-only)"));
    let mut asm = Assembler::new();
    let mut frames = 0u64;
    let mut messages = 0u64;
    let mut bats: BTreeMap<(u8, u8), CanBattery> = BTreeMap::new();
    let mut last_pub = Instant::now();
    loop {
        if let Some((id, data)) = sock.recv(Duration::from_millis(500))? {
            frames += 1;
            if let Some(f) = parse_din(id, &data) {
                if let Some(m) = asm.push(f) {
                    messages += 1;
                    if let Some(b) = parse_battery_cells(&m) {
                        bats.insert((b.cabinet, b.position), b);
                    }
                }
            }
        }
        if last_pub.elapsed() >= Duration::from_secs(1) {
            let list: Vec<CanBattery> = bats.values().cloned().collect();
            telem.update(|s| {
                s.can.frames = frames;
                s.can.messages = messages;
                s.can.batteries = list.clone();
                apply_bank(&mut s.battery, &list);
                crate::telemetry::derive_load(s);
            });
            last_pub = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hexbytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn decode_live_ids() {
        // 0F111200 = type 7, complete, page 0x11, src 0x12 battery 2
        let f = parse_din(0x8F11_1200, &[0; 8]).unwrap();
        assert_eq!(f.typ, 7);
        assert!(f.complete);
        assert_eq!(f.page, 0x11);
        assert_eq!(f.src, 0x12);
        assert_eq!(f.dst, 0);
        // 13011000 = type 9 status reply from cabinet 1
        let f = parse_din(0x9301_1000, &[1, 0]).unwrap();
        assert_eq!(f.typ, 9);
        assert_eq!(f.src, 0x10);
    }

    // One complete live battery-2 report (cabinet 1, position 2), captured
    // passively from can0 on 2026-11-25.
    const LIVE_BAT: &str = "7c00017c01100cde0cdd0cdc0cdf0cda0cdf0cde0cde0cdf0cdd0cde0cdc0cdd0cde0cde0ce00201780c030120970401268605060045004500450045404420480605000040020000000000000701015d08011495090126480a0100000b010000513f0c0100006d3d0d01004000000e01004000000f010013466710010008ef42f80d";

    fn live_pages() -> Vec<(u8, bool, Vec<u8>)> {
        let b = hexbytes(LIVE_BAT);
        // Split into the observed page layout: first flag=1 page 17 with 8
        // bytes, pages 2..16 with 8 bytes, page 17 (flag=0) with the rest.
        let mut out = Vec::new();
        let mut off = 0;
        out.push((0x11, true, b[off..off + 8].to_vec()));
        off += 8;
        for page in 2..=16u8 {
            out.push((page, false, b[off..off + 8].to_vec()));
            off += 8;
        }
        out.push((0x11, false, b[off..].to_vec()));
        out
    }

    #[test]
    fn reassemble_live_battery_report() {
        let mut a = Assembler::new();
        let mut done = None;
        for (page, complete, data) in live_pages() {
            let f = DinFrame {
                typ: 7,
                complete,
                page,
                src: 0x12,
                dst: 0,
                data,
            };
            if let Some(m) = a.push(f) {
                done = Some(m);
            }
        }
        let m = done.expect("message reassembled");
        assert_eq!(m.data.len(), 130);
        let b = parse_battery_cells(&m).unwrap();
        assert_eq!(b.cabinet, 1);
        assert_eq!(b.position, 2);
        assert_eq!(b.cell_count, 16);
        assert_eq!((b.cells_mv.len(), b.temps_c.len()), (16, 6));
        assert_eq!(b.cells_mv.iter().min(), Some(&b.cell_min_mv));
        assert_eq!(b.cell_min_mv, 0x0cda);
        assert_eq!(b.cell_max_mv, 0x0ce0);
        assert_eq!(b.cell_avg_mv, 3293);
        assert_eq!(b.voltage_mv, 52690);
        assert_eq!(b.current_ma, -7320);
        assert_eq!(b.soc_percent, 83);
        assert_eq!(b.discharges, 349);
        assert_eq!(b.health_percent, 98);
        assert!((b.temp_min_c - 17.95).abs() < 0.2);
        assert!((b.temp_max_c - 21.95).abs() < 0.2);
        // State block 6 in the capture: byte[2] = 0x40 (charging), charge
        // path closed.
        assert!(b.charging);
        assert!(!b.charge_mos_open);
    }

    #[test]
    fn bak_state_block_flags_charge_mos() {
        // Live 2026-12-03: all packs after a power cycle carried block 6
        // `00 00 10 00 ...` — charge MOS open, discharge fine. (Each vector
        // carries a voltage record too: reports without cells/voltage are
        // rejected whole, like the vendor parser.)
        let mut bak = parse_bak_tlv(&hexbytes("0801147406050000100000000000000000")).unwrap();
        assert!(bak.charge_mos_open());
        assert!(!bak.charging());
        // Closed + charging (0x40), closed + idle (0x00).
        bak = parse_bak_tlv(&hexbytes("0801147406050000400000000000000000")).unwrap();
        assert!(bak.charging());
        assert!(!bak.charge_mos_open());
        bak = parse_bak_tlv(&hexbytes("0801147406050000000000000000000000")).unwrap();
        assert!(!bak.charging());
        assert!(!bak.charge_mos_open());
        // No state block at all (voltage record only): closed — never
        // invent an alarm from missing data.
        let bak = parse_bak_tlv(&hexbytes("08011474")).unwrap();
        assert!(!bak.charge_mos_open());
    }

    #[test]
    fn bak_state_block_decodes_heat_film() {
        // byte[5] 0x10 = HeatedFilmStatusHeatingUp (emulator/fake_bak.py
        // ST5_HEATING, mapped against the vendor app's own decode).
        let bak = parse_bak_tlv(&hexbytes("08011474060500000000001000000000")).unwrap();
        assert!(bak.heat_film_heating());
        // byte[5] clear = not heating.
        let bak = parse_bak_tlv(&hexbytes("08011474060500000000000000000000")).unwrap();
        assert!(!bak.heat_film_heating());
        // byte[7] 0x20 (HeatedFilmStatus 0 = not heating) must NOT read as heating.
        let bak = parse_bak_tlv(&hexbytes("08011474060500000000000000200000")).unwrap();
        assert!(!bak.heat_film_heating());
        // No state block = not heating (never invent a state from missing data).
        let bak = parse_bak_tlv(&hexbytes("08011474")).unwrap();
        assert!(!bak.heat_film_heating());
    }

    #[test]
    fn apply_bank_capacity_weights_soc() {
        let mk = |pos: u8, soc: u16, full: u16, v: u16, ma: i32| CanBattery {
            cabinet: 1,
            position: pos,
            cell_count: 16,
            cell_min_mv: 3260,
            cell_max_mv: 3270,
            cell_avg_mv: 3265,
            voltage_mv: v,
            current_ma: ma,
            soc_percent: soc,
            full_charge: full,
            discharges: 300,
            health_percent: 100,
            temp_min_c: 10.0,
            temp_max_c: 20.0,
            charge_mos_open: false,
            charging: false,
            current_limiting: false,
            last_seen: 0,
            ..Default::default()
        };
        let packs = vec![
            mk(1, 56, 9875, 52270, -6420),
            mk(2, 75, 9862, 52280, -7320),
            mk(3, 67, 9855, 52290, -7900),
        ];
        let mut b = crate::telemetry::BatteryState::default();
        apply_bank(&mut b, &packs);
        assert!((b.soc_percent - 66.0).abs() < 0.1, "soc {}", b.soc_percent);
        assert!((b.voltage_v - 52.280).abs() < 0.01);
        assert!((b.current_a + 21.64).abs() < 0.01);
        assert!(
            b.power_w < -1000.0 && b.power_w > -1300.0,
            "p {}",
            b.power_w
        );
        assert!((b.temp_c - 15.0).abs() < 0.01);
        assert_eq!(b.modules, 3);
        // 10 mAh units x measured pack voltage: ~5.15 kWh per pack.
        assert!(
            (b.capacity_wh - 15471.0).abs() < 20.0,
            "cap {}",
            b.capacity_wh
        );
        assert!(
            (b.remaining_wh - 10210.0).abs() < 20.0,
            "rem {}",
            b.remaining_wh
        );
    }

    #[test]
    fn single_page_message_is_immediate() {
        let mut a = Assembler::new();
        let m = a
            .push(DinFrame {
                typ: 9,
                complete: true,
                page: 1,
                src: 0x10,
                dst: 0,
                data: vec![1, 0],
            })
            .unwrap();
        assert_eq!(m.typ, 9);
        assert_eq!(m.data, vec![1, 0]);
    }

    fn framed_bak(tlv: &[u8]) -> Vec<u8> {
        let mut v = vec![0x7C, 0x00, 0x01, tlv.len() as u8];
        v.extend_from_slice(tlv);
        let (x, s) = v
            .iter()
            .fold((0u8, 0u8), |(x, s), &b| (x ^ b, s.wrapping_add(b)));
        v.push(x ^ s);
        v.push(0x0D);
        v
    }

    /// Cells, current, 50.00 % SoC, 19.95 °C, charge MOS open (state 0x10),
    /// pack voltage 52.69 V, followed by any extra records (e.g. block 10).
    fn open_mos_tlv(extra: &[u8]) -> Vec<u8> {
        let mut tlv = hexbytes(
            "01020cd00ce0\
             0201780c\
             03011388\
             05010046\
             060500001000000000000000\
             08011495",
        );
        tlv.extend_from_slice(extra);
        tlv
    }

    #[test]
    fn bak_protection_block_gates_reassertion_without_dropping_telemetry() {
        // Explicit, non-empty, all-zero block 10 -> clear.
        let clean = parse_bak_report(&framed_bak(&open_mos_tlv(&hexbytes("0a0200000000"))), 4)
            .expect("clean report");
        assert_eq!(clean.protection_clear, Some(true));
        assert!(clean.has_current);
        assert!(clean.has_soc);
        assert!(clean.charge_mos_open());

        // A fault in any word still decodes the report for telemetry.
        for protection in [
            "0a0200000001",
            "0a0200010000",
            "0a0100010a010000",
            "0a0100000a010002",
            "0a00",
        ] {
            let tlv = open_mos_tlv(&hexbytes(protection));
            let bak = parse_bak_report(&framed_bak(&tlv), 4).expect("faulted report kept");
            assert_eq!(bak.protection_clear, Some(false), "{protection}");
            assert_eq!(bak.cells_mv, vec![3280, 3296], "{protection}");
            assert_eq!(bak.soc_hundredths, 5000, "{protection}");
            assert!(bak.charge_mos_open(), "{protection}");
        }

        // Missing block 10 is unknown, never assumed clear.
        let missing = parse_bak_report(&framed_bak(&open_mos_tlv(&[])), 4).unwrap();
        assert_eq!(missing.protection_clear, None);

        // Presence of current and SoC is tracked independently of their values.
        let no_current = parse_bak_tlv(&hexbytes("01020cd00ce00301138808011495")).unwrap();
        assert!(!no_current.has_current);
        assert!(no_current.has_soc);
        let no_soc = parse_bak_tlv(&hexbytes("01020cd00ce00201780c08011495")).unwrap();
        assert!(no_soc.has_current);
        assert!(!no_soc.has_soc);
    }

    #[test]
    fn passive_listener_never_authorizes_mos_reassertion() {
        let data = framed_bak(&open_mos_tlv(&hexbytes("0a010000")));
        let b = parse_battery_cells(&DinMessage {
            typ: 7,
            src: 0x11,
            dst: 0,
            data,
        })
        .expect("passive report");
        assert!(b.charge_mos_open);
        assert!(!b.mos_clear);
        assert!(!b.reassert_data);
    }

    #[test]
    fn passive_discharge_mos_open_bit_0x20_and_missing_state_byte() {
        // Raw BAK block 6: byte[2] = 0x20 (discharge MOS open, charge MOS closed).
        let tlv = |state_rec: &[u8]| {
            let mut t = hexbytes("01010ce008011495"); // 1 cell 3296 mV, 52.56 V
            t.extend_from_slice(state_rec);
            framed_bak(&t)
        };
        let cells = |data: Vec<u8>| {
            parse_battery_cells(&DinMessage {
                typ: 7,
                src: 0x12,
                dst: 0,
                data,
            })
            .expect("valid pack report")
        };
        // Record 6, 5 words (10 data bytes): byte[2] is index 2 of the data.
        let b = cells(tlv(&hexbytes("060500002000000000000000")));
        assert!(b.discharge_mos_open);
        assert!(!b.charge_mos_open);
        assert_eq!(b.state_byte2, Some(0x20));

        let b = cells(tlv(&hexbytes("060500001000000000000000")));
        assert!(!b.discharge_mos_open);
        assert!(b.charge_mos_open);
        assert_eq!(b.state_byte2, Some(0x10));

        // Block 6 shorter than byte 2 (1 word = 2 data bytes): unknown, None.
        let b = cells(tlv(&hexbytes("06010000")));
        assert_eq!(b.state_byte2, None);
        assert!(!b.discharge_mos_open && !b.charge_mos_open);

        // No block 6 at all: unknown, None.
        let b = cells(tlv(&[]));
        assert_eq!(b.state_byte2, None);

        // Low nibble of src = 0 is a cabinet, never a pack position.
        assert!(parse_battery_cells(&DinMessage {
            typ: 7,
            src: 0x10,
            dst: 0,
            data: tlv(&hexbytes("060500002000000000000000")),
        })
        .is_none());
    }
}
