// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// SIGPWR from the vendor's `mcu_driver.ko`.
//
// The housekeeping MCU can report a power-off (Din command 0xA3). The kernel
// module then sends SIGPWR to every process that opened `/dev/mcu1`, and the
// driver role holds that node open as its gate fd (`poll.rs`). SIGPWR's
// default action ends the process, so without a handler lce would just
// disappear: no line saying why, and up to 15 minutes of event log lost.
//
// The handler only sets a flag. The main thread sees it within a second, logs
// the reason, writes the event log to flash and exits with an error status, so
// systemd does what it did before: `ExecStopPost` zeroes the battery setpoint
// and `Restart=on-failure` starts the driver again.
//
// The signal goes to the thread that opened the node, not to the main thread,
// so blocking it and waiting with sigwait() in main would never see it.

use std::sync::atomic::{AtomicBool, Ordering};

/// EX_TEMPFAIL; systemd prints it by name, and it counts as a failure for
/// `Restart=on-failure`.
pub const EXIT_CODE: i32 = 75;

static SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigpwr(_sig: libc::c_int) {
    SEEN.store(true, Ordering::SeqCst);
}

/// Call before anything opens the MCU node.
pub fn install() {
    unsafe {
        libc::signal(libc::SIGPWR, on_sigpwr as *const () as usize);
    }
}

/// True once the kernel has reported a power-off.
pub fn seen() -> bool {
    SEEN.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Like the kernel module: the signal is aimed at one worker thread. The
    /// default action would end the whole test process here.
    #[test]
    fn sigpwr_to_a_worker_thread_sets_the_flag_instead_of_killing_us() {
        install();
        assert!(!seen());
        std::thread::spawn(|| unsafe {
            assert_eq!(libc::pthread_kill(libc::pthread_self(), libc::SIGPWR), 0);
        })
        .join()
        .unwrap();
        assert!(seen());
    }
}
