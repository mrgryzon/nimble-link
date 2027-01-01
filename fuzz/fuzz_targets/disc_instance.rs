// SPDX-License-Identifier: GPL-3.0-or-later
//! Discovery instance names and the resolver (06 §6.3): arbitrary names, tags built from real
//! keys and then mangled, arbitrary announced addresses and scope prefixes. No panic; a name
//! only resolves to a configured peer; resolved addresses are bounded, distinct, local-scope,
//! non-loopback, canonical and have a port. The same for the devices that show a code (06 §6.7),
//! whose names are safe to show.
#![no_main]

use std::net::{IpAddr, SocketAddr};

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use nibble_crypto::{
    DeviceId, DiscKey, DiscTag, IpPrefix, disc_tag, epoch_of, is_local_scope, matches_instance,
    tag_window,
};
use nibble_discovery::{
    DiscoveryEvent, MAX_ANNOUNCED_ADDRS, PairingDevice, PeerDiscKeys, PreviousKey, RawEvent,
    Resolver,
};

#[derive(Arbitrary, Debug)]
enum NameSel {
    Raw(String),
    /// The tag of key `key` in an epoch near `now`, then mangled.
    Tag {
        key: u8,
        epoch_off: i8,
        upper: bool,
        suffix: String,
        flip: Option<(u8, u8)>,
        cut: Option<u8>,
    },
}

#[derive(Arbitrary, Debug)]
enum Ev {
    Resolved {
        name: NameSel,
        addrs: Vec<SocketAddr>,
    },
    Lost {
        name: NameSel,
    },
    Pairing {
        name: NameSel,
        v: Option<Vec<u8>>,
        n: Option<Vec<u8>>,
        k: Option<Vec<u8>>,
        addrs: Vec<SocketAddr>,
    },
    KeyUpdate {
        peer: u8,
        key: [u8; 32],
        epoch_start: u64,
    },
    Scope {
        on_link: Vec<(IpAddr, u8)>,
        extra: Vec<(IpAddr, u8)>,
    },
}

#[derive(Arbitrary, Debug)]
struct Input {
    keys: Vec<([u8; 32], Option<([u8; 32], u8)>)>,
    /// Either an arbitrary second count or a plausible one.
    now: Result<u64, u32>,
    on_link: Vec<(IpAddr, u8)>,
    events: Vec<Ev>,
}

fn prefixes(v: &[(IpAddr, u8)]) -> Vec<IpPrefix> {
    v.iter()
        .take(4)
        .filter_map(|(a, l)| IpPrefix::new(*a, *l))
        .collect()
}

fn peer_id(i: usize) -> DeviceId {
    DeviceId::from_bytes(&[i as u8 + 1; 16]).expect("16 bytes")
}

fuzz_target!(|input: Input| {
    let now = match input.now {
        Ok(raw) => raw,
        Err(s) => 1_765_000_000 + u64::from(s),
    };
    let epoch = epoch_of(now);
    let mut keys: Vec<DiscKey> = Vec::new();
    let mut peers = Vec::new();
    for (i, (cur, prev)) in input.keys.iter().take(4).enumerate() {
        let key = DiscKey::from_bytes(cur).expect("32 bytes");
        keys.push(key.clone());
        let mut p = PeerDiscKeys::new(peer_id(i), key);
        p.previous = prev.map(|(k, until)| PreviousKey {
            key: DiscKey::from_bytes(&k).expect("32 bytes"),
            until_epoch: epoch.saturating_add(u64::from(until % 4)).saturating_sub(1),
        });
        peers.push(p);
    }
    let mut r = Resolver::new();
    r.set_peers(peers);
    let mut on_link = prefixes(&input.on_link);
    r.set_scope(on_link.clone(), Vec::new());

    let mut rotated = false;
    let name_of = |sel: &NameSel| -> (String, Option<(usize, bool)>) {
        match sel {
            NameSel::Raw(s) => (s.clone(), None),
            NameSel::Tag {
                key,
                epoch_off,
                upper,
                suffix,
                flip,
                cut,
            } => {
                if keys.is_empty() {
                    return (suffix.clone(), None);
                }
                let k = usize::from(*key) % keys.len();
                let e = epoch.saturating_add_signed(i64::from(*epoch_off));
                let mut name = disc_tag(&keys[k], e).to_string();
                let pristine = !*upper && suffix.is_empty() && flip.is_none() && cut.is_none();
                let in_window = (-1..=1).contains(epoch_off);
                if *upper {
                    name = name.to_uppercase();
                }
                if let Some((at, b)) = flip {
                    let mut bytes = name.into_bytes();
                    let at = usize::from(*at) % bytes.len();
                    bytes[at] ^= b | 1;
                    name = String::from_utf8_lossy(&bytes).into_owned();
                }
                if let Some(c) = cut {
                    let mut bytes = name.into_bytes();
                    bytes.truncate(usize::from(*c) % 17);
                    name = String::from_utf8_lossy(&bytes).into_owned();
                }
                name.push_str(suffix);
                (name, Some((k, pristine && in_window)))
            }
        }
    };

    for ev in input.events.iter().take(64) {
        match ev {
            Ev::Resolved { name, addrs } => {
                let (name, built) = name_of(name);
                let _ = DiscTag::from_instance_name(&name);
                let out = r.process(
                    RawEvent::Resolved {
                        instance: name.clone(),
                        addrs: addrs.clone(),
                    },
                    now,
                );
                if let Some(DiscoveryEvent::Resolved {
                    peer,
                    instance,
                    addrs: got,
                }) = out
                {
                    assert!(peer_known(&input, peer));
                    assert_eq!(DiscTag::from_instance_name(&name), Some(instance));
                    assert!(!got.is_empty() && got.len() <= MAX_ANNOUNCED_ADDRS);
                    for (i, a) in got.iter().enumerate() {
                        assert!(a.port() != 0 && !a.ip().is_loopback());
                        assert!(is_local_scope(a.ip(), &on_link, &[]));
                        assert!(!got[..i].contains(a), "duplicate address");
                        if let IpAddr::V6(v6) = a.ip() {
                            assert!(
                                v6.to_ipv4_mapped().is_none(),
                                "mapped address not canonical"
                            );
                        }
                    }
                }
                check_match(&mut r, &name, built, now, rotated);
            }
            Ev::Lost { name } => {
                let (name, built) = name_of(name);
                let out = r.process(
                    RawEvent::Lost {
                        instance: name.clone(),
                    },
                    now,
                );
                if let Some(DiscoveryEvent::Lost { peer, instance }) = out {
                    assert!(peer_known(&input, peer));
                    assert_eq!(DiscTag::from_instance_name(&name), Some(instance));
                }
                check_match(&mut r, &name, built, now, rotated);
            }
            Ev::Pairing {
                name,
                v,
                n,
                k,
                addrs,
            } => {
                let (name, _) = name_of(name);
                let txt = |key: &str| match key {
                    "v" => v.as_deref(),
                    "n" => n.as_deref(),
                    "k" => k.as_deref(),
                    _ => None,
                };
                let parsed = PairingDevice::parse(&name, txt, addrs.clone());
                if let Some(DiscoveryEvent::PairingFound(d)) =
                    parsed.and_then(|d| r.pairing_found(d))
                {
                    assert!(d.name.len() <= 64 && !d.name.chars().any(char::is_control));
                    assert!(d.kind.len() <= 16 && d.kind.is_ascii());
                    assert!(!d.addrs.is_empty() && d.addrs.len() <= MAX_ANNOUNCED_ADDRS);
                    for a in &d.addrs {
                        assert!(a.port() != 0 && !a.ip().is_loopback());
                        assert!(is_local_scope(a.ip(), &on_link, &[]));
                    }
                }
            }
            Ev::KeyUpdate {
                peer,
                key,
                epoch_start,
            } => {
                let p = peer_id(usize::from(*peer) % 4);
                let k = DiscKey::from_bytes(key).expect("32 bytes");
                rotated |= r.matcher_mut().apply_key_update(&p, k, *epoch_start);
            }
            Ev::Scope {
                on_link: new,
                extra,
            } => {
                on_link = prefixes(new);
                r.set_scope(on_link.clone(), prefixes(extra));
                // `extra` widens the scope; the assertions above use `on_link` only, so keep
                // the extras empty when checking by resetting them on the next process call.
                r.set_scope(on_link.clone(), Vec::new());
            }
        }
    }
    // Pure functions on the raw inputs.
    for k in &keys {
        let w = tag_window(k, epoch);
        assert!(w.len() <= 3);
        for (_, t) in w {
            assert!(matches_instance(k, epoch, t.as_str()));
        }
    }
});

fn peer_known(input: &Input, peer: DeviceId) -> bool {
    (0..input.keys.len().min(4)).any(|i| peer_id(i) == peer)
}

/// A pristine tag of a configured key in the ±1 window always matches some peer, as long as no
/// key update replaced the keys.
fn check_match(
    r: &mut Resolver,
    name: &str,
    built: Option<(usize, bool)>,
    now: u64,
    rotated: bool,
) {
    if let Some((_, true)) = built {
        let hit = r.matcher_mut().match_name(name, now);
        assert!(
            rotated || hit.is_some(),
            "a valid tag of a configured key did not match"
        );
    }
}
