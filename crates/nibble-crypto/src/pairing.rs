// SPDX-License-Identifier: GPL-3.0-or-later
//! Pairing secret, TLS exporter channel binding and the pairing MACs (docs/protocol/02 §2.3–2.4).
//!
//! ```text
//! E     = TLS-Exporter("EXPORTER-nibble-pair-v1", context = "", 32)
//! mac_I = HMAC-SHA256(key = s, "I" || E || pk_R || pk_I)
//! mac_R = HMAC-SHA256(key = s, "R" || E || pk_R || pk_I)
//! ```
//! These labels are valid for pairing version `v = 1` only; pairing with a code is in [`crate::code`].

use std::fmt;

use aws_lc_rs::hmac;
use data_encoding::BASE64URL_NOPAD;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::identity::PublicKey;
use crate::random::fill_random;

/// Length of the pairing secret `s` (02 §2.1).
pub const PAIRING_SECRET_LEN: usize = 16;
/// Exporter label for `E` (02 §2.3).
pub const PAIR_EXPORTER_LABEL: &[u8] = b"EXPORTER-nibble-pair-v1";
/// Exporter label for `E2`, pairing with a code (02 §2.7).
pub const PAIR_CODE_EXPORTER_LABEL: &[u8] = b"EXPORTER-nibble-pair-v2";
/// Exporter context: explicitly empty (02 §2.3).
pub const PAIR_EXPORTER_CONTEXT: &[u8] = b"";
/// Length of `E`.
pub const PAIR_EXPORTER_LEN: usize = 32;
/// Length of `mac_I` / `mac_R`.
pub const PAIRING_MAC_LEN: usize = nibble_proto::limits::PAIRING_MAC_BYTES;

/// The 16-byte pairing secret `s`: zeroized on drop, never in `Debug`.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingSecret([u8; PAIRING_SECRET_LEN]);

impl PairingSecret {
    /// A fresh secret from the system CSPRNG (one per QR code or link, 02 §2.2).
    pub fn generate() -> Self {
        let mut s = Self([0u8; PAIRING_SECRET_LEN]);
        fill_random(&mut s.0);
        s
    }

    /// From exactly 16 bytes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.try_into().ok()?))
    }

    /// The secret bytes.
    pub fn as_bytes(&self) -> &[u8; PAIRING_SECRET_LEN] {
        &self.0
    }

    /// b64url without padding (22 characters), as in the URI.
    pub fn to_b64url(&self) -> String {
        BASE64URL_NOPAD.encode(&self.0)
    }

    /// Strict b64url decoding to exactly 16 bytes.
    pub fn from_b64url(s: &str) -> Option<Self> {
        let mut v = BASE64URL_NOPAD.decode(s.as_bytes()).ok()?;
        let out = Self::from_bytes(&v);
        v.zeroize();
        out
    }
}

impl fmt::Debug for PairingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingSecret(<redacted>)")
    }
}

/// The exporter values of one connection: `E` for `v = 1` (02 §2.3) and `E2` for codes (`v = 2`,
/// 02 §2.7). Secret-ish: never logged (07 §7.6).
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct ChannelBinding {
    link: [u8; PAIR_EXPORTER_LEN],
    code: [u8; PAIR_EXPORTER_LEN],
}

impl ChannelBinding {
    /// Wrap 32 exporter bytes, used for both versions (tests, vectors).
    pub fn from_bytes(bytes: [u8; PAIR_EXPORTER_LEN]) -> Self {
        Self {
            link: bytes,
            code: bytes,
        }
    }

    /// `E`.
    pub fn as_bytes(&self) -> &[u8; PAIR_EXPORTER_LEN] {
        &self.link
    }

    /// `E2`.
    pub fn code_bytes(&self) -> &[u8; PAIR_EXPORTER_LEN] {
        &self.code
    }

    /// Compute both values with an exporter function `f(out, label, context)`, e.g. quinn's
    /// `|out, label, ctx| conn.export_keying_material(out, label, ctx)`. Call it only after
    /// the handshake has completed.
    pub fn export_with<E>(
        mut f: impl FnMut(&mut [u8], &[u8], &[u8]) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut out = Self::from_bytes([0u8; PAIR_EXPORTER_LEN]);
        f(&mut out.link, PAIR_EXPORTER_LABEL, PAIR_EXPORTER_CONTEXT)?;
        f(
            &mut out.code,
            PAIR_CODE_EXPORTER_LABEL,
            PAIR_EXPORTER_CONTEXT,
        )?;
        Ok(out)
    }

    /// Compute them from a rustls connection (TCP fallback, tests). Fails before the handshake
    /// has completed.
    pub fn from_rustls<D>(conn: &rustls::ConnectionCommon<D>) -> Result<Self, rustls::Error> {
        Self::export_with(|out, label, ctx| {
            conn.export_keying_material(out, label, Some(ctx))
                .map(|_| ())
        })
    }
}

impl fmt::Debug for ChannelBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChannelBinding(<redacted>)")
    }
}

/// A pairing MAC. Not secret once sent, but never logged (07 §7.6).
#[derive(Clone, PartialEq, Eq)]
pub struct PairingMac([u8; PAIRING_MAC_LEN]);

impl PairingMac {
    pub(crate) fn from_array(b: [u8; PAIRING_MAC_LEN]) -> Self {
        Self(b)
    }

    /// The 32 bytes, for `PairRequest.mac` / `PairAccept.mac`.
    pub fn as_bytes(&self) -> &[u8; PAIRING_MAC_LEN] {
        &self.0
    }
}

impl fmt::Debug for PairingMac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingMac(<redacted>)")
    }
}

/// The inputs of both MACs for one pairing connection: `s`, `E`, and the two keys **as
/// authenticated by TLS** (for I, `pk_R` equals the pinned URI key).
pub struct PairingTranscript<'a> {
    /// The pairing secret.
    pub secret: &'a PairingSecret,
    /// The connection's exporter value.
    pub binding: &'a ChannelBinding,
    /// The responder's key.
    pub pk_r: &'a PublicKey,
    /// The initiator's key.
    pub pk_i: &'a PublicKey,
}

impl fmt::Debug for PairingTranscript<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingTranscript")
            .field("pk_r", self.pk_r)
            .field("pk_i", self.pk_i)
            .finish_non_exhaustive()
    }
}

impl PairingTranscript<'_> {
    fn message(&self, role: u8) -> [u8; 97] {
        let mut m = [0u8; 97];
        m[0] = role;
        m[1..33].copy_from_slice(self.binding.as_bytes());
        m[33..65].copy_from_slice(self.pk_r.as_bytes());
        m[65..97].copy_from_slice(self.pk_i.as_bytes());
        m
    }

    fn key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, self.secret.as_bytes())
    }

    fn mac(&self, role: u8) -> PairingMac {
        let tag = hmac::sign(&self.key(), &self.message(role));
        let mut out = [0u8; PAIRING_MAC_LEN];
        out.copy_from_slice(tag.as_ref());
        PairingMac(out)
    }

    fn verify(&self, role: u8, mac: &[u8]) -> bool {
        // Constant time in the MAC value (aws-lc-rs `hmac::verify`).
        hmac::verify(&self.key(), &self.message(role), mac).is_ok()
    }

    /// `mac_I`, sent by the initiator in `PairRequest`.
    pub fn mac_i(&self) -> PairingMac {
        self.mac(b'I')
    }

    /// `mac_R`, sent by the responder in `PairAccept`.
    pub fn mac_r(&self) -> PairingMac {
        self.mac(b'R')
    }

    /// R's check 3 (02 §2.4): `mac == mac_I`, in constant time. A wrong length is `false`.
    pub fn verify_mac_i(&self, mac: &[u8]) -> bool {
        self.verify(b'I', mac)
    }

    /// I's check of `PairAccept.mac`: `mac == mac_R`, in constant time.
    pub fn verify_mac_r(&self, mac: &[u8]) -> bool {
        self.verify(b'R', mac)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn macs_bind_role_and_inputs() {
        let s = PairingSecret::generate();
        let e = ChannelBinding::from_bytes([7; 32]);
        let r = Identity::generate().public_key();
        let i = Identity::generate().public_key();
        let t = PairingTranscript {
            secret: &s,
            binding: &e,
            pk_r: &r,
            pk_i: &i,
        };
        let mi = t.mac_i();
        let mr = t.mac_r();
        assert_ne!(mi, mr);
        assert!(t.verify_mac_i(mi.as_bytes()));
        assert!(t.verify_mac_r(mr.as_bytes()));
        assert!(!t.verify_mac_i(mr.as_bytes()), "no reflection");
        assert!(!t.verify_mac_i(&mi.as_bytes()[..31]));
        let swapped = PairingTranscript {
            secret: &s,
            binding: &e,
            pk_r: &i,
            pk_i: &r,
        };
        assert!(!swapped.verify_mac_i(mi.as_bytes()));
        let other_e = ChannelBinding::from_bytes([8; 32]);
        let spliced = PairingTranscript {
            binding: &other_e,
            ..t
        };
        assert!(!spliced.verify_mac_i(mi.as_bytes()));
        assert!(!format!("{mi:?} {s:?} {e:?}").contains("07"));
    }

    #[test]
    fn secret_b64url() {
        let s = PairingSecret::generate();
        let t = s.to_b64url();
        assert_eq!(t.len(), 22);
        assert_eq!(PairingSecret::from_b64url(&t), Some(s));
        assert!(PairingSecret::from_b64url(&t[..21]).is_none());
        assert_eq!(
            format!("{:?}", PairingSecret::generate()),
            "PairingSecret(<redacted>)"
        );
    }
}
