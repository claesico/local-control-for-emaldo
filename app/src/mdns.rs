// SPDX-License-Identifier: GPL-3.0-only
//
// Minimal mDNS responder: answers "<device name>.local" with this device's
// IPv4 addresses, so a browser can open https://remaldo.local without an IP
// address. The name is the device name from the settings, written as a host
// name label (lower case, letters, digits and hyphens).
//
// Only A records (and ANY) for that one name are answered; nothing else is
// advertised. The socket is shared with other responders (avahi, systemd-
// resolved) through SO_REUSEADDR / SO_REUSEPORT.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::unix::io::FromRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config;
use crate::telemetry;

const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const TTL_S: u32 = 120;
/// How often the device name and the addresses are read again.
const REFRESH: Duration = Duration::from_secs(30);

/// A device name as one DNS label: lower case letters, digits and hyphens,
/// at most 63 characters, no hyphen at either end. Empty when nothing usable
/// is left.
pub fn host_label(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if (c == ' ' || c == '-' || c == '_' || c == '.')
            && !out.ends_with('-')
            && !out.is_empty()
        {
            out.push('-');
        }
    }
    let out = out.trim_matches('-');
    out.chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

/// `<label>.local`, or `None` when the name holds no usable characters.
pub fn host_name(name: &str) -> Option<String> {
    let label = host_label(name);
    if label.is_empty() {
        None
    } else {
        Some(format!("{label}.local"))
    }
}

fn encode_name(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

/// The unsolicited announcement and the answer to a query: one A record per address.
pub fn build_answer(name: &str, addrs: &[Ipv4Addr]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&[0, 0]); // id
    p.extend_from_slice(&[0x84, 0x00]); // response, authoritative
    p.extend_from_slice(&[0, 0, 0, addrs.len() as u8, 0, 0, 0, 0]);
    let enc = encode_name(name);
    for a in addrs {
        p.extend_from_slice(&enc);
        p.extend_from_slice(&[0, 1]); // A
        p.extend_from_slice(&[0x80, 1]); // IN, cache flush
        p.extend_from_slice(&TTL_S.to_be_bytes());
        p.extend_from_slice(&[0, 4]);
        p.extend_from_slice(&a.octets());
    }
    p
}

/// Read a (possibly compressed) name at `pos`; returns it with the position after it.
fn read_name(msg: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *msg.get(pos)? as usize;
        if len == 0 {
            pos += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            let low = *msg.get(pos + 1)? as usize;
            if end.is_none() {
                end = Some(pos + 2);
            }
            pos = ((len & 0x3F) << 8) | low;
            jumps += 1;
            if jumps > 8 {
                return None;
            }
            continue;
        }
        let label = msg.get(pos + 1..pos + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        pos += 1 + len;
    }
    Some((labels.join("."), end.unwrap_or(pos)))
}

/// Does this packet ask for the A record of `name`?
pub fn asks_for(msg: &[u8], name: &str) -> bool {
    if msg.len() < 12 || msg[2] & 0x80 != 0 {
        return false; // too short, or a response
    }
    let questions = u16::from_be_bytes([msg[4], msg[5]]);
    let mut pos = 12;
    for _ in 0..questions {
        let Some((qname, next)) = read_name(msg, pos) else {
            return false;
        };
        let Some(rest) = msg.get(next..next + 4) else {
            return false;
        };
        let qtype = u16::from_be_bytes([rest[0], rest[1]]);
        let qclass = u16::from_be_bytes([rest[2], rest[3]]) & 0x7FFF;
        if qname == name && (qtype == 1 || qtype == 255) && (qclass == 1 || qclass == 255) {
            return true;
        }
        pos = next + 4;
    }
    false
}

/// This device's non-loopback IPv4 addresses on interfaces that are up.
pub(crate) fn local_addrs() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut cur = list;
        while !cur.is_null() {
            let ifa = &*cur;
            let up = ifa.ifa_flags & (libc::IFF_UP as u32) != 0
                && ifa.ifa_flags & (libc::IFF_LOOPBACK as u32) == 0;
            if up && !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_link_local() && !out.contains(&ip) {
                    out.push(ip);
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

/// A UDP socket on 5353 that can share the port with other responders.
fn open_socket() -> io::Result<UdpSocket> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let one: libc::c_int = 1;
        let size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let p = &one as *const libc::c_int as *const libc::c_void;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, p, size);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, p, size);
        let mut sin: libc::sockaddr_in = std::mem::zeroed();
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = MDNS_PORT.to_be();
        sin.sin_addr.s_addr = 0;
        let rc = libc::bind(
            fd,
            &sin as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        if rc != 0 {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(UdpSocket::from_raw_fd(fd))
    }
}

/// Start the responder in its own thread. A failure to open the socket is
/// reported once in the event log and the device runs without a .local name.
pub fn start(store: Arc<config::Store>, telem: Arc<telemetry::Store>) {
    std::thread::spawn(move || {
        let sock = match open_socket() {
            Ok(s) => s,
            Err(e) => {
                telem.add_event("warn", "mdns", format!("no .local name: {e}"));
                return;
            }
        };
        let _ = sock.set_multicast_loop_v4(false);
        let _ = sock.set_multicast_ttl_v4(255);
        let _ = sock.set_read_timeout(Some(Duration::from_secs(1)));
        let to = SocketAddrV4::new(MDNS_GROUP, MDNS_PORT);
        let mut joined: Vec<Ipv4Addr> = Vec::new();
        let mut name: Option<String> = None;
        let mut addrs: Vec<Ipv4Addr> = Vec::new();
        let mut last_refresh = Instant::now() - REFRESH;
        let mut buf = [0u8; 1500];
        loop {
            if last_refresh.elapsed() >= REFRESH {
                last_refresh = Instant::now();
                let new_name = host_name(&store.get().device.name);
                let new_addrs = local_addrs();
                for a in &new_addrs {
                    if !joined.contains(a) && sock.join_multicast_v4(&MDNS_GROUP, a).is_ok() {
                        joined.push(*a);
                    }
                }
                let changed = new_name != name || new_addrs != addrs;
                name = new_name;
                addrs = new_addrs;
                if changed {
                    if let Some(n) = &name {
                        telem.add_event(
                            "info",
                            "mdns",
                            format!("answering {n} with {} address(es)", addrs.len()),
                        );
                        if !addrs.is_empty() {
                            // Announce twice, as the protocol suggests, so caches learn the name at once.
                            let _ = sock.send_to(&build_answer(n, &addrs), to);
                            let _ = sock.send_to(&build_answer(n, &addrs), to);
                        }
                    }
                }
            }
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Some(name) = &name {
                        if !addrs.is_empty() && asks_for(&buf[..n], name) {
                            let _ = sock.send_to(&build_answer(name, &addrs), to);
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut p = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        p.extend_from_slice(&encode_name(name));
        p.extend_from_slice(&qtype.to_be_bytes());
        p.extend_from_slice(&[0, 1]);
        p
    }

    #[test]
    fn the_device_name_becomes_a_host_label() {
        assert_eq!(host_label("remaldo"), "remaldo");
        assert_eq!(host_label("Power Core"), "power-core");
        assert_eq!(host_label("  My_Battery.1 "), "my-battery-1");
        assert_eq!(host_label("--x--"), "x");
        assert_eq!(host_label("Köksbatteriet"), "kksbatteriet");
        assert_eq!(host_label("***"), "");
        assert_eq!(host_label(&"a".repeat(80)).len(), 63);
        assert_eq!(host_name("remaldo").as_deref(), Some("remaldo.local"));
        assert_eq!(host_name(""), None);
    }

    #[test]
    fn a_query_for_the_name_is_recognised() {
        assert!(asks_for(&query("remaldo.local", 1), "remaldo.local"));
        assert!(asks_for(&query("RemAldo.local", 255), "remaldo.local"));
        assert!(
            !asks_for(&query("remaldo.local", 28), "remaldo.local"),
            "AAAA is not answered"
        );
        assert!(!asks_for(&query("other.local", 1), "remaldo.local"));
        assert!(!asks_for(&[0, 1, 2], "remaldo.local"), "a short packet");
        let mut response = query("remaldo.local", 1);
        response[2] = 0x84;
        assert!(
            !asks_for(&response, "remaldo.local"),
            "a response is not a question"
        );
    }

    #[test]
    fn the_answer_carries_one_record_per_address() {
        let a = [Ipv4Addr::new(192, 168, 1, 7), Ipv4Addr::new(10, 0, 0, 2)];
        let p = build_answer("remaldo.local", &a);
        assert_eq!(&p[2..4], &[0x84, 0x00]);
        assert_eq!(u16::from_be_bytes([p[6], p[7]]), 2);
        assert!(p.ends_with(&[10, 0, 0, 2]));
        let name_len = encode_name("remaldo.local").len();
        assert_eq!(p.len(), 12 + 2 * (name_len + 10 + 4));
    }

    #[test]
    fn compressed_names_in_a_query_are_followed() {
        // Two questions; the second points back at the first name.
        let mut p = query("remaldo.local", 28);
        p[5] = 2;
        p.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1]);
        assert!(asks_for(&p, "remaldo.local"));
    }
}
