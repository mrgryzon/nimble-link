// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns raw "instance resolved/removed" observations into [`DiscoveryEvent`]s: tag matching
//! plus the local-scope filter on announced addresses (06 §6.3). Shared by every backend.

use std::net::{IpAddr, SocketAddr};

use nibble_crypto::{IpPrefix, is_local_scope};

use crate::backend::DiscoveryEvent;
use crate::matcher::{PeerDiscKeys, TagMatcher};
use crate::pairing::PairingDevice;

/// At most this many announced addresses are passed on per resolved instance (06 §6.3).
pub const MAX_ANNOUNCED_ADDRS: usize = 8;

/// A platform-neutral observation of the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawEvent {
    /// An instance was resolved. `instance` is the DNS-SD instance name (the tag, possibly with
    /// a conflict suffix), `addrs` the announced `ip:port` pairs.
    Resolved {
        /// Instance name as browsed.
        instance: String,
        /// Announced socket addresses.
        addrs: Vec<SocketAddr>,
    },
    /// An instance went away.
    Lost {
        /// Instance name as browsed.
        instance: String,
    },
}

/// Matching and filtering state of a browser.
#[derive(Debug, Default)]
pub struct Resolver {
    matcher: TagMatcher,
    on_link: Vec<IpPrefix>,
    extra_local: Vec<IpPrefix>,
}

impl Resolver {
    /// A resolver with no peers and no extra prefixes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the peers to match against.
    pub fn set_peers(&mut self, peers: Vec<PeerDiscKeys>) {
        self.matcher.set_peers(peers);
    }

    /// The matcher, e.g. to apply a `DiscoveryKeyUpdate`.
    pub fn matcher_mut(&mut self) -> &mut TagMatcher {
        &mut self.matcher
    }

    /// The on-link prefixes of our listening interfaces (from the OS) and the user's extra
    /// local-scope prefixes (03 §3.1, ADR 0010 #8).
    pub fn set_scope(&mut self, on_link: Vec<IpPrefix>, extra_local: Vec<IpPrefix>) {
        self.on_link = on_link;
        self.extra_local = extra_local;
    }

    /// Update only the on-link prefixes (network change).
    pub fn set_on_link(&mut self, on_link: Vec<IpPrefix>) {
        self.on_link = on_link;
    }

    /// Process one observation at `now_unix`. `None` if the name matches no peer or no announced
    /// address is usable.
    pub fn process(&mut self, ev: RawEvent, now_unix: u64) -> Option<DiscoveryEvent> {
        match ev {
            RawEvent::Resolved { instance, addrs } => {
                let (peer, tag) = self.matcher.match_name(&instance, now_unix)?;
                let addrs = self.filter(&addrs);
                if addrs.is_empty() {
                    tracing::debug!(%peer, "matched instance announced no usable local address");
                    return None;
                }
                Some(DiscoveryEvent::Resolved {
                    peer,
                    instance: tag,
                    addrs,
                })
            }
            RawEvent::Lost { instance } => {
                let (peer, tag) = self.matcher.match_name(&instance, now_unix)?;
                Some(DiscoveryEvent::Lost {
                    peer,
                    instance: tag,
                })
            }
        }
    }

    /// A device that shows a code: `None` without a usable address.
    pub fn pairing_found(&self, mut d: PairingDevice) -> Option<DiscoveryEvent> {
        d.addrs = self.filter(&d.addrs);
        (!d.addrs.is_empty()).then_some(DiscoveryEvent::PairingFound(d))
    }

    /// Keep local-scope, non-loopback, port-bearing addresses; canonicalise IPv4-mapped IPv6;
    /// deduplicate; cap at [`MAX_ANNOUNCED_ADDRS`].
    fn filter(&self, addrs: &[SocketAddr]) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        for a in addrs {
            let a = canonical(*a);
            // Loopback is local scope in general but never a useful address for a remote peer.
            if a.port() == 0
                || a.ip().is_loopback()
                || !is_local_scope(a.ip(), &self.on_link, &self.extra_local)
                || out.contains(&a)
            {
                continue;
            }
            out.push(a);
            if out.len() == MAX_ANNOUNCED_ADDRS {
                break;
            }
        }
        out
    }
}

/// An IPv4-mapped IPv6 socket address as plain IPv4; everything else unchanged (keeps scope ids).
pub(crate) fn canonical(a: SocketAddr) -> SocketAddr {
    match a {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => a,
        },
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_crypto::{DiscKey, Identity, disc_tag};

    const NOW: u64 = 2_000_000 * 900 + 10;

    fn setup() -> (Resolver, nibble_crypto::DeviceId, DiscKey) {
        let p = Identity::generate().device_id();
        let k = DiscKey::from_bytes(&[7; 32]).unwrap();
        let mut r = Resolver::new();
        r.set_peers(vec![PeerDiscKeys::new(p, k.clone())]);
        (r, p, k)
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn resolves_and_filters_scope() {
        let (mut r, p, k) = setup();
        r.set_scope(vec!["203.0.113.0/24".parse().unwrap()], vec![]);
        let inst = disc_tag(&k, 2_000_000).to_string();
        let ev = r
            .process(
                RawEvent::Resolved {
                    instance: inst.clone(),
                    addrs: vec![
                        sa("192.168.1.5:5000"),
                        sa("8.8.8.8:5000"),
                        sa("127.0.0.1:5000"),
                        sa("[::ffff:10.0.0.2]:5000"),
                        sa("203.0.113.9:5000"),
                        sa("192.168.1.5:5000"),
                        sa("192.168.1.6:0"),
                        sa("[2001:db8::1]:5000"),
                        sa("[fd00::1]:5000"),
                    ],
                },
                NOW,
            )
            .unwrap();
        match ev {
            DiscoveryEvent::Resolved {
                peer,
                addrs,
                instance,
            } => {
                assert_eq!(peer, p);
                assert_eq!(instance.as_str(), inst);
                assert_eq!(
                    addrs,
                    vec![
                        sa("192.168.1.5:5000"),
                        sa("10.0.0.2:5000"),
                        sa("203.0.113.9:5000"),
                        sa("[fd00::1]:5000")
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_names_and_empty_results_are_ignored() {
        let (mut r, _, k) = setup();
        let other = DiscKey::from_bytes(&[8; 32]).unwrap();
        let raw = |name: String, a: &str| RawEvent::Resolved {
            instance: name,
            addrs: vec![sa(a)],
        };
        assert!(
            r.process(
                raw(disc_tag(&other, 2_000_000).to_string(), "10.0.0.1:1"),
                NOW
            )
            .is_none()
        );
        assert!(
            r.process(raw("My Printer".into(), "10.0.0.1:1"), NOW)
                .is_none()
        );
        assert!(
            r.process(raw(disc_tag(&k, 2_000_000).to_string(), "8.8.8.8:1"), NOW)
                .is_none()
        );
        assert!(
            r.process(
                RawEvent::Lost {
                    instance: "x".into()
                },
                NOW
            )
            .is_none()
        );
    }

    #[test]
    fn caps_addresses_and_reports_lost() {
        let (mut r, p, k) = setup();
        let inst = format!("{} (2)", disc_tag(&k, 2_000_000 - 1));
        let addrs: Vec<SocketAddr> = (1..=20).map(|i| sa(&format!("10.0.0.{i}:9"))).collect();
        match r.process(
            RawEvent::Resolved {
                instance: inst.clone(),
                addrs,
            },
            NOW,
        ) {
            Some(DiscoveryEvent::Resolved { addrs, .. }) => {
                assert_eq!(addrs.len(), MAX_ANNOUNCED_ADDRS)
            }
            other => panic!("{other:?}"),
        }
        match r.process(RawEvent::Lost { instance: inst }, NOW) {
            Some(DiscoveryEvent::Lost { peer, .. }) => assert_eq!(peer, p),
            other => panic!("{other:?}"),
        }
    }
}
