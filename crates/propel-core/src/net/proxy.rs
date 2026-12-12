//! The HAProxy PROXY protocol, version 2 (binary): the header a forwarder with
//! `proxy_protocol` sends the guest before anything else on a game-port connection, so the
//! server sees each player's real address instead of the slot's host side (which every client
//! shares, and per-IP throttles and bans would lump together). Off by default: a server set to
//! expect it (Paper's `proxies.proxy-protocol: true`) refuses a connection without one.

use std::net::{IpAddr, SocketAddr};

/// The 12-byte signature every v2 header starts with.
pub const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// Version 2, command PROXY.
const VERSION_PROXY: u8 = 0x21;
/// TCP over IPv4 / IPv6.
const TCP4: u8 = 0x11;
const TCP6: u8 = 0x21;

fn v6(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(a) => a.to_ipv6_mapped().octets(),
        IpAddr::V6(a) => a.octets(),
    }
}

/// The v2 `PROXY` header for a TCP connection from `src` (the client) to `dst` (the address it
/// connected to). Both IPv4: an IPv4 block; otherwise both as IPv6 (an IPv4 one mapped).
pub fn v2_header(src: SocketAddr, dst: SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + 36);
    out.extend_from_slice(&SIGNATURE);
    out.push(VERSION_PROXY);
    match (src.ip(), dst.ip()) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            out.push(TCP4);
            out.extend_from_slice(&12u16.to_be_bytes());
            out.extend_from_slice(&s.octets());
            out.extend_from_slice(&d.octets());
        }
        (s, d) => {
            out.push(TCP6);
            out.extend_from_slice(&36u16.to_be_bytes());
            out.extend_from_slice(&v6(s));
            out.extend_from_slice(&v6(d));
        }
    }
    out.extend_from_slice(&src.port().to_be_bytes());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_header_matches_the_spec_layout() {
        let h = v2_header(
            "192.0.2.7:51234".parse().unwrap(),
            "127.0.0.1:25600".parse().unwrap(),
        );
        let mut want = SIGNATURE.to_vec();
        want.extend_from_slice(&[0x21, 0x11, 0x00, 0x0C]);
        want.extend_from_slice(&[192, 0, 2, 7, 127, 0, 0, 1]);
        want.extend_from_slice(&51234u16.to_be_bytes());
        want.extend_from_slice(&25600u16.to_be_bytes());
        assert_eq!(h, want);
        assert_eq!(h.len(), 28);
    }

    #[test]
    fn ipv6_header_carries_both_addresses_in_full() {
        let h = v2_header(
            "[2001:db8::1]:40000".parse().unwrap(),
            "[::1]:25600".parse().unwrap(),
        );
        assert_eq!(&h[..12], &SIGNATURE);
        assert_eq!(&h[12..16], &[0x21, 0x21, 0x00, 0x24]);
        assert_eq!(h.len(), 16 + 36);
        let src: std::net::Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(&h[16..32], &src.octets());
        assert_eq!(&h[32..48], &std::net::Ipv6Addr::LOCALHOST.octets());
        assert_eq!(&h[48..50], &40000u16.to_be_bytes());
        assert_eq!(&h[50..52], &25600u16.to_be_bytes());
    }

    #[test]
    fn mixed_families_map_ipv4_into_ipv6() {
        let h = v2_header("10.0.0.9:1".parse().unwrap(), "[::1]:2".parse().unwrap());
        assert_eq!(h[13], 0x21);
        let mapped = std::net::Ipv4Addr::new(10, 0, 0, 9).to_ipv6_mapped();
        assert_eq!(&h[16..32], &mapped.octets());
    }
}
