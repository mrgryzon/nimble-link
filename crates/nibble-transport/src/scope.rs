// SPDX-License-Identifier: GPL-3.0-or-later
//! The local-scope state of the endpoint (docs/protocol/03 §3.1): the on-link prefixes of the
//! listening interfaces (from the OS, or from the platform's [`InterfaceSource`] when one is
//! set; refreshed on network changes and rebinds) and the `extra_local_prefixes` setting,
//! evaluated with `nibble_crypto::is_local_scope`.

use std::net::IpAddr;
use std::sync::{Arc, RwLock};

use nibble_crypto::{IpPrefix, is_local_scope};

/// The platform's list of interface addresses `(ip, prefix length)` that count as local
/// (the Linux daemon leaves out container bridges and VPNs). `None`: use every
/// interface of the OS, as without a source. Called on network changes, rebinds and the
/// periodic housekeeping; it must return quickly and must not block.
pub type InterfaceSource = Arc<dyn Fn() -> Option<Vec<(IpAddr, u8)>> + Send + Sync>;

#[derive(Default)]
struct State {
    on_link: Vec<IpPrefix>,
    extra: Vec<IpPrefix>,
    source: Option<InterfaceSource>,
    only_on_link: bool,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("on_link", &self.on_link)
            .field("extra", &self.extra)
            .field("source", &self.source.is_some())
            .finish()
    }
}

/// Shared, cheap to query; read for every received datagram and every dial.
#[derive(Debug, Clone, Default)]
pub struct LocalScope(Arc<RwLock<State>>);

impl LocalScope {
    /// A scope with these extra prefixes and no on-link prefixes yet.
    pub fn new(extra: Vec<IpPrefix>) -> Self {
        let s = Self::default();
        s.0.write().unwrap_or_else(|p| p.into_inner()).extra = extra;
        s
    }

    /// Is `ip` local scope?
    pub fn contains(&self, ip: IpAddr) -> bool {
        let s = self.0.read().unwrap_or_else(|p| p.into_inner());
        if !is_local_scope(ip, &s.on_link, &s.extra) {
            return false;
        }
        let ip = ip.to_canonical();
        if !s.only_on_link || ip.is_loopback() {
            return true;
        }
        let link_local = matches!(ip, IpAddr::V6(a) if a.is_unicast_link_local());
        s.extra.iter().any(|p| p.contains(ip))
            || (!link_local && s.on_link.iter().any(|p| p.contains(ip)))
    }

    /// Restrict to the on-link and extra prefixes ([`crate::TransportConfig::only_on_link`]).
    pub fn set_only_on_link(&self, on: bool) {
        self.0
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .only_on_link = on;
    }

    /// Replace the on-link prefixes.
    pub fn set_on_link(&self, on_link: Vec<IpPrefix>) {
        self.0.write().unwrap_or_else(|p| p.into_inner()).on_link = on_link;
    }

    /// Replace the extra prefixes (a settings change).
    pub fn set_extra(&self, extra: Vec<IpPrefix>) {
        self.0.write().unwrap_or_else(|p| p.into_inner()).extra = extra;
    }

    /// The current on-link prefixes.
    pub fn on_link(&self) -> Vec<IpPrefix> {
        self.0
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .on_link
            .clone()
    }

    /// Use `source` instead of the OS interface list from the next [`LocalScope::refresh`] on
    /// (`None`: the OS list again).
    pub fn set_interface_source(&self, source: Option<InterfaceSource>) {
        self.0.write().unwrap_or_else(|p| p.into_inner()).source = source;
    }

    /// The addresses of the interfaces we are restricted to, or `None` without
    /// [`LocalScope::set_only_on_link`]. IPv6 link-local ones are left out: [`LocalScope::contains`]
    /// refuses everyone who could use them. No [`InterfaceSource`]: no address is known to be allowed.
    pub fn chosen_addrs(&self) -> Option<Vec<IpAddr>> {
        let source = {
            let s = self.0.read().unwrap_or_else(|p| p.into_inner());
            if !s.only_on_link {
                return None;
            }
            s.source.clone()
        };
        let mut addrs = Vec::new();
        for (ip, _) in source.and_then(|s| s()).unwrap_or_default() {
            let ip = ip.to_canonical();
            let link_local = matches!(ip, IpAddr::V6(a) if a.is_unicast_link_local());
            if !ip.is_unspecified() && !link_local && !addrs.contains(&ip) {
                addrs.push(ip);
            }
        }
        Some(addrs)
    }

    /// Re-read the on-link prefixes (from the [`InterfaceSource`] if one is set and answers,
    /// else from the OS). With a specific bind address only the interface(s) carrying that
    /// address count as listening interfaces.
    pub fn refresh(&self, bound: Option<IpAddr>) {
        let source = self
            .0
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .source
            .clone();
        match on_link_prefixes_with(source.as_ref(), bound) {
            Ok(p) => self.set_on_link(p),
            Err(e) => tracing::warn!(error = %e, "could not read interface addresses"),
        }
    }
}

/// The interface addresses `(ip, prefix length)` of this host, from the OS.
pub fn system_interfaces() -> std::io::Result<Vec<(IpAddr, u8)>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .map(|iface| match &iface.addr {
            if_addrs::IfAddr::V4(a) => (IpAddr::V4(a.ip), a.prefixlen),
            if_addrs::IfAddr::V6(a) => (IpAddr::V6(a.ip), a.prefixlen),
        })
        .collect())
}

/// The on-link prefixes of this host's interfaces (all of them, or only those with address
/// `bound`).
pub fn on_link_prefixes(bound: Option<IpAddr>) -> std::io::Result<Vec<IpPrefix>> {
    on_link_prefixes_with(None, bound)
}

/// [`on_link_prefixes`] over the interfaces of `source` when it is given and answers `Some`,
/// else over the OS interfaces.
pub fn on_link_prefixes_with(
    source: Option<&InterfaceSource>,
    bound: Option<IpAddr>,
) -> std::io::Result<Vec<IpPrefix>> {
    let ifaces = match source.and_then(|s| s()) {
        Some(v) => v,
        None => system_interfaces()?,
    };
    Ok(on_link_prefixes_of(&ifaces, bound))
}

/// The on-link prefixes of the given interface addresses (all, or only those equal to
/// `bound`), duplicates removed.
pub fn on_link_prefixes_of(ifaces: &[(IpAddr, u8)], bound: Option<IpAddr>) -> Vec<IpPrefix> {
    let mut out = Vec::new();
    for &(ip, len) in ifaces {
        if bound.is_some_and(|b| b.to_canonical() != ip.to_canonical()) {
            continue;
        }
        // A host route (/32, /128) is not a prefix of other hosts.
        if let Some(p) = IpPrefix::new(ip, len)
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_extra() {
        let s = LocalScope::new(vec!["100.64.0.0/10".parse().unwrap()]);
        assert!(s.contains("127.0.0.1".parse().unwrap()));
        assert!(s.contains("::1".parse().unwrap()));
        assert!(s.contains("100.70.1.1".parse().unwrap()));
        assert!(!s.contains("8.8.8.8".parse().unwrap()));
        s.set_on_link(vec!["8.8.8.0/24".parse().unwrap()]);
        assert!(s.contains("8.8.8.8".parse().unwrap()));
        s.set_extra(vec![]);
        assert!(!s.contains("100.70.1.1".parse().unwrap()));
    }

    #[test]
    fn only_on_link_drops_other_private_networks() {
        let s = LocalScope::new(vec!["100.64.0.0/10".parse().unwrap()]);
        s.set_on_link(vec![
            "192.168.1.0/24".parse().unwrap(),
            "fe80::/64".parse().unwrap(),
        ]);
        let ip = |a: &str| a.parse::<IpAddr>().unwrap();
        for a in ["192.168.1.9", "10.0.0.9", "fe80::9"] {
            assert!(s.contains(ip(a)), "{a}");
        }
        s.set_only_on_link(true);
        for a in [
            "192.168.1.9",
            "::ffff:192.168.1.9",
            "100.70.0.1",
            "127.0.0.1",
        ] {
            assert!(s.contains(ip(a)), "{a}");
        }
        for a in ["10.0.0.9", "192.168.2.9", "fe80::9", "8.8.8.8"] {
            assert!(!s.contains(ip(a)), "{a}");
        }
    }

    #[test]
    fn chosen_addrs_only_while_restricted() {
        let s = LocalScope::new(vec![]);
        assert_eq!(s.chosen_addrs(), None);
        s.set_only_on_link(true);
        assert_eq!(s.chosen_addrs(), Some(vec![]), "no source: nothing");
        let ip = |a: &str| a.parse::<IpAddr>().unwrap();
        let src: InterfaceSource = Arc::new(move || {
            Some(vec![
                (ip("192.168.1.20"), 24),
                (ip("fe80::20"), 64),
                (ip("2001:db8::20"), 64),
                (ip("2001:db8::20"), 128),
            ])
        });
        s.set_interface_source(Some(src));
        let want = vec![ip("192.168.1.20"), ip("2001:db8::20")];
        assert_eq!(s.chosen_addrs(), Some(want));
    }

    #[test]
    fn interface_source_replaces_the_os_list() {
        let s = LocalScope::new(vec![]);
        let public: IpAddr = "198.51.100.7".parse().unwrap();
        s.refresh(None);
        assert!(!s.contains(public), "not on any real interface here");
        // A platform source that includes a (docker-like) 198.51.100.0/24 interface...
        let src: InterfaceSource = Arc::new(|| Some(vec![("198.51.100.1".parse().unwrap(), 24)]));
        s.set_interface_source(Some(src));
        s.refresh(None);
        assert!(s.contains(public));
        assert_eq!(s.on_link(), vec!["198.51.100.0/24".parse().unwrap()]);
        // ...and one that filtered it out: it is no longer on-link.
        let src: InterfaceSource = Arc::new(|| Some(vec![("192.168.1.20".parse().unwrap(), 24)]));
        s.set_interface_source(Some(src));
        s.refresh(None);
        assert!(!s.contains(public));
        // Bound to a specific address: only that interface counts.
        s.refresh(Some("10.0.0.1".parse().unwrap()));
        assert!(s.on_link().is_empty());
        // A source answering `None` falls back to the OS list.
        let src: InterfaceSource = Arc::new(|| None);
        s.set_interface_source(Some(src));
        s.refresh(None);
        assert_eq!(s.on_link(), on_link_prefixes(None).unwrap());
    }

    #[test]
    fn reads_interfaces() {
        let all = on_link_prefixes(None).unwrap();
        assert!(!all.is_empty(), "loopback at least");
        let lo = on_link_prefixes(Some("127.0.0.1".parse().unwrap())).unwrap();
        assert!(lo.iter().all(|p| p.contains("127.0.0.1".parse().unwrap())));
    }
}
