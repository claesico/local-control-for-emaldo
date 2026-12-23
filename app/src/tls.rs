// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// TLS setup (rustls + ring). Server side: load PEM cert/key from config,
// or generate and persist a self-signed pair (kept in step with the device
// name, see "Server certificate" below). Client side
// (mqtts): webpki roots, or an explicit insecure mode for LAN brokers.

use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use std::io::BufReader;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Install the ring crypto provider once at process start.
pub fn init() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn load_pem_cert(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    let mut rd = BufReader::new(f);
    let certs: Vec<_> = rustls_pemfile::certs(&mut rd)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {path}: {e}"))?;
    if certs.is_empty() {
        return Err(format!("no certificates in {path}"));
    }
    Ok(certs)
}

fn load_pem_key(path: &str) -> Result<PrivateKeyDer<'static>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    let mut rd = BufReader::new(f);
    rustls_pemfile::private_key(&mut rd)
        .map_err(|e| format!("parse {path}: {e}"))?
        .ok_or_else(|| format!("no private key in {path}"))
}

// ---- Server certificate ----------------------------------------------
//
// With no certificate configured the driver makes a self-signed one and
// keeps it in the state dir. The names it carries come from the device
// name, so a certificate made for the old name is wrong after a rename: a
// browser then reports a name mismatch on top of the missing trust. The
// generated pair is therefore re-issued whenever its DNS names stop
// matching the wanted ones, at start and while running (no restart: the
// listener asks a swappable slot for the certificate at every handshake).
// A certificate given through `web.tls_cert` / `web.tls_key` is never
// touched.

const CERT_FILE: &str = "web-cert.pem";
const KEY_FILE: &str = "web-key.pem";
/// The DNS names the generated pair was made for, one per line. A pair
/// without this file is not known to match and is made again (the
/// previous files are kept as `*.bak`).
const NAMES_FILE: &str = "web-cert.names";
/// How often the watcher compares the device name with the certificate.
const WATCH_EVERY: Duration = Duration::from_secs(10);
/// Used when no usable name is left.
const FALLBACK_NAME: &str = "emaldo-driver.local";

/// The names a generated certificate should carry for a device name: the
/// name as typed (only when it is a plain host name; "Power store" or
/// "Källaren" cannot be a DNS name), `<name>.local`, `lce.local` and the
/// device's own IPv4 addresses.
pub fn wanted_names(device_name: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let typed = device_name.trim();
    if !typed.is_empty()
        && typed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        names.push(typed.to_string());
    }
    names.push("lce.local".to_string());
    names.extend(crate::mdns::host_name(device_name));
    names.extend(crate::mdns::local_addrs().iter().map(|a| a.to_string()));
    names
}

/// The DNS names of a wanted set: lower case, no duplicates, sorted. The
/// addresses are left out: a changed address alone does not re-issue the
/// certificate (the browser asks again for every new certificate, and an
/// address on a DHCP lease can change often).
fn dns_names(names: &[String]) -> Vec<String> {
    let mut dns: Vec<String> = names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty() && IpAddr::from_str(n).is_err())
        .collect();
    dns.sort();
    dns.dedup();
    if dns.is_empty() {
        dns.push(FALLBACK_NAME.to_string());
    }
    dns
}

/// The certificate handed to every new connection; replaced in place.
struct Slot(RwLock<Arc<CertifiedKey>>);

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slot")
    }
}

impl ResolvesServerCert for Slot {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.read().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

fn certified(
    certs: Vec<CertificateDer<'static>>,
    key: &PrivateKeyDer<'static>,
) -> Result<Arc<CertifiedKey>, String> {
    let signer =
        rustls::crypto::ring::sign::any_supported_type(key).map_err(|e| format!("tls key: {e}"))?;
    Ok(Arc::new(CertifiedKey::new(certs, signer)))
}

/// The server's TLS setup plus, for a generated certificate, the handle
/// that keeps it in step with the device name.
pub struct ServerTls {
    pub config: Arc<ServerConfig>,
    pub auto: Option<AutoCert>,
}

/// A generated self-signed certificate kept in the state dir.
#[derive(Clone)]
pub struct AutoCert {
    dir: PathBuf,
    slot: Arc<Slot>,
    dns: Arc<Mutex<Vec<String>>>,
}

/// Write a file next to its final name and rename it, so a power cut never
/// leaves half a certificate. `mode` is set before any data is written.
fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.write_all(data)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.sync_all()
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// Make a new pair for `names`, keep the old files as `*.bak` and save the
/// new ones. The names file is written last: it marks the pair as complete.
fn issue(dir: &Path, names: &[String]) -> Result<Arc<CertifiedKey>, String> {
    let dns = dns_names(names);
    let mut all = dns.clone();
    all.extend(
        names
            .iter()
            .filter(|n| IpAddr::from_str(n.trim()).is_ok())
            .map(|n| n.trim().to_string()),
    );
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(all).map_err(|e| format!("make certificate: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    for f in [CERT_FILE, KEY_FILE] {
        let p = dir.join(f);
        if p.exists() {
            let _ = std::fs::rename(&p, dir.join(format!("{f}.bak")));
        }
    }
    write_atomic(
        &dir.join(KEY_FILE),
        key_pair.serialize_pem().as_bytes(),
        0o600,
    )?;
    write_atomic(&dir.join(CERT_FILE), cert.pem().as_bytes(), 0o644)?;
    write_atomic(
        &dir.join(NAMES_FILE),
        format!("{}\n", dns.join("\n")).as_bytes(),
        0o644,
    )?;
    certified(
        vec![cert.der().clone()],
        &PrivateKeyDer::Pkcs8(key_pair.serialize_der().into()),
    )
}

/// The saved pair, when it is complete, readable, matched and made for
/// exactly these DNS names.
fn load_saved(dir: &Path, dns: &[String]) -> Option<Arc<CertifiedKey>> {
    let marker = std::fs::read_to_string(dir.join(NAMES_FILE)).ok()?;
    let saved: Vec<String> = marker
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if saved != dns {
        return None;
    }
    let certs = load_pem_cert(dir.join(CERT_FILE).to_str()?).ok()?;
    let key = load_pem_key(dir.join(KEY_FILE).to_str()?).ok()?;
    let ck = certified(certs, &key).ok()?;
    ck.keys_match().ok()?;
    Some(ck)
}

impl AutoCert {
    /// Make the certificate match `names`. `Ok(Some(dns names))` when a
    /// new one was issued, `Ok(None)` when the current one already fits.
    pub fn refresh(&self, names: &[String]) -> Result<Option<Vec<String>>, String> {
        let dns = dns_names(names);
        if *self.dns.lock().unwrap_or_else(|e| e.into_inner()) == dns {
            return Ok(None);
        }
        let ck = issue(&self.dir, names)?;
        *self.slot.0.write().unwrap_or_else(|e| e.into_inner()) = ck;
        *self.dns.lock().unwrap_or_else(|e| e.into_inner()) = dns.clone();
        Ok(Some(dns))
    }

    /// Follow the device name from the settings while the driver runs.
    /// Connections that are already open keep their certificate; every new
    /// one gets the new certificate.
    pub fn watch(self, store: Arc<crate::config::Store>, telem: Arc<crate::telemetry::Store>) {
        let _ = std::thread::Builder::new()
            .name("tls-names".into())
            .spawn(move || {
                let mut last_err = String::new();
                loop {
                    std::thread::sleep(WATCH_EVERY);
                    match self.refresh(&wanted_names(&store.get().device.name)) {
                        Ok(Some(dns)) => {
                            last_err.clear();
                            telem.add_event(
                                "info",
                                "web",
                                format!("web certificate re-issued for {}", dns.join(", ")),
                            );
                        }
                        Ok(None) => last_err.clear(),
                        Err(e) => {
                            if e != last_err {
                                telem.add_event(
                                    "warn",
                                    "web",
                                    format!("web certificate not renewed: {e}"),
                                );
                                last_err = e;
                            }
                        }
                    }
                }
            });
    }

    #[cfg(test)]
    fn leaf_der(&self) -> Vec<u8> {
        self.slot.0.read().unwrap().cert[0].as_ref().to_vec()
    }
}

/// Server TLS. Paths from the config are used as they are; with both empty
/// a self-signed pair under `state_dir` is used, made again when `names`
/// no longer match it.
pub fn server_tls(
    cert_path: &str,
    key_path: &str,
    state_dir: &Path,
    names: &[String],
) -> Result<ServerTls, String> {
    let (ck, auto) = if !cert_path.is_empty() && !key_path.is_empty() {
        let ck = certified(load_pem_cert(cert_path)?, &load_pem_key(key_path)?)?;
        ck.keys_match()
            .map_err(|e| format!("tls server config: {e}"))?;
        (ck, None)
    } else {
        let dns = dns_names(names);
        let ck = match load_saved(state_dir, &dns) {
            Some(ck) => ck,
            None => issue(state_dir, names)?,
        };
        let slot = Arc::new(Slot(RwLock::new(ck.clone())));
        let auto = AutoCert {
            dir: state_dir.to_path_buf(),
            slot,
            dns: Arc::new(Mutex::new(dns)),
        };
        (ck, Some(auto))
    };
    let resolver: Arc<dyn ResolvesServerCert> = match &auto {
        Some(a) => a.slot.clone(),
        None => Arc::new(Slot(RwLock::new(ck))),
    };
    let mut cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    // Every request is a new connection (`Connection: close`). Session
    // tickets let a returning browser skip the key signature, the costliest
    // part of a handshake on the battery's 1-core CPU.
    cfg.ticketer =
        rustls::crypto::ring::Ticketer::new().map_err(|e| format!("tls tickets: {e}"))?;
    Ok(ServerTls {
        config: Arc::new(cfg),
        auto,
    })
}

/// Accept-any-certificate verifier for mqtts to LAN brokers
/// (config: mqtt.tls_insecure = true).
#[derive(Debug)]
struct NoVerify;

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Client TLS config for mqtts:// brokers.
pub fn client_config(insecure: bool) -> Arc<ClientConfig> {
    if insecure {
        let cfg = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth();
        Arc::new(cfg)
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    }
}

pub fn server_name(host: &str) -> Result<ServerName<'static>, String> {
    ServerName::try_from(host.to_string()).map_err(|e| format!("bad server name {host}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lce-tls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn contains(der: &[u8], text: &str) -> bool {
        der.windows(text.len()).any(|w| w == text.as_bytes())
    }

    /// A full in-memory handshake against `cfg`; returns the certificate the
    /// client was shown.
    fn shown(cfg: &Arc<ServerConfig>) -> Vec<u8> {
        init();
        let mut srv = rustls::ServerConnection::new(cfg.clone()).unwrap();
        let mut cli =
            rustls::ClientConnection::new(client_config(true), server_name("lce.local").unwrap())
                .unwrap();
        for _ in 0..50 {
            if !cli.is_handshaking() && !srv.is_handshaking() {
                break;
            }
            let mut buf = Vec::new();
            if cli.wants_write() {
                cli.write_tls(&mut buf).unwrap();
                srv.read_tls(&mut &buf[..]).unwrap();
                srv.process_new_packets().unwrap();
            }
            buf.clear();
            if srv.wants_write() {
                srv.write_tls(&mut buf).unwrap();
                cli.read_tls(&mut &buf[..]).unwrap();
                cli.process_new_packets().unwrap();
            }
        }
        assert!(!cli.is_handshaking(), "handshake did not finish");
        cli.peer_certificates().unwrap()[0].as_ref().to_vec()
    }

    #[test]
    fn a_renamed_device_gets_a_new_certificate_without_a_restart() {
        init();
        let d = dir("rename");
        let t = server_tls("", "", &d, &names(&["power-store.local", "lce.local"])).unwrap();
        let auto = t.auto.clone().unwrap();
        let before = shown(&t.config);
        assert!(contains(&before, "power-store.local"));
        assert!(!contains(&before, "remaldo.local"));

        let changed = auto
            .refresh(&names(&["remaldo.local", "lce.local"]))
            .unwrap();
        assert_eq!(changed, Some(names(&["lce.local", "remaldo.local"])));
        // The very same server config now shows the new certificate.
        let after = shown(&t.config);
        assert!(contains(&after, "remaldo.local"));
        assert!(!contains(&after, "power-store.local"));
        assert_ne!(before, after);
        assert_eq!(after, auto.leaf_der());
        // The old pair is kept.
        assert!(d.join("web-cert.pem.bak").exists());
        assert!(d.join("web-key.pem.bak").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_same_names_keep_the_certificate() {
        init();
        let d = dir("same");
        let n = names(&["remaldo.local", "lce.local", "192.168.1.5"]);
        let t = server_tls("", "", &d, &n).unwrap();
        let auto = t.auto.clone().unwrap();
        let first = shown(&t.config);
        assert_eq!(auto.refresh(&n).unwrap(), None);
        // Case and order do not matter.
        assert_eq!(
            auto.refresh(&names(&["LCE.local", "Remaldo.local", "192.168.1.5"]))
                .unwrap(),
            None
        );
        // A new address alone does not re-issue it (DHCP, browser prompts).
        assert_eq!(
            auto.refresh(&names(&["remaldo.local", "lce.local", "192.168.1.99"]))
                .unwrap(),
            None
        );
        assert_eq!(shown(&t.config), first);
        // A restart finds the same certificate again: a stable fingerprint.
        let again = server_tls("", "", &d, &n).unwrap();
        assert_eq!(shown(&again.config), first);
        assert!(!d.join("web-cert.pem.bak").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_certificate_carries_the_addresses_too() {
        init();
        let d = dir("ip");
        let t = server_tls("", "", &d, &names(&["remaldo.local", "192.168.1.5"])).unwrap();
        let der = shown(&t.config);
        // An IP address is stored as its four bytes in the SAN.
        assert!(der.windows(4).any(|w| w == [192, 168, 1, 5]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_pair_from_before_this_version_is_replaced_and_kept_as_backup() {
        init();
        let d = dir("legacy");
        std::fs::create_dir_all(&d).unwrap();
        // What the older driver left: a certificate for other names, no names file.
        let old = rcgen::generate_simple_self_signed(vec!["lce.local".to_string()]).unwrap();
        std::fs::write(d.join("web-cert.pem"), old.cert.pem()).unwrap();
        std::fs::write(d.join("web-key.pem"), old.key_pair.serialize_pem()).unwrap();
        let t = server_tls("", "", &d, &names(&["remaldo.local", "lce.local"])).unwrap();
        assert!(contains(&shown(&t.config), "remaldo.local"));
        assert_eq!(
            std::fs::read_to_string(d.join("web-cert.pem.bak")).unwrap(),
            old.cert.pem()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_broken_saved_pair_is_made_again_instead_of_stopping_the_driver() {
        init();
        let d = dir("broken");
        let n = names(&["remaldo.local", "lce.local"]);
        server_tls("", "", &d, &n).unwrap();
        std::fs::write(d.join("web-cert.pem"), "not a certificate").unwrap();
        let t = server_tls("", "", &d, &n).unwrap();
        assert!(contains(&shown(&t.config), "remaldo.local"));
        // A key that does not belong to the certificate is also replaced.
        let other = rcgen::generate_simple_self_signed(vec!["x.local".to_string()]).unwrap();
        std::fs::write(d.join("web-key.pem"), other.key_pair.serialize_pem()).unwrap();
        let t = server_tls("", "", &d, &n).unwrap();
        assert!(contains(&shown(&t.config), "remaldo.local"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_certificate_from_the_config_is_never_touched() {
        init();
        let d = dir("given");
        std::fs::create_dir_all(&d).unwrap();
        let mine = rcgen::generate_simple_self_signed(vec!["mine.example".to_string()]).unwrap();
        let (c, k) = (d.join("mine-cert.pem"), d.join("mine-key.pem"));
        std::fs::write(&c, mine.cert.pem()).unwrap();
        std::fs::write(&k, mine.key_pair.serialize_pem()).unwrap();
        let state = d.join("state");
        let t = server_tls(
            c.to_str().unwrap(),
            k.to_str().unwrap(),
            &state,
            &names(&["remaldo.local"]),
        )
        .unwrap();
        assert!(t.auto.is_none(), "nothing to follow the name");
        assert!(contains(&shown(&t.config), "mine.example"));
        assert!(
            !state.exists(),
            "no generated files next to a given certificate"
        );
        // A key that does not match is refused, as before.
        let other = rcgen::generate_simple_self_signed(vec!["x.local".to_string()]).unwrap();
        std::fs::write(&k, other.key_pair.serialize_pem()).unwrap();
        assert!(server_tls(c.to_str().unwrap(), k.to_str().unwrap(), &state, &[]).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_names_that_can_be_dns_names_are_used() {
        let w = wanted_names("Power store");
        assert!(!w.iter().any(|n| n.contains(' ')));
        assert!(w.contains(&"power-store.local".to_string()));
        assert!(w.contains(&"lce.local".to_string()));
        // Non-ASCII would have stopped the old code at start.
        let w = wanted_names("Källaren");
        assert!(w.iter().all(|n| n.is_ascii()));
        assert!(wanted_names("remaldo").contains(&"remaldo".to_string()));
        // Nothing usable at all: the fixed fallback name.
        assert_eq!(dns_names(&[]), vec![FALLBACK_NAME.to_string()]);
        assert_eq!(
            dns_names(&names(&["", " ", "10.0.0.1"])),
            vec![FALLBACK_NAME.to_string()]
        );
    }
}
