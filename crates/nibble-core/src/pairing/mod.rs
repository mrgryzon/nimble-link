// SPDX-License-Identifier: GPL-3.0-or-later
//! Pairing (docs/protocol/02 §2.1–2.4 and §2.7, 07 §7.1–7.2): the responder window, the responder and
//! initiator connection flows, and the async driver on top of `nibble-transport`.
//!
//! # Structure
//!
//! - [`responder`]: [`Responder`], a pure, deterministic state machine for R: the pairing
//!   window (at most one, secret lifetime 120 s, no renewal), admission of pairing connections
//!   (at most two at once, per-source rate limit), and every connection's flow (10 s
//!   `PairRequest` deadline, checks version → structure → constant-time MAC, `PairAccept`,
//!   10 s `PairComplete` wait, store only after `PairComplete`).
//! - [`initiator`]: [`Initiator`], the pure state machine for I: parse the URI the user gave
//!   (refusing our own key), dial `pk_R`, `PairRequest`, verify `mac_R`, store R as
//!   *unconfirmed* before sending `PairComplete`. Or from a code: any key, the PAKE first.
//! - [`driver`]: [`PairingService`], which runs both on a [`nibble_transport::Transport`]:
//!   `open_window` / `open_code_window` / `cancel_window` for R, `pair_from_uri` /
//!   `pair_from_code` for I. Peers are handed to a
//!   [`PeerSink`]; the core implements it ([`MemoryPeerStore`] is one for tests).
//!
//! Both state machines are sans-I/O: time is an input (`now_ms`, a monotonic millisecond clock
//! the caller owns; a value earlier than the last one is treated as the last one), randomness
//! comes from a [`SecretSource`], and every effect is an output the caller performs in order
//! (send a frame, close a connection, store a peer, report an event). They never panic on any
//! input sequence (proptest and the `pairing_sm` fuzz target check this).
//!
//! The roles are role-neutral: nothing depends on the device kind. Any device can open a
//! window and any device can pair from a URI.
//!
//! # Failure policy (ADR 0010 decision 4, 02 §2.2)
//!
//! For `v = 1` (a 128-bit secret) a failed `mac_I`, a wrong version or a malformed request
//! neither consumes `s` nor counts as a failure; the window ends on success, expiry or cancel.
//! An 8-digit code (`v = 2`) can be guessed, so each failed MAC consumes it, 3 failures close the
//! window, and a lockout follows (30 s, doubling to 15 min; in memory only, ADR 0015).
//!
//! # Logging
//!
//! Device IDs, connection ids, reasons and counts only. Never the secret, the URI, the code, MACs, `E`,
//! discovery keys, or names (names are untrusted and only reach the UI through events).
#![forbid(unsafe_code)]

pub mod driver;
pub mod initiator;
pub mod responder;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
#[cfg(test)]
mod tests;

use std::fmt;
use std::net::SocketAddr;

use nibble_crypto::{DiscKey, Fingerprint, PairingCode, PairingSecret, PublicKey};
use nibble_proto::v1::{
    DeviceKind, PairAccept, PairComplete, PairConfirm, PairEnvelope, PairReject, PairRejectReason,
    PairRequest, PairShare, pair_envelope,
};
pub use nibble_transport::{PairClose, PairRole};
use zeroize::Zeroizing;

pub use driver::{
    LockoutMemory, MemoryPeerStore, PairingEvent, PairingService, PeerSink, StoreError, StoredPeer,
};
pub use initiator::{Initiator, InitiatorEvent, InitiatorOutput, PairFailure};
pub use responder::{
    Lockout, OpenError, OpenedCode, OpenedWindow, RefuseReason, Responder, ResponderEvent,
    ResponderFailure, ResponderOutput, WindowEnd,
};

/// Lifetime of one pairing secret `s` (02 §2.2).
pub const SECRET_LIFETIME_MS: u64 = 120_000;
/// Deadline of each pairing step: `PairRequest` after the handshake, `PairComplete` after
/// `PairAccept`, and on I `PairAccept` after `PairRequest` (02 §2.4, 07 §7.1).
pub const STEP_TIMEOUT_MS: u64 = 10_000;
/// Pairing connections at once on R (02 §2.2).
pub const MAX_PAIRING_CONNECTIONS: usize = 2;
/// How long a side that sent a `PairReject` waits for the peer to close before closing itself,
/// so the reject is delivered (QUIC drops unsent stream data on close).
pub const REJECT_LINGER_MS: u64 = 1_000;

/// A connection handle chosen by the driver; unique for the life of a [`Responder`].
pub type ConnId = u64;

/// Local values both roles send in their pairing message.
#[derive(Clone)]
pub struct LocalInfo {
    /// Our identity key (`pk_R` on R, `pk_I` on I).
    pub pk: PublicKey,
    /// Our display name, at most 64 bytes UTF-8 (longer names are cut at a character boundary).
    pub name: String,
    /// Our device kind.
    pub kind: DeviceKind,
    /// Our current discovery key.
    pub disc_key: DiscKey,
}

impl LocalInfo {
    pub(crate) fn wire_name(&self) -> String {
        let max = nibble_proto::limits::MAX_NAME_BYTES;
        let mut end = self.name.len().min(max);
        while !self.name.is_char_boundary(end) {
            end -= 1;
        }
        self.name[..end].to_owned()
    }
}

impl fmt::Debug for LocalInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalInfo")
            .field("pk", &self.pk)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Tunables of pairing. [`Default`] is the spec; tests shorten the timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingPolicy {
    /// Lifetime of one secret (02 §2.2: 120 s).
    pub secret_lifetime_ms: u64,
    /// Deadline of each pairing step (02 §2.4: 10 s).
    pub step_timeout_ms: u64,
    /// Pairing connections at once (02 §2.2: 2).
    pub max_connections: usize,
    /// Wrong codes that close the window (02 §2.2: 3).
    pub max_failures: u32,
    /// First lockout after a window closed by failures (30 s), doubled each time.
    pub lockout_base_ms: u64,
    /// Lockout cap (15 min).
    pub lockout_max_ms: u64,
    /// Per-source pairing connections: burst (07 §7.1).
    pub source_burst: u32,
    /// Per-source pairing connections: one more token every this many ms (07 §7.1).
    pub source_refill_ms: u64,
    /// Sources tracked by the per-source limiter at most; a new source beyond it is refused.
    pub max_sources: usize,
    /// See [`REJECT_LINGER_MS`].
    pub reject_linger_ms: u64,
}

impl Default for PairingPolicy {
    fn default() -> Self {
        Self {
            secret_lifetime_ms: SECRET_LIFETIME_MS,
            step_timeout_ms: STEP_TIMEOUT_MS,
            max_connections: MAX_PAIRING_CONNECTIONS,
            max_failures: 3,
            lockout_base_ms: 30_000,
            lockout_max_ms: 15 * 60_000,
            source_burst: 6,
            source_refill_ms: 10_000,
            max_sources: 256,
            reject_linger_ms: REJECT_LINGER_MS,
        }
    }
}

/// Where new pairing secrets come from. The system CSPRNG in production ([`OsSecrets`]); a
/// deterministic source in tests and the fuzz target.
pub trait SecretSource {
    /// A new secret.
    fn secret(&mut self) -> PairingSecret;
    /// A new 8-digit code.
    fn code(&mut self) -> PairingCode;
}

/// [`PairingSecret::generate`] and [`PairingCode::generate`] (system CSPRNG).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsSecrets;

impl SecretSource for OsSecrets {
    fn secret(&mut self) -> PairingSecret {
        PairingSecret::generate()
    }
    fn code(&mut self) -> PairingCode {
        PairingCode::generate()
    }
}

/// A pairing URI to show as QR code or copy as a link. A secret: `Debug` redacts it, the
/// memory is zeroized on drop. Never log it (02 §2.1, 07 §7.6).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretUri(Zeroizing<String>);

impl SecretUri {
    pub(crate) fn new(s: Zeroizing<String>) -> Self {
        Self(s)
    }

    /// The URI text, for the QR code or the clipboard (mark it sensitive there, 02 §2.1).
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretUri(<redacted>)")
    }
}

/// A peer that completed pairing, for the peer store to persist and pin. If `pk` is
/// already a peer, the store replaces its name, kind, `disc_key` and addresses (and the
/// `unconfirmed` flag) and keeps everything else (02 §2.4 "Both").
#[derive(Clone, PartialEq, Eq)]
pub struct PeerPaired {
    /// The peer's key as authenticated by TLS on the pairing connection (the pin).
    pub pk: PublicKey,
    /// The peer's display name: untrusted, at most 64 bytes UTF-8. UIs strip control and
    /// bidi-override characters before showing it.
    pub name: String,
    /// The peer's device kind (an unknown value is `Unspecified`).
    pub kind: DeviceKind,
    /// The peer's discovery key.
    pub disc_key: DiscKey,
    /// On R: the source address of the pairing connection, or none if that was over TCP (03 §3.9:
    /// nobody listens on the port it came from). On I: the URI addresses, or with a code the
    /// address that answered.
    pub addrs: Vec<SocketAddr>,
    /// True on I: R stored us only if `PairComplete` arrived, so the peer stays unconfirmed
    /// until the first successful `nibble/1` session (02 §2.4).
    pub unconfirmed: bool,
}

impl fmt::Debug for PeerPaired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerPaired")
            .field("peer", &self.pk.device_id())
            .field("name_len", &self.name.len())
            .field("kind", &self.kind)
            .field("addrs", &self.addrs.len())
            .field("unconfirmed", &self.unconfirmed)
            .finish_non_exhaustive()
    }
}

/// A finished pairing, for the UI: both short fingerprints, so the user can compare them on
/// both screens (ADR 0010 decision 7, 01 §1.4).
#[derive(Clone, PartialEq, Eq)]
pub struct PairedInfo {
    /// The stored peer.
    pub peer: PeerPaired,
    /// Our role in this pairing.
    pub role: PairRole,
    /// The peer's fingerprint.
    pub peer_fingerprint: Fingerprint,
    /// Our own fingerprint.
    pub own_fingerprint: Fingerprint,
    /// On R always true. On I: R closed with `PAIRED`, so R stored us; false if the connection
    /// ended otherwise after `PairComplete` was sent (the peer stays unconfirmed; the user
    /// should check the other screen).
    pub peer_confirmed: bool,
}

impl PairedInfo {
    pub(crate) fn new(peer: PeerPaired, role: PairRole, own: &PublicKey, confirmed: bool) -> Self {
        Self {
            peer_fingerprint: peer.pk.fingerprint(),
            own_fingerprint: own.fingerprint(),
            peer,
            role,
            peer_confirmed: confirmed,
        }
    }
}

impl fmt::Debug for PairedInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairedInfo")
            .field("peer", &self.peer)
            .field("role", &self.role)
            .field("peer_confirmed", &self.peer_confirmed)
            .finish_non_exhaustive()
    }
}

/// The kind of a received `PairRequest.kind` / `PairAccept.kind`.
pub(crate) fn device_kind(v: i32) -> DeviceKind {
    DeviceKind::try_from(v).unwrap_or(DeviceKind::Unspecified)
}

pub(crate) fn env(body: pair_envelope::Body) -> PairEnvelope {
    PairEnvelope { body: Some(body) }
}

pub(crate) fn reject(reason: PairRejectReason) -> PairEnvelope {
    env(pair_envelope::Body::Rej(PairReject {
        reason: reason as i32,
    }))
}

pub(crate) fn request(mac: &[u8], local: &LocalInfo) -> PairEnvelope {
    env(pair_envelope::Body::Req(PairRequest {
        v: nibble_proto::limits::PAIRING_VERSION,
        mac: mac.to_vec(),
        name: local.wire_name(),
        kind: local.kind as i32,
        disc_key: local.disc_key.as_bytes().to_vec(),
        ..Default::default()
    }))
}

pub(crate) fn accept(mac: &[u8], local: &LocalInfo) -> PairEnvelope {
    env(pair_envelope::Body::Acc(PairAccept {
        mac: mac.to_vec(),
        name: local.wire_name(),
        kind: local.kind as i32,
        disc_key: local.disc_key.as_bytes().to_vec(),
    }))
}

pub(crate) fn complete() -> PairEnvelope {
    env(pair_envelope::Body::Done(PairComplete::default()))
}

/// Code: the first message. Who we are comes only in [`code_complete`].
pub(crate) fn code_request(share: &[u8]) -> PairEnvelope {
    env(pair_envelope::Body::Req(PairRequest {
        v: nibble_proto::limits::PAIRING_VERSION_CODE,
        share: share.to_vec(),
        ..Default::default()
    }))
}

pub(crate) fn share(share: &[u8]) -> PairEnvelope {
    env(pair_envelope::Body::Share(PairShare {
        share: share.to_vec(),
    }))
}

pub(crate) fn confirm(mac: &[u8]) -> PairEnvelope {
    env(pair_envelope::Body::Confirm(PairConfirm {
        mac: mac.to_vec(),
    }))
}

pub(crate) fn code_complete(local: &LocalInfo) -> PairEnvelope {
    env(pair_envelope::Body::Done(PairComplete {
        name: local.wire_name(),
        kind: local.kind as i32,
        disc_key: local.disc_key.as_bytes().to_vec(),
    }))
}

/// A monotonic clock guard: never goes backwards.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Clock(u64);

impl Clock {
    pub(crate) fn at(&mut self, now_ms: u64) -> u64 {
        self.0 = self.0.max(now_ms);
        self.0
    }
}
