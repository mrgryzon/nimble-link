// SPDX-License-Identifier: GPL-3.0-or-later
//! The initiator (I): one pairing attempt from a URI the user scanned or pasted, or from an
//! 8-digit code (docs/protocol/02 §2.1 "Starting pairing", §2.3, §2.4 "Rules for I", §2.7), as a
//! pure state machine.
//!
//! - There is no automatic start: [`Initiator::start`] takes the URI text from Nibble Link's
//!   own pairing UI. The driver exposes it only as `PairingService::pair_from_uri`, which the UI
//!   calls after the user confirmed (SR1-04). A URI with our own key is refused.
//! - Output [`InitiatorOutput::Dial`]: the driver dials `pk_R` with transport's
//!   `dial_pairing` (it pins `pk_R`, dials only local-scope addresses, staggers parallel
//!   attempts and keeps the first handshake), then reports [`Initiator::dialed`] or
//!   [`Initiator::dial_failed`].
//! - On the connection: `PairRequest{v=1, mac_I, name, kind, disc_key}`, then `PairAccept`
//!   within 10 s. Its checks: structure (`mac` 32 bytes, `disc_key` 32 bytes, name ≤ 64 bytes;
//!   `BAD_REQUEST`), then `mac_R` in constant time (`AUTH_FAILED`). On failure: `PairReject`,
//!   close with `PAIRING_FAILED`, store nothing.
//! - On success: store R (*unconfirmed*, with the URI addresses) **before** sending
//!   `PairComplete`, then wait up to 10 s for R to close with `PAIRED`. The result says whether
//!   it did (`peer_confirmed`).
//! - With a code ([`Initiator::start_code`]) R's key is not known: the driver accepts any but our
//!   own and nothing on this path trusts it before `mac_R` is verified. I sends its PAKE share,
//!   gets R's, and proves first that it knows the code. That is **one guess for whoever answers**,
//!   so there is no second try: one connection, one `PairConfirm`, and the code is dropped as soon
//!   as the share is made. Our name and discovery key go out only in `PairComplete`, after R
//!   proved itself.
//! - A `PairReject` from R ends the attempt; the failure is generic, and for `AUTH_FAILED` the
//!   UI suggests a fresh code ([`PairFailure::suggest_fresh_code`]).

use std::collections::VecDeque;
use std::net::SocketAddr;

use nibble_crypto::{
    ChannelBinding, CodeInitiator, CodeKeys, DiscKey, PairingCode, PairingTranscript, PairingUri,
    PublicKey, UriError,
};
use nibble_proto::v1::{PairEnvelope, PairRejectReason, pair_envelope};
use nibble_proto::validate;
use nibble_transport::{CloseCode, PairDialError};

use super::{
    Clock, LocalInfo, PairClose, PairRole, PairedInfo, PairingPolicy, PeerPaired, code_complete,
    code_request, complete, confirm, device_kind, reject, request,
};

/// Why pairing failed, in terms the UI can show. Deliberately generic: it never says more than
/// the user can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PairFailure {
    /// The text is not a valid pairing link.
    #[error("not a valid pairing link ({})", .0.kind())]
    InvalidLink(UriError),
    /// The link is this device's own.
    #[error("this is this device's own pairing link")]
    OwnLink,
    /// None of the link's addresses is on this network.
    #[error("the other device is not on this network")]
    NotOnNetwork,
    /// No pairing handshake completed (code no longer shown, unreachable, timeout).
    #[error("could not reach the other device; is its pairing code still shown?")]
    Unreachable,
    /// The device that answered has another key than the link names.
    #[error("the device that answered is not the one in the pairing link")]
    WrongDevice,
    /// R refused the request.
    #[error("the other device refused pairing")]
    Rejected {
        /// R's reason, if it sent one.
        reason: Option<PairRejectReason>,
    },
    /// Code: R says it is wrong. It shows a new one now, unless that was the third.
    #[error("wrong code; use the new one the other device shows")]
    WrongCode,
    /// Code: R closed without a reason. The code expired or was used up, or R is busy.
    #[error("the other device no longer accepts this code; use the one it shows now")]
    CodeGone,
    /// Code: R does not take one.
    #[error(
        "the other device does not accept a code: it shows a QR code or link instead, or it \
         needs an update of Nibble Link"
    )]
    CodeUnsupported,
    /// R's answer did not prove it knows the secret.
    #[error("the other device could not be verified")]
    ResponderAuthFailed,
    /// R's answer was malformed or unexpected.
    #[error("the other device sent an invalid answer")]
    BadResponse,
    /// R did not answer in time.
    #[error("the other device did not answer in time")]
    Timeout,
    /// The connection ended.
    #[error("the connection to the other device was lost")]
    ConnectionLost,
    /// The peer store failed.
    #[error("could not save the paired device")]
    StoreFailed,
    /// The user cancelled.
    #[error("pairing cancelled")]
    Cancelled,
}

impl PairFailure {
    /// The UI should suggest scanning a fresh code (02 §2.4: `AUTH_FAILED`).
    pub fn suggest_fresh_code(&self) -> bool {
        matches!(
            self,
            PairFailure::Rejected {
                reason: Some(PairRejectReason::AuthFailed)
            } | PairFailure::WrongCode
                | PairFailure::CodeGone
        )
    }
}

/// Progress and the result.
#[derive(Debug, Clone)]
pub enum InitiatorEvent {
    /// The pairing handshake completed; `PairRequest` was sent. With a code, this says nothing
    /// about who `peer` is.
    Connected {
        /// R's device ID.
        peer: nibble_crypto::DeviceId,
    },
    /// `mac_R` verified; R is being stored.
    Authenticated {
        /// R's device ID.
        peer: nibble_crypto::DeviceId,
    },
    /// The attempt ended.
    Finished(Result<Box<PairedInfo>, PairFailure>),
}

/// An effect for the caller.
#[derive(Debug)]
pub enum InitiatorOutput {
    /// Dial for pairing at `addrs` (transport's `dial_pairing`), exactly once.
    Dial {
        /// `pk_R`, to pin. `None` (only with a code): any key but our own.
        pk: Option<PublicKey>,
        /// The URI addresses, or where the user found the device.
        addrs: Vec<SocketAddr>,
    },
    /// Send this frame.
    Send(PairEnvelope),
    /// Close the connection; with `linger`, a `PairReject` was just sent (wait up to
    /// [`PairingPolicy::reject_linger_ms`] for R to close first).
    Close {
        /// Close code.
        how: PairClose,
        /// Wait for the peer to close first.
        linger: bool,
    },
    /// Persist R, then call [`Initiator::stored`] before any other input.
    Store(Box<PeerPaired>),
    /// Report an event.
    Event(InitiatorEvent),
}

/// What the user carried here from the other device.
#[derive(Debug)]
enum Secret {
    Link(PairingUri),
    Code(PairingCode),
}

/// How `PairAccept.mac` is checked.
#[derive(Debug)]
enum Proof {
    Link(ChannelBinding),
    Code(CodeKeys),
}

#[derive(Debug)]
enum State {
    Dialing,
    /// Code: our share is sent.
    AwaitShare {
        deadline: u64,
        pake: Box<CodeInitiator>,
    },
    AwaitAccept {
        deadline: u64,
        proof: Proof,
    },
    Storing {
        peer: Box<PeerPaired>,
        lost: bool,
    },
    AwaitClose {
        deadline: u64,
        peer: Box<PeerPaired>,
    },
    Done,
}

/// One pairing attempt. See the module docs.
#[derive(Debug)]
pub struct Initiator {
    local: LocalInfo,
    policy: PairingPolicy,
    /// `None` once a code is spent.
    secret: Option<Secret>,
    with_code: bool,
    /// The key and address that answered.
    peer: Option<(PublicKey, SocketAddr)>,
    clock: Clock,
    state: State,
    out: VecDeque<InitiatorOutput>,
}

impl Initiator {
    /// Start from the URI the user scanned or pasted in our own pairing UI. Refuses an invalid
    /// URI and one that names our own key; otherwise the first output is
    /// [`InitiatorOutput::Dial`].
    pub fn start(
        now_ms: u64,
        uri: &str,
        local: LocalInfo,
        policy: PairingPolicy,
    ) -> Result<Self, PairFailure> {
        let parsed = PairingUri::parse(uri.trim()).map_err(PairFailure::InvalidLink)?;
        if parsed.pk == local.pk {
            return Err(PairFailure::OwnLink);
        }
        let (pk, addrs) = (parsed.pk, parsed.addrs.clone());
        let secret = Secret::Link(parsed);
        Ok(Self::new(now_ms, Some(pk), addrs, secret, local, policy))
    }

    /// Start from the code the user typed for the device at `addrs` (one device: whoever answers
    /// first there gets the one guess).
    pub fn start_code(
        now_ms: u64,
        code: PairingCode,
        addrs: Vec<SocketAddr>,
        local: LocalInfo,
        policy: PairingPolicy,
    ) -> Self {
        Self::new(now_ms, None, addrs, Secret::Code(code), local, policy)
    }

    fn new(
        now_ms: u64,
        pk: Option<PublicKey>,
        addrs: Vec<SocketAddr>,
        secret: Secret,
        local: LocalInfo,
        policy: PairingPolicy,
    ) -> Self {
        let mut clock = Clock::default();
        clock.at(now_ms);
        Self {
            local,
            policy,
            with_code: matches!(secret, Secret::Code(_)),
            secret: Some(secret),
            peer: None,
            clock,
            state: State::Dialing,
            out: VecDeque::from([InitiatorOutput::Dial { pk, addrs }]),
        }
    }

    /// The next effect, in order.
    pub fn poll_output(&mut self) -> Option<InitiatorOutput> {
        self.out.pop_front()
    }

    /// True once the result has been reported.
    pub fn is_finished(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// The earliest time [`Initiator::tick`] has something to do.
    pub fn next_deadline(&self) -> Option<u64> {
        match self.state {
            State::AwaitShare { deadline, .. }
            | State::AwaitAccept { deadline, .. }
            | State::AwaitClose { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    fn finish(&mut self, r: Result<Box<PairedInfo>, PairFailure>) {
        match &r {
            Ok(i) => {
                tracing::info!(peer = %i.peer.pk.device_id(), confirmed = i.peer_confirmed, "paired")
            }
            Err(e) => {
                let peer = self.peer.map(|(pk, _)| pk.device_id().to_string());
                tracing::debug!(peer, error = ?e, "pairing failed")
            }
        }
        self.state = State::Done;
        self.secret = None;
        self.out
            .push_back(InitiatorOutput::Event(InitiatorEvent::Finished(r)));
    }

    fn fail(&mut self, close: Option<(PairClose, bool)>, why: PairFailure) {
        if let Some((how, linger)) = close {
            self.out.push_back(InitiatorOutput::Close { how, linger });
        }
        self.finish(Err(why));
    }

    fn send_reject(&mut self, reason: PairRejectReason, why: PairFailure) {
        self.out.push_back(InitiatorOutput::Send(reject(reason)));
        self.fail(Some((PairClose::Failed, true)), why);
    }

    /// The pairing handshake completed: `peer` is the server key as authenticated by TLS,
    /// `binding` the connection's exporter values and `remote` where it was dialed.
    pub fn dialed(
        &mut self,
        now_ms: u64,
        peer: PublicKey,
        binding: ChannelBinding,
        remote: SocketAddr,
    ) {
        let now = self.clock.at(now_ms);
        if !matches!(self.state, State::Dialing) {
            return;
        }
        let deadline = now.saturating_add(self.policy.step_timeout_ms);
        match self.secret.as_ref() {
            Some(Secret::Link(uri)) => {
                if peer != uri.pk {
                    // Transport pins pk_R already; this is a second line of defence.
                    return self.fail(Some((PairClose::Failed, false)), PairFailure::WrongDevice);
                }
                let mac_i = PairingTranscript {
                    secret: &uri.secret,
                    binding: &binding,
                    pk_r: &uri.pk,
                    pk_i: &self.local.pk,
                }
                .mac_i();
                self.out.push_back(InitiatorOutput::Send(request(
                    mac_i.as_bytes(),
                    &self.local,
                )));
                self.state = State::AwaitAccept {
                    deadline,
                    proof: Proof::Link(binding),
                };
            }
            Some(Secret::Code(code)) => {
                if peer == self.local.pk {
                    return self.fail(Some((PairClose::Failed, false)), PairFailure::OwnLink);
                }
                let pake = CodeInitiator::start(code, &binding, &peer, &self.local.pk);
                self.out
                    .push_back(InitiatorOutput::Send(code_request(pake.share())));
                self.state = State::AwaitShare {
                    deadline,
                    pake: Box::new(pake),
                };
                self.secret = None;
            }
            None => return,
        }
        self.peer = Some((peer, remote));
        self.out
            .push_back(InitiatorOutput::Event(InitiatorEvent::Connected {
                peer: peer.device_id(),
            }));
    }

    /// Dialing failed.
    pub fn dial_failed(&mut self, now_ms: u64, e: PairDialError) {
        self.clock.at(now_ms);
        if !matches!(self.state, State::Dialing) {
            return;
        }
        let why = match e {
            PairDialError::NoLocalAddress => PairFailure::NotOnNetwork,
            PairDialError::OwnKey => PairFailure::OwnLink,
            PairDialError::WrongKey => PairFailure::WrongDevice,
            PairDialError::Failed => PairFailure::Unreachable,
        };
        self.fail(None, why);
    }

    /// A frame from R.
    pub fn frame(&mut self, now_ms: u64, msg: PairEnvelope) {
        let now = self.clock.at(now_ms);
        if matches!(self.state, State::AwaitShare { .. })
            && let Some(pair_envelope::Body::Share(m)) = &msg.body
        {
            return self.share(now, &m.share);
        }
        let (State::AwaitAccept { .. } | State::AwaitShare { .. }) = &self.state else {
            if let State::AwaitClose { .. } = self.state {
                // Nothing is expected after PairComplete but R's close.
                let peer = self.take_waiting_peer();
                if let Some(peer) = peer {
                    self.out.push_back(InitiatorOutput::Close {
                        how: PairClose::NoError,
                        linger: false,
                    });
                    self.finish(Ok(Box::new(PairedInfo::new(
                        *peer,
                        PairRole::Initiator,
                        &self.local.pk,
                        false,
                    ))));
                }
            }
            return;
        };
        match msg.body {
            Some(pair_envelope::Body::Acc(acc)) => {
                let State::AwaitAccept { proof, .. } = &self.state else {
                    // Before our proof: R must not even ask for less.
                    return self.fail(Some((PairClose::Failed, false)), PairFailure::BadResponse);
                };
                let Some((pk, remote)) = self.peer else {
                    return;
                };
                if validate::pair_accept(&acc).is_err() {
                    return self
                        .send_reject(PairRejectReason::BadRequest, PairFailure::BadResponse);
                }
                let (ok, addrs) = match (proof, &self.secret) {
                    (Proof::Link(binding), Some(Secret::Link(uri))) => (
                        PairingTranscript {
                            secret: &uri.secret,
                            binding,
                            pk_r: &uri.pk,
                            pk_i: &self.local.pk,
                        }
                        .verify_mac_r(&acc.mac),
                        uri.addrs.clone(),
                    ),
                    (Proof::Code(keys), _) => (keys.verify_mac_r(&acc.mac), vec![remote]),
                    (Proof::Link(_), _) => (false, Vec::new()),
                };
                if !ok {
                    return self.send_reject(
                        PairRejectReason::AuthFailed,
                        PairFailure::ResponderAuthFailed,
                    );
                }
                let peer = Box::new(PeerPaired {
                    pk,
                    name: acc.name,
                    kind: device_kind(acc.kind),
                    disc_key: DiscKey::from_bytes(&acc.disc_key).expect("length checked"),
                    addrs,
                    unconfirmed: true,
                });
                self.out
                    .push_back(InitiatorOutput::Event(InitiatorEvent::Authenticated {
                        peer: pk.device_id(),
                    }));
                self.out.push_back(InitiatorOutput::Store(peer.clone()));
                self.state = State::Storing { peer, lost: false };
            }
            Some(pair_envelope::Body::Rej(r)) => {
                let reason = PairRejectReason::try_from(r.reason).ok();
                let why = self.rejected(reason);
                self.fail(Some((PairClose::Failed, false)), why);
            }
            _ => self.fail(Some((PairClose::Failed, false)), PairFailure::BadResponse),
        }
    }

    /// R's share arrived: make our one guess.
    fn share(&mut self, now: u64, share: &[u8]) {
        let State::AwaitShare { pake, .. } = std::mem::replace(&mut self.state, State::Done) else {
            return;
        };
        // `finish` refuses a wrong length, an invalid element, the identity and our own share.
        let Ok(keys) = pake.finish(share) else {
            return self.send_reject(PairRejectReason::BadRequest, PairFailure::BadResponse);
        };
        self.out
            .push_back(InitiatorOutput::Send(confirm(keys.mac_i().as_bytes())));
        self.state = State::AwaitAccept {
            deadline: now.saturating_add(self.policy.step_timeout_ms),
            proof: Proof::Code(keys),
        };
    }

    /// What R's refusal means for the user.
    fn rejected(&self, reason: Option<PairRejectReason>) -> PairFailure {
        match reason {
            Some(PairRejectReason::AuthFailed) if self.with_code => PairFailure::WrongCode,
            Some(PairRejectReason::UnsupportedVersion) if self.with_code => {
                PairFailure::CodeUnsupported
            }
            None if self.with_code => PairFailure::CodeGone,
            reason => PairFailure::Rejected { reason },
        }
    }

    fn take_waiting_peer(&mut self) -> Option<Box<PeerPaired>> {
        match std::mem::replace(&mut self.state, State::Done) {
            State::AwaitClose { peer, .. } => Some(peer),
            other => {
                self.state = other;
                None
            }
        }
    }

    /// The result of [`InitiatorOutput::Store`].
    pub fn stored(&mut self, now_ms: u64, ok: bool) {
        let now = self.clock.at(now_ms);
        let State::Storing { .. } = self.state else {
            return;
        };
        let State::Storing { peer, lost } = std::mem::replace(&mut self.state, State::Done) else {
            return;
        };
        if !ok {
            return self.fail(Some((PairClose::Failed, false)), PairFailure::StoreFailed);
        }
        if lost {
            // R closed before PairComplete could be sent, so R stored nothing; R stays an
            // unconfirmed peer here (02 §2.4: the user removes it or pairs again).
            return self.finish(Ok(Box::new(PairedInfo::new(
                *peer,
                PairRole::Initiator,
                &self.local.pk,
                false,
            ))));
        }
        let msg = if self.with_code {
            code_complete(&self.local)
        } else {
            complete()
        };
        self.out.push_back(InitiatorOutput::Send(msg));
        self.state = State::AwaitClose {
            deadline: now.saturating_add(self.policy.step_timeout_ms),
            peer,
        };
    }

    /// The connection ended; `code` is R's close code if it sent one.
    pub fn closed(&mut self, now_ms: u64, code: Option<CloseCode>) {
        self.clock.at(now_ms);
        match &mut self.state {
            State::Done => {}
            State::Storing { lost, .. } => *lost = true,
            State::AwaitClose { .. } => {
                if let Some(peer) = self.take_waiting_peer() {
                    self.finish(Ok(Box::new(PairedInfo::new(
                        *peer,
                        PairRole::Initiator,
                        &self.local.pk,
                        code == Some(CloseCode::Paired),
                    ))));
                }
            }
            State::Dialing | State::AwaitShare { .. } | State::AwaitAccept { .. } => {
                let why = if code == Some(CloseCode::PairingFailed) {
                    self.rejected(None)
                } else {
                    PairFailure::ConnectionLost
                };
                self.fail(None, why);
            }
        }
    }

    /// The user cancelled. Ignored while R is being stored (that finishes first); after R was
    /// stored the attempt ends as an unconfirmed success.
    pub fn cancel(&mut self, now_ms: u64) {
        self.clock.at(now_ms);
        match self.state {
            State::Done | State::Storing { .. } => {}
            State::Dialing => self.fail(None, PairFailure::Cancelled),
            State::AwaitShare { .. } | State::AwaitAccept { .. } => {
                self.fail(Some((PairClose::Failed, false)), PairFailure::Cancelled);
            }
            State::AwaitClose { .. } => {
                // R is already stored: the attempt ends as an unconfirmed success.
                if let Some(peer) = self.take_waiting_peer() {
                    self.out.push_back(InitiatorOutput::Close {
                        how: PairClose::NoError,
                        linger: false,
                    });
                    self.finish(Ok(Box::new(PairedInfo::new(
                        *peer,
                        PairRole::Initiator,
                        &self.local.pk,
                        false,
                    ))));
                }
            }
        }
    }

    /// Advance time.
    pub fn tick(&mut self, now_ms: u64) {
        let now = self.clock.at(now_ms);
        match self.state {
            State::AwaitShare { deadline, .. } | State::AwaitAccept { deadline, .. }
                if now >= deadline =>
            {
                self.fail(Some((PairClose::Failed, false)), PairFailure::Timeout);
            }
            State::AwaitClose { deadline, .. } if now >= deadline => {
                if let Some(peer) = self.take_waiting_peer() {
                    self.out.push_back(InitiatorOutput::Close {
                        how: PairClose::NoError,
                        linger: false,
                    });
                    self.finish(Ok(Box::new(PairedInfo::new(
                        *peer,
                        PairRole::Initiator,
                        &self.local.pk,
                        false,
                    ))));
                }
            }
            _ => {}
        }
    }
}
