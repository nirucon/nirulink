//! Addresses: `serve` binds only to this machine's Tailscale addresses, and
//! `handoff` connects only to a peer's.
//!
//! Tests run both ends on one machine. `NIRULINK_TEST_BIND` (serve) and
//! `NIRULINK_TEST_PEER` (handoff) name an address to use instead, and they
//! are honoured only for a loopback address: they can never make `serve`
//! listen on a LAN or public address. A loopback connection still goes
//! through `whois`, which a real tailscaled answers with "unknown", so the
//! override alone lets nobody in.

use crate::localapi::{PeerStatus, Status};
use crate::Result;
use std::net::{IpAddr, SocketAddr};

/// 100.64.0.0/10 (Tailscale's CGNAT range) or fd7a:115c:a1e0::/48.
pub fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// A test override: a socket address that must be loopback.
pub fn loopback_override(var: &str) -> Result<Option<SocketAddr>> {
    let Some(value) = std::env::var_os(var) else {
        return Ok(None);
    };
    let value = value.to_string_lossy();
    let addr: SocketAddr = value
        .parse()
        .map_err(|_| format!("{var}={value} is not an address:port"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("{var} is for tests and takes a loopback address only").into());
    }
    Ok(Some(addr))
}

/// Where `serve` listens: each Tailscale address of this machine on `port`.
pub fn listen_addrs(status: &Status, port: u16) -> Result<Vec<SocketAddr>> {
    if let Some(addr) = loopback_override("NIRULINK_TEST_BIND")? {
        return Ok(vec![addr]);
    }
    tailscale_addrs(&status.self_, port)
}

/// The Tailscale addresses of a node, IPv4 first. Anything outside the
/// Tailscale ranges is dropped, whatever the LocalAPI says.
pub fn tailscale_addrs(node: &PeerStatus, port: u16) -> Result<Vec<SocketAddr>> {
    let mut addrs: Vec<SocketAddr> = node
        .ips()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .filter(|ip| is_tailscale(*ip))
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    addrs.sort_by_key(|a| a.is_ipv6());
    if addrs.is_empty() {
        return Err("no Tailscale address (is Tailscale up?)".into());
    }
    Ok(addrs)
}

/// A test override per peer: `NIRULINK_TEST_PEERS` holds
/// `STABLEID=127.0.0.1:PORT` words; loopback addresses only, like
/// `NIRULINK_TEST_PEER`.
fn per_peer_override(id: &str) -> Result<Option<SocketAddr>> {
    let Some(value) = std::env::var_os("NIRULINK_TEST_PEERS") else {
        return Ok(None);
    };
    let value = value.to_string_lossy();
    for word in value.split_whitespace() {
        let Some((peer, addr)) = word.split_once('=') else {
            continue;
        };
        if peer != id {
            continue;
        }
        let addr: SocketAddr = addr
            .parse()
            .map_err(|_| format!("NIRULINK_TEST_PEERS: {addr} is not an address:port"))?;
        if !addr.ip().is_loopback() {
            return Err(
                "NIRULINK_TEST_PEERS is for tests and takes loopback addresses only".into(),
            );
        }
        return Ok(Some(addr));
    }
    Ok(None)
}

/// Where `handoff` connects for `peer`.
pub fn peer_addrs(peer: &PeerStatus, port: u16) -> Result<Vec<SocketAddr>> {
    if let Some(addr) = per_peer_override(&peer.id)? {
        return Ok(vec![addr]);
    }
    if let Some(addr) = loopback_override("NIRULINK_TEST_PEER")? {
        return Ok(vec![addr]);
    }
    tailscale_addrs(peer, port)
}

/// Connect to the first of `addrs` that answers within `timeout`.
pub fn connect(addrs: &[SocketAddr], timeout: std::time::Duration) -> Option<std::net::TcpStream> {
    addrs
        .iter()
        .find_map(|a| std::net::TcpStream::connect_timeout(a, timeout).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tailscale_ranges_count() {
        for ok in [
            "100.64.0.1",
            "100.127.255.254",
            "100.101.2.3",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(is_tailscale(ok.parse().unwrap()), "{ok}");
        }
        for no in [
            "100.63.255.255",
            "100.128.0.1",
            "192.168.1.2",
            "0.0.0.0",
            "127.0.0.1",
            "::",
            "::1",
            "fd7a:115c:a1e1::1",
            "fe80::1",
        ] {
            assert!(!is_tailscale(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn addresses_outside_tailscale_are_dropped() {
        let node = PeerStatus {
            tailscale_ips: Some(vec![
                "fd7a:115c:a1e0::5".into(),
                "192.168.1.5".into(),
                "0.0.0.0".into(),
                "100.70.1.5".into(),
                "junk".into(),
            ]),
            ..Default::default()
        };
        let addrs = tailscale_addrs(&node, 47832).unwrap();
        assert_eq!(
            addrs,
            vec![
                "100.70.1.5:47832".parse().unwrap(),
                "[fd7a:115c:a1e0::5]:47832".parse().unwrap()
            ]
        );
        let lan_only = PeerStatus {
            tailscale_ips: Some(vec!["192.168.1.5".into()]),
            ..Default::default()
        };
        assert!(tailscale_addrs(&lan_only, 1).is_err());
    }

    #[test]
    fn the_test_override_is_loopback_only() {
        // One test owns these variables, so parallel tests cannot race.
        std::env::set_var("NIRULINK_TEST_OVERRIDE_PROBE", "127.0.0.1:4000");
        assert_eq!(
            loopback_override("NIRULINK_TEST_OVERRIDE_PROBE").unwrap(),
            Some("127.0.0.1:4000".parse().unwrap())
        );
        std::env::set_var("NIRULINK_TEST_OVERRIDE_PROBE", "[::1]:4000");
        assert!(loopback_override("NIRULINK_TEST_OVERRIDE_PROBE")
            .unwrap()
            .is_some());
        for bad in [
            "0.0.0.0:4000",
            "192.168.1.2:4000",
            "100.64.0.1:4000",
            "[::]:4000",
            "nonsense",
        ] {
            std::env::set_var("NIRULINK_TEST_OVERRIDE_PROBE", bad);
            assert!(
                loopback_override("NIRULINK_TEST_OVERRIDE_PROBE").is_err(),
                "{bad}"
            );
        }
        std::env::remove_var("NIRULINK_TEST_OVERRIDE_PROBE");
        assert_eq!(
            loopback_override("NIRULINK_TEST_OVERRIDE_PROBE").unwrap(),
            None
        );
        // Per peer: loopback only, and only for the peer it names.
        std::env::set_var("NIRULINK_TEST_PEERS", "nA=127.0.0.1:4001 nB=127.0.0.1:4002");
        assert_eq!(
            per_peer_override("nB").unwrap(),
            Some("127.0.0.1:4002".parse().unwrap())
        );
        assert_eq!(per_peer_override("nC").unwrap(), None);
        std::env::set_var("NIRULINK_TEST_PEERS", "nA=100.64.0.1:4001");
        assert!(per_peer_override("nA").is_err());
        std::env::remove_var("NIRULINK_TEST_PEERS");
        assert_eq!(per_peer_override("nA").unwrap(), None);
    }
}
