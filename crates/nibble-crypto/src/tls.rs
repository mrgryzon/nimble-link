// SPDX-License-Identifier: GPL-3.0-or-later
//! rustls configurations for the TLS profile of docs/protocol/03 §3.2, and the authenticated
//! peer key of a finished handshake.
//!
//! The configs are plain rustls configs: the QUIC transport wraps them for quinn
//! (`QuicServerConfig::try_from`, `QuicClientConfig::try_from`), the TCP fallback uses them as is.
//!
//! Profile: TLS 1.3 only; suites AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305 (library order);
//! key exchange X25519MLKEM768 then X25519; Ed25519 signatures only; RFC 7250 raw public keys in
//! both directions with mandatory client auth; no resumption, no tickets, no early data, no
//! 0.5-RTT data, no SNI; ALPN always set.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use aws_lc_rs::signature::Ed25519KeyPair;
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs::{self as provider, cipher_suite, kx_group};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{ClientConfig, ServerConfig, SignatureAlgorithm, SignatureScheme};

use crate::identity::{Identity, KeyError, PublicKey};
use crate::verify::{ClientKeyVerifier, ClientPolicy, ExpectedServerVerifier, PinSet};

/// Session ALPN of protocol major version 1 (03 §3.2, 08 §8.1).
pub const ALPN_SESSION_V1: &[u8] = b"nibble/1";
/// Pairing ALPN, offered only while a pairing window is open (02 §2.2).
pub const ALPN_PAIR_V1: &[u8] = b"nibble-pair/1";
/// The session ALPNs this implementation supports, newest first (a client offers all of them).
pub const SESSION_ALPNS: &[&[u8]] = &[ALPN_SESSION_V1];

/// Server name handed to the TLS client API. It is never sent (SNI is disabled) and never
/// checked (the verifier pins the key).
pub const SERVER_NAME: &str = "nibble.invalid";

/// [`SERVER_NAME`] as a rustls `ServerName`.
pub fn server_name() -> ServerName<'static> {
    ServerName::try_from(SERVER_NAME).expect("valid DNS name")
}

/// Building a config failed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The intended peer key is our own key (a device never connects to itself).
    #[error("the peer key is this device's own key")]
    OwnKey,
    /// rustls refused the configuration.
    #[error("rustls: {0}")]
    Rustls(#[from] rustls::Error),
}

/// The aws-lc-rs provider restricted to the profile: three TLS 1.3 suites, X25519MLKEM768 and
/// X25519.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    let mut p = provider::default_provider();
    p.cipher_suites = vec![
        cipher_suite::TLS13_AES_128_GCM_SHA256,
        cipher_suite::TLS13_AES_256_GCM_SHA384,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    p.kx_groups = vec![kx_group::X25519MLKEM768, kx_group::X25519];
    // Signature algorithms are not taken from the provider: the verifiers advertise only
    // Ed25519 and verify with strict RFC 8032 rules themselves (crate::verify).
    Arc::new(p)
}

/// The identity as a rustls signing key (Ed25519 only), without a PKCS#8 detour.
struct IdentitySigner {
    kp: Arc<Ed25519KeyPair>,
    spki: Vec<u8>,
}

impl fmt::Debug for IdentitySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdentitySigner(<redacted>)")
    }
}

impl SigningKey for IdentitySigner {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        offered
            .contains(&SignatureScheme::ED25519)
            .then(|| Box::new(Ed25519Signer(self.kp.clone())) as Box<dyn Signer>)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(SubjectPublicKeyInfoDer::from(self.spki.as_slice()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ED25519
    }
}

struct Ed25519Signer(Arc<Ed25519KeyPair>);

impl fmt::Debug for Ed25519Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ed25519Signer(<redacted>)")
    }
}

impl Signer for Ed25519Signer {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        Ok(self.0.sign(message).as_ref().to_vec())
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ED25519
    }
}

/// The raw-public-key "certificate" (one SPKI entry) with the identity's Ed25519 signer, for
/// custom rustls resolvers.
pub fn certified_key(identity: &Identity) -> Arc<CertifiedKey> {
    let spki = identity.public_key().to_spki();
    let signer = IdentitySigner {
        kp: Arc::new(identity.key_pair()),
        spki: spki.clone(),
    };
    Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(spki)],
        Arc::new(signer),
    ))
}

fn server_config(
    identity: &Identity,
    policy: ClientPolicy,
    alpns: &[&[u8]],
) -> Result<ServerConfig, ConfigError> {
    let verifier = ClientKeyVerifier::new(policy, identity.public_key());
    let mut tls = ServerConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(
            certified_key(identity),
        )));
    tls.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();
    tls.max_early_data_size = 0;
    tls.send_half_rtt_data = false;
    tls.send_tls13_tickets = 0;
    tls.session_storage = Arc::new(NoServerSessionStorage {});
    // `ticketer` defaults to one that never produces tickets.
    Ok(tls)
}

/// Server config for `nibble/1`: the client key must be in `pins` and must not be our own key
/// (03 §3.3). `pins` is read on every handshake, so a removed pin fails the next one.
pub fn session_server_config(
    identity: &Identity,
    pins: Arc<dyn PinSet>,
) -> Result<ServerConfig, ConfigError> {
    server_config(identity, ClientPolicy::Pinned(pins), SESSION_ALPNS)
}

/// Server config for `nibble-pair/1` only: any valid client key except our own (02 §2.3).
pub fn pairing_server_config(identity: &Identity) -> Result<ServerConfig, ConfigError> {
    server_config(identity, ClientPolicy::AnyKey, &[ALPN_PAIR_V1])
}

/// Server config for an endpoint while a pairing window is open: offers the session ALPNs and
/// `nibble-pair/1`. The verifier cannot see the ALPN, so it accepts any valid key but our own;
/// the caller **must** call [`crate::ServerAuth::authorize`] with the negotiated ALPN right
/// after the handshake and close the connection if it fails (03 §3.3). Swap back to
/// [`session_server_config`] when the window closes.
pub fn window_server_config(
    identity: &Identity,
    pins: Arc<dyn PinSet>,
) -> Result<ServerConfig, ConfigError> {
    let mut alpns: Vec<&[u8]> = SESSION_ALPNS.to_vec();
    alpns.push(ALPN_PAIR_V1);
    server_config(identity, ClientPolicy::PinnedOrPairing(pins), &alpns)
}

fn client_config(
    identity: &Identity,
    verifier: Arc<ExpectedServerVerifier>,
    alpns: &[&[u8]],
) -> Result<ClientConfig, ConfigError> {
    let mut tls = ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
            certified_key(identity),
        )));
    tls.alpn_protocols = alpns.iter().map(|a| a.to_vec()).collect();
    tls.enable_sni = false;
    tls.enable_early_data = false;
    tls.resumption = Resumption::disabled();
    Ok(tls)
}

/// The verifier for one known server key, which must not be our own.
fn expect_key(
    identity: &Identity,
    expected: &PublicKey,
) -> Result<Arc<ExpectedServerVerifier>, ConfigError> {
    if *expected == identity.public_key() {
        return Err(ConfigError::OwnKey);
    }
    Ok(ExpectedServerVerifier::new(*expected))
}

/// Client config to dial the peer whose pinned key is `peer`, offering the session ALPNs.
pub fn session_client_config(
    identity: &Identity,
    peer: &PublicKey,
) -> Result<ClientConfig, ConfigError> {
    client_config(identity, expect_key(identity, peer)?, SESSION_ALPNS)
}

/// Client config for pairing: the server key must be `pk_r` from the pairing URI; offers only
/// `nibble-pair/1`.
pub fn pairing_client_config(
    identity: &Identity,
    pk_r: &PublicKey,
) -> Result<ClientConfig, ConfigError> {
    client_config(identity, expect_key(identity, pk_r)?, &[ALPN_PAIR_V1])
}

/// Client config for pairing with a **code** (02 §2.7), the only one that accepts a server key it
/// does not know: any valid one but our own. The handshake proves nothing about the server; the
/// caller must not trust or store its key before the PAKE's `mac_R` is verified.
pub fn code_client_config(identity: &Identity) -> Result<ClientConfig, ConfigError> {
    let verifier = ExpectedServerVerifier::any_but(identity.public_key());
    client_config(identity, verifier, &[ALPN_PAIR_V1])
}

/// The peer's certificate list did not give one valid raw public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PeerKeyError {
    /// No peer identity (handshake not finished, or wrong type).
    #[error("no peer identity")]
    Missing,
    /// Not exactly one entry.
    #[error("expected exactly one certificate entry")]
    EntryCount,
    /// The entry is not a valid Ed25519 SPKI.
    #[error("invalid raw public key: {0}")]
    Key(#[from] KeyError),
}

/// The authenticated peer key from a finished handshake's certificate list
/// (`rustls::CommonState::peer_certificates`). The verifiers already enforced the format; this
/// re-parses so callers get a typed [`PublicKey`].
pub fn peer_public_key(certs: Option<&[CertificateDer<'_>]>) -> Result<PublicKey, PeerKeyError> {
    match certs {
        None => Err(PeerKeyError::Missing),
        Some([one]) => Ok(PublicKey::from_spki(one.as_ref())?),
        Some(_) => Err(PeerKeyError::EntryCount),
    }
}

/// The same from quinn's `Connection::peer_identity()` (a `Vec<CertificateDer<'static>>`
/// behind `dyn Any`), without depending on quinn.
pub fn peer_public_key_from_identity(
    identity: Option<&dyn Any>,
) -> Result<PublicKey, PeerKeyError> {
    let certs = identity
        .and_then(|i| i.downcast_ref::<Vec<CertificateDer<'static>>>())
        .ok_or(PeerKeyError::Missing)?;
    peer_public_key(Some(certs))
}
