// SPDX-License-Identifier: GPL-3.0-or-later
//! The local-scope predicate of docs/protocol/03 §3.1, shared by the transport (inbound filter,
//! dial filter) and discovery (dropping announced addresses).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

/// An IP prefix (`10.0.0.0/8`, `2001:db8::/32`). Host bits are cleared on construction.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpPrefix {
    addr: IpAddr,
    len: u8,
}

/// Not an `address/length` prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid IP prefix")]
pub struct IpPrefixError;

fn mask_v4(a: Ipv4Addr, len: u8) -> Ipv4Addr {
    let m = if len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(len))
    };
    Ipv4Addr::from(u32::from(a) & m)
}

fn mask_v6(a: Ipv6Addr, len: u8) -> Ipv6Addr {
    let m = if len == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(len))
    };
    Ipv6Addr::from(u128::from(a) & m)
}

impl IpPrefix {
    /// `addr/len`; `None` if `len` exceeds the address width. An IPv4-mapped IPv6 address is
    /// kept as IPv6 (write IPv4 prefixes as IPv4).
    pub fn new(addr: IpAddr, len: u8) -> Option<Self> {
        let addr = match addr {
            IpAddr::V4(a) if len <= 32 => IpAddr::V4(mask_v4(a, len)),
            IpAddr::V6(a) if len <= 128 => IpAddr::V6(mask_v6(a, len)),
            _ => return None,
        };
        Some(Self { addr, len })
    }

    /// The network address.
    pub fn addr(&self) -> IpAddr {
        self.addr
    }

    /// The prefix length.
    pub fn len(&self) -> u8 {
        self.len
    }

    /// A zero-length prefix (matches every address of its family).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Is `ip` inside this prefix? IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`, as seen on a
    /// dual-stack socket) are compared as IPv4.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(p), IpAddr::V4(a)) => mask_v4(a, self.len) == p,
            (IpAddr::V6(p), IpAddr::V6(a)) => mask_v6(a, self.len) == p,
            _ => false,
        }
    }
}

impl FromStr for IpPrefix {
    type Err = IpPrefixError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (a, l) = s.split_once('/').ok_or(IpPrefixError)?;
        if l.is_empty() || l.len() > 3 || !l.bytes().all(|b| b.is_ascii_digit()) {
            return Err(IpPrefixError);
        }
        let len: u8 = l.parse().map_err(|_| IpPrefixError)?;
        let addr: IpAddr = a.parse().map_err(|_| IpPrefixError)?;
        Self::new(addr, len).ok_or(IpPrefixError)
    }
}

impl fmt::Display for IpPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

impl fmt::Debug for IpPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IpPrefix({self})")
    }
}

/// Shortest IPv4 prefix accepted as an `extra_local_prefixes` entry (03 §3.1, SR2-08).
pub const MIN_EXTRA_PREFIX_V4: u8 = 8;
/// Shortest IPv6 prefix accepted as an `extra_local_prefixes` entry (03 §3.1, SR2-08).
pub const MIN_EXTRA_PREFIX_V6: u8 = 16;

impl IpPrefix {
    /// May this prefix be a user `extra_local_prefixes` entry (03 §3.1, SR2-08)? Rejects `/0`,
    /// IPv4 shorter than [`MIN_EXTRA_PREFIX_V4`] and IPv6 shorter than [`MIN_EXTRA_PREFIX_V6`],
    /// which would make large parts of the Internet local scope. On-link prefixes from interface
    /// netmasks are not checked with this.
    pub fn is_valid_extra_local(&self) -> bool {
        match self.addr {
            IpAddr::V4(_) => self.len >= MIN_EXTRA_PREFIX_V4,
            IpAddr::V6(_) => self.len >= MIN_EXTRA_PREFIX_V6,
        }
    }
}

/// Is `ip` local scope (03 §3.1)?
///
/// - IPv4 private (`10/8`, `172.16/12`, `192.168/16`) or link-local (`169.254/16`);
/// - IPv6 link-local (`fe80::/10`) or unique local (`fc00::/7`);
/// - loopback (`127/8`, `::1`);
/// - inside one of `on_link_prefixes` (the on-link prefixes of this device's listening
///   interfaces, supplied by the caller from the OS);
/// - inside one of `extra_local_prefixes` (the user setting of 03 §3.1, default empty).
///
/// IPv4-mapped IPv6 addresses are judged as their IPv4 address. Unspecified, multicast and
/// broadcast addresses are never local scope, whatever the prefixes say.
pub fn is_local_scope(
    ip: IpAddr,
    on_link_prefixes: &[IpPrefix],
    extra_local_prefixes: &[IpPrefix],
) -> bool {
    let ip = ip.to_canonical();
    let builtin = match ip {
        IpAddr::V4(a) => {
            if a.is_unspecified() || a.is_multicast() || a.is_broadcast() {
                return false;
            }
            a.is_private() || a.is_link_local() || a.is_loopback()
        }
        IpAddr::V6(a) => {
            if a.is_unspecified() || a.is_multicast() {
                return false;
            }
            a.is_loopback() || a.is_unicast_link_local() || a.is_unique_local()
        }
    };
    builtin
        || on_link_prefixes.iter().any(|p| p.contains(ip))
        || extra_local_prefixes.iter().any(|p| p.contains(ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn p(s: &str) -> IpPrefix {
        s.parse().unwrap()
    }

    #[test]
    fn builtin_ranges() {
        for a in [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.3.4",
            "127.0.0.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "fc00::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local_scope(ip(a), &[], &[]), "{a}");
        }
        for a in [
            "8.8.8.8",
            "172.32.0.1",
            "100.64.0.1",
            "2001:db8::1",
            "0.0.0.0",
            "::",
            "224.0.0.251",
            "ff02::fb",
            "255.255.255.255",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_local_scope(ip(a), &[], &[]), "{a}");
        }
    }

    #[test]
    fn extra_prefix_minimum_lengths() {
        let ok = |s: &str| s.parse::<IpPrefix>().unwrap().is_valid_extra_local();
        assert!(!ok("0.0.0.0/0"));
        assert!(!ok("::/0"));
        assert!(!ok("10.0.0.0/7"));
        assert!(ok("10.0.0.0/8"));
        assert!(ok("100.64.0.0/10"));
        assert!(!ok("2000::/15"));
        assert!(ok("2001::/16"));
        assert!(!ok("fd00::/8"));
        assert!(ok("2001:db8::/32"));
        assert!(ok("192.168.7.1/32"));
    }

    #[test]
    fn on_link_and_extra_prefixes() {
        let on_link = [p("2001:db8:1:2::/64"), p("203.0.113.0/24")];
        let extra = [p("100.64.0.0/10")];
        assert!(is_local_scope(ip("2001:db8:1:2::99"), &on_link, &[]));
        assert!(!is_local_scope(ip("2001:db8:1:3::99"), &on_link, &[]));
        assert!(is_local_scope(ip("203.0.113.7"), &on_link, &[]));
        assert!(is_local_scope(ip("::ffff:203.0.113.7"), &on_link, &[]));
        assert!(is_local_scope(ip("100.100.1.1"), &[], &extra));
        assert!(!is_local_scope(ip("100.128.0.1"), &[], &extra));
        // A prefix cannot make broadcast/multicast/unspecified local.
        let all = [p("0.0.0.0/0"), p("::/0")];
        assert!(is_local_scope(ip("8.8.8.8"), &[], &all));
        assert!(!is_local_scope(ip("255.255.255.255"), &[], &all));
        assert!(!is_local_scope(ip("ff02::1"), &[], &all));
        assert!(!is_local_scope(ip("::"), &[], &all));
    }

    #[test]
    fn prefix_parse() {
        assert_eq!(p("10.1.2.3/8").to_string(), "10.0.0.0/8");
        assert_eq!(p("2001:db8::1/32").to_string(), "2001:db8::/32");
        for bad in [
            "10.0.0.0",
            "10.0.0.0/33",
            "::/129",
            "10.0.0.0/",
            "x/8",
            "10.0.0.0/+8",
        ] {
            assert!(bad.parse::<IpPrefix>().is_err(), "{bad}");
        }
    }
}
