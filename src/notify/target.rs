//! Which addresses notifications may be sent to: a guard against SSRF.
//!
//! A webhook URL is chosen by whoever can create channels. Without a guard,
//! ferroping would POST wherever that URL points: the cloud metadata service
//! (`169.254.169.254`, which hands out credentials), an admin port on
//! localhost, or any host on the private network. Some targets are refused
//! always; private ones only unless `allow_private_targets` is set.
//!
//! The URL alone cannot be trusted, so the guard runs at three places:
//! - `check_url`, when a channel is saved and before each send: the scheme,
//!   and the address if the host is an IP literal (those skip DNS);
//! - `GuardedResolver`, inside the HTTP client: every address a hostname
//!   resolves to is checked at connect time, so a name that resolved to a
//!   public address when saved and to a private one later (DNS rebinding)
//!   is still refused;
//! - `redirect_policy`: every redirect hop is checked like the first URL.
//!
//! Rust concepts shown here:
//! - Implementing a library's trait (`reqwest::dns::Resolve`) to plug our own
//!   logic into it; its method returns a boxed future (`Pin<Box<dyn Future>>`)
//!   because trait methods cannot name an `async` block's type.
//! - Bit masks on `u32`/`u128` to test whether an address is in a range.
//! - A closure stored in a struct (`Policy::custom`), which must be
//!   `Send + Sync + 'static`, so it captures the `Copy` policy by value.
//! - Implementing `std::error::Error` for `BlockedTarget`, so it can travel
//!   inside reqwest's error as a `source()` and be found again with
//!   `downcast_ref` (see `notify::send_error`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::Url;
use reqwest::redirect::{Attempt, Policy};

use crate::notify::NotifyError;

/// The most redirects followed for one send.
pub const MAX_REDIRECTS: usize = 3;

/// What the guard lets through. `Copy`: it is two bytes of meaning, passed
/// around by value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TargetPolicy {
    /// Allow loopback, RFC 1918, CGNAT, link-local IPv6 and ULA addresses.
    pub allow_private: bool,
}

/// An address the guard refused. `always`: refused whatever the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedTarget {
    pub ip: IpAddr,
    pub always: bool,
}

impl std::fmt::Display for BlockedTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.always {
            write!(
                f,
                "webhook target {} is never allowed (cloud metadata, unspecified, multicast or broadcast address)",
                self.ip
            )
        } else {
            write!(
                f,
                "webhook target {} is not allowed; set allow_private_targets = true (FERROPING_ALLOW_PRIVATE_TARGETS) to allow private addresses",
                self.ip
            )
        }
    }
}

impl std::error::Error for BlockedTarget {}

/// Whether `ip` lies in `net/prefix` (IPv4).
fn in_v4(ip: Ipv4Addr, net: [u8; 4], prefix: u32) -> bool {
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    u32::from(ip) & mask == u32::from(Ipv4Addr::from(net)) & mask
}

/// Whether `ip` lies in `net/prefix` (IPv6).
fn in_v6(ip: Ipv6Addr, net: Ipv6Addr, prefix: u32) -> bool {
    let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
    u128::from(ip) & mask == u128::from(net) & mask
}

/// `Some(always)` if `ip` is blocked under some policy, `None` if public.
fn classify_v4(ip: Ipv4Addr) -> Option<bool> {
    let always = in_v4(ip, [169, 254, 0, 0], 16) // link-local, cloud metadata
        // Metadata endpoints outside link-local. They sit inside ranges that
        // are only "private" below, so `allow_private_targets` would open them.
        || ip == Ipv4Addr::new(100, 100, 100, 200) // Alibaba Cloud
        || ip == Ipv4Addr::new(192, 0, 0, 192) // Oracle Cloud
        || in_v4(ip, [0, 0, 0, 0], 8) // "this network"; 0.0.0.0 reaches localhost
        || ip.is_multicast()
        || ip.is_broadcast();
    let private = ip.is_loopback()
        || ip.is_private() // 10/8, 172.16/12, 192.168/16
        || in_v4(ip, [100, 64, 0, 0], 10) // CGNAT, often internal in clouds
        || in_v4(ip, [192, 0, 0, 0], 24) // IETF protocol assignments
        || in_v4(ip, [198, 18, 0, 0], 15) // benchmarking, used inside labs
        || in_v4(ip, [240, 0, 0, 0], 4); // reserved (255.255.255.255 is caught above)
    if always {
        Some(true)
    } else if private {
        Some(false)
    } else {
        None
    }
}

/// The IPv4 address an IPv6 address really reaches, if it embeds one.
///
/// A NAT64 gateway turns `64:ff9b::a00:5` into a connection to 10.0.0.5, and
/// an attacker's hostname with only an A record gets such an AAAA record from
/// DNS64. 6to4 and the old IPv4-compatible form carry an IPv4 address too.
/// All of them must be judged as the IPv4 address they lead to.
fn embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = u128::from(v6);
    let low32 = Ipv4Addr::from(bits as u32);
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4); // ::ffff:a.b.c.d
    }
    if in_v6(v6, Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96)
        || in_v6(v6, Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48)
    {
        return Some(low32); // NAT64, well-known and local-use prefixes
    }
    if in_v6(v6, Ipv6Addr::UNSPECIFIED, 96) && !v6.is_unspecified() && !v6.is_loopback() {
        return Some(low32); // IPv4-compatible ::a.b.c.d (`::` and `::1` have own rules)
    }
    if in_v6(v6, Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16) {
        return Some(Ipv4Addr::from((bits >> 80) as u32)); // 6to4: bits 16..48
    }
    None
}

/// `Some(always)` if `v6` is blocked under some policy, `None` if public.
fn classify_v6(v6: Ipv6Addr) -> Option<bool> {
    if let Some(v4) = embedded_v4(v6) {
        return classify_v4(v4);
    }
    // AWS's IPv6 metadata endpoint. It is inside fc00::/7, so it must be
    // tested before the private ranges.
    let metadata = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);
    let always = v6 == metadata || v6.is_unspecified() || v6.is_multicast();
    let private = v6.is_loopback()
        || in_v6(v6, Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7) // ULA
        || in_v6(v6, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10) // link-local
        || in_v6(v6, Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10); // old site-local
    if always {
        Some(true)
    } else if private {
        Some(false)
    } else {
        None
    }
}

/// Check one address against the policy.
pub fn check_ip(ip: IpAddr, p: TargetPolicy) -> Result<(), BlockedTarget> {
    let blocked = match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => classify_v6(v6),
    };
    match blocked {
        Some(always) if always || !p.allow_private => Err(BlockedTarget { ip, always }),
        _ => Ok(()),
    }
}

/// A DNS resolver for reqwest that drops addresses the policy refuses.
///
/// The check happens here, on the addresses the connection will really use,
/// so it cannot be fooled by a name that resolves differently later.
pub struct GuardedResolver {
    policy: TargetPolicy,
}

impl GuardedResolver {
    pub fn new(policy: TargetPolicy) -> Self {
        GuardedResolver { policy }
    }

    /// Keep the allowed addresses. If every address was refused, fail with
    /// the first refusal so the user learns which address it was. (An empty
    /// input stays empty; the connector reports that itself.)
    pub fn filter(
        &self,
        addrs: impl IntoIterator<Item = SocketAddr>,
    ) -> Result<Vec<SocketAddr>, BlockedTarget> {
        let mut first_blocked = None;
        let mut allowed = Vec::new();
        for a in addrs {
            match check_ip(a.ip(), self.policy) {
                Ok(()) => allowed.push(a),
                Err(e) => {
                    first_blocked.get_or_insert(e);
                }
            }
        }
        match first_blocked {
            Some(e) if allowed.is_empty() => Err(e),
            _ => Ok(allowed),
        }
    }
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let resolver = GuardedResolver::new(self.policy);
        Box::pin(async move {
            // Port 0: the connector sets the URL's port on each address.
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let addrs: reqwest::dns::Addrs = Box::new(resolver.filter(addrs)?.into_iter());
            Ok(addrs)
        })
    }
}

/// Why a redirect was refused (other than a blocked address).
#[derive(Debug, thiserror::Error)]
enum RedirectRefused {
    #[error("more than {MAX_REDIRECTS} redirects")]
    TooMany,
    #[error("redirect to a non-http(s) URL")]
    Scheme,
}

/// Follow at most [`MAX_REDIRECTS`] redirects, each to http(s), and refuse
/// any hop whose host is an IP literal the policy blocks (IP literals never
/// reach the resolver, so this is the only place they are seen). Hops to
/// hostnames are checked by `GuardedResolver` when they connect.
pub fn redirect_policy(p: TargetPolicy) -> Policy {
    Policy::custom(move |attempt: Attempt| {
        // `previous` starts with the original URL, which is not a redirect.
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error(RedirectRefused::TooMany);
        }
        match check_hop(attempt.url(), p) {
            Ok(()) => attempt.follow(),
            Err(HopError::Scheme) => attempt.error(RedirectRefused::Scheme),
            Err(HopError::Blocked(b)) => attempt.error(b),
        }
    })
}

/// A client builder with the guard installed. Proxies are turned off: through
/// a proxy, the proxy resolves the target and our resolver never sees it.
pub fn client_builder(p: TargetPolicy) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(GuardedResolver::new(p))
        .redirect(redirect_policy(p))
}

enum HopError {
    Scheme,
    Blocked(BlockedTarget),
}

fn check_hop(url: &Url, p: TargetPolicy) -> Result<(), HopError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(HopError::Scheme);
    }
    // The URL parser has already turned forms like `0x7f.1` or `2130706433`
    // into a plain IPv4 address, so they cannot slip past as "hostnames".
    // IPv6 hosts come with brackets (`[::1]`); a domain does not parse as an
    // address and is left to the resolver.
    let host = url.host_str().unwrap_or_default();
    let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return Ok(());
    };
    check_ip(ip, p).map_err(HopError::Blocked)
}

/// Check a configured URL: an http(s) URL, and not a blocked IP literal.
/// Hostnames are checked later, by the resolver, when a send connects.
pub fn check_url(u: &str, p: TargetPolicy) -> Result<(), NotifyError> {
    // The URL is not repeated in the message: it may hold a secret (a webhook
    // key), and the message can end up in a log or on a page.
    let not_http = || NotifyError::InvalidConfig("not an http(s) URL".into());
    let url = Url::parse(u).map_err(|_| not_http())?;
    match check_hop(&url, p) {
        Ok(()) => Ok(()),
        Err(HopError::Scheme) => Err(not_http()),
        Err(HopError::Blocked(b)) => Err(NotifyError::Blocked(b.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DENY: TargetPolicy = TargetPolicy {
        allow_private: false,
    };
    const ALLOW: TargetPolicy = TargetPolicy {
        allow_private: true,
    };

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn metadata_is_always_blocked() {
        for p in [DENY, ALLOW] {
            for a in [
                "169.254.169.254",
                "fd00:ec2::254",
                "::ffff:169.254.169.254",
                "100.100.100.200",    // Alibaba Cloud
                "192.0.0.192",        // Oracle Cloud
                "64:ff9b::6464:64c8", // NAT64 of 100.100.100.200
            ] {
                let err = check_ip(ip(a), p).expect_err(a);
                assert!(err.always, "{a} must be blocked even with {p:?}");
            }
        }
    }

    #[test]
    fn unspecified_multicast_and_broadcast_are_always_blocked() {
        for p in [DENY, ALLOW] {
            for a in [
                "0.0.0.0",
                "0.1.2.3",
                "::",
                "224.0.0.1",
                "239.255.255.250",
                "ff02::1",
                "255.255.255.255",
                "::ffff:0.0.0.0",
                "::ffff:224.0.0.1",
            ] {
                assert!(check_ip(ip(a), p).expect_err(a).always, "{a}");
            }
        }
    }

    #[test]
    fn private_ranges_follow_the_policy() {
        for a in [
            "127.0.0.1",
            "127.255.0.9",
            "::1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            let err = check_ip(ip(a), DENY).expect_err(a);
            assert!(!err.always, "{a} is private, not always blocked");
            assert!(err.to_string().contains("allow_private_targets"), "{err}");
            assert_eq!(check_ip(ip(a), ALLOW), Ok(()), "{a}");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for a in [
            "1.1.1.1",
            "2606:4700::1111",
            "172.32.0.1",
            "100.128.0.1",
            "::ffff:1.1.1.1",
        ] {
            assert_eq!(check_ip(ip(a), DENY), Ok(()), "{a}");
        }
    }

    /// IPv6 forms that carry an IPv4 address (NAT64, IPv4-compatible, 6to4)
    /// reach that IPv4 address, so they are judged as it.
    #[test]
    fn ipv6_with_embedded_ipv4_is_judged_as_the_ipv4() {
        for a in [
            "64:ff9b::a9fe:a9fe",   // NAT64 of 169.254.169.254
            "64:ff9b:1::a9fe:a9fe", // local-use NAT64
            "::a9fe:a9fe",          // IPv4-compatible
            "2002:a9fe:a9fe::1",    // 6to4
            "64:ff9b::e000:1",      // NAT64 of 224.0.0.1
        ] {
            for p in [DENY, ALLOW] {
                assert!(check_ip(ip(a), p).expect_err(a).always, "{a}");
            }
        }
        for a in [
            "64:ff9b::a00:5", // 10.0.0.5
            "64:ff9b:1::7f00:1",
            "::7f00:1", // 127.0.0.1
            "::a00:5",
            "2002:c0a8:101::1", // 192.168.1.1
        ] {
            assert!(!check_ip(ip(a), DENY).expect_err(a).always, "{a}");
            assert_eq!(check_ip(ip(a), ALLOW), Ok(()), "{a}");
        }
        for a in ["64:ff9b::101:101", "2002:101:101::1", "::101:101"] {
            assert_eq!(check_ip(ip(a), DENY), Ok(()), "{a}");
        }
        // `::` and `::1` keep their own rules.
        assert!(check_ip(ip("::"), ALLOW).unwrap_err().always);
        assert_eq!(check_ip(ip("::1"), ALLOW), Ok(()));
    }

    #[test]
    fn special_purpose_ranges_are_private() {
        for a in [
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.254",
            "240.0.0.1",
            "254.255.255.255",
            "fec0::1",
            "64:ff9b::c612:1", // NAT64 of 198.18.0.1
        ] {
            assert!(!check_ip(ip(a), DENY).expect_err(a).always, "{a}");
            assert_eq!(check_ip(ip(a), ALLOW), Ok(()), "{a}");
        }
        assert!(check_ip(ip("255.255.255.255"), ALLOW).unwrap_err().always);
        for a in ["198.20.0.1", "192.0.1.1"] {
            assert_eq!(check_ip(ip(a), DENY), Ok(()), "{a}");
        }
    }

    /// RF-3: a name with both a blocked and an allowed record must connect
    /// only to the allowed one; a name with only blocked records fails.
    #[test]
    fn hostname_with_mixed_records_connects_only_to_allowed() {
        let r = GuardedResolver::new(DENY);
        let blocked: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let allowed: SocketAddr = "1.1.1.1:0".parse().unwrap();
        assert_eq!(r.filter([blocked, allowed]), Ok(vec![allowed]));
        let err = r.filter([blocked]).unwrap_err();
        assert_eq!(err.ip, blocked.ip());
    }

    #[test]
    fn check_url_checks_scheme_and_ip_literals() {
        assert!(check_url("ftp://example.com/", ALLOW).is_err());
        assert!(check_url("https://hooks.example.com/x", DENY).is_ok());
        for u in [
            "http://169.254.169.254/latest",
            "http://[fd00:ec2::254]/",
            "http://[::ffff:169.254.169.254]/",
        ] {
            assert!(
                matches!(check_url(u, ALLOW), Err(NotifyError::Blocked(_))),
                "{u}"
            );
        }
        // Non-canonical IPv4 forms are normalised by the URL parser first.
        for u in [
            "http://127.0.0.1:9000/x",
            "http://0x7f.1/",
            "http://2130706433/",
        ] {
            assert!(
                matches!(check_url(u, DENY), Err(NotifyError::Blocked(_))),
                "{u}"
            );
            assert!(check_url(u, ALLOW).is_ok(), "{u}");
        }
    }
}
