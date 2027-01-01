// SPDX-License-Identifier: GPL-3.0-or-later
//! Rotating discovery instance names (docs/protocol/06 §6.2–6.3).
//!
//! ```text
//! epoch = floor(unix_seconds / 900)
//! tag   = base32_lower( HMAC-SHA256(disc_key, "nibble disc v1" || be64(epoch))[0..10] )
//! ```

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use data_encoding::BASE32_NOPAD;

use crate::identity::DiscKey;

/// Length of one epoch in seconds (15 minutes).
pub const EPOCH_SECONDS: u64 = 900;
/// Domain-separation prefix of the tag HMAC.
pub const DISC_TAG_LABEL: &[u8] = b"nibble disc v1";
/// Length of a tag in characters (80 bits of base32).
pub const DISC_TAG_LEN: usize = 16;

/// The epoch of a Unix time in seconds.
pub fn epoch_of(unix_seconds: u64) -> u64 {
    unix_seconds / EPOCH_SECONDS
}

/// The current epoch from the wall clock (a clock before 1970 counts as epoch 0).
pub fn current_epoch() -> u64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    epoch_of(secs)
}

/// A 16-character lowercase base32 discovery tag: the DNS-SD instance name. Public data.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DiscTag([u8; DISC_TAG_LEN]);

impl DiscTag {
    /// A random name of the same form, for the announcement of a pairing window (06 §6.7).
    pub fn random() -> Self {
        let mut raw = [0u8; 10];
        crate::random::fill_random(&mut raw);
        Self::encode(&raw)
    }

    fn encode(raw: &[u8]) -> Self {
        let text = BASE32_NOPAD.encode(raw).to_ascii_lowercase();
        let mut tag = [0u8; DISC_TAG_LEN];
        tag.copy_from_slice(text.as_bytes());
        Self(tag)
    }

    /// The tag text.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("base32 is ASCII")
    }

    /// The tag of a browsed instance name: its first 16 characters, case-insensitively, so
    /// names renamed by mDNS conflict resolution (`<tag> (2)`) still match (06 §6.3). `None`
    /// if they are not 16 base32 characters.
    pub fn from_instance_name(name: &str) -> Option<Self> {
        let head = name.as_bytes().get(..DISC_TAG_LEN)?;
        let mut tag = [0u8; DISC_TAG_LEN];
        for (t, &c) in tag.iter_mut().zip(head) {
            let c = c.to_ascii_lowercase();
            if !matches!(c, b'a'..=b'z' | b'2'..=b'7') {
                return None;
            }
            *t = c;
        }
        Some(Self(tag))
    }
}

impl fmt::Display for DiscTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for DiscTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DiscTag({})", self.as_str())
    }
}

/// The tag of `key` in `epoch`.
pub fn disc_tag(key: &DiscKey, epoch: u64) -> DiscTag {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes());
    let mut ctx = hmac::Context::with_key(&k);
    ctx.update(DISC_TAG_LABEL);
    ctx.update(&epoch.to_be_bytes());
    let mac = ctx.sign();
    DiscTag::encode(&mac.as_ref()[..10])
}

/// The tags a browser looks for: epochs `e − 1`, `e`, `e + 1` (fewer at the ends of the range),
/// with their epochs (06 §6.3).
pub fn tag_window(key: &DiscKey, epoch: u64) -> Vec<(u64, DiscTag)> {
    [epoch.checked_sub(1), Some(epoch), epoch.checked_add(1)]
        .into_iter()
        .flatten()
        .map(|e| (e, disc_tag(key, e)))
        .collect()
}

/// Does the instance `name` carry `key`'s tag for an epoch within ±1 of `epoch`?
pub fn matches_instance(key: &DiscKey, epoch: u64, name: &str) -> bool {
    DiscTag::from_instance_name(name)
        .is_some_and(|t| tag_window(key, epoch).iter().any(|(_, w)| *w == t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epochs() {
        assert_eq!(epoch_of(0), 0);
        assert_eq!(epoch_of(899), 0);
        assert_eq!(epoch_of(900), 1);
        assert!(current_epoch() > 1_900_000);
    }

    #[test]
    fn window_and_matching() {
        let key = DiscKey::from_bytes(&[1; 32]).unwrap();
        let e = 2_000_000;
        let w = tag_window(&key, e);
        assert_eq!(w.len(), 3);
        let t = disc_tag(&key, e + 1);
        assert_eq!(t.as_str().len(), 16);
        assert!(matches_instance(&key, e, t.as_str()));
        assert!(matches_instance(&key, e, &t.as_str().to_uppercase()));
        assert!(matches_instance(&key, e, &format!("{t} (2)")));
        assert!(!matches_instance(&key, e + 3, t.as_str()));
        assert!(!matches_instance(&key, e, &t.as_str()[..15]));
        let other = DiscKey::from_bytes(&[2; 32]).unwrap();
        assert!(!matches_instance(&other, e, t.as_str()));
        assert_eq!(tag_window(&key, 0).len(), 2);
        assert_eq!(tag_window(&key, u64::MAX).len(), 2);
        assert!(DiscTag::from_instance_name("abcdefghijklmno1").is_none());
        assert!(DiscTag::from_instance_name("ääääääää").is_none());
    }
}
