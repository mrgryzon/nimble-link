// SPDX-License-Identifier: GPL-3.0-or-later
//! `nibble-pair/1` plumbing (docs/protocol/02 §2.2–2.4, 03 §3.6): the connection and stream that
//! the pairing state machine runs on. The state machine itself is not here.
//!
//! - **Responder (R):** [`crate::Transport::open_pairing_window`] makes the endpoint offer
//!   `nibble-pair/1` (and `nibble/1`) until the [`PairingWindow`] is dropped or closed. Every
//!   accepted pairing connection is authorized with `ServerAuth::authorize` right after the
//!   handshake; at most `max_pairing_connections` (2) exist at once, more are closed with
//!   `PAIRING_FAILED` before any stream is accepted. [`PairingWindow::accept`] yields them.
//! - **Initiator (I):** [`crate::Transport::dial_pairing`] dials `pk_R` at the URI addresses
//!   (local scope only, staggered by 250 ms, first handshake wins, the others are closed with
//!   `NO_ERROR`) and returns the connection. [`crate::Transport::dial_pairing_code`] is the same
//!   without a known key, for pairing with a code (02 §2.7).
//!
//! On both sides a [`PairingConn`] carries the TLS-authenticated peer key, the remote address and
//! the channel binding (exporter values `E` and `E2`, 02 §2.3 and §2.7), and reads and writes [`PairEnvelope`] frames on
//! the one bidirectional stream (I opens it with its first [`PairingConn::send`], R accepts it
//! with its first [`PairingConn::recv`]). Frames are capped at 4096 bytes; a framing or decode
//! error closes the connection with `PAIRING_FAILED`. Transport limits stay at the handshake
//! values (bidi 1, uni 0, 128 KiB), so the peer cannot open any other stream. Per-step timeouts
//! (10 s) are the state machine's.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::BytesMut;
use nibble_crypto::{ChannelBinding, DeviceId, PublicKey};
use nibble_proto::message::WireMessage;
use nibble_proto::v1::PairEnvelope;
use nibble_proto::{FrameError, PairReader, ReadError};
use quinn::{Connection, ConnectionError, RecvStream, SendStream};
use tokio::sync::mpsc;

use crate::codes::CloseCode;
use crate::dial::Via;
use crate::tcp::{Carrier, real_addr};

/// Which side of pairing this connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairRole {
    /// R: the QUIC server, showing the QR code or link.
    Responder,
    /// I: the QUIC client, which scanned or pasted it.
    Initiator,
}

/// How a pairing connection is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairClose {
    /// `PAIRED` (0x10), sent by R after `PairComplete`.
    Paired,
    /// `PAIRING_FAILED` (0x11).
    Failed,
    /// `NO_ERROR`.
    NoError,
}

impl PairClose {
    fn code(self) -> CloseCode {
        match self {
            PairClose::Paired => CloseCode::Paired,
            PairClose::Failed => CloseCode::PairingFailed,
            PairClose::NoError => CloseCode::NoError,
        }
    }
}

/// Reading or writing the pairing stream failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairIoError {
    /// A frame over 4096 bytes, a truncated frame, or a body that is not a `PairEnvelope`. The
    /// connection has been closed with `PAIRING_FAILED`.
    #[error("malformed pairing frame; closed with PAIRING_FAILED")]
    Malformed,
    /// The peer finished the stream at a frame boundary.
    #[error("pairing stream ended")]
    Ended,
    /// R cannot send before I opened the stream.
    #[error("no pairing stream yet")]
    NoStream,
    /// The connection is closed; the peer's close code if it sent one.
    #[error("connection closed")]
    Closed(Option<CloseCode>),
}

fn closed(e: &ConnectionError) -> PairIoError {
    match e {
        ConnectionError::ApplicationClosed(c) => {
            PairIoError::Closed(Some(CloseCode::from_u64(c.error_code.into_inner())))
        }
        _ => PairIoError::Closed(None),
    }
}

/// Counts live pairing connections (≤ 2 at once, 02 §2.2).
#[derive(Debug)]
pub(crate) struct PairSlot(Arc<AtomicUsize>);

impl PairSlot {
    /// Take a slot if fewer than `max` are taken.
    pub(crate) fn try_take(count: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(count.clone()))
    }
}

impl Drop for PairSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// An authenticated `nibble-pair/1` connection.
pub struct PairingConn {
    conn: Connection,
    peer: PublicKey,
    binding: ChannelBinding,
    role: PairRole,
    stream: Option<(SendStream, RecvStream)>,
    reader: PairReader,
    pending: BytesMut,
    _slot: Option<PairSlot>,
    /// Set on a TCP connection (03 §3.9), which ends with this.
    carrier: Option<Carrier>,
}

impl fmt::Debug for PairingConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingConn")
            .field("peer", &self.peer.device_id())
            .field("remote", &self.remote_address())
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl PairingConn {
    /// Wrap a finished handshake. Computes `E`.
    pub(crate) fn new(
        conn: Connection,
        peer: PublicKey,
        role: PairRole,
        slot: Option<PairSlot>,
        carrier: Option<Carrier>,
    ) -> Result<Self, PairIoError> {
        let binding = ChannelBinding::export_with(|out, label, ctx| {
            conn.export_keying_material(out, label, ctx)
        })
        .map_err(|_| PairIoError::Closed(None))?;
        Ok(Self {
            conn,
            peer,
            binding,
            role,
            stream: None,
            reader: PairReader::new(),
            pending: BytesMut::new(),
            _slot: slot,
            carrier,
        })
    }

    /// The peer's key as authenticated by TLS on this connection (`pk_I` for R, `pk_R` for I).
    pub fn peer_key(&self) -> &PublicKey {
        &self.peer
    }

    /// The peer's device ID (from the TLS key).
    pub fn peer_id(&self) -> DeviceId {
        self.peer.device_id()
    }

    /// The peer's address. For R this is the address to store for I (02 §2.4), unless I came over
    /// TCP: then nobody listens on its port (03 §3.9).
    pub fn remote_address(&self) -> SocketAddr {
        real_addr(self.conn.remote_address())
    }

    /// Over UDP or TCP.
    pub fn via(&self) -> Via {
        if self.carrier.is_some() {
            Via::Tcp
        } else {
            Via::Udp
        }
    }

    /// The channel binding `E` of this connection (02 §2.3). Never log it.
    pub fn channel_binding(&self) -> &ChannelBinding {
        &self.binding
    }

    /// Our role.
    pub fn role(&self) -> PairRole {
        self.role
    }

    async fn stream(&mut self) -> Result<&mut (SendStream, RecvStream), PairIoError> {
        if self.stream.is_none() {
            let s = match self.role {
                PairRole::Initiator => self.conn.open_bi().await.map_err(|e| closed(&e))?,
                PairRole::Responder => self.conn.accept_bi().await.map_err(|e| closed(&e))?,
            };
            self.stream = Some(s);
        }
        Ok(self.stream.as_mut().expect("set"))
    }

    /// Send one `PairEnvelope` frame. I opens the stream with its first send.
    pub async fn send(&mut self, msg: &PairEnvelope) -> Result<(), PairIoError> {
        if self.role == PairRole::Responder && self.stream.is_none() {
            return Err(PairIoError::NoStream);
        }
        let mut buf = BytesMut::new();
        msg.encode_frame(&mut buf)
            .map_err(|_| PairIoError::Malformed)?;
        let (send, _) = self.stream().await?;
        send.write_all(&buf).await.map_err(|e| match e {
            quinn::WriteError::ConnectionLost(e) => closed(&e),
            _ => PairIoError::Ended,
        })
    }

    /// Receive the next `PairEnvelope`. R accepts the stream with its first receive. Bound it
    /// with the per-step timeout of 02 §2.4.
    pub async fn recv(&mut self) -> Result<PairEnvelope, PairIoError> {
        loop {
            match self.reader.read_buf(&mut self.pending) {
                Ok(Some(msg)) => return Ok(msg),
                Ok(None) => {}
                Err(e) => return Err(self.fail(&e)),
            }
            let mut buf = [0u8; 4096];
            let (_, recv) = self.stream().await?;
            match recv.read(&mut buf).await {
                Ok(Some(n)) => self.pending.extend_from_slice(&buf[..n]),
                Ok(None) => {
                    return match self.reader.finish() {
                        Ok(()) => Err(PairIoError::Ended),
                        Err(e) => Err(self.fail(&e)),
                    };
                }
                Err(quinn::ReadError::ConnectionLost(e)) => return Err(closed(&e)),
                Err(_) => {
                    let e = ReadError::Frame(FrameError::Truncated);
                    return Err(self.fail(&e));
                }
            }
        }
    }

    fn fail(&self, e: &ReadError) -> PairIoError {
        tracing::debug!(peer = %self.peer.device_id(), error = e.kind(), "bad pairing frame");
        self.close(PairClose::Failed);
        PairIoError::Malformed
    }

    /// Close the connection.
    pub fn close(&self, how: PairClose) {
        let code = how.code();
        self.conn.close(code.varint(), code.reason());
    }

    /// Wait until the connection is closed; the peer's close code if it sent one.
    pub async fn closed(&self) -> Option<CloseCode> {
        match self.conn.closed().await {
            ConnectionError::ApplicationClosed(c) => {
                Some(CloseCode::from_u64(c.error_code.into_inner()))
            }
            _ => None,
        }
    }
}

/// An open pairing window. Dropping it (or [`close`](Self::close)) stops offering
/// `nibble-pair/1`. Opening a new window ends the previous one.
pub struct PairingWindow {
    pub(crate) rx: mpsc::Receiver<PairingConn>,
    pub(crate) guard: WindowGuard,
}

impl fmt::Debug for PairingWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingWindow")
            .field("id", &self.guard.id)
            .finish()
    }
}

impl PairingWindow {
    /// The next authenticated pairing connection; `None` once the window was replaced or the
    /// transport stopped.
    pub async fn accept(&mut self) -> Option<PairingConn> {
        self.rx.recv().await
    }

    /// Close the window.
    pub fn close(self) {}
}

/// Restores the session-only server config when dropped.
pub(crate) struct WindowGuard {
    pub(crate) id: u64,
    pub(crate) on_drop: Option<Box<dyn FnOnce(u64) + Send + Sync>>,
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f(self.id);
        }
    }
}

/// Dialing for pairing failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PairDialError {
    /// None of the addresses is local scope (03 §3.1); nothing was dialed.
    #[error("no local-scope address to dial")]
    NoLocalAddress,
    /// The key is our own.
    #[error("cannot pair with our own key")]
    OwnKey,
    /// The server presented another key than `pk_R`.
    #[error("the responder's key is not the one in the pairing link")]
    WrongKey,
    /// No handshake completed (no window open, unreachable, timeout).
    #[error("no pairing handshake completed")]
    Failed,
}
