// SPDX-License-Identifier: GPL-3.0-or-later
//! The responder (R): pairing window and connection flow (docs/protocol/02 §2.2, §2.4 "Rules
//! for R", §2.7, 07 §7.1–7.2), as a pure state machine.
//!
//! Inputs: [`Responder::open`], [`Responder::open_code`], [`Responder::cancel`], [`Responder::connection`] (an
//! authenticated `nibble-pair/1` connection), [`Responder::frame`], [`Responder::closed`],
//! [`Responder::stored`], [`Responder::tick`]. Outputs ([`Responder::poll_output`]), performed
//! by the caller in order: send a frame, close a connection, store a peer (answer with
//! [`Responder::stored`] before any other input), stop offering the pairing ALPN, report an
//! event.
//!
//! Rules implemented here (choices inside the spec's latitude are marked *policy*):
//! - The window is opened only by [`Responder::open`] (QR code or link, `v = 1`) or
//!   [`Responder::open_code`] (8-digit code, `v = 2`), an explicit user action. It has one
//!   method: a request for the other gets `UNSUPPORTED_VERSION`. At most one window;
//!   opening another ends the current one (`Replaced`). The secret lives 120 s from creation and
//!   is never renewed on expiry.
//! - A connection is admitted only while the window is open and its secret unused, from a key
//!   other than our own, while fewer than 2 pairing connections exist, none of them from the same
//!   source (IPv4 address or IPv6 `/64`), and if its source has a token (*policy*: burst 6, one
//!   more every 10 s, kept across windows). Otherwise it is closed with `PAIRING_FAILED` at once,
//!   nothing sent. A device that lost its connection without a close can come back when the step
//!   deadline of the old one has passed, at most 10 s later; being refused until then costs no token.
//! - The first frame must be a `PairRequest` within 10 s, else `PAIRING_FAILED` (timeout) or
//!   `PairReject{BAD_REQUEST}` (other frame). Checks in order: version (`UNSUPPORTED_VERSION`),
//!   structure (`BAD_REQUEST`), constant-time `mac_I` (`AUTH_FAILED`). Before the MAC passes R
//!   sends nothing but such a `PairReject`.
//! - With `v = 1` a failed check neither consumes `s` nor counts as a failure (decision 4).
//! - With `v = 2` the request holds only a PAKE share. R answers with its own, waits 10 s for
//!   `PairConfirm` and checks its MAC. **A failed attempt is a well-formed `PairConfirm` with a
//!   wrong MAC, and nothing else:** until R has checked one it sends nothing that depends on the
//!   code in a way the peer could test, so leaving earlier is not a free guess, and a malformed
//!   message or a dead connection does not cost the user an attempt. A failed attempt consumes
//!   the code (R shows a new one) and ends every other connection, which was for the old code;
//!   the third closes the window and starts the lockout. The lockout is for codes only.
//! - A `PairRequest` while another connection has been accepted (one checked at a time) is
//!   answered by closing that connection with `PAIRING_FAILED`; it consumes nothing.
//! - A passed MAC consumes `s` or the code (single use): R sends `PairAccept` and waits 10 s for
//!   `PairComplete`. Only then does it store I (key from TLS, name, kind, `disc_key`, the
//!   connection's source address), close with `PAIRED` and end the window (`Paired`). If
//!   `PairComplete` does not arrive, or anything else does, R stores nothing, closes with
//!   `PAIRING_FAILED` and ends the window (`Incomplete`: `s` is used up, and it is not renewed).
//! - Cancel closes every connection; one that already got `PairAccept` first gets
//!   `PairReject{CANCELLED}` (it is authenticated, so the reason may be specific).
//! - A connection whose peer is being stored is not touched by cancel, expiry or a new window:
//!   the decision to store was made when `PairComplete` arrived.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;

use nibble_crypto::{
    ChannelBinding, CodeKeys, DiscKey, GenerateError, PairingCode, PairingSecret,
    PairingTranscript, PairingUri, PublicKey, code_respond,
};
use nibble_proto::v1::{
    PairComplete, PairConfirm, PairEnvelope, PairRejectReason, PairRequest, pair_envelope,
};
use nibble_proto::validate;
use nibble_transport::preauth::SourceKey;

use super::{
    Clock, ConnId, LocalInfo, PairClose, PairRole, PairedInfo, PairingPolicy, PeerPaired,
    SecretSource, SecretUri, accept, device_kind, reject, share,
};

/// Why opening a window failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// The lockout after a window closed by wrong codes is still running. A QR code or link can
    /// be shown all the same.
    #[error("too many wrong codes; wait {} seconds, or use a QR code or link", .retry_in_ms.div_ceil(1000))]
    LockedOut {
        /// Time until a window may be opened again.
        retry_in_ms: u64,
    },
    /// No address could be put in the URI.
    #[error("cannot build a pairing link: {0}")]
    Uri(#[from] GenerateError),
}

/// An opened window.
#[derive(Debug, Clone)]
pub struct OpenedWindow {
    /// The window's id.
    pub window: u64,
    /// The URI to show (QR code) or copy.
    pub uri: SecretUri,
    /// When the secret expires (the caller's clock, ms).
    pub expires_at_ms: u64,
}

/// An opened window with an 8-digit code.
#[derive(Debug, Clone)]
pub struct OpenedCode {
    /// The window's id.
    pub window: u64,
    /// The code to show.
    pub code: PairingCode,
    /// When it expires (the caller's clock, ms).
    pub expires_at_ms: u64,
}

/// Why a window ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEnd {
    /// A peer was paired.
    Paired,
    /// The secret expired (120 s) without a successful check.
    Expired,
    /// The user closed the pairing UI.
    Cancelled,
    /// A new window was opened.
    Replaced,
    /// The secret was used by a request that passed the MAC check, but pairing did not complete
    /// (no `PairComplete`, a reject from I, a lost connection, or the store failed).
    Incomplete,
    /// Too many wrong codes.
    Failures,
}

/// Why a pairing connection was closed before its `PairRequest` was looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseReason {
    /// No window, or its secret was used or expired.
    NoWindow,
    /// The client presented our own key.
    OwnKey,
    /// Already two pairing connections, or one from this source.
    TooManyConnections,
    /// The source sent too many pairing connections (07 §7.1).
    SourceRate,
    /// Another request is being completed (one checked at a time, 02 §2.2).
    Busy,
    /// The code it was for was used up by a wrong attempt on another connection.
    CodeReplaced,
}

/// Why an accepted (authenticated) pairing attempt failed on R.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponderFailure {
    /// No `PairComplete` within 10 s.
    Timeout,
    /// I sent `PairReject` (it could not verify `mac_R`).
    PeerRejected,
    /// I sent something other than `PairComplete`.
    BadFrame,
    /// The connection ended before `PairComplete`.
    ConnectionLost,
    /// The peer store failed.
    StoreFailed,
    /// The user cancelled.
    Cancelled,
}

/// Events for the UI and logs. None carries a secret; names appear only in `Paired`.
#[derive(Debug, Clone)]
pub enum ResponderEvent {
    /// A window was opened.
    WindowOpened {
        /// Window id.
        window: u64,
        /// It is for a code, not a link.
        code: bool,
        /// Expiry of its secret.
        expires_at_ms: u64,
    },
    /// The code was consumed by a wrong attempt; show this one instead.
    NewCode {
        /// Window id.
        window: u64,
        /// The new code.
        code: PairingCode,
        /// Its expiry.
        expires_at_ms: u64,
    },
    /// A connection was closed before any check (see the reason).
    Refused {
        /// Connection.
        conn: ConnId,
        /// Why.
        reason: RefuseReason,
    },
    /// A `PairRequest` failed a check and got this `PairReject`, or its connection timed out
    /// before sending one (`reason` `Unspecified`).
    Rejected {
        /// Connection.
        conn: ConnId,
        /// The reject reason sent.
        reason: PairRejectReason,
    },
    /// `mac_I` verified: the device with this key knows `s` or the code; `PairAccept` was sent.
    Authenticated {
        /// Connection.
        conn: ConnId,
        /// I's key.
        peer: PublicKey,
    },
    /// Pairing completed and I was stored.
    Paired {
        /// Window id.
        window: u64,
        /// The result.
        info: Box<PairedInfo>,
    },
    /// An authenticated attempt failed; nothing was stored.
    Failed {
        /// Connection.
        conn: ConnId,
        /// Why.
        reason: ResponderFailure,
    },
    /// The window ended.
    WindowClosed {
        /// Window id.
        window: u64,
        /// Why.
        reason: WindowEnd,
    },
}

/// An effect for the caller.
#[derive(Debug)]
pub enum ResponderOutput {
    /// Send this frame on the connection.
    Send {
        /// Connection.
        conn: ConnId,
        /// The frame.
        msg: PairEnvelope,
    },
    /// Close the connection. With `linger`, a `PairReject` was just sent: wait up to
    /// [`PairingPolicy::reject_linger_ms`] for the peer to close first. The machine has
    /// forgotten the connection.
    Close {
        /// Connection.
        conn: ConnId,
        /// Close code.
        how: PairClose,
        /// Wait for the peer to close first.
        linger: bool,
    },
    /// Persist this peer, then call [`Responder::stored`] before any other input.
    Store {
        /// Connection.
        conn: ConnId,
        /// The peer.
        peer: Box<PeerPaired>,
    },
    /// Stop offering `nibble-pair/1` for this window (drop the transport window).
    StopOffering {
        /// Window id.
        window: u64,
    },
    /// Report an event.
    Event(ResponderEvent),
}

/// What the user carries to the other device, and with it the window's method.
#[derive(Debug)]
enum Secret {
    Link(PairingSecret),
    Code(PairingCode),
}

#[derive(Debug)]
struct Window {
    id: u64,
    /// `None` once a request passed the MAC check (consumed).
    secret: Option<Secret>,
    expires_ms: u64,
    failures: u32,
    /// The connection whose request passed the MAC check.
    accepted: Option<ConnId>,
}

#[derive(Debug)]
enum State {
    AwaitRequest {
        deadline: u64,
    },
    /// Code: our share is sent.
    AwaitConfirm {
        deadline: u64,
        keys: CodeKeys,
    },
    AwaitComplete {
        deadline: u64,
        /// `None` with a code: `PairComplete` brings it.
        peer: Option<Box<PeerPaired>>,
    },
    Storing {
        peer: Box<PeerPaired>,
    },
}

#[derive(Debug)]
struct Conn {
    window: u64,
    peer: PublicKey,
    binding: ChannelBinding,
    source: SourceKey,
    /// Where the peer can be dialed.
    dial: Option<SocketAddr>,
    state: State,
}

impl Conn {
    /// What to store about the peer. `disc_key` has its length checked.
    fn peer_info(&self, name: &str, kind: i32, disc_key: &[u8]) -> Box<PeerPaired> {
        Box::new(PeerPaired {
            pk: self.peer,
            name: name.to_owned(),
            kind: device_kind(kind),
            disc_key: DiscKey::from_bytes(disc_key).expect("length checked"),
            addrs: self.dial.into_iter().collect(),
            unconfirmed: false,
        })
    }
}

/// A token bucket with a slow refill (one token per `refill_ms`), kept as time credit so the
/// refill is exact: a token costs `refill_ms` of credit, the credit is capped at `burst` tokens.
#[derive(Debug, Clone, Copy)]
struct SourceBucket {
    credit_ms: u64,
    last: u64,
}

impl SourceBucket {
    fn cap(p: &PairingPolicy) -> u64 {
        u64::from(p.source_burst.max(1)).saturating_mul(p.source_refill_ms.max(1))
    }

    fn full(p: &PairingPolicy, now: u64) -> Self {
        Self {
            credit_ms: Self::cap(p),
            last: now,
        }
    }

    fn refill(&mut self, now: u64, p: &PairingPolicy) {
        self.credit_ms = self
            .credit_ms
            .saturating_add(now.saturating_sub(self.last))
            .min(Self::cap(p));
        self.last = self.last.max(now);
    }

    fn is_full(&self, p: &PairingPolicy) -> bool {
        self.credit_ms >= Self::cap(p)
    }

    fn try_take(&mut self, now: u64, p: &PairingPolicy) -> bool {
        self.refill(now, p);
        let cost = p.source_refill_ms.max(1);
        if self.credit_ms >= cost {
            self.credit_ms -= cost;
            true
        } else {
            false
        }
    }
}

/// The lockout for codes (02 §2.2): it outlives the responder, which ends whenever a silent
/// device leaves the network, so the driver keeps it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lockout {
    /// Windows closed by wrong codes since the last completed pairing.
    level: u32,
    until_ms: u64,
}

/// The responder state machine. See the module docs.
#[derive(Debug)]
pub struct Responder<S> {
    local: LocalInfo,
    policy: PairingPolicy,
    secrets: S,
    clock: Clock,
    window: Option<Window>,
    next_window: u64,
    conns: BTreeMap<ConnId, Conn>,
    sources: HashMap<SourceKey, SourceBucket>,
    lockout: Lockout,
    out: VecDeque<ResponderOutput>,
}

impl<S: SecretSource> Responder<S> {
    /// A responder with no window open.
    pub fn new(local: LocalInfo, policy: PairingPolicy, secrets: S) -> Self {
        Self {
            local,
            policy,
            secrets,
            clock: Clock::default(),
            window: None,
            next_window: 1,
            conns: BTreeMap::new(),
            sources: HashMap::new(),
            lockout: Lockout::default(),
            out: VecDeque::new(),
        }
    }

    /// The lockout, to carry over to the next responder with the same clock.
    pub fn lockout(&self) -> Lockout {
        self.lockout
    }

    /// Continue with the lockout of an earlier responder.
    pub fn set_lockout(&mut self, lockout: Lockout) {
        self.lockout = lockout;
    }

    /// Replace the local values sent in `PairAccept` (name change, `disc_key` rotation).
    pub fn set_local(&mut self, local: LocalInfo) {
        self.local = local;
    }

    /// The next effect, in order.
    pub fn poll_output(&mut self) -> Option<ResponderOutput> {
        self.out.pop_front()
    }

    /// The open window's id, if any.
    pub fn window(&self) -> Option<u64> {
        self.window.as_ref().map(|w| w.id)
    }

    /// Connections the machine is tracking (at most `max_connections`).
    pub fn connections(&self) -> usize {
        self.conns.len()
    }

    /// The earliest time [`Responder::tick`] has something to do.
    pub fn next_deadline(&self) -> Option<u64> {
        let conns = self.conns.values().filter_map(|c| match c.state {
            State::AwaitRequest { deadline }
            | State::AwaitConfirm { deadline, .. }
            | State::AwaitComplete { deadline, .. } => Some(deadline),
            State::Storing { .. } => None,
        });
        let window = self
            .window
            .as_ref()
            .filter(|w| w.secret.is_some())
            .map(|w| w.expires_ms);
        conns.chain(window).min()
    }

    fn event(&mut self, e: ResponderEvent) {
        self.out.push_back(ResponderOutput::Event(e));
    }

    fn close(&mut self, conn: ConnId, how: PairClose, linger: bool) {
        self.out
            .push_back(ResponderOutput::Close { conn, how, linger });
    }

    fn uri(
        &self,
        secret: &PairingSecret,
        addrs: &[SocketAddr],
    ) -> Result<PairingUri, GenerateError> {
        let name = Some(self.local.name.as_str()).filter(|n| !n.is_empty());
        PairingUri::generate(self.local.pk, secret.clone(), addrs, name)
    }

    /// Open a window (explicit user action): a new secret, the URI for `addrs` (R's local-scope
    /// listening addresses, most likely first) and our name. Ends a window that is already open.
    pub fn open(&mut self, now_ms: u64, addrs: &[SocketAddr]) -> Result<OpenedWindow, OpenError> {
        let now = self.clock.at(now_ms);
        let secret = self.secrets.secret();
        let uri = self.uri(&secret, addrs)?;
        let (window, expires_at_ms) = self.start_window(now, Secret::Link(secret));
        Ok(OpenedWindow {
            window,
            uri: SecretUri::new(uri.to_uri()),
            expires_at_ms,
        })
    }

    /// Open a window for an 8-digit code (explicit user action). Ends a window that is already
    /// open. Fails while the lockout runs.
    pub fn open_code(&mut self, now_ms: u64) -> Result<OpenedCode, OpenError> {
        let now = self.clock.at(now_ms);
        if now < self.lockout.until_ms {
            return Err(OpenError::LockedOut {
                retry_in_ms: self.lockout.until_ms - now,
            });
        }
        let code = self.secrets.code();
        let (window, expires_at_ms) = self.start_window(now, Secret::Code(code.clone()));
        Ok(OpenedCode {
            window,
            code,
            expires_at_ms,
        })
    }

    fn start_window(&mut self, now: u64, secret: Secret) -> (u64, u64) {
        if self.window.is_some() {
            self.end_window(WindowEnd::Replaced);
        }
        let id = self.next_window;
        self.next_window += 1;
        let expires_ms = now.saturating_add(self.policy.secret_lifetime_ms);
        let code = matches!(secret, Secret::Code(_));
        self.window = Some(Window {
            id,
            secret: Some(secret),
            expires_ms,
            failures: 0,
            accepted: None,
        });
        tracing::debug!(window = id, "pairing window opened");
        self.event(ResponderEvent::WindowOpened {
            window: id,
            code,
            expires_at_ms: expires_ms,
        });
        (id, expires_ms)
    }

    /// The user closed the pairing UI.
    pub fn cancel(&mut self, now_ms: u64) {
        self.clock.at(now_ms);
        if self.window.is_some() {
            self.end_window(WindowEnd::Cancelled);
        }
    }

    /// End the current window: close its connections (except one being stored) and stop
    /// offering the ALPN.
    fn end_window(&mut self, reason: WindowEnd) {
        let Some(w) = self.window.take() else { return };
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for id in ids {
            let Some(c) = self.conns.get(&id) else {
                continue;
            };
            match c.state {
                State::Storing { .. } => continue,
                State::AwaitRequest { .. } | State::AwaitConfirm { .. } => {
                    self.conns.remove(&id);
                    self.close(id, PairClose::Failed, false);
                }
                State::AwaitComplete { .. } => {
                    self.conns.remove(&id);
                    if reason == WindowEnd::Cancelled {
                        self.out.push_back(ResponderOutput::Send {
                            conn: id,
                            msg: reject(PairRejectReason::Cancelled),
                        });
                        self.close(id, PairClose::Failed, true);
                    } else {
                        self.close(id, PairClose::Failed, false);
                    }
                    let failure = if reason == WindowEnd::Cancelled {
                        ResponderFailure::Cancelled
                    } else {
                        ResponderFailure::ConnectionLost
                    };
                    self.event(ResponderEvent::Failed {
                        conn: id,
                        reason: failure,
                    });
                }
            }
        }
        tracing::debug!(window = w.id, reason = ?reason, "pairing window closed");
        self.out
            .push_back(ResponderOutput::StopOffering { window: w.id });
        self.event(ResponderEvent::WindowClosed {
            window: w.id,
            reason,
        });
    }

    fn refuse(&mut self, conn: ConnId, reason: RefuseReason) {
        tracing::debug!(conn, reason = ?reason, "pairing connection refused");
        self.close(conn, PairClose::Failed, false);
        self.event(ResponderEvent::Refused { conn, reason });
    }

    fn take_source_token(&mut self, now: u64, key: SourceKey) -> bool {
        let p = self.policy;
        if !self.sources.contains_key(&key) {
            if self.sources.len() >= p.max_sources {
                self.sources.retain(|_, b| {
                    b.refill(now, &p);
                    !b.is_full(&p)
                });
            }
            if self.sources.len() >= p.max_sources {
                return false;
            }
            self.sources.insert(key, SourceBucket::full(&p, now));
        }
        self.sources
            .get_mut(&key)
            .is_some_and(|b| b.try_take(now, &p))
    }

    /// An authenticated `nibble-pair/1` connection: `peer` is the client key from TLS,
    /// `binding` its `E`, `remote` its source address and `dialable` whether the peer listens there. A `conn` id already in use is ignored.
    pub fn connection(
        &mut self,
        now_ms: u64,
        conn: ConnId,
        peer: PublicKey,
        binding: ChannelBinding,
        remote: SocketAddr,
        dialable: bool,
    ) {
        let now = self.clock.at(now_ms);
        if self.conns.contains_key(&conn) {
            return;
        }
        self.expire(now);
        let window = match &self.window {
            Some(w) if w.secret.is_some() && w.accepted.is_none() => w.id,
            Some(w) if w.accepted.is_some() => return self.refuse(conn, RefuseReason::Busy),
            _ => return self.refuse(conn, RefuseReason::NoWindow),
        };
        if peer == self.local.pk {
            return self.refuse(conn, RefuseReason::OwnKey);
        }
        let source = SourceKey::of(remote.ip());
        // One each, or a single device could hold all places without a break.
        if self.conns.len() >= self.policy.max_connections
            || self.conns.values().any(|c| c.source == source)
        {
            return self.refuse(conn, RefuseReason::TooManyConnections);
        }
        if !self.take_source_token(now, source) {
            return self.refuse(conn, RefuseReason::SourceRate);
        }
        tracing::debug!(conn, peer = %peer.device_id(), "pairing connection admitted");
        self.conns.insert(
            conn,
            Conn {
                window,
                peer,
                binding,
                source,
                dial: dialable.then_some(remote),
                state: State::AwaitRequest {
                    deadline: now.saturating_add(self.policy.step_timeout_ms),
                },
            },
        );
    }

    fn send_reject(&mut self, conn: ConnId, reason: PairRejectReason) {
        self.conns.remove(&conn);
        tracing::debug!(
            conn,
            reason = reason.as_str_name(),
            "pairing request rejected"
        );
        self.out.push_back(ResponderOutput::Send {
            conn,
            msg: reject(reason),
        });
        self.close(conn, PairClose::Failed, true);
        self.event(ResponderEvent::Rejected { conn, reason });
    }

    /// A frame received on `conn`.
    pub fn frame(&mut self, now_ms: u64, conn: ConnId, msg: PairEnvelope) {
        let now = self.clock.at(now_ms);
        // A request that arrives after the secret's lifetime never meets a live secret, even
        // if the caller has not ticked yet.
        self.expire(now);
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        match (&c.state, msg.body) {
            (State::AwaitRequest { .. }, Some(pair_envelope::Body::Req(req))) => {
                self.check_request(now, conn, &req);
            }
            (State::AwaitConfirm { .. }, Some(pair_envelope::Body::Confirm(m))) => {
                self.check_confirm(now, conn, &m);
            }
            (State::AwaitRequest { .. } | State::AwaitConfirm { .. }, _) => {
                self.send_reject(conn, PairRejectReason::BadRequest);
            }
            (State::AwaitComplete { .. }, Some(pair_envelope::Body::Done(done))) => {
                self.completed(conn, &done);
            }
            (State::AwaitComplete { .. }, body) => {
                let reason = if matches!(body, Some(pair_envelope::Body::Rej(_))) {
                    ResponderFailure::PeerRejected
                } else {
                    ResponderFailure::BadFrame
                };
                self.fail_accepted(conn, reason);
            }
            (State::Storing { .. }, _) => {}
        }
    }

    /// The accepted connection failed before it was stored.
    fn fail_accepted(&mut self, conn: ConnId, reason: ResponderFailure) {
        let Some(c) = self.conns.remove(&conn) else {
            return;
        };
        if reason != ResponderFailure::ConnectionLost {
            self.close(conn, PairClose::Failed, false);
        }
        tracing::debug!(conn, reason = ?reason, "pairing not completed");
        self.event(ResponderEvent::Failed { conn, reason });
        if self
            .window
            .as_ref()
            .is_some_and(|w| w.id == c.window && w.accepted == Some(conn))
        {
            self.end_window(WindowEnd::Incomplete);
        }
    }

    /// `PairComplete` on the accepted connection: only now may I be stored.
    fn completed(&mut self, conn: ConnId, done: &PairComplete) {
        let Some(c) = self.conns.get_mut(&conn) else {
            return;
        };
        let State::AwaitComplete { peer, .. } = &c.state else {
            return;
        };
        let peer = match peer {
            Some(p) => p.clone(),
            None if validate::code_complete(done).is_err() => {
                return self.fail_accepted(conn, ResponderFailure::BadFrame);
            }
            None => c.peer_info(&done.name, done.kind, &done.disc_key),
        };
        c.state = State::Storing { peer: peer.clone() };
        self.out.push_back(ResponderOutput::Store { conn, peer });
    }

    fn check_request(&mut self, now: u64, conn: ConnId, req: &PairRequest) {
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        let current = self.window.as_ref().filter(|w| w.id == c.window);
        let Some(w) = current else {
            // The connection outlived its window (cannot happen: windows close their
            // connections), so treat it like a closed window.
            self.conns.remove(&conn);
            return self.refuse(conn, RefuseReason::NoWindow);
        };
        if w.accepted.is_some() {
            // One request at a time: does not consume `s`, not a failure (02 §2.2).
            self.conns.remove(&conn);
            return self.refuse(conn, RefuseReason::Busy);
        }
        let Some(secret) = w.secret.as_ref() else {
            self.conns.remove(&conn);
            return self.refuse(conn, RefuseReason::NoWindow);
        };
        let secret = match secret {
            Secret::Link(s) => s,
            Secret::Code(code) => {
                if let Err(e) = validate::code_request(req) {
                    return self.send_reject(conn, e.reject_reason());
                }
                let Ok((ours, keys)) =
                    code_respond(code, &c.binding, &self.local.pk, &c.peer, &req.share)
                else {
                    // Not a group element, or the identity: it says nothing about the code.
                    return self.send_reject(conn, PairRejectReason::BadRequest);
                };
                let deadline = now.saturating_add(self.policy.step_timeout_ms);
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.state = State::AwaitConfirm { deadline, keys };
                }
                self.out.push_back(ResponderOutput::Send {
                    conn,
                    msg: share(&ours),
                });
                return;
            }
        };
        // Checks 1 and 2: version, then structure. Neither consumes `s` (decision 4).
        if let Err(e) = validate::pair_request(req) {
            return self.send_reject(conn, e.reject_reason());
        }
        // Check 3: mac_I in constant time, over the keys as authenticated by TLS.
        let t = PairingTranscript {
            secret,
            binding: &c.binding,
            pk_r: &self.local.pk,
            pk_i: &c.peer,
        };
        if !t.verify_mac_i(&req.mac) {
            return self.send_reject(conn, PairRejectReason::AuthFailed);
        }
        let mac_r = t.mac_r();
        let peer = c.peer_info(&req.name, req.kind, &req.disc_key);
        self.accepted(now, conn, mac_r.as_bytes(), Some(peer));
    }

    /// The initiator's one guess of the code.
    fn check_confirm(&mut self, now: u64, conn: ConnId, m: &PairConfirm) {
        if validate::pair_confirm(m).is_err() {
            return self.send_reject(conn, PairRejectReason::BadRequest);
        }
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        let State::AwaitConfirm { keys, .. } = &c.state else {
            return;
        };
        if keys.verify_mac_i(&m.mac) {
            let mac_r = keys.mac_r();
            self.accepted(now, conn, mac_r.as_bytes(), None);
        } else {
            // Counted in the same step, before the caller can send the answer.
            self.send_reject(conn, PairRejectReason::AuthFailed);
            self.wrong_code(now);
        }
    }

    /// `mac_I` verified: the secret is used up, and only this connection can go on.
    fn accepted(&mut self, now: u64, conn: ConnId, mac_r: &[u8], peer: Option<Box<PeerPaired>>) {
        let deadline = now.saturating_add(self.policy.step_timeout_ms);
        let Some(c) = self.conns.get_mut(&conn) else {
            return;
        };
        c.state = State::AwaitComplete { deadline, peer };
        let pk_i = c.peer;
        if let Some(w) = self.window.as_mut() {
            w.secret = None;
            w.accepted = Some(conn);
        }
        tracing::debug!(conn, peer = %pk_i.device_id(), "pairing request authenticated");
        self.out.push_back(ResponderOutput::Send {
            conn,
            msg: accept(mac_r, &self.local),
        });
        self.event(ResponderEvent::Authenticated { conn, peer: pk_i });
        self.refuse_waiting(RefuseReason::Busy);
    }

    /// Close the connections that have not proved anything: they were for a secret that is gone.
    fn refuse_waiting(&mut self, reason: RefuseReason) {
        let waiting: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| {
                matches!(
                    c.state,
                    State::AwaitRequest { .. } | State::AwaitConfirm { .. }
                )
            })
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            self.conns.remove(&id);
            self.refuse(id, reason);
        }
    }

    /// A failed attempt with a code (02 §2.2): the code is used up.
    fn wrong_code(&mut self, now: u64) {
        let Some(w) = self.window.as_mut() else {
            return;
        };
        w.failures += 1;
        if w.failures >= self.policy.max_failures {
            self.lockout.level = self.lockout.level.saturating_add(1);
            let shift = (self.lockout.level - 1).min(20);
            let wait = self
                .policy
                .lockout_base_ms
                .saturating_mul(1 << shift)
                .min(self.policy.lockout_max_ms);
            self.lockout.until_ms = now.saturating_add(wait);
            return self.end_window(WindowEnd::Failures);
        }
        let code = self.secrets.code();
        let window = w.id;
        let expires_at_ms = now.saturating_add(self.policy.secret_lifetime_ms);
        w.secret = Some(Secret::Code(code.clone()));
        w.expires_ms = expires_at_ms;
        self.refuse_waiting(RefuseReason::CodeReplaced);
        self.event(ResponderEvent::NewCode {
            window,
            code,
            expires_at_ms,
        });
    }

    /// The connection ended (peer closed, lost, or the driver gave up on it).
    pub fn closed(&mut self, now_ms: u64, conn: ConnId) {
        self.clock.at(now_ms);
        match self.conns.get(&conn).map(|c| &c.state) {
            None | Some(State::Storing { .. }) => {}
            Some(State::AwaitRequest { .. } | State::AwaitConfirm { .. }) => {
                self.conns.remove(&conn);
            }
            Some(State::AwaitComplete { .. }) => {
                self.fail_accepted(conn, ResponderFailure::ConnectionLost);
            }
        }
    }

    /// The result of a [`ResponderOutput::Store`].
    pub fn stored(&mut self, now_ms: u64, conn: ConnId, ok: bool) {
        self.clock.at(now_ms);
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        if !matches!(c.state, State::Storing { .. }) {
            return;
        }
        let Some(c) = self.conns.remove(&conn) else {
            return;
        };
        let State::Storing { peer } = c.state else {
            return;
        };
        let is_current = self
            .window
            .as_ref()
            .is_some_and(|w| w.id == c.window && w.accepted == Some(conn));
        if ok {
            self.lockout = Lockout::default();
            self.close(conn, PairClose::Paired, false);
            tracing::info!(conn, peer = %c.peer.device_id(), "paired");
            self.event(ResponderEvent::Paired {
                window: c.window,
                info: Box::new(PairedInfo::new(
                    *peer,
                    PairRole::Responder,
                    &self.local.pk,
                    true,
                )),
            });
            if is_current {
                self.end_window(WindowEnd::Paired);
            }
        } else {
            self.close(conn, PairClose::Failed, false);
            self.event(ResponderEvent::Failed {
                conn,
                reason: ResponderFailure::StoreFailed,
            });
            if is_current {
                self.end_window(WindowEnd::Incomplete);
            }
        }
    }

    /// End the window if its unused secret has expired (02 §2.2: 120 s, no renewal). Checked
    /// on every input that could use the secret, not only on [`Responder::tick`], so the
    /// lifetime does not depend on when the caller's timer fires.
    fn expire(&mut self, now: u64) {
        if self
            .window
            .as_ref()
            .is_some_and(|w| w.secret.is_some() && now >= w.expires_ms)
        {
            self.end_window(WindowEnd::Expired);
        }
    }

    /// Advance time: step deadlines and secret expiry.
    pub fn tick(&mut self, now_ms: u64) {
        let now = self.clock.at(now_ms);
        let due: Vec<(ConnId, bool)> = self
            .conns
            .iter()
            .filter_map(|(id, c)| match c.state {
                State::AwaitRequest { deadline } | State::AwaitConfirm { deadline, .. }
                    if now >= deadline =>
                {
                    Some((*id, false))
                }
                State::AwaitComplete { deadline, .. } if now >= deadline => Some((*id, true)),
                _ => None,
            })
            .collect();
        for (id, accepted) in due {
            if accepted {
                self.fail_accepted(id, ResponderFailure::Timeout);
            } else {
                self.conns.remove(&id);
                self.close(id, PairClose::Failed, false);
                self.event(ResponderEvent::Rejected {
                    conn: id,
                    reason: PairRejectReason::Unspecified,
                });
            }
        }
        self.expire(now);
        let p = self.policy;
        self.sources.retain(|_, b| {
            b.refill(now, &p);
            !b.is_full(&p)
        });
    }
}
