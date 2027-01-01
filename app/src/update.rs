// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Version check and "update now" from this project's GitHub releases.
//
// An update replaces the program file and nothing else: the config, the hard
// limits, the token, the state directory and the unit files are never written.
// The previous program is kept, and a separate systemd timer puts it back
// unless the new one reports itself healthy.
//
// The repository is private, so a read-only GitHub token made by its owner is
// stored on the device. The repository name is fixed in the code on purpose: a
// settings change must not be able to redirect where program code comes from.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

const REPO: &str = "local-control-for-emaldo/local-control-for-emaldo";
const API_HOST: &str = "api.github.com";
const BINARY_ASSET: &str = "lce";
const SUMS_ASSET: &str = "SHA256SUMS";
const TOKEN_FILE: &str = "update-token";
/// Written by a freshly started program; checked by the rollback timer.
const HEALTHY_FILE: &str = "update-healthy";
const SERVICE: &str = "lce-driver";
/// Must outlast a slow restart: 3 s restart delay, up to 120 s to stop
/// (`TimeoutStopSec`), up to 120 s to start (`TimeoutStartSec`; the same
/// `--zero-setpoint` runs as `ExecStartPre`) and `HEALTHY_AFTER`. Otherwise
/// a good update is rolled back.
const ROLLBACK_AFTER_SECS: u32 = 360;
/// Timers are otherwise allowed to fire up to a minute late.
const PRECISE: &str = "--timer-property=AccuracySec=1s";
/// Run time after which a new program counts as healthy.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
const MAX_JSON_BYTES: usize = 1024 * 1024;
const MAX_BINARY_BYTES: usize = 32 * 1024 * 1024;
const CHANGELOG_FILE: &str = "CHANGES.md";
/// At most this many versions, and this much text, of changes are kept.
const MAX_CHANGELOG_ENTRIES: usize = 20;
const MAX_CHANGELOG_BYTES: usize = 64 * 1024;

/// The changelog section of one version, as written in `CHANGES.md`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChangeEntry {
    pub version: String,
    pub date: String,
    /// Markdown, as written.
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub current: String,
    /// Newest published release, once checked.
    pub latest: Option<String>,
    pub update_available: bool,
    pub checked_at: u64,
    pub token_set: bool,
    /// False for a trial or development run, which cannot replace itself.
    pub installable: bool,
    pub message: String,
    /// What changed between the running version and `latest`, newest first.
    pub changelog: Vec<ChangeEntry>,
    /// True when older entries were left out to stay within the limits.
    pub changelog_truncated: bool,
    /// Why the changelog could not be read; the update itself still works.
    pub changelog_error: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Release {
    tag: String,
    binary_id: u64,
    sums_id: u64,
}

pub struct Updater {
    /// Directory of the config file, where the program is installed.
    dir: PathBuf,
    status: Mutex<Status>,
    /// Held while installing, so two clicks cannot run two installs.
    installing: Mutex<()>,
    /// Optional telemetry link for the cabinet water interlock: software
    /// updates stop and restart the driver, and while the driver is stopped
    /// nothing holds inverter switches off (the MCU auto-wakes them in
    /// 15–20 s). Updates are therefore refused during any water hold.
    water_telem: std::sync::OnceLock<std::sync::Arc<crate::telemetry::Store>>,
}

impl Updater {
    pub fn new(dir: PathBuf, current: &str) -> Updater {
        let status = Status {
            current: current.to_string(),
            ..Status::default()
        };
        Updater {
            dir,
            status: Mutex::new(status),
            installing: Mutex::new(()),
            water_telem: std::sync::OnceLock::new(),
        }
    }

    /// Attach live telemetry so `install` can refuse during water holds.
    pub fn set_telem(&self, telem: std::sync::Arc<crate::telemetry::Store>) {
        let _ = self.water_telem.set(telem);
    }

    /// Refuse software update install/restart while a water hold is active.
    fn check_water_allowed(&self) -> Result<(), String> {
        if let Some(telem) = self.water_telem.get() {
            let can = telem.current().can;
            if can.water_hold() {
                let kind = if can.water_since != 0 {
                    "active water-leak alarm"
                } else {
                    "cabinet water protection hold (wet sensor or unconfirmed dry status)"
                };
                return Err(format!(
                    "software update deferred: {kind} — restarting the driver would leave switches unheld and the MCU auto-wakes them in 15–20 s; retry once the water alarm has fully cleared"
                ));
            }
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        let mut status = self.status.lock().unwrap().clone();
        status.token_set = self.token().is_some();
        status.installable = self.install_target().is_ok();
        status
    }

    /// Store (or with an empty string remove) the GitHub token.
    pub fn set_token(&self, token: &str) -> Result<(), String> {
        let path = self.dir.join(TOKEN_FILE);
        if token.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            };
        }
        if !token_is_plausible(token) {
            return Err("that does not look like a GitHub token".into());
        }
        write_file(&path, token.as_bytes(), 0o600)
    }

    fn token(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.dir.join(TOKEN_FILE)).ok()?;
        let token = text.trim().to_string();
        token_is_plausible(&token).then_some(token)
    }

    /// Ask GitHub for the newest release and remember the answer.
    pub fn check(&self) -> Status {
        let result = self.latest_release();
        let current = self.status.lock().unwrap().current.clone();
        // Fetched outside the lock, so a slow GitHub does not hold up status reads.
        let changes = match &result {
            Ok(release) if is_newer(&release.tag, &current) => Some(
                self.changelog_at(&release.tag)
                    .map(|text| changes_between(&text, &current, &release.tag)),
            ),
            _ => None,
        };
        {
            let mut status = self.status.lock().unwrap();
            status.checked_at = crate::telemetry::now_unix();
            (
                status.changelog,
                status.changelog_truncated,
                status.changelog_error,
            ) = match changes {
                Some(Ok((entries, truncated))) => (entries, truncated, None),
                Some(Err(e)) => (Vec::new(), false, Some(e)),
                None => (Vec::new(), false, None),
            };
            match result {
                Ok(release) => {
                    status.update_available = is_newer(&release.tag, &status.current);
                    status.message = if status.update_available {
                        format!("version {} is available", release.tag)
                    } else {
                        "this is the newest version".into()
                    };
                    status.latest = Some(release.tag);
                }
                Err(e) => {
                    status.latest = None;
                    status.update_available = false;
                    status.message = e;
                }
            }
        }
        self.status()
    }

    fn latest_release(&self) -> Result<Release, String> {
        let path = format!("/repos/{REPO}/releases/latest");
        let reply = https_get(
            API_HOST,
            &path,
            "application/vnd.github+json",
            self.token().as_deref(),
            MAX_JSON_BYTES,
        )?;
        match reply.status {
            200 => parse_release(&reply.body),
            401 => Err("GitHub rejected the token".into()),
            404 => Err(
                "no release found: none is published yet, or the token cannot read the repository"
                    .into(),
            ),
            code => Err(format!("GitHub answered {code}")),
        }
    }

    /// `CHANGES.md` as it is in release `tag`.
    fn changelog_at(&self, tag: &str) -> Result<String, String> {
        let path = format!("/repos/{REPO}/contents/{CHANGELOG_FILE}?ref={tag}");
        let reply = https_get(
            API_HOST,
            &path,
            "application/vnd.github.raw+json",
            self.token().as_deref(),
            MAX_JSON_BYTES,
        )?;
        match reply.status {
            200 => String::from_utf8(reply.body).map_err(|_| "the changelog is not text".into()),
            404 => Err(format!("release {tag} has no changelog")),
            code => Err(format!("changelog: GitHub answered {code}")),
        }
    }

    fn download(&self, asset_id: u64, max: usize) -> Result<Vec<u8>, String> {
        let path = format!("/repos/{REPO}/releases/assets/{asset_id}");
        let token = self.token();
        let mut reply = https_get(
            API_HOST,
            &path,
            "application/octet-stream",
            token.as_deref(),
            max,
        )?;
        if matches!(reply.status, 301 | 302 | 307) {
            let target = reply.location.take().ok_or("redirect without a location")?;
            let (host, path) = split_https_url(&target)?;
            // The signed download address carries its own permission; the
            // token must not be sent to another host.
            reply = https_get(host, path, "application/octet-stream", None, max)?;
        }
        match reply.status {
            200 => Ok(reply.body),
            code => Err(format!("download failed: GitHub answered {code}")),
        }
    }

    /// The program file to replace. Only the installed service may do that.
    fn install_target(&self) -> Result<PathBuf, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let installed =
            exe == self.dir.join(BINARY_ASSET) && std::env::var_os("INVOCATION_ID").is_some();
        if installed {
            Ok(exe)
        } else {
            Err("updates can only be installed by the installed service".into())
        }
    }

    /// Install release `tag`, which must still be the newest one and newer
    /// than the running version, then restart the service.
    pub fn install(&self, tag: &str) -> Result<String, String> {
        let _one = self
            .installing
            .try_lock()
            .map_err(|_| "an update is already running")?;
        // Refuse before any download/network work while water protection is holding.
        self.check_water_allowed()?;
        let target = self.install_target()?;
        let release = self.latest_release()?;
        let current = self.status.lock().unwrap().current.clone();
        if release.tag != tag {
            return Err(format!(
                "the newest release is now {}; check again",
                release.tag
            ));
        }
        if !is_newer(&release.tag, &current) {
            return Err("that version is not newer than the running one".into());
        }
        let sums = String::from_utf8(self.download(release.sums_id, MAX_JSON_BYTES)?)
            .map_err(|_| "checksum file is not text")?;
        let binary = self.download(release.binary_id, MAX_BINARY_BYTES)?;
        verify_binary(&binary, &sums)?;

        let staged = self.dir.join("lce.new");
        write_file(&staged, &binary, 0o700)?;
        check_runs(&staged, &release.tag)?;

        let backup = self
            .dir
            .join("backups")
            .join(format!("update-{}", crate::telemetry::now_unix()));
        std::fs::create_dir_all(&backup)
            .map_err(|e| format!("cannot create backup folder: {e}"))?;
        let previous = backup.join(BINARY_ASSET);
        std::fs::copy(&target, &previous)
            .map_err(|e| format!("cannot back up the program: {e}"))?;

        // Re-check after downloads and binary test-run, immediately BEFORE
        // arming the rollback timer: water could have started while fetching
        // or staging. Once `arm_rollback` succeeds there are no fallible
        // checks before swap + scheduled restart — otherwise an armed timer
        // could restart the service in 6 min after `install` returned Err.
        self.check_water_allowed()?;
        let _ = std::fs::remove_file(self.dir.join(HEALTHY_FILE));
        self.arm_rollback(&previous, &target, &release.tag)?;
        std::fs::rename(&staged, &target)
            .map_err(|e| format!("cannot replace the program: {e}"))?;
        // Delayed so that this request is answered before the service stops.
        run(
            "systemd-run",
            &[
                "--quiet",
                PRECISE,
                "--on-active=3",
                "systemctl",
                "restart",
                SERVICE,
            ],
        )?;
        Ok(format!(
            "installed {}; restarting. The previous version returns in {ROLLBACK_AFTER_SECS} s if the new one does not start properly.",
            release.tag
        ))
    }

    /// A timer outside this service, so it survives a program that crashes.
    fn arm_rollback(&self, previous: &Path, target: &Path, tag: &str) -> Result<(), String> {
        const SCRIPT: &str = r#"[ "$(cat "$1" 2>/dev/null)" = "$2" ] && exit 0
cp "$3" "$4.restore" && mv "$4.restore" "$4" && systemctl restart "$5""#;
        let delay = format!("--on-active={ROLLBACK_AFTER_SECS}");
        let healthy = self.dir.join(HEALTHY_FILE);
        let text = |p: &Path| {
            p.to_str()
                .map(str::to_string)
                .ok_or("path is not text".to_string())
        };
        run(
            "systemd-run",
            &[
                "--quiet",
                PRECISE,
                &delay,
                "/bin/sh",
                "-c",
                SCRIPT,
                "lce-rollback",
                &text(&healthy)?,
                version_of(tag),
                &text(previous)?,
                &text(target)?,
                SERVICE,
            ],
        )
    }

    /// Report this version healthy once it has run for a while with live
    /// telemetry. Without this the rollback timer restores the old program.
    pub fn report_healthy_later(&self, telem: std::sync::Arc<crate::telemetry::Store>) {
        let path = self.dir.join(HEALTHY_FILE);
        let version = self.status.lock().unwrap().current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(HEALTHY_AFTER);
            let age = crate::telemetry::now_unix().saturating_sub(telem.current().updated_at);
            if age > HEALTHY_AFTER.as_secs() / 2 {
                telem.add_event("warn", "update", "no live telemetry; not reporting healthy");
            } else if let Err(e) = write_file(&path, version.as_bytes(), 0o600) {
                telem.add_event("warn", "update", format!("cannot report healthy: {e}"));
            }
        });
    }
}

fn token_is_plausible(token: &str) -> bool {
    // Also keeps control characters out of the request header.
    (20..=255).contains(&token.len())
        && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn version_of(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

fn version_numbers(tag: &str) -> Option<[u64; 3]> {
    let mut parts = version_of(tag).split('.').map(|p| p.parse::<u64>().ok());
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

fn is_newer(tag: &str, current: &str) -> bool {
    matches!((version_numbers(tag), version_numbers(current)), (Some(a), Some(b)) if a > b)
}

/// The sections of `changelog` for versions newer than `current` up to and
/// including `latest`, newest first, within the size limits. Headings look
/// like `## v0.31.2 — 2026-12-19`; sections without a version are skipped.
fn changes_between(changelog: &str, current: &str, latest: &str) -> (Vec<ChangeEntry>, bool) {
    let (Some(low), Some(high)) = (version_numbers(current), version_numbers(latest)) else {
        return (Vec::new(), false);
    };
    let mut sections: Vec<(String, String, Vec<&str>)> = Vec::new();
    let mut open = false;
    for line in changelog.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            open = false;
            let (tag, date) = match heading.split_once(['—', '–']) {
                Some((tag, date)) => (tag.trim(), date.trim()),
                None => (heading.trim(), ""),
            };
            if let Some(version) = version_numbers(tag).filter(|v| *v > low && *v <= high) {
                let tag = format!("v{}.{}.{}", version[0], version[1], version[2]);
                sections.push((tag, date.to_string(), Vec::new()));
                open = true;
            }
        } else if line.starts_with("# ") {
            open = false;
        } else if open {
            sections.last_mut().unwrap().2.push(line);
        }
    }
    let mut entries = Vec::new();
    let mut size = 0;
    let total = sections.len();
    for (version, date, lines) in sections {
        let text = lines.join("\n").trim().to_string();
        size += text.len();
        if entries.len() == MAX_CHANGELOG_ENTRIES
            || (size > MAX_CHANGELOG_BYTES && !entries.is_empty())
        {
            break;
        }
        entries.push(ChangeEntry {
            version,
            date,
            text,
        });
    }
    let truncated = entries.len() < total;
    (entries, truncated)
}

fn parse_release(body: &[u8]) -> Result<Release, String> {
    let json: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("bad reply: {e}"))?;
    let tag = json["tag_name"]
        .as_str()
        .ok_or("release has no tag")?
        .to_string();
    if version_numbers(&tag).is_none() {
        return Err(format!("release tag {tag:?} is not a version number"));
    }
    let asset = |name: &str| {
        json["assets"]
            .as_array()
            .and_then(|list| list.iter().find(|a| a["name"] == name))
            .and_then(|a| a["id"].as_u64())
            .ok_or_else(|| format!("release {tag} has no {name} file"))
    };
    Ok(Release {
        binary_id: asset(BINARY_ASSET)?,
        sums_id: asset(SUMS_ASSET)?,
        tag,
    })
}

/// The download must match the published checksum and be a program.
fn verify_binary(binary: &[u8], sums: &str) -> Result<(), String> {
    let expected = sums
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim().trim_start_matches('*') == BINARY_ASSET)
        .map(|(sum, _)| sum.to_ascii_lowercase())
        .ok_or("checksum file does not list the program")?;
    let actual: String = Sha256::digest(binary)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err("checksum mismatch; the download was discarded".into());
    }
    if !binary.starts_with(b"\x7fELF") {
        return Err("the downloaded file is not a program".into());
    }
    Ok(())
}

/// Run the staged program once: it must start on this device and be the
/// version the release claims. (`lce --version` prints
/// "local-control-for-emaldo <version>".)
fn check_runs(staged: &Path, tag: &str) -> Result<(), String> {
    let output = Command::new(staged)
        .args(["--version"])
        .output()
        .map_err(|e| format!("the new program does not run here: {e}"))?;
    let reported = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && reported.split_whitespace().last() == Some(version_of(tag)) {
        Ok(())
    } else {
        Err(format!(
            "the new program does not report version {}",
            version_of(tag)
        ))
    }
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} failed: {status}"))
    }
}

fn write_file(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.write_all(data)?;
        file.sync_all()
    };
    write().map_err(|e| format!("cannot write {}: {e}", path.display()))
}

struct Reply {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

fn split_https_url(url: &str) -> Result<(&str, &str), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or("redirect is not https")?;
    let slash = rest.find('/').ok_or("redirect without a path")?;
    let (host, path) = rest.split_at(slash);
    if host.contains(['@', ':']) || url.contains(char::is_whitespace) {
        return Err("unexpected redirect address".into());
    }
    Ok((host, path))
}

/// HTTPS GET for binary data; `prices::https_get` only handles small text.
fn https_get(
    host: &str,
    path: &str,
    accept: &str,
    token: Option<&str>,
    max: usize,
) -> Result<Reply, String> {
    let ip = crate::dns::resolve(host).map_err(|e| format!("cannot resolve {host}: {e}"))?;
    let socket = TcpStream::connect_timeout(&SocketAddr::new(ip, 443), Duration::from_secs(10))
        .map_err(|e| format!("cannot connect to {host}: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    let name = crate::tls::server_name(host)?;
    let connection = rustls::ClientConnection::new(crate::tls::client_config(false), name)
        .map_err(|e| format!("tls: {e}"))?;
    let mut tls = rustls::StreamOwned::new(connection, socket);
    let authorization = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: lce-updater\r\nAccept: {accept}\r\n{authorization}Connection: close\r\n\r\n"
    );
    tls.write_all(request.as_bytes())
        .map_err(|e| format!("send: {e}"))?;
    let mut raw = Vec::new();
    // Headers add a little to the body limit.
    let read = (&mut tls)
        .take(max as u64 + 32 * 1024)
        .read_to_end(&mut raw);
    // Some servers close without a TLS goodbye; the length check in
    // `parse_reply` still catches a cut-off body.
    if let Err(e) = read {
        if e.kind() != std::io::ErrorKind::UnexpectedEof {
            return Err(format!("receive: {e}"));
        }
    }
    parse_reply(&raw)
}

fn parse_reply(raw: &[u8]) -> Result<Reply, String> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed reply")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let body = &raw[end + 4..];
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("malformed status line")?;
    let header = |name: &str| {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
    };
    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(body)?
    } else {
        if let Some(length) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
            if body.len() < length {
                return Err("the reply was cut off".into());
            }
        }
        body.to_vec()
    };
    Ok(Reply {
        status,
        location: header("location"),
        body,
    })
}

fn dechunk(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let cut_off = || "the reply was cut off".to_string();
    let mut body = Vec::new();
    loop {
        let line_end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(cut_off)?;
        let line = std::str::from_utf8(&rest[..line_end]).map_err(|_| cut_off())?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| cut_off())?;
        if size == 0 {
            return Ok(body);
        }
        let start = line_end + 2;
        let end = start
            .checked_add(size)
            .filter(|end| end + 2 <= rest.len())
            .ok_or_else(cut_off)?;
        body.extend_from_slice(&rest[start..end]);
        rest = &rest[end + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slow but good restart must not trigger the rollback.
    #[test]
    fn rollback_outlasts_the_slowest_restart() {
        let unit = include_str!("../deploy/lce-driver.service");
        let limit = |name: &str| -> u64 {
            unit.lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{name} must be set in seconds"))
        };
        let stop = limit("TimeoutStopSec=");
        let start = limit("TimeoutStartSec=");
        let slowest = 3 + stop + start + HEALTHY_AFTER.as_secs();
        assert!(
            u64::from(ROLLBACK_AFTER_SECS) > slowest,
            "needs {slowest} s"
        );
    }

    #[test]
    fn only_a_higher_version_number_counts_as_newer() {
        assert!(is_newer("v0.14.1", "0.14.0"));
        assert!(is_newer("v0.15.0", "0.14.9"));
        assert!(is_newer("v0.14.10", "0.14.9"));
        for tag in ["v0.14.0", "v0.13.9", "latest", "v1", "v1.2.3.4", "v1.2.x"] {
            assert!(!is_newer(tag, "0.14.0"), "{tag}");
        }
    }

    const CHANGES: &str = "# Changelog\n\nDated entries, newest first.\n\n\
## v0.17.4 — 2026-12-19\n\n- **Fix:** one.\n  continued.\n\n\
## v0.17.3 — 2026-12-18\n\n- Two.\n\n\
## 2026-12-10 (late) — no version here\n\n- Skipped.\n\n\
## v0.17.2 — 2026-12-15\n\n- Three.\n\n\
## v0.17.1\n\n- Four.\n";

    #[test]
    fn the_changelog_lists_only_the_versions_after_the_running_one() {
        let (entries, truncated) = changes_between(CHANGES, "0.17.2", "v0.17.4");
        assert!(!truncated);
        let versions: Vec<_> = entries.iter().map(|e| e.version.as_str()).collect();
        assert_eq!(versions, ["v0.17.4", "v0.17.3"]);
        assert_eq!(entries[0].date, "2026-12-19");
        assert_eq!(entries[0].text, "- **Fix:** one.\n  continued.");
        assert_eq!(entries[1].text, "- Two.");
    }

    #[test]
    fn the_changelog_skips_unversioned_sections_and_stops_at_the_latest() {
        let (entries, _) = changes_between(CHANGES, "0.17.0", "v0.17.3");
        let versions: Vec<_> = entries.iter().map(|e| e.version.as_str()).collect();
        assert_eq!(versions, ["v0.17.3", "v0.17.2", "v0.17.1"]);
        assert!(entries.iter().all(|e| !e.text.contains("Skipped")));
        assert_eq!(entries[2].date, "");
    }

    #[test]
    fn the_changelog_is_empty_for_bad_input() {
        assert_eq!(
            changes_between(CHANGES, "0.17.4", "v0.17.4"),
            (Vec::new(), false)
        );
        assert_eq!(
            changes_between(CHANGES, "dev", "v0.17.4"),
            (Vec::new(), false)
        );
        assert_eq!(
            changes_between("no headings at all", "0.1.0", "v0.17.4"),
            (Vec::new(), false)
        );
    }

    #[test]
    fn the_changelog_is_cut_to_the_limits() {
        let many: String = (1..=30)
            .rev()
            .map(|n| format!("## v1.0.{n} — 2026-12-01\n\n- Change {n}.\n\n"))
            .collect();
        let (entries, truncated) = changes_between(&many, "1.0.0", "v1.0.30");
        assert!(truncated);
        assert_eq!(entries.len(), MAX_CHANGELOG_ENTRIES);
        assert_eq!(entries[0].version, "v1.0.30");

        let big = "x".repeat(MAX_CHANGELOG_BYTES);
        let large = format!("## v1.0.2 — d\n{big}\n## v1.0.1 — d\n{big}\n");
        let (entries, truncated) = changes_between(&large, "1.0.0", "v1.0.2");
        assert!(truncated);
        assert_eq!(entries.len(), 1, "the newest entry is always kept");
    }

    #[test]
    fn a_release_needs_both_files() {
        let both = br#"{"tag_name":"v1.0.0","assets":[{"name":"lce","id":7},{"name":"SHA256SUMS","id":8}]}"#;
        assert_eq!(
            parse_release(both).unwrap(),
            Release {
                tag: "v1.0.0".into(),
                binary_id: 7,
                sums_id: 8
            }
        );
        assert!(
            parse_release(br#"{"tag_name":"v1.0.0","assets":[{"name":"lce","id":7}]}"#).is_err()
        );
        assert!(parse_release(br#"{"tag_name":"nightly","assets":[]}"#).is_err());
    }

    #[test]
    fn a_download_must_match_its_checksum_and_be_a_program() {
        let program = b"\x7fELF-pretend";
        let sum: String = Sha256::digest(program)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify_binary(program, &format!("{sum}  lce\n")).is_ok());
        assert!(verify_binary(b"\x7fELF-tampered", &format!("{sum}  lce\n")).is_err());
        assert!(verify_binary(program, &format!("{sum}  other\n")).is_err());
        let text: String = Sha256::digest(b"text")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify_binary(b"text", &format!("{text}  lce\n")).is_err());
    }

    #[test]
    fn replies_are_decoded_and_cut_off_ones_refused() {
        let plain = parse_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        assert_eq!(
            (plain.status, plain.body.as_slice()),
            (200, b"abc".as_slice())
        );
        assert!(parse_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc").is_err());
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_reply(chunked).unwrap().body, b"abcde");
        assert!(parse_reply(&chunked[..chunked.len() - 9]).is_err());
        let moved =
            parse_reply(b"HTTP/1.1 302 Found\r\nLocation: https://h/p?x=1\r\n\r\n").unwrap();
        assert_eq!(
            split_https_url(&moved.location.unwrap()).unwrap(),
            ("h", "/p?x=1")
        );
        assert!(split_https_url("http://h/p").is_err());
        assert!(split_https_url("https://user@h/p").is_err());
    }

    #[test]
    fn the_token_is_stored_privately_and_checked() {
        let dir = std::env::temp_dir().join(format!("lce-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), "keep me").unwrap();
        let updater = Updater::new(dir.clone(), "0.14.1");
        assert!(updater.set_token("short").is_err());
        assert!(updater
            .set_token("has spaces and\r\nnewlines in it")
            .is_err());
        updater
            .set_token("github_pat_abcdefghij0123456789")
            .unwrap();
        let mode = std::fs::metadata(dir.join(TOKEN_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(updater.status().token_set);
        assert!(!updater.status().installable);
        assert!(updater.install("v9.9.9").is_err());
        updater.set_token("").unwrap();
        assert!(!updater.status().token_set);
        assert_eq!(
            std::fs::read_to_string(dir.join("config.json")).unwrap(),
            "keep me"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Talks to GitHub; run by hand with a token that can read this repository:
    /// `LCE_TEST_TOKEN=... cargo test -- --ignored live_check`
    #[test]
    #[ignore]
    fn live_check_reads_the_changelog() {
        let token = std::env::var("LCE_TEST_TOKEN").expect("set LCE_TEST_TOKEN");
        crate::tls::init();
        let dir = std::env::temp_dir().join(format!("lce-update-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let updater = Updater::new(dir.clone(), "0.31.0");
        updater.set_token(&token).unwrap();
        let status = updater.check();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(status.update_available, "{}", status.message);
        assert_eq!(status.changelog_error, None);
        let latest = status.latest.unwrap();
        assert_eq!(status.changelog[0].version, latest);
        assert!(status
            .changelog
            .iter()
            .all(|e| e.version != "v0.31.0" && !e.text.is_empty()));
        assert!(status.changelog.iter().any(|e| e.version == "v0.31.2"));
    }

    /// Talks to GitHub; run by hand:
    /// `LCE_TEST_REPO=owner/name cargo test -- --ignored live_download`
    #[test]
    #[ignore]
    fn live_download_follows_the_redirect() {
        let repo = std::env::var("LCE_TEST_REPO").expect("set LCE_TEST_REPO");
        crate::tls::init();
        let path = format!("/repos/{repo}/releases/latest");
        let reply = https_get(
            API_HOST,
            &path,
            "application/vnd.github+json",
            None,
            MAX_JSON_BYTES,
        )
        .unwrap();
        assert_eq!(reply.status, 200);
        let json: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
        let asset = &json["assets"][0];
        let path = format!("/repos/{repo}/releases/assets/{}", asset["id"]);
        let moved = https_get(
            API_HOST,
            &path,
            "application/octet-stream",
            None,
            MAX_BINARY_BYTES,
        )
        .unwrap();
        let location = moved.location.expect("redirect");
        let (host, path) = split_https_url(&location).unwrap();
        let file = https_get(
            host,
            path,
            "application/octet-stream",
            None,
            MAX_BINARY_BYTES,
        )
        .unwrap();
        assert_eq!(file.status, 200);
        assert_eq!(file.body.len() as u64, asset["size"].as_u64().unwrap());
    }

    #[test]
    fn water_hold_defers_software_update_before_network_or_service_checks() {
        let dir = std::env::temp_dir().join(format!("emaldo-update-water-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let telem = crate::telemetry::Store::new();
        let updater = Updater::new(dir.clone(), "0.40.7");
        updater.set_telem(telem.clone());

        // No water hold: guard passes (install would fail later on service check, not water).
        assert!(updater.check_water_allowed().is_ok());

        // All three hold layers defer updates; `install` returns the water error
        // immediately without network downloads or service checks.
        for kind in 0..3 {
            telem.update_can(|c| {
                c.water_since = 0;
                c.water_wet_hold = false;
                c.water_startup_hold = false;
            });
            telem.update_can(|c| match kind {
                0 => c.water_since = crate::telemetry::now_unix(),
                1 => c.water_wet_hold = true,
                _ => c.water_startup_hold = true,
            });
            assert!(
                updater.check_water_allowed().is_err(),
                "guard blocks kind {kind}"
            );
            let t0 = std::time::Instant::now();
            let err = updater.install("v99.99.99").unwrap_err();
            assert!(err.contains("water"), "install error mentions water: {err}");
            assert!(err.contains("deferred"), "explains deferral: {err}");
            assert!(
                t0.elapsed() < Duration::from_millis(500),
                "no network attempted: {t0:?}"
            );
        }

        // Cleared alarm releases guard.
        telem.update_can(|c| {
            c.water_since = 0;
            c.water_wet_hold = false;
            c.water_startup_hold = false;
        });
        assert!(updater.check_water_allowed().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
