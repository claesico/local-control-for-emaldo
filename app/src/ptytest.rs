// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Integration test: a fake Modbus RTU slave on a PTY pair exercises the
// real serial (termios) + Modbus CRC16 + 0x3600-block parser path without
// hardware.

#![cfg(test)]

use crate::modbus;
use crate::poll::parse_inverter_block;
use crate::serial::SerialPort;
use std::time::Duration;

/// Open a PTY pair: keep the master (answer the requests there), hand the
/// slave path to the code under test as its "serial port".
///
/// Uses `TIOCGPTN` rather than `ptsname()`: `ptsname()` returns a pointer to
/// a shared static buffer, so under parallel `cargo test` threads another
/// thread can overwrite it between the call and copying the path — handing
/// this test the *other* test's slave port (seen on CI as `tx drain stalled`
/// / `timeout` in `bus::tests::fast_setpoint_write_preserves_template_and_skips_preread`).
pub(crate) fn open_pty() -> (std::fs::File, String) {
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "posix_openpt");
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut ptn: libc::c_uint = 0;
        assert_eq!(
            libc::ioctl(master, libc::TIOCGPTN, &mut ptn as *mut libc::c_uint),
            0,
            "TIOCGPTN"
        );
        let path = format!("/dev/pts/{ptn}");
        let file = std::fs::File::from_raw_fd(master);
        (file, path)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    /// Concurrent PTY creation must never hand one thread another thread's
    /// slave path (regression test for the `ptsname()` static-buffer race).
    #[test]
    fn concurrent_open_pty_pairs_do_not_cross_paths() {
        let handles: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..100u8 {
                        let (mut master, path) = super::open_pty();
                        // SerialPort::open puts the slave in raw mode; a plain
                        // OpenOptions leaves ICANON on, which waits for '\n'.
                        let mut slave = crate::serial::SerialPort::open(&path, 9600)
                            .unwrap_or_else(|e| panic!("open {path}: {e}"));
                        let tag = [t as u8, i];
                        master.write_all(&tag).unwrap();
                        let mut got = [0u8; 2];
                        assert_eq!(
                            slave
                                .read_timeout(&mut got, Duration::from_secs(2))
                                .unwrap(),
                            2
                        );
                        assert_eq!(got, tag, "crossed PTY pair for {path}");
                        slave.write_all(&tag).unwrap();
                        master.read_exact(&mut got).unwrap();
                        assert_eq!(got, tag);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
}

use std::os::unix::io::FromRawFd;

/// Serve exactly `rounds` Modbus requests on the PTY master, answering
/// fc=0x04 reads with a synthetic HiSolar 0x0FA0 block. Returns the master
/// so the caller keeps it open: closing the master discards pending slave
/// input.
fn fake_slave(master: std::fs::File, rounds: usize) -> std::fs::File {
    use std::io::{Read, Write};
    let mut m = master;
    for _ in 0..rounds {
        let mut req = [0u8; 8];
        if m.read_exact(&mut req).is_err() {
            return m;
        }
        assert_eq!(modbus::crc16(&req[..6]), [req[6], req[7]], "request crc");
        let (slave, fc, addr, count) = (
            req[0],
            req[1],
            u16::from_be_bytes([req[2], req[3]]),
            u16::from_be_bytes([req[4], req[5]]),
        );
        assert_eq!(fc, 0x04);
        let mut data = vec![0u8; count as usize * 2];
        if addr == 0x0FA0 {
            // synthetic HiSolar block, big-endian u16/s16 at the offsets
            // recovered from the vendor parser (poll.rs::parse_inverter_block)
            let mut put = |off: usize, v: i16| {
                data[off..off + 2].copy_from_slice(&v.to_be_bytes());
            };
            put(0x22, 1500); // setpoint echo (0x0FB1)
            put(0x28, 531); // battery V x10 (0x0FB4)
            put(0x2A, 253); // battery A x10 (0x0FB5)
            put(0x2C, 1356); // battery W charging (0x0FB6)
            put(0x24, 50040u16 as i16); // 50.040 Hz balancing freq (0x0FB2, mHz)
            put(0x3A, 5001); // 50.01 Hz (0x0FBD)
            put(0x3C, 45); // temperature-ish (0x0FBE)
            put(0x3E, 230); // line out W (0x0FBF, decoded in poll read_once)
        }
        let mut resp = vec![slave, fc, data.len() as u8];
        resp.extend_from_slice(&data);
        resp.extend_from_slice(&modbus::crc16(&resp));
        if m.write_all(&resp).is_err() {
            return m;
        }
    }
    m
}

#[test]
fn modbus_over_pty_end_to_end() {
    let (master, slave_path) = open_pty();
    let server = std::thread::spawn(move || fake_slave(master, 2));

    let mut port = SerialPort::open(&slave_path, 9600).expect("open pty slave");
    let blk = modbus::read_input_registers(&mut port, 1, 0x0FA0, 0x2B, Duration::from_secs(2))
        .expect("read block");
    assert_eq!(blk.len(), 0x56);
    let p = parse_inverter_block(&blk);
    assert_eq!(p.setpoint_w, 1500.0);
    assert_eq!(p.battery_w, 1356.0);
    assert_eq!(p.grid_freq, 50.01);
    assert!((p.balancing_freq_hz - 50.04).abs() < 1e-9);
    assert_eq!(p.dc_temp, 45.0);

    // Second read: fast block 0x0FAF (zeros in the fake).
    let fast = modbus::read_input_registers(&mut port, 1, 0x0FAF, 0x12, Duration::from_secs(2))
        .expect("read fast");
    assert_eq!(fast.len(), 0x24);

    let master = server.join().unwrap();
    drop(master); // now the master can close
}

#[test]
fn modbus_timeout_is_an_error_not_a_panic() {
    let (_master, slave_path) = open_pty();
    // Nobody answers on the master side.
    let mut port = SerialPort::open(&slave_path, 9600).expect("open pty slave");
    let r = modbus::read_input_registers(&mut port, 1, 0x3600, 2, Duration::from_millis(300));
    assert!(matches!(r, Err(modbus::ModbusError::Timeout)));
}
