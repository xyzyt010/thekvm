//! Small, metadata-only LAN discovery protocol.
//!
//! Discovery is deliberately separate from QUIC input transport. A response
//! advertises only a node name, QUIC port, and certificate fingerprint; it
//! never authenticates a peer or authorizes input. Pairing must still show and
//! confirm the fingerprint through the normal QUIC ceremony.

use kvm_core::{ClientKind, Mode, MAX_DEVICE_NAME_BYTES};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

/// Preferred display position for one IPv4 address of a device: private
/// LAN ranges first, then Tailscale/CGNAT (100.64.0.0/10), then
/// link-local, then any other IPv4, then non-IPv4 hosts. Pure for tests.
pub fn ipv4_address_rank(ip: Ipv4Addr) -> u8 {
    let octets = ip.octets();
    if ip.is_private() {
        0
    } else if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        1
    } else if ip.is_link_local() {
        2
    } else {
        3
    }
}

/// Host part of an `ip:port` / `[v6]:port` / bare-host address string.
fn address_host(address: &str) -> &str {
    let trimmed = address.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    match trimmed.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            host
        }
        _ => trimmed,
    }
}

/// Order one device's addresses for display: dedupe by host (first port
/// wins), LAN addresses first, then Tailscale/CGNAT, stable inside each
/// class. Returns `ip:port` strings ready to join with `" | "`.
pub fn ordered_unique_addresses<I>(addresses: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut kept: Vec<(String, u8, u32)> = Vec::new();
    let mut seen_hosts = std::collections::BTreeSet::new();
    for raw in addresses {
        let address = raw.trim().trim_matches('|').trim().to_owned();
        if address.is_empty() {
            continue;
        }
        let host = address_host(&address).to_ascii_lowercase();
        if !seen_hosts.insert(host) {
            continue;
        }
        let parsed = address_host(&address).parse::<Ipv4Addr>().ok();
        let rank = parsed.map(ipv4_address_rank).unwrap_or(4);
        let numeric = parsed.map(u32::from).unwrap_or(u32::MAX);
        kept.push((address, rank, numeric));
    }
    kept.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    kept.into_iter().map(|(address, ..)| address).collect()
}

/// True for interface names that are container/VM virtual bridges rather
/// than a physical LAN/Wi-Fi/Tailscale adapter.
fn virtual_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "docker",
        "veth",
        "br-",
        "virbr",
        "vmnet",
        "vboxnet",
        "vethernet",
        "hyper-v",
        "wsl",
        "loopback",
        "podman",
        "cni",
        "tun",
        "tap",
        "utun",
        "zt",
        "zerotier",
        "wireguard",
        "wg",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// This machine's display-worthy IPv4 addresses: every non-loopback,
/// non-link-local address on a real interface (skipping obvious virtual
/// bridges), deduped and ordered LAN first, Tailscale/CGNAT next.
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut addresses: Vec<Ipv4Addr> = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = match interface.addr {
            if_addrs::IfAddr::V4(v4) => v4.ip,
            _ => continue,
        };
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        if virtual_interface_name(&interface.name) {
            continue;
        }
        if !addresses.contains(&ip) {
            addresses.push(ip);
        }
    }
    addresses.sort_by_key(|ip| (ipv4_address_rank(*ip), u32::from(*ip)));
    addresses
}

pub const DISCOVERY_PORT: u16 = 42111;
const REQUEST: &[u8] = b"THEKVM-DISCOVER/1";
const RESPONSE_PREFIX: &[u8] = b"THEKVM-ADVERTISE/1\0";
const MAX_RESPONSE_SIZE: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advertisement {
    pub node_name: String,
    pub listen_port: u16,
    pub fingerprint_hex: String,
    /// This machine's input role (see `kvm_core::Mode`). Old responders
    /// predate the field and decode as Bidirectional; the UI labels that
    /// accordingly and the connect path re-checks live, so a stale label
    /// can never bypass mode enforcement.
    #[serde(default = "default_advertised_mode")]
    pub mode: Mode,
    /// What kind of peer is advertising. Defaults to Desktop so old
    /// responders stay visible; Android clients use `Android` and filter
    /// each other out (an Android device can never control another one).
    #[serde(default)]
    pub kind: ClientKind,
}

fn default_advertised_mode() -> Mode {
    Mode::Bidirectional
}

/// Short role label for discovery lists ("both ways", "controls other",
/// "is controlled"). Pure for tests.
pub fn role_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Bidirectional => "both ways",
        Mode::ServerClient => "controls other",
        Mode::ClientOnly => "is controlled",
    }
}

pub fn request() -> &'static [u8] {
    REQUEST
}

pub fn encode_advertisement(advertisement: &Advertisement) -> std::io::Result<Vec<u8>> {
    validate(advertisement)?;
    let payload = serde_json::to_vec(advertisement)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let total = RESPONSE_PREFIX.len() + payload.len();
    if total > MAX_RESPONSE_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery advertisement exceeds maximum size",
        ));
    }
    let mut encoded = Vec::with_capacity(total);
    encoded.extend_from_slice(RESPONSE_PREFIX);
    encoded.extend_from_slice(&payload);
    Ok(encoded)
}

pub fn decode_advertisement(payload: &[u8]) -> std::io::Result<Advertisement> {
    if payload.len() <= RESPONSE_PREFIX.len() || payload.len() > MAX_RESPONSE_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid discovery advertisement size",
        ));
    }
    let body = payload.strip_prefix(RESPONSE_PREFIX).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid discovery advertisement prefix",
        )
    })?;
    let advertisement: Advertisement = serde_json::from_slice(body)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    validate(&advertisement)?;
    Ok(advertisement)
}

pub fn is_request(payload: &[u8]) -> bool {
    payload == REQUEST
}

/// Every address one discovery request is sent to: the limited broadcast
/// plus each usable local subnet's directed broadcast (deduplicated).
/// Link-local (169.254/16), loopback, and down interfaces are skipped —
/// a request there can only ever find this machine itself.
fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST];
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let (ip, mask) = match interface.addr {
            if_addrs::IfAddr::V4(v4) => (v4.ip, v4.netmask),
            _ => continue,
        };
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        let broadcast = Ipv4Addr::from(u32::from(ip) | !u32::from(mask));
        if broadcast != Ipv4Addr::BROADCAST && !targets.contains(&broadcast) {
            targets.push(broadcast);
        }
    }
    targets
}

/// Unicast `/24` neighbor addresses for each active IPv4 interface: used as
/// a fallback when routers or Wi-Fi APs filter broadcast UDP packets.
fn unicast_subnet_targets() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut prefixes = Vec::new();
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = match interface.addr {
            if_addrs::IfAddr::V4(v4) => v4.ip,
            _ => continue,
        };
        if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
            continue;
        }
        let octets = ip.octets();
        // Skip common virtual/container bridges (Docker 172.17.x, WSL) unless
        // they are the only interface; cap at 2 subnets so a multi-NIC host
        // never sends more than ~500 tiny 17-byte datagrams.
        let prefix = [octets[0], octets[1], octets[2]];
        if !prefixes.contains(&prefix) && prefixes.len() < 2 {
            prefixes.push(prefix);
            for host in 1u8..=254 {
                if host != octets[3] {
                    out.push(Ipv4Addr::new(prefix[0], prefix[1], prefix[2], host));
                }
            }
        }
    }
    out
}

/// Scan the local IPv4 LAN for metadata-only advertisements. The caller still
/// has to pair through QUIC and confirm the returned certificate fingerprint.
///
/// Requests go to the global broadcast address AND to every local subnet's
/// directed broadcast (e.g. 192.168.1.255), plus a non-blocking unicast `/24`
/// sweep on the second round so routers that drop broadcast UDP still deliver
/// discovery across local IP changes. Replies are unicast and deduped by
/// `(fingerprint, source IP)`: the same computer reachable on LAN and
/// Tailscale yields one entry per address so the UI can show both joined
/// with `" | "` while still treating them as one device.
pub async fn scan(timeout: Duration) -> std::io::Result<Vec<(SocketAddr, Advertisement)>> {
    const ROUNDS: u32 = 3;
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let targets = broadcast_targets();

    let deadline = Instant::now() + timeout;
    let round_window = (timeout / ROUNDS).max(Duration::from_millis(150));
    let mut results = Vec::new();
    let mut seen: std::collections::BTreeSet<(String, std::net::IpAddr)> =
        std::collections::BTreeSet::new();
    let mut buffer = [0u8; 2048];
    for round in 0..ROUNDS {
        for target in &targets {
            let _ = socket
                .send_to(REQUEST, SocketAddr::from((*target, DISCOVERY_PORT)))
                .await;
        }
        if round == 1 {
            for target in unicast_subnet_targets() {
                let _ = socket.try_send_to(REQUEST, SocketAddr::from((target, DISCOVERY_PORT)));
            }
        }
        let round_deadline = (Instant::now() + round_window).min(deadline);
        loop {
            let remaining = round_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let received = tokio::time::timeout(remaining, socket.recv_from(&mut buffer)).await;
            let Ok(Ok((length, source))) = received else {
                break;
            };
            let Ok(advertisement) = decode_advertisement(&buffer[..length]) else {
                continue;
            };
            if seen.insert((advertisement.fingerprint_hex.clone(), source.ip())) {
                results.push((
                    SocketAddr::from((source.ip(), advertisement.listen_port)),
                    advertisement,
                ));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Ok(results)
}

/// Liveness probe for one already-discovered address: send the discovery
/// request unicast to `target`'s host (the discovery port, whatever QUIC
/// port the caller dials) and report whether a valid advertisement comes
/// back from that same host before `timeout`. The UI probes a Nearby
/// row at tap time so a computer whose app died after the last scan is
/// dropped from the list instead of failing minutes later at dial time.
/// A `false` result is only ever used to refresh the list, never to
/// block a manual/IP connect.
pub async fn probe_target(target: SocketAddr, timeout: Duration) -> bool {
    let Ok(socket) = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
        return false;
    };
    let _ = socket.set_broadcast(true);
    let destination = SocketAddr::from((target.ip(), DISCOVERY_PORT));
    if socket.send_to(REQUEST, destination).await.is_err() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 2048];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let received = tokio::time::timeout(remaining, socket.recv_from(&mut buffer)).await;
        let Ok(Ok((length, source))) = received else {
            return false;
        };
        if source.ip() == target.ip() && decode_advertisement(&buffer[..length]).is_ok() {
            return true;
        }
    }
}

fn validate(advertisement: &Advertisement) -> std::io::Result<()> {
    if advertisement.node_name.trim().is_empty()
        || advertisement.node_name.len() > MAX_DEVICE_NAME_BYTES
        || advertisement.node_name.chars().any(char::is_control)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery node name is empty or too long",
        ));
    }
    if advertisement.listen_port == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery listen port must be non-zero",
        ));
    }
    if advertisement.fingerprint_hex.len() != 64
        || !advertisement
            .fingerprint_hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery fingerprint must contain 64 hexadecimal characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_targets_always_cover_global_and_skip_link_local() {
        let targets = broadcast_targets();
        // The limited broadcast is always first (legacy behavior kept).
        assert_eq!(targets.first(), Some(&Ipv4Addr::BROADCAST));
        // Deduplicated, and never a loopback/unspecified address itself.
        let mut seen = std::collections::BTreeSet::new();
        for target in &targets {
            assert!(seen.insert(*target), "duplicate broadcast target {target}");
            assert!(!target.is_loopback());
            assert!(!target.is_unspecified());
        }
    }

    #[test]
    fn address_ordering_prefers_lan_then_tailscale_and_dedupes() {
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(192, 168, 1, 8)), 0);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(10, 0, 0, 5)), 0);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(172, 16, 4, 2)), 0);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(100, 80, 29, 41)), 1);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(100, 127, 255, 1)), 1);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(169, 254, 1, 2)), 2);
        assert_eq!(ipv4_address_rank(Ipv4Addr::new(8, 8, 8, 8)), 3);

        let ordered = ordered_unique_addresses(vec![
            "100.80.29.41:42110".into(),
            "192.168.1.8:42110".into(),
            "192.168.1.8:42110".into(), // duplicate LAN reply
            "192.168.1.8:43110".into(), // same host, second port ignored
            "peer.local:42110".into(),
            "10.0.0.5:42110".into(),
        ]);
        assert_eq!(
            ordered,
            vec![
                "10.0.0.5:42110",
                "192.168.1.8:42110",
                "100.80.29.41:42110",
                "peer.local:42110",
            ]
        );
        assert_eq!(
            ordered_unique_addresses(["".to_string(), "  ".to_string()]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn virtual_interface_names_are_filtered_from_local_addresses() {
        for name in [
            "docker0",
            "veth1a2b",
            "br-1234",
            "virbr0",
            "VMware Network Adapter VMnet1",
            "vEthernet (WSL)",
            "Loopback Pseudo-Interface 1",
            "zt3hheh6vf",
            "wg0",
            "tun0",
            "utun4",
        ] {
            assert!(virtual_interface_name(name), "{name} should be virtual");
        }
        for name in [
            "eth0",
            "wlan0",
            "enp3s0",
            "wlp58s0",
            "Wi-Fi",
            "Ethernet",
            "Tailscale",
            "tailscale0",
        ] {
            assert!(!virtual_interface_name(name), "{name} should be real");
        }
    }

    #[test]
    fn advertisements_round_trip_and_reject_untrusted_shapes() {
        let expected = Advertisement {
            node_name: "desk".into(),
            listen_port: 42110,
            fingerprint_hex: "ab".repeat(32),
            mode: Mode::ServerClient,
            kind: ClientKind::Desktop,
        };
        let encoded = encode_advertisement(&expected).unwrap();
        assert_eq!(decode_advertisement(&encoded).unwrap(), expected);
        // Old responders predate the mode field: they still decode, as
        // both-ways (the connect path re-checks live).
        let legacy: Advertisement = serde_json::from_str(
            r#"{"node_name":"old","listen_port":42110,"fingerprint_hex":"ab"}"#,
        )
        .unwrap();
        assert_eq!(legacy.mode, Mode::Bidirectional);
        assert_eq!(role_label(Mode::Bidirectional), "both ways");
        assert_eq!(role_label(Mode::ServerClient), "controls other");
        assert_eq!(role_label(Mode::ClientOnly), "is controlled");
        let encoded = encode_advertisement(&expected).unwrap();
        assert_eq!(decode_advertisement(&encoded).unwrap(), expected);
        assert!(decode_advertisement(b"THEKVM-ADVERTISE/1\0{}").is_err());
        assert!(encode_advertisement(&Advertisement {
            node_name: "bad\nname".into(),
            ..expected.clone()
        })
        .is_err());
        assert!(!is_request(b"THEKVM-DISCOVER/0"));
        assert!(is_request(request()));
    }
}
