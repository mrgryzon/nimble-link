// SPDX-License-Identifier: GPL-3.0-or-later
//! The address cache snapshot loader (06 §6.3-6.4, SR1-13): arbitrary JSON from untrusted
//! storage. `[scope selector, json...]`. No panic; after loading, per peer at most 8 distinct
//! local-scope addresses, unbound ones manual only, no loopback unless manual; the bounds hold
//! after further updates; snapshot -> load -> snapshot is stable.
#![no_main]

use std::net::SocketAddr;

use libfuzzer_sys::fuzz_target;
use nibble_crypto::{DeviceId, IpPrefix, is_local_scope};
use nibble_discovery::{
    AddrSource, AddressCache, CacheSnapshot, CachedAddress, MAX_CANDIDATES_PER_PEER,
};

fn scope(sel: u8) -> (Vec<IpPrefix>, Vec<IpPrefix>) {
    let p = |s: &str| s.parse::<IpPrefix>().expect("static prefix");
    match sel % 4 {
        0 => (vec![], vec![]),
        1 => (vec![p("203.0.113.0/24")], vec![]),
        2 => (vec![], vec![p("100.64.0.0/10"), p("2001:db8::/32")]),
        _ => (vec![p("198.51.100.0/24")], vec![p("0.0.0.0/0")]),
    }
}

fn check_list(list: &[CachedAddress], on_link: &[IpPrefix], extra: &[IpPrefix], unbound: bool) {
    assert!(
        list.len() <= MAX_CANDIDATES_PER_PEER,
        "list above the bound"
    );
    for (i, e) in list.iter().enumerate() {
        assert!(e.addr.port() != 0);
        assert!(
            is_local_scope(e.addr.ip(), on_link, extra),
            "out of scope address kept"
        );
        assert!(
            !e.addr.ip().is_loopback() || e.source == AddrSource::Manual,
            "non-manual loopback kept"
        );
        assert!(
            !unbound || e.source == AddrSource::Manual,
            "unbound entry is not manual"
        );
        assert!(
            !list[..i].iter().any(|x| x.addr == e.addr),
            "duplicate address"
        );
    }
}

fn check_snapshot(s: &CacheSnapshot, on_link: &[IpPrefix], extra: &[IpPrefix]) {
    assert_eq!(s.version, 1);
    check_list(&s.unbound, on_link, extra, true);
    for (id, list) in &s.peers {
        id.parse::<DeviceId>().expect("stored peer ids parse");
        assert!(!list.is_empty());
        check_list(list, on_link, extra, false);
    }
}

fuzz_target!(|data: &[u8]| {
    let [sel, json @ ..] = data else {
        return;
    };
    let (on_link, extra) = scope(*sel);
    let Ok(snap) = serde_json::from_slice::<CacheSnapshot>(json) else {
        return;
    };
    let _ = format!("{snap:?}");
    let mut cache = AddressCache::from_snapshot(snap.clone(), on_link.clone(), extra.clone());
    let first = cache.snapshot();
    check_snapshot(&first, &on_link, &extra);

    // Candidates: at most 8 bound + 8 unbound, distinct, in scope.
    let mut ids: Vec<DeviceId> = snap
        .peers
        .iter()
        .filter_map(|(p, _)| p.parse::<DeviceId>().ok())
        .collect();
    ids.push(DeviceId::from_bytes(&[9; 16]).expect("16 bytes"));
    for id in &ids {
        let c = cache.candidates(id);
        assert!(c.len() <= 2 * MAX_CANDIDATES_PER_PEER);
        for (i, a) in c.iter().enumerate() {
            assert!(is_local_scope(a.ip(), &on_link, &extra));
            assert!(!c[..i].contains(a));
        }
    }

    // Stable under save and load.
    let json2 = serde_json::to_vec(&first).expect("snapshot serialises");
    let again: CacheSnapshot = serde_json::from_slice(&json2).expect("snapshot parses");
    let reloaded = AddressCache::from_snapshot(again, on_link.clone(), extra.clone());
    assert_eq!(reloaded.snapshot(), first);

    // Further updates keep the bounds.
    let probe: Vec<SocketAddr> = (1..=12u8)
        .map(|i| SocketAddr::from(([192, 168, 7, i], 4000 + u16::from(i))))
        .collect();
    for (n, id) in ids.iter().enumerate() {
        let now = 1_000 + n as u64;
        cache.add_discovered(*id, &probe, now);
        cache.add_pairing(*id, &probe[..3], now);
        if let Some(a) = first
            .peers
            .iter()
            .find(|(p, _)| p.parse::<DeviceId>().ok().as_ref() == Some(id))
            .and_then(|(_, l)| l.first())
        {
            cache.record_success(*id, a.addr, now);
            cache.record_failure(*id, a.addr, now);
        }
        let _ = cache.add_manual(Some(*id), probe[n % probe.len()], now);
    }
    check_snapshot(&cache.snapshot(), &on_link, &extra);
});
