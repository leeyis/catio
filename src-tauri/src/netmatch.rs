//! IPv4 CIDR matcher shared by the desktop MCP head (`crate::mcp`) and the server-mode MCP head
//! (`crate::server_mcp`). Moved out of `mcp/mod.rs` verbatim so both heads gate on ONE
//! implementation; the desktop behavior is byte-identical (same names, signatures, public fields).

use std::net::{IpAddr, Ipv4Addr};

// ---- IP whitelist (network-layer gate, additive to the token) ----

/// One whitelist entry: an IPv4 base address + prefix length (single IP = /32).
#[derive(Clone, Copy)]
pub struct WhitelistRule {
    pub base: u32,
    pub prefix: u8,
}

impl WhitelistRule {
    /// Parse "a.b.c.d" (=> /32) or "a.b.c.d/n" (n in 0..=32). None on any malformed input.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (ip_part, prefix) = match s.split_once('/') {
            Some((ip, n)) => {
                let n: u8 = n.parse().ok()?;
                if n > 32 {
                    return None;
                }
                (ip, n)
            }
            None => (s, 32u8),
        };
        let addr: Ipv4Addr = ip_part.parse().ok()?; // rejects bad octets / non-IPv4
        Some(WhitelistRule { base: u32::from(addr), prefix })
    }

    /// True if `ip` (an IPv4) falls inside this rule, comparing the high `prefix` bits.
    pub fn matches(&self, ip: Ipv4Addr) -> bool {
        if self.prefix == 0 {
            return true;
        }
        // Special-case 32 to avoid the `u32::MAX >> 32` (>>) overflow.
        let mask: u32 = if self.prefix == 32 { u32::MAX } else { !(u32::MAX >> self.prefix) };
        (u32::from(ip) & mask) == (self.base & mask)
    }
}

/// 127.0.0.1 and ::1 are always allowed; IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are
/// unwrapped to IPv4 and checked against loopback + IPv4 rules. Non-loopback native IPv6 has no
/// rules => denied. Unparseable client_ip => denied.
pub fn ip_allowed(client_ip: &str, rules: &[WhitelistRule]) -> bool {
    match client_ip.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || rules.iter().any(|r| r.matches(v4)),
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_loopback() || rules.iter().any(|r| r.matches(v4))
            } else {
                v6.is_loopback()
            }
        }
        Err(_) => false,
    }
}

/// Strictly parse a comma-separated IPv4/CIDR allowlist.
/// Empty or whitespace-only input disables the allowlist (empty Vec); any non-empty invalid entry
/// or punctuation-only input like `",,,"` fails closed with an error rather than collapsing to an
/// empty allow-all list.
pub fn parse_allowlist_strict(raw: &str) -> Result<Vec<WhitelistRule>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut rules = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match WhitelistRule::parse(item) {
            Some(rule) => rules.push(rule),
            None => {
                return Err(format!(
                    "invalid IP/CIDR entry in CATIO_MCP_IP_ALLOWLIST: '{item}'"
                ));
            }
        }
    }
    if rules.is_empty() {
        return Err(format!(
            "CATIO_MCP_IP_ALLOWLIST contains no valid IP/CIDR entries: '{raw}'"
        ));
    }
    Ok(rules)
}

/// Whether a direct TCP peer IP is a trusted local/private reverse proxy (so `X-Forwarded-For`
/// may be consulted when `CATIO_TRUST_PROXY=1`). IPv4-mapped IPv6 is unwrapped first.
pub fn is_trusted_proxy_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_trusted_proxy_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                is_trusted_proxy_v4(v4)
            } else {
                let seg0 = v6.segments()[0];
                v6.is_loopback()
                    || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
                    || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        }
    }
}

fn is_trusted_proxy_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_allowed_unwraps_ipv4_mapped_ipv6() {
        let rules = vec![WhitelistRule::parse("10.0.0.0/8").unwrap()];
        assert!(ip_allowed("::ffff:127.0.0.1", &[]));
        assert!(ip_allowed("::ffff:10.2.3.4", &rules));
        assert!(!ip_allowed("::ffff:203.0.113.9", &rules));
        assert!(ip_allowed("::1", &[]));
        assert!(!ip_allowed("2001:db8::1", &rules));
    }

    #[test]
    fn parse_allowlist_strict_fails_closed_on_invalid_entries() {
        assert!(parse_allowlist_strict("").unwrap().is_empty());
        assert!(parse_allowlist_strict("   ").unwrap().is_empty());
        assert_eq!(parse_allowlist_strict("10.0.0.0/8, 192.168.1.5").unwrap().len(), 2);
        let err = parse_allowlist_strict("10.0.0.0/8, not-an-ip").err().unwrap();
        assert!(err.contains("not-an-ip"), "{err}");
        assert!(parse_allowlist_strict("10.0.0.0/33").is_err());
        assert!(parse_allowlist_strict(",,,").is_err());
        assert!(parse_allowlist_strict(" , , ").is_err());
    }

    #[test]
    fn trusted_proxy_peer_accepts_loopback_private_and_mapped_rejects_public() {
        assert!(is_trusted_proxy_peer("127.0.0.1".parse().unwrap()));
        assert!(is_trusted_proxy_peer("10.0.0.2".parse().unwrap()));
        assert!(is_trusted_proxy_peer("172.16.0.1".parse().unwrap()));
        assert!(is_trusted_proxy_peer("192.168.1.1".parse().unwrap()));
        assert!(is_trusted_proxy_peer("::1".parse().unwrap()));
        assert!(is_trusted_proxy_peer("::ffff:10.1.2.3".parse().unwrap()));
        assert!(is_trusted_proxy_peer("fd00::1".parse().unwrap()));
        assert!(!is_trusted_proxy_peer("203.0.113.5".parse().unwrap()));
        assert!(!is_trusted_proxy_peer("::ffff:203.0.113.5".parse().unwrap()));
        assert!(!is_trusted_proxy_peer("2001:db8::1".parse().unwrap()));
    }
}
