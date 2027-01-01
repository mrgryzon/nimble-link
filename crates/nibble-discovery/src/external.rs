// SPDX-License-Identifier: GPL-3.0-or-later
//! `ExternalFeed`: a backend the platform drives (Android `NsdManager`, 06 §6.6). The platform
//! pushes found/resolved/lost observations in, the same tag matching and scope filtering as
//! every backend applies, and our own advertisement is handed back to the platform to register.

use std::net::SocketAddr;
use std::sync::Arc;

use nibble_crypto::{DiscTag, IpPrefix, disc_tag, epoch_of};

use crate::backend::{Advertisement, DiscoveryBackend, DiscoveryError, DiscoveryEvent, EventSink};
use crate::matcher::PeerDiscKeys;
use crate::pairing::{PairingAdvertisement, PairingDevice};
use crate::resolver::{RawEvent, Resolver};

/// The instance the platform must register with its mDNS responder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdvertisedInstance {
    /// DNS-SD instance name for the current epoch.
    pub instance: DiscTag,
    /// SRV port.
    pub port: u16,
}

/// Commands to the platform (maps to `PlatformHooks::start/stop_discovery` plus registration).
pub trait PlatformControl: Send + Sync {
    /// Register `instance` (replacing any previous one), or unregister with `None`.
    fn set_advertisement(&self, instance: Option<AdvertisedInstance>);
    /// Start or stop browsing.
    fn set_browsing(&self, on: bool);
    /// Register this on `_nibble-pair._udp` (06 §6.7), or unregister with `None`.
    fn set_pairing_advertisement(&self, _adv: Option<PairingAdvertisement>) {}
    /// Start or stop browsing `_nibble-pair._udp`.
    fn set_pairing_browsing(&self, _on: bool) {}
}

/// The platform-fed backend.
pub struct ExternalFeed {
    control: Arc<dyn PlatformControl>,
    sink: EventSink,
    resolver: Resolver,
    adv: Option<(Advertisement, u64)>,
    browsing: bool,
    pairing_adv: Option<PairingAdvertisement>,
    pairing_browsing: bool,
}

impl std::fmt::Debug for ExternalFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalFeed")
            .field("advertising", &self.adv.is_some())
            .field("browsing", &self.browsing)
            .finish_non_exhaustive()
    }
}

impl ExternalFeed {
    /// A feed that reports matches to `sink` and commands `control`.
    pub fn new(control: Arc<dyn PlatformControl>, sink: EventSink) -> Self {
        Self {
            control,
            sink,
            resolver: Resolver::new(),
            adv: None,
            browsing: false,
            pairing_adv: None,
            pairing_browsing: false,
        }
    }

    /// Set the on-link prefixes of the network (from `NetworkMonitor`) and the extra local-scope
    /// prefixes from the settings.
    pub fn set_scope(&mut self, on_link: Vec<IpPrefix>, extra_local: Vec<IpPrefix>) {
        self.resolver.set_scope(on_link, extra_local);
    }

    /// The platform resolved an instance (`NsdManager` resolve or service-info callback).
    /// Ignored while not browsing.
    pub fn push_resolved(&mut self, instance: &str, addrs: Vec<SocketAddr>, now_unix: u64) {
        self.push(
            RawEvent::Resolved {
                instance: instance.to_owned(),
                addrs,
            },
            now_unix,
        );
    }

    /// The platform saw an instance disappear.
    pub fn push_lost(&mut self, instance: &str, now_unix: u64) {
        self.push(
            RawEvent::Lost {
                instance: instance.to_owned(),
            },
            now_unix,
        );
    }

    /// The platform resolved an instance of `_nibble-pair._udp`; `txt` are its TXT strings.
    pub fn push_pairing_resolved(
        &mut self,
        instance: &str,
        txt: &[(String, Vec<u8>)],
        addrs: Vec<SocketAddr>,
    ) {
        if !self.pairing_browsing {
            return;
        }
        let get = |k: &str| {
            txt.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_slice())
        };
        if let Some(e) =
            PairingDevice::parse(instance, get, addrs).and_then(|d| self.resolver.pairing_found(d))
        {
            (self.sink)(e);
        }
    }

    /// The platform saw an instance of `_nibble-pair._udp` disappear.
    pub fn push_pairing_lost(&mut self, instance: &str) {
        if self.pairing_browsing
            && let Some(instance) = DiscTag::from_instance_name(instance)
        {
            (self.sink)(DiscoveryEvent::PairingLost { instance });
        }
    }

    fn push(&mut self, ev: RawEvent, now_unix: u64) {
        if !self.browsing {
            return;
        }
        if let Some(out) = self.resolver.process(ev, now_unix) {
            (self.sink)(out);
        }
    }

    /// What should currently be registered, if anything.
    pub fn advertised(&self) -> Option<AdvertisedInstance> {
        self.adv.as_ref().map(|(a, epoch)| AdvertisedInstance {
            instance: disc_tag(&a.key, *epoch),
            port: a.port,
        })
    }

    /// The platform's registration failed or the network changed: ask for the registration to be
    /// repeated (the platform retries with backoff, 06 §6.6).
    pub fn reregister(&mut self) {
        self.control.set_advertisement(self.advertised());
        if self.pairing_adv.is_some() {
            self.control
                .set_pairing_advertisement(self.pairing_adv.clone());
        }
    }
}

impl DiscoveryBackend for ExternalFeed {
    fn set_peers(&mut self, peers: Vec<PeerDiscKeys>) {
        self.resolver.set_peers(peers);
    }

    fn advertise(&mut self, adv: Advertisement, now_unix: u64) -> Result<(), DiscoveryError> {
        self.adv = Some((adv, epoch_of(now_unix)));
        self.control.set_advertisement(self.advertised());
        Ok(())
    }

    fn stop_advertising(&mut self) {
        if self.adv.take().is_some() {
            self.control.set_advertisement(None);
        }
    }

    fn browse(&mut self) -> Result<(), DiscoveryError> {
        self.browsing = true;
        self.control.set_browsing(true);
        Ok(())
    }

    fn stop_browse(&mut self) {
        if std::mem::take(&mut self.browsing) {
            self.control.set_browsing(false);
        }
    }

    fn advertise_pairing(
        &mut self,
        adv: Option<PairingAdvertisement>,
    ) -> Result<(), DiscoveryError> {
        if self.pairing_adv != adv {
            self.pairing_adv = adv.clone();
            self.control.set_pairing_advertisement(adv);
        }
        Ok(())
    }

    fn browse_pairing(&mut self, on: bool) -> Result<(), DiscoveryError> {
        if self.pairing_browsing != on {
            self.pairing_browsing = on;
            self.control.set_pairing_browsing(on);
        }
        Ok(())
    }

    fn tick(&mut self, now_unix: u64) -> Result<(), DiscoveryError> {
        if let Some((_, epoch)) = &mut self.adv {
            let now = epoch_of(now_unix);
            if now != *epoch {
                *epoch = now;
                self.control.set_advertisement(self.advertised());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_crypto::{DiscKey, Identity};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Ctl {
        adv: Mutex<Vec<Option<AdvertisedInstance>>>,
        browse: Mutex<Vec<bool>>,
        pair_adv: Mutex<Vec<Option<PairingAdvertisement>>>,
        pair_browse: Mutex<Vec<bool>>,
    }
    impl PlatformControl for Ctl {
        fn set_advertisement(&self, i: Option<AdvertisedInstance>) {
            self.adv.lock().unwrap().push(i);
        }
        fn set_browsing(&self, on: bool) {
            self.browse.lock().unwrap().push(on);
        }
        fn set_pairing_advertisement(&self, a: Option<PairingAdvertisement>) {
            self.pair_adv.lock().unwrap().push(a);
        }
        fn set_pairing_browsing(&self, on: bool) {
            self.pair_browse.lock().unwrap().push(on);
        }
    }

    #[test]
    fn pairing_service_is_separate_and_filtered() {
        let ctl = Arc::new(Ctl::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev2 = events.clone();
        let mut feed =
            ExternalFeed::new(ctl.clone(), Arc::new(move |e| ev2.lock().unwrap().push(e)));
        let txt = [
            ("v".to_owned(), b"2".to_vec()),
            ("N".to_owned(), b"PC".to_vec()),
        ];
        let label = "abcdefghijklmnop";
        let far: SocketAddr = "8.8.8.8:4000".parse().unwrap();
        let near: SocketAddr = "192.168.1.9:4000".parse().unwrap();
        feed.push_pairing_resolved(label, &txt, vec![near]);
        assert!(events.lock().unwrap().is_empty(), "nobody is looking");
        feed.browse_pairing(true).unwrap();
        feed.push_pairing_resolved(label, &txt, vec![far]);
        assert!(events.lock().unwrap().is_empty(), "no local address");
        feed.push_pairing_resolved(label, &txt, vec![far, near]);
        feed.push_pairing_lost(label);
        let got = std::mem::take(&mut *events.lock().unwrap());
        assert!(
            matches!(&got[..], [DiscoveryEvent::PairingFound(d), DiscoveryEvent::PairingLost { instance }]
                if d.addrs == [near] && d.name == "PC" && instance.as_str() == label)
        );
        let adv = PairingAdvertisement {
            instance: DiscTag::random(),
            name: "me".into(),
            kind: "phone".into(),
            port: 1,
        };
        feed.advertise_pairing(Some(adv.clone())).unwrap();
        feed.advertise_pairing(Some(adv.clone())).unwrap();
        feed.stop();
        assert_eq!(*ctl.pair_adv.lock().unwrap(), vec![Some(adv), None]);
        assert_eq!(*ctl.pair_browse.lock().unwrap(), vec![true, false]);
        assert!(ctl.adv.lock().unwrap().is_empty());
        assert!(ctl.browse.lock().unwrap().is_empty());
    }

    const T0: u64 = 2_000_000 * 900 + 1;

    #[test]
    fn feeds_matches_only_while_browsing_and_rotates_advertisement() {
        let ctl = Arc::new(Ctl::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev2 = events.clone();
        let mut feed =
            ExternalFeed::new(ctl.clone(), Arc::new(move |e| ev2.lock().unwrap().push(e)));
        let peer = Identity::generate().device_id();
        let pk = DiscKey::from_bytes(&[5; 32]).unwrap();
        feed.set_peers(vec![PeerDiscKeys::new(peer, pk.clone())]);
        let inst = disc_tag(&pk, 2_000_000).to_string();
        let addr: SocketAddr = "192.168.1.9:4000".parse().unwrap();

        feed.push_resolved(&inst, vec![addr], T0);
        assert!(events.lock().unwrap().is_empty(), "not browsing");
        feed.browse().unwrap();
        feed.push_resolved(&inst, vec![addr], T0);
        feed.push_resolved("something else", vec![addr], T0);
        feed.push_lost(&inst, T0);
        let got = events.lock().unwrap().clone();
        assert_eq!(got.len(), 2);
        assert!(
            matches!(&got[0], DiscoveryEvent::Resolved { peer: p, addrs, .. } if *p == peer && addrs == &[addr])
        );
        assert!(matches!(&got[1], DiscoveryEvent::Lost { peer: p, .. } if *p == peer));

        let own = DiscKey::from_bytes(&[6; 32]).unwrap();
        feed.advertise(
            Advertisement {
                key: own.clone(),
                port: 5555,
            },
            T0,
        )
        .unwrap();
        feed.tick(T0 + 100).unwrap(); // same epoch: nothing new
        feed.tick(T0 + 900).unwrap(); // next epoch
        let adv = ctl.adv.lock().unwrap().clone();
        assert_eq!(adv.len(), 2);
        assert_eq!(adv[0].unwrap().instance, disc_tag(&own, 2_000_000));
        assert_eq!(adv[1].unwrap().instance, disc_tag(&own, 2_000_001));
        assert_eq!(adv[1].unwrap().port, 5555);
        feed.stop();
        assert_eq!(ctl.adv.lock().unwrap().last(), Some(&None));
        assert_eq!(*ctl.browse.lock().unwrap(), vec![true, false]);
        assert!(!format!("{feed:?}").contains("redacted"));
    }
}
