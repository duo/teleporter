//! SSRF screening policy shared by the avatar fetcher and the OneBot media downloader.
//!
//! Both fetch bridge-sourced CDN urls (QQ/WeChat avatars + media) and must not be coaxed into
//! connecting to internal/loopback/cloud-metadata addresses. [`SsrfPolicy`] is the single source of
//! truth for "may this address be connected to": a master `block_private_hosts` switch plus an
//! additive CIDR allowlist that permits otherwise-disallowed ranges (e.g. a router fake-ip range
//! like `198.18.0.0/15`) WITHOUT disabling protection for every other internal range. An empty
//! allowlist is byte-for-byte the legacy all-or-nothing behaviour.

use std::net::IpAddr;
use std::sync::Arc;

use ipnet::IpNet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrfPolicy {
    block_private_hosts: bool,
    allow: Arc<[IpNet]>,
}

impl SsrfPolicy {
    /// Block every disallowed range with no allowlist — the default; identical to the legacy
    /// all-or-nothing `block_private_hosts = true` behaviour.
    pub fn blocking_all() -> Self {
        Self {
            block_private_hosts: true,
            allow: Arc::from([]),
        }
    }

    /// SSRF screening off entirely (the `avatar_block_private_hosts = false` escape hatch); every
    /// address, internal or not, is permitted.
    pub fn disabled() -> Self {
        Self {
            block_private_hosts: false,
            allow: Arc::from([]),
        }
    }

    /// Build a policy from the master switch and a parsed allowlist. An empty `allow` with
    /// `block_private_hosts = true` equals [`Self::blocking_all`].
    pub fn new(block_private_hosts: bool, allow: Arc<[IpNet]>) -> Self {
        Self {
            block_private_hosts,
            allow,
        }
    }

    pub fn block_private_hosts(&self) -> bool {
        self.block_private_hosts
    }

    /// THE single screening decision, used by all three points (the DNS resolver for resolved
    /// addresses, the entry-URL guard, and the redirect policy for literal targets). An address may
    /// be connected to when screening is off, when it falls inside an allowlisted CIDR, or when it
    /// is not in a disallowed range.
    pub fn is_ip_allowed(&self, ip: &IpAddr) -> bool {
        if !self.block_private_hosts {
            return true;
        }
        if !self.allow.is_empty() {
            // `IpNet::contains` is address-family strict, so an IPv4 allowlist entry never matches
            // an IPv4-mapped IPv6 address (`::ffff:V4`). Canonicalise to the embedded V4 first —
            // mirroring the `to_ipv4_mapped` unmapping the disallowed-range classifier already does
            // — so the allowlist and the classifier judge the same canonical address. Without this,
            // an allowlisted `198.18.0.0/15` would silently fail to cover `::ffff:198.18.x.x`.
            let canonical = canonical_ip(*ip);
            if self.allow.iter().any(|net| net.contains(&canonical)) {
                return true;
            }
        }
        // `ip_is_disallowed` self-canonicalises mapped V6, so pass the original address.
        !ip_is_disallowed(ip)
    }

    /// Screen a literal-IP host (optionally `[ ]`-bracketed for IPv6) from an entry URL or redirect
    /// target: returns `true` when the literal parses to a NON-allowed address. Hostnames (parse
    /// fails) return `false` — they are screened at DNS resolution time, not here.
    pub fn host_literal_is_disallowed(&self, host: &str) -> bool {
        let literal = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(host);
        literal
            .parse::<IpAddr>()
            .map(|ip| !self.is_ip_allowed(&ip))
            .unwrap_or(false)
    }
}

/// Canonicalise an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) to its embedded IPv4 form; other
/// addresses are returned unchanged.
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(_) => ip,
    }
}

/// True if `ip` is in a range the bridge must never connect to via a bridge-sourced url: loopback,
/// RFC1918 private, link-local (incl. cloud metadata `169.254.169.254`), CGNAT, benchmarking, etc.
/// This is the fixed dangerous-range definition; [`SsrfPolicy`] layers the allowlist override in
/// front of it.
pub(crate) fn ip_is_disallowed(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_disallowed(v4),
        IpAddr::V6(v6) => ipv6_is_disallowed(v6),
    }
}

fn ipv4_is_disallowed(ip: &std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
}

fn ipv6_is_disallowed(ip: &std::net::Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_disallowed(&v4);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
        || (segments[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn allowing(cidrs: &[&str]) -> SsrfPolicy {
        let allow: Vec<IpNet> = cidrs.iter().map(|c| c.parse().unwrap()).collect();
        SsrfPolicy::new(true, Arc::from(allow))
    }

    // The fixed dangerous set (unchanged from the legacy classifier) and a public-allowed set,
    // reused across the policy tests below.
    const DISALLOWED: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
    ];
    const ALLOWED: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111)),
    ];

    #[test]
    fn classifier_partitions_the_ranges() {
        for ip in DISALLOWED {
            assert!(ip_is_disallowed(ip), "expected {ip} disallowed");
        }
        for ip in ALLOWED {
            assert!(!ip_is_disallowed(ip), "expected {ip} allowed");
        }
    }

    #[test]
    fn empty_allowlist_equals_legacy_classifier() {
        // blocking_all == today: an empty allowlist makes is_ip_allowed the exact negation of the
        // classifier at every screening point.
        let p = SsrfPolicy::blocking_all();
        for ip in DISALLOWED {
            assert!(!p.is_ip_allowed(ip), "{ip} must stay blocked");
        }
        for ip in ALLOWED {
            assert!(p.is_ip_allowed(ip), "{ip} must stay allowed");
        }
    }

    #[test]
    fn disabled_allows_everything() {
        let p = SsrfPolicy::disabled();
        for ip in DISALLOWED {
            assert!(
                p.is_ip_allowed(ip),
                "{ip} must be allowed when screening is off"
            );
        }
    }

    #[test]
    fn allowlist_permits_only_its_range() {
        // The fake-ip use case: allow 198.18.0.0/15, nothing else changes.
        let p = allowing(&["198.18.0.0/15"]);
        assert!(p.is_ip_allowed(&"198.18.0.1".parse().unwrap()));
        assert!(p.is_ip_allowed(&"198.19.255.255".parse().unwrap()));
        // /15 boundary: 198.20.x is outside and (also not otherwise-disallowed) — allowed because
        // it is a public address, NOT because of the allowlist.
        assert!(p.is_ip_allowed(&"198.20.0.0".parse().unwrap()));
        // Everything else dangerous stays blocked — the allowlist is a narrow carve-out, not an
        // off switch.
        for ip in [
            "169.254.169.254",
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "::1",
            "fc00::1",
        ] {
            assert!(
                !p.is_ip_allowed(&ip.parse().unwrap()),
                "{ip} must stay blocked"
            );
        }
    }

    #[test]
    fn allowlist_covers_ipv4_mapped_ipv6() {
        // Without canonicalisation, IpNet::contains (family-strict) would never match a v4 net
        // against ::ffff:198.18.x.x and the fake-ip fix would silently fail for mapped AAAA.
        let p = allowing(&["198.18.0.0/15"]);
        assert!(p.is_ip_allowed(&"::ffff:198.18.0.1".parse().unwrap()));
        // A mapped loopback is still blocked when not allowlisted.
        assert!(!p.is_ip_allowed(&"::ffff:127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn host_literal_screen_honours_allowlist_and_brackets() {
        let p = allowing(&["198.18.0.0/15"]);
        assert!(!p.host_literal_is_disallowed("198.18.0.5")); // allowlisted -> not disallowed
        assert!(!p.host_literal_is_disallowed("[::ffff:198.18.0.5]")); // bracketed mapped v6
        assert!(p.host_literal_is_disallowed("127.0.0.1"));
        assert!(p.host_literal_is_disallowed("[::1]"));
        // Hostnames are screened at DNS time, not here.
        assert!(!p.host_literal_is_disallowed("q.qlogo.cn"));
        // Public literal allowed.
        assert!(!p.host_literal_is_disallowed("1.1.1.1"));
    }

    #[test]
    fn disabled_policy_screens_nothing_at_the_literal_point() {
        let p = SsrfPolicy::disabled();
        assert!(!p.host_literal_is_disallowed("127.0.0.1"));
        assert!(!p.host_literal_is_disallowed("[::1]"));
    }
}
