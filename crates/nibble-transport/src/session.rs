// SPDX-License-Identifier: GPL-3.0-or-later
//! One authenticated `nibble/1` connection: control stream, `Hello` exchange, keep-alive,
//! rate limits, close codes, and the streams of 03 §3.7 (`CLIP_PAYLOAD` pulls).
//!
//! The task runs from handshake completion until the connection ends. It never decides about
//! deduplication: the manager tells a dialer which attempt sends `Hello`
//! ([`ConnCmd::StartSession`]) and closes losers ([`ConnCmd::Close`]).
//!
//! Nothing here logs clipboard data or content hashes (07 §7.6); peer-supplied text is logged
//! escaped and rate-limited.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use nibble_crypto::{ContentHash, PublicKey};
use nibble_proto::limits::MAX_ERROR_DETAIL_BYTES;
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{
    Capability, CapabilityUpdate, ClipRequest, Envelope, ErrorCode, FileRequest, FsRequest, Hello,
    Ping, Pong, StreamHeader, StreamKind, envelope,
};
use nibble_proto::validate::{EffectiveLimits, truncate_utf8};
use nibble_proto::{ControlReader, FrameError, ReadError};
use quinn::{Connection, ConnectionError, RecvStream, SendStream, VarInt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

use crate::caps::EffectiveCaps;
use crate::codes::{CloseCode, StreamCode, TLS_BAD_CERTIFICATE};
use crate::config::{Timeouts, session_params};
use crate::dial::{ConnId, Rng, SplitMix, Via};
use crate::event::{
    FileItem, PeerHello, PingError, PullError, PullFailure, PullResult, Rtt, SendError, ServeError,
    SessionEnd, SessionInfo,
};
use crate::fs::{self, BadRequest, FsCall};
use crate::logsafe::Escaped;
use crate::manager::Internal;
use crate::rate::{FloodDetector, Interval, TokenBucket};
use crate::stream_rx::{
    Admit, FileRx, FileSlot, HeaderRx, HeaderStep, PayloadRx, PullSlot, StreamContext, admit,
};
use crate::tcp::{Carrier, real_addr};

/// Outstanding pulls per peer (04 §4.4).
pub const MAX_OUTSTANDING_REQUESTS: usize = 4;
/// Each `(id, mime)` is served at most this often per session (04 §4.4, SR1-20).
pub const MAX_SERVES: u8 = 3;
/// A payload above this (only an image can be) is served one at a time per connection: the
/// next one resets the one before, so a slow reader cannot keep several alive (07 §7.1).
pub const LARGE_SERVE_BYTES: usize = 1 << 20;
/// Payloads are written in pieces of this size; each must get through within the stall timeout.
pub(crate) const SERVE_CHUNK: usize = 64 << 10;
/// Control stream priority (03 §3.7: control > clip payload).
const PRIO_CONTROL: i32 = 10;
const PRIO_PAYLOAD: i32 = 0;
pub(crate) const PRIO_LIST: i32 = -5;
pub(crate) const PRIO_FILE: i32 = -10;
/// Before the first byte of a resumed file its sender reads the part we have again, for the hash: we
/// wait one second longer for this many bytes (11 §11.5).
pub(crate) const REHASH_PER_SEC: u64 = 32 << 20;
/// A `Ping` we sent is forgotten after this.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

/// What the manager asks a connection to do.
#[derive(Debug)]
pub(crate) enum ConnCmd {
    /// Dialer, winner of its round: open the control stream and send `Hello`.
    StartSession,
    /// Send an envelope; replies with its `msg_id`.
    Send {
        body: envelope::Body,
        reply: oneshot::Sender<Result<u64, SendError>>,
    },
    /// Start a pull.
    Pull {
        request: ClipRequest,
        expect: PullExpect,
        reply: oneshot::Sender<Result<(), PullError>>,
    },
    /// Abandon a pull (no result event follows).
    CancelPull { transfer_id: u64 },
    /// Serve the request `transfer_id` with `data`.
    Serve {
        transfer_id: u64,
        data: Bytes,
        reply: oneshot::Sender<Result<(), ServeError>>,
    },
    /// Ask for a file. Replaces the file pull before it.
    PullFile {
        request: FileRequest,
        size: u64,
        items: mpsc::Sender<FileItem>,
        reply: oneshot::Sender<Result<(), PullError>>,
    },
    /// Answer the file request `transfer_id`.
    ServeFile {
        transfer_id: u64,
        size: u64,
        items: mpsc::Receiver<FileItem>,
        reply: oneshot::Sender<Result<(), ServeError>>,
    },
    /// The connection for a request to the peer's shared folders, and the stall timeout.
    Shared {
        reply: oneshot::Sender<Result<(Connection, Duration), PullError>>,
    },
    /// Measure the RTT.
    Ping {
        reply: oneshot::Sender<Result<Rtt, PingError>>,
    },
    /// Our advertised capabilities for this peer changed: send `CapabilityUpdate`.
    UpdateCaps(Vec<Capability>),
    /// Ping until something arrives; close the connection as timed out if nothing does.
    Probe,
    /// New keep-alive interval.
    SetKeepAlive(Duration),
    /// Close the connection.
    Close(CloseCode),
    /// Send `Unpair`, wait for its acknowledgement (bounded), close with `UNPAIRED` (02 §2.5).
    Unpair { done: oneshot::Sender<()> },
}

/// What a pull must deliver (from the offer's selected rep).
#[derive(Clone, PartialEq, Eq)]
pub struct PullExpect {
    /// The rep's MIME type (canonical).
    pub mime: String,
    /// `ClipRep.size`.
    pub size: u64,
    /// `ClipRep.hash`.
    pub hash: ContentHash,
}

impl std::fmt::Debug for PullExpect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullExpect")
            .field("mime", &self.mime)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// What a connection reports to the manager.
#[derive(Debug)]
pub(crate) enum ConnEvent {
    /// The peer's `Hello` arrived (and ours was sent): the connection is established.
    HelloReceived(Box<SessionInfo>),
    /// An envelope for the layer above.
    Message { msg_id: u64, body: envelope::Body },
    /// The effective capability set changed.
    CapsChanged {
        caps: EffectiveCaps,
        peer_caps: Vec<Capability>,
        local_caps: Vec<Capability>,
    },
    /// A pull ended.
    PullFinished {
        transfer_id: u64,
        result: PullResult,
    },
    /// The peer asks to look into a shared folder.
    FsRequest { request: FsRequest, call: FsCall },
    /// Nothing answered the probe; [`ConnEvent::Closed`] follows.
    ProbeFailed,
    /// The connection ended.
    Closed(SessionEnd),
}

/// Everything a session task needs.
#[derive(Debug)]
pub(crate) struct SessionSetup {
    pub conn_id: ConnId,
    pub conn: Connection,
    /// Set on a TCP connection, which ends with the session.
    pub carrier: Option<Carrier>,
    pub peer: PublicKey,
    pub we_dialed: bool,
    /// Our `Hello` (`msg_id` is assigned here).
    pub hello: Hello,
    pub min_proto_minor: u32,
    pub timeouts: Timeouts,
    pub keep_alive: Duration,
    pub handshake_done: Instant,
}

impl SessionSetup {
    fn via(&self) -> Via {
        if self.carrier.is_some() {
            Via::Tcp
        } else {
            Via::Udp
        }
    }
}

enum WriteReq {
    Frame(Bytes),
    Finish(oneshot::Sender<()>),
}

enum CtrlIn {
    Env(Box<Envelope>),
    End(CtrlEnd),
}

#[derive(Debug, Clone, Copy)]
enum CtrlEnd {
    Clean,
    MidFrame,
    TooLarge,
    Violation,
    Lost,
}

/// Results of sub-tasks (stream handlers) back to the session loop.
enum Sub {
    /// A uni stream's header arrived (or failed).
    UniHeader {
        recv: RecvStream,
        header: Result<(StreamHeader, Vec<u8>), HeaderFail>,
    },
    /// A bidi stream's header and request arrived (or failed).
    BiRequest {
        send: SendStream,
        recv: RecvStream,
        request: Result<FsRequest, BiFail>,
    },
    /// A pull body ended.
    PullBody {
        transfer_id: u64,
        result: PullResult,
    },
    /// A serve stream ended.
    ServeDone { transfer_id: u64 },
}

#[derive(Debug, Clone, Copy)]
enum HeaderFail {
    Timeout,
    TooLarge,
    Decode,
    Ended,
}

/// Why a bidi stream is no request.
enum BiFail {
    /// Reset both directions; the session goes on.
    Reset(StreamCode),
    /// Close the connection (`PROTOCOL_VIOLATION`).
    Violation,
}

struct PendingPull {
    msg_id: u64,
    expect: PullExpect,
    /// No stream yet: the pull fails if none arrives by this time.
    deadline: Option<Instant>,
    cancel: Option<oneshot::Sender<()>>,
}

/// Our file pull (11 §11.4).
struct FilePull {
    msg_id: u64,
    transfer_id: u64,
    size: u64,
    /// Taken by the task that reads the stream.
    items: Option<mpsc::Sender<FileItem>>,
    /// The first byte has to arrive by then.
    deadline: Instant,
}

impl FilePull {
    /// It failed before a stream came.
    fn fail(self, why: PullFailure) {
        if let Some(items) = self.items {
            // Nothing was sent yet, so there is room.
            let _ = items.try_send(FileItem::Failed(why));
        }
    }
}

struct InRequest {
    msg_id: u64,
    key: (Vec<u8>, u64, String),
    received: Instant,
}

/// Answers a [`ConnCmd::Ping`].
type PingReply = oneshot::Sender<Result<Rtt, PingError>>;

/// A running [`ConnCmd::Probe`].
struct Probe {
    deadline: Instant,
    next_ping: Instant,
}

struct State {
    s: SessionSetup,
    tx: mpsc::Sender<Internal>,
    start: Instant,
    next_msg_id: u64,
    writer: Option<mpsc::Sender<WriteReq>>,
    peer_caps: Option<Vec<Capability>>,
    local_caps: Vec<Capability>,
    /// What our `Hello` or last `CapabilityUpdate` told the peer.
    sent_caps: Vec<Capability>,
    /// The newest `CapabilityUpdate` that came within a second of the last one processed, and
    /// when to process it.
    late_caps: Option<(Instant, Vec<Capability>)>,
    eff: EffectiveCaps,
    err_out: TokenBucket,
    err_log: Interval,
    ping_in: Interval,
    ping_flood: FloodDetector,
    caps_in: Interval,
    caps_flood: FloodDetector,
    /// `ClipOffer`s far above our advertised offer rate (07 §7.2 `RATE_LIMITED`).
    offer_flood: FloodDetector,
    /// All envelopes far above the sum of the per-type limits (07 §7.2, SR2-05).
    envelope_flood: FloodDetector,
    /// Requests to our shared folders far above their limit (07 §7.2).
    fs_flood: FloodDetector,
    last_sent: Instant,
    pings: HashMap<u64, (Instant, Option<PingReply>)>,
    probe: Option<Probe>,
    last_received: Instant,
    pulls: BTreeMap<u64, PendingPull>,
    last_pull_tid: u64,
    serving: BTreeMap<u64, InRequest>,
    last_peer_tid: u64,
    serve_counts: HashMap<(Vec<u8>, u64, String), u8>,
    /// Cancels the running serve of a large payload when dropped or sent to.
    large_serve: Option<oneshot::Sender<()>>,
    file_pull: Option<FilePull>,
    last_file_pull_tid: u64,
    last_peer_file_tid: u64,
    /// Our answer to the last `FileRequest` may still start.
    file_request_open: bool,
    /// Dropping it ends the file we are sending.
    file_serve: Option<oneshot::Sender<()>>,
    rng: SplitMix,
    sub_tx: mpsc::Sender<Sub>,
}

impl State {
    fn ms(&self) -> u64 {
        Instant::now().duration_since(self.start).as_millis() as u64
    }

    async fn report(&self, ev: ConnEvent) {
        let _ = self.tx.send(Internal::Conn(self.s.conn_id, ev)).await;
    }

    fn close(&self, code: CloseCode) -> SessionEnd {
        crate::closing::close(&self.s.conn, code);
        SessionEnd::LocalClosed(code)
    }

    /// Queue one envelope; returns its `msg_id`.
    fn write(&mut self, body: envelope::Body) -> Result<u64, SendError> {
        let Some(w) = &self.writer else {
            return Err(SendError::Closed);
        };
        let msg_id = self.next_msg_id;
        let env = Envelope {
            msg_id,
            body: Some(body),
        };
        let mut buf = BytesMut::new();
        env.encode_frame(&mut buf)
            .map_err(|_| SendError::TooLarge)?;
        w.try_send(WriteReq::Frame(buf.freeze()))
            .map_err(|_| SendError::Closed)?;
        self.next_msg_id += 1;
        self.last_sent = Instant::now();
        Ok(msg_id)
    }

    /// Send `Error{code, ref_msg_id}` within the 10/s budget (04 §4.1).
    fn send_error(&mut self, code: ErrorCode, ref_msg_id: u64) -> Result<u64, SendError> {
        if !self.err_out.try_take(self.ms()) {
            return Err(SendError::RateLimited);
        }
        self.write(envelope::Body::Error(nibble_proto::v1::Error {
            code: code as i32,
            ref_msg_id,
            detail: String::new(),
        }))
    }

    fn established(&self) -> bool {
        self.peer_caps.is_some()
    }
}

/// Received `CapabilityUpdate`s are processed at most this often (04 §4.3).
const CAPS_INTERVAL: Duration = Duration::from_secs(1);

/// Run a session until the connection ends; reports [`ConnEvent`]s to the manager.
pub(crate) async fn run(
    setup: SessionSetup,
    mut cmds: mpsc::UnboundedReceiver<ConnCmd>,
    tx: mpsc::Sender<Internal>,
) {
    let (sub_tx, mut sub_rx) = mpsc::channel(32);
    let start = setup.handshake_done;
    let local_caps = setup.hello.caps.clone();
    let offer_flood = offer_flood_detector(setup.hello.limits.as_ref());
    let envelope_flood = envelope_flood_detector(setup.hello.limits.as_ref());
    let mut st = State {
        start,
        next_msg_id: 1,
        writer: None,
        peer_caps: None,
        sent_caps: local_caps.clone(),
        local_caps,
        late_caps: None,
        eff: EffectiveCaps::default(),
        err_out: TokenBucket::new(10, 10, 0),
        err_log: Interval::new(1000),
        ping_in: Interval::new(1000),
        ping_flood: FloodDetector::for_rate(1),
        caps_in: Interval::new(CAPS_INTERVAL.as_millis() as u64),
        caps_flood: FloodDetector::for_rate(1),
        offer_flood,
        envelope_flood,
        // 5 × what the core allows in 10 s (07 §7.1).
        fs_flood: FloodDetector::new(10_000, 5 * (30 + 10 * 30)),
        last_sent: Instant::now(),
        pings: HashMap::new(),
        probe: None,
        last_received: start,
        pulls: BTreeMap::new(),
        last_pull_tid: 0,
        serving: BTreeMap::new(),
        last_peer_tid: 0,
        serve_counts: HashMap::new(),
        large_serve: None,
        file_pull: None,
        last_file_pull_tid: 0,
        last_peer_file_tid: 0,
        file_request_open: false,
        file_serve: None,
        rng: SplitMix::from_entropy(),
        sub_tx,
        tx,
        s: setup,
    };
    let end = session(&mut st, &mut cmds, &mut sub_rx).await;
    if let SessionEnd::LocalClosed(code) = end {
        tracing::debug!(peer = %st.s.peer.device_id(), conn = st.s.conn_id, %code, "closed connection");
    } else {
        tracing::debug!(peer = %st.s.peer.device_id(), conn = st.s.conn_id, ?end, "connection ended");
    }
    if let Some(p) = st.file_pull.take() {
        p.fail(PullFailure::SessionEnded);
    }
    let pulls = std::mem::take(&mut st.pulls);
    for (transfer_id, p) in pulls {
        if let Some(c) = p.cancel {
            let _ = c.send(());
        }
        st.report(ConnEvent::PullFinished {
            transfer_id,
            result: PullResult::Unavailable(PullFailure::SessionEnded),
        })
        .await;
    }
    for (_, (_, reply)) in st.pings.drain() {
        if let Some(r) = reply {
            let _ = r.send(Err(PingError::Closed));
        }
    }
    st.report(ConnEvent::Closed(end)).await;
}

fn conn_end(e: &ConnectionError, established: bool) -> SessionEnd {
    match e {
        ConnectionError::ApplicationClosed(c) => {
            let code = CloseCode::from_u64(c.error_code.into_inner());
            tracing::debug!(%code, reason = %Escaped(&c.reason), "peer closed the connection");
            SessionEnd::PeerClosed(code)
        }
        ConnectionError::ConnectionClosed(c)
            if u64::from(c.error_code) == TLS_BAD_CERTIFICATE && !established =>
        {
            SessionEnd::PinRejected
        }
        ConnectionError::TimedOut => SessionEnd::TimedOut,
        _ => SessionEnd::Error,
    }
}

async fn session(
    st: &mut State,
    cmds: &mut mpsc::UnboundedReceiver<ConnCmd>,
    sub_rx: &mut mpsc::Receiver<Sub>,
) -> SessionEnd {
    let conn = st.s.conn.clone();
    let hello_deadline = st.s.handshake_done + st.s.timeouts.hello;

    // 1. The control stream: the dialer opens it when told to, the listener accepts it.
    let (send, recv) = if st.s.we_dialed {
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(ConnCmd::StartSession) => break,
                    Some(ConnCmd::Close(code)) => return st.close(code),
                    Some(ConnCmd::Unpair { done }) => {
                        let end = st.close(CloseCode::Unpaired);
                        let _ = done.send(());
                        return end;
                    }
                    Some(ConnCmd::UpdateCaps(caps)) => st.local_caps = caps,
                    Some(other) => reject_early(other),
                    None => return st.close(CloseCode::NoError),
                },
                _ = sleep_until(hello_deadline) => return st.close(CloseCode::HelloTimeout),
                e = conn.closed() => return conn_end(&e, false),
            }
        }
        match conn.open_bi().await {
            Ok(s) => s,
            Err(e) => return conn_end(&e, false),
        }
    } else {
        loop {
            tokio::select! {
                s = conn.accept_bi() => match s {
                    Ok((send, recv)) => {
                        if recv.id().index() != 0 {
                            return st.close(CloseCode::ProtocolViolation);
                        }
                        break (send, recv);
                    }
                    Err(e) => return conn_end(&e, false),
                },
                cmd = cmds.recv() => match cmd {
                    Some(ConnCmd::Close(code)) => return st.close(code),
                    Some(ConnCmd::Unpair { done }) => {
                        let end = st.close(CloseCode::Unpaired);
                        let _ = done.send(());
                        return end;
                    }
                    None => return st.close(CloseCode::NoError),
                    Some(ConnCmd::UpdateCaps(caps)) => st.local_caps = caps,
                    Some(other) => reject_early(other),
                },
                _ = sleep_until(hello_deadline) => return st.close(CloseCode::HelloTimeout),
                e = conn.closed() => return conn_end(&e, false),
            }
        }
    };
    let _ = send.set_priority(PRIO_CONTROL);
    let (wtx, wrx) = mpsc::channel(256);
    tokio::spawn(writer(send, wrx, st.s.timeouts.unpair_ack));
    st.writer = Some(wtx);
    let (ctx, mut crx) = mpsc::channel(64);
    tokio::spawn(reader(recv, ctx));

    // 2. Our Hello is the first frame.
    st.sent_caps = st.local_caps.clone();
    let hello = Hello {
        caps: st.local_caps.clone(),
        ..st.s.hello.clone()
    };
    if st.write(envelope::Body::Hello(hello)).is_err() {
        return st.close(CloseCode::ProtocolViolation);
    }

    // 3. The session loop.
    loop {
        let keepalive_at = st.last_sent + st.s.keep_alive;
        let pull_deadline = st.pulls.values().filter_map(|p| p.deadline).min();
        let hello_wait = (!st.established()).then_some(hello_deadline);
        let late_caps = st.late_caps.as_ref().map(|(at, _)| *at);
        let probe_at = st.probe.as_ref().map(|p| p.next_ping.min(p.deadline));
        let file_deadline = st
            .file_pull
            .as_ref()
            .filter(|p| p.items.is_some())
            .map(|p| p.deadline);
        let timers = [
            Some(keepalive_at),
            file_deadline,
            pull_deadline,
            hello_wait,
            late_caps,
            probe_at,
        ];
        let next_timer = timers
            .into_iter()
            .flatten()
            .min()
            .expect("keep-alive is always set");
        tokio::select! {
            biased;
            e = conn.closed() => return conn_end(&e, st.established()),
            m = crx.recv() => match m {
                Some(CtrlIn::Env(env)) => {
                    if let Some(end) = on_envelope(st, *env).await {
                        return end;
                    }
                }
                Some(CtrlIn::End(end)) => {
                    return match end {
                        CtrlEnd::Clean => {
                            st.close(CloseCode::NoError);
                            SessionEnd::ControlStreamEnded
                        }
                        CtrlEnd::TooLarge => st.close(CloseCode::FrameTooLarge),
                        CtrlEnd::MidFrame | CtrlEnd::Violation => st.close(CloseCode::ProtocolViolation),
                        CtrlEnd::Lost => match conn.close_reason() {
                            Some(e) => conn_end(&e, st.established()),
                            None => conn_end(&conn.closed().await, st.established()),
                        },
                    };
                }
                None => return st.close(CloseCode::ProtocolViolation),
            },
            cmd = cmds.recv() => match cmd {
                Some(cmd) => {
                    if let Some(end) = on_command(st, cmd).await {
                        return end;
                    }
                }
                None => return st.close(CloseCode::NoError),
            },
            s = sub_rx.recv() => {
                if let Some(s) = s
                    && let Some(end) = on_sub(st, s).await
                {
                    return end;
                }
            }
            s = conn.accept_uni(), if st.established() => match s {
                Ok(recv) => {
                    let tx = st.sub_tx.clone();
                    let wait = st.s.timeouts.stream_header;
                    tokio::spawn(async move {
                        let mut recv = recv;
                        let header = read_header(&mut recv, wait).await;
                        let _ = tx.send(Sub::UniHeader { recv, header }).await;
                    });
                }
                Err(e) => return conn_end(&e, true),
            },
            s = conn.accept_bi(), if st.established() => match s {
                Ok((send, recv)) => {
                    if st.fs_flood.record(st.ms()) {
                        return st.close(CloseCode::RateLimited);
                    }
                    // Requests to our shared folders are the only kind (03 §3.7).
                    if !st.eff.browse().1 {
                        reset_bi(send, recv, StreamCode::UnknownStreamKind);
                        continue;
                    }
                    let tx = st.sub_tx.clone();
                    let wait = st.s.timeouts.stream_header;
                    tokio::spawn(async move {
                        let mut recv = recv;
                        let request = read_bi(&mut recv, wait).await;
                        let _ = tx.send(Sub::BiRequest { send, recv, request }).await;
                    });
                }
                Err(e) => return conn_end(&e, true),
            },
            _ = sleep_until(next_timer) => {
                if let Some(end) = on_timer(st, hello_deadline).await {
                    return end;
                }
            }
        }
    }
}

/// The `RATE_LIMITED` rule for `ClipOffer`s (07 §7.2): an honest peer sends at most
/// `burst + 10 × rate` offers in any 10 s under our advertised `Limits` (05 §5.5 check 1); more
/// than five times that closes the connection. The detector keeps one timestamp per offer in
/// the window, so the threshold is capped (only an absurd local `Limits` reaches the cap).
pub(crate) fn offer_flood_detector(limits: Option<&nibble_proto::v1::Limits>) -> FloodDetector {
    const MAX_TRACKED: u64 = 1 << 16;
    let l = EffectiveLimits::from_wire(limits);
    let honest = u64::from(l.max_offer_burst) + 10 * u64::from(l.max_offer_rate);
    let max = (5 * honest).min(MAX_TRACKED);
    FloodDetector::new(10_000, usize::try_from(max).unwrap_or(usize::MAX))
}

/// Received envelopes per 10 s that the per-type limits of 07 §7.1 allow an honest peer
/// besides offers: `Error` 10/s, `Ping` 1/s, `CapabilityUpdate` 1/s, `DiscoveryKeyUpdate`
/// 1/s (each × 10 s), and one `DeviceInfoUpdate`.
pub(crate) const PER_TYPE_LIMITS_10S: u64 = 10 * (10 + 1 + 1 + 1) + 1;

/// The generic envelope flood rule (07 §7.2, SR2-05): more than 5 × the sum of the per-type
/// limits over 10 s, where the sum is `burst + 10 × rate` of the `ClipOffer` limits we advertised
/// plus [`PER_TYPE_LIMITS_10S`] (805 with the defaults), capped at 65 536 like the offer rule.
/// Answers to our own messages (`Pong`, `ClipAck`, `ClipRequest`) have no budget of their own;
/// the 5× margin covers them.
pub(crate) fn envelope_flood_detector(limits: Option<&nibble_proto::v1::Limits>) -> FloodDetector {
    const MAX_TRACKED: u64 = 1 << 16;
    let l = EffectiveLimits::from_wire(limits);
    let offers = u64::from(l.max_offer_burst) + 10 * u64::from(l.max_offer_rate);
    let max = (5 * (offers + PER_TYPE_LIMITS_10S)).min(MAX_TRACKED);
    FloodDetector::new(10_000, usize::try_from(max).unwrap_or(usize::MAX))
}

/// A command that needs a session, before it exists.
fn reject_early(cmd: ConnCmd) {
    match cmd {
        ConnCmd::Send { reply, .. } => {
            let _ = reply.send(Err(SendError::NoSession));
        }
        ConnCmd::Pull { reply, .. } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::PullFile { reply, .. } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::Shared { reply } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::Serve { reply, .. } | ConnCmd::ServeFile { reply, .. } => {
            let _ = reply.send(Err(ServeError::NoSession));
        }
        ConnCmd::Ping { reply } => {
            let _ = reply.send(Err(PingError::NoSession));
        }
        ConnCmd::Unpair { done } => {
            let _ = done.send(());
        }
        ConnCmd::StartSession
        | ConnCmd::CancelPull { .. }
        | ConnCmd::UpdateCaps(_)
        | ConnCmd::Probe
        | ConnCmd::SetKeepAlive(_)
        | ConnCmd::Close(_) => {}
    }
}

async fn on_timer(st: &mut State, hello_deadline: Instant) -> Option<SessionEnd> {
    let now = Instant::now();
    if !st.established() && now >= hello_deadline {
        return Some(st.close(CloseCode::HelloTimeout));
    }
    if let Some(p) = st.probe.as_mut() {
        if now >= p.deadline {
            tracing::debug!(peer = %st.s.peer.device_id(), "probe not answered");
            st.report(ConnEvent::ProbeFailed).await;
            st.close(CloseCode::NoError);
            return Some(SessionEnd::TimedOut);
        }
        // Repeated because the peer answers at most one `Ping` per second.
        if now >= p.next_ping {
            p.next_ping = now + st.s.timeouts.probe_interval;
            send_ping(st, now);
        }
    }
    if st.late_caps.as_ref().is_some_and(|(at, _)| now >= *at)
        && let Some((_, caps)) = st.late_caps.take()
    {
        on_peer_caps(st, caps).await;
    }
    // Pulls without a stream that made no progress.
    let stalled: Vec<u64> = st
        .pulls
        .iter()
        .filter(|(_, p)| p.deadline.is_some_and(|d| now >= d))
        .map(|(t, _)| *t)
        .collect();
    for t in stalled {
        st.pulls.remove(&t);
        st.report(ConnEvent::PullFinished {
            transfer_id: t,
            result: PullResult::Unavailable(PullFailure::Stalled),
        })
        .await;
    }
    if let Some(p) = st
        .file_pull
        .take_if(|p| p.items.is_some() && now >= p.deadline)
    {
        p.fail(PullFailure::Stalled);
    }
    // Unanswered inbound requests are forgotten after the stall timeout.
    let stall = st.s.timeouts.payload_stall;
    st.serving
        .retain(|_, r| now.duration_since(r.received) < stall);
    st.pings
        .retain(|_, (sent, _)| now.duration_since(*sent) < PING_TIMEOUT);
    if st.established() && now >= st.last_sent + st.s.keep_alive {
        send_ping(st, now);
    }
    if !st.established() {
        // Keep-alive before the session: nothing to send; push the timer.
        st.last_sent = now;
    }
    None
}

/// A `Ping` of our own, with nobody waiting for the RTT.
fn send_ping(st: &mut State, now: Instant) {
    let nonce = st.rng.below(u64::MAX);
    if st.write(envelope::Body::Ping(Ping { nonce })).is_ok() {
        st.pings.insert(nonce, (now, None));
    }
}

async fn on_envelope(st: &mut State, env: Envelope) -> Option<SessionEnd> {
    let msg_id = env.msg_id;
    // Anything from the peer shows that the connection is alive.
    st.probe = None;
    st.last_received = Instant::now();
    // Generic flood rule (07 §7.2, SR2-05): any envelopes far above the sum of the per-type
    // limits, including types that have no limit of their own (`Error`, `Pong`, `ClipAck`).
    if st.established() && st.envelope_flood.record(st.ms()) {
        return Some(st.close(CloseCode::RateLimited));
    }
    let Some(body) = env.body else {
        if !st.established() {
            return Some(st.close(CloseCode::ProtocolViolation));
        }
        let _ = st.send_error(ErrorCode::Unsupported, msg_id);
        return None;
    };
    if !st.established() {
        let envelope::Body::Hello(h) = body else {
            // The first envelope must be Hello (03 §3.5).
            return Some(st.close(CloseCode::ProtocolViolation));
        };
        return on_hello(st, h).await;
    }
    let now_ms = st.ms();
    if matches!(body, envelope::Body::ClipOffer(_)) && st.offer_flood.record(now_ms) {
        // The engine answers each excess offer `RATE_LIMITED`; a peer that keeps going far
        // above the limit is closed (07 §7.2).
        return Some(st.close(CloseCode::RateLimited));
    }
    match body {
        envelope::Body::Hello(_) => return Some(st.close(CloseCode::ProtocolViolation)),
        envelope::Body::Ping(p) => {
            if st.ping_flood.record(now_ms) {
                return Some(st.close(CloseCode::RateLimited));
            }
            if st.ping_in.allow(now_ms) {
                let _ = st.write(envelope::Body::Pong(Pong { nonce: p.nonce }));
            }
        }
        envelope::Body::Pong(p) => {
            if let Some((sent, reply)) = st.pings.remove(&p.nonce)
                && let Some(r) = reply
            {
                let _ = r.send(Ok(Instant::now().duration_since(sent)));
            }
        }
        envelope::Body::CapUpdate(u) => {
            if st.caps_flood.record(now_ms) {
                return Some(st.close(CloseCode::RateLimited));
            }
            on_peer_caps(st, u.caps).await;
        }
        envelope::Body::Error(e) => {
            if st.err_log.allow(now_ms) {
                let detail = truncate_utf8(&e.detail, MAX_ERROR_DETAIL_BYTES);
                tracing::info!(
                    peer = %st.s.peer.device_id(),
                    code = e.code,
                    ref_msg_id = e.ref_msg_id,
                    detail = %Escaped(detail.as_bytes()),
                    "peer reported an error"
                );
            }
            // An Error referencing one of our requests fails that pull.
            if let Some(p) = st
                .file_pull
                .take_if(|p| p.items.is_some() && p.msg_id == e.ref_msg_id)
            {
                p.fail(PullFailure::PeerError(e.code));
                return None;
            }
            let pull = st
                .pulls
                .iter()
                .find(|(_, p)| e.ref_msg_id != 0 && p.msg_id == e.ref_msg_id)
                .map(|(t, _)| *t);
            if let Some(t) = pull {
                let p = st.pulls.remove(&t).expect("found");
                if let Some(c) = p.cancel {
                    let _ = c.send(());
                }
                st.report(ConnEvent::PullFinished {
                    transfer_id: t,
                    result: PullResult::Unavailable(PullFailure::PeerError(e.code)),
                })
                .await;
            } else {
                st.report(ConnEvent::Message {
                    msg_id,
                    body: envelope::Body::Error(e),
                })
                .await;
            }
        }
        envelope::Body::ClipRequest(r) => {
            // Order and outstanding limit (04 §4.4); the rest is the layer above's.
            if r.transfer_id <= st.last_peer_tid || st.serving.len() >= MAX_OUTSTANDING_REQUESTS {
                let _ = st.send_error(ErrorCode::BadRequest, msg_id);
                return None;
            }
            st.last_peer_tid = r.transfer_id;
            let key = (
                r.id.as_ref().map(|i| i.origin.to_vec()).unwrap_or_default(),
                r.id.as_ref().map_or(0, |i| i.counter),
                r.mime.clone(),
            );
            st.serving.insert(
                r.transfer_id,
                InRequest {
                    msg_id,
                    key,
                    received: Instant::now(),
                },
            );
            st.report(ConnEvent::Message {
                msg_id,
                body: envelope::Body::ClipRequest(r),
            })
            .await;
        }
        envelope::Body::FileRequest(r) => {
            // The order (11 §11.4); the rest is the layer above's.
            if r.transfer_id <= st.last_peer_file_tid {
                let _ = st.send_error(ErrorCode::BadRequest, msg_id);
                return None;
            }
            st.last_peer_file_tid = r.transfer_id;
            // One file at a time: this ends the one before.
            st.file_serve = None;
            st.file_request_open = true;
            st.report(ConnEvent::Message {
                msg_id,
                body: envelope::Body::FileRequest(r),
            })
            .await;
        }
        other => {
            st.report(ConnEvent::Message {
                msg_id,
                body: other,
            })
            .await;
        }
    }
    None
}

/// The peer's new capability set, at most one per second (04 §4.3). A sooner one waits and
/// replaces an older one that waits: the last one is never lost.
async fn on_peer_caps(st: &mut State, caps: Vec<Capability>) {
    if !st.caps_in.allow(st.ms()) {
        let at = match st.late_caps.take() {
            Some((at, _)) if at > Instant::now() => at,
            _ => Instant::now() + CAPS_INTERVAL,
        };
        st.late_caps = Some((at, caps));
        return;
    }
    st.late_caps = None;
    st.peer_caps = Some(caps);
    caps_changed(st).await;
}

/// Tell the peer our capabilities if it does not know them yet (08 §8.3).
async fn send_caps(st: &mut State) {
    if !st.established() || st.local_caps == st.sent_caps {
        return;
    }
    st.sent_caps = st.local_caps.clone();
    let caps = st.local_caps.clone();
    let _ = st.write(envelope::Body::CapUpdate(CapabilityUpdate { caps }));
    caps_changed(st).await;
}

async fn caps_changed(st: &mut State) {
    let peer_caps = st.peer_caps.clone().unwrap_or_default();
    st.eff = EffectiveCaps::negotiate(&st.local_caps, &peer_caps);
    st.report(ConnEvent::CapsChanged {
        caps: st.eff.clone(),
        peer_caps,
        local_caps: st.local_caps.clone(),
    })
    .await;
}

async fn on_hello(st: &mut State, h: Hello) -> Option<SessionEnd> {
    if h.proto_minor < st.s.min_proto_minor {
        return Some(st.close(CloseCode::UnsupportedVersion));
    }
    let effective_minor = h.proto_minor.min(st.s.hello.proto_minor);
    st.eff = EffectiveCaps::negotiate(&st.local_caps, &h.caps);
    st.peer_caps = Some(h.caps.clone());
    // Established: raise our receive limits to the session values (03 §3.2, §3.5).
    let conn = &st.s.conn;
    conn.set_max_concurrent_bi_streams(VarInt::from_u32(session_params::MAX_BIDI));
    conn.set_max_concurrent_uni_streams(VarInt::from_u32(session_params::MAX_UNI));
    conn.set_receive_window(VarInt::from_u32(session_params::MAX_DATA));
    let info = SessionInfo {
        peer: st.s.peer.device_id(),
        peer_key: st.s.peer,
        remote: real_addr(conn.remote_address()),
        via: st.s.via(),
        we_dialed: st.s.we_dialed,
        effective_minor,
        caps: st.eff.clone(),
        local_caps: st.local_caps.clone(),
        hello: PeerHello {
            proto_minor: h.proto_minor,
            app_version: truncate_utf8(&h.app_version, 64).to_owned(),
            display_name: truncate_utf8(&h.display_name, 64).to_owned(),
            kind: h.kind,
            limits: EffectiveLimits::from_wire(h.limits.as_ref()),
            caps: h.caps,
        },
    };
    st.report(ConnEvent::HelloReceived(Box::new(info))).await;
    // They may have changed after our Hello had been sent.
    send_caps(st).await;
    None
}

async fn on_command(st: &mut State, cmd: ConnCmd) -> Option<SessionEnd> {
    match cmd {
        ConnCmd::StartSession => {}
        ConnCmd::Send { body, reply } => {
            let r = match &body {
                envelope::Body::Hello(_)
                | envelope::Body::CapUpdate(_)
                | envelope::Body::Ping(_)
                | envelope::Body::Pong(_) => Err(SendError::Reserved),
                _ if !st.established() => Err(SendError::NoSession),
                envelope::Body::Error(e) => {
                    if st.err_out.try_take(st.ms()) {
                        let r = e.ref_msg_id;
                        let out = st.write(body);
                        if out.is_ok() {
                            st.serving.retain(|_, q| q.msg_id != r || r == 0);
                        }
                        out
                    } else {
                        Err(SendError::RateLimited)
                    }
                }
                _ => st.write(body),
            };
            let _ = reply.send(r);
        }
        ConnCmd::Pull {
            request,
            expect,
            reply,
        } => {
            let r = if !st.established() {
                Err(PullError::NoSession)
            } else if !st.eff.pull() {
                Err(PullError::NotNegotiated)
            } else if st.pulls.len() >= MAX_OUTSTANDING_REQUESTS {
                Err(PullError::TooMany)
            } else if request.transfer_id <= st.last_pull_tid {
                Err(PullError::TransferId)
            } else {
                let tid = request.transfer_id;
                match st.write(envelope::Body::ClipRequest(request)) {
                    Ok(msg_id) => {
                        st.last_pull_tid = tid;
                        st.pulls.insert(
                            tid,
                            PendingPull {
                                msg_id,
                                expect,
                                deadline: Some(Instant::now() + st.s.timeouts.payload_stall),
                                cancel: None,
                            },
                        );
                        Ok(())
                    }
                    Err(_) => Err(PullError::Closed),
                }
            };
            let _ = reply.send(r);
        }
        ConnCmd::CancelPull { transfer_id } => {
            if let Some(p) = st.pulls.remove(&transfer_id)
                && let Some(c) = p.cancel
            {
                let _ = c.send(());
            }
        }
        ConnCmd::Serve {
            transfer_id,
            data,
            reply,
        } => {
            let r = serve(st, transfer_id, data);
            let _ = reply.send(r);
        }
        ConnCmd::PullFile {
            request,
            size,
            items,
            reply,
        } => {
            let r = if !st.established() {
                Err(PullError::NoSession)
            } else if !st.eff.files().1 {
                Err(PullError::NotNegotiated)
            } else if request.transfer_id <= st.last_file_pull_tid {
                Err(PullError::TransferId)
            } else {
                let transfer_id = request.transfer_id;
                let wait = st.s.timeouts.payload_stall
                    + Duration::from_secs(request.offset / REHASH_PER_SEC);
                match st.write(envelope::Body::FileRequest(request)) {
                    Ok(msg_id) => {
                        st.last_file_pull_tid = transfer_id;
                        st.file_pull = Some(FilePull {
                            msg_id,
                            transfer_id,
                            size,
                            items: Some(items),
                            deadline: Instant::now() + wait,
                        });
                        Ok(())
                    }
                    Err(_) => Err(PullError::Closed),
                }
            };
            let _ = reply.send(r);
        }
        ConnCmd::ServeFile {
            transfer_id,
            size,
            items,
            reply,
        } => {
            let r = serve_file(st, transfer_id, size, items);
            let _ = reply.send(r);
        }
        ConnCmd::Shared { reply } => {
            let _ = reply.send(if !st.established() {
                Err(PullError::NoSession)
            } else if !st.eff.browse().0 {
                Err(PullError::NotNegotiated)
            } else {
                Ok((st.s.conn.clone(), st.s.timeouts.payload_stall))
            });
        }
        ConnCmd::Ping { reply } => {
            if !st.established() {
                let _ = reply.send(Err(PingError::NoSession));
            } else {
                let nonce = st.rng.below(u64::MAX);
                match st.write(envelope::Body::Ping(Ping { nonce })) {
                    Ok(_) => {
                        st.pings.insert(nonce, (Instant::now(), Some(reply)));
                    }
                    Err(_) => {
                        let _ = reply.send(Err(PingError::Closed));
                    }
                }
            }
        }
        ConnCmd::UpdateCaps(caps) => {
            st.local_caps = caps;
            send_caps(st).await;
        }
        ConnCmd::Probe => {
            let now = Instant::now();
            // A running probe keeps its deadline. A peer heard from just now is alive (as in
            // simultaneous dials), and our `Ping` would use up its one per second.
            if st.established()
                && st.probe.is_none()
                && now >= st.last_received + st.s.timeouts.probe_interval
            {
                st.probe = Some(Probe {
                    deadline: now + st.s.timeouts.probe,
                    next_ping: now,
                });
            }
        }
        ConnCmd::SetKeepAlive(d) => st.s.keep_alive = d,
        ConnCmd::Close(code) => return Some(st.close(code)),
        ConnCmd::Unpair { done } => {
            if st.established() {
                let _ = st.write(envelope::Body::Unpair(nibble_proto::v1::Unpair {}));
                if let Some(w) = st.writer.take() {
                    // Finish the control stream and wait until the peer acknowledged it (≤ 1 s).
                    let (tx, rx) = oneshot::channel();
                    if w.send(WriteReq::Finish(tx)).await.is_ok() {
                        let _ = timeout(st.s.timeouts.unpair_ack, rx).await;
                    }
                }
            }
            let end = st.close(CloseCode::Unpaired);
            let _ = done.send(());
            return Some(end);
        }
    }
    None
}

fn serve(st: &mut State, transfer_id: u64, data: Bytes) -> Result<(), ServeError> {
    if !st.established() {
        return Err(ServeError::NoSession);
    }
    let Some(req) = st.serving.get(&transfer_id) else {
        return Err(ServeError::UnknownRequest);
    };
    let count = st.serve_counts.entry(req.key.clone()).or_insert(0);
    if *count >= MAX_SERVES {
        let msg_id = req.msg_id;
        st.serving.remove(&transfer_id);
        let _ = st.send_error(ErrorCode::NotAvailable, msg_id);
        return Err(ServeError::Refused);
    }
    *count += 1;
    let conn = st.s.conn.clone();
    let tx = st.sub_tx.clone();
    let stall = st.s.timeouts.payload_stall;
    let cancel = (data.len() > LARGE_SERVE_BYTES).then(|| {
        let (cancel, cancelled) = oneshot::channel();
        // Dropping the older sender ends that serve.
        st.large_serve = Some(cancel);
        cancelled
    });
    tokio::spawn(async move {
        if let Err(e) = send_payload(&conn, transfer_id, &data, stall, cancel).await {
            tracing::debug!(transfer_id, error = %e, "serving a pull failed");
        }
        let _ = tx.send(Sub::ServeDone { transfer_id }).await;
    });
    Ok(())
}

fn serve_file(
    st: &mut State,
    transfer_id: u64,
    size: u64,
    items: mpsc::Receiver<FileItem>,
) -> Result<(), ServeError> {
    if !st.established() {
        return Err(ServeError::NoSession);
    }
    if !st.file_request_open || transfer_id != st.last_peer_file_tid {
        return Err(ServeError::UnknownRequest);
    }
    st.file_request_open = false;
    let (cancel, cancelled) = oneshot::channel();
    st.file_serve = Some(cancel);
    let conn = st.s.conn.clone();
    let stall = st.s.timeouts.payload_stall;
    tokio::spawn(async move {
        if let Err(e) = send_file(&conn, transfer_id, size, items, stall, cancelled).await {
            tracing::debug!(transfer_id, error = %e, "sending a file stopped");
        }
    });
    Ok(())
}

async fn send_file(
    conn: &Connection,
    transfer_id: u64,
    size: u64,
    mut items: mpsc::Receiver<FileItem>,
    stall: Duration,
    cancelled: oneshot::Receiver<()>,
) -> Result<(), String> {
    // The first item may take a while (the hash of the part the peer has), and the header has
    // to follow the opening of the stream within seconds: read first.
    let first = tokio::select! {
        i = items.recv() => i,
        _ = conn.closed() => return Err("connection closed".into()),
    };
    let mut send = conn.open_uni().await.map_err(|e| e.to_string())?;
    let _ = send.set_priority(PRIO_FILE);
    let header = StreamHeader {
        kind: StreamKind::File as i32,
        transfer_id,
        size,
    };
    let mut buf = BytesMut::new();
    header.encode_frame(&mut buf).map_err(|e| e.to_string())?;
    let mut code = StreamCode::Cancelled;
    let transfer = async {
        send.write_all(&buf).await.map_err(|e| e.to_string())?;
        let mut next = first;
        loop {
            match next {
                Some(FileItem::Data(d)) => {
                    for chunk in d.chunks(SERVE_CHUNK) {
                        timeout(stall, send.write_all(chunk))
                            .await
                            .map_err(|_| "no progress".to_owned())?
                            .map_err(|e| e.to_string())?;
                    }
                }
                Some(FileItem::End(hash)) => {
                    timeout(stall, send.write_all(&hash))
                        .await
                        .map_err(|_| "no progress".to_owned())?
                        .map_err(|e| e.to_string())?;
                    break;
                }
                Some(FileItem::Failed(_)) | None => {
                    code = StreamCode::NotAvailable;
                    return Err("the file is not available any more".to_owned());
                }
            }
            next = items.recv().await;
        }
        send.finish().map_err(|e| e.to_string())?;
        match timeout(stall, send.stopped()).await {
            Err(_) => Err("no progress".to_owned()),
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(code))) => Err(format!("stopped by peer: 0x{:x}", code.into_inner())),
            Ok(Err(e)) => Err(e.to_string()),
        }
    };
    let result = tokio::select! {
        r = transfer => r,
        _ = cancelled => Err("replaced by a newer request".to_owned()),
    };
    if result.is_err() {
        let _ = send.reset(code.varint());
    }
    result
}

async fn send_payload(
    conn: &Connection,
    transfer_id: u64,
    data: &[u8],
    stall: Duration,
    cancel: Option<oneshot::Receiver<()>>,
) -> Result<(), String> {
    let mut send = conn.open_uni().await.map_err(|e| e.to_string())?;
    let _ = send.set_priority(PRIO_PAYLOAD);
    let header = StreamHeader {
        kind: StreamKind::ClipPayload as i32,
        transfer_id,
        size: data.len() as u64,
    };
    let mut buf = BytesMut::new();
    header.encode_frame(&mut buf).map_err(|e| e.to_string())?;
    let cancelled = async {
        match cancel {
            Some(c) => {
                let _ = c.await;
            }
            None => std::future::pending().await,
        }
    };
    let transfer = async {
        send.write_all(&buf).await.map_err(|e| e.to_string())?;
        for chunk in data.chunks(SERVE_CHUNK) {
            timeout(stall, send.write_all(chunk))
                .await
                .map_err(|_| "no progress".to_owned())?
                .map_err(|e| e.to_string())?;
        }
        send.finish().map_err(|e| e.to_string())?;
        // Until it is acknowledged the data is held, so this may not take for ever either.
        match timeout(stall, send.stopped()).await {
            Err(_) => Err("no progress".to_owned()),
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(code))) => Err(format!("stopped by peer: 0x{:x}", code.into_inner())),
            Ok(Err(e)) => Err(e.to_string()),
        }
    };
    let result = tokio::select! {
        r = transfer => r,
        () = cancelled => Err("replaced by a newer transfer".to_owned()),
    };
    if result.is_err() {
        let _ = send.reset(StreamCode::Cancelled.varint());
    }
    result
}

/// The session's view of its pulls for [`admit`].
struct PullCtx<'a> {
    pull: bool,
    files: bool,
    file: Option<FileSlot>,
    pulls: &'a BTreeMap<u64, PendingPull>,
}

impl StreamContext for PullCtx<'_> {
    fn pull_negotiated(&self) -> bool {
        self.pull
    }
    fn pull(&self, transfer_id: u64) -> Option<PullSlot> {
        self.pulls.get(&transfer_id).map(|p| PullSlot {
            expect: p.expect.clone(),
            taken: p.cancel.is_some(),
        })
    }
    fn files_negotiated(&self) -> bool {
        self.files
    }
    fn file_pull(&self) -> Option<FileSlot> {
        self.file
    }
}

async fn on_sub(st: &mut State, sub: Sub) -> Option<SessionEnd> {
    match sub {
        Sub::ServeDone { transfer_id } => {
            st.serving.remove(&transfer_id);
        }
        Sub::BiRequest {
            send,
            recv,
            request,
        } => match request {
            // The permission may have ended meanwhile.
            _ if !st.eff.browse().1 => reset_bi(send, recv, StreamCode::UnknownStreamKind),
            Ok(request) => {
                let call = FsCall::new(send, st.s.timeouts.payload_stall);
                st.report(ConnEvent::FsRequest { request, call }).await;
            }
            Err(BiFail::Reset(code)) => reset_bi(send, recv, code),
            Err(BiFail::Violation) => return Some(st.close(CloseCode::ProtocolViolation)),
        },
        Sub::PullBody {
            transfer_id,
            result,
        } => {
            if st.pulls.remove(&transfer_id).is_some() {
                st.report(ConnEvent::PullFinished {
                    transfer_id,
                    result,
                })
                .await;
            }
        }
        Sub::UniHeader { mut recv, header } => {
            let (hdr, rest) = match header {
                Ok(h) => h,
                Err(HeaderFail::TooLarge) => {
                    let _ = recv.stop(StreamCode::TooLarge.varint());
                    return None;
                }
                Err(HeaderFail::Decode) => return Some(st.close(CloseCode::ProtocolViolation)),
                Err(HeaderFail::Timeout | HeaderFail::Ended) => {
                    let _ = recv.stop(StreamCode::Cancelled.varint());
                    return None;
                }
            };
            let ctx = PullCtx {
                pull: st.eff.pull(),
                files: st.eff.files().1,
                file: st.file_pull.as_ref().map(|p| FileSlot {
                    transfer_id: p.transfer_id,
                    size: p.size,
                    taken: p.items.is_none(),
                }),
                pulls: &st.pulls,
            };
            let (expect, crx) = match admit(&hdr, &rest, &ctx) {
                Admit::Reject(code) => {
                    let _ = recv.stop(code.varint());
                    return None;
                }
                Admit::SizeMismatch(code) => {
                    let _ = recv.stop(code.varint());
                    if hdr.kind == StreamKind::File as i32 {
                        if let Some(p) = st.file_pull.take() {
                            p.fail(PullFailure::SizeMismatch);
                        }
                        return None;
                    }
                    let t = hdr.transfer_id;
                    st.pulls.remove(&t);
                    st.report(ConnEvent::PullFinished {
                        transfer_id: t,
                        result: PullResult::Unavailable(PullFailure::SizeMismatch),
                    })
                    .await;
                    return None;
                }
                Admit::AcceptFile(rx) => {
                    let p = st.file_pull.as_mut()?;
                    let items = p.items.take()?;
                    let stall = st.s.timeouts.payload_stall;
                    let first = p.deadline;
                    tokio::spawn(async move {
                        read_file(&mut recv, rx, rest, items, first, stall).await;
                    });
                    return None;
                }
                Admit::Accept(_) => {
                    // `read_payload` rebuilds the receiver from `rest`.
                    let p = st.pulls.get_mut(&hdr.transfer_id)?;
                    let (ctx, crx) = oneshot::channel();
                    p.cancel = Some(ctx);
                    p.deadline = None;
                    (p.expect.clone(), crx)
                }
            };
            let stall = st.s.timeouts.payload_stall;
            let tx = st.sub_tx.clone();
            let transfer_id = hdr.transfer_id;
            tokio::spawn(async move {
                let result = read_payload(recv, rest, &expect, stall, crx).await;
                let _ = tx
                    .send(Sub::PullBody {
                        transfer_id,
                        result,
                    })
                    .await;
            });
        }
    }
    None
}

fn reset_bi(mut send: SendStream, mut recv: RecvStream, code: StreamCode) {
    let _ = recv.stop(code.varint());
    let _ = send.reset(code.varint());
}

/// Read header, request and FIN of a bidi stream within `wait`.
async fn read_bi(recv: &mut RecvStream, wait: Duration) -> Result<FsRequest, BiFail> {
    let deadline = Instant::now() + wait;
    let (header, rest) = read_header(recv, wait).await.map_err(|e| match e {
        HeaderFail::TooLarge => BiFail::Reset(StreamCode::TooLarge),
        HeaderFail::Decode => BiFail::Violation,
        HeaderFail::Timeout | HeaderFail::Ended => BiFail::Reset(StreamCode::Cancelled),
    })?;
    if header.kind != StreamKind::FsRpc as i32 {
        return Err(BiFail::Reset(StreamCode::UnknownStreamKind));
    }
    fs::read_request(recv, &rest, deadline)
        .await
        .map_err(|e| match e {
            BadRequest::Reset(code) => BiFail::Reset(code),
            BadRequest::Violation => BiFail::Violation,
        })
}

/// Read the `StreamHeader` of a non-control stream within `wait`; returns it and the bytes
/// that followed it in the same read.
async fn read_header(
    recv: &mut RecvStream,
    wait: Duration,
) -> Result<(StreamHeader, Vec<u8>), HeaderFail> {
    let deadline = Instant::now() + wait;
    let mut reader = HeaderRx::new();
    let mut buf = [0u8; 256];
    loop {
        let n = match timeout(
            deadline.saturating_duration_since(Instant::now()),
            recv.read(&mut buf),
        )
        .await
        {
            Err(_) => return Err(HeaderFail::Timeout),
            Ok(Ok(Some(n))) => n,
            Ok(Ok(None)) | Ok(Err(_)) => return Err(HeaderFail::Ended),
        };
        match reader.feed(&buf[..n]) {
            HeaderStep::Done { header, rest } => return Ok((header, rest)),
            HeaderStep::More => {}
            HeaderStep::TooLarge => return Err(HeaderFail::TooLarge),
            HeaderStep::Malformed => return Err(HeaderFail::Ended),
            HeaderStep::Decode => return Err(HeaderFail::Decode),
        }
    }
}

/// Read exactly `expect.size` bytes and FIN, with the no-progress timeout, and verify the hash.
async fn read_payload(
    mut recv: RecvStream,
    first: Vec<u8>,
    expect: &PullExpect,
    stall: Duration,
    mut cancel: oneshot::Receiver<()>,
) -> PullResult {
    let mut rx = PayloadRx::new(expect.clone(), &first);
    if let Some(r) = rx.failure() {
        let _ = recv.stop(StreamCode::TooLarge.varint());
        return r;
    }
    loop {
        let want = rx.want();
        let chunk = tokio::select! {
            _ = &mut cancel => {
                let _ = recv.stop(StreamCode::Cancelled.varint());
                return PullResult::Unavailable(PullFailure::SessionEnded);
            }
            r = timeout(stall, recv.read_chunk(want, true)) => r,
        };
        match chunk {
            Err(_) => {
                let _ = recv.stop(StreamCode::Cancelled.varint());
                return PullResult::Unavailable(PullFailure::Stalled);
            }
            Ok(Ok(Some(c))) => {
                if let Some(r) = rx.push(&c.bytes) {
                    let _ = recv.stop(StreamCode::TooLarge.varint());
                    return r;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(quinn::ReadError::Reset(code))) => return rx.reset(code.into_inner()),
            Ok(Err(_)) => return PullResult::Unavailable(PullFailure::SessionEnded),
        }
    }
    rx.finish()
}

/// Read a `FILE` stream into `items` until it ends or their receiver is gone. While `items` is
/// full nothing is read, so the sender has to wait; that time does not count as a stall.
pub(crate) async fn read_file(
    recv: &mut RecvStream,
    mut rx: FileRx,
    header_rest: Vec<u8>,
    items: mpsc::Sender<FileItem>,
    first: Instant,
    stall: Duration,
) {
    let mut buf = vec![0u8; SERVE_CHUNK];
    let mut chunk = header_rest.len();
    buf[..chunk].copy_from_slice(&header_rest);
    let mut deadline = first;
    let failure = loop {
        match rx.push(&buf[..chunk]) {
            Err(e) => {
                let _ = recv.stop(StreamCode::TooLarge.varint());
                break e;
            }
            Ok([]) => {}
            Ok(data) => {
                let data = Bytes::copy_from_slice(data);
                if items.send(FileItem::Data(data)).await.is_err() {
                    let _ = recv.stop(StreamCode::Cancelled.varint());
                    return;
                }
            }
        }
        if chunk > 0 {
            deadline = Instant::now() + stall;
        }
        let read = tokio::select! {
            r = tokio::time::timeout_at(deadline, recv.read(&mut buf)) => r,
            () = items.closed() => {
                let _ = recv.stop(StreamCode::Cancelled.varint());
                return;
            }
        };
        match read {
            Err(_) => {
                let _ = recv.stop(StreamCode::Cancelled.varint());
                break PullFailure::Stalled;
            }
            Ok(Ok(Some(n))) => chunk = n,
            Ok(Ok(None)) => match rx.finish() {
                Ok(hash) => {
                    let _ = items.send(FileItem::End(hash)).await;
                    return;
                }
                Err(e) => break e,
            },
            Ok(Err(quinn::ReadError::Reset(code))) => {
                break PullFailure::Reset(StreamCode::from_u64(code.into_inner()));
            }
            Ok(Err(_)) => break PullFailure::SessionEnded,
        }
    };
    let _ = items.send(FileItem::Failed(failure)).await;
}

async fn writer(mut send: SendStream, mut rx: mpsc::Receiver<WriteReq>, ack_wait: Duration) {
    while let Some(req) = rx.recv().await {
        match req {
            WriteReq::Frame(b) => {
                if send.write_all(&b).await.is_err() {
                    return;
                }
            }
            WriteReq::Finish(done) => {
                let _ = send.finish();
                let _ = timeout(ack_wait, send.stopped()).await;
                let _ = done.send(());
                return;
            }
        }
    }
}

async fn reader(mut recv: RecvStream, tx: mpsc::Sender<CtrlIn>) {
    let mut rd = ControlReader::new();
    let mut buf = vec![0u8; 16 << 10];
    loop {
        let end = match recv.read(&mut buf).await {
            Ok(Some(n)) => {
                let mut input = &buf[..n];
                loop {
                    match rd.read(&mut input) {
                        Ok(Some(env)) => {
                            if tx.send(CtrlIn::Env(Box::new(env))).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => break,
                        Err(ReadError::Frame(FrameError::FrameTooLarge { .. })) => {
                            let _ = tx.send(CtrlIn::End(CtrlEnd::TooLarge)).await;
                            return;
                        }
                        Err(_) => {
                            let _ = tx.send(CtrlIn::End(CtrlEnd::Violation)).await;
                            return;
                        }
                    }
                }
                continue;
            }
            Ok(None) | Err(quinn::ReadError::Reset(_)) => {
                if rd.finish().is_ok() {
                    CtrlEnd::Clean
                } else {
                    CtrlEnd::MidFrame
                }
            }
            Err(_) => CtrlEnd::Lost,
        };
        let _ = tx.send(CtrlIn::End(end)).await;
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_proto::v1::Limits;

    /// SR2-01: honest offer patterns under our advertised limits never trip the detector; five
    /// times the most an honest peer may send in 10 s does.
    #[test]
    fn envelope_flood_threshold() {
        // Defaults: 30 offers + 131 other envelopes per 10 s → closes above 5 × 161 = 805.
        let mut d = envelope_flood_detector(None);
        let flooded = (0..1_000).position(|_| d.record(1_000));
        assert_eq!(flooded, Some(805), "the 806th envelope within 10 s closes");
        // Honest sustained traffic at every per-type limit for 10 minutes: 16.1/s.
        let mut d = envelope_flood_detector(None);
        for i in 0..(600 * 161 / 10) {
            assert!(!d.record(i * 10_000 / 161), "envelope {i}");
        }
        // The memory bound holds for absurd local limits.
        let limits = Limits {
            max_offer_burst: u32::MAX,
            max_offer_rate: u32::MAX,
            ..Limits::default()
        };
        let mut d = envelope_flood_detector(Some(&limits));
        assert_eq!((0..70_000).position(|_| d.record(0)), Some(1 << 16));
    }

    #[test]
    fn offer_flood_threshold() {
        // Defaults: burst 10, 2/s → at most 30 offers in any 10 s from an honest peer.
        let mut d = offer_flood_detector(None);
        for i in 0..10 {
            assert!(!d.record(0), "burst offer {i}");
        }
        for s in 1..=600u64 {
            // 2/s for 10 minutes.
            assert!(!d.record(s * 500), "sustained offer at {s}");
        }
        let mut d = offer_flood_detector(None);
        let flooded = (0..200).position(|_| d.record(1_000));
        assert_eq!(flooded, Some(150), "the 151st offer within 10 s closes");
        // A larger advertised burst raises the threshold.
        let limits = Limits {
            max_offer_burst: 100,
            ..Limits::default()
        };
        let mut d = offer_flood_detector(Some(&limits));
        assert!((0..600).all(|_| !d.record(0)));
        assert!(d.record(0));
        // The memory bound holds for absurd local limits.
        let limits = Limits {
            max_offer_burst: u32::MAX,
            max_offer_rate: u32::MAX,
            ..Limits::default()
        };
        let mut d = offer_flood_detector(Some(&limits));
        assert!((0..(1 << 16)).all(|_| !d.record(0)));
        assert!(d.record(0));
    }
}
