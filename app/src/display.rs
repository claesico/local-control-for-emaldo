// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// E-ink panel (400x300 1bpp, UC8276). Two transports (config
// `display_backend`): "fb" drives /dev/fb0 through the kernel's vendor
// fb_uc8276 driver — mmap writes, defio picks them up ~1 s later (fsync
// is not special); "spidev" runs our userspace UC8276 driver
// (app/src/panel.rs) directly on spi3.0, which is the deployed mode on
// the battery unit. Full RE record: docs/PANEL_UC8276.md.
//
//   - The fb path cannot do full-refresh de-ghosting safely: fb_uc8276
//     waits BUSY (raw LOW = busy) to return idle for ~2.7 s max, but full
//     waveforms take ~4.5 s, so the driver gives up mid-waveform and the
//     next update lands while the controller is busy and is dropped
//     (black-bar desync; 392 "busy signal timeout" lines on this unit).
//     The spidev backend has no such cliff: it gates on BUSY and waits
//     the waveform out, and `display_full_every` schedules de-ghosting
//     full refreshes.
//   - The emulator backs the framebuffer with a regular file (15001 bytes,
//     400x300, 1 bpp, row stride 50), so when FBIOGET_* fail we fall back
//     to exactly that geometry and to the file backend (no refresh).
//   - The front-panel backlight (pwm-backlight at
//     /sys/class/backlight/backlight-display, see app/src/backlight.rs) is
//     set from the configured level at start and switched off after an idle
//     timeout, then brought back the moment the screen has something new to
//     show (the vendor app does the same: brightness level plus a separate
//     power-off for the power-saving interval).

use crate::backlight;
use crate::config::{Config, Store as ConfigStore};
use crate::font;
use crate::panel::{self, Panel};
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
// No custom ioctl here on purpose. The panel is driven by the vendor-patched
// fbtft driver `fb_uc8276` (built into the kernel, `graphics fb0: fb_uc8276
// frame buffer, 400x300 ... spi3.0 at 10 MHz`), not an NXP mxc_epdc
// controller — earlier notes saying otherwise were wrong (corrected, see
// docs/PANEL_UC8276.md). fbtft exposes only standard fb ops; on a
// char device the update trigger is the fsync this module already does.
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Front-panel backlight schedule shared by both render paths: apply the
/// configured level at start, switch the light off once the screen has been
/// idle for `display_backlight_timeout_secs`, and back on the first time a
/// new frame is due. A fault or an in-progress upgrade keeps it lit; that is
/// judged by the caller (it has the state) and passed in, so this holds only
/// the timing and the sysfs handle.
pub(crate) struct BacklightTimer {
    light: Option<backlight::Backlight>,
    level: u8,
    timeout: Duration,
    last_activity: Instant,
    on: bool,
}

impl BacklightTimer {
    pub(crate) fn new(level: u8, timeout_secs: u64) -> BacklightTimer {
        let light = backlight::Backlight::open(backlight::DEFAULT_ROOT).ok();
        let mut t = BacklightTimer {
            light,
            level: level.min(100),
            timeout: Duration::from_secs(timeout_secs),
            last_activity: Instant::now(),
            on: false,
        };
        // At start the light comes on at the configured level (and stays while
        // the boot clear runs; the idle timer starts when the loop begins).
        if let Some(b) = &t.light {
            let _ = b.set_level(t.level);
            t.on = true;
        }
        t
    }

    pub(crate) fn present(&self) -> bool {
        self.light.is_some()
    }

    /// Pick up a level or timeout changed in the web UI. The level is written
    /// only when it actually changed, so the loop does not hammer sysfs.
    pub(crate) fn retune(&mut self, level: u8, timeout_secs: u64) {
        self.timeout = Duration::from_secs(timeout_secs);
        let level = level.min(100);
        if level != self.level {
            self.level = level;
            if let Some(b) = &self.light {
                let _ = b.set_level(level);
                self.on = true;
                self.last_activity = Instant::now();
            }
        }
    }

    /// A frame is about to be shown: record activity and light the panel.
    pub(crate) fn touch(&mut self) {
        self.last_activity = Instant::now();
        if !self.on {
            if let Some(b) = &self.light {
                if b.set_power(true).is_ok() {
                    self.on = true;
                }
            }
        }
    }

    /// Called once per loop tick. With `keep_lit` (fault/upgrading) it behaves
    /// like `touch`; otherwise it switches off after the idle timeout. A
    /// timeout of 0 means "never switch off".
    pub(crate) fn idle_tick(&mut self, keep_lit: bool) {
        if keep_lit {
            self.touch();
            return;
        }
        if self.timeout.is_zero() || !self.on {
            return;
        }
        if self.last_activity.elapsed() >= self.timeout {
            if let Some(b) = &self.light {
                if b.set_power(false).is_ok() {
                    self.on = false;
                }
            }
        }
    }
}

/// How the e-ink panel is told to pick up new pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushMode {
    /// Live /dev/fb0 char device: the kernel ends up with an fsync on the fb
    /// file, so the vendor path (and ours) is msync(MS_SYNC).
    Msync,
    /// Regular-file backend (emulator): writing the mapping is the update.
    File,
}

// Ink polarity is STANDARD on this panel: set bit = dark, cleared bit =
// light. Proof (2026-11-29): `dd if=/dev/fb0` dumped the kernel's last
// frame, converted to PNG, and the user compared it with the physical
// panel — the 0xff regions in the buffer were exactly the black bars on
// glass. The earlier "panel inverts" conclusion was an artifact of
// desynced (dropped) updates after the busy-timeout failures, not a
// property of the panel.
const INK_POLARITY_NORMAL: bool = true;

#[repr(C)]
#[derive(Default)]
struct FbVarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: [u32; 4],
    green: [u32; 4],
    blue: [u32; 4],
    transp: [u32; 4],
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct FbFixScreenInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    fb_type: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

pub struct Renderer {
    cfg: Arc<ConfigStore>,
    telem: Arc<TelemStore>,
}

impl Renderer {
    pub fn new(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>) -> Arc<Renderer> {
        let r = Arc::new(Renderer { cfg, telem });
        let r2 = r.clone();
        std::thread::Builder::new()
            .name("display".into())
            .spawn(move || r2.run())
            .expect("spawn display thread");
        r
    }

    fn run(&self) {
        let cfg = self.cfg.get();
        apply_timezone(&cfg.hardware.display_timezone);
        if cfg.hardware.display_backend == "spidev" {
            self.run_spidev(&cfg);
            return;
        }
        if cfg.hardware.display_full_every > 0 {
            self.telem.add_event(
                "info",
                "display",
                "display_full_every ignored on fb backend: measured full waveform (mode byte 0x01) holds BUSY >4 s but fb_uc8276's wait caps at 3 s, so a full refresh through fb0 always desyncs the panel; use display_backend=spidev for de-ghosting refreshes",
            );
        }
        let path = cfg.hardware.framebuffer.clone();
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                self.telem
                    .add_event("warn", "display", format!("no {path}: {e}"));
                return;
            }
        };
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);

        let mut vi = FbVarScreenInfo::default();
        let mut fi = FbFixScreenInfo::default();
        let have_ioctl = unsafe {
            libc::ioctl(fd, FBIOGET_VSCREENINFO, &mut vi) == 0
                && libc::ioctl(fd, FBIOGET_FSCREENINFO, &mut fi) == 0
        };
        let (xres, yres, bpp, line_len, size, mode) =
            if have_ioctl && fi.smem_len > 0 && fi.smem_len < (64 << 20) {
                (
                    vi.xres as usize,
                    vi.yres as usize,
                    vi.bits_per_pixel as usize,
                    fi.line_length as usize,
                    fi.smem_len as usize,
                    FlushMode::Msync,
                )
            } else {
                // Emulator fallback: regular file, 400x300 @ 1bpp, stride 50.
                let size = file.metadata().map(|m| m.len() as usize).unwrap_or(15001);
                let size = if size >= 15001 { 15001 } else { size };
                self.telem.add_event(
                    "info",
                    "display",
                    "fb ioctls unavailable; assuming 400x300 1bpp (emulator file backend)",
                );
                (400, 300, 1, 50, size, FlushMode::File)
            };
        if size == 0 || xres == 0 || yres == 0 {
            self.telem.add_event("warn", "display", "bad fb geometry");
            return;
        }

        let buf = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if buf == libc::MAP_FAILED {
            self.telem.add_event(
                "warn",
                "display",
                format!("mmap: {}", std::io::Error::last_os_error()),
            );
            return;
        }
        let fb0 = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, size) };
        let mut shadow = vec![0u8; size];

        let maxv: u8 = if bpp >= 8 { 0xFF } else { 0xFF >> (8 - bpp) };
        let (white, black) = if INK_POLARITY_NORMAL {
            (0u8, maxv)
        } else {
            (maxv, 0u8)
        };
        self.telem.add_event(
            "info",
            "display",
            format!(
                "e-ink fb {xres}x{yres} {bpp}bpp, refresh={}",
                match mode {
                    FlushMode::Msync => "msync",
                    FlushMode::File => "file (emulator)",
                }
            ),
        );

        let mut cv = Canvas {
            shadow: &mut shadow,
            xres,
            yres,
            bpp,
            line_len,
            white,
            black,
        };

        // Boot clear. The whole mapping, not just the visible rectangle, so
        // nothing a previous renderer (the other role, the vendor app) left
        // in the buffer survives. Pixels left on an e-ink panel persist until
        // something repaints them, which is why the driver clears the screen
        // it no longer owns.
        //
        // The bridge role does NOT clear by default: there the vendor app
        // draws the panel and its content is wanted. `display_clear_on_start`
        // forces it (e.g. to clean up after a driver run).
        // The byte that fills a whole run of paper pixels (at 1 bpp `white`
        // is a per-pixel value, not a byte pattern).
        let paper_byte = if white != 0 { 0xFFu8 } else { 0x00u8 };
        if cfg.hardware.display_clear_on_start {
            // Two plain paper passes (the pre-flash baseline). Both are
            // same-colour full-frame writes; no black fill: those full-screen
            // inversions are what desynced panel and framebuffer (the fbtft
            // busy wait gives up at 2 s while UC8276 full waveforms run
            // 2–4 s, and the controller ignores commands while busy).
            cv.shadow.fill(paper_byte);
            flush_diff(fb0, cv.shadow, Some(fd), mode);
            // A second pass once the panel has taken the clear: the first
            // update after a role change can land while the controller is
            // still finishing its previous frame.
            std::thread::sleep(Duration::from_millis(1500));
            for b in fb0.iter_mut() {
                *b = paper_byte;
            }
            refresh(fb0, Some(fd), mode);
        } else {
            // Adopt what is on screen: only our own future changes get written.
            cv.shadow.copy_from_slice(fb0);
        }

        let mut last_fp = String::new();
        let mut bl = BacklightTimer::new(
            cfg.hardware.display_brightness,
            cfg.hardware.display_backlight_timeout_secs,
        );
        if !bl.present() {
            self.telem.add_event(
                "info",
                "display",
                "no front-panel backlight on this host; brightness setting ignored",
            );
        }
        loop {
            // Re-read the store: the web UI can toggle the KeepOn row live.
            let hw = self.cfg.get().hardware;
            let ups = hw.display_ups_installed;
            bl.retune(hw.display_brightness, hw.display_backlight_timeout_secs);
            let st = self.telem.current();
            let fp = Self::state_fingerprint(&st, ups);
            if fp != last_fp {
                last_fp = fp;
                self.render(&mut cv, &st, ups, hw.ev_enabled);
                flush_diff(fb0, cv.shadow, Some(fd), mode);
                bl.touch();
            }
            bl.idle_tick(!st.faults.is_empty());
            std::thread::sleep(REFRESH_INTERVAL);
        }
    }

    /// Userspace UC8276 backend (display_backend="spidev"): owns spi3.0 and
    /// the reset/dc/busy GPIOs, renders into a local frame buffer, and hands
    /// every frame to Panel::update, which gates on the BUSY line — the one
    /// guarantee the fb0 path cannot make (see app/src/panel.rs).
    fn run_spidev(&self, cfg: &crate::config::Config) {
        let full_every = cfg.hardware.display_full_every;
        let mut panel = match Panel::open() {
            Ok(p) => p,
            Err(e) => {
                self.telem.add_event(
                    "warn",
                    "display",
                    format!("spidev panel bring-up failed: {e}"),
                );
                return;
            }
        };
        // Experimental options (both default false = legacy stream exactly).
        // `old_plane_init` is only used before the first update; `deep_sleep`
        // is refreshed from live config each loop tick below.
        panel.set_options(crate::panel::PanelOptions {
            deep_sleep: cfg.hardware.display_deep_sleep,
            old_plane_init: cfg.hardware.display_old_plane_init,
        });
        self.telem.add_event(
            "info",
            "display",
            "e-ink spidev 400x300 1bpp (userspace UC8276, busy-gated submissions)",
        );

        // 400x300 @ 1bpp. UC8276 RAM-plane semantics for the 0x13 stream,
        // verified live 2026-11-29: an all-zero frame driven through a full
        // refresh came up a black field — on the controller's plane a
        // CLEARED bit is dark and a SET bit is white (the fb0-era "set bit
        // = dark" note was a desync artifact, see docs/PANEL_UC8276.md).
        let (white, black) = (0x80u8, 0u8);
        let mut frame = vec![0xFFu8; panel::FRAME]; // paper = all bits set

        // First update is always a full one: it runs the re-init sequence
        // and puts a known baseline on the glass. With clear_on_start the
        // baseline is blank paper; without it we adopt by rendering the
        // current state — there is no fb0 to read on this backend, so the
        // panel simply becomes what we draw.
        if cfg.hardware.display_clear_on_start {
            match panel.update(&frame, true) {
                Ok(true) => self
                    .telem
                    .add_event("info", "display", "boot paper clear done"),
                Ok(false) => self.telem.add_event(
                    "warn",
                    "display",
                    "boot paper clear: waveform did not complete",
                ),
                Err(e) => {
                    self.telem
                        .add_event("warn", "display", format!("boot paper clear failed: {e}"))
                }
            }
        }
        let mut last_fp = String::new();
        let mut last_full = Instant::now();
        let mut bl = BacklightTimer::new(
            cfg.hardware.display_brightness,
            cfg.hardware.display_backlight_timeout_secs,
        );
        if !bl.present() {
            self.telem.add_event(
                "info",
                "display",
                "no front-panel backlight on this host; brightness setting ignored",
            );
        }
        loop {
            // Re-read the store: the web UI can toggle the KeepOn row live.
            let hw = self.cfg.get().hardware;
            let ups = hw.display_ups_installed;
            panel.set_deep_sleep(hw.display_deep_sleep);
            bl.retune(hw.display_brightness, hw.display_backlight_timeout_secs);
            let st = self.telem.current();
            let fp = Self::state_fingerprint(&st, ups);
            if fp != last_fp {
                last_fp = fp.clone();
                {
                    let mut cv = Canvas {
                        shadow: &mut frame,
                        xres: panel::XRES,
                        yres: panel::YRES,
                        bpp: 1,
                        line_len: panel::STRIDE,
                        white,
                        black,
                    };
                    self.render(&mut cv, &st, ups, hw.ev_enabled);
                }
                let full = full_every > 0 && last_full.elapsed() >= Duration::from_secs(full_every);
                bl.touch();
                match panel.update(&frame, full) {
                    Ok(true) => {
                        if full {
                            last_full = Instant::now();
                        }
                    }
                    Ok(false) => {
                        // Waveform did not complete: panel state is uncertain.
                        // Force a resubmit of the same frame next cycle.
                        self.telem.add_event(
                            "warn",
                            "display",
                            "panel waveform did not complete (busy)",
                        );
                        last_fp.clear();
                    }
                    Err(e) => {
                        self.telem.add_event(
                            "warn",
                            "display",
                            format!("panel update failed: {e}"),
                        );
                        last_fp.clear();
                    }
                }
            }
            bl.idle_tick(!st.faults.is_empty());
            std::thread::sleep(REFRESH_INTERVAL);
        }
    }

    /// Redraw trigger. KeepOn is excluded when no backup circuits are
    /// installed (its raw register carries ~1 W standby noise that would
    /// otherwise refresh the panel constantly).
    fn state_fingerprint(st: &crate::telemetry::State, ups: bool) -> String {
        let grid = st.grid.net_w + crate::telemetry::display_car_w(st);
        format!(
            "{:.0}|{:.0}|{:.0}|{:.0}|{:.0}|{:.0}|{}|{}|{}",
            st.battery.soc_percent,
            st.battery.power_w,
            grid,
            st.pv.power_w,
            if ups { st.keepon_w } else { 0.0 },
            st.vehicle_w,
            !st.faults.is_empty(),
            st.inverters.len(),
            st.updated_at / 60 // minute granularity for the clock
        )
    }

    fn render(&self, cv: &mut Canvas, st: &crate::telemetry::State, ups: bool, ev: bool) {
        // Full-frame repaint: e-ink keeps whatever is not rewritten, so every
        // element is drawn each time and the canvas is cleared first.
        for y in 0..cv.yres as i32 {
            for x in 0..cv.xres as i32 {
                cv.set_ink(x, y, false);
            }
        }
        let w = cv.xres as i32;
        let h = cv.yres as i32;
        let m = 26; // margin: the first ~24 px of the panel are not addressable
                    // The panel speaks the same units as the web page: one setting
                    // (web.flow_unit) for W, A and €/h (or kr/h).
        let flow = FlowUnit::new(&self.cfg, st);

        // Charge/discharge and import/export directions are shown as filled
        // arrows because fmt_power renders magnitudes only. Convention:
        // up = energy leaves the house (battery charging, grid selling),
        // down = energy enters the house (battery discharging, grid import);
        // below the deadband the row carries no arrow.
        let batt_dir = arrow_dir(st.battery.power_w);
        // Shown grid includes a front-of-meter wallbox's draw, as on the
        // Overview (see live_api), so the panel reads the same either way.
        let grid = st.grid.net_w + crate::telemetry::display_car_w(st);
        let grid_dir = arrow_dir(-grid);

        // Centre: state of charge, large, with the pack glyph under it.
        let pct = format!("{:.0}", st.battery.soc_percent);
        // Digits advance 16 px at scale 2 (8 px cell x2); the sign is drawn at
        // scale 1 and needs a small gap, so the two are laid out together and
        // the group is centred rather than each part separately.
        let pct_w = pct.len() as i32 * 16;
        let sign_gap = 4;
        let sign_w = 7; // the % glyph spans columns 0..6 at scale 1
        let group_w = pct_w + sign_gap + sign_w;
        let cx = (w - group_w) / 2;
        let cy = h / 2 - 34;
        cv.text(cx, cy, &pct, true, true);
        cv.text(cx + pct_w + sign_gap, cy + 10, "%", true, false);
        // The pack glyph normally sits alone, centred; with a flow direction
        // it is re-centred as a glyph+arrow pair next to it.
        if batt_dir != 0 {
            let gx = (w - 47) / 2; // glyph 25 px + gap 6 + arrow 16 px
            cv.battery_glyph(gx, h / 2 + 16, st.battery.soc_percent);
            cv.arrow(gx + 31, h / 2 + 13, batt_dir > 0);
        } else {
            cv.battery_glyph((w - 22) / 2, h / 2 + 16, st.battery.soc_percent);
        }

        // Left column: production side.
        let rows = [
            ("Solar", st.pv.power_w, 0i8),
            ("Grid", grid, grid_dir),
            ("Battery", st.battery.power_w, batt_dir),
        ];
        let mut y = h / 4;
        for (label, watts, dir) in rows {
            let txt = if label == "Grid" {
                flow.fmt_phase(watts, crate::telemetry::grid_phase_amps(st, grid))
            } else {
                flow.fmt(watts)
            };
            if dir != 0 {
                cv.arrow(m, y, dir > 0);
                cv.text(m + 22, y, &txt, true, true);
            } else {
                cv.text(m, y, &txt, true, true);
            }
            cv.text(m, y + 20, label, true, false);
            y += 64;
        }

        // Right column: consumption side. KeepOn is the summed inverter
        // line/backup output (register 0x0FBF, vendor "KeepOn" channel);
        // with no backup circuits installed (hardware.display_ups_installed,
        // web-UI toggle) the raw ~1 W/inverter standby noise is noise and
        // the row is hidden — KeepOn then counts as 0 in the balance.
        // Vehicle is EV-gun load (0: no gun answers on this unit);
        // Addition is the balance residual (telemetry::addition_w).
        let k = if ups { st.keepon_w } else { 0.0 };
        // Vehicle row only when an EV charger is configured; with no charger
        // the `vehicle_w` sink is always 0 and the row would be noise.
        let veh = if ev { st.vehicle_w } else { 0.0 };
        let addition = st.pv.power_w + grid - st.battery.power_w - veh - k;
        let mut right = Vec::new();
        if ev {
            right.push(("Vehicle", veh));
        }
        if ups {
            right.push(("KeepOn", st.keepon_w));
        }
        right.push(("Addition", addition));
        let mut y = h / 4;
        for (label, watts) in right {
            let txt = match label {
                "Vehicle" => flow.fmt_vehicle(st),
                "Addition" => flow.fmt_phase(
                    watts,
                    crate::telemetry::house_phase_amps(st, flow.ev_phases),
                ),
                _ => flow.fmt(watts),
            };
            let tw = txt.chars().count() as i32 * 16; // 8 px cell at scale 2; € is one char, three bytes
            cv.text(w - m - tw, y, &txt, true, true);
            let lw = label.len() as i32 * 8; // one 8 px cell per scale-1 char
            cv.text(w - m - lw, y + 20, label, true, false);
            y += 64;
        }

        // Top: connectivity / fault strip, and the clock bottom-left, as on
        // the vendor panel where the status row sits above the centre block.
        let status = if st.faults.is_empty() {
            "OK"
        } else {
            st.faults[0].as_str()
        };
        let sw = status.len() as i32 * 8;
        cv.text((w - sw) / 2, 6, status, true, false);

        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = st.updated_at as libc::time_t;
        unsafe { libc::localtime_r(&t, &mut tm) };
        cv.text(
            m,
            h - 16,
            &format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
            true,
            false,
        );
    }
}

/// Panel clock timezone: an IANA name ("Europe/Berlin"); "UTC" is the
/// default and leaves the process timezone untouched. Setting TZ once in
/// this process is deliberate — log timestamps in local time too.
pub fn apply_timezone(tz: &str) {
    if tz == "UTC" {
        return;
    }
    if let Ok(c) = std::ffi::CString::new(tz) {
        extern "C" {
            fn tzset();
        }
        unsafe {
            // localtime_r specifically does NOT refresh the timezone
            // cache; tzset() does (absent from the libc crate, so declared).
            libc::setenv(c"TZ".as_ptr() as *const libc::c_char, c.as_ptr(), 1);
            tzset();
        }
    }
}

/// Under 1 kW reads better in watts: "264 W", "1.1 kW".
fn fmt_power(w: f64) -> String {
    let a = w.abs();
    if a < 1000.0 {
        format!("{a:.0} W")
    } else {
        format!("{:.1} kW", a / 1000.0)
    }
}

/// The panel's flow figures follow the web setting `web.flow_unit`: watts
/// (default), amps at 230 V, or cost per hour at the current price in the
/// shown currency — one setting for panel and browser. Magnitudes only;
/// the direction arrows are untouched. A cost unit without a known price
/// reads as watts, as does anything unrecognised.
#[derive(Clone)]
struct FlowUnit {
    kind: String,
    price: Option<(f64, String)>, // per kWh in the shown currency, and that currency
    ev_phases: u32,
}

impl FlowUnit {
    fn new(cfg_store: &ConfigStore, st: &crate::telemetry::State) -> FlowUnit {
        let cfg = cfg_store.get();
        let kind = match cfg.web.flow_unit.as_str() {
            "ampere" => "ampere",
            "cost" => "cost",
            _ => "watt",
        }
        .to_string();
        let price = if kind == "cost" {
            shown_price(&cfg, cfg_store, st)
        } else {
            None
        };
        FlowUnit {
            kind,
            price,
            ev_phases: cfg.hardware.ev_phases.max(1),
        }
    }

    /// 3-phase AC flows (solar, battery, keep-on) without a per-phase meter
    /// reading: per-phase current is W / (230 V x 3 phases), never W / 230 V
    /// (which reads as 3x the real current on a 3-phase system).
    fn fmt(&self, w: f64) -> String {
        self.fmt_phase(w, None)
    }

    fn fmt_phase(&self, w: f64, amps: Option<f64>) -> String {
        let a = w.abs();
        match self.kind.as_str() {
            "ampere" => {
                let a = amps.unwrap_or(a / (230.0 * 3.0));
                format!("{} A", trim_num(a, 10.0))
            }
            "cost" => match &self.price {
                Some((p, cur)) => format!("{}{}", trim_num(a / 1000.0 * p, 100.0), cost_unit(cur)),
                None => fmt_power(w),
            },
            _ => fmt_power(w),
        }
    }

    /// Vehicle current is per phase (like the EV settings card and the car's
    /// own display), not 3-phase watts divided by 230 V.
    fn fmt_vehicle(&self, st: &crate::telemetry::State) -> String {
        if self.kind == "ampere" {
            if let Some(a) = crate::telemetry::vehicle_amps(st, self.ev_phases) {
                return format!("{} A", trim_num(a, 10.0));
            }
        }
        self.fmt(st.vehicle_w)
    }
}

/// The current slot's price for the panel: quarter-hour slot covering the
/// latest state, else the newest known slot, converted to the shown
/// currency at Nord Pool's day rate. Values are market-currency units
/// until a rate is known — then read in the market currency, like the
/// page does — and no price at all means None, which reads as watts.
fn shown_price(
    cfg: &Config,
    cfg_store: &ConfigStore,
    st: &crate::telemetry::State,
) -> Option<(f64, String)> {
    let now = st.updated_at;
    let slot = st
        .prices
        .next_slots
        .iter()
        .find(|s| s.start <= now && now < s.start + 900)
        .or_else(|| st.prices.next_slots.last())?;
    let shown = cfg.prices.shown_currency().to_string();
    let mut value = slot.eur_kwh;
    if shown != cfg.prices.currency {
        let dir = if cfg.paths.state_dir.is_empty() {
            cfg_store.dir()
        } else {
            std::path::PathBuf::from(&cfg.paths.state_dir)
        };
        let date = crate::timectl::date_string(now as i64, cfg.prices.tz_offset_now());
        let rates = crate::prices::day_rates(
            &dir,
            &cfg.prices.area,
            &shown,
            std::slice::from_ref(&date),
            crate::prices::fetch_url,
        );
        value *= *rates.get(&date)?;
    }
    Some((value, shown))
}

/// Big magnitudes read whole, smaller ones with two decimals and trailing
/// zeros dropped: "10 A", "2.61 A", "0.2€/h".
fn trim_num(mag: f64, whole_from: f64) -> String {
    if mag >= whole_from {
        format!("{mag:.0}")
    } else {
        format!("{mag:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn cost_unit(currency: &str) -> String {
    match currency {
        "EUR" => "€/h".into(),
        "SEK" | "DKK" | "NOK" => "kr/h".into(),
        c => format!("{c}/h"),
    }
}

/// Standby/rounding noise must not flicker the direction arrows.
const FLOW_DEADBAND_W: f64 = 50.0;

/// Direction arrow for a signed power already normalised to "positive =
/// energy leaves the house" (battery power_w as-is: + is charge; grid
/// net_w negated: − is selling). 1 = up, −1 = down, 0 = no arrow.
fn arrow_dir(w: f64) -> i8 {
    if w > FLOW_DEADBAND_W {
        1
    } else if w < -FLOW_DEADBAND_W {
        -1
    } else {
        0
    }
}

/// Writes only changed shadow bytes to the panel and, on a live fb char
/// device, asks the kernel to push them to the controller with
/// msync(MS_SYNC) — the same thing the vendor app's framebuffer Sync does
/// (see `refresh`). Returns whether anything changed.
fn flush_diff(
    fb0: &mut [u8],
    shadow: &[u8],
    fd: Option<std::os::unix::io::RawFd>,
    mode: FlushMode,
) -> bool {
    let mut dirty = false;
    let n = shadow.len().min(fb0.len());
    for i in 0..n {
        if shadow[i] != fb0[i] {
            fb0[i] = shadow[i];
            dirty = true;
        }
    }
    if dirty {
        refresh(fb0, fd, mode);
    }
    dirty
}

/// Trigger the panel update for an mmapped framebuffer.
///
/// RE evidence (app.bin internal/display/abi):
///   renderer.flushFrame  = writeScreenData + sync
///   renderer.sync        calls *(fwbuf+0x1c)+0x14 == mappedFramebuffer.Sync
///   mappedFramebuffer.Sync = os.(*File).Sync   (i.e. fsync, no ioctl)
/// On the live /dev/fb0 char device that fsync reaches the e-ink driver's
/// fb_ops fsync hook (if present), which schedules the deferred screen
/// update; msync on the shared mapping is the equivalent from our side. A
/// regular-file backend (emulator) just keeps the written bytes.
fn refresh(fb0: &[u8], fd: Option<std::os::unix::io::RawFd>, mode: FlushMode) {
    match mode {
        FlushMode::Msync => unsafe {
            // One submission per frame, the vendor's trigger verbatim: fsync
            // of the fb fd. Do NOT add msync on top — each fsync/msync reaches
            // the driver's update hook, and each update is a full waveform;
            // two submissions per repaint double the busy-window collisions.
            // The mmap is MAP_SHARED onto the driver's own buffer; writes are
            // visible to the kernel without a sync of the mapping.
            let _ = fb0;
            if let Some(fd) = fd {
                let _ = libc::fsync(fd);
            }
        },
        FlushMode::File => {
            // No controller behind a regular file; keep the fd argument for
            // API symmetry with the char-device path.
            let _ = fd;
        }
    }
}

struct Canvas<'a> {
    shadow: &'a mut [u8],
    xres: usize,
    yres: usize,
    bpp: usize,
    line_len: usize,
    white: u8,
    black: u8,
}

impl<'a> Canvas<'a> {
    fn set_ink(&mut self, x: i32, y: i32, ink: bool) {
        if x < 0 || y < 0 || x >= self.xres as i32 || y >= self.yres as i32 {
            return;
        }
        let bpp = self.bpp.min(8);
        let bit = x as usize * bpp;
        let o = y as usize * self.line_len + bit / 8;
        if o >= self.shadow.len() {
            return;
        }
        let val = if ink { self.black } else { self.white };
        match bpp {
            1 => {
                // Honour the panel polarity: which bit means ink comes from
                // `white`/`black`, not from a hard assumption. On this panel
                // ink is the set bit (standard polarity, see
                // INK_POLARITY_NORMAL); clearing it for ink produced dark
                // text on a dark field once the desync was understood.
                let mask = 0x80u8 >> (bit % 8);
                if val != 0 {
                    self.shadow[o] |= mask;
                } else {
                    self.shadow[o] &= !mask;
                }
            }
            8 => self.shadow[o] = val,
            _ => {
                let shift = 8 - bpp - (bit % 8);
                let mask = ((1u16 << bpp) - 1) as u8;
                self.shadow[o] = (self.shadow[o] & !(mask << shift)) | ((val & mask) << shift);
            }
        }
    }

    fn text(&mut self, x: i32, y: i32, s: &str, _ink: bool, big: bool) {
        let scale = if big { 2 } else { 1 };
        let mut cx = x;
        let mut cy = y;
        for ch in s.chars() {
            if ch == '\n' {
                cy += 9 * scale;
                cx = x;
                continue;
            }
            let g = font::glyph(ch);
            for (row, &bits) in g.iter().enumerate() {
                for col in 0..8 {
                    let on = bits & (1 << (7 - col)) != 0;
                    for sy in 0..scale {
                        for sx in 0..scale {
                            // Every pixel of the cell is written, set or not:
                            // a scaled glyph must clear its own background,
                            // otherwise the gaps between strokes keep whatever
                            // was underneath and the character reads as a blob.
                            self.set_ink(cx + col * scale + sx, cy + row as i32 * scale + sy, on);
                        }
                    }
                }
            }
            // Advance a full cell. Glyphs occupy columns 0..6 with column 7
            // as the inter-character gap; the old 6 px pitch made the next
            // character's cell clear the previous glyph's rightmost columns,
            // cutting 1-2 px off capitals' right edges.
            cx += 8 * scale;
        }
    }

    /// Filled 16x16 flow arrow at (x,y): pointy head (rows 0..5 widening to
    /// 12 px) over a 4 px shaft. `up` selects the direction by mirroring the
    /// row order; the canvas is cleared per frame, so the arrow only inks.
    fn arrow(&mut self, x: i32, y: i32, up: bool) {
        for row in 0..16i32 {
            let (lo, hi) = if row < 6 { (7 - row, 8 + row) } else { (7, 10) };
            let r = if up { row } else { 15 - row };
            for c in lo..=hi {
                self.set_ink(x + c, y + r, true);
            }
        }
    }

    /// Battery outline with fill level at (x,y), 24x10 logical pixels.
    fn battery_glyph(&mut self, x: i32, y: i32, pct: f64) {
        let w = 22;
        let h = 10;
        for i in 0..w {
            self.set_ink(x + i, y, true);
            self.set_ink(x + i, y + h, true);
        }
        for j in 0..=h {
            self.set_ink(x, y + j, true);
            self.set_ink(x + w, y + j, true);
        }
        for j in (2..h - 1).step_by(2) {
            self.set_ink(x + w + 1, y + j, true);
            self.set_ink(x + w + 2, y + j, true);
        }
        let fill = ((w - 2) as f64 * pct.clamp(0.0, 100.0) / 100.0) as i32;
        for i in 1..=fill {
            for j in 1..h {
                self.set_ink(x + i, y + j, true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_flow_figures_follow_the_web_unit() {
        let watt = FlowUnit {
            kind: "watt".into(),
            price: None,
            ev_phases: 3,
        };
        assert_eq!(watt.fmt(264.0), "264 W");
        let amp = FlowUnit {
            kind: "ampere".into(),
            price: None,
            ev_phases: 3,
        };
        assert_eq!(amp.fmt(600.0), "0.87 A"); // 3-phase AC fallback: 600 W / 690 V
        assert_eq!(amp.fmt(-2300.0), "3.33 A"); // magnitudes; the arrow says which way
        let cost = FlowUnit {
            kind: "cost".into(),
            price: Some((1.45, "SEK".into())),
            ev_phases: 3,
        };
        assert_eq!(cost.fmt(1000.0), "1.45kr/h");
        let eur = FlowUnit {
            kind: "cost".into(),
            price: Some((0.2, "EUR".into())),
            ev_phases: 3,
        };
        assert_eq!(eur.fmt(1000.0), "0.2€/h");
        // Cost without prices falls back to watts; anything unknown too.
        let blind = FlowUnit {
            kind: "cost".into(),
            price: None,
            ev_phases: 3,
        };
        assert_eq!(blind.fmt(264.0), "264 W");
        let odd = FlowUnit {
            kind: "furlongs".into(),
            price: None,
            ev_phases: 3,
        };
        assert_eq!(odd.fmt(264.0), "264 W");
    }

    #[test]
    fn vehicle_ampere_readout_is_per_phase() {
        let amp = FlowUnit {
            kind: "ampere".into(),
            price: None,
            ev_phases: 3,
        };
        let mut st = crate::telemetry::State {
            vehicle_w: 4070.0,
            ..Default::default()
        };
        // Built-in gun (3-phase default) without per-phase readings: 4070 W
        // is 5.9 A per phase, not 4070 / 230 = 17.7 A.
        assert_eq!(amp.fmt_vehicle(&st), "5.9 A");
        // A single-phase built-in gun keeps its full per-phase current.
        let one_phase_gun = FlowUnit {
            ev_phases: 1,
            ..amp.clone()
        };
        assert_eq!(one_phase_gun.fmt_vehicle(&st), "18 A");
        // OCPP wallbox with measured per-phase currents wins over watts.
        st.ocpp_ev.charging = true;
        st.ocpp_ev.power_w = 4070.0;
        st.ocpp_ev.phases = 3;
        st.ocpp_ev.phase_a = [Some(9.5), Some(9.4), Some(9.2)];
        assert_eq!(amp.fmt_vehicle(&st), "9.5 A");
        // OCPP single-phase car before phase currents arrive: 1380 W = 6 A.
        st.ocpp_ev.phase_a = [None, None, None];
        st.ocpp_ev.phases = 1;
        st.ocpp_ev.power_w = 1380.0;
        st.vehicle_w = 1380.0;
        assert_eq!(amp.fmt_vehicle(&st), "6 A");
        // Watts unit is untouched.
        let watt = FlowUnit {
            kind: "watt".into(),
            price: None,
            ev_phases: 3,
        };
        assert_eq!(watt.fmt_vehicle(&st), "1.4 kW");
    }

    #[test]
    fn grid_and_house_ampere_readouts_use_busiest_phase() {
        let amp = FlowUnit {
            kind: "ampere".into(),
            price: None,
            ev_phases: 3,
        };
        // Front-of-meter wallbox: meter sees 2.08/1.21/1.48 A of house load,
        // wallbox adds 9.4/9.6/9.5 A on L1/L2/L3. The 16 A fuse feels 11.48 A
        // on L1 (not 7203 W / 230 V = 31 A), and the house itself is 2.08 A.
        let mut st = crate::telemetry::State {
            vehicle_w: 6560.0,
            ..Default::default()
        };
        st.meter.available = true;
        st.meter.current_a = [2.08, 1.21, 1.48];
        st.meter.power_w = [329, 141, 173];
        st.grid.net_w = 643.0;
        st.ocpp_ev.enabled = true;
        st.ocpp_ev.unmetered = true;
        st.ocpp_ev.charging = true;
        st.ocpp_ev.phases = 3;
        st.ocpp_ev.power_w = 6560.0;
        st.ocpp_ev.phase_a = [Some(9.4), Some(9.6), Some(9.5)];
        let grid = st.grid.net_w + crate::telemetry::display_car_w(&st);
        assert_eq!(
            amp.fmt_phase(grid, crate::telemetry::grid_phase_amps(&st, grid)),
            "11 A"
        );
        let house = grid - st.vehicle_w;
        assert_eq!(
            amp.fmt_phase(
                house,
                crate::telemetry::house_phase_amps(&st, amp.ev_phases)
            ),
            "2.08 A"
        );

        // Behind the meter: the meter sees the sum, and the house is the
        // sum minus the car's per-phase draw.
        st.ocpp_ev.unmetered = false;
        st.meter.current_a = [11.48, 10.81, 10.98];
        let grid = st.grid.net_w + crate::telemetry::display_car_w(&st);
        assert_eq!(
            amp.fmt_phase(grid, crate::telemetry::grid_phase_amps(&st, grid)),
            "11 A"
        );
        assert_eq!(
            amp.fmt_phase(
                643.0,
                crate::telemetry::house_phase_amps(&st, amp.ev_phases)
            ),
            "2.08 A"
        );
    }

    #[test]
    fn slash_and_euro_have_glyphs() {
        assert_ne!(font::glyph('/'), font::glyph('?')); // not the hollow box
        assert_ne!(font::glyph('€'), font::glyph('?'));
    }

    #[test]
    fn ink_honours_the_1bpp_panel_polarity() {
        // On the live panel ink is the SET bit (standard polarity: set bit =
        // dark, verified by dumping fb0 to a PNG and comparing with the
        // panel). Paper clears the bit.
        let mut buf = vec![0xFFu8; 50];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 400,
            yres: 1,
            bpp: 1,
            line_len: 50,
            white: 0,
            black: 0xFF >> 7,
        };
        cv.set_ink(0, 0, true); // ink
        assert_ne!(cv.shadow[0] & 0x80, 0, "ink must set the bit on this panel");
        cv.set_ink(1, 0, false); // paper
        assert_eq!(
            cv.shadow[0] & 0x40,
            0,
            "paper must clear the bit on this panel"
        );
    }

    #[test]
    fn canvas_1bpp() {
        let mut buf = vec![0u8; 50 * 4];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 400,
            yres: 4,
            bpp: 1,
            line_len: 50,
            white: 0,
            black: 0xFF,
        };
        cv.set_ink(0, 0, true);
        assert_eq!(cv.shadow[0], 0x80);
        cv.set_ink(7, 0, true);
        assert_eq!(cv.shadow[0], 0x81);
        cv.set_ink(8, 0, true);
        assert_eq!(cv.shadow[1], 0x80);
        cv.set_ink(0, 1, true);
        assert_eq!(cv.shadow[50], 0x80);
        // out of bounds: no panic
        cv.set_ink(-1, -1, true);
        cv.set_ink(400, 0, true);
    }

    #[test]
    fn a_boot_clear_repaints_the_whole_buffer() {
        // The leftover-pixels bug: a previous renderer's content outside the
        // visible rectangle must not survive the clear.
        let mut fb = vec![0xFFu8; 15001];
        let white = 0u8;
        let shadow = vec![white; 15001];
        assert!(flush_diff(&mut fb, &shadow, None, FlushMode::File));
        assert!(
            fb.iter().all(|b| *b == white),
            "stale bytes survived the clear"
        );
    }

    #[test]
    fn flush_diff_copies_only_changes() {
        let mut fb = vec![0u8; 8];
        let shadow = vec![1u8, 0, 2, 0, 0, 5, 0, 0];
        // File backend: no controller, no fd.
        let dirty = flush_diff(&mut fb, &shadow, None, FlushMode::File);
        assert!(dirty);
        assert_eq!(fb, shadow);
        // Second flush with identical content is a no-op.
        assert!(!flush_diff(&mut fb, &shadow, None, FlushMode::File));
    }

    #[test]
    fn flush_diff_handles_short_shadow() {
        let mut fb = vec![0u8; 4];
        let shadow = vec![7u8, 7];
        assert!(flush_diff(&mut fb, &shadow, None, FlushMode::File));
        assert_eq!(fb, vec![7, 7, 0, 0]);
    }

    #[test]
    fn arrow_dir_signs_and_deadband() {
        // Battery: + is charge (energy leaves the house) → up.
        assert_eq!(arrow_dir(1221.0), 1);
        assert_eq!(arrow_dir(-800.0), -1);
        assert_eq!(arrow_dir(30.0), 0);
        // Grid: net_w + is import, so render() passes −net_w: selling
        // (net_w −2000) must give the up arrow, import the down one.
        assert_eq!(arrow_dir(-(-2000.0)), 1);
        assert_eq!(arrow_dir(-(2000.0)), -1);
        assert_eq!(arrow_dir(-(40.0)), 0);
    }

    #[test]
    fn arrow_points_both_ways() {
        // Row 5 of an up arrow is head (cols 2..13); for a down arrow that
        // row is the 4 px shaft (cols 7..10), so col 2 discriminates.
        let mut buf = vec![0u8; 32];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 16,
            yres: 16,
            bpp: 1,
            line_len: 2,
            white: 0,
            black: 0xFF,
        };
        cv.arrow(0, 0, true);
        assert_ne!(
            cv.shadow[5 * 2] & 0x20,
            0,
            "up arrow head must reach col 2 at row 5"
        );
        assert_eq!(
            cv.shadow[10 * 2] & 0x20,
            0,
            "up arrow must not widen at row 10"
        );
        let mut buf = vec![0u8; 32];
        let mut cv = Canvas {
            shadow: &mut buf,
            xres: 16,
            yres: 16,
            bpp: 1,
            line_len: 2,
            white: 0,
            black: 0xFF,
        };
        cv.arrow(0, 0, false);
        assert_eq!(
            cv.shadow[5 * 2] & 0x20,
            0,
            "down arrow must not widen at row 5"
        );
        assert_ne!(
            cv.shadow[10 * 2] & 0x20,
            0,
            "down arrow head must reach col 2 at row 10"
        );
    }
}
