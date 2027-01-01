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
/// A cabinet's dry answer only counts toward dry clear / startup release while
/// it is at most this old (monotonic). Normal dry polling is every 10 s (~13 s
/// round with pack polls); 25 s tolerates one missed answer without letting a
/// CAN blackout or a silently dead cabinet count as observed dry time.
const CABINET_FRESH: Duration = Duration::from_secs(25);
/// File name (under `ConfigStore::dir()`) persisting the water hold and known
/// expected cabinet roster across driver restarts.
const WATER_HOLD_FILE: &str = "water_hold.json";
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
pub(crate) const PACK_STALE_SECS: u64 = 30;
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
                state_byte2: bak.state.get(2).copied(),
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
    let discovered = discover(sock, Duration::from_secs(2)).packs;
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
/// Diagnostic callers without a cabinet roster use this wrapper; the active
/// poller loop calls `poll_once_collect` so type-9 cabinet replies heard during
/// the pack window are cached instead of discarded.
pub fn poll_once(sock: &CanSocket, packs: &[(u8, u8)], timeout: Duration) -> Vec<CanBattery> {
    let mut pack_asm = Assembler::new();
    let mut out = Vec::new();
    let mut cab_asm = Assembler::new();
    let mut cab_out = Vec::new();
    let empty_cabs = std::collections::BTreeSet::new();
    let _ = poll_once_collect(
        sock,
        packs,
        timeout,
        &empty_cabs,
        &mut cab_asm,
        &mut cab_out,
        &mut pack_asm,
        &mut out,
    );
    out
}

/// Active pack poll pass that also feeds type-9 frames for `cab_requested`
/// into `cab_out` (and type-7 frames into `pack_out`), so neither kind of
/// reply is dropped when both share the bus window. Returns `Err` on CAN
/// socket receive errors so the caller can back off instead of spinning.
#[allow(clippy::too_many_arguments)]
fn poll_once_collect(
    sock: &CanSocket,
    packs: &[(u8, u8)],
    timeout: Duration,
    cab_requested: &std::collections::BTreeSet<u8>,
    cab_asm: &mut Assembler,
    cab_out: &mut Vec<CabinetStatus>,
    pack_asm: &mut Assembler,
    pack_out: &mut Vec<CanBattery>,
) -> Result<(), String> {
    let req = bak_basic_request();
    for (cab, seat) in packs {
        let addr = (cab << 4) | (seat & 0x0F);
        let _ = send_paged(sock, TYPE_TUNNEL, 0x00, addr, &req);
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some((id, data)) = sock.recv(Duration::from_millis(100))? {
            if let Some(f) = crate::can::parse_din(id, &data) {
                ingest_pack_window_frame(&f, cab_requested, cab_asm, cab_out, pack_asm, pack_out);
            }
        }
    }
    Ok(())
}

/// One frame read during the pack-poll window: type-9 for a requested cabinet
/// is cached into `cab_out` (never dropped on the floor), type-7 tunnel frames
/// go to pack decode, everything else ignored. Unit-testable without CAN fd.
#[allow(clippy::too_many_arguments)]
fn ingest_pack_window_frame(
    f: &DinFrame,
    cab_requested: &std::collections::BTreeSet<u8>,
    cab_asm: &mut Assembler,
    cab_out: &mut Vec<CabinetStatus>,
    pack_asm: &mut Assembler,
    pack_out: &mut Vec<CanBattery>,
) {
    if f.typ == TYPE_CABINET_STATUS {
        push_cabinet_reply(f, cab_requested, cab_asm, cab_out);
    } else {
        collect(f.clone(), pack_asm, pack_out);
    }
}

/// Destination byte of a frame addressed to us (`canapp` is `0x00` and only
/// accepts `0x00` or `0xFF`, see `emulator/README.md` "The bus").
fn valid_reply_dst(dst: u8) -> bool {
    dst == 0x00 || dst == 0xFF
}

/// Status answer: `[state, b1, mask, water_hi, water_lo, temp_hi, temp_lo, ..]`
/// from a cabinet's own source address `src = cab << 4` (`cab != 0`, seat
/// nibble 0) to `dst` `0x00`/`0xFF`. Live frame ID `0x93011000` decodes through
/// `parse_din` to `typ = 9`, `src = 0x10` (cabinet 1), `dst = 0x00`.
fn parse_cabinet_status(m: &crate::can::DinMessage) -> Option<CabinetStatus> {
    let cabinet = m.src >> 4;
    if m.typ != TYPE_CABINET_STATUS
        || cabinet == 0
        || m.src & 0x0F != 0
        || !valid_reply_dst(m.dst)
        || m.data.len() < 7
    {
        return None;
    }
    Some(CabinetStatus {
        cabinet,
        water_raw: u16::from_be_bytes([m.data[3], m.data[4]]),
        last_seen: crate::telemetry::now_unix(),
    })
}

/// Feed one type-9 frame into `asm` only if it comes from a requested cabinet's
/// own address with a valid destination; append its decoded status to `out`
/// once per cabinet. Filtering before `asm.push` also keeps foreign-dst or
/// unrequested pages out of multi-page reassembly state.
fn push_cabinet_reply(
    f: &DinFrame,
    requested: &std::collections::BTreeSet<u8>,
    asm: &mut Assembler,
    out: &mut Vec<CabinetStatus>,
) {
    let cabinet = f.src >> 4;
    if f.typ != TYPE_CABINET_STATUS
        || cabinet == 0
        || f.src & 0x0F != 0
        || !requested.contains(&cabinet)
        || !valid_reply_dst(f.dst)
    {
        return;
    }
    if let Some(s) = asm.push(f.clone()).and_then(|m| parse_cabinet_status(&m)) {
        if !out.iter().any(|o| o.cabinet == s.cabinet) {
            out.push(s);
        }
    }
}

/// One frame read while waiting for cabinet status replies: type-7 tunnel
/// traffic belongs to the pack poll (packs also answer late during this
/// window) and must not be dropped or fed to the type-9 assembler.
fn ingest_cabinet_poll_frame(
    f: &DinFrame,
    requested: &std::collections::BTreeSet<u8>,
    cab_asm: &mut Assembler,
    cab_out: &mut Vec<CabinetStatus>,
    pack_asm: &mut Assembler,
    pack_out: &mut Vec<CanBattery>,
) {
    if f.typ == TYPE_TUNNEL {
        collect(f.clone(), pack_asm, pack_out);
    } else {
        push_cabinet_reply(f, requested, cab_asm, cab_out);
    }
}

/// Ask every cabinet in `requested` (sorted) for its status. Read-only.
/// Returns as soon as all requested cabinets have answered (and only
/// requested cabinets count toward `out`), or after `timeout`. Type-7 pack
/// frames heard meanwhile are appended to `pack_replies` (reassembled with
/// `pack_asm`, shared with the pack poll pass). CAN receive errors propagate.
fn poll_cabinets(
    sock: &CanSocket,
    requested: &std::collections::BTreeSet<u8>,
    timeout: Duration,
    pack_asm: &mut Assembler,
    pack_replies: &mut Vec<CanBattery>,
) -> Result<Vec<CabinetStatus>, String> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    for cab in requested {
        let _ = send_paged(sock, TYPE_CABINET_STATUS, 0x00, cab << 4, &[0x00]);
    }
    let mut cab_asm = Assembler::new();
    let mut out: Vec<CabinetStatus> = Vec::new();
    let deadline = Instant::now() + timeout;
    while out.len() < requested.len() && Instant::now() < deadline {
        if let Some((id, data)) = sock.recv(Duration::from_millis(50))? {
            if let Some(f) = crate::can::parse_din(id, &data) {
                ingest_cabinet_poll_frame(
                    &f,
                    requested,
                    &mut cab_asm,
                    &mut out,
                    pack_asm,
                    pack_replies,
                );
            }
        }
    }
    Ok(out)
}

fn collect(f: DinFrame, asm: &mut Assembler, out: &mut Vec<CanBattery>) {
    // Like passive decode (`parse_battery_cells`), position 0 is a cabinet
    // address, never a battery pack seat.
    if f.typ != TYPE_TUNNEL || f.src & 0x0F == 0 {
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

/// Result of a type-5 discovery pass: the enumerated `(cab, seat)` pack
/// addresses plus every physical cabinet that answered — including cabinets
/// whose seat mask was 0 (no seats enumerated, but the cabinet is on the bus).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub packs: Vec<(u8, u8)>,
    pub cabinets: std::collections::BTreeSet<u8>,
}

/// Decode one reassembled type-5 reply `[05, mask, uuid...]` into its source
/// cabinet and enumerated `(cab, seat)` pairs.
fn parse_discovery_reply(m: &crate::can::DinMessage) -> Option<(u8, Vec<(u8, u8)>)> {
    let cabinet = m.src >> 4;
    if m.typ != TYPE_DISCOVERY || cabinet == 0 || m.data.len() < 2 || m.data[0] != 0x05 {
        return None;
    }
    let mask = m.data[1];
    // Seat mask: real cabinets put seat 1 in bit 7 (PR #2: "mask bit 7 =
    // seat 1"), so 0xE0 = seats 1..3. Some emulators use LSB-first
    // (0x07 = seats 1..3). Detect by which half is set so both layouts
    // map to seats 1..N.
    let msb_first = mask >= 0x10 || mask & 0xF0 != 0;
    let mut seats = Vec::new();
    for bit in 0..8u8 {
        let set = if msb_first {
            mask & (0x80 >> bit) != 0
        } else {
            mask & (1 << bit) != 0
        };
        if set {
            // 0x80>>bit for MSB-first and 1<<bit for LSB-first both
            // enumerate seat 1 first.
            seats.push((cabinet, bit + 1));
        }
    }
    Some((cabinet, seats))
}

/// Union nonzero cabinet IDs from configuration, current pack targets and
/// type-5 discovery replies into the persistent cabinet status roster. Never
/// removes an ID from `known`, so a cabinet dropped by a partial 60 s
/// discovery keeps being polled for water/status.
fn update_known_cabinets(
    known: &mut std::collections::BTreeSet<u8>,
    configured_seats: &[(u8, u8)],
    packs: &[(u8, u8)],
    discovered_cabinets: &std::collections::BTreeSet<u8>,
) {
    for (cab, _) in configured_seats.iter().chain(packs.iter()) {
        if *cab != 0 {
            known.insert(*cab);
        }
    }
    known.extend(discovered_cabinets.iter().copied().filter(|cab| *cab != 0));
}

/// Discover cabinets via type-5 broadcast: `(cab, seat)` pairs (reply mask
/// bit 7 = seat 1) and all answering cabinet IDs (even with seat mask 0).
pub fn discover(sock: &CanSocket, timeout: Duration) -> Discovery {
    let _ = send_paged(sock, TYPE_DISCOVERY, 0x00, 0xff, &[0x04]);
    let mut out = Discovery::default();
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
                        if let Some((cabinet, seats)) = parse_discovery_reply(&m) {
                            out.cabinets.insert(cabinet);
                            out.packs.extend(seats);
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    out.packs.sort();
    out.packs.dedup();
    out
}

/// One-shot probe used by `--can-poll`.
pub fn probe(iface: &str, seconds: u64) -> Result<Vec<CanBattery>, String> {
    let sock = CanSocket::open(iface)?;
    let mut packs = discover(&sock, Duration::from_secs(3)).packs;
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
        discovered: discover(&sock, Duration::from_secs(3)).packs,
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
    // Seed expected seats and water boot interlock synchronously BEFORE any
    // policy/sleep thread can decide to wake or write non-zero. `active_poll`
    // (set by `track_seats`) intentionally stays true across CAN reconnects:
    // it means active CAN polling is configured, so `bank_ready` must keep
    // failing closed until fresh packs actually report (never optimistic on
    // socket open failure).
    telem.track_seats(&cfg.get().hardware.expected_bak_seats);
    init_water_boot(&telem, &cfg);
    std::thread::Builder::new()
        .name("can-poll".into())
        .spawn(move || {
            let mut last_err_log: Option<(Instant, String)> = None;
            loop {
                match run_loop(&iface, &telem, &cfg) {
                    Ok(()) => {}
                    Err(e) => {
                        let msg = format!("active poll {iface}: {e} (retry 5s)");
                        let due = last_err_log
                            .as_ref()
                            .map(|(t, prev)| prev != &msg || t.elapsed() >= Duration::from_secs(60))
                            .unwrap_or(true);
                        if due {
                            telem.add_event("warn", "can", msg.clone());
                            last_err_log = Some((Instant::now(), msg));
                        }
                        std::thread::sleep(Duration::from_secs(5));
                    }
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

/// Merge `hardware.expected_bak_seats` into the type-7 BMS poll target list
/// (the config doc promises these seats are polled even when missing from
/// discovery). When `packs` is only guessed fallback probes (`*assumed` true),
/// the guesses are replaced by the configured seats; otherwise missing
/// configured seats are appended (sorted/deduped). Returns the new `assumed`.
fn merge_expected_packs(
    packs: &mut Vec<(u8, u8)>,
    expected_bak_seats: &[(u8, u8)],
    assumed: bool,
) -> bool {
    let valid: Vec<(u8, u8)> = expected_bak_seats
        .iter()
        .copied()
        .filter(|(c, s)| *c != 0 && *s != 0)
        .collect();
    if valid.is_empty() {
        return assumed;
    }
    if assumed {
        packs.clear();
    }
    for id in valid {
        if !packs.contains(&id) {
            packs.push(id);
        }
    }
    packs.sort_unstable();
    packs.dedup();
    false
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
/// Single predicate for inhibiting pack-affecting CAN control during water:
/// charge-MOS re-closing, proactive current-limit changes and heat-film frames.
pub(crate) fn pack_control_inhibited(can: &crate::telemetry::CanState) -> bool {
    can.water_hold()
}

pub(crate) fn bank_ready(can: &crate::telemetry::CanState, now: u64) -> bool {
    if can.water_hold() {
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

/// Persisted water hold / expected-cabinet roster (`water_hold.json` next to
/// `config.json`). Survives restarts and software update rollbacks:
///   * `active == true` restores a confirmed water alarm on startup with
///     switch-off due immediately (switches auto-wake 15-20 s after the last
///     off write while the driver is stopped);
///   * `expected_cabinets` seeds the expected roster on restart so a cabinet
///     that was known before downtime is still required to report fresh dry
///     even if it misses the first 3 s type-5 discovery pass.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedWater {
    active: bool,
    water_since_unix: u64,
    #[serde(default)]
    expected_cabinets: Vec<u8>,
}

fn load_persisted(path: &std::path::Path) -> Option<PersistedWater> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_persisted(path: &std::path::Path, state: &PersistedWater) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

/// Synchronously initialise startup water fields on `CanState` before policy,
/// sleep or EV threads start. Idempotent (`water_boot_init` guard).
pub(crate) fn init_water_boot(telem: &TelemStore, cfg: &crate::config::Store) {
    let app = cfg.get();
    let monitoring = app.hardware.can_poll && app.policy.water.enabled;
    let allow_unmonitored = app.policy.water.allow_unmonitored_wake;
    let path = cfg.dir().join(WATER_HOLD_FILE);
    let persisted = if monitoring {
        load_persisted(&path).filter(|p| p.active)
    } else {
        None
    };
    let mut restored = false;
    telem.update_no_ts(|s| {
        if s.can.water_boot_init {
            return;
        }
        s.can.water_boot_init = true;
        s.can.water_startup_hold = monitoring && !allow_unmonitored;
        if let Some(p) = &persisted {
            s.can.water_since = if p.water_since_unix > 0 {
                p.water_since_unix
            } else {
                crate::telemetry::now_unix()
            };
            // Already past the post-confirm grace: inverters can auto-wake
            // during downtime, so switch-off is due immediately on restart.
            s.can.water_switch_after = Some(Instant::now());
            restored = true;
        }
    });
    if restored {
        telem.add_event(
            "error",
            "battery",
            "restored active water-leak alarm from previous run: holding 0 W and switching inverters off until 10 min of fresh dry from every expected cabinet",
        );
    }
}

/// Turns the cabinets' water readings into a latched water alarm plus a
/// pre-alarm wet hold and fail-closed startup hold. All timing and freshness
/// decisions use the monotonic `now: Instant` passed to `observe` — wall-clock
/// NTP/RTC jumps cannot skip the 5 s confirm, the 10 s switch-off grace or the
/// 10 min dry clear, nor reset freshness. (`water_since` unix is only a
/// human/HA timestamp.)
#[derive(Default)]
pub(crate) struct WaterWatch {
    /// Last known `(water_raw, monotonic receipt instant)` per cabinet. A wet
    /// reading sticks until replaced by a dry reading from THAT cabinet: a
    /// cabinet that says "wet" and then falls silent still counts as wet.
    readings: std::collections::HashMap<u8, (u16, Instant)>,
    wet_since: Option<Instant>,
    dry_since: Option<Instant>,
    /// Latches true once every expected cabinet has reported fresh dry at
    /// least once since startup (startup hold never re-engages mid-run on a
    /// transient CAN drop; an active alarm's dry timer still resets on silence).
    startup_known: bool,
    persist_path: Option<std::path::PathBuf>,
    last_persist: Option<PersistedWater>,
    last_persist_err: Option<Instant>,
}

impl WaterWatch {
    pub(crate) fn for_store(cfg: &crate::config::Store) -> Self {
        let path = cfg.dir().join(WATER_HOLD_FILE);
        Self {
            last_persist: load_persisted(&path),
            persist_path: Some(path),
            ..Default::default()
        }
    }

    fn fast_poll_needed(&self, can: &crate::telemetry::CanState) -> bool {
        self.wet_since.is_some() || can.water_hold()
    }

    /// Evaluate one poll round. `round_answers` are validated type-9 answers
    /// from requested cabinets (already filtered by `push_cabinet_reply`); `now`
    /// is their monotonic receipt/round instant. Returns nothing; writes
    /// `water_since`, `water_wet_hold`, `water_startup_hold` (and monotonic
    /// `water_switch_after`) into `telem.can` without bumping `updated_at`.
    pub(crate) fn observe(
        &mut self,
        telem: &TelemStore,
        round_answers: &[CabinetStatus],
        expected_water: &std::collections::BTreeSet<u8>,
        wcfg: &crate::config::WaterConfig,
        can_poll: bool,
        now: Instant,
    ) {
        let monitoring = can_poll && wcfg.enabled;
        let cur_can = telem.current().can;
        if !monitoring {
            self.readings.clear();
            self.wet_since = None;
            self.dry_since = None;
            self.startup_known = false;
            if cur_can.water_since != 0
                || cur_can.water_wet_hold
                || cur_can.water_startup_hold
                || cur_can.water_switches_off
                || !cur_can.water_status.is_empty()
            {
                telem.update_no_ts(|s| {
                    s.can.water_since = 0;
                    s.can.water_switch_after = None;
                    s.can.water_wet_hold = false;
                    s.can.water_startup_hold = false;
                    s.can.water_switches_off = false;
                    s.can.water_status = String::new();
                });
            }
            self.persist(
                telem,
                &PersistedWater {
                    active: false,
                    water_since_unix: 0,
                    expected_cabinets: Vec::new(),
                },
                now,
            );
            return;
        }

        for a in round_answers {
            if a.cabinet != 0 {
                self.readings.insert(a.cabinet, (a.water_raw, now));
            }
        }
        // Expected roster minus operator-declared absent cabinets, plus every
        // cabinet that actually answered type-9 (proven real on the bus).
        let absent: std::collections::BTreeSet<u8> =
            wcfg.allow_absent_cabinets.iter().copied().collect();
        let eff: std::collections::BTreeSet<u8> = expected_water
            .iter()
            .chain(self.readings.keys())
            .copied()
            .filter(|cab| *cab != 0 && !absent.contains(cab))
            .collect();

        // Last-known wet counts wet (even if now silent). Dry time requires
        // EVERY expected cabinet to have a fresh (< CABINET_FRESH) dry answer.
        let wet_cabs: Vec<u8> = eff
            .iter()
            .copied()
            .filter(|cab| {
                self.readings
                    .get(cab)
                    .is_some_and(|(raw, _)| *raw < CabinetStatus::WATER_BELOW)
            })
            .collect();
        let any_wet = !wet_cabs.is_empty();
        let all_fresh_dry = !eff.is_empty()
            && eff.iter().all(|cab| {
                self.readings.get(cab).is_some_and(|(raw, at)| {
                    *raw >= CabinetStatus::WATER_BELOW
                        && now.saturating_duration_since(*at) <= CABINET_FRESH
                })
            });
        self.startup_known |= all_fresh_dry;
        let startup_hold = !wcfg.allow_unmonitored_wake && !self.startup_known;

        let was = cur_can.water_since != 0;
        let next_alarm = if any_wet {
            self.dry_since = None;
            let since = *self.wet_since.get_or_insert(now);
            was || now.saturating_duration_since(since) >= WATER_CONFIRM
        } else {
            self.wet_since = None;
            if was {
                if all_fresh_dry {
                    let since = *self.dry_since.get_or_insert(now);
                    now.saturating_duration_since(since) < WATER_DRY
                } else {
                    // Silence or partial silence from ANY expected cabinet
                    // resets the dry clock — blackouts never count as dry.
                    self.dry_since = None;
                    true
                }
            } else {
                self.dry_since = None;
                false
            }
        };

        let since_unix = if next_alarm {
            if was && cur_can.water_since > 0 {
                cur_can.water_since
            } else {
                crate::telemetry::now_unix()
            }
        } else {
            0
        };
        let switch_after = if next_alarm {
            if was {
                Some(cur_can.water_switch_after.unwrap_or(now))
            } else {
                Some(
                    now.checked_add(Duration::from_secs(crate::sleep::WATER_OFF_DELAY_SECS))
                        .unwrap_or(now),
                )
            }
        } else {
            None
        };

        if cur_can.water_since != since_unix
            || cur_can.water_wet_hold != any_wet
            || cur_can.water_startup_hold != startup_hold
            || cur_can.water_switch_after != switch_after
        {
            telem.update_no_ts(|s| {
                s.can.water_since = since_unix;
                s.can.water_wet_hold = any_wet;
                s.can.water_startup_hold = startup_hold;
                s.can.water_switch_after = switch_after;
            });
        }

        if next_alarm != was {
            if next_alarm {
                let wet_desc: Vec<String> = wet_cabs
                    .iter()
                    .map(|cab| {
                        let raw = self.readings.get(cab).map(|r| r.0).unwrap_or(0);
                        format!("cabinet {} (sensor {})", cab, raw)
                    })
                    .collect();
                telem.add_event(
                    "error",
                    "battery",
                    format!(
                        "WATER in {}: holding 0 W and switching the inverters off",
                        wet_desc.join(", ")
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

        self.persist(
            telem,
            &PersistedWater {
                active: next_alarm,
                water_since_unix: since_unix,
                expected_cabinets: eff.into_iter().collect(),
            },
            now,
        );
    }

    fn persist(&mut self, telem: &TelemStore, state: &PersistedWater, now: Instant) {
        let Some(path) = &self.persist_path else {
            return;
        };
        if self.last_persist.as_ref() == Some(state) {
            return;
        }
        match save_persisted(path, state) {
            Ok(()) => self.last_persist = Some(state.clone()),
            Err(e) => {
                if self
                    .last_persist_err
                    .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60))
                {
                    self.last_persist_err = Some(now);
                    telem.add_event(
                        "warn",
                        "battery",
                        format!("could not persist water hold to {}: {e}", path.display()),
                    );
                }
            }
        }
    }
}

fn run_loop(iface: &str, telem: &TelemStore, cfg: &crate::config::Store) -> Result<(), String> {
    let sock = CanSocket::open(iface)?;
    telem.update_no_ts(|s| {
        s.can.enabled = true;
        s.can.iface = iface.to_string();
    });
    telem.add_event("info", "can", format!("active BMS poll on {iface}"));
    init_water_boot(telem, cfg);
    // Discover once; refresh every 60 s.
    let initial_disc = discover(&sock, Duration::from_secs(3));
    let (mut packs, init_assumed) = poll_targets(initial_disc.packs);
    let mut assumed = merge_expected_packs(
        &mut packs,
        &cfg.get().hardware.expected_bak_seats,
        init_assumed,
    );
    // Persistent type-9 polling roster (`known_cabinets`, main's #85 roster:
    // never shrunk by partial rediscovery) and expected-water roster
    // (`expected_water`, which excludes unconfirmed fallback guess cabinets
    // until they actually answer type-9 or type-5, so a guessed address cannot
    // deadlock startup forever while still being probed).
    let mut known_cabinets = std::collections::BTreeSet::new();
    let mut expected_water = std::collections::BTreeSet::new();
    if let Some(p) = load_persisted(&cfg.dir().join(WATER_HOLD_FILE)) {
        for cab in p.expected_cabinets {
            if cab != 0 {
                known_cabinets.insert(cab);
                expected_water.insert(cab);
            }
        }
    }
    update_known_cabinets(
        &mut known_cabinets,
        &cfg.get().hardware.expected_bak_seats,
        &packs,
        &initial_disc.cabinets,
    );
    for cab in initial_disc
        .cabinets
        .iter()
        .copied()
        .filter(|c| *c != 0)
        .chain(
            packs
                .iter()
                .map(|(c, _)| *c)
                .filter(|c| *c != 0 && !assumed),
        )
        .chain(
            cfg.get()
                .hardware
                .expected_bak_seats
                .iter()
                .map(|(c, _)| *c)
                .filter(|c| *c != 0),
        )
    {
        expected_water.insert(cab);
    }
    let mut frames = 0u64;
    let mut last_disc = Instant::now();
    let mut last_cabinets: Option<Instant> = None;
    let mut water = WaterWatch::for_store(cfg);
    let mut mos_watch = ChargeMosWatch::default();
    let mut watch = SeatWatch::default();
    let mut spread_alarmed = false;
    let mut climit = CurrentLimit::new();
    let mut climit_prev = false;
    let mut hfilm = HeatFilm::new();
    let mut hfilm_prev = false;
    loop {
        let mut disc_cabinets = std::collections::BTreeSet::new();
        if last_disc.elapsed() > Duration::from_secs(60) {
            let d = discover(&sock, Duration::from_secs(2));
            if !d.packs.is_empty() {
                packs = d.packs;
                assumed = false;
            }

            disc_cabinets = d.cabinets;
            last_disc = Instant::now();
        }
        update_known_cabinets(
            &mut known_cabinets,
            &cfg.get().hardware.expected_bak_seats,
            &packs,
            &disc_cabinets,
        );
        for cab in disc_cabinets
            .iter()
            .copied()
            .chain(
                packs
                    .iter()
                    .map(|(c, _)| *c)
                    .filter(|c| *c != 0 && !assumed),
            )
            .filter(|c| *c != 0)
        {
            expected_water.insert(cab);
        }
        // Fallback probe addresses are guesses. Only actual discovery and
        // replies can extend the configured roster, never shrink it on a retry.
        if !assumed {
            telem.track_seats(&packs);
        }
        let cfg_now = cfg.get();
        assumed = merge_expected_packs(&mut packs, &cfg_now.hardware.expected_bak_seats, assumed);
        let absent: std::collections::BTreeSet<u8> = cfg_now
            .policy
            .water
            .allow_absent_cabinets
            .iter()
            .copied()
            .collect();
        let poll_roster: std::collections::BTreeSet<u8> =
            known_cabinets.difference(&absent).copied().collect();

        let mut cab_asm = Assembler::new();
        let mut cab_out: Vec<CabinetStatus> = Vec::new();
        let mut pack_asm = Assembler::new();
        let mut raw_got: Vec<CanBattery> = Vec::new();
        poll_once_collect(
            &sock,
            &packs,
            Duration::from_millis(2500),
            &poll_roster,
            &mut cab_asm,
            &mut cab_out,
            &mut pack_asm,
            &mut raw_got,
        )?;
        // Poll cabinets every round while wet/alarm/startup hold is active so
        // confirm, startup release and dry clear are prompt; every 10 s dry.
        let fast_water = water.fast_poll_needed(&telem.current().can);
        if !poll_roster.is_empty()
            && (fast_water || last_cabinets.is_none_or(|t| t.elapsed() >= CABINET_STATUS_EVERY))
        {
            last_cabinets = Some(Instant::now());
            let answers = poll_cabinets(
                &sock,
                &poll_roster,
                Duration::from_millis(300),
                &mut pack_asm,
                &mut raw_got,
            )?;
            for a in answers {
                if let Some(slot) = cab_out.iter_mut().find(|x| x.cabinet == a.cabinet) {
                    *slot = a;
                } else {
                    cab_out.push(a);
                }
            }
        }
        // Answered cabinets prove they exist on the bus: keep them expected.
        for a in &cab_out {
            expected_water.insert(a.cabinet);
        }
        telem.set_cabinets(cab_out.clone(), &poll_roster);
        water.observe(
            telem,
            &cab_out,
            &expected_water,
            &cfg_now.policy.water,
            cfg_now.hardware.can_poll,
            Instant::now(),
        );

        // Packs answering during the cabinet-status window also count for
        // SeatWatch, pack telemetry and MOS watch; dedup one sample per seat.
        let mut got: Vec<CanBattery> = Vec::with_capacity(raw_got.len());
        for b in raw_got {
            if let Some(old) = got
                .iter_mut()
                .find(|x| (x.cabinet, x.position) == (b.cabinet, b.position))
            {
                *old = b;
            } else {
                got.push(b);
            }
        }
        frames += got.len() as u64;
        let stuck = watch.observe(telem, &packs, assumed, &got);
        if got.is_empty() {
            climit.below_release_since = None;
        } else {
            let water_hold = pack_control_inhibited(&telem.current().can);
            let current = cfg.get();
            let mut send = |dst: u8, frame: &[u8]| send_paged(&sock, TYPE_TUNNEL, 0x00, dst, frame);
            // During water hold: do NOT re-close charge MOS (water + closed
            // charge path is unsafe and vendor app opens/protects the bank).
            mos_watch.observe(
                telem,
                &telem.current().can.expected_seats,
                &got,
                &current.policy.derate,
                Instant::now(),
                (current.control.writes_enabled && !water_hold).then_some(&mut send),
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
            // Proactive current limiting and heat film: inhibited entirely
            // during water hold (no current-limit release, no heat film ON or
            // OFF commands, and no false "turned off" log claims).
            {
                let cfg0 = cfg.get();
                let d = &cfg0.policy.derate;
                let st = telem.current();
                let on = if water_hold {
                    climit_prev
                } else if d.enabled && d.proactive_current_limit {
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
                if !water_hold && on != climit_prev {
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
                if !water_hold {
                    telem.update_no_ts(|s| s.battery.current_limiting = on);
                }
            }
            {
                let cfg0 = cfg.get();
                let hf = &cfg0.policy.heat_film;
                let coldest = list
                    .iter()
                    .filter(|b| !b.temps_c.is_empty())
                    .map(|b| b.temp_min_c)
                    .fold(f64::INFINITY, f64::min);
                let on = if water_hold {
                    hfilm_prev
                } else {
                    hfilm.drive(&sock, &packs, hf, coldest, cfg0.control.writes_enabled)
                };
                if !water_hold && on != hfilm_prev {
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
                telem.update_no_ts(|s| s.battery.heat_film_mode = hf.mode.clone());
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

    fn din_pages(typ: u8, src: u8, dst: u8, data: &[u8]) -> Vec<DinFrame> {
        let pages = data.len().div_ceil(8).max(1);
        let mut out = Vec::new();
        let mut off = 0;
        for page in 1..=pages {
            let end = (off + 8).min(data.len());
            let complete = page == 1;
            let p = if complete { pages as u8 } else { page as u8 };
            out.push(
                crate::can::parse_din(din_id(typ, complete, p, src, dst), &data[off..end]).unwrap(),
            );
            off = end;
        }
        out
    }

    fn cs(cabinet: u8, water_raw: u16, last_seen: u64) -> CabinetStatus {
        CabinetStatus {
            cabinet,
            water_raw,
            last_seen,
        }
    }

    fn cab_set(ids: &[u8]) -> std::collections::BTreeSet<u8> {
        ids.iter().copied().collect()
    }

    #[test]
    fn water_alarm_monotonic_confirm_prehold_and_exact_dry_clear() {
        let t0 = Instant::now();
        let at = |secs: f64| t0 + Duration::from_millis((secs * 1000.0) as u64);
        let telem = TelemStore::new();
        telem.update_can(|c| c.active_poll = false);
        let expected = cab_set(&[1, 2]);
        let wcfg = crate::config::WaterConfig::default();
        let mut w = WaterWatch::default();

        // Startup hold until every expected cabinet reports fresh dry.
        w.observe(&telem, &[cs(1, 720, 1)], &expected, &wcfg, true, at(0.0));
        assert!(telem.current().can.water_startup_hold);
        assert!(telem.current().can.water_hold());
        assert!(
            !telem.bank_ready(false),
            "startup water hold blocks bank_ready"
        );
        w.observe(
            &telem,
            &[cs(1, 720, 1), cs(2, 720, u64::MAX)],
            &expected,
            &wcfg,
            true,
            at(1.0),
        );
        let can = telem.current().can;
        assert!(
            !can.water_startup_hold,
            "all expected fresh dry -> startup known"
        );
        assert!(!can.water_hold());
        assert!(can.water_switch_after.is_none());

        // Short dip (< 5 s): pre-alarm wet hold is immediate, alarm is not.
        w.observe(&telem, &[cs(1, 600, 1)], &expected, &wcfg, true, at(10.0));
        let can = telem.current().can;
        assert!(can.water_wet_hold);
        assert!(can.water_hold());
        assert_eq!(can.water_since, 0, "pre-alarm hold is not yet the alarm");
        assert!(!telem.bank_ready(false));
        w.observe(
            &telem,
            &[cs(1, 720, 1), cs(2, 721, 1)],
            &expected,
            &wcfg,
            true,
            at(12.0),
        );
        assert!(
            !telem.current().can.water_hold(),
            "dry answer releases pre-alarm hold"
        );
        assert_eq!(telem.events().len(), 0, "short dip logs no alarm");

        // Wet at 16.0, then cabinet 1 falls silent (last-known wet still wet).
        w.observe(&telem, &[cs(1, 600, 1)], &expected, &wcfg, true, at(16.0));
        w.observe(&telem, &[cs(2, 720, 1)], &expected, &wcfg, true, at(19.0));
        w.observe(&telem, &[cs(2, 720, 1)], &expected, &wcfg, true, at(20.99));
        assert_eq!(telem.current().can.water_since, 0, "4.99 s of wet < 5 s");
        w.observe(&telem, &[cs(2, 720, 1)], &expected, &wcfg, true, at(21.0));
        let can = telem.current().can;
        assert_ne!(can.water_since, 0, "5.0 s of last-known wet -> alarm");
        assert!(can.water_hold());
        assert_eq!(
            can.water_switch_after,
            Some(at(31.0)),
            "10 s switch-off due instant is monotonic from confirm (21.0 + 10.0)"
        );
        assert!(!telem.bank_ready(false));
        let log: Vec<String> = telem.events().into_iter().map(|e| e.message).collect();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("WATER in cabinet 1 (sensor 600)"));

        // Continuous fresh dry from BOTH expected cabinets; garbage wall-clock
        // `last_seen` values never affect monotonic dry timing. Boundary 620 is dry.
        for k in 0..30u64 {
            let sec = 100.0 + (k as f64) * 20.0; // t = 100 .. 680
            w.observe(
                &telem,
                &[cs(1, 620, 1), cs(2, 999, u64::MAX - 5)],
                &expected,
                &wcfg,
                true,
                at(sec),
            );
            assert_ne!(telem.current().can.water_since, 0, "still alarmed at {sec}");
        }
        // dry_since = 100.0; last dry answers at t = 680 are still fresh
        // (age <= CABINET_FRESH = 25 s) at t = 699.99 and 700.0.
        w.observe(&telem, &[], &expected, &wcfg, true, at(699.99));
        w.observe(&telem, &[], &expected, &wcfg, true, at(699.99));
        assert_ne!(
            telem.current().can.water_since,
            0,
            "599.99 s dry still alarmed"
        );
        w.observe(&telem, &[], &expected, &wcfg, true, at(700.0));
        assert_eq!(
            telem.current().can.water_since,
            0,
            "600.0 s dry clears alarm"
        );
        assert!(telem.current().can.water_switch_after.is_none());
        assert!(telem.bank_ready(false));
        let log: Vec<String> = telem.events().into_iter().map(|e| e.message).collect();
        assert_eq!(log.len(), 2, "one raise + one clear event only: {log:?}");
        assert!(log[1].contains("water alarm over"));
    }

    #[test]
    fn water_dry_clear_resets_on_can_blackout_and_partial_cabinet_silence() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_millis((s * 1000.0) as u64);
        let expected = cab_set(&[1, 2]);
        let wcfg = crate::config::WaterConfig::default();

        // Scenario A: dry_since at t=100, then full CAN blackout t=110..705.
        let telem = TelemStore::new();
        let mut w = WaterWatch::default();
        w.observe(
            &telem,
            &[cs(1, 720, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(0.0),
        );
        w.observe(&telem, &[cs(1, 590, 1)], &expected, &wcfg, true, at(10.0));
        w.observe(&telem, &[cs(2, 720, 1)], &expected, &wcfg, true, at(15.0));
        assert_ne!(telem.current().can.water_since, 0, "alarm active from t=15");
        w.observe(
            &telem,
            &[cs(1, 720, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(100.0),
        );
        assert_ne!(telem.current().can.water_since, 0);
        for s in [110.0, 120.0, 130.0, 200.0, 400.0, 700.0] {
            w.observe(&telem, &[], &expected, &wcfg, true, at(s));
        }
        // At t=705 a dry answer (even from BOTH cabinets once) must NOT clear.
        w.observe(
            &telem,
            &[cs(1, 720, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(705.0),
        );
        assert_ne!(
            telem.current().can.water_since,
            0,
            "blackout must not count as dry time"
        );
        // Keep feeding fresh dry every 20 s from t=725 onwards; only 705 + 600
        // (= 1305.0) may clear (dry_since restarted at 705.0).
        for k in 1..30u64 {
            let s = 705.0 + (k as f64) * 20.0; // up to 1285
            w.observe(
                &telem,
                &[cs(1, 720, 1), cs(2, 720, 1)],
                &expected,
                &wcfg,
                true,
                at(s),
            );
            assert_ne!(telem.current().can.water_since, 0, "still alarmed at {s}");
        }
        w.observe(&telem, &[], &expected, &wcfg, true, at(1304.99));
        assert_ne!(
            telem.current().can.water_since,
            0,
            "599.99 s after restart of dry clock"
        );
        w.observe(&telem, &[], &expected, &wcfg, true, at(1305.0));
        assert_eq!(
            telem.current().can.water_since,
            0,
            "600.0 s of continuous fresh dry clears"
        );

        // Scenario B: cab 1 (previously wet) answers 720 once at t=100 then goes
        // silent while cab 2 answers dry every 10 s for 30 minutes.
        let telem2 = TelemStore::new();
        let mut w2 = WaterWatch::default();
        w2.observe(
            &telem2,
            &[cs(1, 500, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(0.0),
        );
        w2.observe(&telem2, &[cs(2, 720, 1)], &expected, &wcfg, true, at(5.0));
        assert_ne!(telem2.current().can.water_since, 0);
        w2.observe(
            &telem2,
            &[cs(1, 720, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(100.0),
        );
        for k in 11..191u64 {
            let s = (k as f64) * 10.0; // 110 .. 1900 s
            w2.observe(&telem2, &[cs(2, 720, 1)], &expected, &wcfg, true, at(s));
            assert_ne!(
                telem2.current().can.water_since,
                0,
                "silent cab 1 must prevent dry clear at t={s}"
            );
        }

        // Pre-existing telemetry alarm (CAN poller restart inside process):
        // fresh WaterWatch keeps an active alarm rather than dropping it.
        telem2.set_water_since(crate::telemetry::now_unix());
        let mut fresh_w = WaterWatch::default();
        fresh_w.observe(
            &telem2,
            &[cs(1, 720, 1), cs(2, 720, 1)],
            &expected,
            &wcfg,
            true,
            at(2000.0),
        );
        assert_ne!(
            telem2.current().can.water_since,
            0,
            "active alarm kept on CAN watch restart"
        );
    }

    #[test]
    fn water_absent_override_and_persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("emaldo-water-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"driver": {"hardware": {"can_poll": true}}}"#).unwrap();
        let cfg = crate::config::Store::load(&cfg_path).unwrap();

        let telem = TelemStore::new();
        init_water_boot(&telem, &cfg);
        assert!(
            telem.current().can.water_startup_hold,
            "boot fail-closed hold set synchronously"
        );

        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let expected = cab_set(&[1, 2]);
        let mut w = WaterWatch::for_store(&cfg);
        // Wet cab 1 confirmed -> alarm raised and persisted; cab 2 never answers.
        w.observe(
            &telem,
            &[cs(1, 590, 1)],
            &expected,
            &cfg.get().policy.water,
            true,
            at(0),
        );
        w.observe(
            &telem,
            &[cs(1, 590, 1)],
            &expected,
            &cfg.get().policy.water,
            true,
            at(5),
        );
        let since = telem.current().can.water_since;
        assert_ne!(since, 0);
        let persisted = load_persisted(&dir.join(WATER_HOLD_FILE)).unwrap();
        assert!(persisted.active);
        assert_eq!(persisted.water_since_unix, since);
        assert_eq!(
            persisted.expected_cabinets,
            vec![1, 2],
            "expected roster persisted"
        );

        // Explicit allow_absent_cabinets override: cab 2 excluded from dry
        // requirement, cab 1 dry for 600 s clears the alarm and persists inactive.
        let mut wcfg = cfg.get().policy.water;
        wcfg.allow_absent_cabinets = vec![2];
        for k in 0..=60u64 {
            w.observe(
                &telem,
                &[cs(1, 720, 1)],
                &expected,
                &wcfg,
                true,
                at(10 + k * 10),
            );
            if k < 60 {
                assert_ne!(
                    telem.current().can.water_since,
                    0,
                    "still within 600 s at k={k}"
                );
            }
        }
        assert_eq!(
            telem.current().can.water_since,
            0,
            "clears after 600 s with cab 2 allowed absent"
        );
        let after_clear = load_persisted(&dir.join(WATER_HOLD_FILE)).unwrap();
        assert!(!after_clear.active);

        // Now raise again on cab 1 and simulate a full process restart.
        w.observe(&telem, &[cs(1, 590, 1)], &expected, &wcfg, true, at(1000));
        w.observe(&telem, &[cs(1, 590, 1)], &expected, &wcfg, true, at(1005));
        assert_ne!(telem.current().can.water_since, 0);

        let telem2 = TelemStore::new();
        init_water_boot(&telem2, &cfg);
        let can2 = telem2.current().can;
        assert_ne!(
            can2.water_since, 0,
            "active water hold restored across restart"
        );
        assert!(
            can2.water_switch_after.is_some_and(|t| t <= Instant::now()),
            "restored alarm has switch-off due immediately, not another 10 s grace"
        );
        assert!(can2.water_hold());

        // Restored alarm still requires 10 min of fresh dry from expected cabs
        // (cab 2 absent unless allowed): with default wcfg cab 2 silent -> never clears.
        let mut w2 = WaterWatch::for_store(&cfg);
        let default_wcfg = cfg.get().policy.water;
        let t1 = Instant::now();
        for k in 0..70u64 {
            let s = k * 10;
            w2.observe(
                &telem2,
                &[cs(1, 720, 1)],
                &expected,
                &default_wcfg,
                true,
                t1 + Duration::from_secs(s),
            );
            assert_ne!(
                telem2.current().can.water_since,
                0,
                "restored alarm cannot clear on cab 1 only"
            );
        }
        // Monitoring disabled explicitly -> clears and persists inactive.
        let mut disabled = default_wcfg.clone();
        disabled.enabled = false;
        w2.observe(
            &telem2,
            &[],
            &expected,
            &disabled,
            true,
            t1 + Duration::from_secs(700),
        );
        assert!(!telem2.current().can.water_hold());
        assert_eq!(telem2.current().can.water_since, 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn water_roster_keeps_missing_cabinets_prunes_absent_and_filters_frames() {
        // Persistent poll roster is not shrunk when a wet cabinet disappears
        // from non-empty rediscovery; allow_absent removes it from poll targets
        // and prunes its telemetry entry via set_cabinets.
        let mut known = std::collections::BTreeSet::new();
        update_known_cabinets(&mut known, &[], &[(1, 1), (2, 1)], &cab_set(&[1, 2]));
        // Rediscovery sees only cab 1.
        update_known_cabinets(&mut known, &[], &[(1, 1)], &cab_set(&[1]));
        let poll_roster = known.clone();
        assert!(
            poll_roster.contains(&2),
            "wet cabinet dropped from discovery still polled"
        );

        let telem = TelemStore::new();
        telem.set_cabinets(vec![cs(1, 720, 100), cs(2, 500, 50)], &poll_roster);
        telem.set_cabinets(vec![cs(1, 720, 110)], &poll_roster);
        {
            let cabs = &telem.current().can.cabinets;
            assert_eq!(cabs.len(), 2, "silent requested cabinet entry kept");
            let c2 = cabs.iter().find(|c| c.cabinet == 2).unwrap();
            assert_eq!(
                c2.last_seen, 50,
                "silent cabinet original last_seen preserved"
            );
            assert!(c2.water(), "last-known wet cab 2 still wet in telemetry");
        }
        // Operator marks cab 2 absent -> poll_roster excludes 2 and set_cabinets prunes it.
        let absent = cab_set(&[2]);
        let poll_roster_after: std::collections::BTreeSet<u8> =
            known.difference(&absent).copied().collect();
        assert!(!poll_roster_after.contains(&2));
        telem.set_cabinets(vec![cs(1, 720, 120)], &poll_roster_after);
        assert_eq!(telem.current().can.cabinets.len(), 1);
        assert_eq!(telem.current().can.cabinets[0].cabinet, 1);

        // Pack-window type-9 caching and source/dst/request filtering.
        let mut cab_asm = Assembler::new();
        let mut cab_out = Vec::new();
        let mut pack_asm = Assembler::new();
        let mut pack_out = Vec::new();
        let frames = [
            (9u8, 0x10u8, 0x00u8, vec![1u8, 0, 0xE0, 0x02, 0x5B, 0, 0]), // cab 1 water 603
            (9, 0x30, 0x00, vec![1, 0, 0xE0, 0x02, 0x58, 0, 0]),         // unrequested cab 3
            (9, 0x00, 0x00, vec![1, 0, 0xE0, 0x02, 0x58, 0, 0]),         // cab 0
            (9, 0x20, 0x11, vec![1, 0, 0xE0, 0x02, 0x58, 0, 0]),         // bad dst
            (9, 0x11, 0x00, vec![1, 0, 0xE0, 0x02, 0x58, 0, 0]),         // seat nibble != 0
        ];
        for (typ, src, dst, data) in frames {
            for f in din_pages(typ, src, dst, &data) {
                ingest_pack_window_frame(
                    &f,
                    &cab_set(&[1, 2]),
                    &mut cab_asm,
                    &mut cab_out,
                    &mut pack_asm,
                    &mut pack_out,
                );
            }
        }
        assert_eq!(
            cab_out.len(),
            1,
            "only requested cab 1 with valid src/dst accepted"
        );
        assert_eq!((cab_out[0].cabinet, cab_out[0].water_raw), (1, 0x025B));
        assert!(pack_out.is_empty());
    }

    #[test]
    fn cabinet_status_reads_the_water_word() {
        let msg = |src, dst, data: &[u8]| crate::can::DinMessage {
            typ: TYPE_CABINET_STATUS,
            src,
            dst,
            data: data.to_vec(),
        };
        // Live answer of a dry cabinet 1.
        let live = [0x02, 0xF8, 0x00, 0x02, 0xD4, 0x00, 0x00, 0x00];
        let s = parse_cabinet_status(&msg(0x10, 0, &live)).unwrap();
        assert_eq!((s.cabinet, s.water_raw, s.water()), (1, 724, false));
        for (raw, wet) in [(0u16, true), (619, true), (620, false)] {
            let mut w = live;
            w[3..5].copy_from_slice(&raw.to_be_bytes());
            let got = parse_cabinet_status(&msg(0x10, 0, &w)).unwrap();
            assert_eq!(got.water(), wet, "water_raw {raw}");
        }
        assert!(parse_cabinet_status(&msg(0x10, 0, &live[..6])).is_none());
        assert!(
            parse_cabinet_status(&msg(0x10, 0, &live[..7])).is_some(),
            "exact 7B minimum"
        );
        assert!(
            parse_cabinet_status(&msg(0x11, 0, &live)).is_none(),
            "a pack seat"
        );
        assert!(
            parse_cabinet_status(&msg(0x00, 0, &live)).is_none(),
            "cabinet 0"
        );
        assert!(
            parse_cabinet_status(&msg(0x10, 0x10, &live)).is_none(),
            "foreign dst"
        );
        assert!(
            parse_cabinet_status(&msg(0x10, 0x01, &live)).is_none(),
            "seat dst"
        );
        assert!(
            parse_cabinet_status(&msg(0x10, 0xFF, &live)).is_some(),
            "broadcast dst"
        );
        let wrong_typ = crate::can::DinMessage {
            typ: 7,
            src: 0x10,
            dst: 0,
            data: live.to_vec(),
        };
        assert!(parse_cabinet_status(&wrong_typ).is_none());

        // A silent but still-requested cabinet keeps its last answer with its
        // original last_seen; unrequested entries/answers are pruned/refused.
        let t = TelemStore::new();
        let keep = std::collections::BTreeSet::from([1u8, 2u8]);
        t.set_cabinets(vec![s.clone()], &keep);
        t.set_cabinets(vec![], &keep);
        assert_eq!(
            t.current().can.cabinets.as_slice(),
            std::slice::from_ref(&s),
            "silent cabinet retains last_seen and reading"
        );
        assert_eq!(t.current().updated_at, 0);
        let s3 = CabinetStatus {
            cabinet: 3,
            water_raw: 700,
            last_seen: s.last_seen + 1,
        };
        t.set_cabinets(vec![s3], &keep);
        assert_eq!(
            t.current().can.cabinets.as_slice(),
            std::slice::from_ref(&s),
            "unrequested cab 3 ignored"
        );
        t.set_cabinets(vec![], &std::collections::BTreeSet::from([2u8]));
        assert!(
            t.current().can.cabinets.is_empty(),
            "cab 1 dropped from roster"
        );
    }

    #[test]
    fn live_can_frame_0x93011000_flows_to_cabinet_water() {
        // Real CAN ID 0x93011000 = EFF | type 9 | complete flag | page 1 |
        // src 0x10 (cabinet 1, seat 0) | dst 0x00 (canapp).
        let payload = [0x02, 0xF8, 0x00, 0x02, 0xD4, 0x00, 0x00];
        let f = crate::can::parse_din(0x9301_1000, &payload).unwrap();
        assert_eq!(
            (f.typ, f.src, f.dst, f.complete, f.page),
            (9, 0x10, 0x00, true, 1)
        );
        let requested = std::collections::BTreeSet::from([1u8]);
        let mut asm = Assembler::new();
        let mut out = Vec::new();
        push_cabinet_reply(&f, &requested, &mut asm, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            (out[0].cabinet, out[0].water_raw, out[0].water()),
            (1, 724, false)
        );

        // Same live ID shape for cabinet 3 (0x93013000) is ignored when only
        // cabinets {1, 2} were requested.
        let f3 = crate::can::parse_din(0x9301_3000, &payload).unwrap();
        push_cabinet_reply(&f3, &requested, &mut asm, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn push_cabinet_reply_filters_roster_dst_and_duplicates() {
        let requested = std::collections::BTreeSet::from([1u8, 2u8]);
        let body = |raw: u16| {
            let [hi, lo] = raw.to_be_bytes();
            vec![0x02, 0xF8, 0x00, hi, lo, 0x00, 0x00]
        };
        let mut asm = Assembler::new();
        let mut out = Vec::new();
        let early_exit = |out: &Vec<CabinetStatus>| out.len() < requested.len();

        // Unrequested cabinet 3, cabinet 0, foreign dst from requested cab 1,
        // and non-cabinet seat src must never enter `out` or reach the target
        // count of the early exit.
        let bad_frames = [
            crate::can::parse_din(din_id(9, true, 1, 0x30, 0x00), &body(600)).unwrap(),
            crate::can::parse_din(din_id(9, true, 1, 0x00, 0x00), &body(600)).unwrap(),
            crate::can::parse_din(din_id(9, true, 1, 0x10, 0x10), &body(600)).unwrap(),
            crate::can::parse_din(din_id(9, true, 1, 0x10, 0x12), &body(600)).unwrap(),
            crate::can::parse_din(din_id(9, true, 1, 0x11, 0x00), &body(600)).unwrap(),
            crate::can::parse_din(din_id(7, true, 1, 0x10, 0x00), &body(600)).unwrap(),
        ];
        for f in &bad_frames {
            push_cabinet_reply(f, &requested, &mut asm, &mut out);
            assert!(early_exit(&out), "unexpected reply accepted: {f:?}");
        }

        // Two replies from cabinet 1 count once (dedup by cabinet).
        for f in din_pages(9, 0x10, 0x00, &body(619)) {
            push_cabinet_reply(&f, &requested, &mut asm, &mut out);
        }
        assert_eq!(out.len(), 1);
        for f in din_pages(9, 0x10, 0xFF, &body(620)) {
            push_cabinet_reply(&f, &requested, &mut asm, &mut out);
        }
        assert_eq!(
            out.len(),
            1,
            "duplicate cab 1 via broadcast dst still deduped"
        );
        assert!(early_exit(&out), "still waiting for cabinet 2");

        // Cabinet 2 answers -> only now both requested cabinets are in `out`.
        for f in din_pages(9, 0x20, 0x00, &body(720)) {
            push_cabinet_reply(&f, &requested, &mut asm, &mut out);
        }
        assert!(!early_exit(&out));
        assert_eq!(
            out.iter().map(|c| c.cabinet).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(out[0].water_raw, 619);
        assert_eq!(out[1].water_raw, 720);

        // A multi-page reply whose continuation page has a foreign dst cannot
        // be completed from stale/mixed assembler chunks.
        let mut out2 = Vec::new();
        let mut asm2 = Assembler::new();
        let long_body = [body(500).as_slice(), &[0xAA; 16]].concat(); // 23 bytes -> 3 pages
        let p1 = &din_pages(9, 0x10, 0x00, &long_body)[..1];
        for f in p1 {
            push_cabinet_reply(f, &requested, &mut asm2, &mut out2);
        }
        // Page 2 addressed to another host (dst 0x11) is dropped before asm.
        let p2_wrong_dst: DinFrame =
            crate::can::parse_din(din_id(9, false, 2, 0x10, 0x11), &long_body[8..16]).unwrap();
        push_cabinet_reply(&p2_wrong_dst, &requested, &mut asm2, &mut out2);
        assert!(out2.is_empty());
        // Replaying page 2 to us but from unrequested cabinet 3 is also dropped.
        for f in din_pages(9, 0x10, 0x11, &long_body) {
            push_cabinet_reply(&f, &requested, &mut asm2, &mut out2);
        }
        assert!(out2.is_empty());
    }

    #[test]
    fn interleaved_multipage_cabinet_replies_assemble_independently() {
        let requested = std::collections::BTreeSet::from([1u8, 2u8]);
        let body = |raw: u16, fill: u8| {
            let [hi, lo] = raw.to_be_bytes();
            let mut v = vec![0x02, 0xF8, 0x00, hi, lo, 0x00, 0x00];
            v.extend(std::iter::repeat_n(fill, 14)); // 21 bytes -> 3 pages
            v
        };
        let c1 = din_pages(9, 0x10, 0x00, &body(610, 0x11));
        let c2 = din_pages(9, 0x20, 0x00, &body(620, 0x22));
        let c3 = din_pages(9, 0x30, 0x00, &body(630, 0x33)); // unrequested
        assert!(c1.len() >= 3 && c2.len() >= 3);
        // Interleave pages from cabinets 1, 2 and unrequested 3.
        let mut interleaved = Vec::new();
        for (i, f1) in c1.iter().enumerate() {
            interleaved.push(f1.clone());
            if let Some(f) = c3.get(i) {
                interleaved.push(f.clone());
            }
            if let Some(f) = c2.get(i) {
                interleaved.push(f.clone());
            }
        }
        let mut asm = Assembler::new();
        let mut out = Vec::new();
        for f in &interleaved {
            push_cabinet_reply(f, &requested, &mut asm, &mut out);
        }
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].cabinet, out[0].water_raw), (1, 610));
        assert_eq!((out[1].cabinet, out[1].water_raw), (2, 620));
    }

    fn tunnel_bak_report(state_record: &[u8]) -> Vec<u8> {
        let mut tlv = vec![
            0x01, 0x01, 0x0C, 0xDA, 0x03, 0x01, 0x13, 0x88, 0x08, 0x01, 0x14, 0x50,
        ];
        tlv.extend_from_slice(state_record);
        bak_control_frame(0x7C, 1, &tlv)
    }

    #[test]
    fn cabinet_poll_window_preserves_type7_packs_and_collect_skips_position0() {
        let requested = std::collections::BTreeSet::from([1u8, 2u8]);
        let cab_status = [0x02, 0xF8, 0x00, 0x02, 0xD4, 0x00, 0x00];
        let mut cab_asm = Assembler::new();
        let mut cab_out = Vec::new();
        let mut pack_asm = Assembler::new();
        let mut pack_out = Vec::new();

        // Type-7 multi-page pack report on seat 2 (src 0x12) and type-7 on
        // cabinet address seat 0 (src 0x10, must NOT decode as a pack),
        // interleaved with type-9 status from cabinet 1.
        let pack_data = tunnel_bak_report(&[0x06, 0x05, 0, 0, 0x20, 0, 0, 0, 0, 0, 0, 0]);
        let cab_tunnel = tunnel_bak_report(&[]);
        for (typ, src, data) in [
            (7u8, 0x10u8, cab_tunnel.as_slice()),
            (7, 0x12, pack_data.as_slice()),
            (9, 0x10, cab_status.as_slice()),
        ] {
            for f in din_pages(typ, src, 0x00, data) {
                ingest_cabinet_poll_frame(
                    &f,
                    &requested,
                    &mut cab_asm,
                    &mut cab_out,
                    &mut pack_asm,
                    &mut pack_out,
                );
            }
        }
        assert_eq!(cab_out.len(), 1, "cabinet status still assembled");
        assert_eq!(cab_out[0].cabinet, 1);
        assert_eq!(
            pack_out.len(),
            1,
            "late type-7 pack kept, seat-0 tunnel dropped"
        );
        assert_eq!((pack_out[0].cabinet, pack_out[0].position), (1, 2));
        assert!(pack_out[0].discharge_mos_open);
        assert_eq!(pack_out[0].state_byte2, Some(0x20));

        // Direct collect check for position == 0 and cabinet 0 type-7 noise.
        let mut asm = Assembler::new();
        let mut out = Vec::new();
        for f in din_pages(7, 0x10, 0, &pack_data) {
            collect(f, &mut asm, &mut out);
        }
        assert!(out.is_empty());
    }

    #[test]
    fn raw_bak_discharge_mos_bit_0x20_reaches_battery_flags() {
        let decode = |state_rec: &[u8]| -> crate::telemetry::CanBattery {
            let data = tunnel_bak_report(state_rec);
            let mut asm = Assembler::new();
            let mut out = Vec::new();
            for f in din_pages(7, 0x12, 0x00, &data) {
                collect(f, &mut asm, &mut out);
            }
            assert_eq!(out.len(), 1, "pack decoded from multi-page CAN frames");
            out.pop().unwrap()
        };
        // Raw BAK state block byte[2] values -> 0x06 switch flags.
        // bit0 = discharge switch ON, bit1 = charge switch ON: discharge MOS
        // open (0x20) leaves only charge ON -> flags 2; charge MOS open (0x10)
        // leaves only discharge ON -> flags 1.
        for (byte2, want_flags, dis_open, chg_open) in [
            (0x20u8, 2u8, true, false),
            (0x10u8, 1u8, false, true),
            (0x00u8, 3u8, false, false),
            (0x30u8, 0u8, true, true),
        ] {
            let rec = [0x06, 0x05, 0, 0, byte2, 0, 0, 0, 0, 0, 0, 0];
            let b = decode(&rec);
            assert_eq!(
                (b.discharge_mos_open, b.charge_mos_open),
                (dis_open, chg_open)
            );
            assert_eq!(b.state_byte2, Some(byte2));
            let p = crate::vendor_cloud::commands::battery_info_payload(&b, 0, 1, 0);
            assert_eq!(p[0], want_flags, "state byte 0x{byte2:02x} flags");
            let bi = lce_proto::cmds::parse_battery_info(&p).unwrap();
            assert_eq!(bi.discharge_switch_on, byte2 & 0x20 == 0);
            assert_eq!(bi.charge_switch_on, byte2 & 0x10 == 0);
        }

        // Missing state byte 2 (no block 6, or block 6 shorter than 3 bytes)
        // never claims both switches closed (flags != 3).
        for rec in [
            &[][..],
            &[0x06, 0x01, 0, 0][..], // 1 word = 2 data bytes, state[2] missing
        ] {
            let b = decode(rec);
            assert_eq!(b.state_byte2, None);
            let p = crate::vendor_cloud::commands::battery_info_payload(&b, 0, 1, 0);
            assert_ne!(p[0], 3, "unknown switch state must not claim both on");
            assert_eq!(p[0], 0);
            let bi = lce_proto::cmds::parse_battery_info(&p).unwrap();
            assert!(!bi.discharge_switch_on && !bi.charge_switch_on);
        }
    }

    #[test]
    fn discovery_observes_cabinets_even_with_zero_mask_and_keeps_them() {
        let msg = |typ: u8, src: u8, data: &[u8]| crate::can::DinMessage {
            typ,
            src,
            dst: 0,
            data: data.to_vec(),
        };
        // Mask 0 still reports cabinet 2 on the bus, with zero seats.
        let (cab, seats) = parse_discovery_reply(&msg(5, 0x20, &[0x05, 0x00, 0x11, 0x22])).unwrap();
        assert_eq!(cab, 2);
        assert!(seats.is_empty());
        // Normal MSB mask and emulator LSB mask still map seats as before.
        assert_eq!(
            parse_discovery_reply(&msg(5, 0x10, &[0x05, 0xE0])).unwrap(),
            (1, vec![(1, 1), (1, 2), (1, 3)])
        );
        assert_eq!(
            parse_discovery_reply(&msg(5, 0x10, &[0x05, 0x07])).unwrap(),
            (1, vec![(1, 1), (1, 2), (1, 3)])
        );
        // Rejects own [04] broadcast, cabinet 0, short and non-type-5. Seat src
        // still maps to its cabinet high nibble, exactly as discover did before.
        assert!(parse_discovery_reply(&msg(5, 0x20, &[0x04, 0x00])).is_none());
        assert!(parse_discovery_reply(&msg(5, 0x00, &[0x05, 0xE0])).is_none());
        assert_eq!(
            parse_discovery_reply(&msg(5, 0x21, &[0x05, 0xE0]))
                .unwrap()
                .0,
            2
        );
        assert!(parse_discovery_reply(&msg(5, 0x20, &[0x05])).is_none());
        assert!(parse_discovery_reply(&msg(9, 0x20, &[0x05, 0xE0])).is_none());

        // Persistent roster: config seeds cab 3 (and ignores cab 0), discovery
        // adds cab 1 and mask-0 cab 2, packs add cab 4; a later partial
        // discovery (only cab 1) never removes cabs 2, 3, 4.
        let configured = [(3u8, 1u8), (0u8, 2u8)];
        let mut known = std::collections::BTreeSet::new();
        update_known_cabinets(
            &mut known,
            &configured,
            &[(1, 1)],
            &std::collections::BTreeSet::from([1, 2]),
        );
        update_known_cabinets(
            &mut known,
            &configured,
            &[(4, 1)],
            &std::collections::BTreeSet::from([1]),
        );
        update_known_cabinets(
            &mut known,
            &configured,
            &[(1, 1)],
            &std::collections::BTreeSet::from([1]),
        );
        assert_eq!(known.into_iter().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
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
    fn expected_bak_seats_merged_into_type7_pack_poll_targets() {
        // Missing discovery entirely (fallback guesses): configured seats replace guesses.
        let (mut packs, mut assumed) = poll_targets(Vec::new());
        assert!(assumed);
        assumed = merge_expected_packs(&mut packs, &[(2, 1), (2, 2), (0, 1), (3, 0)], assumed);
        assert!(!assumed, "configured seats are real, not assumed fallback");
        assert_eq!(packs, vec![(2, 1), (2, 2)]);

        // Partial discovery: missing configured seat appended, existing kept, deduped.
        assumed = merge_expected_packs(&mut packs, &[(2, 2), (1, 1)], assumed);
        assert!(!assumed);
        assert_eq!(packs, vec![(1, 1), (2, 1), (2, 2)]);

        // No configured seats -> assumed flag and packs unchanged.
        let (mut p2, a2) = poll_targets(Vec::new());
        assert!(merge_expected_packs(&mut p2, &[], a2));
        assert_eq!(p2, vec![(1, 1), (1, 2), (1, 3)]);

        // pack_control_inhibited is true on all water holds and false on clean bank.
        let t = TelemStore::new();
        assert!(!pack_control_inhibited(&t.current().can));
        for kind in 0..3 {
            t.update_can(|c| {
                c.water_since = 0;
                c.water_wet_hold = false;
                c.water_startup_hold = false;
            });
            t.update_can(|c| match kind {
                0 => c.water_since = crate::telemetry::now_unix(),
                1 => c.water_wet_hold = true,
                _ => c.water_startup_hold = true,
            });
            assert!(pack_control_inhibited(&t.current().can));
        }
    }

    #[test]
    fn mos_reassert_inhibited_during_all_water_holds_unlike_normal_sleep() {
        let t = TelemStore::new();
        let seats = [(1, 1)];
        let open = [mos_sample(16, 70, 5000, &[10, 1, 0, 0])];
        let t0 = Instant::now();

        // Normal inverter sleep (no water): MOS reassertion still runs.
        let mut w_sleep = ChargeMosWatch::default();
        t.update(|s| s.sleep.sleeping = true);
        let mut sent_sleep = Vec::new();
        let can_sleep = t.current().can;
        run_mos_watch(
            &mut w_sleep,
            &t,
            &seats,
            &open,
            !can_sleep.water_hold(),
            t0,
            &mut sent_sleep,
        );
        assert_eq!(
            sent_sleep.len(),
            1,
            "MOS watch still runs in normal inverter sleep"
        );

        // Water holds (confirmed alarm, pre-alarm wet, startup hold): send = None in run_loop.
        for kind in 0..3 {
            let tw = TelemStore::new();
            tw.update(|s| {
                s.sleep.sleeping = false; // inverters NOT in planned sleep
                match kind {
                    0 => s.can.water_since = crate::telemetry::now_unix(),
                    1 => s.can.water_wet_hold = true,
                    _ => s.can.water_startup_hold = true,
                }
            });
            let water_hold = tw.current().can.water_hold();
            assert!(water_hold);
            let writes_enabled = true;
            let mut w = ChargeMosWatch::default();
            let mut sent = Vec::new();
            run_mos_watch(
                &mut w,
                &tw,
                &seats,
                &open,
                writes_enabled && !water_hold,
                t0,
                &mut sent,
            );
            assert!(
                sent.is_empty(),
                "no 7E D3 01 05 charge-MOS close during water hold {kind}"
            );
            assert!(
                w.asserted.is_empty(),
                "MOS retry timer not armed during water"
            );
            assert!(!tw.bank_ready(false), "bank_ready false during water hold");
        }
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
