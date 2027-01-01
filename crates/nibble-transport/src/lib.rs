// SPDX-License-Identifier: GPL-3.0-or-later
//! QUIC endpoint and connection manager: dial/accept/dedup, stream kinds, keepalive and backoff.
//!
//! Normative text: docs/protocol/03 (transport and streams), 07 (limits, codes), 08 §8.1–8.3
//! (ALPN, capabilities), 02 §2.2–2.4 (the pairing connection, not the state machine).
//!
//! # Structure
//!
//! Pure, deterministic parts (time and randomness are inputs, exhaustively tested):
//! - [`dial`]: the dial rule and deduplication of 03 §3.4 ([`dial::PeerLink`]).
//! - [`preauth`]: pre-authentication admission (07 §7.1, §7.3).
//! - [`caps`]: the effective capability set (08 §8.3).
//! - [`rate`], [`logsafe`], [`codes`]: limiters, log escaping, close and reset codes.
//!
//! I/O parts on quinn + tokio:
//! - [`socket`]: one UDP socket per install, bind hook, per-install port with ephemeral fallback,
//!   a receive filter that drops non-local-scope sources before quinn answers anything.
//! - [`tcp`]: the same QUIC packets inside TCP connections, for networks that block UDP (03 §3.9).
//! - [`Transport`] (module `manager`): the endpoint (it listens and dials on that socket), the
//!   accept path (pre-auth, 10 s handshake deadline, ALPN authorization of 03 §3.3), dials driven
//!   by [`dial::PeerLink`], and the handle for the layer above.
//! - `session`: one `nibble/1` connection: control stream, `Hello` and capabilities, `Ping`
//!   keep-alive, `Error` limits, close codes, `CLIP_PAYLOAD` pull streams.
//! - [`pairing`]: `nibble-pair/1` connections for the pairing state machine.
//!
//! # API for the layer above (nibble-core)
//!
//! [`Transport::start`] binds and returns the handle and a channel of [`TransportEvent`]s:
//! - Peers: [`Transport::set_peer`] (with the capabilities to advertise to it after grants),
//!   [`Transport::set_addresses`] (local-scope candidates from discovery, cache, URI, manual
//!   entry), [`Transport::remove_peer`], [`Transport::unpair`]. Trust lives in the pin set
//!   ([`nibble_crypto::SharedPins`]) that core owns: the transport only reads it, on every
//!   handshake. Dialing follows the dial rule by itself.
//! - Sessions: [`TransportEvent::SessionUp`] (peer ID from the TLS key, effective minor and
//!   capabilities, the peer's `Hello`), [`TransportEvent::Message`] for clipboard, peer-management
//!   and unrelated `Error` envelopes (the transport handles `Hello`, `CapabilityUpdate`, `Ping`,
//!   `Pong`), [`TransportEvent::SessionDown`] with a [`SessionEnd`] (`PeerClosed(UNPAIRED)` means
//!   the peer removed us; [`Transport::remove_peer`] / [`Transport::unpair`] report
//!   `LocalClosed(code)` at once). Send with [`Transport::send`] (returns the `msg_id`). When both
//!   sides dial at once, a session on the higher ID's connection can come up and then be replaced
//!   by the lower ID's (`SessionDown{Replaced}` or `PeerClosed(DUPLICATE_CONNECTION)`, then a new
//!   `SessionUp`); core must treat each `SessionUp` as a fresh session.
//! - Pulls (03 §3.7): the receiver calls [`Transport::pull`] with the `ClipRequest` and the
//!   offered size and hash; the result is a [`TransportEvent::PullFinished`] with
//!   [`PullResult::Ok`] (hash verified), [`PullResult::Unavailable`] (stream short, reset, stalled
//!   30 s, size mismatch, `Error` referencing the request) or [`PullResult::Invalid`] (hash or
//!   UTF-8 mismatch). At most 4 outstanding, `transfer_id` strictly increasing. The origin gets
//!   the `ClipRequest` as a message (requests beyond 4 outstanding or with a non-increasing
//!   `transfer_id` are answered `Error{BAD_REQUEST}` by the transport) and answers with
//!   [`Transport::serve_pull`] or an `Error{NOT_AVAILABLE}` referencing it; each `(id, mime)` is
//!   served at most 3 times per session.
//! - Files (11): the receiver calls [`Transport::pull_file`] and gets [`FileItem`]s from a channel; dropping
//!   its end cancels the transfer. The sender gets the `FileRequest` as a message and answers with
//!   [`Transport::serve_file`] or an `Error{NOT_AVAILABLE}`. One transfer per direction: a new one replaces
//!   the one before. The bytes only pass through here, and the hash is the layer above's.
//! - Shared folders (11 §11.9): [`Transport::list_shared`] and [`Transport::read_shared`] ask;
//!   [`TransportEvent::FsRequest`] brings a request whose [`FsCall`] is answered or, dropped, refused.
//! - Network: [`Transport::network_changed`], [`Transport::rebind`] (Android: the Wi-Fi address
//!   changed), [`Transport::set_keep_alive`], [`Transport::set_extra_local_prefixes`].
//!
//! # API for pairing
//!
//! - R: [`Transport::open_pairing_window`] → [`PairingWindow`]; [`PairingWindow::accept`] yields
//!   authorized [`PairingConn`]s (≤ 2 at once). Dropping the window stops offering the ALPN.
//! - I: [`Transport::dial_pairing`]`(pk_R, addrs)` → [`PairingConn`].
//! - [`PairingConn`]: [`PairingConn::peer_key`] (TLS-authenticated), [`PairingConn::remote_address`],
//!   [`PairingConn::channel_binding`] (`E`), [`PairingConn::send`] / [`PairingConn::recv`] of
//!   `PairEnvelope` frames (4096-byte cap, `PAIRING_FAILED` on violations), [`PairingConn::close`]
//!   with `PAIRED` / `PAIRING_FAILED`.
//!
//! # Logging
//!
//! Device IDs, connection ids, codes, sizes and addresses only. Never clipboard data, content
//! hashes, exporter values or secrets (07 §7.6). Peer-supplied text is escaped and truncated
//! ([`logsafe`]) and received `Error`s are logged at most once per second per connection.
#![forbid(unsafe_code)]

pub mod caps;
mod closing;
pub mod codes;
pub mod config;
pub mod dial;
pub mod event;
pub mod fs;
pub mod logsafe;
mod manager;
pub mod pairing;
pub mod preauth;
pub mod rate;
pub mod scope;
mod session;
pub mod socket;
pub mod stream_rx;
pub mod tcp;

pub use caps::EffectiveCaps;
pub use codes::{CloseCode, StreamCode};
pub use config::{
    BindAddr, BindConfig, BindHook, DatagramFilter, LocalInfo, Timeouts, TransportConfig,
    default_caps, random_install_port,
};
pub use dial::Via;
pub use event::{
    FileItem, PeerHello, PinFailure, PingError, PullError, PullFailure, PullResult, SendError,
    ServeError, SessionEnd, SessionInfo, TransportEvent,
};
pub use fs::{ENTRIES_PER_REPLY, FsAnswer, FsCall, FsError, FsList};
pub use manager::{StartError, StatsSnapshot, Transport};
pub use pairing::{PairClose, PairDialError, PairIoError, PairRole, PairingConn, PairingWindow};
pub use session::{MAX_OUTSTANDING_REQUESTS, MAX_SERVES, PullExpect};
pub use socket::Bound;
pub use socket2;
