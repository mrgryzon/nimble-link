// SPDX-License-Identifier: GPL-3.0-or-later
//! Pin sets and the RFC 7250 raw-public-key certificate verifiers (docs/protocol/03 §3.3,
//! 02 §2.3).
//!
//! Security properties (input for review SR2):
//! - The verifiers only *read* trust. They have no code path that adds, replaces or removes a
//!   pin; a mismatch is an error, never a prompt or a TOFU update (02 §2.6).
//! - The pin set is read on every handshake, so a pin removed with [`SharedPins::remove`] or
//!   [`SharedPins::replace`] rejects that key on the next handshake without rebuilding the config.
//! - A certificate message must hold exactly one entry, the 44-byte Ed25519 SPKI, and the key
//!   must pass the validation of 01 §1.2 (canonical, not of small order).
//! - Only Ed25519 signatures, verified with strict RFC 8032 rules by `ed25519-dalek`
//!   `verify_strict` (canonical `S < L`, no small-order `A` or `R`). aws-lc-rs is not used for
//!   this: it checks `S < L` but accepts a small-order `R` (see the tests).
//! - Logs carry device IDs only.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, RwLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::identity::PublicKey;

/// Read-only view of the pin set: the `pk`s of the stored peers. The peer store implements it
/// (or uses [`SharedPins`]); a verifier can only ask, never change.
pub trait PinSet: Send + Sync + fmt::Debug {
    /// Is `pk` the pinned key of a stored peer?
    fn contains(&self, pk: &PublicKey) -> bool;
}

/// A pin set that can be changed at runtime (pairing adds, unpairing removes). Clone the
/// `Arc` into the server config; changes apply to the next handshake.
#[derive(Default)]
pub struct SharedPins(RwLock<HashSet<PublicKey>>);

impl SharedPins {
    /// A pin set holding `keys`.
    pub fn new(keys: impl IntoIterator<Item = PublicKey>) -> Arc<Self> {
        Arc::new(Self(RwLock::new(keys.into_iter().collect())))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashSet<PublicKey>> {
        self.0.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashSet<PublicKey>> {
        self.0.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Add a pin (completed pairing). Returns false if it was already present.
    pub fn insert(&self, pk: PublicKey) -> bool {
        self.write().insert(pk)
    }

    /// Remove a pin (unpairing, revocation). Returns false if it was not present.
    pub fn remove(&self, pk: &PublicKey) -> bool {
        self.write().remove(pk)
    }

    /// Replace the whole set (e.g. after reloading the peer store).
    pub fn replace(&self, keys: impl IntoIterator<Item = PublicKey>) {
        *self.write() = keys.into_iter().collect();
    }

    /// Number of pins.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// No pins at all.
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }
}

impl PinSet for SharedPins {
    fn contains(&self, pk: &PublicKey) -> bool {
        self.read().contains(pk)
    }
}

impl fmt::Debug for SharedPins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedPins")
            .field("len", &self.len())
            .finish()
    }
}

/// Strict RFC 8032 Ed25519 verification (01 §1.2): `S < L`, `A` and `R` not of small order,
/// `R` canonical. `pk` is already validated.
pub fn verify_ed25519_strict(pk: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    let Ok(sig) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(pk.as_bytes()) else {
        return false;
    };
    vk.verify_strict(message, &ed25519_dalek::Signature::from_bytes(&sig))
        .is_ok()
}

/// `bad_certificate` for "valid key, but not acceptable here" (03 §3.3). rustls sends the
/// `bad_certificate` alert for `NotValidForName`.
fn pin_failure() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::NotValidForName)
}

/// `bad_certificate` for a malformed entry (wrong count, length, prefix, invalid key).
fn bad_encoding() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::BadEncoding)
}

/// Exactly one entry, a valid Ed25519 SPKI (01 §1.2).
fn parse_entry(
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
) -> Result<PublicKey, rustls::Error> {
    if !intermediates.is_empty() {
        tracing::debug!("peer sent more than one certificate entry; rejecting");
        return Err(bad_encoding());
    }
    PublicKey::from_spki(end_entity.as_ref()).map_err(|_| {
        tracing::debug!("peer sent a malformed or invalid raw public key; rejecting");
        bad_encoding()
    })
}

/// `CertificateVerify` check: the scheme must be Ed25519 and the signature strictly valid.
fn verify_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    // Re-parse: keeps this path independent of the verify_*_cert decision.
    let pk = PublicKey::from_spki(cert.as_ref()).map_err(|_| bad_encoding())?;
    if dss.scheme != SignatureScheme::ED25519 {
        return Err(rustls::Error::PeerMisbehaved(
            rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
        ));
    }
    if verify_ed25519_strict(&pk, message, dss.signature()) {
        Ok(HandshakeSignatureValid::assertion())
    } else {
        Err(rustls::Error::InvalidCertificate(
            CertificateError::BadSignature,
        ))
    }
}

fn no_tls12() -> rustls::Error {
    // TLS 1.2 is disabled in every config; refuse anyway.
    rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered)
}

/// Client side (`nibble/1` and `nibble-pair/1`): the server must present exactly the one key we
/// intend to reach (the peer's pin, or `pk_R` from the pairing URI). Pairing with a code is the
/// one exception: there the key is not known yet, see [`ExpectedServerVerifier::any_but`].
pub struct ExpectedServerVerifier {
    expected: Expected,
}

#[derive(Debug, Clone, Copy)]
enum Expected {
    Key(PublicKey),
    AnyBut(PublicKey),
}

impl ExpectedServerVerifier {
    /// Accept only `expected`.
    pub fn new(expected: PublicKey) -> Arc<Self> {
        Arc::new(Self {
            expected: Expected::Key(expected),
        })
    }

    /// Accept every valid key but `own`, **only** for pairing with a code (02 §2.7): the PAKE
    /// decides whether to trust the key, and nothing is stored before that.
    pub(crate) fn any_but(own: PublicKey) -> Arc<Self> {
        Arc::new(Self {
            expected: Expected::AnyBut(own),
        })
    }
}

impl fmt::Debug for ExpectedServerVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExpectedServerVerifier")
            .field("expected", &self.expected)
            .finish()
    }
}

impl ServerCertVerifier for ExpectedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let pk = parse_entry(end_entity, intermediates)?;
        let ok = match self.expected {
            Expected::Key(k) => pk == k,
            Expected::AnyBut(own) => pk != own,
        };
        if !ok {
            tracing::debug!(
                got = %pk.device_id(),
                "server key is not an expected key; rejecting (trust unchanged)"
            );
            return Err(pin_failure());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// Which client keys a server accepts.
#[derive(Debug, Clone)]
pub enum ClientPolicy {
    /// `nibble/1`: the key must be in the pin set (03 §3.3).
    Pinned(Arc<dyn PinSet>),
    /// `nibble-pair/1`: any valid key (pairing proves possession of `s` via the MACs, 02 §2.3).
    AnyKey,
    /// An endpoint offering both ALPNs while a pairing window is open: any valid key passes the
    /// handshake, and the caller **must** check [`ServerAuth::authorize`] with the negotiated
    /// ALPN before using the connection (03 §3.3).
    PinnedOrPairing(Arc<dyn PinSet>),
}

/// Server side: the client verifier. Our own key is always rejected.
pub struct ClientKeyVerifier {
    policy: ClientPolicy,
    own: PublicKey,
}

impl ClientKeyVerifier {
    /// Verifier with `policy`; `own` is this device's key.
    pub fn new(policy: ClientPolicy, own: PublicKey) -> Arc<Self> {
        Arc::new(Self { policy, own })
    }

    fn check(&self, pk: &PublicKey) -> Result<(), rustls::Error> {
        if *pk == self.own {
            tracing::debug!("client presented our own key; rejecting");
            return Err(pin_failure());
        }
        match &self.policy {
            ClientPolicy::Pinned(pins) if !pins.contains(pk) => {
                tracing::debug!(
                    peer = %pk.device_id(),
                    "client key is not pinned; rejecting (trust unchanged)"
                );
                Err(pin_failure())
            }
            _ => Ok(()),
        }
    }
}

impl fmt::Debug for ClientKeyVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientKeyVerifier")
            .field("policy", &self.policy)
            .field("own", &self.own)
            .finish()
    }
}

impl ClientCertVerifier for ClientKeyVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let pk = parse_entry(end_entity, intermediates)?;
        self.check(&pk)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(no_tls12())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

/// Post-handshake authorization for a server whose verifier used
/// [`ClientPolicy::PinnedOrPairing`]: decides from the negotiated ALPN and the authenticated key.
#[derive(Debug, Clone)]
pub struct ServerAuth {
    pins: Arc<dyn PinSet>,
    own: PublicKey,
}

/// What a connection that passed the handshake may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorized {
    /// A `nibble/1` session with a pinned peer.
    Session,
    /// A `nibble-pair/1` connection (any key but our own).
    Pairing,
}

/// The connection must be closed at once: wrong ALPN, unpinned key on `nibble/1`, or our key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("peer is not authorized for this ALPN")]
pub struct NotAuthorized;

impl ServerAuth {
    /// Authorization against `pins`; `own` is this device's key.
    pub fn new(pins: Arc<dyn PinSet>, own: PublicKey) -> Self {
        Self { pins, own }
    }

    /// Check a finished handshake: `alpn` as negotiated, `peer` as authenticated by TLS.
    pub fn authorize(&self, alpn: &[u8], peer: &PublicKey) -> Result<Authorized, NotAuthorized> {
        if *peer == self.own {
            return Err(NotAuthorized);
        }
        if alpn == crate::tls::ALPN_SESSION_V1 {
            if self.pins.contains(peer) {
                Ok(Authorized::Session)
            } else {
                tracing::debug!(peer = %peer.device_id(), "nibble/1 client key is not pinned");
                Err(NotAuthorized)
            }
        } else if alpn == crate::tls::ALPN_PAIR_V1 {
            Ok(Authorized::Pairing)
        } else {
            Err(NotAuthorized)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use aws_lc_rs::digest;
    use curve25519_dalek::scalar::Scalar;

    #[test]
    fn shared_pins_swap() {
        let a = Identity::generate().public_key();
        let b = Identity::generate().public_key();
        let pins = SharedPins::new([a]);
        assert!(pins.contains(&a) && !pins.contains(&b));
        assert!(pins.insert(b));
        assert!(pins.remove(&a));
        assert!(!pins.contains(&a));
        pins.replace([a]);
        assert!(pins.contains(&a) && !pins.contains(&b));
        assert_eq!(pins.len(), 1);
        assert!(!format!("{pins:?}").contains(&a.to_b64url()));
    }

    #[test]
    fn server_auth_by_alpn() {
        let own = Identity::generate().public_key();
        let peer = Identity::generate().public_key();
        let stranger = Identity::generate().public_key();
        let auth = ServerAuth::new(SharedPins::new([peer, own]), own);
        assert_eq!(auth.authorize(b"nibble/1", &peer), Ok(Authorized::Session));
        assert_eq!(auth.authorize(b"nibble/1", &stranger), Err(NotAuthorized));
        assert_eq!(
            auth.authorize(b"nibble-pair/1", &stranger),
            Ok(Authorized::Pairing)
        );
        assert_eq!(auth.authorize(b"nibble/1", &own), Err(NotAuthorized));
        assert_eq!(auth.authorize(b"nibble-pair/1", &own), Err(NotAuthorized));
        assert_eq!(auth.authorize(b"h3", &peer), Err(NotAuthorized));
    }

    /// RFC 8032 §5.1.5: the clamped secret scalar of a seed.
    fn secret_scalar(seed: &[u8; 32]) -> Scalar {
        let h = digest::digest(&digest::SHA512, seed);
        let mut a = [0u8; 32];
        a.copy_from_slice(&h.as_ref()[..32]);
        a[0] &= 248;
        a[31] &= 127;
        a[31] |= 64;
        Scalar::from_bytes_mod_order(a)
    }

    /// A signature `(R = identity, S = k·a)` verifies under the cofactorless equation
    /// `[S]B = R + [k]A`, because `R` is the identity. Strict rules reject it (small-order `R`).
    fn identity_r_signature(id: &Identity, msg: &[u8]) -> [u8; 64] {
        let seed = id.secret_bytes();
        let a = secret_scalar(&seed);
        let mut r = [0u8; 32];
        r[0] = 1; // encoding of the identity point (y = 1)
        let mut ctx = digest::Context::new(&digest::SHA512);
        ctx.update(&r);
        ctx.update(id.public_key().as_bytes());
        ctx.update(msg);
        let mut wide = [0u8; 64];
        wide.copy_from_slice(ctx.finish().as_ref());
        let k = Scalar::from_bytes_mod_order_wide(&wide);
        let s = k * a;
        let mut sig = [0u8; 64];
        sig[..32].copy_from_slice(&r);
        sig[32..].copy_from_slice(&s.to_bytes());
        sig
    }

    #[test]
    fn strict_verification() {
        let id = Identity::generate();
        let pk = id.public_key();
        let msg = b"nibble strict test";
        let sig = id.key_pair().sign(msg);
        assert!(verify_ed25519_strict(&pk, msg, sig.as_ref()));
        assert!(!verify_ed25519_strict(&pk, b"other", sig.as_ref()));
        assert!(!verify_ed25519_strict(&pk, msg, &sig.as_ref()[..63]));

        // S + L: same signature under non-canonical S. Rejected (S >= L).
        let mut s_plus_l = [0u8; 64];
        s_plus_l.copy_from_slice(sig.as_ref());
        // L, little-endian.
        let l = data_encoding::HEXLOWER
            .decode(b"edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010")
            .unwrap();
        let mut carry = 0u16;
        for i in 0..32 {
            let v = u16::from(s_plus_l[32 + i]) + u16::from(l[i]) + carry;
            s_plus_l[32 + i] = v as u8;
            carry = v >> 8;
        }
        assert!(!verify_ed25519_strict(&pk, msg, &s_plus_l));

        // Small-order R: aws-lc-rs accepts it, strict verification does not. This is why the
        // verifiers use ed25519-dalek verify_strict (documented in the crate docs).
        let forged = identity_r_signature(&id, msg);
        let aws = aws_lc_rs::signature::UnparsedPublicKey::new(
            &aws_lc_rs::signature::ED25519,
            pk.as_bytes(),
        );
        assert!(
            aws.verify(msg, &forged).is_ok(),
            "aws-lc-rs accepts a small-order R"
        );
        assert!(!verify_ed25519_strict(&pk, msg, &forged));
    }
}
