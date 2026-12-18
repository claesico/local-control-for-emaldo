// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Front-panel "IoT" button → EV charging. The IoT button is a plain GPIO:
// `gpiochip0` line 27 (base 0, so sysfs GPIO 27), active-high, idle low,
// pressed high. The vendor `monitor` service read the same line via libgpiod
// and used a long press for a factory reset; that service has been removed
// (docs/DRIVER_OPERATION.md), so the line is free for us to listen on.
//
// We read it through the sysfs GPIO interface (export + `poll(2)` on the
// value file) — no extra crate, and it is proven on this kernel (we exported
// line 27 by hand during the investigation). A press is only acted on after
// it has lasted `ev_iot_hold_s`, so an accidental brush does nothing.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Store as ConfigStore;
use crate::ev_ctrl::{Action, Hub};
use crate::telemetry::Store as TelemStore;

/// Sysfs GPIO number of the IoT button (gpiochip0 base is 0, so line == gpio).
pub const IOT_BUTTON_GPIO: u32 = 27;

const GPIO_ROOT: &str = "/sys/class/gpio";

fn export(gpio: u32) -> Result<(), String> {
    let dir = Path::new(GPIO_ROOT).join(format!("gpio{gpio}"));
    if dir.is_dir() {
        return Ok(()); // already exported (e.g. left over)
    }
    let mut f = OpenOptions::new()
        .write(true)
        .open(Path::new(GPIO_ROOT).join("export"))
        .map_err(|e| format!("export open: {e}"))?;
    f.write_all(gpio.to_string().as_bytes())
        .map_err(|e| format!("export write: {e}"))?;
    // The attribute appears asynchronously; wait briefly.
    for _ in 0..50 {
        if dir.is_dir() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("exported node did not appear".into())
}

fn unexport(gpio: u32) {
    if let Ok(mut f) = OpenOptions::new()
        .write(true)
        .open(Path::new(GPIO_ROOT).join("unexport"))
    {
        let _ = f.write_all(gpio.to_string().as_bytes());
    }
}

fn set_edge(gpio: u32, edge: &str) -> Result<(), String> {
    let p = Path::new(GPIO_ROOT)
        .join(format!("gpio{gpio}"))
        .join("edge");
    std::fs::write(&p, edge).map_err(|e| format!("edge: {e}"))
}

/// Open the value file for `poll(2)` edge events and read its current level.
fn open_value(gpio: u32) -> Result<(File, bool), String> {
    // Reading the value file with O_RDONLY and poll()ing it delivers the edge
    // interrupt set via `edge`; a read() then clears it. Re-arm by reading.
    let p = Path::new(GPIO_ROOT)
        .join(format!("gpio{gpio}"))
        .join("value");
    let f = File::open(&p).map_err(|e| format!("value open: {e}"))?;
    let level = read_level(&f)?;
    Ok((f, level))
}

fn read_level(f: &File) -> Result<bool, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = f.try_clone().map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 1];
    f.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf[0] == b'1')
}

/// Block until the line's level changes (edge), or `timeout` elapses.
/// Returns Ok(true) if an edge fired, Ok(false) on timeout.
fn wait_edge(fd: i32, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLPRI | libc::POLLERR,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let r = unsafe { libc::poll(&mut pfd, 1, ms) };
    r > 0
}

/// Is the button feature enabled and configured to start charging?
pub fn enabled(cfg: &ConfigStore) -> bool {
    let hw = cfg.get().hardware;
    hw.ev_enabled && hw.ev_iot_button == "charge"
}

/// Start the button listener thread. It lives for the process; it re-reads the
/// config each cycle so toggling the option in the UI takes effect without a
/// restart (pressing the button while disabled is simply ignored).
pub fn start(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>, ev_hub: Hub) {
    std::thread::Builder::new()
        .name("iot-button".into())
        .spawn(move || run(cfg, telem, ev_hub))
        .expect("spawn iot-button");
}

fn run(cfg: Arc<ConfigStore>, telem: Arc<TelemStore>, ev_hub: Hub) {
    // Hold the line exported for the whole process so nobody else grabs it.
    if let Err(e) = export(IOT_BUTTON_GPIO) {
        telem.add_event(
            "warn",
            "iot-button",
            format!("cannot export GPIO {IOT_BUTTON_GPIO}: {e}"),
        );
        return;
    }
    if let Err(e) = set_edge(IOT_BUTTON_GPIO, "both") {
        telem.add_event("warn", "iot-button", format!("set edge: {e}"));
        unexport(IOT_BUTTON_GPIO);
        return;
    }
    let (value, mut level) = match open_value(IOT_BUTTON_GPIO) {
        Ok(v) => v,
        Err(e) => {
            telem.add_event("warn", "iot-button", e);
            unexport(IOT_BUTTON_GPIO);
            return;
        }
    };
    let fd = value.as_raw_fd();
    telem.add_event(
        "info",
        "iot-button",
        format!("listening on GPIO {IOT_BUTTON_GPIO} (gpiochip0 line 27)"),
    );

    // Idle level is low; pressed is high (active-high). Track edges, measure
    // how long the line stays high, and act on release if it was long enough.
    let mut pressed_at: Option<Instant> = None;
    loop {
        let _ = wait_edge(fd, Duration::from_secs(1));
        let now_level = match read_level(&value) {
            Ok(l) => l,
            Err(_) => continue,
        };
        if now_level == level {
            continue; // spurious wakeup (timeout / no real edge)
        }
        level = now_level;
        if level {
            // Press began.
            if enabled(&cfg) {
                pressed_at = Some(Instant::now());
            } else {
                pressed_at = None;
            }
        } else if let Some(t0) = pressed_at.take() {
            // Released: decide.
            let held = t0.elapsed();
            let hw = cfg.get().hardware;
            if !(hw.ev_enabled && hw.ev_iot_button == "charge") {
                continue; // turned off mid-press
            }
            if held.as_secs_f64() >= hw.ev_iot_hold_s.max(0.3) {
                // A press while a session is already running would just reset
                // the current; ignore it (the button is for starting).
                let sess = telem.current().ev.session;
                if matches!(
                    sess.as_str(),
                    "charging" | "starting" | "waking" | "stopping"
                ) {
                    telem.add_event(
                        "info",
                        "iot-button",
                        format!("IoT button: ignored, session already {sess}"),
                    );
                    continue;
                }
                // Start charging (manual) the same way the web "Start" does.
                // If no car answers, ev_ctrl reverts this (from_button grace).
                let res = ev_hub.request(Action::Start, 0, "iot-button", Duration::from_secs(3));
                let msg = match &res {
                    Ok(m) => format!("IoT button: start after {:.1}s — {m}", held.as_secs_f64()),
                    Err(e) => format!(
                        "IoT button: start after {:.1}s failed: {e}",
                        held.as_secs_f64()
                    ),
                };
                let lvl = if res.is_ok() { "info" } else { "warn" };
                telem.add_event(lvl, "iot-button", msg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_parse() {
        // Sanity for the byte→bool mapping used on the value file.
        let f = std::env::temp_dir().join(format!("iotlvl-{}", std::process::id()));
        std::fs::write(&f, b"1").unwrap();
        let file = File::open(&f).unwrap();
        assert!(read_level(&file).unwrap());
        std::fs::write(&f, b"0").unwrap();
        assert!(!read_level(&File::open(&f).unwrap()).unwrap());
        std::fs::remove_file(&f).ok();
    }

    #[test]
    fn button_gate_rereads_the_config_so_a_toggle_needs_no_restart() {
        // The listener thread re-checks these two fields on every press
        // (and again on release, run()), so flipping EV off in the settings
        // is picked up by the next press without restarting the process.
        let dir = std::env::temp_dir().join(format!("emaldo-iotbtn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
        // Defaults: EV on, but the button is not "charge".
        assert!(!enabled(&cfg));
        let mut c = cfg.get();
        c.hardware.ev_iot_button = "charge".into();
        cfg.set_runtime(c);
        assert!(enabled(&cfg));
        // EV switched off mid-flight: the press is simply ignored.
        let mut c = cfg.get();
        c.hardware.ev_enabled = false;
        cfg.set_runtime(c);
        assert!(!enabled(&cfg));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
