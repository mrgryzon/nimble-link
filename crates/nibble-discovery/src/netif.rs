// SPDX-License-Identifier: GPL-3.0-or-later
//! Interface policy shared by the `mdns-sd` and Avahi backends (ADR 0005): which interfaces and
//! addresses we announce on, and the on-link prefixes read from the OS.

use std::net::IpAddr;

use nibble_crypto::{IpPrefix, is_local_scope};

/// Interface name prefixes never used: container, VM and tunnel bridges.
const EXCLUDED_IF_PREFIXES: &[&str] = &[
    "docker",
    "br-",
    "veth",
    "virbr",
    "lxc",
    "lxd",
    "cni",
    "flannel",
    "podman",
    "vmnet",
    "vboxnet",
    "tun",
    "tap",
    "wg",
    "tailscale",
    "zt",
];

/// Container, VM and tunnel interfaces by name.
pub(crate) fn excluded(name: &str) -> bool {
    EXCLUDED_IF_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The interface-name policy: `only` if non-empty, else everything but the excluded kinds.
pub(crate) fn name_ok(name: &str, only: &[String]) -> bool {
    if only.is_empty() {
        !excluded(name)
    } else {
        only.iter().any(|o| o == name)
    }
}

/// An announced address with the OS index of its interface.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct OwnAddr {
    pub ip: IpAddr,
    pub index: Option<u32>,
}

/// Addresses we announce: local scope by the built-in ranges (an address inside its own
/// interface's on-link prefix is not enough), non-virtual interfaces, no link-local IPv6
/// (not dialable without a scope). Sorted, deduplicated.
pub(crate) fn own_addrs(only: &[String], ipv6: bool, extra: &[IpPrefix]) -> Vec<OwnAddr> {
    let mut v: Vec<OwnAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            let ip = i.ip();
            !ip.is_loopback()
                && name_ok(&i.name, only)
                && (ipv6 || ip.is_ipv4())
                && is_local_scope(ip, &[], extra)
                && !matches!(ip, IpAddr::V6(a) if a.is_unicast_link_local())
        })
        .map(|i| OwnAddr {
            ip: i.ip(),
            index: i.index,
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// On-link prefixes of this host's interfaces, from the OS.
pub(crate) fn on_link_prefixes() -> Vec<IpPrefix> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => IpPrefix::new(
                IpAddr::V4(a.ip),
                u8::try_from(a.netmask.to_bits().count_ones()).ok()?,
            ),
            if_addrs::IfAddr::V6(a) => IpPrefix::new(
                IpAddr::V6(a.ip),
                u8::try_from(a.netmask.to_bits().count_ones()).ok()?,
            ),
        })
        .collect()
}

/// Whether the interface with this OS index is one we may use (name policy).
#[cfg(feature = "avahi")]
pub(crate) fn index_ok(index: u32, only: &[String]) -> bool {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .any(|i| i.index == Some(index) && name_ok(&i.name, only))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(excluded("docker0") && excluded("br-1234") && !excluded("wlan0"));
        assert!(name_ok("eth0", &[]) && !name_ok("docker0", &[]));
        assert!(name_ok("docker0", &["docker0".into()]) && !name_ok("eth0", &["docker0".into()]));
    }
}
