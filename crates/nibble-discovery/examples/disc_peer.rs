// SPDX-License-Identifier: GPL-3.0-or-later
//! Test peer for `docker/avahi-fallback.sh`: advertises under a tag derived from `--key`, browses
//! for the tag of `--peer-key` and prints what it sees. Never run it on the host network.
//!
//! ```text
//! disc_peer --backend mdns|avahi|auto --key HEX64 --peer-key HEX64 --port N --secs S [--pair-name NAME]
//! ```
//!
//! Output lines: `backend: <name>`, `mdns-sd failed: <error>`, `RESOLVED <addrs>`, `LOST`,
//! and with `--pair-name`, which also announces a window with a code: `PAIRING <name> <kind> <addrs>`.
//! Exit status 0 if the peer was resolved before the time ran out, else 1.

#![allow(clippy::print_stdout)]

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nibble_crypto::{DiscKey, DiscTag, Identity};
use nibble_discovery::{
    Advertisement, AvahiBackend, AvahiConfig, DiscoveryBackend, DiscoveryEvent, EventSink,
    MdnsBackend, MdnsConfig, PairingAdvertisement, PeerDiscKeys,
};

fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1))
        .cloned()
}

fn key(hex: &str) -> DiscKey {
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect();
    DiscKey::from_bytes(&bytes).expect("32 bytes")
}

fn main() {
    let which = arg("--backend").unwrap_or_else(|| "auto".into());
    let own = key(&arg("--key").expect("--key"));
    let peer_key = key(&arg("--peer-key").expect("--peer-key"));
    let port: u16 = arg("--port").and_then(|p| p.parse().ok()).unwrap_or(40000);
    let secs: u64 = arg("--secs").and_then(|p| p.parse().ok()).unwrap_or(20);

    let (tx, rx) = mpsc::channel();
    let sink: EventSink = Arc::new(move |e| {
        let _ = tx.send(e);
    });
    let mut be: Box<dyn DiscoveryBackend> = match which.as_str() {
        "avahi" => Box::new(AvahiBackend::new(AvahiConfig::default(), sink).expect("avahi")),
        "mdns" => Box::new(MdnsBackend::new(MdnsConfig::default(), sink).expect("mdns-sd")),
        _ => match MdnsBackend::new(MdnsConfig::default(), sink.clone()) {
            Ok(b) => Box::new(b),
            Err(e) => {
                println!("mdns-sd failed: {e}");
                Box::new(AvahiBackend::new(AvahiConfig::default(), sink).expect("avahi"))
            }
        },
    };
    println!(
        "backend: {}",
        if which == "auto" { "see above" } else { &which }
    );
    be.set_peers(vec![PeerDiscKeys::new(
        Identity::generate().device_id(),
        peer_key,
    )]);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    be.browse().expect("browse");
    be.advertise(Advertisement { key: own, port }, now)
        .expect("advertise");
    if let Some(name) = arg("--pair-name") {
        be.browse_pairing(true).expect("browse pairing");
        be.advertise_pairing(Some(PairingAdvertisement {
            instance: DiscTag::random(),
            name,
            kind: "laptop".into(),
            port,
        }))
        .expect("advertise pairing");
    }
    println!("ready");
    let end = Instant::now() + Duration::from_secs(secs);
    let mut resolved = false;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left.min(Duration::from_secs(1))) {
            Ok(DiscoveryEvent::Resolved { addrs, .. }) => {
                resolved = true;
                println!("RESOLVED {addrs:?}");
            }
            Ok(DiscoveryEvent::Lost { .. }) => println!("LOST"),
            Ok(DiscoveryEvent::PairingFound(d)) => {
                println!("PAIRING {} {} {:?}", d.name, d.kind, d.addrs);
            }
            Ok(DiscoveryEvent::PairingLost { .. }) => println!("PAIRING LOST"),
            Err(_) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let _ = be.tick(now);
            }
        }
    }
    be.stop();
    std::process::exit(i32::from(!resolved));
}
