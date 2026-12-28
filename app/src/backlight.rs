// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Front-panel backlight. The panel (UC8276 e-ink) has a pwm-backlight device
// behind it: the DT node `backlight-display` (hp5000.dts, on pwm1 GPIO1_IO08
// with period 50000 ns = 20 kHz PWM) binds the kernel's pwm-backlight driver,
// which exposes the standard class at
// /sys/class/backlight/backlight-display. `brightness` is a 0..max_brightness
// INDEX into DT `brightness-levels` (101 entries: <0 3 5 8 10 ... 255> — a
// perceptual gamma curve, NOT a linear PWM duty; `max_brightness` is 100 and
// `default-brightness-level` in DT is 50, mapping to brightness-levels[50]).
// `bl_power` is the on/off switch (0 = on, 4 = FB_BLANK_POWERDOWN).
// The vendor app's "set brightness and sound" writes the same two files
// (reverse-engineered from internal/backlight: "set back light value",
// "/sys/class/backlight/backlight-display/brightness", "turn off backlight");
// its slider is 0-100. Writing bl_power rather than 0 is what turns the
// front light off without touching the drawing.
//
// The backlight is a host-sysfs thing, not a battery-bus write, so both roles
// may use it: the bridge runs next to the vendor app (which sets its own level
// at boot) and the driver owns the panel outright.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Root of the backlight class entry. Overridable for the emulator/test bench,
/// where nothing exports a backlight; an extra `{root}/` prefix lets a test
/// stage a fake `backlight-display/` directory under a temp dir.
pub const DEFAULT_ROOT: &str = "/sys/class/backlight/backlight-display";

/// FB_BLANK_POWERDOWN: what the kernel pwm-backlight driver uses to switch the
/// light off (`bl_power` 4; independent of DT `default-brightness-level`, which
/// is 50 in hp5000.dts — brightness 0 also maps to brightness-levels[0] = 0).
const BL_POWER_OFF: u8 = 4;
const BL_POWER_ON: u8 = 0;

pub struct Backlight {
    dir: PathBuf,
}

fn rd(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

fn rd_u32(path: &Path) -> io::Result<u32> {
    rd(path)?
        .parse::<u32>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn wr(path: &Path, v: impl std::fmt::Display) -> io::Result<()> {
    fs::write(path, format!("{v}\n"))
}

impl Backlight {
    /// Open the class entry; `Err` when there is no backlight on this host
    /// (emulator, a model without a front light). The caller treats that as
    /// "nothing to do", not as a fault.
    pub fn open(root: &str) -> io::Result<Backlight> {
        let dir = PathBuf::from(root);
        if !dir.join("brightness").exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no backlight at {}", dir.display()),
            ));
        }
        Ok(Backlight { dir })
    }

    pub fn max(&self) -> u32 {
        rd_u32(&self.dir.join("max_brightness"))
            .unwrap_or(100)
            .max(1)
    }

    /// Current requested level, 0-100 (normalized from max_brightness).
    #[allow(dead_code)] // status readback; kept for diagnostics and tests
    pub fn level(&self) -> u32 {
        let max = self.max();
        rd_u32(&self.dir.join("brightness"))
            .map(|b| (b * 100 + max / 2) / max)
            .unwrap_or(0)
    }

    #[allow(dead_code)] // status readback; kept for diagnostics and tests
    pub fn is_on(&self) -> bool {
        rd_u32(&self.dir.join("bl_power"))
            .map(|p| p == 0)
            .unwrap_or(true)
    }

    /// Set the level (0-100) and switch the light on. Clamped; a level of 0 is
    /// still "on but dark", matching the vendor slider (the separate off is
    /// `set_power(false)`).
    pub fn set_level(&self, percent: u8) -> io::Result<u32> {
        let max = self.max();
        let pct = u32::from(percent.min(100));
        let raw = (pct * max + 50) / 100; // round, never 0 for pct>0 unless max tiny
        wr(&self.dir.join("brightness"), raw)?;
        wr(&self.dir.join("bl_power"), BL_POWER_ON)?;
        Ok(pct)
    }

    /// Power the front light on/off without changing the stored level, so
    /// waking restores the same brightness.
    pub fn set_power(&self, on: bool) -> io::Result<()> {
        wr(
            &self.dir.join("bl_power"),
            if on { BL_POWER_ON } else { BL_POWER_OFF },
        )
    }
}

/// Apply the configured level to the class entry under `root`, if present.
/// Pure sysfs; idempotent. Returns Ok(false) when there is no backlight.
#[allow(dead_code)] // one-shot helper for `lce` CLI/probes
pub fn apply_level(root: &str, percent: u8) -> io::Result<bool> {
    match Backlight::open(root) {
        Ok(b) => {
            b.set_level(percent)?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // The class entry itself is staged directly (not nested): make open() find
    // `brightness` at the root we hand it.
    fn stage_flat(tag: &str, brightness: u8, bl_power: u8) -> String {
        let dir = std::env::temp_dir().join(format!("lce-backlight-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("max_brightness"), "100\n").unwrap();
        fs::write(dir.join("brightness"), format!("{brightness}\n")).unwrap();
        fs::write(dir.join("bl_power"), format!("{bl_power}\n")).unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn set_level_writes_brightness_and_powers_on() {
        let root = stage_flat("set", 0, BL_POWER_OFF);
        let b = Backlight::open(&root).unwrap();
        assert_eq!(b.level(), 0);
        assert!(!b.is_on());
        assert_eq!(b.set_level(30).unwrap(), 30);
        assert_eq!(rd(&PathBuf::from(&root).join("brightness")).unwrap(), "30");
        assert_eq!(rd(&PathBuf::from(&root).join("bl_power")).unwrap(), "0");
        assert!(b.is_on());
        // out-of-range clamps
        assert_eq!(b.set_level(140).unwrap(), 100);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn power_off_keeps_the_level() {
        let root = stage_flat("power", 42, BL_POWER_ON);
        let b = Backlight::open(&root).unwrap();
        b.set_power(false).unwrap();
        assert_eq!(rd(&PathBuf::from(&root).join("bl_power")).unwrap(), "4");
        assert_eq!(rd(&PathBuf::from(&root).join("brightness")).unwrap(), "42");
        b.set_power(true).unwrap();
        assert_eq!(rd(&PathBuf::from(&root).join("bl_power")).unwrap(), "0");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn absent_backlight_is_not_an_error() {
        let missing = format!("/nonexistent/lce-backlight-{}", std::process::id());
        assert!(!apply_level(&missing, 50).unwrap());
        assert!(Backlight::open(&missing).is_err());
    }

    #[test]
    fn level_reads_normalise_from_max() {
        let root = stage_flat("norm", 50, BL_POWER_ON);
        let b = Backlight::open(&root).unwrap();
        assert_eq!(b.max(), 100);
        assert_eq!(b.level(), 50);
        let _ = fs::remove_dir_all(&root);
    }
}
