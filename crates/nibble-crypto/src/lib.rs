// SPDX-License-Identifier: GPL-3.0-or-later
//! Identity keys, device ID, rustls raw-public-key configs, pin verifier, pairing MACs,
//! discovery tags, pairing URI codec.
//!
//! Modules, with the spec sections they implement:
//! - [`identity`]: Ed25519 [`Identity`], validated [`PublicKey`] (01 §1.2), [`DeviceId`] (01 §1.3),
//!   [`Fingerprint`] (01 §1.4), [`DiscKey`] (01 §1.5).
//! - [`tls`]: rustls client and server configs for the 03 §3.2 profile, ALPN constants, the
//!   authenticated peer key of a finished handshake.
//! - [`verify`]: pin sets ([`PinSet`], [`SharedPins`]) and the raw-public-key verifiers
//!   (03 §3.3, 02 §2.3) with strict RFC 8032 signature checks.
//! - [`pairing`]: pairing secret, exporter channel binding and `mac_I` / `mac_R` (02 §2.3–2.4).
//! - [`code`]: 8-digit pairing codes, CPace and its confirmation MACs (02 §2.7).
//! - [`uri`]: the pairing URI codec (02 §2.1).
//! - [`disc`]: rotating discovery tags and epochs (06 §6.2–6.3).
//! - [`scope`]: the local-scope predicate (03 §3.1).
//! - [`content`]: the content hash (05 §5.2) and the per-process log tag (07 §7.6).
//! - [`kdf`]: HKDF-SHA256 (not used by protocol v1.0; local key derivation only).
//!
//! Secrets (identity seed, `disc_key`, `s`, `E`, pairing codes, PAKE keys) are zeroized on drop and never shown by
//! `Debug`; nothing here logs secrets, MACs, content hashes or pairing URIs (07 §7.6).
#![forbid(unsafe_code)]

pub mod code;
pub mod content;
mod cpace;
pub mod disc;
pub mod identity;
pub mod kdf;
pub mod pairing;
mod random;
pub mod scope;
pub mod tls;
pub mod uri;
pub mod verify;

pub use code::{CodeInitiator, CodeKeys, PairingCode, ShareError, code_respond};
pub use content::{ContentError, ContentHash, LogKey, content_hash};
pub use disc::{DiscTag, current_epoch, disc_tag, epoch_of, matches_instance, tag_window};
pub use identity::{DeviceId, DiscKey, Fingerprint, Identity, KeyError, PublicKey};
pub use pairing::{ChannelBinding, PairingMac, PairingSecret, PairingTranscript};
pub use random::random_id;
pub use scope::{IpPrefix, MIN_EXTRA_PREFIX_V4, MIN_EXTRA_PREFIX_V6, is_local_scope};
pub use tls::{
    ALPN_PAIR_V1, ALPN_SESSION_V1, ConfigError, PeerKeyError, code_client_config,
    pairing_client_config, pairing_server_config, peer_public_key, peer_public_key_from_identity,
    session_client_config, session_server_config, window_server_config,
};
pub use uri::{GenerateError, PairingUri, UriError};
pub use verify::{Authorized, NotAuthorized, PinSet, ServerAuth, SharedPins};
