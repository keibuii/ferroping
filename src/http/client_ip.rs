//! Working out the real client IP behind reverse proxies.
//!
//! `X-Forwarded-For` is just a header — anyone can send it. We only believe it
//! when the request comes from a proxy listed in `trusted_proxies` (or over a
//! Unix socket, which only local processes can reach). Then we walk the list
//! from the right, skipping our own trusted proxies; the first address that is
//! not trusted is the client.
//!
//! Rust concepts shown here:
//! - `Option<SocketAddr>` for "no peer address" (a Unix socket), handled with
//!   `?` and `map` instead of a sentinel value.
//! - Iterator adaptors (`flat_map`, `filter_map`) that parse a header leniently:
//!   an entry that is not an IP address is skipped, not an error.
//! - `ipnet::IpNet::contains` for CIDR matching.

use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;
use ipnet::IpNet;

fn is_trusted(ip: &IpAddr, trusted: &[IpNet]) -> bool {
    trusted.iter().any(|net| net.contains(ip))
}

/// Parse `for=` values from a `Forwarded` header (RFC 7239), in order.
fn forwarded_for(headers: &HeaderMap) -> Vec<IpAddr> {
    headers
        .get_all("forwarded")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .flat_map(|elem| elem.split(';'))
        .filter_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            if !k.eq_ignore_ascii_case("for") {
                return None;
            }
            let v = v.trim().trim_matches('"');
            // `[2001:db8::1]:4711` or `192.0.2.1:80` or a bare address.
            let v = v
                .strip_prefix('[')
                .map(|r| r.split(']').next().unwrap_or(r))
                .unwrap_or(v);
            v.parse::<IpAddr>()
                .ok()
                .or_else(|| v.parse::<SocketAddr>().ok().map(|s| s.ip()))
        })
        .collect()
}

fn x_forwarded_for(headers: &HeaderMap) -> Vec<IpAddr> {
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|s| s.trim().parse::<IpAddr>().ok())
        .collect()
}

/// The client address for a request. `peer` is `None` for Unix-socket requests.
pub fn client_ip(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted: &[IpNet],
) -> Option<IpAddr> {
    let peer_ip = peer.map(|p| p.ip());
    let peer_trusted = match peer_ip {
        None => true,
        Some(ip) => is_trusted(&ip, trusted),
    };
    if !peer_trusted {
        return peer_ip;
    }
    let mut chain = x_forwarded_for(headers);
    if chain.is_empty() {
        chain = forwarded_for(headers);
    }
    chain
        .iter()
        .rev()
        .find(|ip| !is_trusted(ip, trusted))
        .copied()
        .or_else(|| chain.first().copied())
        .or(peer_ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    fn peer(s: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(s.parse().unwrap(), 5555))
    }

    fn nets(v: &[&str]) -> Vec<IpNet> {
        v.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn untrusted_peer_ignores_headers() {
        let h = headers(&[("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(
            client_ip(peer("9.9.9.9"), &h, &[]),
            Some("9.9.9.9".parse().unwrap())
        );
    }

    #[test]
    fn trusted_peer_uses_rightmost_untrusted_hop() {
        let h = headers(&[("x-forwarded-for", "6.6.6.6, 1.2.3.4, 10.0.0.2")]);
        let trusted = nets(&["10.0.0.0/8"]);
        assert_eq!(
            client_ip(peer("10.0.0.1"), &h, &trusted),
            Some("1.2.3.4".parse().unwrap())
        );
    }

    #[test]
    fn multiple_header_lines_are_joined() {
        let h = headers(&[
            ("x-forwarded-for", "1.2.3.4"),
            ("x-forwarded-for", "10.0.0.2"),
        ]);
        let trusted = nets(&["10.0.0.0/8"]);
        assert_eq!(
            client_ip(peer("10.0.0.1"), &h, &trusted),
            Some("1.2.3.4".parse().unwrap())
        );
    }

    #[test]
    fn ipv6_and_forwarded_header() {
        let h = headers(&[("forwarded", "for=\"[2001:db8::7]:4711\";proto=https")]);
        let trusted = nets(&["::1/128"]);
        assert_eq!(
            client_ip(peer("::1"), &h, &trusted),
            Some("2001:db8::7".parse().unwrap())
        );
    }

    #[test]
    fn malformed_header_falls_back_to_peer() {
        let h = headers(&[("x-forwarded-for", "not-an-ip")]);
        let trusted = nets(&["127.0.0.1/32"]);
        assert_eq!(
            client_ip(peer("127.0.0.1"), &h, &trusted),
            Some("127.0.0.1".parse().unwrap())
        );
    }

    #[test]
    fn unix_socket_peer_is_trusted() {
        let h = headers(&[("x-forwarded-for", "1.2.3.4")]);
        assert_eq!(client_ip(None, &h, &[]), Some("1.2.3.4".parse().unwrap()));
        assert_eq!(client_ip(None, &HeaderMap::new(), &[]), None);
    }
}
