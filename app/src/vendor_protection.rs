// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Read-only check for issue #88 drift: Emaldo's APT source, rootfsd upgrade
// files, vendor app binary and monitor unit enablement can bring the vendor
// software back in Driver mode, and an `iot-v2-mcu` upgrade can stage a
// different mcu_driver.ko on disk than the one loaded in RAM (loaded by
// /etc/rc.local on the next boot).
//
// Pure std::fs inspection only: never spawn systemctl/dpkg/apt/modinfo/pgrep
// on the small target SoC, and never write anything.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Cap on how much of `/root/bin/mcu_driver.ko` is read to find `.modinfo`.
const MAX_MODULE_BYTES: u64 = 2 * 1024 * 1024;
/// How long `current()` reuses the last filesystem inspection.
const CACHE_TTL: Duration = Duration::from_secs(60);

/// Result of inspecting vendor-protection and MCU module state.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct VendorProtectionStatus {
    /// True when none of the vendor apt/rootfsd/app/monitor-unit indicators
    /// are present. Independent of `mcu_module_on_disk_different`.
    pub protected: bool,
    /// An active (non-commented) APT source mentions Emaldo.
    pub emaldo_apt_source: bool,
    /// `/etc/cron.daily/rootfsd-upgrade` or `/opt/emaldo/release/rootfsd-upgrade` exists.
    pub rootfsd_update_present: bool,
    /// `/root/bin/app` exists.
    pub vendor_app_present: bool,
    /// `monitor.service` or `monitor-dog.service` has an enablement link in
    /// `/etc/systemd/system/*.wants/` or `*.requires/`.
    pub monitor_units_enabled: bool,
    /// Both loaded and on-disk MCU module version/srcversion are known and
    /// at least one pair differs.
    pub mcu_module_on_disk_different: bool,
    /// Loaded module version (or srcversion fallback), from
    /// `/sys/module/mcu_driver/` — never the sidecar MCU firmware version.
    pub loaded_mcu_module_version: Option<String>,
    /// On-disk `.ko` version (or srcversion fallback) from `.modinfo`.
    pub disk_mcu_module_version: Option<String>,
    /// Human-readable explanations for each detected issue.
    pub warnings: Vec<String>,
}

/// Root-prefixed path helper: `rel` is always relative to `root` (`/` in
/// production, a temporary fixture directory in tests).
fn at(root: &Path, rel: &str) -> PathBuf {
    root.join(rel)
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn apt_text_mentions_emaldo(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#') && line.to_lowercase().contains("emaldo")
    })
}

/// True for direct, non-backup `.list` / `.sources` files that APT reads.
fn is_active_apt_file_name(name: &std::ffi::OsStr) -> bool {
    let name_lossy = name.to_string_lossy();
    let lower = name_lossy.to_lowercase();
    if lower.starts_with('.')
        || lower.ends_with(".bak")
        || lower.ends_with(".save")
        || lower.ends_with(".disabled")
        || lower.contains(".dpkg-")
    {
        return false;
    }
    matches!(
        Path::new(name).extension().and_then(|e| e.to_str()),
        Some("list") | Some("sources")
    )
}

fn emaldo_apt_source(root: &Path) -> bool {
    if let Ok(text) = fs::read_to_string(at(root, "etc/apt/sources.list")) {
        if apt_text_mentions_emaldo(&text) {
            return true;
        }
    }
    let dir = at(root, "etc/apt/sources.list.d");
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if !is_active_apt_file_name(&entry.file_name()) {
            continue;
        }
        // Follow symlinks to regular files (APT does), skip directories.
        if !fs::metadata(entry.path())
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        if let Ok(text) = fs::read_to_string(entry.path()) {
            if apt_text_mentions_emaldo(&text) {
                return true;
            }
        }
    }
    false
}

fn monitor_units_enabled(root: &Path) -> bool {
    let unit_dir = at(root, "etc/systemd/system");
    let Ok(entries) = fs::read_dir(unit_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.ends_with(".wants") || name.ends_with(".requires")) {
            continue;
        }
        let target_dir = entry.path();
        if !fs::metadata(&target_dir)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            continue;
        }
        for unit in ["monitor.service", "monitor-dog.service"] {
            // symlink_metadata sees dangling enablement links too; unit file
            // contents (e.g. lce-driver's Conflicts=) are never read.
            if fs::symlink_metadata(target_dir.join(unit)).is_ok() {
                return true;
            }
        }
    }
    false
}

fn read_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut reader = file.take(max_bytes);
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Find a NUL-delimited `.modinfo` record such as `version=...` or
/// `srcversion=...`. Exact segment prefix keeps `srcversion=` out of `version=`.
fn modinfo_value(bytes: &[u8], prefix: &str) -> Option<String> {
    bytes.split(|b| *b == 0).find_map(|segment| {
        let s = std::str::from_utf8(segment).ok()?;
        let value = s.strip_prefix(prefix)?.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// Inspect vendor-protection state below `root` (`/` on a real unit).
pub fn inspect_at(root: &Path) -> VendorProtectionStatus {
    let emaldo_apt = emaldo_apt_source(root);
    let rootfsd = at(root, "etc/cron.daily/rootfsd-upgrade").exists()
        || at(root, "opt/emaldo/release/rootfsd-upgrade").exists();
    let vendor_app = at(root, "root/bin/app").exists();
    let monitor_units = monitor_units_enabled(root);
    let protected = !(emaldo_apt || rootfsd || vendor_app || monitor_units);

    // Kernel module loaded in RAM — NOT /sys/class/mcu/mcu1/mcu_version,
    // which is the sidecar MCU's own firmware version.
    let loaded_version = read_trimmed(&at(root, "sys/module/mcu_driver/version"));
    let loaded_srcversion = read_trimmed(&at(root, "sys/module/mcu_driver/srcversion"));
    let disk_bytes = read_capped(&at(root, "root/bin/mcu_driver.ko"), MAX_MODULE_BYTES);
    let disk_version = disk_bytes
        .as_deref()
        .and_then(|b| modinfo_value(b, "version="));
    let disk_srcversion = disk_bytes
        .as_deref()
        .and_then(|b| modinfo_value(b, "srcversion="));

    let version_differs = matches!(
        (&loaded_version, &disk_version),
        (Some(loaded), Some(disk)) if loaded != disk
    );
    let srcversion_differs = matches!(
        (&loaded_srcversion, &disk_srcversion),
        (Some(loaded), Some(disk)) if loaded != disk
    );
    let mcu_different = version_differs || srcversion_differs;

    let loaded_display = loaded_version.clone().or_else(|| loaded_srcversion.clone());
    let disk_display = disk_version.or(disk_srcversion);

    let mut warnings = Vec::new();
    if !protected {
        warnings.push(
            "Vendor app/update files are still present; lockout not applied or has been undone."
                .to_string(),
        );
    }
    if emaldo_apt {
        warnings.push(
            "Emaldo apt repo/source is still active in APT sources; Emaldo package updates can reinstall vendor software and stop lce-driver."
                .to_string(),
        );
    }
    if rootfsd {
        warnings.push(
            "The rootfsd upgrade job/files are still present (/etc/cron.daily/rootfsd-upgrade or /opt/emaldo/release/rootfsd-upgrade) and can restore vendor software."
                .to_string(),
        );
    }
    if vendor_app {
        warnings.push("The vendor app binary (/root/bin/app) is still present.".to_string());
    }
    if monitor_units {
        warnings.push(
            "Vendor monitor unit enablement (monitor.service or monitor-dog.service) is still active under /etc/systemd/system (*.wants / *.requires)."
                .to_string(),
        );
    }
    if mcu_different {
        warnings.push(format!(
            "MCU kernel module mismatch: loaded {} but /root/bin/mcu_driver.ko on disk is {}; /etc/rc.local will load the on-disk module on next reboot.",
            loaded_display.as_deref().unwrap_or("unknown"),
            disk_display.as_deref().unwrap_or("unknown")
        ));
    }

    VendorProtectionStatus {
        protected,
        emaldo_apt_source: emaldo_apt,
        rootfsd_update_present: rootfsd,
        vendor_app_present: vendor_app,
        monitor_units_enabled: monitor_units,
        mcu_module_on_disk_different: mcu_different,
        loaded_mcu_module_version: loaded_display,
        disk_mcu_module_version: disk_display,
        warnings,
    }
}

struct CacheEntry {
    at: Instant,
    status: VendorProtectionStatus,
}

static CACHE: OnceLock<Mutex<Option<CacheEntry>>> = OnceLock::new();

/// Cached `inspect_at("/")` for `current()`'s runtime callers (~60 s TTL).
pub fn current() -> VendorProtectionStatus {
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_ref() {
        if entry.at.elapsed() < CACHE_TTL {
            return entry.status.clone();
        }
    }
    let status = inspect_at(Path::new("/"));
    *guard = Some(CacheEntry {
        at: Instant::now(),
        status: status.clone(),
    });
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("lce-vendor-prot-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let path = self.root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        #[cfg(unix)]
        fn symlink(&self, rel: &str, target: &str) {
            let path = self.root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, path).unwrap();
        }

        fn inspect(&self) -> VendorProtectionStatus {
            inspect_at(&self.root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn assert_clean(st: &VendorProtectionStatus) {
        assert!(st.protected, "{st:?}");
        assert!(!st.emaldo_apt_source);
        assert!(!st.rootfsd_update_present);
        assert!(!st.vendor_app_present);
        assert!(!st.monitor_units_enabled);
        assert!(!st.mcu_module_on_disk_different);
        assert_eq!(st.loaded_mcu_module_version, None);
        assert_eq!(st.disk_mcu_module_version, None);
        assert!(st.warnings.is_empty(), "{st:?}");
    }

    #[test]
    fn empty_root_is_protected_with_no_warnings() {
        let f = Fixture::new("clean");
        assert_clean(&f.inspect());
    }

    #[test]
    fn apt_source_flags_only_active_list_and_sources_files() {
        let f = Fixture::new("apt");
        f.write(
            "etc/apt/sources.list",
            b"# deb https://files.emaldo.com/mirrors/v2 stable main\n",
        );
        f.write(
            "etc/apt/sources.list.d/.emaldo.list",
            b"deb https://files.emaldo.com/mirrors/v2 stable main\n",
        );
        for backup in [
            "emaldo.list.bak",
            "emaldo.list.save",
            "emaldo.list.dpkg-old",
            "emaldo.list.dpkg-dist",
            "emaldo.list.dpkg-new",
            "emaldo.list.disabled",
            "emaldo.list.txt",
        ] {
            f.write(
                &format!("etc/apt/sources.list.d/{backup}"),
                b"deb https://files.emaldo.com/mirrors/v2 stable main\n",
            );
        }
        f.write(
            "etc/apt/sources.list.d/README",
            b"emaldo.com mirror used by emaldo.list\n",
        );
        f.write(
            "etc/apt/sources.list.d/subdir/nested.list",
            b"deb https://files.emaldo.com/mirrors/v2 stable main\n",
        );
        assert_clean(&f.inspect());

        f.write(
            "etc/apt/sources.list.d/other.list",
            b"# emaldo commented out\ndeb https://files.emaldo.com/mirrors/v2 stable main\n",
        );
        let st = f.inspect();
        assert!(st.emaldo_apt_source);
        assert!(!st.protected);
        assert!(st.warnings.iter().any(|w| w.contains("Emaldo apt")));
        assert!(st
            .warnings
            .iter()
            .any(|w| w.contains("lockout not applied or has been undone")));

        fs::remove_file(f.root.join("etc/apt/sources.list.d/other.list")).unwrap();
        f.write(
            "etc/apt/sources.list.d/emaldo.sources",
            b"Types: deb\nURIs: https://FILES.EMALDO.COM/mirrors/v2\nSuites: stable\n",
        );
        assert!(f.inspect().emaldo_apt_source);
    }

    #[test]
    fn sources_list_and_directory_named_list_are_handled() {
        let f = Fixture::new("sources-list");
        f.write(
            "etc/apt/sources.list",
            b"deb https://example.invalid/debian stable main\n",
        );
        assert!(!f.inspect().emaldo_apt_source);
        f.write(
            "etc/apt/sources.list",
            b"deb https://mirror.example/Emaldo/mirrors/v2 stable main\n",
        );
        assert!(f.inspect().emaldo_apt_source);

        let g = Fixture::new("apt-dir");
        fs::create_dir_all(g.root.join("etc/apt/sources.list.d/fake.list")).unwrap();
        assert!(!g.inspect().emaldo_apt_source);
    }

    #[test]
    fn rootfsd_and_vendor_app_indicators() {
        let f = Fixture::new("rootfsd-cron");
        f.write("etc/cron.daily/rootfsd-upgrade", b"#!/bin/sh\nexit 0\n");
        let st = f.inspect();
        assert!(st.rootfsd_update_present);
        assert!(!st.protected);
        assert!(st.warnings.iter().any(|w| w.contains("rootfsd")));

        let g = Fixture::new("rootfsd-opt");
        g.write("opt/emaldo/release/rootfsd-upgrade", b"#!/bin/sh\n");
        assert!(g.inspect().rootfsd_update_present);

        let h = Fixture::new("app");
        h.write("root/bin/app", b"binary");
        let st = h.inspect();
        assert!(st.vendor_app_present);
        assert!(!st.protected);
        assert!(st.warnings.iter().any(|w| w.contains("vendor app binary")));

        #[cfg(unix)]
        {
            let s = Fixture::new("app-link");
            s.write("opt/emaldo/app-real", b"binary");
            s.symlink(
                "root/bin/app",
                &s.root.join("opt/emaldo/app-real").to_string_lossy(),
            );
            assert!(s.inspect().vendor_app_present);
        }
    }

    #[cfg(unix)]
    #[test]
    fn monitor_unit_enablement_links_not_unit_contents() {
        let f = Fixture::new("monitor-links");
        f.write(
            "lib/systemd/system/lce-driver.service",
            b"[Unit]\nConflicts=monitor.service monitor-dog.service\n",
        );
        f.symlink(
            "etc/systemd/system/multi-user.target.wants/lce-driver.service",
            "/lib/systemd/system/lce-driver.service",
        );
        assert_clean(&f.inspect());

        // Dangling enablement link for monitor-dog in a .requires dir still counts.
        f.symlink(
            "etc/systemd/system/custom.target.requires/monitor-dog.service",
            "/opt/emaldo/monitor-dog.service",
        );
        let st = f.inspect();
        assert!(st.monitor_units_enabled);
        assert!(!st.protected);
        assert!(st
            .warnings
            .iter()
            .any(|w| w.contains("monitor-dog.service")));

        fs::remove_file(
            f.root
                .join("etc/systemd/system/custom.target.requires/monitor-dog.service"),
        )
        .unwrap();
        assert!(!f.inspect().monitor_units_enabled);

        f.symlink(
            "etc/systemd/system/multi-user.target.wants/monitor.service",
            "/nonexistent/monitor.service",
        );
        assert!(f.inspect().monitor_units_enabled);
    }

    fn ko_with_modinfo(records: &[&str]) -> Vec<u8> {
        let mut bytes = b"\x7fELF fake module header\0".to_vec();
        for rec in records {
            bytes.extend_from_slice(rec.as_bytes());
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn mcu_module_version_mismatch_and_sidecar_firmware_ignored() {
        let f = Fixture::new("mcu-version");
        assert_clean(&f.inspect());

        f.write("sys/module/mcu_driver/version", b"1.0.4\n");
        f.write("sys/module/mcu_driver/srcversion", b"LOADEDSRC\n");
        // Decoy sidecar MCU firmware version — must never be reported.
        f.write("sys/class/mcu/mcu1/mcu_version", b"9.9.9\n");
        f.write(
            "root/bin/mcu_driver.ko",
            &ko_with_modinfo(&[
                "vermagic=6.1.0-v7 mod_unload",
                "srcversion=DISKSRC",
                "version=1.0.5",
                "parmtype=foo:int",
            ]),
        );

        let st = f.inspect();
        assert!(st.protected, "MCU drift alone does not flip protected");
        assert!(st.mcu_module_on_disk_different);
        assert_eq!(st.loaded_mcu_module_version.as_deref(), Some("1.0.4"));
        assert_eq!(st.disk_mcu_module_version.as_deref(), Some("1.0.5"));
        assert_eq!(st.warnings.len(), 1);
        let w = &st.warnings[0];
        assert!(w.contains("1.0.4") && w.contains("1.0.5"), "{w}");
        assert!(w.contains("/etc/rc.local") && w.contains("reboot"), "{w}");

        // Matching version and srcversion clears the mismatch.
        f.write(
            "root/bin/mcu_driver.ko",
            &ko_with_modinfo(&["version=1.0.4", "srcversion=LOADEDSRC"]),
        );
        let st = f.inspect();
        assert!(!st.mcu_module_on_disk_different);
        assert!(st.warnings.is_empty());
        assert_eq!(st.disk_mcu_module_version.as_deref(), Some("1.0.4"));
    }

    #[test]
    fn mcu_srcversion_fallback_and_partial_presence() {
        let f = Fixture::new("mcu-src");
        // Loaded sysfs present, disk missing -> not a proven mismatch.
        f.write("sys/module/mcu_driver/version", b"1.0.4\n");
        f.write("sys/module/mcu_driver/srcversion", b"AAAA\n");
        let st = f.inspect();
        assert!(!st.mcu_module_on_disk_different);
        assert_eq!(st.loaded_mcu_module_version.as_deref(), Some("1.0.4"));
        assert_eq!(st.disk_mcu_module_version, None);
        assert!(st.warnings.is_empty());

        // Version missing on disk, srcversion differs -> mismatch via srcversion,
        // display strings fall back to srcversion.
        f.write("sys/module/mcu_driver/version", b"");
        f.write(
            "root/bin/mcu_driver.ko",
            &ko_with_modinfo(&["srcversion=BBBB", "license=GPL"]),
        );
        let st = f.inspect();
        assert!(st.mcu_module_on_disk_different);
        assert_eq!(st.loaded_mcu_module_version.as_deref(), Some("AAAA"));
        assert_eq!(st.disk_mcu_module_version.as_deref(), Some("BBBB"));

        // Same srcversion, no versions -> no mismatch.
        f.write(
            "root/bin/mcu_driver.ko",
            &ko_with_modinfo(&["srcversion=AAAA"]),
        );
        assert!(!f.inspect().mcu_module_on_disk_different);

        // Disk only on an emulator without loaded module -> no warning.
        let g = Fixture::new("mcu-disk-only");
        g.write(
            "root/bin/mcu_driver.ko",
            &ko_with_modinfo(&["version=1.0.5"]),
        );
        let st = g.inspect();
        assert!(!st.mcu_module_on_disk_different);
        assert_eq!(st.loaded_mcu_module_version, None);
        assert_eq!(st.disk_mcu_module_version.as_deref(), Some("1.0.5"));
        assert!(st.warnings.is_empty());
    }

    #[test]
    fn current_runs_on_host_and_caches_without_panicking() {
        let first = current();
        let second = current();
        assert_eq!(first, second);
    }
}
