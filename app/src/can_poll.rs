// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Active DIN/BMS poller. The battery packs are *responders*: they only emit
// on the CAN bus in reply to a cabinet poll (the vendor canapp / `cabinet`
// bridge does the polling). A passive listener therefore sees nothing once
// the vendor app is retired (verified live 2026-11-25: app stopped -> 0
// frames). This poller does what canapp does:
//
//   * type 5 discovery broadcast  -> cabinets answer with a seat mask
//   * type 7 tunnel to each pack  -> BAK `7C 01` request, reply is the BAK
//     basic-data block list (ids 1..10) we already decode
//
// Frame packing (see emulator/README.md "DIN CAN wire format"):
//   id = EFF | type<<25 | flag<<24 | page<<16 | src<<8 | dst
//   multi-page: page 1 carries the count, then pages 2..N.
//
// Read-mostly: the transmit set is the documented poll/discovery frames
// plus ONE control frame — charge-MOS-on (`7E D3 01 05`) — re-asserted
// when a pack reports its charge path open (packs open it on power cycle;
// the vendor canapp closes it the same way). Gated by
// `control.writes_enabled`; no heat-film/current-limit commands are sent.

use crate::can::{Assembler, CanSocket, DinFrame, CAN_EFF_FLAG};
use crate::telemetry::{CabinetStatus, CanBattery, Store as TelemStore};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TYPE_DISCOVERY: u8 = 5;
const TYPE_TUNNEL: u8 = 7;
/// Cabinet status request (`dinAskStatus` in `/root/bin/cabinet`): one zero
/// byte to `dst = cab << 4`. The vendor app asks about twice a second.
const TYPE_CABINET_STATUS: u8 = 9;
/// How often the poller asks the cabinets for their status.
const CABINET_STATUS_EVERY: Duration = Duration::from_secs(10);
/// Water has to stay this long before it is an alarm. The vendor app ignores
/// 2 s of it and has the inverters off after 35 s (v2.35.3 in the emulator).
const WATER_CONFIRM: Duration = Duration::from_secs(5);
/// The cabinets have to be dry this long before the alarm ends. The vendor app
/// waits 10 s; a sensor near the limit would then toggle the inverters.
const WATER_DRY: Duration = Duration::from_secs(600);
/// CAN type 2 (`dinSetBatteryStatus` in `/root/bin/cabinet`): cabinet seat
/// power switch. Sent to `dst = cab << 4` (seat 0 = cabinet) with a 2-byte
/// `[a, b]` payload. Confirmed against `/root/bin/cabinet` (`dinSetBatteryStatus`
/// @ `0x12316`) and the vendor app's `cabinet.(*Cabinet).toggleBattery`
/// (`0x5ea98c`, whose `cabinet.init.0` map assigns `0x80 >> (seat-1)`).
const TYPE_SET_BATTERY_STATUS: u8 = 2;

/// A pack stays in the bank aggregate this long after its last answered
/// poll. One missed reply must not swing the bank SoC: with packs at
/// 14/15/31 %, dropping one low pack moved the average 20 -> 23 % and a
/// policy tick wrote 0 W mid-charge (live, 2026-12-03).
const PACK_STALE_SECS: u64 = 30;
/// Warn when the fresh packs disagree on SoC by at least this many points
/// (LFP gauge drift hides behind the capacity-weighted average).
const SOC_SPREAD_WARN: u16 = 10;
/// CAN id base for a DIN frame.
fn din_id(typ: u8, complete: bool, page: u8, src: u8, dst: u8) -> u32 {
    CAN_EFF_FLAG
        | ((typ as u32 & 0xF) << 25)
        | ((complete as u32) << 24)
        | ((page as u32 & 0xFF) << 16)
        | ((src as u32 & 0xFF) << 8)
        | (dst as u32 & 0xFF)
}

/// Send a payload as one or more DIN pages (page 1 carries the count).
fn send_paged(sock: &CanSocket, typ: u8, src: u8, dst: u8, data: &[u8]) -> Result<(), String> {
    let pages = data.len().div_ceil(8).max(1);
    let p = pages as u8;
    let mut off = 0;
    for page in 1..=pages {
        let end = (off + 8).min(data.len());
        let chunk = &data[off..end];
        let complete = page == 1;
        sock.send(
            din_id(
                typ,
                complete,
                if complete { p } else { page as u8 },
                src,
                dst,
            ),
            chunk,
        )?;
        off = end;
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

/// BAK request frame `7C 01` with checksum + CR.
fn bak_basic_request() -> Vec<u8> {
    // start=7C, addr, group, len, payload, xor(check), 0x0D
    let body = [0x7Cu8, 0x00, 0x01, 0x00];
    let mut x = 0u8;
    let mut s = 0u8;
    for c in body {
        x ^= c;
        s = s.wrapping_add(c);
    }
    let chk = x ^ s;
    let mut out = body.to_vec();
    out.push(chk);
    out.push(0x0D);
    out
}

/// BAK control frame `START 00 GROUP LEN payload CHK 0D`
/// (CHK = xor ^ sum8 of everything before it — emulator/fake_bak.py).
fn bak_control_frame(start: u8, group: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![start, 0x00, group, payload.len() as u8];
    body.extend_from_slice(payload);
    let mut x = 0u8;
    let mut s = 0u8;
    for c in &body {
        x ^= c;
        s = s.wrapping_add(*c);
    }
    body.push(x ^ s);
    body.push(0x0D);
    body
}

/// `7E D3 01 05`: close the pack's charge MOS. The packs open it on every
/// power cycle; the vendor canapp sends exactly this to re-enable charging
/// (live-verified 2026-12-03: block 6 byte[2] 0x10 -> 0x40 and ~2.5 kW of
/// charge current within seconds).
fn charge_mos_on_frame() -> Vec<u8> {
    bak_control_frame(0x7E, 0xD3, &[0x05])
}

/// `7E D3 01 07`: switch the pack to proactive current-limiting mode (caps
/// its own current at ~20 A). The packs refuse it when they cannot comply.
fn current_limit_on_frame() -> Vec<u8> {
    bak_control_frame(0x7E, 0xD3, &[0x07])
}

/// `7E D3 03 02 02 04`: release the current limiter (len 3 = type+len+sub).
fn current_limit_off_frame() -> Vec<u8> {
    bak_control_frame(0x7E, 0xD3, &[0x02, 0x02, 0x04])
}

/// `7E E3 01`: turn a pack's heat film ON (warm the cells). This is the command
/// the vendor app's `temperatureBalancer` sends (via `bak.(*BAK).OpenHeatfilm`
/// → `7E E3 01`) when a pack is cold; the pack acknowledges by echoing the
/// payload and reports the real state in BAK state block 6 byte[5] 0x10
/// (`HeatedFilmStatusHeatingUp`). The film draws up to ~200 W from the pack.
fn heat_film_on_frame() -> Vec<u8> {
    bak_control_frame(0x7E, 0xE3, &[0x01])
}

/// `7E E3 02`: turn a pack's heat film OFF (`bak.(*BAK).CloseHeatfilm`).
fn heat_film_off_frame() -> Vec<u8> {
    bak_control_frame(0x7E, 0xE3, &[0x02])
}

/// Proactive current-limiting watchdog. The packs expose a pack-local cap
/// (`7E D3 01 07` on, `7E D3 02 04` off); the driver toggles it from the
/// measured bank current with hysteresis, rate-limited, and only when writes
/// are armed. Returns the new "on" state for the next call.
struct CurrentLimit {
    on: bool,
    last_toggle: Instant,
    below_release_since: Option<Instant>,
    fires: u64,
}

impl CurrentLimit {
    fn new() -> Self {
        CurrentLimit {
            on: false,
            last_toggle: Instant::now(),
            below_release_since: None,
            fires: 0,
        }
    }

    fn desired(
        &mut self,
        amps: f64,
        complete: bool,
        d: &crate::config::DerateConfig,
        now: Instant,
    ) -> bool {
        if !self.on {
            self.below_release_since = None;
            return amps > d.current_limit_trip_a;
        }
        if complete && amps < d.current_limit_release_a {
            let since = self.below_release_since.get_or_insert(now);
            return now.duration_since(*since) < Duration::from_secs(d.current_limit_holdoff_s);
        }
        self.below_release_since = None;
        true
    }

    fn drive(
        &mut self,
        sock: &CanSocket,
        packs: &[(u8, u8)],
        amps: f64,
        complete: bool,
        d: &crate::config::DerateConfig,
        writes: bool,
    ) -> bool {
        let want = self.desired(amps, complete, d, Instant::now());
        if want != self.on && self.last_toggle.elapsed() >= Duration::from_secs(5) {
            if want && !writes {
                // Dry-run: note the intent once, do not send.
                self.last_toggle = Instant::now();
                return self.on;
            }
            let frame = if want {
                current_limit_on_frame()
            } else {
                current_limit_off_frame()
            };
            let mut sent = 0;
            for (cab, seat) in packs {
                let addr = (cab << 4) | (seat & 0x0F);
                if send_paged(sock, TYPE_TUNNEL, 0x00, addr, &frame).is_ok() {
                    sent += 1;
                }
            }
            if sent > 0 {
                self.on = want;
                self.last_toggle = Instant::now();
                self.fires += 1;
            }
        }
        self.on
    }
}

/// Heat-film temperature guard — the driver's replacement for the vendor
/// app's `temperatureBalancer`. Commands the packs' heat films (`7E E3 01/02`)
/// from the coldest pack temperature, with hysteresis and a rate limit. The
/// guard is only live when `policy.heat_film.battery_outdoors` is set (an
/// outside, cold installation); a manual `mode` of "on"/"off" forces the films
/// regardless. Every send is gated by `control.writes_enabled` (dry-run notes
/// the intent but does not transmit), like the current limiter.
struct HeatFilm {
    /// Last state commanded to the packs (not the packs' reported state).
    on: bool,
    last_toggle: Instant,
    fires: u64,
}

impl HeatFilm {
    fn new() -> Self {
        HeatFilm {
            on: false,
            last_toggle: Instant::now(),
            fires: 0,
        }
    }

    /// Desired film state. `"on"`/`"off"` force it; `"auto"` runs the
    /// temperature guard, which is idle unless `battery_outdoors`. Hysteresis:
    /// start heating below `on_below_c`, release above `off_above_c` (clamped
    /// to be at least `on_below_c` so a misconfiguration cannot chatter). An
    /// unknown temperature (INFINITY — no pack reported) never commands heat.
    fn desired(
        &self,
        mode: &str,
        battery_outdoors: bool,
        on_below_c: f64,
        off_above_c: f64,
        coldest_c: f64,
    ) -> bool {
        match mode {
            "on" => true,
            "off" => false,
            _ => {
                if !battery_outdoors {
                    return false;
                }
                let release = off_above_c.max(on_below_c);
                if self.on {
                    // Heating: keep going while cold, release once warm.
                    coldest_c < release
                } else {
                    // Idle: start heating once cold.
                    coldest_c < on_below_c
                }
            }
        }
    }

    fn drive(
        &mut self,
        sock: &CanSocket,
        packs: &[(u8, u8)],
        hf: &crate::config::HeatFilmConfig,
        coldest_c: f64,
        writes: bool,
    ) -> bool {
        let want = self.desired(
            &hf.mode,
            hf.battery_outdoors,
            hf.on_below_c,
            hf.off_above_c,
            coldest_c,
        );
        if want != self.on {
            // Rate-limit the auto guard against threshold chatter; a manual
            // on/off responds immediately.
            let manual = matches!(hf.mode.as_str(), "on" | "off");
            let cooled = self.last_toggle.elapsed() >= Duration::from_secs(hf.min_interval_s);
            if manual || cooled {
                if want && !writes {
                    // Dry-run: note the intent once, do not send.
                    self.last_toggle = Instant::now();
                    return self.on;
                }
                let frame = if want {
                    heat_film_on_frame()
                } else {
                    heat_film_off_frame()
                };
                let mut sent = 0;
                for (cab, seat) in packs {
                    let addr = (cab << 4) | (seat & 0x0F);
                    if send_paged(sock, TYPE_TUNNEL, 0x00, addr, &frame).is_ok() {
                        sent += 1;
                    }
                }
                if sent > 0 {
                    self.on = want;
                    self.last_toggle = Instant::now();
                    self.fires += 1;
                }
            }
        }
        self.on
    }
}

/// Pull the BAK record stream out of a type-7 tunnel reply (bytes may carry
/// a leading length/echo; we scan for the first `01 <n>` block start). We
/// reuse `can::parse_bak_report` to validate and strip a known BAK
/// envelope if present, mirroring the live layout.
fn decode_tunnel(data: &[u8]) -> Option<CanBattery> {
    // Prefer the same layout the passive path uses (4-byte header then TLV),
    // but also try from offset 0 in case the tunnel has no header.
    for start in [4usize, 0usize] {
        if data.len() > start + 8 && data[start] == 0x01 {
            let bak = crate::can::parse_bak_report(data, start)?;
            if bak.cells_mv.is_empty() {
                continue;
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
            return Some(CanBattery {
                cabinet: 1,
                position: 0, // filled by caller from src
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
                mos_clear: bak.state.len() >= 3 && bak.protection_clear == Some(true),
                reassert_data: bak.has_soc
                    && bak.has_current
                    && bak.state.get(2).is_some_and(|v| v & 0x20 == 0),
                charge_mos_open: bak.charge_mos_open(),
                discharge_mos_open: bak.discharge_mos_open(),
                charging: bak.charging(),
                current_limiting: bak.current_limiting().unwrap_or(false),
                heat_film_heating: bak.heat_film_heating(),
                last_seen: crate::telemetry::now_unix(),
                // Per-cell voltages and per-sensor temperatures for the
                // Batteries tab (ported from Hannes Westman's fork).
                cells_mv: bak.cells_mv,
                temps_c: bak.temps_c,
            });
        }
    }
    None
}

/// Cabinet seat bitmask for the type-2 set-battery-status command:
/// seat 1 = `0x80`, seat 2 = `0x40`, seat 3 = `0x20`, …, seat 8 = `0x01`
/// (the vendor's `cabinet.init.0` map at `0x1dd5e2c`).
pub fn seat_power_mask(seat: u8) -> Option<u8> {
    (1..=8).contains(&seat).then(|| 0x80u8 >> (seat - 1))
}

/// 2-byte CAN type-2 payload `[a, b]` from the vendor's
/// `cabinet.(*Cabinet).toggleBattery`: ON = `[mask, mask]`, OFF = `[0x00, mask]`.
pub fn seat_power_payload(seat: u8, on: bool) -> Result<[u8; 2], String> {
    let mask = seat_power_mask(seat)
        .ok_or_else(|| format!("invalid cabinet seat {seat} (expected 1..=8)"))?;
    Ok(if on { [mask, mask] } else { [0x00, mask] })
}

/// Send one CAN type-2 seat power command (`dinSetBatteryStatus`) to cabinet
/// `cab` and wait briefly for its type-2 reply from `src = cab << 4`.
/// Returns `Ok(Some(payload))` with the full reply payload (`payload[0] == 1`
/// = OK in the vendor's `toggleBattery`; any other first byte is reported as
/// `"cabinet operation fail"`), `Ok(None)` if the cabinet did not reply in time.
pub fn set_seat_power(
    sock: &CanSocket,
    cab: u8,
    seat: u8,
    on: bool,
    ack_timeout: Duration,
) -> Result<Option<Vec<u8>>, String> {
    if cab == 0 {
        return Err("invalid cabinet 0 (expected >= 1)".into());
    }
    let payload = seat_power_payload(seat, on)?;
    let cab_addr = cab << 4;
    send_paged(sock, TYPE_SET_BATTERY_STATUS, 0x00, cab_addr, &payload)?;
    let mut asm = Assembler::new();
    let deadline = Instant::now() + ack_timeout;
    while Instant::now() < deadline {
        match sock.recv(Duration::from_millis(50)) {
            Ok(Some((id, data))) => {
                let Some(f) = crate::can::parse_din(id, &data) else {
                    continue;
                };
                if f.typ != TYPE_SET_BATTERY_STATUS || f.src != cab_addr {
                    continue;
                }
                if let Some(m) = asm.push(f) {
                    return Ok(Some(m.data));
                }
            }
            Ok(None) => {}
            Err(e) => return Err(format!("can recv: {e}")),
        }
    }
    Ok(None)
}

/// Report from a non-Bmtp cabinet seat power-cycle (`lce probe can-reset`).
#[derive(Default, serde::Serialize)]
pub struct SeatRestartReport {
    pub iface: String,
    pub cabinet: u8,
    pub seat: u8,
    /// Bitmask sent in the CAN type-2 payload for this seat (`0x80 >> (seat-1)`).
    pub seat_mask: u8,
    /// Seats enumerated by the type-5 discovery broadcast before toggling.
    pub discovered: Vec<(u8, u8)>,
    /// First byte of the cabinet's OFF reply (`Some(1)` = OK, `None` = no reply).
    pub off_ack: Option<u8>,
    /// Full payload of the cabinet's OFF reply (empty if no reply).
    pub off_reply: Vec<u8>,
    /// First byte of the cabinet's ON reply (`Some(1)` = OK, `None` = no reply).
    pub on_ack: Option<u8>,
    /// Full payload of the cabinet's ON reply (empty if no reply).
    pub on_reply: Vec<u8>,
    /// True if the seat still answered `7C 01` midway through the OFF window,
    /// proving OFF did not cut its power. `false` is inconclusive on a seat
    /// that was already silent (stuck) before OFF.
    pub off_probe_reported: bool,
    /// True if the seat answered a `7C 01` basic-data poll after power-on.
    pub reporting_after: bool,
    /// Decoded pack report after power-on, if it reported.
    pub battery_after: Option<CanBattery>,
}

/// Non-Bmtp seat recovery (`hermes.ResetModule` → `BatteryHub.RestartBattery`):
/// switch the seat OFF over CAN type 2, wait `off_wait` (probing `7C 01` at
/// the midpoint to see whether power actually dropped), switch it back ON
/// (always attempted, even if the OFF ACK was lost), wait `settle`, then poll
/// `7C 01` to check whether the pack reports again.
///
/// Safety: runs type-5 discovery first and refuses to touch a seat that is
/// not enumerated on the bus.
pub fn restart_seat_on(
    sock: &CanSocket,
    cab: u8,
    seat: u8,
    off_wait: Duration,
    settle: Duration,
) -> Result<SeatRestartReport, String> {
    let mask = seat_power_mask(seat)
        .ok_or_else(|| format!("invalid cabinet seat {seat} (expected 1..=8)"))?;
    if cab == 0 {
        return Err("invalid cabinet 0 (expected >= 1)".into());
    }
    let discovered = discover(sock, Duration::from_secs(2));
    if !discovered.contains(&(cab, seat)) {
        return Err(format!(
            "seat {cab}:{seat} did not answer discovery (present: {discovered:?}); refusing to power-cycle an absent seat"
        ));
    }
    let mut rep = SeatRestartReport {
        cabinet: cab,
        seat,
        seat_mask: mask,
        discovered,
        ..Default::default()
    };
    // OFF: capture reply but always proceed to ON so a lost/rejected OFF ACK
    // cannot skip the power-restore step.
    let off_res = set_seat_power(sock, cab, seat, false, Duration::from_millis(800));
    if off_wait >= Duration::from_millis(600) {
        let probe_wait = Duration::from_millis(500);
        std::thread::sleep((off_wait - probe_wait) / 2);
        let mid = poll_once(sock, &[(cab, seat)], probe_wait);
        rep.off_probe_reported = mid.iter().any(|b| b.cabinet == cab && b.position == seat);
        std::thread::sleep(off_wait - (off_wait - probe_wait) / 2 - probe_wait);
    } else {
        std::thread::sleep(off_wait);
    }
    let on_res = set_seat_power(sock, cab, seat, true, Duration::from_millis(800));
    if let Ok(Some(data)) = off_res.as_ref() {
        rep.off_ack = data.first().copied();
        rep.off_reply = data.clone();
    }
    if let Ok(Some(data)) = on_res.as_ref() {
        rep.on_ack = data.first().copied();
        rep.on_reply = data.clone();
    }

    // Settle window: poll `7C 01` until the seat reports basic data (the
    // vendor waits 7 s before `helloAtBattery`).
    let deadline = Instant::now() + settle;
    while Instant::now() < deadline && !rep.reporting_after {
        let got = poll_once(sock, &[(cab, seat)], Duration::from_millis(500));
        if let Some(b) = got
            .into_iter()
            .find(|b| b.cabinet == cab && b.position == seat)
        {
            rep.reporting_after = true;
            rep.battery_after = Some(b);
        }
    }
    if let Err(e) = on_res {
        return Err(format!("seat power-on failed after off-window: {e}"));
    }
    if let Err(e) = off_res {
        return Err(format!("seat power-off failed (power-on was sent): {e}"));
    }
    Ok(rep)
}

/// One-shot cabinet seat power-cycle on `iface` using the vendor's exact
/// timings (5 s off, 7 s settle). Driver, vendor app and cabinet bridge must
/// be stopped.
pub fn restart_seat(iface: &str, cab: u8, seat: u8) -> Result<SeatRestartReport, String> {
    let sock = CanSocket::open(iface)?;
    let mut rep = restart_seat_on(
        &sock,
        cab,
        seat,
        Duration::from_secs(5),
        Duration::from_secs(7),
    )?;
    rep.iface = iface.to_string();
    Ok(rep)
}

/// One active poll pass across discovered packs. Returns batteries read.
pub fn poll_once(sock: &CanSocket, packs: &[(u8, u8)], timeout: Duration) -> Vec<CanBattery> {
    // Ask each pack for basic data via the tunnel, then read replies.
    let req = bak_basic_request();
    for (cab, seat) in packs {
        let addr = (cab << 4) | (seat & 0x0F);
        let _ = send_paged(sock, TYPE_TUNNEL, 0x00, addr, &req);
    }
    let mut asm = Assembler::new();
    let mut out = Vec::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match sock.recv(Duration::from_millis(100)) {
            Ok(Some((id, data))) => {
                if let Some(f) = crate::can::parse_din(id, &data) {
                    collect(f, &mut asm, &mut out);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    out
}

/// Status answer: `[state, b1, mask, water_hi, water_lo, temp_hi, temp_lo, ..]`
/// from `src = cab << 4`.
fn parse_cabinet_status(m: &crate::can::DinMessage) -> Option<CabinetStatus> {
    if m.typ != TYPE_CABINET_STATUS || m.src & 0x0F != 0 || m.data.len() < 7 {
        return None;
    }
    Some(CabinetStatus {
        cabinet: m.src >> 4,
        water_raw: u16::from_be_bytes([m.data[3], m.data[4]]),
        last_seen: crate::telemetry::now_unix(),
    })
}

/// Ask every cabinet for its status. Read-only. Returns as soon as all have
/// answered, or after `timeout`.
fn poll_cabinets(sock: &CanSocket, packs: &[(u8, u8)], timeout: Duration) -> Vec<CabinetStatus> {
    let mut cabinets: Vec<u8> = packs.iter().map(|(cab, _)| *cab).collect();
    cabinets.sort_unstable();
    cabinets.dedup();
    for cab in &cabinets {
        let _ = send_paged(sock, TYPE_CABINET_STATUS, 0x00, cab << 4, &[0x00]);
    }
    let mut asm = Assembler::new();
    let mut out: Vec<CabinetStatus> = Vec::new();
    let deadline = Instant::now() + timeout;
    while out.len() < cabinets.len() && Instant::now() < deadline {
        match sock.recv(Duration::from_millis(50)) {
            Ok(Some((id, data))) => {
                let status = crate::can::parse_din(id, &data)
                    .filter(|f| f.typ == TYPE_CABINET_STATUS)
                    .and_then(|f| asm.push(f))
                    .and_then(|m| parse_cabinet_status(&m));
                if let Some(s) = status {
                    if !out.iter().any(|o| o.cabinet == s.cabinet) {
                        out.push(s);
                    }
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    out
}

fn collect(f: DinFrame, asm: &mut Assembler, out: &mut Vec<CanBattery>) {
    if f.typ != TYPE_TUNNEL {
        return;
    }
    let seat_addr = f.src;
    if let Some(m) = asm.push(f) {
        if let Some(mut b) = decode_tunnel(&m.data) {
            b.cabinet = seat_addr >> 4;
            b.position = seat_addr & 0x0F;
            out.push(b);
        }
    }
}

/// Seats that discovery enumerated on the bus (present) but that produced no
/// basic-data report in a poll cycle. Returns those silent for `at_least`
/// consecutive cycles — the "addressable but stuck" state (present on the bus
/// and answering discovery, yet reporting no pack data), which the vendor treats
/// as a stuck module (battery-restart / ResetModule). `silent` is a persistent
/// per-seat counter kept across cycles; it is cleared when a seat reports or
/// when a seat drops off discovery.
pub fn stuck_seats(
    present: &[(u8, u8)],
    reported: &[(u8, u8)],
    silent: &mut std::collections::HashMap<(u8, u8), u32>,
    at_least: u32,
) -> Vec<(u8, u8)> {
    for p in present {
        if reported.contains(p) {
            silent.remove(p);
        } else {
            *silent.entry(*p).or_insert(0) += 1;
        }
    }
    silent.retain(|k, _| present.contains(k));
    let mut out: Vec<(u8, u8)> = present
        .iter()
        .copied()
        .filter(|p| silent.get(p).copied().unwrap_or(0) >= at_least)
        .collect();
    out.sort_unstable();
    out
}

/// Consecutive poll cycles a discovered seat must stay silent before we call it
/// stuck. At ~2.5 s/cycle this is a comfortable margin over transient misses.
const STUCK_AFTER_CYCLES: u32 = 5;

/// Discover cabinets via type-5 broadcast; returns (cab, seat) pairs. The
/// reply mask has bit 7 = seat 1.
pub fn discover(sock: &CanSocket, timeout: Duration) -> Vec<(u8, u8)> {
    let _ = send_paged(sock, TYPE_DISCOVERY, 0x00, 0xff, &[0x04]);
    let mut packs = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut asm = Assembler::new();
    while Instant::now() < deadline {
        match sock.recv(Duration::from_millis(100)) {
            Ok(Some((id, data))) => {
                if let Some(f) = crate::can::parse_din(id, &data) {
                    if f.typ != TYPE_DISCOVERY {
                        continue;
                    }
                    if let Some(m) = asm.push(f) {
                        // reply: [05, mask, uuid...]
                        if m.data.len() >= 2 && m.data[0] == 0x05 {
                            let cabinet = m.src >> 4;
                            let mask = m.data[1];
                            // Seat mask: real cabinets put seat 1 in bit 7
                            // (PR #2: "mask bit 7 = seat 1"), so 0xE0 =
                            // seats 1..3. Some emulators use LSB-first
                            // (0x07 = seats 1..3). Detect by which half is
                            // set so both layouts map to seats 1..N.
                            let msb_first = mask >= 0x10 || mask & 0xF0 != 0;
                            for bit in 0..8u8 {
                                let set = if msb_first {
                                    mask & (0x80 >> bit) != 0
                                } else {
                                    mask & (1 << bit) != 0
                                };
                                if set {
                                    // 0x80>>bit for MSB-first and 1<<bit for
                                    // LSB-first both enumerate seat 1 first.
                                    packs.push((cabinet, bit + 1));
                                }
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    packs.sort();
    packs.dedup();
    packs
}

/// One-shot probe used by `--can-poll`.
pub fn probe(iface: &str, seconds: u64) -> Result<Vec<CanBattery>, String> {
    let sock = CanSocket::open(iface)?;
    let mut packs = discover(&sock, Duration::from_secs(3));
    let telem = TelemStore::new();
    let _ = telem;
    // If discovery is unanswered, fall back to the known 1:1..3 layout.
    if packs.is_empty() {
        packs = vec![(1, 1), (1, 2), (1, 3)];
    }
    let mut best: Vec<CanBattery> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
    while Instant::now() < deadline {
        let got = poll_once(&sock, &packs, Duration::from_millis(1200));
        for b in got {
            if let Some(old) = best
                .iter_mut()
                .find(|x| x.cabinet == b.cabinet && x.position == b.position)
            {
                *old = b;
            } else {
                best.push(b);
            }
        }
    }
    best.sort_by_key(|b| (b.cabinet, b.position));
    Ok(best)
}

/// Report from an active seat poke (diagnostic only).
#[derive(Default, serde::Serialize)]
pub struct PokeReport {
    pub iface: String,
    pub target: (u8, u8),
    /// Tunnel address of the target: `(cabinet << 4) | seat`.
    pub target_addr: u8,
    /// Seats the type-5 discovery broadcast enumerated.
    pub discovered: Vec<(u8, u8)>,
    /// True if any frame arrived from the target's source address.
    pub answered: bool,
    /// Decoded pack for the target, if it reported basic data.
    pub battery: Option<CanBattery>,
    /// Every distinct source address that answered, with a frame count — lets a
    /// silent seat be told apart from one answering under a different address.
    pub addrs_seen: std::collections::BTreeMap<u8, u64>,
    /// Bounded raw frames from the target's source address as `"<id8hex>:<data hex>"`.
    /// A seat that answers only discovery/ACK (bootloader or cabinet-fronted) looks
    /// different from one emitting BMS app payloads, so the hex decides whether a
    /// non-reporting module is alive-but-stuck or genuinely dead.
    pub frames: Vec<String>,
}

/// Frames captured per poked seat, enough to decode the payload offline without
/// ballooning the JSON.
const POKE_FRAME_CAP: usize = 48;

/// Active, **read-only** poke of one cabinet/seat (diagnostic only; the driver
/// and vendor app must be stopped). Sends the type-5 discovery broadcast, then
/// a `7C 01` basic-data request (`bak_basic_request`) to the seat's tunnel
/// address, and reports whether that seat answers. Sends no control frames —
/// no charge-MOS (`7E D3 01 05`) and no current-limit commands — so it cannot
/// change battery state. Used to answer "is the dropped module addressable on
/// the bus at all, or silent?".
pub fn poke(iface: &str, cab: u8, seat: u8, seconds: u64) -> Result<PokeReport, String> {
    let sock = CanSocket::open(iface)?;
    let target_addr = (cab << 4) | (seat & 0x0F);
    let mut rep = PokeReport {
        iface: iface.to_string(),
        target: (cab, seat),
        target_addr,
        discovered: discover(&sock, Duration::from_secs(3)),
        ..Default::default()
    };
    let req = bak_basic_request();
    let mut asm = Assembler::new();
    let mut got: Vec<CanBattery> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(seconds.max(2));
    let mut next_req = Instant::now();
    while Instant::now() < deadline {
        if Instant::now() >= next_req {
            let _ = send_paged(&sock, TYPE_TUNNEL, 0x00, target_addr, &req);
            next_req = Instant::now() + Duration::from_millis(400);
        }
        match sock.recv(Duration::from_millis(100)) {
            Ok(Some((id, data))) => {
                // Capture every raw frame on the wire (not only DIN-parseable ones):
                // a module stuck in a bootloader may emit standard-id or non-DIN
                // traffic that parse_din drops, and that is exactly what we want to see.
                if rep.frames.len() < POKE_FRAME_CAP {
                    let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
                    rep.frames.push(format!("{id:08x}:{hex}"));
                }
                if let Some(f) = crate::can::parse_din(id, &data) {
                    *rep.addrs_seen.entry(f.src).or_insert(0) += 1;
                    if f.src == target_addr {
                        rep.answered = true;
                    }
                    collect(f, &mut asm, &mut got);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    rep.battery = got
        .into_iter()
        .find(|b| b.cabinet == cab && b.position == seat);
    Ok(rep)
}

/// One sample of the target pack during a heat-film test pulse.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct HeatFilmSample {
    /// Milliseconds since the pulse started.
    pub ms: u64,
    /// The pack's reported heat-film state (BAK state block 6 byte[5] 0x10,
    /// `HeatedFilmStatusHeatingUp`).
    pub heating: bool,
    /// Pack current (mA, + = charging). The film draws from the pack, so a
    /// live film shows up here even before the status bit is trusted.
    pub current_ma: i32,
    pub temp_min_c: f64,
    pub temp_max_c: f64,
}

/// Result of a bounded heat-film test pulse.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct HeatFilmTestReport {
    pub iface: String,
    pub cabinet: u8,
    pub seat: u8,
    /// Tunnel address written to: `(cabinet << 4) | seat`.
    pub target_addr: u8,
    /// True when every housekeeping-MCU inverter switch read 0 at test start
    /// (the unit was in a sleep window). None when the MCU sysfs was
    /// unreadable, so the operator can confirm the sleep context themselves.
    pub inverters_off: Option<bool>,
    /// Pack state just before the pulse.
    pub baseline: Option<HeatFilmSample>,
    /// Whether the ON command frame was transmitted.
    pub on_sent: bool,
    /// Samples taken during the pulse window.
    pub samples: Vec<HeatFilmSample>,
    /// Whether the OFF (dead-man) command frame was transmitted.
    pub off_sent: bool,
    /// Pack state after the OFF command.
    pub after_off: Option<HeatFilmSample>,
    /// True when any in-pulse sample reported the film heating.
    pub any_heating: bool,
}

fn hf_sample(b: &CanBattery, ms: u64) -> HeatFilmSample {
    HeatFilmSample {
        ms,
        heating: b.heat_film_heating,
        current_ma: b.current_ma,
        temp_min_c: b.temp_min_c,
        temp_max_c: b.temp_max_c,
    }
}

/// Read the housekeeping-MCU inverter switches (`inverter_<n>`); None when the
/// sysfs directory is unreadable or holds no switch. Records whether the unit
/// was asleep at test start.
fn read_inverters_off(mcu_dir: &str) -> Option<bool> {
    let mut all_off = true;
    let mut seen = false;
    if let Ok(entries) = std::fs::read_dir(mcu_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let idx = name.strip_prefix("inverter_").unwrap_or("");
            if idx.is_empty() || !idx.bytes().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if let Ok(v) = std::fs::read_to_string(e.path()) {
                seen = true;
                if v.trim() != "0" {
                    all_off = false;
                }
            }
        }
    }
    if seen {
        Some(all_off)
    } else {
        None
    }
}

/// Bounded, dead-man-protected heat-film test. While the unit is (ideally) in
/// a sleep window, pulse the heat film ON on one pack, sample its reported
/// state and current for `pulse_secs`, then force it OFF and confirm. The OFF
/// command is sent on every path after the ON attempt, so a sampling error
/// cannot leave the film on. Opens its own CAN socket: the driver may be
/// stopped, or may keep running and hold the sleep window (SocketCAN lets a
/// second socket share the bus; this probe only transmits two frames).
pub fn heat_film_test(
    iface: &str,
    cab: u8,
    seat: u8,
    pulse_secs: u64,
    mcu_dir: &str,
) -> Result<HeatFilmTestReport, String> {
    if cab == 0 {
        return Err("invalid cabinet 0 (expected >= 1)".into());
    }
    if !(1..=8).contains(&seat) {
        return Err(format!("invalid seat {seat} (expected 1..=8)"));
    }
    let sock = CanSocket::open(iface)?;
    let addr = (cab << 4) | (seat & 0x0F);
    let packs = [(cab, seat)];
    let poll = |s: &CanSocket| -> Option<CanBattery> {
        poll_once(s, &packs, Duration::from_millis(700))
            .into_iter()
            .find(|b| b.cabinet == cab && b.position == seat)
    };
    let mut rep = HeatFilmTestReport {
        iface: iface.to_string(),
        cabinet: cab,
        seat,
        target_addr: addr,
        inverters_off: read_inverters_off(mcu_dir),
        ..Default::default()
    };
    if let Some(b) = poll(&sock) {
        rep.baseline = Some(hf_sample(&b, 0));
    }
    // ON (best effort — the dead-man OFF below is sent regardless).
    rep.on_sent = send_paged(&sock, TYPE_TUNNEL, 0x00, addr, &heat_film_on_frame()).is_ok();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(pulse_secs.max(1));
    while Instant::now() < deadline {
        if let Some(b) = poll(&sock) {
            let ms = start.elapsed().as_millis() as u64;
            rep.any_heating |= b.heat_film_heating;
            rep.samples.push(hf_sample(&b, ms));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // DEAD-MAN: always send OFF, then confirm.
    rep.off_sent = send_paged(&sock, TYPE_TUNNEL, 0x00, addr, &heat_film_off_frame()).is_ok();
    std::thread::sleep(Duration::from_millis(800));
    if let Some(b) = poll(&sock) {
        rep.after_off = Some(hf_sample(&b, start.elapsed().as_millis() as u64));
    }
    Ok(rep)
}

/// Continuous active poller for the service (when the vendor app is retired).
/// `cfg` gates the charge-MOS re-assert behind `control.writes_enabled`.
pub fn start(iface: String, telem: Arc<TelemStore>, cfg: Arc<crate::config::Store>) {
    telem.track_seats(&cfg.get().hardware.expected_bak_seats);
    std::thread::Builder::new()
        .name("can-poll".into())
        .spawn(move || loop {
            match run_loop(&iface, &telem, &cfg) {
                Ok(()) => {}
                Err(e) => {
                    telem.add_event(
                        "warn",
                        "can",
                        format!("active poll {iface}: {e} (retry 5s)"),
                    );
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        })
        .expect("spawn can poller");
}

// Only consider replies collected in this poll. The inverter sleep state
// is not evidence that a BMS has cleared a protection condition.
fn may_reassert(
    target: (u8, u8),
    expected: &[(u8, u8)],
    got: &[CanBattery],
    d: &crate::config::DerateConfig,
) -> bool {
    got.iter().any(|b| (b.cabinet, b.position) == target)
        && expected
            .iter()
            .all(|id| got.iter().any(|b| (b.cabinet, b.position) == *id))
        && got.iter().all(|b| {
            b.mos_clear
                && ((b.cabinet, b.position) != target
                    || (b.charge_mos_open
                        && b.reassert_data
                        && b.voltage_mv > 0
                        && b.cell_min_mv > 0
                        && !b.temps_c.is_empty()
                        && b.temp_min_c > d.charge_temp_min_c
                        && b.temp_max_c < d.charge_temp_max_c
                        && b.soc_hundredths
                            .is_some_and(|v| f64::from(v) < 100.0 * d.soc_hard_stop_percent)))
        })
}

/// Charge-MOS watch: a pack with an open charge path accepts no charge
/// current at all (setpoints verify, 0 W flows). The vendor canapp closes it
/// with D3 05; do the same, rate-limited per pack, when writes are enabled
/// and every known seat's protection data is clear.
#[derive(Default)]
struct ChargeMosWatch {
    /// Last time we sent D3 05 per pack. A veto does not touch this, so a
    /// cleared fault or a returning peer is acted on at the very next poll.
    asserted: std::collections::HashMap<(u8, u8), Instant>,
    /// Packs already alarmed about (log on state change only).
    alarmed: std::collections::HashSet<(u8, u8)>,
}

impl ChargeMosWatch {
    /// `send` is `None` when control writes are disabled (read-only).
    fn observe(
        &mut self,
        telem: &TelemStore,
        expected: &[(u8, u8)],
        got: &[CanBattery],
        d: &crate::config::DerateConfig,
        now: Instant,
        mut send: Option<impl FnMut(u8, &[u8]) -> Result<(), String>>,
    ) {
        for b in got {
            let id = (b.cabinet, b.position);
            if b.charge_mos_open {
                if self.alarmed.insert(id) {
                    telem.add_event(
                        "error",
                        "can",
                        format!(
                        "pack {}-{}: charge MOS open — battery will not charge (BAK state block 6)",
                        b.cabinet, b.position),
                    );
                }
                let due = self
                    .asserted
                    .get(&id)
                    .map(|t| now.saturating_duration_since(*t) > Duration::from_secs(60))
                    .unwrap_or(true);
                if !due || !may_reassert(id, expected, got, d) {
                    continue;
                }
                let Some(tx) = send.as_mut() else {
                    continue;
                };
                let _ = tx(
                    (b.cabinet << 4) | (b.position & 0x0F),
                    &charge_mos_on_frame(),
                );
                self.asserted.insert(id, now);
                telem.add_event(
                    "warn",
                    "can",
                    format!(
                        "pack {}-{}: re-asserted charge MOS closed (7E D3 01 05)",
                        b.cabinet, b.position
                    ),
                );
            } else {
                if self.alarmed.remove(&id) {
                    telem.add_event(
                        "info",
                        "can",
                        format!("pack {}-{}: charge MOS closed again", b.cabinet, b.position),
                    );
                }
                self.asserted.remove(&id);
            }
        }
    }
}

fn poll_targets(mut packs: Vec<(u8, u8)>) -> (Vec<(u8, u8)>, bool) {
    let assumed = packs.is_empty();
    if assumed {
        packs = vec![(1, 1), (1, 2), (1, 3)];
    }
    (packs, assumed)
}

#[derive(Default)]
struct SeatWatch {
    silent: std::collections::HashMap<(u8, u8), u32>,
    alarmed: std::collections::HashSet<(u8, u8)>,
}

impl SeatWatch {
    fn observe(
        &mut self,
        telem: &TelemStore,
        packs: &[(u8, u8)],
        assumed: bool,
        got: &[CanBattery],
    ) -> Vec<(u8, u8)> {
        // Present-but-silent seats: discovered on the bus yet not reporting.
        let reported: Vec<(u8, u8)> = got.iter().map(|b| (b.cabinet, b.position)).collect();
        let stuck = if assumed {
            self.silent.clear();
            Vec::new()
        } else {
            stuck_seats(packs, &reported, &mut self.silent, STUCK_AFTER_CYCLES)
        };
        for s in &stuck {
            if self.alarmed.insert(*s) {
                telem.add_event(
                    "error",
                    "can",
                    format!(
                        "battery {}-{}: on the bus but not reporting (stuck) — capture raw frames with `lce probe can-poke {} {}`; vendor remedies: `lce probe can-reset {} {}` (cabinet seat power-cycle over CAN type 2, works without sidecar Bmtp) or `lce probe mcu-reset {} --mcu-port /dev/ttymxc2` (Bmtp 0x000b, 0-based pack index); stop vendor app / lce-driver first",
                        s.0, s.1, s.0, s.1, s.0, s.1, s.1.saturating_sub(1)
                    ),
                );
            }
        }
        for s in self.alarmed.iter().copied().collect::<Vec<_>>() {
            if reported.contains(&s) {
                self.alarmed.remove(&s);
                telem.add_event(
                    "info",
                    "can",
                    format!("battery {}-{}: reporting again", s.0, s.1),
                );
            }
        }
        if got.is_empty() {
            // No regular bank update on this path. Do not refresh updated_at.
            telem.set_stuck_seats(stuck.clone());
        }
        stuck
    }
}

/// Other sources update the global timestamp even when a BAK seat is silent.
pub(crate) fn bank_ready(can: &crate::telemetry::CanState, now: u64) -> bool {
    if can.water_since != 0 {
        return false;
    }
    if !can.active_poll {
        return true;
    }
    !can.batteries.is_empty()
        && !can.expected_seats.is_empty()
        && can
            .expected_seats
            .iter()
            .all(|id| can.batteries.iter().any(|b| (b.cabinet, b.position) == *id))
        && can
            .batteries
            .iter()
            .all(|b| b.last_seen > 0 && b.last_seen <= now && now - b.last_seen <= PACK_STALE_SECS)
}

/// Turns the cabinets' water readings into an alarm.
#[derive(Default)]
struct WaterWatch {
    wet_since: Option<Instant>,
    dry_since: Option<Instant>,
}

impl WaterWatch {
    /// Whether the alarm is on after this round. `wet`: a cabinet's last
    /// answer said water. `answered`: a cabinet answered in this round.
    fn step(&mut self, alarm: bool, wet: bool, answered: bool, now: Instant) -> bool {
        if wet {
            self.dry_since = None;
            let since = *self.wet_since.get_or_insert(now);
            return alarm || now - since >= WATER_CONFIRM;
        }
        if !answered {
            return alarm;
        }
        self.wet_since = None;
        let since = *self.dry_since.get_or_insert(now);
        alarm && now - since < WATER_DRY
    }

    fn observe(&mut self, telem: &TelemStore, answered: bool, now: Instant) {
        let can = telem.current().can;
        let was = can.water_since != 0;
        let alarm = self.step(was, can.last_answer_wet(), answered, now);
        if alarm == was {
            return;
        }
        // Not `update`: no pack was measured, the bank watchdog must not see
        // a fresh reading.
        telem.set_water_since(if alarm {
            crate::telemetry::now_unix()
        } else {
            0
        });
        if alarm {
            let wet: Vec<String> = can
                .cabinets
                .iter()
                .filter(|c| c.water())
                .map(|c| format!("cabinet {} (sensor {})", c.cabinet, c.water_raw))
                .collect();
            telem.add_event(
                "error",
                "battery",
                format!(
                    "WATER in {}: stopping the battery and switching the inverters off",
                    wet.join(", ")
                ),
            );
        } else {
            telem.add_event(
                "info",
                "battery",
                format!(
                    "cabinets dry for {} min: water alarm over",
                    WATER_DRY.as_secs() / 60
                ),
            );
        }
    }
}

fn run_loop(iface: &str, telem: &TelemStore, cfg: &crate::config::Store) -> Result<(), String> {
    let sock = CanSocket::open(iface)?;
    telem.update(|s| {
        s.can.enabled = true;
        s.can.iface = iface.to_string();
    });
    telem.add_event("info", "can", format!("active BMS poll on {iface}"));
    // Discover once; refresh every 60 s.
    let (mut packs, mut assumed) = poll_targets(discover(&sock, Duration::from_secs(3)));
    let mut frames = 0u64;
    let mut last_disc = Instant::now();
    let mut last_cabinets: Option<Instant> = None;
    let mut water = WaterWatch::default();
    let mut mos_watch = ChargeMosWatch::default();
    let mut watch = SeatWatch::default();
    let mut spread_alarmed = false;
    let mut climit = CurrentLimit::new();
    let mut climit_prev = false;
    let mut hfilm = HeatFilm::new();
    let mut hfilm_prev = false;
    loop {
        if last_disc.elapsed() > Duration::from_secs(60) {
            let p = discover(&sock, Duration::from_secs(2));
            if !p.is_empty() {
                packs = p;
                assumed = false;
            }
            last_disc = Instant::now();
        }
        // Fallback probe addresses are guesses. Only actual discovery and
        // replies can extend the configured roster, never shrink it on a retry.
        if !assumed {
            telem.track_seats(&packs);
        }
        let got = poll_once(&sock, &packs, Duration::from_millis(2500));
        frames += got.len() as u64;
        // A wet cabinet is asked again on every round.
        if water.wet_since.is_some()
            || last_cabinets.is_none_or(|t| t.elapsed() >= CABINET_STATUS_EVERY)
        {
            last_cabinets = Some(Instant::now());
            let answers = poll_cabinets(&sock, &packs, Duration::from_millis(300));
            let answered = !answers.is_empty();
            telem.set_cabinets(answers);
            water.observe(telem, answered, Instant::now());
        }
        let stuck = watch.observe(telem, &packs, assumed, &got);
        if got.is_empty() {
            climit.below_release_since = None;
        } else {
            let current = cfg.get();
            let mut send = |dst: u8, frame: &[u8]| send_paged(&sock, TYPE_TUNNEL, 0x00, dst, frame);
            mos_watch.observe(
                telem,
                &telem.current().can.expected_seats,
                &got,
                &current.policy.derate,
                Instant::now(),
                current.control.writes_enabled.then_some(&mut send),
            );
            let list = got;
            let mut spread: Option<(u16, u16)> = None;
            telem.update(|s| {
                for b in &list {
                    let seat = (b.cabinet, b.position);
                    if !s.can.expected_seats.contains(&seat) {
                        s.can.expected_seats.push(seat);
                    }
                    if let Some(old) = s
                        .can
                        .batteries
                        .iter_mut()
                        .find(|x| x.cabinet == b.cabinet && x.position == b.position)
                    {
                        *old = b.clone();
                    } else {
                        s.can.batteries.push(b.clone());
                    }
                }
                s.can.frames += 4 * packs.len() as u64;
                s.can.messages += list.len() as u64;
                s.can.stuck = stuck;
                // Aggregate over every pack heard recently, not just the
                // ones that answered this cycle.
                let now = crate::telemetry::now_unix();
                let fresh: Vec<CanBattery> = s
                    .can
                    .batteries
                    .iter()
                    .filter(|b| now.saturating_sub(b.last_seen) <= PACK_STALE_SECS)
                    .cloned()
                    .collect();
                if fresh.len() >= 2 {
                    let min = fresh.iter().map(|b| b.soc_percent).min().unwrap_or(0);
                    let max = fresh.iter().map(|b| b.soc_percent).max().unwrap_or(0);
                    spread = Some((min, max));
                }
                crate::can::apply_bank(&mut s.battery, &fresh);
            });
            // Proactive current limiting: toggle the packs' own cap from the
            // measured bank current with hysteresis (protective, rate-limited,
            // writes armed only).
            {
                let cfg0 = cfg.get();
                let d = &cfg0.policy.derate;
                let st = telem.current();
                let on = if d.enabled && d.proactive_current_limit {
                    let complete = packs.iter().all(|&(cab, seat)| {
                        list.iter().any(|b| b.cabinet == cab && b.position == seat)
                    });
                    climit.drive(
                        &sock,
                        &packs,
                        st.battery.current_a.abs(),
                        complete,
                        d,
                        cfg0.control.writes_enabled,
                    )
                } else {
                    climit.below_release_since = None;
                    false
                };
                if on != climit_prev {
                    telem.add_event(
                        if on { "warn" } else { "info" },
                        "battery",
                        if on {
                            format!(
                                "proactive current limiting ON ({:.0} A > {:.0} A)",
                                st.battery.current_a.abs(),
                                d.current_limit_trip_a
                            )
                        } else {
                            "proactive current limiting OFF".to_string()
                        },
                    );
                    climit_prev = on;
                }
                telem.update(|s| s.battery.current_limiting = on);
            }
            // Heat-film temperature guard (the driver's replacement for the
            // vendor temperatureBalancer): warm the packs when cold, release
            // when warm. Live only when policy.heat_film.battery_outdoors (or a
            // manual mode); runs through sleep too — the films are pack-side,
            // independent of the inverters. Gated by control.writes_enabled.
            {
                let cfg0 = cfg.get();
                let hf = &cfg0.policy.heat_film;
                // Coldest temperature this cycle, from packs that actually
                // reported one (a pack with no temps reads 0.0 and must not be
                // mistaken for "cold"). INFINITY when none reported → the guard
                // holds its current state rather than guessing.
                let coldest = list
                    .iter()
                    .filter(|b| !b.temps_c.is_empty())
                    .map(|b| b.temp_min_c)
                    .fold(f64::INFINITY, f64::min);
                let on = hfilm.drive(&sock, &packs, hf, coldest, cfg0.control.writes_enabled);
                if on != hfilm_prev {
                    let detail = if coldest.is_finite() {
                        format!(" (coldest pack {:.1} °C)", coldest)
                    } else {
                        String::new()
                    };
                    telem.add_event(
                        "info",
                        "battery",
                        if on {
                            format!("heat film ON, mode {}{}", hf.mode, detail)
                        } else {
                            format!("heat film OFF, mode {}{}", hf.mode, detail)
                        },
                    );
                    hfilm_prev = on;
                }
                telem.update(|s| s.battery.heat_film_mode = hf.mode.clone());
            }
            // Spread watch: log on state change only.
            if let Some((min, max)) = spread {
                if max - min >= SOC_SPREAD_WARN {
                    if !spread_alarmed {
                        spread_alarmed = true;
                        telem.add_event("warn", "can", format!(
                            "pack SoC spread {min}-{max}% ({} points) — gauges diverging; a full charge re-anchors them",
                            max - min));
                    }
                } else if spread_alarmed {
                    spread_alarmed = false;
                    telem.add_event(
                        "info",
                        "can",
                        format!("pack SoC spread back to {min}-{max}%"),
                    );
                }
            }
        }
        let _ = frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn water_alarm_needs_lasting_water_and_ends_after_lasting_dryness() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let telem = TelemStore::new();
        let mut w = WaterWatch::default();
        let mut round = |cabinet: u8, raw: Option<u16>, s: u64| {
            let answers: Vec<CabinetStatus> = raw
                .map(|water_raw| CabinetStatus {
                    cabinet,
                    water_raw,
                    last_seen: 1,
                })
                .into_iter()
                .collect();
            let answered = !answers.is_empty();
            telem.set_cabinets(answers);
            w.observe(&telem, answered, at(s));
            telem.current().can.water_since != 0
        };
        assert!(!round(1, Some(720), 0));
        assert!(!round(2, Some(720), 1));
        // A short dip is not an alarm.
        assert!(!round(1, Some(600), 10));
        assert!(!round(1, Some(720), 13));
        assert!(!round(1, Some(600), 16));
        // Falling silent after a wet answer does not clear it.
        assert!(!round(1, None, 19));
        assert!(round(1, None, 21));
        // The other cabinet being dry does not end the alarm.
        assert!(round(2, Some(720), 700));
        // Dry for ten minutes does; one wet answer starts the wait again.
        assert!(round(1, Some(620), 1000));
        assert!(round(1, Some(619), 1300));
        assert!(round(1, Some(720), 1310));
        assert!(round(1, Some(720), 1909));
        assert!(!round(1, Some(720), 1910));
        let log: Vec<String> = telem.events().into_iter().map(|e| e.message).collect();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].contains("WATER in cabinet 1 (sensor 600)"));

        // A CAN restart in the middle of an alarm keeps it.
        telem.set_water_since(1);
        WaterWatch::default().observe(&telem, true, at(2000));
        assert_ne!(telem.current().can.water_since, 0);
        // While it is on, the bank is not usable, however fresh the packs are.
        assert!(!telem.bank_ready(false));
        telem.set_water_since(0);
        assert!(telem.bank_ready(false));
    }

    #[test]
    fn cabinet_status_reads_the_water_word() {
        let msg = |src, data: &[u8]| crate::can::DinMessage {
            typ: TYPE_CABINET_STATUS,
            src,
            dst: 0,
            data: data.to_vec(),
        };
        // Live answer of a dry cabinet 1.
        let live = [0x02, 0xF8, 0x00, 0x02, 0xD4, 0x00, 0x00, 0x00];
        let s = parse_cabinet_status(&msg(0x10, &live)).unwrap();
        assert_eq!((s.cabinet, s.water_raw, s.water()), (1, 724, false));
        let mut wet = live;
        wet[3..5].copy_from_slice(&619u16.to_be_bytes());
        assert!(parse_cabinet_status(&msg(0x10, &wet)).unwrap().water());
        assert!(parse_cabinet_status(&msg(0x10, &live[..6])).is_none());
        assert!(parse_cabinet_status(&msg(0x11, &live)).is_none(), "a pack");

        // A silent cabinet keeps its last answer.
        let t = TelemStore::new();
        t.set_cabinets(vec![s.clone()]);
        t.set_cabinets(vec![]);
        assert_eq!(t.current().can.cabinets, [s]);
        assert_eq!(t.current().updated_at, 0);
    }

    #[test]
    fn bank_tracks_real_seats_across_shorter_discovery_and_silence() {
        for n in [1, 2, 4, 8] {
            let t = TelemStore::new();
            assert!(t.bank_ready(false));
            assert!(!t.bank_ready(true));
            let ids: Vec<_> = (1..=n).map(|p| (2, p)).collect();
            t.track_seats(&ids);
            t.track_seats(&ids[1..]);
            assert!(!t.bank_ready(true));
            let mut can = t.current().can;
            assert_eq!(can.expected_seats, ids);
            for (c, p) in ids {
                let mut b = report(c, p);
                b.last_seen = 100;
                can.batteries.push(b);
            }
            assert!(bank_ready(&can, 130));
            assert!(!bank_ready(&can, 131));
            can.batteries[0].last_seen = 132;
            assert!(!bank_ready(&can, 131));
            can.batteries.remove(0);
            assert!(!bank_ready(&can, 100));
        }
    }

    fn report(cabinet: u8, position: u8) -> CanBattery {
        CanBattery {
            cabinet,
            position,
            ..Default::default()
        }
    }

    #[test]
    fn seat_watch_distinguishes_discovery_from_fallback() {
        let t = TelemStore::new();
        let mut w = SeatWatch::default();
        let (targets, guessed) = poll_targets(vec![]);
        for _ in 0..STUCK_AFTER_CYCLES {
            assert!(w.observe(&t, &targets, guessed, &[]).is_empty());
        }
        let (real, assumed) = poll_targets(vec![(1, 1), (1, 2), (1, 3)]);
        let got = [report(1, 1), report(1, 3)];
        for _ in 1..STUCK_AFTER_CYCLES {
            assert!(w.observe(&t, &real, assumed, &got).is_empty());
        }
        assert_eq!(w.observe(&t, &real, assumed, &got), [(1, 2)]);
    }

    #[test]
    fn seat_watch_records_empty_cycles_without_refreshing_samples() {
        for seats in [vec![(2, 4)], vec![(1, 1), (1, 2), (2, 1), (2, 4)]] {
            let t = TelemStore::new();
            let mut w = SeatWatch::default();
            for _ in 0..=STUCK_AFTER_CYCLES {
                w.observe(&t, &seats, false, &[]);
            }
            assert_eq!(t.current().can.stuck, seats);
            assert_eq!(t.current().updated_at, 0);
            assert_eq!(t.events().len(), seats.len());
        }
    }

    #[test]
    fn seat_watch_requires_a_report_for_recovery() {
        let t = TelemStore::new();
        let mut w = SeatWatch::default();
        let seats = [(2, 1), (2, 3)];
        let one = [report(2, 1)];
        let both = [report(2, 1), report(2, 3)];
        t.update(|s| s.sleep.sleeping = true);
        for _ in 1..STUCK_AFTER_CYCLES {
            assert!(w.observe(&t, &seats, false, &one).is_empty());
        }
        t.update(|s| s.sleep.sleeping = false);
        assert!(w.observe(&t, &seats, false, &both).is_empty());
        assert!(t.events().is_empty());
        for _ in 0..STUCK_AFTER_CYCLES {
            w.observe(&t, &seats, false, &one);
        }
        w.observe(&t, &seats[..1], false, &one);
        assert_eq!(t.events().len(), 1);
        w.observe(&t, &seats, false, &both);
        w.observe(&t, &seats, false, &both);
        assert_eq!(t.events().len(), 2);
        assert!(t.events()[1].message.contains("2-3: reporting again"));
    }

    #[test]
    fn current_limit_requires_continuous_low_bank_current_to_release() {
        let d = crate::config::DerateConfig::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut limit = CurrentLimit::new();
        assert!(!limit.desired(45.0, true, &d, at(0)));
        assert!(limit.desired(63.0, true, &d, at(0)));
        limit.on = true;
        assert!(limit.desired(63.0, true, &d, at(5)));
        assert!(limit.desired(24.0, true, &d, at(10)));
        assert!(limit.desired(24.0, true, &d, at(69)));
        assert!(limit.desired(25.0, true, &d, at(70)));
        assert!(limit.desired(24.0, true, &d, at(75)));
        assert!(limit.desired(10.0, false, &d, at(130)));
        assert!(limit.desired(24.0, true, &d, at(135)));
        assert!(limit.desired(24.0, true, &d, at(194)));
        assert!(!limit.desired(24.0, true, &d, at(195)));
    }

    #[test]
    fn heat_film_frames_match_the_bak_wire_format() {
        // `7E E3 01` heat film on, `7E E3 02` off (emulator/fake_bak.py).
        let on = heat_film_on_frame();
        assert_eq!(on.len(), 7);
        assert_eq!(&on[..5], &[0x7E, 0x00, 0xE3, 0x01, 0x01]);
        assert_eq!(on[6], 0x0D);
        let off = heat_film_off_frame();
        assert_eq!(&off[..5], &[0x7E, 0x00, 0xE3, 0x01, 0x02]);
        assert_eq!(off[6], 0x0D);
        // Checksum = xor ^ sum8 of the body, exactly as bak_control_frame.
        for f in [&on, &off] {
            let (x, s) = f[..f.len() - 2]
                .iter()
                .fold((0u8, 0u8), |(x, s), &b| (x ^ b, s.wrapping_add(b)));
            assert_eq!(f[f.len() - 2], x ^ s);
        }
    }

    #[test]
    fn heat_film_guard_is_idle_indoors_and_hysteretic_outdoors() {
        // Indoors (battery_outdoors=false): never heats, even when freezing.
        let g = HeatFilm::new();
        assert!(!g.desired("auto", false, 5.0, 10.0, -10.0));
        // Outdoors, cold, idle -> start heating.
        let mut g = HeatFilm::new();
        assert!(g.desired("auto", true, 5.0, 10.0, 4.0));
        // Outdoors, mild, idle -> stay off (not below the start threshold).
        g.on = false;
        assert!(!g.desired("auto", true, 5.0, 10.0, 7.0));
        // Outdoors, heating, still cold -> hold on.
        g.on = true;
        assert!(g.desired("auto", true, 5.0, 10.0, 4.0));
        // Hysteresis band (on_below..release): holding on stays on.
        assert!(g.desired("auto", true, 5.0, 10.0, 8.0));
        // ...and idle in the band stays off.
        g.on = false;
        assert!(!g.desired("auto", true, 5.0, 10.0, 8.0));
        // Outdoors, heating, warm enough -> release.
        g.on = true;
        assert!(!g.desired("auto", true, 5.0, 10.0, 10.0));
        // Manual override ignores temperature and battery_outdoors.
        assert!(HeatFilm::new().desired("on", false, 5.0, 10.0, 30.0));
        assert!(!HeatFilm::new().desired("off", true, 5.0, 10.0, -20.0));
        // Unknown temperature (no pack reported) never commands heat.
        let mut g = HeatFilm::new();
        g.on = true;
        assert!(!g.desired("auto", true, 5.0, 10.0, f64::INFINITY));
        g.on = false;
        assert!(!g.desired("auto", true, 5.0, 10.0, f64::INFINITY));
    }

    fn mos_sample(flags: u8, temp: u8, soc: u16, protection: &[u8]) -> CanBattery {
        let mut m = soc_report(soc);
        m.data.extend([
            2, 1, 117, 48, 5, 1, 0, temp, 6, 2, 0, 0, flags, 0, 8, 1, 20, 80,
        ]);
        m.data.extend(protection);
        let mut b = decode_tunnel(&m.data).unwrap();
        b.position = 1;
        b
    }

    #[test]
    fn mos_guard_requires_clear_protection() {
        let d = crate::config::DerateConfig::default();
        let seats = [(1, 1)];
        let allowed = |p: &[u8]| may_reassert((1, 1), &seats, &[mos_sample(16, 70, 5000, p)], &d);
        assert!(allowed(&[10, 2, 0, 0, 0, 0]));
        assert!(!allowed(&[10, 2, 0, 0, 0, 1]));
        assert!(!allowed(&[10, 1, 0, 1, 10, 1, 0, 0]));
        assert!(!allowed(&[]));
    }

    #[test]
    fn mos_guard_checks_target() {
        let d = crate::config::DerateConfig::default();
        let seats = [(1, 1)];
        let allowed = |flags, temp, soc| {
            may_reassert(
                (1, 1),
                &seats,
                &[mos_sample(flags, temp, soc, &[10, 1, 0, 0])],
                &d,
            )
        };
        assert!(allowed(16, 70, 5000));
        assert!(!allowed(48, 70, 5000));
        assert!(!allowed(16, 110, 5000));
        assert!(!allowed(16, 10, 5000));
        assert!(!allowed(16, 70, 10000));
    }

    #[test]
    fn mos_guard_requires_same_poll_and_recovers() {
        let d = crate::config::DerateConfig::default();
        for n in [1, 2, 4, 8] {
            let seats: Vec<_> = (1..=n).map(|p| (1, p)).collect();
            let mut got: Vec<_> = (1..=n)
                .map(|p| {
                    let mut b = mos_sample(16, 70, 5000, &[10, 1, 0, 0]);
                    b.position = p;
                    b
                })
                .collect();
            let ok = |r: &[CanBattery]| may_reassert((1, 1), &seats, r, &d);
            assert!(ok(&got));
            let last = got.pop().unwrap();
            assert!(!ok(&got));
            got.push(last.clone());
            assert!(ok(&got));
            let mut fault = mos_sample(16, 70, 5000, &[10, 1, 0, 2]);
            fault.position = n;
            got.push(fault);
            assert!(!ok(&got));
        }
    }

    #[test]
    fn mos_guard_shared_roster_survives_poll_restart() {
        let d = crate::config::DerateConfig::default();
        for configured in [false, true] {
            let store = TelemStore::new();
            let a = mos_sample(16, 70, 5000, &[10, 1, 0, 0]);
            let mut b = mos_sample(0, 70, 5000, &[10, 1, 0, 0]);
            b.position = 2;
            let allows = |got: &[CanBattery]| {
                may_reassert((1, 1), &store.current().can.expected_seats, got, &d)
            };
            if configured {
                store.track_seats(&[(1, 1), (1, 2)]);
            }
            store.track_seats(&[(1, 1)]);
            assert_eq!(allows(std::slice::from_ref(&a)), !configured);
            store.track_seats(&[(1, 1), (1, 2)]);
            assert!(allows(&[a.clone(), b.clone()]));
            assert!(!allows(std::slice::from_ref(&a)));
            // A new poll loop discovers only the first seat.
            store.track_seats(&[(1, 1)]);
            assert!(!allows(std::slice::from_ref(&a)));
            assert!(!allows(&[]));
            assert!(!allows(std::slice::from_ref(&b)));
            assert!(allows(&[a, b]));
        }
    }

    fn run_mos_watch(
        watch: &mut ChargeMosWatch,
        t: &TelemStore,
        seats: &[(u8, u8)],
        got: &[CanBattery],
        writes: bool,
        at: Instant,
        sent: &mut Vec<(u8, Vec<u8>)>,
    ) {
        let mut send = |dst: u8, frame: &[u8]| {
            sent.push((dst, frame.to_vec()));
            Ok(())
        };
        watch.observe(
            t,
            seats,
            got,
            &crate::config::DerateConfig::default(),
            at,
            writes.then_some(&mut send),
        );
    }

    #[test]
    fn mos_dispatch_sends_once_per_minute_and_resets_on_close() {
        let t = TelemStore::new();
        let seats = [(1, 1)];
        let mut watch = ChargeMosWatch::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();

        let open = [mos_sample(16, 70, 5000, &[10, 1, 0, 0])];
        run_mos_watch(&mut watch, &t, &seats, &open, true, t0, &mut sent);
        assert_eq!(sent, vec![(0x11, charge_mos_on_frame())]);

        // Immediate polls and the 60 s boundary itself do not re-send.
        for secs in [5, 60] {
            run_mos_watch(
                &mut watch,
                &t,
                &seats,
                &open,
                true,
                t0 + Duration::from_secs(secs),
                &mut sent,
            );
        }
        assert_eq!(sent.len(), 1);

        // Still open after a minute -> re-assert again.
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &open,
            true,
            t0 + Duration::from_secs(61),
            &mut sent,
        );
        assert_eq!(sent.len(), 2);

        // Closing clears the alarm and the timer; reopening acts at once.
        let closed = [mos_sample(0, 70, 5000, &[10, 1, 0, 0])];
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &closed,
            true,
            t0 + Duration::from_secs(62),
            &mut sent,
        );
        assert!(watch.asserted.is_empty());
        assert!(watch.alarmed.is_empty());
        assert!(t
            .events()
            .iter()
            .any(|e| e.message.contains("1-1: charge MOS closed again")));

        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &open,
            true,
            t0 + Duration::from_secs(63),
            &mut sent,
        );
        assert_eq!(sent.len(), 3);
        assert_eq!(watch.alarmed.len(), 1);
    }

    #[test]
    fn mos_dispatch_veto_does_not_consume_retry_and_recovers_next_poll() {
        let t = TelemStore::new();
        let seats = [(1, 1), (1, 2)];
        let mut watch = ChargeMosWatch::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();

        let healthy = |seat: u8| {
            let mut b = mos_sample(16, 70, 5000, &[10, 1, 0, 0]);
            b.position = seat;
            b
        };
        let mut faulted = mos_sample(16, 70, 5000, &[10, 1, 0, 2]);
        faulted.position = 2;

        // Seat 1 is ready, but seat 2 reports a protection flag: no send,
        // and no retry penalty for seat 1.
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &[healthy(1), faulted],
            true,
            t0,
            &mut sent,
        );
        assert!(sent.is_empty());
        assert!(watch.asserted.is_empty());
        // Both packs still raise their open-charge-path alarm.
        assert_eq!(t.events().iter().filter(|e| e.level == "error").count(), 2);

        // Seat 2 clears one second later: both packs are commanded at once.
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &[healthy(1), healthy(2)],
            true,
            t0 + Duration::from_secs(1),
            &mut sent,
        );
        assert_eq!(
            sent,
            vec![(0x11, charge_mos_on_frame()), (0x12, charge_mos_on_frame())]
        );

        // A silent peer vetoes the next cycle without consuming its retry.
        let mut watch = ChargeMosWatch::default();
        sent.clear();
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &[healthy(1)],
            true,
            t0 + Duration::from_secs(2),
            &mut sent,
        );
        assert!(sent.is_empty());
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &[healthy(1), healthy(2)],
            true,
            t0 + Duration::from_secs(3),
            &mut sent,
        );
        assert_eq!(sent.len(), 2);
    }

    #[test]
    fn mos_dispatch_respects_read_only_but_runs_during_inverter_sleep() {
        let t = TelemStore::new();
        let seats = [(1, 1)];
        let mut watch = ChargeMosWatch::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        let open = [mos_sample(16, 70, 5000, &[10, 1, 0, 0])];

        // Read-only: alarms, never transmits and never arms the retry timer.
        run_mos_watch(&mut watch, &t, &seats, &open, false, t0, &mut sent);
        assert!(sent.is_empty());
        assert!(watch.asserted.is_empty());
        assert_eq!(
            t.events()
                .iter()
                .filter(|e| e.level == "error" && e.message.contains("charge MOS open"))
                .count(),
            1
        );

        // Inverter Sleep powers down the inverters, not the packs: an
        // otherwise eligible open charge MOS is still closed.
        t.update(|s| s.sleep.sleeping = true);
        run_mos_watch(
            &mut watch,
            &t,
            &seats,
            &open,
            true,
            t0 + Duration::from_secs(1),
            &mut sent,
        );
        assert_eq!(sent, vec![(0x11, charge_mos_on_frame())]);
    }

    fn soc_report(raw: u16) -> crate::can::DinMessage {
        let [hi, lo] = raw.to_be_bytes();
        crate::can::DinMessage {
            typ: 7,
            src: 0x11,
            dst: 0,
            data: vec![0, 0, 0, 0, 1, 1, 12, 200, 3, 1, hi, lo, 4, 1, 0, 100],
        }
    }

    #[test]
    fn bank_soc_precision_both_paths_and_wire_format() {
        for raw in [0, 1, 1099, 9949, 9950, 9951, 9999, 10000] {
            let msg = soc_report(raw);
            for pack in [
                decode_tunnel(&msg.data).unwrap(),
                crate::can::parse_battery_cells(&msg).unwrap(),
            ] {
                let json = serde_json::to_value(&pack).unwrap();
                assert_eq!(json["soc_percent"].as_u64(), Some(u64::from(raw / 100)));
                assert!(json.get("soc_hundredths").is_none());
                let mut bank = crate::telemetry::BatteryState::default();
                crate::can::apply_bank(&mut bank, &[pack]);
                assert_eq!(bank.soc_percent, f64::from(raw) / 100.0);
            }
        }
    }

    #[test]
    fn bank_soc_precision_weights_and_fallback() {
        let mut packs = [1699, 1611, 1700].map(|raw| decode_tunnel(&soc_report(raw).data).unwrap());
        let mut bank = crate::telemetry::BatteryState::default();
        crate::can::apply_bank(&mut bank, &packs);
        assert_eq!(bank.soc_percent, 16.70);
        packs[1].full_charge = 200;
        crate::can::apply_bank(&mut bank, &packs);
        assert_eq!(bank.soc_percent, 16.5525);
        assert!((bank.remaining_wh - 204.8 * 0.165525).abs() < 1e-9);
        for pack in &mut packs {
            pack.full_charge = 0;
        }
        crate::can::apply_bank(&mut bank, &packs);
        assert_eq!(bank.soc_percent, 16.70);
        assert_eq!(bank.remaining_wh, 0.0);
    }

    #[test]
    fn bak_request_shape() {
        let r = bak_basic_request();
        assert_eq!(r[0], 0x7C);
        assert_eq!(r[1], 0x00);
        assert_eq!(r[2], 0x01);
        assert_eq!(r[3], 0x00);
        assert_eq!(*r.last().unwrap(), 0x0D);
        // checksum = xor ^ sum over the body
        let body = &r[..4];
        let mut x = 0u8;
        let mut s = 0u8;
        for c in body {
            x ^= c;
            s = s.wrapping_add(*c);
        }
        assert_eq!(r[4], x ^ s);
    }

    #[test]
    fn charge_mos_on_frame_matches_the_live_verified_bytes() {
        // Sent live 2026-12-03; the packs closed their charge MOS on it.
        let f = charge_mos_on_frame();
        assert_eq!(f, vec![0x7e, 0x00, 0xd3, 0x01, 0x05, 0xfe, 0x0d]);
    }

    #[test]
    fn current_limit_frames_match_the_vendor_bytes() {
        // Activate `7E D3 01 07`, release `7E D3 02 04`; the last two bytes
        // are CHK (xor ^ sum8 of the body) and CR.
        let on = current_limit_on_frame();
        assert_eq!(&on[..5], &[0x7e, 0x00, 0xd3, 0x01, 0x07]);
        assert_eq!(on.last(), Some(&0x0d));
        let off = current_limit_off_frame();
        assert_eq!(&off[..5], &[0x7e, 0x00, 0xd3, 0x03, 0x02]);
        assert_eq!(off.last(), Some(&0x0d));
        // Body covered by CHK is bytes [0..len-2]; check the xor^sum.
        for f in [&on, &off] {
            let mut x = 0u8;
            let mut s = 0u8;
            for c in &f[..f.len() - 2] {
                x ^= c;
                s = s.wrapping_add(*c);
            }
            assert_eq!(f[f.len() - 2], x ^ s, "checksum for {f:02x?}");
        }
    }

    #[test]
    fn seat_power_payload_matches_vendor_bitmask_map() {
        // Vendor `cabinet.init.0` map: index 0 -> 0x80, 1 -> 0x40, 2 -> 0x20.
        assert_eq!(seat_power_payload(1, false).unwrap(), [0x00, 0x80]);
        assert_eq!(seat_power_payload(1, true).unwrap(), [0x80, 0x80]);
        assert_eq!(seat_power_payload(2, false).unwrap(), [0x00, 0x40]);
        assert_eq!(seat_power_payload(2, true).unwrap(), [0x40, 0x40]);
        assert_eq!(seat_power_payload(3, false).unwrap(), [0x00, 0x20]);
        assert_eq!(seat_power_payload(3, true).unwrap(), [0x20, 0x20]);
        assert_eq!(seat_power_mask(8), Some(0x01));
        assert_eq!(seat_power_mask(0), None);
        assert_eq!(seat_power_mask(9), None);
        assert!(seat_power_payload(0, true).is_err());
        assert!(seat_power_payload(9, true).is_err());
    }

    #[test]
    fn can_type2_seat_frame_matches_cabinet_bridge() {
        // `/root/bin/cabinet` `dinSetBatteryStatus(1, 0x40, 0x40)` calls
        // `dinCanPackingAndSend(2, 1<<4, [0x40, 0x40], 2)` -> single complete
        // page from canapp (src 0x00) to cabinet 1 (dst 0x10): 0x85010010.
        let id = din_id(TYPE_SET_BATTERY_STATUS, true, 1, 0x00, 1 << 4);
        assert_eq!(id, 0x8501_0010);
        let f = crate::can::parse_din(id, &[0x40, 0x40]).unwrap();
        assert_eq!(f.typ, 2);
        assert_eq!(f.src, 0x00);
        assert_eq!(f.dst, 0x10);
        // Cabinet's type-2 reply comes from src = 0x10 -> 0x85011000.
        let reply_id = din_id(TYPE_SET_BATTERY_STATUS, true, 1, 0x10, 0x00);
        assert_eq!(reply_id, 0x8501_1000);
        let rf = crate::can::parse_din(reply_id, &[0x01]).unwrap();
        assert_eq!(rf.typ, TYPE_SET_BATTERY_STATUS);
        assert_eq!(rf.src, 0x10);
    }

    #[test]
    fn din_id_roundtrips_through_parse() {
        let id = din_id(TYPE_TUNNEL, true, 2, 0x12, 0x00);
        let f = crate::can::parse_din(id, &[0; 8]).unwrap();
        assert_eq!(f.typ, TYPE_TUNNEL);
        assert!(f.complete);
        assert_eq!(f.page, 2);
        assert_eq!(f.src, 0x12);
    }

    #[test]
    fn discovery_mask_maps_seats_msb_first() {
        // mask 0xE0 = seats 1,2,3
        // real hardware: 0xE0 (bit7=seat1) -> seats 1,2,3
        let decode = |mask: u8| {
            let msb_first = mask & 0xF0 != 0;
            let mut seats = Vec::new();
            for bit in 0..8u8 {
                let set = if msb_first {
                    mask & (0x80 >> bit) != 0
                } else {
                    mask & (1 << bit) != 0
                };
                if set {
                    seats.push(bit + 1);
                }
            }
            seats
        };
        assert_eq!(decode(0xE0), vec![1, 2, 3]); // live cabinet
        assert_eq!(decode(0x07), vec![1, 2, 3]); // emulator fake_bms
    }

    fn bak_report(payload: &[u8]) -> Vec<u8> {
        bak_control_frame(0x7C, 1, payload)
    }

    fn both_paths(data: Vec<u8>) -> (bool, bool) {
        let active = decode_tunnel(&data).is_some();
        let msg = crate::can::DinMessage {
            typ: 7,
            src: 0x11,
            dst: 0,
            data,
        };
        (active, crate::can::parse_battery_cells(&msg).is_some())
    }

    // Three cells and 100.00% SOC. No assumption about a 16-cell pack.
    const BASIC: &[u8] = &[1, 3, 12, 210, 12, 211, 12, 212, 3, 1, 0x27, 0x10];

    #[test]
    fn bak_validation_variants() {
        assert_eq!(both_paths(bak_report(BASIC)), (true, true));
        assert!(decode_tunnel(BASIC).is_some());
        let mut extended = BASIC.to_vec();
        extended.extend([99, 1, 0, 0]);
        assert_eq!(both_paths(bak_report(&extended)), (true, true));
    }

    #[test]
    fn bak_validation_checksum() {
        let mut data = bak_report(BASIC);
        let chk = data.len() - 2;
        data[chk] ^= 1;
        assert_eq!(both_paths(data), (false, false));
    }

    #[test]
    fn bak_validation_terminator() {
        let mut data = bak_report(BASIC);
        *data.last_mut().unwrap() = 0;
        assert_eq!(both_paths(data), (false, false));
    }

    #[test]
    fn bak_validation_length() {
        let mut data = bak_report(BASIC);
        data[3] -= 1;
        // Correct checksum for the inconsistent declared length.
        let end = data.len() - 2;
        data[end] = data[..end].iter().fold(0u8, |x, b| x ^ b)
            ^ data[..end].iter().copied().fold(0u8, u8::wrapping_add);
        assert_eq!(both_paths(data), (false, false));
    }

    #[test]
    fn bak_validation_truncated_record() {
        let mut body = BASIC.to_vec();
        body.extend([6, 5, 0, 0]);
        assert_eq!(both_paths(bak_report(&body)), (false, false));
    }

    #[test]
    fn bak_validation_invalid_soc() {
        let mut body = BASIC.to_vec();
        *body.last_mut().unwrap() += 1;
        assert_eq!(both_paths(bak_report(&body)), (false, false));
    }
}
