// SPDX-License-Identifier: GPL-3.0-or-later
//! Property tests of the pairing URI codec (docs/protocol/02 §2.1): the parser never panics on
//! any input, and generate → encode → parse is the identity and stays within 512 bytes.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use nibble_crypto::uri::PAIRING_URI_MAX_LEN;
use nibble_crypto::{Identity, PairingSecret, PairingUri, PublicKey};
use proptest::prelude::*;

fn key() -> impl Strategy<Value = PublicKey> {
    any::<[u8; 32]>().prop_map(|seed| Identity::from_secret_bytes(&seed).unwrap().public_key())
}

fn secret() -> impl Strategy<Value = PairingSecret> {
    any::<[u8; 16]>().prop_map(|b| PairingSecret::from_bytes(&b).unwrap())
}

fn addr() -> impl Strategy<Value = SocketAddr> {
    let v4 = any::<u32>().prop_map(|a| IpAddr::V4(Ipv4Addr::from(a)));
    let v6 = any::<u128>().prop_map(|a| IpAddr::V6(Ipv6Addr::from(a)));
    (prop_oneof![v4, v6], 1u16..=u16::MAX)
        .prop_map(|(ip, port)| SocketAddr::new(ip, port))
        .prop_filter("valid in a URI", |a| {
            let ip = a.ip().to_canonical();
            !(ip.is_unspecified()
                || ip.is_multicast()
                || ip == IpAddr::V4(Ipv4Addr::BROADCAST)
                || matches!(a.ip(), IpAddr::V6(v) if v.is_unicast_link_local()))
        })
}

/// A valid URI text, then mutated by `edits` (byte replacements/insertions/deletions).
fn mutated() -> impl Strategy<Value = String> {
    (
        key(),
        secret(),
        prop::collection::vec(addr(), 1..10),
        proptest::option::of(".{0,40}"),
        prop::collection::vec((any::<usize>(), any::<u8>(), 0u8..3), 0..6),
    )
        .prop_map(|(pk, s, addrs, name, edits)| {
            let uri = PairingUri::generate(pk, s, &addrs, name.as_deref()).unwrap();
            let mut b = uri.to_uri().as_bytes().to_vec();
            for (pos, byte, op) in edits {
                let i = pos % (b.len() + 1);
                match op {
                    0 if i < b.len() => b[i] = byte,
                    1 => b.insert(i, byte),
                    _ if i < b.len() => {
                        b.remove(i);
                    }
                    _ => {}
                }
            }
            String::from_utf8_lossy(&b).into_owned()
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn parser_never_panics(s in ".{0,600}") {
        let _ = PairingUri::parse(&s);
    }

    #[test]
    fn parser_never_panics_on_near_valid(s in mutated()) {
        if let Ok(uri) = PairingUri::parse(&s) {
            // Whatever parses re-encodes to something that parses to the same value.
            let again = uri.to_uri();
            prop_assert_eq!(PairingUri::parse(&again).unwrap(), uri);
        }
    }

    #[test]
    fn query_soup_never_panics(
        parts in prop::collection::vec(
            prop_oneof![
                Just("v=1".to_owned()), Just("pk=".to_owned()), Just("s=".to_owned()),
                Just("a=".to_owned()), Just("n=".to_owned()), Just("%".to_owned()),
                Just("%5B".to_owned()), Just("&".to_owned()), Just("=".to_owned()),
                "[a-zA-Z0-9_:,.%\\[\\]-]{0,12}",
            ],
            0..20,
        )
    ) {
        let s = format!("nibble://pair?{}", parts.concat());
        let _ = PairingUri::parse(&s);
    }

    #[test]
    fn generate_parse_round_trip(
        pk in key(),
        s in secret(),
        addrs in prop::collection::vec(addr(), 1..12),
        name in proptest::option::of("\\PC{0,80}"),
    ) {
        let uri = PairingUri::generate(pk, s, &addrs, name.as_deref()).unwrap();
        let text = uri.to_uri();
        prop_assert!(text.len() <= PAIRING_URI_MAX_LEN);
        prop_assert!(!uri.addrs.is_empty() && uri.addrs.len() <= 8);
        // The kept addresses are a prefix of the input, in order.
        prop_assert_eq!(&uri.addrs[..], &addrs[..uri.addrs.len()]);
        if let (Some(kept), Some(given)) = (&uri.name, &name) {
            prop_assert!(given.starts_with(kept.as_str()));
        }
        let parsed = PairingUri::parse(&text).unwrap();
        prop_assert_eq!(parsed.to_uri(), text);
        prop_assert_eq!(parsed, uri);
    }
}
