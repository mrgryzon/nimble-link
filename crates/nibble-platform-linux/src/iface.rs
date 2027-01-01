// SPDX-License-Identifier: GPL-3.0-or-later
//! Which interfaces count for local scope and advertising (docs/protocol/03 §3.1).
//!
//! The decision is a pure function over [`IfaceAddr`] records so it is unit tested without a
//! network. Rules, in order:
//!
//! 1. loopback and operationally-down interfaces never count;
//! 2. interfaces that are usually not a LAN the user means (container bridges `docker*`,
//!    `br-*`, `veth*`, `virbr*`, `podman*`, `cni*`, `flannel*`, `cali*`, `lxcbr*`, `lxdbr*`; VPN
//!    and tunnel interfaces `tun*`, `tap*`, `wg*`, `tailscale*`, `zt*`, `ppp*`, `sit*`, `ip6tnl*`) count **only** for an address covered by one of the
//!    user's `extra_local_prefixes`;
//! 3. everything else (ethernet, Wi-Fi, USB tethering, ...) counts.

use std::net::IpAddr;

use nibble_core::IpPrefix;

/// One address of one interface, as read from the OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfaceAddr {
    /// Interface name (`wlan0`).
    pub name: String,
    /// The address.
    pub ip: IpAddr,
    /// Prefix length of the on-link network.
    pub prefix_len: u8,
    /// Operationally up (or unknown, which counts as up).
    pub up: bool,
    /// Loopback interface.
    pub loopback: bool,
}

const VIRTUAL_PREFIXES: &[&str] = &[
    "docker",
    "br-",
    "veth",
    "virbr",
    "podman",
    "cni",
    "flannel",
    "cali",
    "lxcbr",
    "lxdbr",
    "tun",
    "tap",
    "wg",
    "tailscale",
    "zt",
    "ppp",
    "sit",
    "ip6tnl",
    "vboxnet",
    "vmnet",
];

/// Whether this is usually a container bridge, VPN or tunnel, not a network (rule 2).
pub fn is_virtual(name: &str) -> bool {
    VIRTUAL_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The addresses that count for local scope: see the module rules.
pub fn filter_interfaces(all: &[IfaceAddr], extra: &[IpPrefix]) -> Vec<IfaceAddr> {
    all.iter()
        .filter(|a| {
            if a.loopback || !a.up || a.ip.is_loopback() || a.ip.is_unspecified() {
                return false;
            }
            !is_virtual(&a.name) || extra.iter().any(|p| p.contains(a.ip))
        })
        .cloned()
        .collect()
}

/// The on-link prefixes of the filtered addresses, duplicates removed. Like the transport's own
/// enumeration (`nibble_transport::scope::on_link_prefixes`) this keeps `/32` and `/128`
/// entries (they match only the host itself).
pub fn local_prefixes(all: &[IfaceAddr], extra: &[IpPrefix]) -> Vec<IpPrefix> {
    let mut out = Vec::new();
    for a in filter_interfaces(all, extra) {
        if let Some(p) = IpPrefix::new(a.ip, a.prefix_len)
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    out
}

/// Read the interface addresses from the OS (`getifaddrs`).
pub fn system_interfaces() -> std::io::Result<Vec<IfaceAddr>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .map(|i| {
            let (ip, prefix_len) = match &i.addr {
                if_addrs::IfAddr::V4(a) => (IpAddr::V4(a.ip), a.prefixlen),
                if_addrs::IfAddr::V6(a) => (IpAddr::V6(a.ip), a.prefixlen),
            };
            IfaceAddr {
                loopback: i.is_loopback(),
                up: i.oper_status != if_addrs::IfOperStatus::Down,
                name: i.name,
                ip,
                prefix_len,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(name: &str, ip: &str, len: u8) -> IfaceAddr {
        IfaceAddr {
            name: name.into(),
            ip: ip.parse().unwrap(),
            prefix_len: len,
            up: true,
            loopback: name == "lo",
        }
    }

    #[test]
    fn filters_virtual_down_and_loopback() {
        let mut down = a("eth1", "10.1.0.5", 24);
        down.up = false;
        let all = vec![
            a("lo", "127.0.0.1", 8),
            a("wlan0", "192.168.1.20", 24),
            a("enp3s0", "fe80::1", 64),
            a("docker0", "172.17.0.1", 16),
            a("br-1234", "172.18.0.1", 16),
            a("veth9", "172.19.0.1", 16),
            a("virbr0", "192.168.122.1", 24),
            a("podman1", "10.88.0.1", 16),
            a("tailscale0", "100.64.0.1", 10),
            a("wg0", "10.9.0.2", 24),
            a("tun0", "10.8.0.2", 24),
            down,
        ];
        let kept: Vec<_> = filter_interfaces(&all, &[])
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(kept, ["wlan0", "enp3s0"]);
    }

    #[test]
    fn extra_prefix_readmits_a_virtual_interface() {
        let all = vec![a("tailscale0", "100.64.0.1", 10), a("wg0", "10.9.0.2", 24)];
        let extra: Vec<IpPrefix> = vec!["100.64.0.0/10".parse().unwrap()];
        let kept = filter_interfaces(&all, &extra);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "tailscale0");
    }

    #[test]
    fn prefixes_dedup() {
        let all = vec![
            a("wlan0", "192.168.1.20", 24),
            a("wlan0", "192.168.1.21", 24),
            a("eth9", "10.0.0.1", 32),
        ];
        let p = local_prefixes(&all, &[]);
        assert_eq!(
            p,
            vec![
                "192.168.1.0/24".parse::<IpPrefix>().unwrap(),
                "10.0.0.1/32".parse().unwrap()
            ]
        );
    }

    #[test]
    fn real_enumeration_does_not_fail() {
        let _ = system_interfaces().unwrap();
    }
}
