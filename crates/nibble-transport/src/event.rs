// SPDX-License-Identifier: GPL-3.0-or-later
//! What the transport reports to the layer above (nibble-core), and its error types.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use nibble_crypto::{DeviceId, PublicKey};
use nibble_proto::limits::FILE_HASH_BYTES;
use nibble_proto::v1::{Capability, FsRequest, envelope};
use nibble_proto::validate::EffectiveLimits;

use crate::caps::EffectiveCaps;
use crate::codes::{CloseCode, StreamCode};
use crate::dial::Via;
use crate::fs::FsCall;

/// The peer's `Hello`, as received (names truncated to 64 bytes at a character boundary,
/// 04 §4.3; still untrusted: sanitise before display).
#[derive(Debug, Clone, PartialEq)]
pub struct PeerHello {
    /// `proto_minor`.
    pub proto_minor: u32,
    /// `app_version`, truncated.
    pub app_version: String,
    /// `display_name`, truncated.
    pub display_name: String,
    /// `kind` as received (unknown values are shown as "device").
    pub kind: i32,
    /// The peer's receive limits, defaults and clamping applied.
    pub limits: EffectiveLimits,
    /// The peer's advertised capabilities.
    pub caps: Vec<Capability>,
}

/// A session that came up.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    /// The peer, from the TLS-authenticated key (never from a message field).
    pub peer: DeviceId,
    /// The peer's TLS-authenticated key.
    pub peer_key: PublicKey,
    /// The peer's address on this connection. A valid address to dial it on (03 §3.1), except on a
    /// TCP connection that the peer dialed ([`SessionInfo::dialable`]).
    pub remote: SocketAddr,
    /// Over UDP or TCP.
    pub via: Via,
    /// We dialed this connection.
    pub we_dialed: bool,
    /// The effective minor version (03 §3.5).
    pub effective_minor: u32,
    /// The effective capability set (08 §8.3).
    pub caps: EffectiveCaps,
    /// What we advertised to this peer.
    pub local_caps: Vec<Capability>,
    /// The peer's `Hello`.
    pub hello: PeerHello,
}

impl SessionInfo {
    /// Can the peer be dialed at `remote`? A device dials UDP from its listening socket, but a TCP
    /// connection it dialed comes from a port nobody listens on (03 §3.9).
    pub fn dialable(&self) -> bool {
        self.we_dialed || self.via == Via::Udp
    }
}

/// Why a session (or connection) ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// Deduplication replaced it by another connection with the same peer (03 §3.4).
    Replaced,
    /// The peer closed the connection with this code. `UNPAIRED` on an established session
    /// means the peer removed us (02 §2.5).
    PeerClosed(CloseCode),
    /// We closed it with this code.
    LocalClosed(CloseCode),
    /// The peer ended the control stream; we closed with `NO_ERROR` (03 §3.7).
    ControlStreamEnded,
    /// The idle timeout expired.
    TimedOut,
    /// The peer rejected our key at the end of the handshake (TLS `bad_certificate` right after
    /// connect, ADR 0002): we are not (or no longer) paired with it.
    PinRejected,
    /// A transport error or reset.
    Error,
}

/// Why a pull failed (03 §3.7). Map to `ClipAck`: [`PullResult::Invalid`] → `INVALID`,
/// everything in [`PullFailure`] → `UNAVAILABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullFailure {
    /// The origin answered `Error` (e.g. `NOT_AVAILABLE`) referencing the request.
    PeerError(i32),
    /// No progress for the stall timeout (no stream, or no bytes).
    Stalled,
    /// The stream ended before `size` bytes.
    Short,
    /// The header announced a different size: bigger (`TOO_LARGE`) or smaller.
    SizeMismatch,
    /// More bytes than announced followed.
    TooLong,
    /// The sender reset the stream with this code (e.g. `NOT_AVAILABLE`).
    Reset(StreamCode),
    /// The session ended.
    SessionEnded,
}

/// The outcome of a pull.
#[derive(Clone, PartialEq, Eq)]
pub enum PullResult {
    /// The bytes, hash verified.
    Ok(Vec<u8>),
    /// The transfer failed (`ClipAck{UNAVAILABLE}`).
    Unavailable(PullFailure),
    /// The bytes do not match the content hash or are not valid for the MIME type
    /// (`ClipAck{INVALID}`).
    Invalid,
}

impl fmt::Debug for PullResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PullResult::Ok(d) => write!(f, "Ok(<{} bytes>)", d.len()),
            PullResult::Unavailable(r) => write!(f, "Unavailable({r:?})"),
            PullResult::Invalid => f.write_str("Invalid"),
        }
    }
}

/// A piece of a `FILE` stream (11 §11.5), on its way to or from the layer above. The last one of
/// a transfer is `End` or `Failed`.
#[derive(Clone, PartialEq, Eq)]
pub enum FileItem {
    /// The next bytes of the file.
    Data(Bytes),
    /// All bytes were there, and this is the sender's hash of the whole file. The transport does
    /// not check it.
    End([u8; FILE_HASH_BYTES]),
    /// The transfer failed. When serving: the file is not available after all.
    Failed(PullFailure),
}

impl fmt::Debug for FileItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileItem::Data(d) => write!(f, "Data(<{} bytes>)", d.len()),
            FileItem::End(_) => f.write_str("End(..)"),
            FileItem::Failed(e) => write!(f, "Failed({e:?})"),
        }
    }
}

/// A TLS pin failure, logged with device ID or "unknown key" and the address only (07 §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinFailure {
    /// An inbound client's key is not acceptable (not pinned, our own key, or invalid).
    UnknownClient,
    /// The server we dialed presented another key than the peer's pin.
    WrongServerKey,
    /// The server rejected our client key (it does not have us pinned).
    RejectedByPeer,
}

/// Events, in order.
#[derive(Debug, Clone)]
pub enum TransportEvent {
    /// A session is up. Envelopes for it follow as [`TransportEvent::Message`].
    SessionUp(Box<SessionInfo>),
    /// The session with `peer` ended. Pending pulls get [`PullFailure::SessionEnded`] first.
    SessionDown {
        /// The peer.
        peer: DeviceId,
        /// Why.
        reason: SessionEnd,
    },
    /// An envelope from the peer for the layer above: clipboard messages, `Unpair`,
    /// `DiscoveryKeyUpdate`, `DeviceInfoUpdate`, and `Error`s that do not belong to a pull.
    /// `Hello`, `CapabilityUpdate`, `Ping` and `Pong` are handled by the transport.
    Message {
        /// The peer.
        peer: DeviceId,
        /// `Envelope.msg_id`, for `Error.ref_msg_id`.
        msg_id: u64,
        /// The body.
        body: envelope::Body,
    },
    /// The effective capability set changed (`CapabilityUpdate` from either side).
    CapsChanged {
        /// The peer.
        peer: DeviceId,
        /// The new effective set.
        caps: EffectiveCaps,
        /// The peer's advertised list.
        peer_caps: Vec<Capability>,
        /// Our advertised list.
        local_caps: Vec<Capability>,
    },
    /// The peer wants to look into a shared folder (11 §11.9), and `file.browse` lets it. The request
    /// is not checked yet.
    FsRequest {
        /// The peer.
        peer: DeviceId,
        /// What it asks for.
        request: FsRequest,
        /// Take it and answer; dropped, the request is refused.
        call: FsCall,
    },
    /// A pull started with [`crate::Transport::pull`] ended.
    PullFinished {
        /// The origin.
        peer: DeviceId,
        /// The request's `transfer_id`.
        transfer_id: u64,
        /// The outcome.
        result: PullResult,
    },
    /// A handshake failed on a pin check. Trust is never changed by this (02 §2.6).
    PinFailure {
        /// The peer, if known (our dial), else `None` (an unknown client).
        peer: Option<DeviceId>,
        /// The remote address.
        remote: SocketAddr,
        /// What failed.
        kind: PinFailure,
    },
}

/// Sending an envelope failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// No session with that peer.
    #[error("no session with the peer")]
    NoSession,
    /// `Hello`, `CapabilityUpdate`, `Ping` and `Pong` are sent by the transport itself.
    #[error("this message is sent by the transport")]
    Reserved,
    /// More than 10 `Error`s per second on this connection: dropped (04 §4.1).
    #[error("error rate limit; dropped")]
    RateLimited,
    /// The encoded envelope exceeds 64 KiB.
    #[error("envelope too large")]
    TooLarge,
    /// The connection is closing.
    #[error("connection closed")]
    Closed,
}

/// Starting a pull failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PullError {
    /// No session with that peer.
    #[error("no session with the peer")]
    NoSession,
    /// `clip.pull` (or `file.push`) is not effective on this session.
    #[error("not negotiated")]
    NotNegotiated,
    /// 4 pulls are outstanding already (04 §4.4).
    #[error("too many outstanding pulls")]
    TooMany,
    /// `transfer_id` not greater than the previous one on this connection (04 §4.4).
    #[error("transfer id not increasing")]
    TransferId,
    /// The request does not fit in its frame.
    #[error("request too large")]
    TooLarge,
    /// The connection is closing.
    #[error("connection closed")]
    Closed,
}

/// Serving a pull failed. In the `Refused` cases the transport has answered the request with
/// `Error{NOT_AVAILABLE}` itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ServeError {
    /// No session with that peer.
    #[error("no session with the peer")]
    NoSession,
    /// No outstanding request with this `transfer_id`.
    #[error("no such request")]
    UnknownRequest,
    /// This `(id, mime)` was served 3 times on this session already (SR1-20); refused.
    #[error("served too often; refused")]
    Refused,
    /// The connection is closing.
    #[error("connection closed")]
    Closed,
}

/// A `Ping` got no `Pong`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PingError {
    /// No session with that peer.
    #[error("no session with the peer")]
    NoSession,
    /// No answer in time.
    #[error("no pong")]
    Timeout,
    /// The connection is closing.
    #[error("connection closed")]
    Closed,
}

/// A round trip measured with `Ping`/`Pong`.
pub type Rtt = Duration;
