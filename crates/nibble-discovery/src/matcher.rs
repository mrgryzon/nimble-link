// SPDX-License-Identifier: GPL-3.0-or-later
//! Matching browsed instance names against peers' rotating tags (06 §6.3, §6.5).

use std::collections::{BTreeMap, HashMap};

use nibble_crypto::{DeviceId, DiscKey, DiscTag, epoch_of, tag_window};

/// A previous key kept during a rotation overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousKey {
    /// The old key.
    pub key: DiscKey,
    /// Matched while the current epoch is `<= until_epoch` (that is `epoch_start + 1`, 06 §6.5).
    pub until_epoch: u64,
}

/// The keys one peer advertises with. `Debug` shows no key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDiscKeys {
    /// The peer.
    pub peer: DeviceId,
    /// The peer's current `disc_key`.
    pub current: DiscKey,
    /// The previous key, while it is still within the overlap.
    pub previous: Option<PreviousKey>,
}

impl PeerDiscKeys {
    /// A peer with one key.
    pub fn new(peer: DeviceId, current: DiscKey) -> Self {
        Self {
            peer,
            current,
            previous: None,
        }
    }

    /// Apply a `DiscoveryKeyUpdate{disc_key, epoch_start}` (04 §4.3, 06 §6.5).
    ///
    /// An update that repeats the current key changes nothing (it is resent at every session
    /// start, SR1-14) and returns `false`. Otherwise the current key becomes the previous one,
    /// kept until epoch `epoch_start + 1` has passed, and the new key becomes current. A newer
    /// rotation replaces an older overlap's previous key. Rate limiting (≤ 1/s, 07 §7.1) is the
    /// caller's job.
    pub fn apply_update(&mut self, key: DiscKey, epoch_start: u64) -> bool {
        if key == self.current {
            return false;
        }
        let old = std::mem::replace(&mut self.current, key);
        self.previous = Some(PreviousKey {
            key: old,
            until_epoch: epoch_start.saturating_add(1),
        });
        true
    }

    /// Drop the previous key once the overlap has passed.
    pub fn prune(&mut self, epoch: u64) {
        if self
            .previous
            .as_ref()
            .is_some_and(|p| epoch > p.until_epoch)
        {
            self.previous = None;
        }
    }

    fn keys(&self, epoch: u64) -> impl Iterator<Item = &DiscKey> {
        let prev = self
            .previous
            .as_ref()
            .filter(|p| epoch <= p.until_epoch)
            .map(|p| &p.key);
        std::iter::once(&self.current).chain(prev)
    }
}

/// Lookup table from tag to peer, refreshed when the epoch or the peer set changes.
#[derive(Debug, Default)]
pub struct TagMatcher {
    peers: BTreeMap<DeviceId, PeerDiscKeys>,
    table: Option<(u64, HashMap<DiscTag, DeviceId>)>,
}

impl TagMatcher {
    /// An empty matcher.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace all peers.
    pub fn set_peers(&mut self, peers: Vec<PeerDiscKeys>) {
        self.peers = peers.into_iter().map(|p| (p.peer, p)).collect();
        self.table = None;
    }

    /// Add or replace one peer.
    pub fn upsert(&mut self, peer: PeerDiscKeys) {
        self.peers.insert(peer.peer, peer);
        self.table = None;
    }

    /// Remove a peer (unpaired).
    pub fn remove(&mut self, peer: &DeviceId) {
        self.peers.remove(peer);
        self.table = None;
    }

    /// Apply a `DiscoveryKeyUpdate` for `peer`; `false` if unknown peer or a repeat of the
    /// current key.
    pub fn apply_key_update(&mut self, peer: &DeviceId, key: DiscKey, epoch_start: u64) -> bool {
        let changed = self
            .peers
            .get_mut(peer)
            .is_some_and(|p| p.apply_update(key, epoch_start));
        if changed {
            self.table = None;
        }
        changed
    }

    /// The peer's keys as currently stored (for persisting after an update).
    pub fn peer(&self, peer: &DeviceId) -> Option<&PeerDiscKeys> {
        self.peers.get(peer)
    }

    /// The peer an instance name belongs to at `now_unix`, and its tag. Matches on the first 16
    /// characters, case-insensitively (06 §6.3), over epochs -1/0/+1 of every active key.
    pub fn match_name(&mut self, name: &str, now_unix: u64) -> Option<(DeviceId, DiscTag)> {
        let tag = DiscTag::from_instance_name(name)?;
        let epoch = epoch_of(now_unix);
        let stale = self.table.as_ref().is_none_or(|(e, _)| *e != epoch);
        if stale {
            self.rebuild(epoch);
        }
        let (_, table) = self.table.as_ref()?;
        table.get(&tag).map(|p| (*p, tag))
    }

    fn rebuild(&mut self, epoch: u64) {
        let mut table = HashMap::new();
        for p in self.peers.values_mut() {
            p.prune(epoch);
            for key in p.keys(epoch) {
                for (_, tag) in tag_window(key, epoch) {
                    table.entry(tag).or_insert(p.peer);
                }
            }
        }
        self.table = Some((epoch, table));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_crypto::{Identity, disc_tag};

    fn key(b: u8) -> DiscKey {
        DiscKey::from_bytes(&[b; 32]).unwrap()
    }

    fn id() -> DeviceId {
        Identity::generate().device_id()
    }

    const E: u64 = 2_000_000;
    fn at(epoch: u64) -> u64 {
        epoch * 900 + 5
    }

    #[test]
    fn matches_three_epochs_only() {
        let p = id();
        let mut m = TagMatcher::new();
        m.set_peers(vec![PeerDiscKeys::new(p, key(1))]);
        for (e, ok) in [
            (E - 2, false),
            (E - 1, true),
            (E, true),
            (E + 1, true),
            (E + 2, false),
        ] {
            let name = disc_tag(&key(1), e).to_string();
            assert_eq!(
                m.match_name(&name, at(E)).map(|x| x.0),
                ok.then_some(p),
                "{e}"
            );
        }
        let name = disc_tag(&key(1), E).to_string();
        assert!(m.match_name(&name.to_uppercase(), at(E)).is_some());
        assert!(m.match_name(&format!("{name} (2)"), at(E)).is_some());
        assert!(m.match_name(&name[..15], at(E)).is_none());
        assert!(
            m.match_name(&disc_tag(&key(9), E).to_string(), at(E))
                .is_none()
        );
    }

    #[test]
    fn table_follows_epoch_and_peers() {
        let (a, b) = (id(), id());
        let mut m = TagMatcher::new();
        m.set_peers(vec![
            PeerDiscKeys::new(a, key(1)),
            PeerDiscKeys::new(b, key(2)),
        ]);
        let t = disc_tag(&key(2), E + 1).to_string();
        assert_eq!(m.match_name(&t, at(E)).unwrap().0, b);
        // Two epochs later the tag is out of the window.
        assert!(m.match_name(&t, at(E + 3)).is_none());
        m.remove(&b);
        assert!(m.match_name(&t, at(E)).is_none());
        m.upsert(PeerDiscKeys::new(b, key(2)));
        assert!(m.match_name(&t, at(E)).is_some());
    }

    #[test]
    fn rotation_overlap_keeps_previous_until_epoch_start_plus_one() {
        let p = id();
        let mut m = TagMatcher::new();
        m.set_peers(vec![PeerDiscKeys::new(p, key(1))]);
        let old = |e| disc_tag(&key(1), e).to_string();
        let new = |e| disc_tag(&key(2), e).to_string();
        // Update announced at E: new key from E + 1.
        assert!(m.apply_key_update(&p, key(2), E + 1));
        // A repeat (sent at every session start) is a no-op and keeps the overlap.
        assert!(!m.apply_key_update(&p, key(2), E + 1));
        assert!(!m.apply_key_update(&p, key(2), E + 50));
        for now in [E, E + 1, E + 2] {
            assert!(m.match_name(&old(now), at(now)).is_some(), "old at {now}");
            assert!(m.match_name(&new(now), at(now)).is_some(), "new at {now}");
        }
        // Epoch E + 3 is past epoch_start + 1 = E + 2: old key gone.
        assert!(m.match_name(&old(E + 3), at(E + 3)).is_none());
        assert!(m.match_name(&new(E + 3), at(E + 3)).is_some());
        assert!(m.peer(&p).unwrap().previous.is_none());
    }

    #[test]
    fn repeat_after_overlap_does_not_resurrect_previous() {
        let p = id();
        let mut k = PeerDiscKeys::new(p, key(1));
        assert!(k.apply_update(key(2), 10));
        assert_eq!(k.previous.as_ref().unwrap().until_epoch, 11);
        assert!(!k.apply_update(key(2), 10));
        assert_eq!(k.previous.as_ref().unwrap().key, key(1));
        // Unknown peer.
        let mut m = TagMatcher::new();
        assert!(!m.apply_key_update(&p, key(3), 1));
    }

    #[test]
    fn debug_hides_keys() {
        let mut k = PeerDiscKeys::new(id(), key(0xab));
        k.apply_update(key(0xcd), 1);
        let s = format!("{k:?}");
        assert!(s.contains("redacted"));
        assert!(!s.contains("171") && !s.contains("205"));
    }
}
