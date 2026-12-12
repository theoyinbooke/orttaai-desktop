//! Finding Orttaai on a Mac on the home network (`docs/orttaai-link.md` §3).
//!
//! Runs two discovery paths in parallel and merges results by `mac_device_id`
//! and certificate fingerprint together:
//! 1. **Bonjour / mDNS** (`_orttaai._tcp.local.`) via `mdns-sd`.
//! 2. **UDP LAN broadcast probe** (`"ORTTAAI_PING_1"` to `255.255.255.255:47822`
//!    and each local IPv4 `/24` subnet broadcast), receiving a direct unicast
//!    JSON reply from the Mac's `LinkUdpDiscoveryResponder`. This succeeds on
//!    Windows Wi-Fi even when mDNS multicast (`224.0.0.251:5353`) is blocked by
//!    Windows Defender Firewall (Public Wi-Fi), `dnscache` port-5353 contention,
//!    or router Ethernet↔Wi-Fi multicast isolation.

use super::wire::{BONJOUR_TYPE, DEFAULT_PORT};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// UDP port the Mac's `LinkUdpDiscoveryResponder` listens on.
pub const UDP_DISCOVERY_PORT: u16 = 47822;
const UDP_PROBE_PAYLOAD: &[u8] = b"ORTTAAI_PING_1";

/// A Mac offering Orttaai Link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredMac {
    pub mac_device_id: String,
    pub name: String,
    pub fingerprint: String,
    /// LAN addresses, then the `.local` name.
    pub hosts: Vec<String>,
    pub port: u16,
    /// Its Link window is open, so a code works now.
    pub linking: bool,
}

#[derive(Debug, Deserialize)]
struct UdpReply {
    id: String,
    /// Optional: a reply without one leaves the name mDNS found.
    #[serde(default)]
    name: String,
    fp: String,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    linking: bool,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// Looks for Macs for up to `wait`, returning early once one is found and a
/// brief moment has passed for others to answer.
pub fn discover(wait: Duration) -> Result<Vec<DiscoveredMac>, String> {
    let (tx, rx) = mpsc::channel::<DiscoveredMac>();
    let tx_mdns = tx.clone();
    let tx_udp = tx;

    let mdns_handle = std::thread::Builder::new()
        .name("orttaai-link-mdns".into())
        .spawn(move || discover_mdns(wait, tx_mdns))
        .ok();

    let udp_handle = std::thread::Builder::new()
        .name("orttaai-link-udp".into())
        .spawn(move || discover_udp(UDP_DISCOVERY_PORT, wait, tx_udp))
        .ok();

    let started = Instant::now();
    let mut found: Vec<DiscoveredMac> = Vec::new();
    let mut first_at: Option<Instant> = None;

    while started.elapsed() < wait {
        if first_at.is_some_and(|t| t.elapsed() > Duration::from_millis(900)) {
            break;
        }
        let left = wait
            .saturating_sub(started.elapsed())
            .min(Duration::from_millis(200));
        match rx.recv_timeout(left) {
            Ok(mac) => {
                merge_mac(&mut found, mac);
                first_at.get_or_insert_with(Instant::now);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Drain any already-queued replies without blocking on background threads.
    while let Ok(mac) = rx.try_recv() {
        merge_mac(&mut found, mac);
    }
    drop(mdns_handle);
    drop(udp_handle);
    Ok(named(found))
}

/// Fold a reply into what's been found. Replies are the same Mac only when
/// both its device id and its certificate fingerprint match: a reply naming a
/// known Mac's id with another fingerprint (a spoofed UDP answer, say) is kept
/// apart, so it can't add its addresses to the real Mac. A reply without a
/// name leaves the name already found (mDNS's) alone.
fn merge_mac(found: &mut Vec<DiscoveredMac>, incoming: DiscoveredMac) {
    if let Some(existing) = found.iter_mut().find(|m| {
        m.mac_device_id == incoming.mac_device_id && m.fingerprint == incoming.fingerprint
    }) {
        for host in incoming.hosts {
            if !host.is_empty() && !existing.hosts.contains(&host) {
                existing.hosts.push(host);
            }
        }
        if incoming.linking {
            existing.linking = true;
        }
        if !incoming.name.is_empty() {
            existing.name = incoming.name;
        }
        if incoming.port > 0 {
            existing.port = incoming.port;
        }
    } else {
        found.push(incoming);
    }
}

/// Macs that never said their name are shown as "Mac".
fn named(mut found: Vec<DiscoveredMac>) -> Vec<DiscoveredMac> {
    for mac in &mut found {
        if mac.name.trim().is_empty() {
            mac.name = "Mac".into();
        }
    }
    found
}

fn discover_mdns(wait: Duration, tx: mpsc::Sender<DiscoveredMac>) {
    let Ok(daemon) = ServiceDaemon::new() else {
        return;
    };
    let Ok(receiver) = daemon.browse(BONJOUR_TYPE) else {
        let _ = daemon.shutdown();
        return;
    };
    let started = Instant::now();
    while started.elapsed() < wait {
        let left = wait
            .saturating_sub(started.elapsed())
            .min(Duration::from_millis(250));
        let Ok(event) = receiver.recv_timeout(left) else {
            continue;
        };
        if let ServiceEvent::ServiceResolved(info) = event {
            let txt = |key: &str| info.get_property_val_str(key).map(str::to_string);
            let (Some(id), Some(fingerprint)) = (txt("id"), txt("fp")) else {
                continue;
            };
            let mut hosts: Vec<String> = txt("ips")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            for address in info.get_addresses() {
                let text = address.to_string();
                if address.is_ipv4() && !hosts.contains(&text) {
                    hosts.push(text);
                }
            }
            if let Some(local) = txt("host").filter(|h| !h.is_empty()) {
                if !hosts.contains(&local) {
                    hosts.push(local);
                }
            }
            let instance = info
                .get_fullname()
                .split("._orttaai")
                .next()
                .unwrap_or("Mac")
                .replace("\\032", " ");
            let mac = DiscoveredMac {
                mac_device_id: id,
                name: instance,
                fingerprint: fingerprint.to_lowercase(),
                hosts,
                port: txt("port").and_then(|p| p.parse().ok()).unwrap_or_else(|| {
                    if info.get_port() > 0 {
                        info.get_port()
                    } else {
                        DEFAULT_PORT
                    }
                }),
                linking: txt("pair").as_deref() == Some("1"),
            };
            if tx.send(mac).is_err() {
                break;
            }
        }
    }
    let _ = daemon.shutdown();
}

/// Broadcast `"ORTTAAI_PING_1"` to `255.255.255.255:<port>` (plus directed
/// subnet broadcasts for every local IPv4 interface) and collect unicast JSON
/// replies from Macs running Orttaai Link.
fn discover_udp(port: u16, wait: Duration, tx: mpsc::Sender<DiscoveredMac>) {
    let Ok(socket) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) else {
        return;
    };
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));

    let targets = broadcast_targets(port);
    let send_probes = |sock: &UdpSocket| {
        for target in &targets {
            let _ = sock.send_to(UDP_PROBE_PAYLOAD, target);
        }
    };

    let started = Instant::now();
    send_probes(&socket);
    let mut last_probe = started;
    let mut probes_sent = 1u32;
    let mut buf = [0u8; 2048];

    while started.elapsed() < wait {
        if probes_sent < 3 && last_probe.elapsed() >= Duration::from_millis(450) {
            send_probes(&socket);
            last_probe = Instant::now();
            probes_sent += 1;
        }
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Some(mac) = parse_udp_reply(&buf[..n], src) {
                    if tx.send(mac).is_err() {
                        break;
                    }
                }
            }
            Err(_) => continue,
        }
    }
}

fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];
    // Also probe the primary outbound LAN interface's /24 broadcast address:
    // Windows often ignores 255.255.255.255 on secondary/Wi-Fi adapters when
    // virtual adapters (WSL/Hyper-V/Tailscale) have lower route metrics.
    if let Ok(probe) = UdpSocket::bind("0.0.0.0:0") {
        if probe.connect("1.1.1.1:80").is_ok() {
            if let Ok(SocketAddr::V4(local)) = probe.local_addr() {
                let octets = local.ip().octets();
                if octets[0] != 127 && octets[0] != 169 {
                    let directed = SocketAddr::V4(SocketAddrV4::new(
                        Ipv4Addr::new(octets[0], octets[1], octets[2], 255),
                        port,
                    ));
                    if !targets.contains(&directed) {
                        targets.push(directed);
                    }
                }
            }
        }
    }
    targets
}

fn parse_udp_reply(bytes: &[u8], sender: SocketAddr) -> Option<DiscoveredMac> {
    let reply: UdpReply = serde_json::from_slice(bytes).ok()?;
    if reply.id.is_empty() || reply.fp.is_empty() {
        return None;
    }
    let mut hosts = Vec::new();
    // Put the exact IP that answered first: it is guaranteed reachable from this PC.
    if let IpAddr::V4(v4) = sender.ip() {
        if !v4.is_unspecified() && !v4.is_loopback() {
            hosts.push(v4.to_string());
        }
    }
    for h in reply.hosts {
        if !h.is_empty() && !hosts.contains(&h) {
            hosts.push(h);
        }
    }
    Some(DiscoveredMac {
        mac_device_id: reply.id,
        // Empty when it gave none: `merge_mac` then keeps a name mDNS found,
        // and `named` shows "Mac" only if nothing named it.
        name: reply.name.trim().to_string(),
        fingerprint: reply.fp.to_lowercase(),
        hosts,
        port: if reply.port > 0 {
            reply.port
        } else {
            DEFAULT_PORT
        },
        linking: reply.linking,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_reply_puts_reachable_sender_ip_first_and_merges_hosts() {
        let json = br#"{"id":"mac-1","name":"Studio","fp":"AABB","hosts":["10.0.0.82","Studio.local"],"port":47821,"linking":true}"#;
        let sender = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 82), 47822));
        let mac = parse_udp_reply(json, sender).expect("parse reply");
        assert_eq!(mac.mac_device_id, "mac-1");
        assert_eq!(mac.fingerprint, "aabb");
        assert_eq!(mac.hosts, vec!["10.0.0.82", "Studio.local"]);
        assert!(mac.linking);

        let mut list = vec![mac];
        merge_mac(
            &mut list,
            DiscoveredMac {
                mac_device_id: "mac-1".into(),
                name: "Studio".into(),
                fingerprint: "aabb".into(),
                hosts: vec!["10.0.0.99".into()],
                port: 47821,
                linking: false,
            },
        );
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].hosts,
            vec!["10.0.0.82", "Studio.local", "10.0.0.99"]
        );
        assert!(list[0].linking);
    }

    fn mdns_studio() -> DiscoveredMac {
        DiscoveredMac {
            mac_device_id: "mac-1".into(),
            name: "Ada's Studio".into(),
            fingerprint: "aabb".into(),
            hosts: vec!["10.0.0.82".into(), "Studio.local".into()],
            port: 47821,
            linking: false,
        }
    }

    #[test]
    fn a_reply_with_another_fingerprint_stays_apart_from_the_real_mac() {
        let mut list = vec![mdns_studio()];
        // Someone else on the network answers with the real Mac's id.
        let spoof = br#"{"id":"mac-1","name":"Ada's Studio","fp":"EEFF","hosts":["10.0.0.66"],"port":47821,"linking":true}"#;
        let sender = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 66), 47822));
        merge_mac(&mut list, parse_udp_reply(spoof, sender).unwrap());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], mdns_studio(), "the real Mac's entry is untouched");
        assert_eq!(list[1].fingerprint, "eeff");
        assert_eq!(list[1].hosts, vec!["10.0.0.66"]);
    }

    #[test]
    fn a_nameless_reply_keeps_the_mdns_name() {
        let sender = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 82), 47822));
        let mut list = vec![mdns_studio()];
        for nameless in [
            &br#"{"id":"mac-1","fp":"AABB","hosts":["10.0.0.90"]}"#[..],
            &br#"{"id":"mac-1","name":"","fp":"AABB"}"#[..],
        ] {
            merge_mac(&mut list, parse_udp_reply(nameless, sender).unwrap());
        }
        let list = named(list);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Ada's Studio");
        assert!(list[0].hosts.contains(&"10.0.0.90".to_string()));

        // Only a Mac nothing named is shown as "Mac"; a later name wins.
        let mut list = Vec::new();
        merge_mac(
            &mut list,
            parse_udp_reply(br#"{"id":"mac-2","fp":"CC"}"#, sender).unwrap(),
        );
        assert_eq!(named(list.clone())[0].name, "Mac");
        merge_mac(
            &mut list,
            DiscoveredMac {
                mac_device_id: "mac-2".into(),
                name: "Office".into(),
                fingerprint: "cc".into(),
                hosts: Vec::new(),
                port: 47821,
                linking: false,
            },
        );
        assert_eq!(named(list)[0].name, "Office");
    }
}
