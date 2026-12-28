// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Userspace driver for the 400x300 1-bpp e-ink panel (Pervasive Displays
// SE0420NQN23, driver IC UC8276) on spi3.0.
//
// Why this exists instead of /dev/fb0: the built-in vendor fbtft variant
// (fb_uc8276, kernel 5.4.70, source now published by Emaldo under GPL-2.0+ in
// drivers/staging/fbtft/fb_uc8276.c — cross-checked in docs/PANEL_UC8276.md)
// submits its update and then checks the BUSY line with integer-second
// resolution: `while (gpiod_get_value_cansleep(rd) == 0)` with timeout
// `(after.tv_sec - before.tv_sec) > 2` using ktime_get_coarse_real_ts64 (so
// ~2.0-3.0 s elapsed, ~2.7 s typical; log text says ">2s"), and it never waits
// for BUSY to assert LOW first. A full-class waveform takes ~4.5 s, so the
// kernel path gives up mid-waveform and a following update lands while the
// controller is still busy (BUSY LOW) and is dropped → desync (black bars).
// Its write_vmem also streams `vmem8 + 1` for 15000 bytes (`fb[1..=15000]`),
// skipping byte 0 and shifting the picture 8 px. This backend sends all
// 15000 bytes from frame[0].
//
// This backend talks to the same pins via spidev + sysfs GPIO and does what
// the panel actually requires:
//   - never submit while BUSY is asserted,
//   - after activation, wait for BUSY to assert AND release (waveform done),
//   - diff updates use the vendor's lut_DU3 waveform LUT set (mode 0x00 in
//     vendor write_vmem; exact 42-byte array data matches source 5/5, and
//     the 56-byte per-register wire payloads reproduce the vendor's exact
//     overread writes — see write_luts),
//   - an intentional full refresh does HW reset + the vendor's 9 init
//     commands + full frame + lut_DU LUT set (vendor mode 0x01) + activation
//     (our combined recovery stream; vendor fb[0]==0x20 itself only sends
//     reset+init and returns, and fb[0]==0xFF is deep sleep 0x07 0xA5).
//
// Command stream per update (matches the working vendor update stream):
//   diff: 0x13 <frame bytes> ; LUT0..4 (regs 0x20,0x21,0x24,0x22,0x23) ;
//         0x17 0xA5           (update trigger)
//   full: HW reset pulse; 0x00,0x01,0x06,0x60,0x82,0x30,0x50,0xE3,0x61
//         (panel init, 400x300); 0x13 <frame>; LUT set "full"; 0x17 0xA5
// BUSY is gpio-31 (the DT `rd` line; DT flag 0 = GPIO_ACTIVE_HIGH, and
// gpiod_get_value reads raw level since flag is active-high): raw LOW while
// busy, raw HIGH when idle — confirmed from vendor source and live polling.
// /run/screen_state ('0' ok / '1' busy failure) is maintained for the
// vendor app, which reads it to decide whether a refresh succeeded.

use std::fs::{self, OpenOptions};
use std::io;
use std::time::{Duration, Instant};

pub const XRES: usize = 400;
pub const YRES: usize = 300;
pub const STRIDE: usize = 50; // bytes per row at 1 bpp
pub const FRAME: usize = STRIDE * YRES; // 15000 bytes

// Pin numbers from hp5000.dts (uc_8276@0 on &ecspi4 = spi@2014000 = spi3.0):
// reset-gpios <&gpio1 30 GPIO_ACTIVE_HIGH> = gpio-30,
// dc-gpios    <&gpio2 14 GPIO_ACTIVE_HIGH> = gpio-46 (32+14),
// rd-gpios    <&gpio1 31 GPIO_ACTIVE_HIGH> = gpio-31.
// GPIO_ACTIVE_HIGH in dt-bindings/gpio/gpio.h is literally 0 (hence flag 0).
const GPIO_RESET: u32 = 30;
const GPIO_DC: u32 = 46;
const GPIO_BUSY: u32 = 31; // raw LOW = controller busy, raw HIGH = idle

const SPIDEV_PATH: &str = "/dev/spidev3.0";
// The DT line setup: SPI mode 0, spi-max-frequency 10 MHz (0x989680).
// Write chunking size: stock GPL spidev.c has bufsiz=4096 (verified live via
// /sys/module/spidev/parameters/bufsiz = 4096 and /proc/cmdline without a
// spidev.bufsiz override), so 4096-byte writes also fit. Chunking at 420 is
// kept because it is live-verified on this panel and DC is a sideband GPIO
// (CS gaps between chunks do not change how UC8276 reads command/data bits).
const SPIDEV_MAX_WRITE: usize = 420;

// LUT command bytes and deep-sleep command from fb_uc8276.c / UC8276.
const CMD_OLD_PLANE: u8 = 0x10; // DTM1 (old image plane in U-Boot clean)
const CMD_SLEEP: u8 = 0x07; // vendor epd_sleep() sends 0x07 + 0xA5
const CMD_NEW_PLANE: u8 = 0x13; // DTM2
const CMD_DISPLAY: u8 = 0x17; // vendor EPD_refresh sends 0x17 + 0xA5

// One LUT register payload on the wire = 56 bytes (0x38), as the vendor
// kernel's lut_*() functions send for every register (see write_luts).
const LUT_LEN: usize = 56;

const LUT_DIFF: [[u8; LUT_LEN]; 5] = [
    [
        0x01, 0x16, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x16, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x16, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x16, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x96, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x96, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x56, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x0f, 0x0f, 0x0f, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

const LUT_FULL: [[u8; LUT_LEN]; 5] = [
    [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x14, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x54, 0x42, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x54, 0x42, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x94, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x94, 0x82, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x54, 0x42, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x14, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

// Panel re-init sequence, exactly as captured from the vendor driver's
// recovery path (its fb[0]==0x20 mode): (register, args).
const INIT_SEQ: &[(u8, &[u8])] = &[
    (0x00, &[0x3F, 0xCA]),
    (0x01, &[0x03, 0x10, 0x3F, 0x3F, 0x03]),
    (0x06, &[0xE7, 0xE7, 0x3D]),
    (0x60, &[0x22]),
    (0x82, &[0x00]),
    (0x30, &[0x09]),
    (0x50, &[0x17]),
    (0xE3, &[0x88]),
    (0x61, &[0x01, 0x90, 0x01, 0x2C]), // resolution 400 x 300
];

/// Optional experimental panel behaviours. ALL default to false so the
/// default update sequence is byte-for-byte the live-proven one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelOptions {
    /// Put the controller into UC8276 deep sleep (`0x07 0xA5`) after each
    /// successfully completed update. The next update then wakes it with a
    /// hardware reset + init sequence and runs a full-class refresh.
    /// Off by default: deep-sleep wake behaviour on SE0420NQN23 glass must
    /// be verified live before relying on it.
    pub deep_sleep: bool,
    /// Write an all-white (`0xFF`) old-image plane via `0x10` once after
    /// panel bring-up reset/init, before the first new-plane stream (the
    /// way U-Boot's `PIC_display_clean` initializes both `0x10` and `0x13`).
    /// Helps align the controller's internal old-image baseline if U-Boot
    /// logo data is still in old-plane RAM. Off by default pending live test.
    pub old_plane_init: bool,
}

/// Pure decision for one `update()` submission, separated from hardware I/O
/// so state transitions and default-equivalence can be unit-tested on a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdatePlan {
    /// Wake from deep sleep: one reset+init pass, then full-class LUTs.
    pub wake: bool,
    /// Existing busy-at-submission recovery path (reset+init, forces full).
    pub recover: bool,
    /// The legacy `if full` reset+init block (runs on explicit full or on
    /// recovery, exactly as before when `wake` is false).
    pub full_reset: bool,
    /// Write the white `0x10` old plane before streaming `0x13`.
    pub old_plane_clear: bool,
    /// Use `LUT_FULL` when true, `LUT_DIFF` when false.
    pub full_lut: bool,
    /// Call deep sleep after `wait_complete` returns `Ok(true)`.
    pub sleep_after: bool,
}

pub fn plan_update(
    full_req: bool,
    idle_now: bool,
    was_asleep: bool,
    old_plane_done: bool,
    opts: PanelOptions,
) -> UpdatePlan {
    // Default options + was_asleep=false reproduce the legacy flow exactly:
    //   recover = !idle_now ; full_eff = full_req || recover
    //   full_reset = full_eff (since recover forces full) and recover's own
    //   reset+init still runs as well, matching the original two blocks.
    let wake = was_asleep;
    let recover = !idle_now && !wake;
    let full_lut = full_req || recover || wake;
    let full_reset = if wake { false } else { full_lut };
    UpdatePlan {
        wake,
        recover,
        full_reset,
        old_plane_clear: opts.old_plane_init && !old_plane_done,
        full_lut,
        sleep_after: opts.deep_sleep,
    }
}

/// Owns the panel: SPI device + three GPIOs. All operations serialize on
/// the caller's thread (display thread only), BUSY handling included.
pub struct Panel {
    spi: std::fs::File,
    opts: PanelOptions,
    asleep: bool,
    old_plane_done: bool,
}

fn step(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn gpio_export(n: u32) -> io::Result<()> {
    match fs::write("/sys/class/gpio/export", format!("{}", n)) {
        Ok(()) => Ok(()),
        // Already exported (e.g. our own earlier run) is fine.
        Err(e)
            if e.raw_os_error() == Some(libc::EBUSY) || e.raw_os_error() == Some(libc::EINVAL) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn gpio_set_dir(n: u32, dir: &str) -> io::Result<()> {
    fs::write(format!("/sys/class/gpio/gpio{}/direction", n), dir)
}

fn gpio_write(n: u32, v: u8) -> io::Result<()> {
    fs::write(
        format!("/sys/class/gpio/gpio{}/value", n),
        if v != 0 { "1" } else { "0" },
    )
}

fn gpio_read(n: u32) -> io::Result<u8> {
    let s = fs::read_to_string(format!("/sys/class/gpio/gpio{}/value", n))?;
    Ok(s.trim().parse::<u8>().unwrap_or(0))
}

impl Panel {
    /// Bring up the panel bus ownership (idempotent): unbind the built-in
    /// fb_uc8276 driver from spi3.0, rebind it to spidev, export the three
    /// control GPIOs. Requires root; called from the display thread.
    pub fn open() -> io::Result<Panel> {
        let dev = std::path::Path::new("/sys/bus/spi/devices/spi3.0");
        if !dev.exists() {
            // "No such device (os error 19)" in the telemetry event: no
            // spi3.0 slave on the bus at all.
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        // Hand the device to spidev if the framebuffer driver still holds it.
        if fs::read_link(dev.join("driver"))
            .map(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
            .ok()
            .flatten()
            .as_deref()
            != Some("spidev")
        {
            fs::write(dev.join("driver_override"), "spidev")?;
            if dev.join("driver").exists() {
                let _ = fs::write("/sys/bus/spi/drivers/fb_uc8276/unbind", "spi3.0");
            }
            let _ = fs::write("/sys/bus/spi/drivers/spidev/unbind", "spi3.0");
            fs::write("/sys/bus/spi/drivers/spidev/bind", "spi3.0")
                .map_err(|e| step("spidev bind", e))?;
            // udev/mdev can lag the bind by a moment.
            for _ in 0..200 {
                if std::path::Path::new(SPIDEV_PATH).exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let spi = OpenOptions::new()
            .read(true)
            .write(true)
            .open(SPIDEV_PATH)
            .map_err(|e| step(SPIDEV_PATH, e))?;
        // No SPI_IOC_WR_MODE / WR_MAX_SPEED_HZ needed: the DT node already
        // gave the device SPI mode 0 and 10 MHz (spi-max-frequency 0x989680,
        // no spi-cpol/cpha), which is exactly how fb_uc8276 ran on the line.
        // (Stock GPL spidev.c does implement those ioctls — see
        // drivers/spi/spidev.c — we simply have no need to re-set them.)
        gpio_export(GPIO_RESET).map_err(|e| step("export reset", e))?;
        gpio_set_dir(GPIO_RESET, "out").map_err(|e| step("dir reset", e))?;
        gpio_write(GPIO_RESET, 1).map_err(|e| step("reset inactive", e))?; // RES is active low
        gpio_export(GPIO_DC).map_err(|e| step("export dc", e))?;
        gpio_set_dir(GPIO_DC, "out").map_err(|e| step("dir dc", e))?;
        gpio_write(GPIO_DC, 0).map_err(|e| step("dc low", e))?;
        gpio_export(GPIO_BUSY).map_err(|e| step("export busy", e))?;
        gpio_set_dir(GPIO_BUSY, "in").map_err(|e| step("dir busy", e))?;

        Ok(Panel {
            spi,
            opts: PanelOptions::default(),
            asleep: false,
            old_plane_done: false,
        })
    }

    pub fn set_options(&mut self, opts: PanelOptions) {
        self.opts = opts;
    }

    pub fn set_deep_sleep(&mut self, enabled: bool) {
        self.opts.deep_sleep = enabled;
    }

    fn dc(&self, v: u8) -> io::Result<()> {
        gpio_write(GPIO_DC, v)
    }

    fn spi_write(&self, buf: &[u8]) -> io::Result<()> {
        use std::io::Write;
        // Chunk defensively at SPIDEV_MAX_WRITE (420). Stock spidev bufsiz is
        // 4096 on the live unit, so 420-byte writes always fit well under
        // the limit. DC is a sideband GPIO (not a clocked 9th bit), so CS
        // gaps between chunks are harmless: UC8276 reads each byte against
        // the DC pin level.
        let mut f = &self.spi;
        for chunk in buf.chunks(SPIDEV_MAX_WRITE) {
            f.write_all(chunk)?;
        }
        Ok(())
    }

    fn cmd(&self, c: u8) -> io::Result<()> {
        self.dc(0)?;
        self.spi_write(&[c])
    }

    fn data(&self, buf: &[u8]) -> io::Result<()> {
        self.dc(1)?;
        self.spi_write(buf)
    }

    fn busy(&self) -> io::Result<bool> {
        // Raw LOW means the controller is processing (busy); HIGH means idle.
        Ok(gpio_read(GPIO_BUSY)? == 0)
    }

    /// Wait until the controller is NOT busy. Errors only on GPIO failure.
    fn wait_idle(&self, cap: Duration) -> io::Result<bool> {
        let t = Instant::now();
        while self.busy()? {
            if t.elapsed() >= cap {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(true)
    }

    /// After activation: BUSY must assert (controller took the command),
    /// then release (waveform complete). Never treat release-before-assert
    /// as success for an activation — that is the wedged-controller case.
    fn wait_complete(&mut self, assert_cap: Duration, done_cap: Duration) -> io::Result<bool> {
        let t = Instant::now();
        while !self.busy()? {
            if t.elapsed() >= assert_cap {
                return Ok(false); // controller never acknowledged
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let t = Instant::now();
        while self.busy()? {
            if t.elapsed() >= done_cap {
                return Ok(false); // waveform did not finish
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(true)
    }

    fn reset_pulse(&self) -> io::Result<()> {
        // UC8276: RES low >= 10 ms asserts reset. Datasheet-style pulse;
        // the vendor driver's own delays are larger but this is sufficient
        // and was verified live.
        gpio_write(GPIO_RESET, 0)?;
        std::thread::sleep(Duration::from_millis(20));
        gpio_write(GPIO_RESET, 1)?;
        Ok(())
    }

    fn init_cmds(&self) -> io::Result<()> {
        for (reg, args) in INIT_SEQ {
            self.cmd(*reg)?;
            self.data(args)?;
        }
        Ok(())
    }

    fn write_luts(&self, set: &[[u8; LUT_LEN]; 5]) -> io::Result<()> {
        // Vendor register order: 0x20, 0x21, 0x24, 0x22, 0x23, all 56 bytes.
        // In fb_uc8276.c R21/R23/R24 arrays are declared 42 bytes long while
        // the lut_*() functions pass 56 to fbtft_write_buf_dc — a vendor
        // overread that pulls 14 bytes of adjacent .data into each write.
        // Reproducing 56-byte sends matches the vendor's exact wire stream;
        // first 42 bytes of LUT_DIFF/LUT_FULL are verified equal to source
        // lut_DU3 / lut_DU arrays.
        const REGS: [u8; 5] = [0x20, 0x21, 0x24, 0x22, 0x23];
        for (reg, lut) in REGS.iter().zip(set.iter()) {
            self.cmd(*reg)?;
            self.data(lut)?;
        }
        Ok(())
    }

    /// Put the controller into UC8276 deep sleep (vendor `epd_sleep`:
    /// command `0x07` with parameter `0xA5`, fb[0]==0xFF path in write_vmem).
    /// After deep sleep the next `update()` wakes with reset + init and a
    /// full-class refresh (`plan_update` `was_asleep` branch).
    pub fn deep_sleep(&mut self) -> io::Result<()> {
        if !self.wait_idle(Duration::from_secs(8))? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "panel still busy before deep sleep",
            ));
        }
        self.cmd(CMD_SLEEP)?;
        self.data(&[0xA5])?;
        self.asleep = true;
        Ok(())
    }

    fn write_state_file(ok: bool) {
        let _ = fs::write("/run/screen_state", if ok { "0" } else { "1" });
    }

    /// One submission: never starts while BUSY is asserted, and waits for
    /// the waveform to complete before returning. `full` replays the
    /// vendor's re-init sequence + its `lut_DU` LUT set first.
    pub fn update(&mut self, frame: &[u8], full: bool) -> io::Result<bool> {
        if frame.len() != FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("frame must be {} bytes, got {}", FRAME, frame.len()),
            ));
        }
        // Compute idle_now first (never submit while BUSY is low). On a
        // wake-from-deep-sleep pass we still check wait_idle up front to
        // preserve the never-submit-while-busy invariant.
        let idle_now = self.wait_idle(Duration::from_secs(8))?;
        let plan = plan_update(full, idle_now, self.asleep, self.old_plane_done, self.opts);
        if plan.wake {
            // Wake from UC8276 deep sleep: reset + full init (required after
            // 0x07 0xA5 deep sleep; internal power controller was shut down).
            self.reset_pulse()?;
            std::thread::sleep(Duration::from_millis(120));
            self.init_cmds()?;
            self.asleep = false;
        }
        if plan.recover {
            // Busy at submission time: hardware reset plus the vendor init
            // commands, then force the full path. (Our recovery combines
            // vendor 0x20 reset+init with a full update stream; vendor
            // fb[0]==0x20 alone only sends reset+init and returns.)
            self.reset_pulse()?;
            std::thread::sleep(Duration::from_millis(200));
            self.init_cmds()?;
        }
        if plan.full_reset {
            self.reset_pulse()?;
            std::thread::sleep(Duration::from_millis(120));
            self.init_cmds()?;
        }

        if plan.old_plane_clear {
            // Optional old-image plane baseline (like U-Boot PIC_display_clean
            // writing 0x10 before 0x13). Default off (legacy never writes 0x10).
            self.cmd(CMD_OLD_PLANE)?;
            self.data(&[0xFFu8; FRAME])?;
            self.old_plane_done = true;
        }

        // New frame into panel RAM (0x10 old-plane is otherwise not written;
        // the controller tracks it internally, as in vendor write_vmem).
        self.cmd(CMD_NEW_PLANE)?;
        self.data(frame)?;

        self.write_luts(if plan.full_lut { &LUT_FULL } else { &LUT_DIFF })?;

        // Update trigger, as the vendor driver sends it.
        self.cmd(CMD_DISPLAY)?;
        self.data(&[0xA5])?;

        let ok = self.wait_complete(Duration::from_millis(600), Duration::from_secs(8))?;
        Panel::write_state_file(ok);
        if !ok {
            // Do not leave a half-finished waveform behind: next caller
            // starts from the reset-recovery path.
            let _ = self.reset_pulse();
            return Ok(false);
        }
        if plan.sleep_after {
            self.deep_sleep()?;
        }
        Ok(true)
    }
}

/// Standalone hardware diagnostic: `lce panel-probe`.
/// Logs every BUSY transition (ms from start) while running a full-paper
/// update, then two diff updates, with idle gaps in between. Used to see
/// exactly how the controller reacts to each submission; run with the
/// driver service stopped so nothing else touches the panel.
pub fn probe() -> i32 {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    let t0 = Instant::now();
    let mut p = match Panel::open() {
        Ok(p) => p,
        Err(e) => {
            println!("open failed: {e}");
            return 1;
        }
    };
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let t = Instant::now();
            let mut last = match gpio_read(GPIO_BUSY) {
                Ok(v) => v != 0,
                Err(e) => {
                    println!("busy read failed: {e}");
                    return;
                }
            };
            println!("t={}ms busy={}", t.elapsed().as_millis(), last as u8);
            while !stop.load(Ordering::Relaxed) {
                if let Ok(v) = gpio_read(GPIO_BUSY) {
                    let b = v != 0;
                    if b != last {
                        println!("t={}ms busy={}", t.elapsed().as_millis(), b as u8);
                        last = b;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    let frame = vec![0x00u8; FRAME];
    for (name, full, gap) in [
        ("full", true, 3000u64),
        ("diff", false, 3000),
        ("diff2", false, 0),
    ] {
        println!("t={}ms starting {name}", t0.elapsed().as_millis());
        let r = p.update(&frame, full);
        println!(
            "t={}ms {name}: {}",
            t0.elapsed().as_millis(),
            match &r {
                Ok(true) => "ok".to_string(),
                Ok(false) => "waveform-not-complete".to_string(),
                Err(e) => format!("error {e}"),
            }
        );
        if gap > 0 {
            std::thread::sleep(Duration::from_millis(gap));
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    println!(
        "probe done, screen_state={:?}",
        fs::read_to_string("/run/screen_state")
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lut_tables_have_vendor_lead_bytes() {
        // Byte-identical heads to the dmesg-captured streams (diff set =
        // vendor lut_DU3 for mode 0x00) and full set (vendor lut_DU for mode
        // 0x01). Verified against published fb_uc8276.c: the first 42 bytes
        // of every entry match the source arrays 5/5. R21/R23/R24 arrays are
        // 42 bytes long in C but vendor's lut_*() sends 56 bytes for all
        // registers, pulling 14 bytes of adjacent .data; in this binary
        // 42-byte arrays sit on a 44-byte aligned stride (42 + 2 pad), so
        // the next array's lead appears at [44..] of the 56-byte payload.
        assert_eq!(&LUT_DIFF[0][..6], &[0x01, 0x16, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[1][..6], &[0x01, 0x16, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[2][..6], &[0x01, 0x16, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[2][44..50], &[0x01, 0x96, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[3][..6], &[0x01, 0x96, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_DIFF[4][..6], &[0x01, 0x56, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(
            &LUT_DIFF[4][44..51],
            &[0x01, 0x0f, 0x0f, 0x0f, 0x01, 0x01, 0x01]
        );
        assert_eq!(&LUT_FULL[0][..6], &[0x01, 0x14, 0x02, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[1][..6], &[0x01, 0x14, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[1][44..50], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[2][..6], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[3][..6], &[0x01, 0x94, 0x82, 0x00, 0x00, 0x01]);
        assert_eq!(&LUT_FULL[4][..6], &[0x01, 0x54, 0x42, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn init_seq_sets_400x300_resolution() {
        let res = INIT_SEQ
            .iter()
            .find(|(r, _)| *r == 0x61)
            .expect("0x61 present");
        assert_eq!(res.1, &[0x01, 0x90, 0x01, 0x2C]); // 400 x 300
    }

    #[test]
    fn frame_geometry_matches_fb0() {
        // 400x300 1bpp stride 50 — identical to fb0 so the Canvas/shadow
        // code above both backends is geometry-agnostic.
        assert_eq!(FRAME, 15000);
        assert_eq!(STRIDE, 50);
    }

    #[test]
    fn default_options_reproduce_legacy_update_plan() {
        let opts = PanelOptions::default();
        assert!(!opts.deep_sleep && !opts.old_plane_init);
        for &full_req in &[false, true] {
            for &idle_now in &[true, false] {
                let p = plan_update(full_req, idle_now, false, false, opts);
                let recover = !idle_now;
                let full_eff = full_req || recover;
                assert_eq!(
                    p,
                    UpdatePlan {
                        wake: false,
                        recover,
                        full_reset: full_eff,
                        old_plane_clear: false,
                        full_lut: full_eff,
                        sleep_after: false,
                    },
                    "legacy mismatch for full={full_req} idle={idle_now}"
                );
            }
        }
    }

    #[test]
    fn old_plane_init_plan_is_once_only_and_off_by_default() {
        let mut opts = PanelOptions::default();
        assert!(!plan_update(false, true, false, false, opts).old_plane_clear);
        opts.old_plane_init = true;
        assert!(plan_update(false, true, false, false, opts).old_plane_clear);
        assert!(!plan_update(false, true, false, true, opts).old_plane_clear);
    }

    #[test]
    fn deep_sleep_plan_wakes_with_single_reset_and_full_lut() {
        let opts = PanelOptions {
            deep_sleep: true,
            old_plane_init: false,
        };
        let normal = plan_update(false, true, false, false, opts);
        assert!(normal.sleep_after && !normal.full_lut);
        // After deep sleep the next update wakes via reset+init and uses the
        // full LUT set without running the second duplicate reset block.
        let wake = plan_update(false, true, true, false, opts);
        assert!(wake.wake);
        assert!(!wake.recover);
        assert!(!wake.full_reset);
        assert!(wake.full_lut);
        assert!(wake.sleep_after);
        // If already awake again after that wake update, subsequent plans
        // are normal again (asleep state cleared by the wake reset).
        let after = plan_update(false, true, false, false, opts);
        assert!(!after.wake && !after.full_lut && after.sleep_after);
    }

    #[test]
    fn hardware_config_panel_options_default_false_and_deserialize_absent() {
        let hw = crate::config::HardwareConfig::default();
        assert!(!hw.display_deep_sleep);
        assert!(!hw.display_old_plane_init);
        let parsed: crate::config::HardwareConfig =
            serde_json::from_str("{}").expect("empty HardwareConfig deserializes");
        assert!(!parsed.display_deep_sleep);
        assert!(!parsed.display_old_plane_init);
        assert_eq!(
            PanelOptions::default(),
            PanelOptions {
                deep_sleep: false,
                old_plane_init: false,
            }
        );
    }
}
