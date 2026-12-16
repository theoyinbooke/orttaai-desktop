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
    discover_with_hints(wait, &[])
}

/// Like [`discover`], also sending direct unicast UDP discovery probes to any
/// IPv4 addresses in `hint_hosts` (for example, a linked Mac's previously known
/// LAN IP). That reaches the Mac even on networks that drop LAN broadcasts and
/// mDNS multicast.
pub fn discover_with_hints(
    wait: Duration,
    hint_hosts: &[String],
) -> Result<Vec<DiscoveredMac>, String> {
    discover_inner(UDP_DISCOVERY_PORT, wait, hint_hosts, None, true)
}

/// Looks specifically for one already-linked Mac (matched by BOTH its
/// `mac_device_id` and its pinned public-key `fingerprint`), returning as soon
/// as it answers. Used by the sync engine to recover automatically when the
/// Mac's LAN IP or Link port changes.
pub fn discover_target(
    wait: Duration,
    mac_device_id: &str,
    fingerprint: &str,
    hint_hosts: &[String],
) -> Option<DiscoveredMac> {
    discover_target_on_port(
        UDP_DISCOVERY_PORT,
        wait,
        mac_device_id,
        fingerprint,
        hint_hosts,
        true,
    )
}

pub(crate) fn discover_target_on_port(
    udp_port: u16,
    wait: Duration,
    mac_device_id: &str,
    fingerprint: &str,
    hint_hosts: &[String],
    use_mdns: bool,
) -> Option<DiscoveredMac> {
    let target = (mac_device_id.to_string(), fingerprint.to_lowercase());
    let found = discover_inner(udp_port, wait, hint_hosts, Some(&target), use_mdns).ok()?;
    found
        .into_iter()
        .find(|m| m.mac_device_id == target.0 && m.fingerprint == target.1)
}

fn discover_inner(
    udp_port: u16,
    wait: Duration,
    hint_hosts: &[String],
    target: Option<&(String, String)>,
    use_mdns: bool,
) -> Result<Vec<DiscoveredMac>, String> {
    let (tx, rx) = mpsc::channel::<DiscoveredMac>();
    let mdns_handle = if use_mdns {
        let tx_mdns = tx.clone();
        std::thread::Builder::new()
            .name("orttaai-link-mdns".into())
            .spawn(move || discover_mdns(wait, tx_mdns))
            .ok()
    } else {
        None
    };

    let hints: Vec<Ipv4Addr> = hint_hosts
        .iter()
        .filter_map(|h| h.trim().parse::<Ipv4Addr>().ok())
        .filter(|ip| !ip.is_unspecified())
        .collect();
    let tx_udp = tx;
    let udp_handle = std::thread::Builder::new()
        .name("orttaai-link-udp".into())
        .spawn(move || discover_udp(udp_port, wait, &hints, tx_udp))
        .ok();

    let started = Instant::now();
    let mut found: Vec<DiscoveredMac> = Vec::new();
    let mut first_at: Option<Instant> = None;

    while started.elapsed() < wait {
        if let Some((want_id, want_fp)) = target {
            if found
                .iter()
                .any(|m| m.mac_device_id == *want_id && m.fingerprint == *want_fp)
            {
                break;
            }
        } else if first_at.is_some_and(|t| t.elapsed() > Duration::from_millis(900)) {
            break;
        }
        let left = wait
            .saturating_sub(started.elapsed())
            .min(Duration::from_millis(100));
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

/// Broadcast `"ORTTAAI_PING_1"` across every active local IPv4 interface
/// (using each interface's real subnet broadcast plus `255.255.255.255`), and
/// also send direct unicast probes to any previously known Mac IPv4 addresses.
/// Collects unicast JSON replies from Macs running Orttaai Link.
fn discover_udp(port: u16, wait: Duration, hints: &[Ipv4Addr], tx: mpsc::Sender<DiscoveredMac>) {
    let mut sockets: Vec<(UdpSocket, Vec<SocketAddr>)> = Vec::new();

    // Bind one socket per active LAN IPv4 interface so Windows actually sends
    // broadcasts out Wi-Fi even when a virtual adapter (Tailscale, WSL,
    // Hyper-V) holds the lowest route metric for 0.0.0.0.
    for iface in local_lan_ipv4_interfaces() {
        let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(iface.ip, 0)) else {
            continue;
        };
        let _ = sock.set_broadcast(true);
        let _ = sock.set_nonblocking(true);
        let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(iface.broadcast, port))];
        let limited = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port));
        if !targets.contains(&limited) {
            targets.push(limited);
        }
        sockets.push((sock, targets));
    }

    // Unbound socket for direct unicast hints (including loopback in tests and
    // Tailscale IPs) plus a fallback global broadcast.
    if let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) {
        let _ = sock.set_broadcast(true);
        let _ = sock.set_nonblocking(true);
        let mut targets: Vec<SocketAddr> = hints
            .iter()
            .map(|ip| SocketAddr::V4(SocketAddrV4::new(*ip, port)))
            .collect();
        for fallback in fallback_broadcast_targets(port) {
            if !targets.contains(&fallback) {
                targets.push(fallback);
            }
        }
        sockets.push((sock, targets));
    }

    if sockets.is_empty() {
        return;
    }

    let send_probes = |sockets: &[(UdpSocket, Vec<SocketAddr>)]| {
        for (sock, targets) in sockets {
            for target in targets {
                let _ = sock.send_to(UDP_PROBE_PAYLOAD, target);
            }
        }
    };

    let started = Instant::now();
    send_probes(&sockets);
    let mut last_probe = started;
    let mut probes_sent = 1u32;
    let mut buf = [0u8; 2048];

    while started.elapsed() < wait {
        if probes_sent < 3 && last_probe.elapsed() >= Duration::from_millis(400) {
            send_probes(&sockets);
            last_probe = Instant::now();
            probes_sent += 1;
        }
        let mut received_any = false;
        for (sock, _) in &sockets {
            loop {
                match sock.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        received_any = true;
                        if let Some(mac) = parse_udp_reply(&buf[..n], src) {
                            if tx.send(mac).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        if !received_any {
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LanInterface {
    ip: Ipv4Addr,
    broadcast: Ipv4Addr,
}

fn subnet_broadcast(ip: Ipv4Addr, mask: Ipv4Addr) -> Ipv4Addr {
    let ip_bits = u32::from_be_bytes(ip.octets());
    let mask_bits = u32::from_be_bytes(mask.octets());
    Ipv4Addr::from(ip_bits | !mask_bits)
}

fn is_lan_broadcast_candidate(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    // Skip unspecified, loopback, APIPA link-local, and Tailscale CGNAT (100.64/10).
    !ip.is_unspecified()
        && a != 127
        && !(a == 169 && b == 254)
        && !(a == 100 && (64..=127).contains(&b))
}

#[cfg(unix)]
fn local_lan_ipv4_interfaces() -> Vec<LanInterface> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a linked list pointer to `head`, freed below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return out;
    }
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: `cursor` walks the null-terminated list returned by `getifaddrs`.
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;
        let flags = entry.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: checking `sa_family` before reading as `sockaddr_in`.
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: `sa_family == AF_INET` guarantees a `sockaddr_in`.
        let addr_in = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(addr_in.sin_addr.s_addr.to_ne_bytes());
        if !is_lan_broadcast_candidate(ip) {
            continue;
        }
        let mask = if !entry.ifa_netmask.is_null()
            && unsafe { (*entry.ifa_netmask).sa_family as i32 } == libc::AF_INET
        {
            let mask_in = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in) };
            Ipv4Addr::from(mask_in.sin_addr.s_addr.to_ne_bytes())
        } else {
            Ipv4Addr::new(255, 255, 255, 0)
        };
        let broadcast = subnet_broadcast(ip, mask);
        let iface = LanInterface { ip, broadcast };
        if !out.contains(&iface) {
            out.push(iface);
        }
    }
    // SAFETY: `head` came from a successful `getifaddrs` call.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(windows)]
fn local_lan_ipv4_interfaces() -> Vec<LanInterface> {
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetIpAddrTable, MIB_IPADDRTABLE, MIB_IPADDR_DELETED, MIB_IPADDR_DISCONNECTED,
    };
    let mut out = Vec::new();
    let mut size: u32 = 0;
    // SAFETY: first call queries the required buffer size.
    let first = unsafe { GetIpAddrTable(None, &mut size, false) };
    if first != ERROR_INSUFFICIENT_BUFFER.0 || size == 0 {
        return out;
    }
    // Allocate properly aligned storage for MIB_IPADDRTABLE.
    let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
    let mut buf = vec![0u32; words];
    let table_ptr = buf.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
    // SAFETY: `buf` has at least `size` bytes and 4-byte alignment matching `MIB_IPADDRTABLE`.
    if unsafe { GetIpAddrTable(Some(table_ptr), &mut size, false) } != 0 {
        return out;
    }
    // SAFETY: `dwNumEntries` rows follow `table` inside the buffer filled by Windows.
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    let rows_ptr = unsafe {
        std::ptr::addr_of!((*table_ptr).table)
            .cast::<windows::Win32::NetworkManagement::IpHelper::MIB_IPADDRROW_XP>()
    };
    let max_rows = (buf.len() * std::mem::size_of::<u32>())
        .saturating_sub(std::mem::size_of::<u32>())
        / std::mem::size_of::<windows::Win32::NetworkManagement::IpHelper::MIB_IPADDRROW_XP>();
    let rows = unsafe { std::slice::from_raw_parts(rows_ptr, count.min(max_rows)) };
    for row in rows {
        let flags = row.wType as u32;
        if flags & (MIB_IPADDR_DELETED | MIB_IPADDR_DISCONNECTED) != 0 {
            continue;
        }
        // `dwAddr` and `dwMask` are stored in network byte order.
        let ip = Ipv4Addr::from(row.dwAddr.to_ne_bytes());
        if !is_lan_broadcast_candidate(ip) {
            continue;
        }
        let mask = Ipv4Addr::from(row.dwMask.to_ne_bytes());
        let broadcast = if mask.is_unspecified() {
            let [a, b, c, _] = ip.octets();
            Ipv4Addr::new(a, b, c, 255)
        } else {
            subnet_broadcast(ip, mask)
        };
        let iface = LanInterface { ip, broadcast };
        if !out.contains(&iface) {
            out.push(iface);
        }
    }
    out
}

#[cfg(not(any(unix, windows)))]
fn local_lan_ipv4_interfaces() -> Vec<LanInterface> {
    Vec::new()
}

fn fallback_broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];
    if let Ok(probe) = UdpSocket::bind("0.0.0.0:0") {
        if probe.connect("1.1.1.1:80").is_ok() {
            if let Ok(SocketAddr::V4(local)) = probe.local_addr() {
                if is_lan_broadcast_candidate(*local.ip()) {
                    let octets = local.ip().octets();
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

    #[test]
    fn subnet_broadcast_respects_actual_netmask_and_filters_non_lan() {
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(10, 0, 0, 215),
                Ipv4Addr::new(255, 255, 255, 0)
            ),
            Ipv4Addr::new(10, 0, 0, 255)
        );
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(172, 16, 4, 12),
                Ipv4Addr::new(255, 255, 252, 0)
            ),
            Ipv4Addr::new(172, 16, 7, 255)
        );
        assert_eq!(
            subnet_broadcast(
                Ipv4Addr::new(192, 168, 1, 130),
                Ipv4Addr::new(255, 255, 255, 128)
            ),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert!(is_lan_broadcast_candidate(Ipv4Addr::new(10, 0, 0, 215)));
        assert!(is_lan_broadcast_candidate(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(!is_lan_broadcast_candidate(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_lan_broadcast_candidate(Ipv4Addr::new(169, 254, 10, 1)));
        assert!(!is_lan_broadcast_candidate(Ipv4Addr::new(
            100, 127, 108, 97
        )));
    }

    #[test]
    fn discover_target_finds_updated_port_via_unicast_hint_and_ignores_wrong_fingerprint() {
        let responder = UdpSocket::bind("127.0.0.1:0").unwrap();
        responder
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let udp_port = responder.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            if let Ok((n, src)) = responder.recv_from(&mut buf) {
                if &buf[..n] == UDP_PROBE_PAYLOAD {
                    // First send a spoofed reply with matching id but wrong fingerprint.
                    let spoof = br#"{"id":"mac-real","name":"Fake","fp":"ffff","hosts":["127.0.0.1"],"port":49999,"linking":false}"#;
                    let _ = responder.send_to(spoof, src);
                    // Then send the real Mac's reply with the updated port.
                    let real = br#"{"id":"mac-real","name":"Mac Studio","fp":"aabb","hosts":["127.0.0.1"],"port":47822,"linking":false}"#;
                    let _ = responder.send_to(real, src);
                }
            }
        });
        let started = Instant::now();
        let found = discover_target_on_port(
            udp_port,
            Duration::from_secs(2),
            "mac-real",
            "aabb",
            &["127.0.0.1".into()],
            false,
        )
        .expect("target Mac should be discovered");
        assert_eq!(found.port, 47822);
        assert_eq!(found.fingerprint, "aabb");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "targeted discovery should exit immediately once the linked Mac answers"
        );
        let _ = handle.join();
    }
}
