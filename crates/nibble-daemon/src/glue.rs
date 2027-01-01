// SPDX-License-Identifier: GPL-3.0-or-later
//! Clipboard glue: one task between a [`ClipboardBackend`] and the core (docs/protocol/05).
//!
//! It is independent of D-Bus and of the concrete backend: a [`Connector`] makes backends
//! (detection and connect; tests hand out fakes), a [`ClipSink`] takes local copies (the
//! [`Core`]), and the daemon feeds received items in with [`Glue::remote_clip`] and TTL clears
//! with [`Glue::clear_clip`].
//!
//! # Rules
//!
//! - **Capture** (05 §5.7): a `Selection` event that is not `initial`, carries no marker MIME,
//!   offers text, or without text an image while images are synced, and arrives while not paused
//!   is read (at most the cap of its kind) and submitted. A
//!   sensitive offer (password-manager hint, 05 §5.8) is skipped **without reading it** unless
//!   the daemon's `sync_sensitive` opt-in is on; then it is submitted as `SENSITIVE` and the
//!   core still sends it only to peers with `send_sensitive`. The read may find a newer copy than
//!   the event reported, so marker and sensitivity are checked again on what was read
//!   ([`ReadText`](nibble_clipboard::ReadText)), and that decides.
//! - **Echo suppression**, three layers: (a) the marker MIME (`own_marker`) means a Nibble Link
//!   write: ignored; (b) a read whose content hash equals the item we last wrote is not
//!   resubmitted (05 §5.7), until another local copy has been submitted; (c) `initial` events are state, never a copy. The
//!   glue never relies on [`ClipboardEvent::Cancelled`] (ADR 0011 #36: no `Cancelled` after our
//!   own rewrite on X11 and Wayland); ownership is tracked from `Selection` events only. Two
//!   more guards: (d) a foreign read equal to the text we last submitted is skipped for 2 s after
//!   that submit and after an empty event (the GNOME portal re-sends the previous text then, ADR
//!   0011 #41, and clipboard managers take a copy over); later it is a new copy, which a phone
//!   may need because its user has copied something else; (e) after we write, events before our own marker event (at most 3 s) are
//!   ignored: they describe the owner we replaced.
//! - **Apply**: a received item is written with the marker `<origin>.<counter>` and, if
//!   sensitive, the hint MIME (05 §5.9). Not while paused (the item is dropped: the core has
//!   already acknowledged it).
//! - **Kept item**: without a backend (locked screen or lost), or when the write fails,
//!   the newest received item is kept in memory, never logged, and written once a backend runs.
//!   A sensitive one, or one with a TTL, is never kept and still replaces an older one. None is
//!   kept while the user has stopped or refused the access. It is
//!   dropped on pause, a newer item, a local copy, the removal of its peer or of the permission
//!   to receive from it ([`Glue::forget_from`]), and after [`KEEP_FOR`].
//! - **TTL clear**: only if the last item we wrote is that item, our source still owns the
//!   selection, and the current content is a Nibble Link write that [`ClearClip::matches`]; the
//!   backend's `clear` checks ownership once more. A newer item that is dropped (paused) or cannot be
//!   written ends the core's timer of the one before, so a sensitive one is cleared at once.
//!   A password of ours that was on the clipboard when the backend went is replaced by an empty
//!   text once due, if the next backend still finds it there.
//! - **Switched off**: when `paused` turns on, the sink forgets the latest own item, and when
//!   `sync_sensitive` turns off, only a sensitive one ([`ClipSink::forget_own`]).
//! - **Send now** reads the current selection and submits it even if it is the initial state
//!   (an explicit user action, `ClipSource::Manual`); the sensitivity rule still applies, and an
//!   item we received is refused (never re-offered: direct only, 05 §5.7).
//! - **Connecting** runs in its own task (a portal connect waits for the consent dialog without a
//!   timeout): commands, received items and shutdown are served meanwhile, and `reconnect`
//!   abandons it. A [`ConnectError`] with `retry: false` (denied consent) waits for `reconnect`.
//! - **Ended by the desktop**: after [`ClipboardEvent::Stopped`] the glue waits for `reconnect`;
//!   after [`ClipboardEvent::Locked`] it connects again at once (the connect waits for the
//!   unlock), with no notification.
//! - **Restart**: on `Lost`, a closed event channel or a call that is not answered in time
//!   ([`READ_TIMEOUT`], [`WRITE_TIMEOUT`]) the backend is dropped and the
//!   connector runs again after a backoff of 1 s doubling to 30 s; a backend that ran for at
//!   least 10 s resets it. The connector re-runs detection each time.
//! - **Logging**: lengths, item IDs and counters only; never content or content hashes.

use std::sync::Arc;
use std::time::Duration;

use nibble_clipboard::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, SelectionEvent, WriteOptions,
};
use nibble_core::{
    ClearClip, ClipSource, Content, Core, DEFAULT_MAX_IMAGE_BYTES, DeviceId, ImageFormat, ItemId,
    LocalClip, Notification, Notifier, RemoteClip, Sensitivity, SkipReason, SubmitResult,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

/// A connected backend.
pub struct Connected {
    /// The backend.
    pub backend: Arc<dyn ClipboardBackend>,
    /// A short name for diagnostics (`ext-data-control`, `x11`, `fake`, ...).
    pub name: String,
    /// X11 inside a Wayland session (`nibble_clipboard::Detection::degraded`).
    pub degraded: bool,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("name", &self.name)
            .field("degraded", &self.degraded)
            .finish_non_exhaustive()
    }
}

/// No backend could be connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    /// Which backend (a short name, not user data).
    pub backend: String,
    /// Why.
    pub reason: String,
    /// Try again after the backoff (false: wait for [`Glue::reconnect`]).
    pub retry: bool,
    /// The user refused the clipboard access.
    pub denied: bool,
}

/// Makes backends: detection plus connect. Called again after every loss.
pub trait Connector: Send + Sync + 'static {
    /// Connect one backend.
    fn connect(&self) -> BoxFuture<'_, Result<Connected, ConnectError>>;
}

/// Takes local copies: the core.
pub trait ClipSink: Send + Sync + 'static {
    /// [`Core::submit_local_clip`].
    fn submit_local_clip(&self, clip: LocalClip) -> SubmitResult;
    /// [`Core::forget_own`].
    fn forget_own(&self, only_sensitive: bool);
}

impl ClipSink for Core {
    fn submit_local_clip(&self, clip: LocalClip) -> SubmitResult {
        Core::submit_local_clip(self, clip)
    }

    fn forget_own(&self, only_sensitive: bool) {
        Core::forget_own(self, only_sensitive);
    }
}

/// What the glue does with copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlueSettings {
    /// No capture, no apply.
    pub paused: bool,
    /// Read and submit sensitive copies (05 §5.8 opt-in; default off).
    pub sync_sensitive: bool,
    /// Largest text read from the clipboard.
    pub text_cap: usize,
    /// Largest image read from the clipboard; 0: images are not synced.
    pub image_cap: usize,
}

impl Default for GlueSettings {
    fn default() -> Self {
        Self {
            paused: false,
            sync_sensitive: false,
            text_cap: crate::settings::MAX_TEXT_CAP as usize,
            image_cap: DEFAULT_MAX_IMAGE_BYTES as usize,
        }
    }
}

/// Backend restart timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// First delay after a failure.
    pub initial: Duration,
    /// Largest delay.
    pub max: Duration,
    /// A backend that ran this long resets the delay.
    pub stable: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            stable: Duration::from_secs(10),
        }
    }
}

/// The backend's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    /// No clipboard (`--backend none`).
    Disabled,
    /// Connecting.
    Connecting,
    /// Running.
    Running,
    /// Not connected (see `last_error`); retried after the backoff unless the error said not to.
    Unavailable,
    /// The user stopped the access (GNOME); waits for [`Glue::reconnect`].
    Stopped,
    /// The user refused the access; waits for [`Glue::reconnect`].
    Denied,
}

impl BackendState {
    /// The D-Bus name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Running => "running",
            Self::Unavailable => "unavailable",
            Self::Stopped => "stopped",
            Self::Denied => "denied",
        }
    }
}

/// Counters since start (no content, no hashes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlueCounters {
    /// Local copies submitted to the core (`Queued`).
    pub captured: u64,
    /// Local copies the core skipped (pairing link, no peer for a sensitive item, ...).
    pub rejected_by_core: u64,
    /// Sensitive copies skipped: without reading, or dropped when the read found one.
    pub skipped_sensitive: u64,
    /// Events with our marker MIME (echo layer a).
    pub echo_marker: u64,
    /// Reads equal to the item we last wrote (echo layer b), or that found our marker MIME.
    pub echo_hash: u64,
    /// Reads equal to the text we last submitted (portal stale re-send, identical re-copy).
    pub duplicate_skipped: u64,
    /// Copies larger than the text cap.
    pub too_large: u64,
    /// Reads dropped because the clipboard changed meanwhile (an event for the new copy follows).
    pub changed_during_read: u64,
    /// Changes ignored while paused.
    pub ignored_paused: u64,
    /// Received items written to the clipboard.
    pub applied: u64,
    /// Received items dropped while paused.
    pub dropped_paused: u64,
    /// Received items that could not be written (no backend, write error).
    pub apply_failed: u64,
    /// TTL clears done.
    pub cleared: u64,
    /// Backend connects after the first.
    pub restarts: u64,
    /// Recoverable backend faults (`Failed`).
    pub backend_faults: u64,
}

/// What the daemon shows about the glue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlueStatus {
    /// Backend state.
    pub state: BackendState,
    /// The running (or last tried) backend's short name.
    pub backend: Option<String>,
    /// Degraded mode (X11 inside Wayland).
    pub degraded: bool,
    /// The last connect failure or loss reason.
    pub last_error: Option<String>,
    /// Paused.
    pub paused: bool,
    /// Counters.
    pub counters: GlueCounters,
}

/// Events for the daemon (notifications, D-Bus activity signals).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlueEvent {
    /// A received item was written to the clipboard.
    Applied {
        /// The item.
        id: ItemId,
        /// Its origin.
        from: DeviceId,
    },
    /// A local copy was submitted (`Queued`); its item ID follows as a core diagnostic.
    Captured {
        /// Size in bytes.
        len: usize,
    },
}

/// Why "send clipboard now" did nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SendNowError {
    /// No clipboard backend is running.
    #[error("no clipboard backend is running")]
    NoBackend,
    /// The clipboard is empty or holds nothing that is synced.
    #[error("the clipboard holds no text or image")]
    Empty,
    /// The clipboard holds an item received from a peer (never re-offered).
    #[error("the clipboard holds an item received from another device")]
    OwnItem,
    /// The clipboard holds a sensitive item and the opt-in is off.
    #[error("the clipboard holds a password-manager item and syncing those is off")]
    Sensitive,
    /// Larger than the text cap.
    #[error("the clipboard content is larger than {max} bytes")]
    TooLarge {
        /// The cap.
        max: usize,
    },
    /// The clipboard changed during the read, twice.
    #[error("the clipboard changed while it was read")]
    Changed,
    /// The core did not take it.
    #[error("not sent: {0:?}")]
    Skipped(SkipReason),
    /// Reading failed.
    #[error("{0}")]
    Clipboard(String),
}

enum Cmd {
    Remote(RemoteClip),
    Clear(ClearClip),
    Settings(GlueSettings),
    SendNow(oneshot::Sender<Result<(), SendNowError>>),
    Reconnect,
    ForgetFrom(DeviceId),
    Shutdown(oneshot::Sender<()>),
}

/// The handle. Cheap to clone; dropping every handle stops the task.
#[derive(Clone)]
pub struct Glue {
    cmd: mpsc::UnboundedSender<Cmd>,
    status: watch::Receiver<GlueStatus>,
    /// Set by `shutdown`: a backend call that is running then is cut short.
    stop: watch::Sender<bool>,
}

impl std::fmt::Debug for Glue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Glue")
            .field("status", &*self.status.borrow())
            .finish()
    }
}

impl Glue {
    /// Start the glue task on the current tokio runtime. `connector` `None`: no clipboard
    /// (state [`BackendState::Disabled`]). Returns the handle and the event stream.
    pub fn spawn(
        connector: Option<Arc<dyn Connector>>,
        sink: Arc<dyn ClipSink>,
        notifier: Arc<dyn Notifier>,
        settings: GlueSettings,
        policy: RestartPolicy,
    ) -> (Glue, mpsc::UnboundedReceiver<GlueEvent>) {
        Self::spawn_as(connector, sink, notifier, settings, policy, false)
    }

    /// [`Glue::spawn`]; with `stopped` it starts in [`BackendState::Stopped`] and connects only
    /// after [`Glue::reconnect`].
    pub fn spawn_as(
        connector: Option<Arc<dyn Connector>>,
        sink: Arc<dyn ClipSink>,
        notifier: Arc<dyn Notifier>,
        settings: GlueSettings,
        policy: RestartPolicy,
        stopped: bool,
    ) -> (Glue, mpsc::UnboundedReceiver<GlueEvent>) {
        let stopped = stopped && connector.is_some();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let initial = GlueStatus {
            state: if stopped {
                BackendState::Stopped
            } else if connector.is_some() {
                BackendState::Connecting
            } else {
                BackendState::Disabled
            },
            backend: None,
            degraded: false,
            last_error: stopped.then(|| STOPPED.to_owned()),
            paused: settings.paused,
            counters: GlueCounters::default(),
        };
        let (st_tx, st_rx) = watch::channel(initial);
        let (stop_tx, stop_rx) = watch::channel(false);
        let w = Worker {
            next_connect: connector
                .as_ref()
                .filter(|_| !stopped)
                .map(|_| Instant::now()),
            connector,
            sink,
            notifier,
            settings,
            policy,
            status: st_tx,
            events: ev_tx,
            cmd: cmd_rx,
            stop: stop_rx,
            run: None,
            backoff: policy.initial,
            connects: 0,
            last_written: None,
            last_submitted: None,
            repeats_until: Instant::now(),
            await_own: None,
            connecting: None,
            kept: None,
            orphan: false,
            missed_clear: false,
            owned: false,
            last_sel: None,
            outage_notified: false,
        };
        tokio::spawn(w.run());
        (
            Glue {
                cmd: cmd_tx,
                status: st_rx,
                stop: stop_tx,
            },
            ev_rx,
        )
    }

    fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    /// Write a received item to the clipboard (with the marker).
    pub fn remote_clip(&self, clip: RemoteClip) {
        self.send(Cmd::Remote(clip));
    }

    /// Clear the clipboard if it still holds `clear`'s item.
    pub fn clear_clip(&self, clear: ClearClip) {
        self.send(Cmd::Clear(clear));
    }

    /// Change pause, sensitive opt-in and text cap.
    pub fn set_settings(&self, s: GlueSettings) {
        self.send(Cmd::Settings(s));
    }

    /// Drop the backend and connect again now (detection runs again).
    pub fn reconnect(&self) {
        self.send(Cmd::Reconnect);
    }

    /// Drop a kept item of `peer`: it was removed, or we no longer receive from it.
    pub fn forget_from(&self, peer: DeviceId) {
        self.send(Cmd::ForgetFrom(peer));
    }

    /// Read the current selection and submit it.
    pub async fn send_now(&self) -> Result<(), SendNowError> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::SendNow(tx));
        rx.await.unwrap_or(Err(SendNowError::NoBackend))
    }

    /// Shut the backend down and stop the task.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        self.stop.send_replace(true);
        self.send(Cmd::Shutdown(tx));
        let _ = rx.await;
    }

    /// The current status.
    pub fn status(&self) -> GlueStatus {
        self.status.borrow().clone()
    }

    /// Status updates.
    pub fn subscribe(&self) -> watch::Receiver<GlueStatus> {
        self.status.clone()
    }
}

struct Running {
    backend: Arc<dyn ClipboardBackend>,
    events: mpsc::Receiver<ClipboardEvent>,
    since: Instant,
}

/// The item we last wrote. The hash stays in memory only and is never logged.
#[derive(Clone, Copy)]
struct Written {
    hash: [u8; 32],
    id: ItemId,
    sensitive: bool,
    image: bool,
}

fn hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// What is read from a selection, or was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Image,
}

struct Read {
    content: Content,
    sensitive: bool,
    own_marker: bool,
}

/// Whether this is a copy of files, as file managers make it: the text is only their paths (or
/// `file:` addresses). A path typed or copied as text comes without the list of files.
fn names_files(sel: &SelectionEvent, content: &Content) -> bool {
    let Content::Text(text) = content else {
        return false;
    };
    let mut lines = text.lines().filter(|l| !l.is_empty()).peekable();
    sel.mimes.iter().any(|m| m == "text/uri-list")
        && lines.peek().is_some()
        && lines.all(|l| l.starts_with('/') || l.starts_with("file://"))
}

/// One read of `kind`, at most `cap` bytes.
async fn read_kind(
    backend: &dyn ClipboardBackend,
    kind: Kind,
    cap: usize,
) -> Result<Read, ClipboardError> {
    Ok(match kind {
        Kind::Text => {
            let r = backend.read_text(cap).await?;
            Read {
                content: Content::Text(r.text),
                sensitive: r.sensitive,
                own_marker: r.own_marker,
            }
        }
        Kind::Image => {
            let r = backend.read_image(cap).await?;
            let format = ImageFormat::from_mime(r.mime).ok_or(ClipboardError::NoImage)?;
            Read {
                content: Content::Image {
                    format,
                    data: r.data.into(),
                },
                sensitive: r.sensitive,
                own_marker: r.own_marker,
            }
        }
    })
}

const STOPPED: &str = "clipboard access was stopped";

/// How long after a write the events before our own marker event are ignored.
const OWN_EVENT_WAIT: Duration = Duration::from_secs(3);

/// How long the text we last submitted, seen again, is a repeated event and not a new copy.
const REPEAT_WINDOW: Duration = Duration::from_secs(2);

/// How long a received item is kept for a backend that is not there: what the protocol lets a
/// reconnecting peer deliver (05 §5.7), counted from its arrival.
pub const KEEP_FOR: Duration = Duration::from_secs(10 * 60);

/// Limits of the backend calls. The backends have their own, shorter ones (the longest is a read on
/// X11: 20 s, plus 2 s each for TARGETS before and after); these catch a backend that is stuck.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// X11 may wait 5 s for a clipboard manager; systemd kills the daemon 10 s after SIGTERM.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
/// What a running call still gets when the daemon stops.
const STOP_GRACE: Duration = Duration::from_secs(1);

type ConnectResult = Result<Connected, ConnectError>;

enum Step {
    Cmd(Option<Cmd>),
    Event(Option<ClipboardEvent>),
    Connect,
    Connected(ConnectResult),
    Expired,
}

struct Worker {
    connector: Option<Arc<dyn Connector>>,
    sink: Arc<dyn ClipSink>,
    notifier: Arc<dyn Notifier>,
    settings: GlueSettings,
    policy: RestartPolicy,
    status: watch::Sender<GlueStatus>,
    events: mpsc::UnboundedSender<GlueEvent>,
    cmd: mpsc::UnboundedReceiver<Cmd>,
    stop: watch::Receiver<bool>,
    run: Option<Running>,
    next_connect: Option<Instant>,
    backoff: Duration,
    connects: u64,
    last_written: Option<Written>,
    /// Hash of the text we last submitted from a local copy (memory only, never logged). A
    /// foreign read with the same hash is not submitted again before `repeats_until`. Cleared
    /// when we write a received item and when the backend restarts.
    last_submitted: Option<[u8; 32]>,
    /// [`REPEAT_WINDOW`] after the last submit or empty event.
    repeats_until: Instant,
    /// Set after we wrote a received item until our own marker event arrives (or this
    /// deadline passes): events in between describe the owner we just replaced (the GNOME
    /// portal sends stale ones first) and reading them fails or races with our write.
    await_own: Option<Instant>,
    /// A connect running in its own task: a connect can wait for a user dialog (portal
    /// consent, no timeout) and must not stall commands, received items or shutdown.
    connecting: Option<tokio::task::JoinHandle<ConnectResult>>,
    /// The newest received item that could not be written yet, and when it arrived (content:
    /// memory only, never logged).
    kept: Option<(RemoteClip, Instant)>,
    /// A password of ours was on the clipboard when the backend went: the desktop may still
    /// hold it (GNOME keeps a copy).
    orphan: bool,
    /// It is due to be cleared and no backend could look yet.
    missed_clear: bool,
    /// Our source owns the selection (from `Selection` events, never from `Cancelled`).
    owned: bool,
    /// The newest selection's MIME facts (for "send now").
    last_sel: Option<SelectionEvent>,
    outage_notified: bool,
}

async fn next_event(run: &mut Option<Running>) -> Option<ClipboardEvent> {
    match run {
        Some(r) => r.events.recv().await,
        None => std::future::pending().await,
    }
}

async fn connect_done(c: &mut Option<tokio::task::JoinHandle<ConnectResult>>) -> ConnectResult {
    match c {
        Some(h) => match h.await {
            Ok(r) => r,
            Err(e) => Err(ConnectError {
                backend: String::new(),
                reason: format!("the connect task failed: {e}"),
                retry: true,
                denied: false,
            }),
        },
        None => std::future::pending().await,
    }
}

async fn shut_down(backend: &dyn ClipboardBackend) {
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, backend.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("the clipboard backend did not shut down in time; dropped");
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

impl Worker {
    async fn run(mut self) {
        loop {
            let connect_at = if self.run.is_none() && self.connecting.is_none() {
                self.next_connect
            } else {
                None
            };
            let expires = self.kept.as_ref().map(|(_, at)| *at + KEEP_FOR);
            let step = tokio::select! {
                biased;
                c = self.cmd.recv() => Step::Cmd(c),
                e = next_event(&mut self.run) => Step::Event(e),
                () = sleep_until(connect_at) => Step::Connect,
                r = connect_done(&mut self.connecting) => Step::Connected(r),
                () = sleep_until(expires) => Step::Expired,
            };
            match step {
                Step::Cmd(None) => {
                    self.stop_backend().await;
                    return;
                }
                Step::Cmd(Some(Cmd::Shutdown(done))) => {
                    self.stop_backend().await;
                    let _ = done.send(());
                    return;
                }
                Step::Cmd(Some(c)) => self.on_cmd(c).await,
                Step::Event(e) => self.on_event(e).await,
                Step::Connect => self.connect().await,
                Step::Expired => self.kept = None,
                Step::Connected(r) => {
                    self.connecting = None;
                    self.connected(r).await;
                }
            }
        }
    }

    fn publish(&self, f: impl FnOnce(&mut GlueStatus)) {
        self.status.send_modify(f);
    }

    fn count(&self, f: impl FnOnce(&mut GlueCounters)) {
        self.status.send_modify(|s| f(&mut s.counters));
    }

    /// Runs one backend call. A backend that does not answer in time counts as lost.
    async fn bounded<T>(
        &self,
        limit: Duration,
        call: BoxFuture<'_, Result<T, ClipboardError>>,
    ) -> Result<T, ClipboardError> {
        let mut stop = self.stop.clone();
        let stopping = async {
            let _ = stop.wait_for(|s| *s).await;
            tokio::time::sleep(STOP_GRACE).await;
        };
        tokio::select! {
            biased;
            r = tokio::time::timeout(limit, call) => {
                r.unwrap_or_else(|_| Err(ClipboardError::Lost("no answer in time".into())))
            }
            () = stopping => Err(ClipboardError::Lost("stopping".into())),
        }
    }

    async fn stop_backend(&mut self) {
        if let Some(h) = self.connecting.take() {
            h.abort();
        }
        self.last_submitted = None;
        self.await_own = None;
        if let Some(r) = self.run.take() {
            shut_down(r.backend.as_ref()).await;
        }
        self.owned = false;
        self.last_sel = None;
    }

    fn schedule_retry(&mut self) {
        self.next_connect = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(self.policy.max);
    }

    fn notify_outage(&mut self, backend: &str) {
        if !self.outage_notified {
            self.outage_notified = true;
            self.notifier.notify(Notification::BackendUnavailable {
                backend: backend.to_owned(),
            });
        }
    }

    async fn connect(&mut self) {
        let Some(connector) = self.connector.clone() else {
            self.next_connect = None;
            return;
        };
        self.next_connect = None;
        self.publish(|s| s.state = BackendState::Connecting);
        self.connecting = Some(tokio::spawn(async move { connector.connect().await }));
    }

    async fn connected(&mut self, result: ConnectResult) {
        match result {
            Ok(c) => {
                let Some(events) = c.backend.take_events() else {
                    let e = ConnectError {
                        backend: c.name.clone(),
                        reason: "the backend's events were already taken".into(),
                        retry: true,
                        denied: false,
                    };
                    shut_down(c.backend.as_ref()).await;
                    self.connect_failed(e);
                    return;
                };
                self.connects += 1;
                let restart = self.connects > 1;
                tracing::info!(backend = %c.name, degraded = c.degraded, "clipboard backend running");
                self.outage_notified = false;
                self.owned = false;
                self.last_sel = None;
                self.last_submitted = None;
                self.run = Some(Running {
                    backend: c.backend,
                    events,
                    since: Instant::now(),
                });
                self.publish(|s| {
                    s.state = BackendState::Running;
                    s.backend = Some(c.name);
                    s.degraded = c.degraded;
                    if restart {
                        s.counters.restarts += 1;
                    }
                });
                if let Some((clip, at)) = self.kept.take()
                    && at.elapsed() < KEEP_FOR
                {
                    self.apply(clip, at).await;
                }
            }
            Err(e) => self.connect_failed(e),
        }
    }

    fn connect_failed(&mut self, e: ConnectError) {
        tracing::warn!(backend = %e.backend, reason = %e.reason, retry = e.retry,
            "clipboard backend unavailable");
        if e.denied {
            self.notifier.notify(Notification::ClipboardStopped);
        } else {
            self.notify_outage(&e.backend);
        }
        self.publish(|s| {
            s.state = if e.denied {
                BackendState::Denied
            } else {
                BackendState::Unavailable
            };
            s.backend = Some(e.backend.clone());
            s.degraded = false;
            s.last_error = Some(e.reason.clone());
        });
        if e.retry {
            self.schedule_retry();
        }
    }

    /// Lets go of the running backend. False: there was none, or the glue is stopping.
    async fn drop_backend(&mut self) -> bool {
        let Some(r) = self.run.take() else {
            return false;
        };
        if r.since.elapsed() >= self.policy.stable {
            self.backoff = self.policy.initial;
        }
        shut_down(r.backend.as_ref()).await;
        self.orphan |= self.owned && self.last_written.is_some_and(|w| w.sensitive);
        self.owned = false;
        self.last_sel = None;
        !*self.stop.borrow()
    }

    /// The screen is locked: connect again, which waits for the unlock. No fault.
    async fn locked(&mut self) {
        if !self.drop_backend().await {
            return;
        }
        tracing::info!("screen locked; the clipboard comes back after the unlock");
        self.backoff = self.policy.initial;
        self.next_connect = Some(Instant::now());
        self.publish(|s| {
            s.state = BackendState::Connecting;
            s.last_error = None;
        });
    }

    async fn stopped_by_user(&mut self) {
        if !self.drop_backend().await {
            return;
        }
        tracing::info!("clipboard access stopped by the user");
        self.kept = None;
        self.notifier.notify(Notification::ClipboardStopped);
        self.publish(|s| {
            s.state = BackendState::Stopped;
            s.last_error = Some(STOPPED.into());
        });
    }

    async fn lost(&mut self, reason: String) {
        if !self.drop_backend().await {
            return;
        }
        let name = self.status.borrow().backend.clone().unwrap_or_default();
        tracing::warn!(backend = %name, %reason, "clipboard backend lost; reconnecting");
        self.notify_outage(&name);
        self.publish(|s| {
            s.state = BackendState::Unavailable;
            s.last_error = Some(reason);
        });
        self.schedule_retry();
    }

    async fn on_event(&mut self, e: Option<ClipboardEvent>) {
        match e {
            None => self.lost("the event channel closed".into()).await,
            Some(ClipboardEvent::Lost(r)) => self.lost(r).await,
            Some(ClipboardEvent::Locked) => self.locked().await,
            Some(ClipboardEvent::Stopped) => self.stopped_by_user().await,
            Some(ClipboardEvent::Failed(r)) => {
                tracing::debug!(reason = %r, "clipboard backend fault");
                self.count(|c| c.backend_faults += 1);
            }
            // Informational only (ADR 0011 #36): ownership comes from Selection events.
            Some(ClipboardEvent::Cancelled) => {}
            Some(ClipboardEvent::Selection(sel)) => self.on_selection(sel).await,
        }
    }

    async fn on_selection(&mut self, sel: SelectionEvent) {
        self.owned = sel.own_marker && self.last_written.is_some();
        self.last_sel = Some(sel.clone());
        if sel.initial {
            // State, not a copy (layer c).
            if std::mem::take(&mut self.missed_clear) {
                self.clear_missed().await;
            }
            return;
        }
        if sel.own_marker {
            // Layer a: written by Nibble Link.
            self.await_own = None;
            self.count(|c| c.echo_marker += 1);
            return;
        }
        if self.await_own.is_some_and(|t| Instant::now() < t) {
            tracing::debug!("event about the replaced owner, before our own: ignored");
            return;
        }
        if !sel.mimes.is_empty() {
            // The user copied something newer than what is kept.
            self.kept = None;
        }
        // Before the read, which takes time.
        let repeat = Instant::now() < self.repeats_until;
        if sel.mimes.is_empty() {
            self.repeats_until = Instant::now() + REPEAT_WINDOW;
        }
        let Some(kind) = self.kind_of(&sel) else {
            return;
        };
        if self.settings.paused {
            self.count(|c| c.ignored_paused += 1);
            return;
        }
        if sel.sensitive && !self.settings.sync_sensitive {
            tracing::debug!("skipping a password-manager copy (not read)");
            self.count(|c| c.skipped_sensitive += 1);
            return;
        }
        match self.read_current(kind).await {
            Ok(read) => {
                if names_files(&sel, &read.content) {
                    tracing::debug!("a copy of files: their paths mean nothing elsewhere");
                    return;
                }
                if repeat && self.last_submitted == Some(hash(read.content.bytes())) {
                    // The portal's stale re-send or a clipboard manager: peers have it.
                    self.count(|c| c.duplicate_skipped += 1);
                    return;
                }
                let _ = self.submit(read, ClipSource::Auto);
            }
            Err(SendNowError::TooLarge { max }) => {
                tracing::info!(max, ?kind, "local copy larger than the limit; not synced");
                self.count(|c| c.too_large += 1);
            }
            Err(SendNowError::OwnItem) => self.count(|c| c.echo_hash += 1),
            Err(SendNowError::Sensitive) => {
                tracing::debug!("the read found a password-manager copy: dropped");
                self.count(|c| c.skipped_sensitive += 1);
            }
            Err(SendNowError::Changed) => {
                tracing::debug!("the clipboard changed during the read; waiting for its event");
                self.count(|c| c.changed_during_read += 1);
            }
            Err(e) => tracing::debug!(error = %e, "local copy not read"),
        }
    }

    /// What of this selection is synced: its text, else its image.
    fn kind_of(&self, sel: &SelectionEvent) -> Option<Kind> {
        if sel.text_mime().is_some() {
            Some(Kind::Text)
        } else {
            (self.settings.image_cap > 0 && sel.image_mime().is_some()).then_some(Kind::Image)
        }
    }

    /// Read the current selection with the cap and decide from what was read: our marker and layer b
    /// of the echo check, then the sensitivity rule. `self.settings` cannot change meanwhile: this
    /// task applies them, between commands.
    async fn read_current(&mut self, kind: Kind) -> Result<Read, SendNowError> {
        let Some(r) = &self.run else {
            return Err(SendNowError::NoBackend);
        };
        let backend = r.backend.clone();
        let cap = match kind {
            Kind::Text => self.settings.text_cap,
            Kind::Image => self.settings.image_cap,
        };
        let call = Box::pin(read_kind(backend.as_ref(), kind, cap));
        match self.bounded(READ_TIMEOUT, call).await {
            Ok(read) => {
                if read.own_marker
                    || self
                        .last_written
                        .is_some_and(|w| w.hash == hash(read.content.bytes()))
                {
                    return Err(SendNowError::OwnItem);
                }
                if read.sensitive && !self.settings.sync_sensitive {
                    return Err(SendNowError::Sensitive);
                }
                Ok(read)
            }
            Err(ClipboardError::Changed) => Err(SendNowError::Changed),
            Err(ClipboardError::TooLarge { .. }) => Err(SendNowError::TooLarge { max: cap }),
            Err(ClipboardError::Empty | ClipboardError::NoText | ClipboardError::NoImage) => {
                Err(SendNowError::Empty)
            }
            Err(ClipboardError::Lost(r)) => {
                self.lost(r).await;
                Err(SendNowError::NoBackend)
            }
            Err(e) => Err(SendNowError::Clipboard(e.to_string())),
        }
    }

    fn submit(&mut self, read: Read, source: ClipSource) -> SubmitResult {
        let Read {
            content, sensitive, ..
        } = read;
        let len = content.bytes().len();
        let content_hash = hash(content.bytes());
        let clip = LocalClip {
            content,
            sensitivity: if sensitive {
                Sensitivity::Sensitive
            } else {
                Sensitivity::Normal
            },
            source,
            own_write: false,
            excluded_from_remote: false,
        };
        let r = self.sink.submit_local_clip(clip);
        match r {
            SubmitResult::Queued => {
                self.kept = None;
                self.last_submitted = Some(content_hash);
                self.repeats_until = Instant::now() + REPEAT_WINDOW;
                // The clipboard holds something else now: a copy of the received item is news.
                self.last_written = None;
                tracing::debug!(len, ?source, "local copy submitted");
                self.count(|c| c.captured += 1);
                let _ = self.events.send(GlueEvent::Captured { len });
            }
            SubmitResult::Skipped(reason) => {
                tracing::debug!(len, ?reason, "local copy not synced");
                self.count(|c| c.rejected_by_core += 1);
            }
        }
        r
    }

    async fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Remote(clip) => self.apply(clip, Instant::now()).await,
            Cmd::ForgetFrom(peer) => {
                if self.kept.as_ref().is_some_and(|(c, _)| c.from == peer) {
                    self.kept = None;
                }
            }
            Cmd::Clear(clear) => self.clear(clear).await,
            Cmd::Settings(s) => {
                // Only here is it certain that no older copy is submitted afterwards: this task
                // submits them, between commands.
                if s.paused && !self.settings.paused {
                    self.sink.forget_own(false);
                } else if !s.sync_sensitive && self.settings.sync_sensitive {
                    self.sink.forget_own(true);
                }
                self.settings = s;
                let kept_image =
                    |(c, _): &(RemoteClip, Instant)| matches!(c.content, Content::Image { .. });
                if s.paused || s.image_cap == 0 && self.kept.as_ref().is_some_and(kept_image) {
                    self.kept = None;
                }
                self.publish(|st| st.paused = s.paused);
            }
            Cmd::SendNow(reply) => {
                let r = self.send_now().await;
                let _ = reply.send(r);
            }
            Cmd::Reconnect => {
                self.stop_backend().await;
                self.backoff = self.policy.initial;
                if self.connector.is_some() {
                    self.next_connect = Some(Instant::now());
                }
            }
            Cmd::Shutdown(_) => unreachable!("handled in run"),
        }
    }

    async fn apply(&mut self, clip: RemoteClip, arrived: Instant) {
        let id = clip.id;
        // Whatever happens to this one, an older one is stale now.
        self.kept = None;
        if self.settings.paused {
            tracing::debug!(item = %id, "paused: received item not applied");
            self.count(|c| c.dropped_paused += 1);
            self.clear_superseded().await;
            return;
        }
        // A password must not wait in memory, nor an item whose TTL would be over. "Stop" means
        // that nothing is received, also not later.
        let no_access = matches!(
            self.status.borrow().state,
            BackendState::Stopped | BackendState::Denied
        );
        let keep =
            self.connector.is_some() && !no_access && !clip.sensitive && clip.ttl_seconds == 0;
        let Some(r) = &self.run else {
            tracing::info!(item = %id, kept = keep, "no clipboard backend: received item not applied");
            self.count(|c| c.apply_failed += 1);
            self.missed_clear |= self.orphan;
            if keep {
                self.kept = Some((clip, arrived));
            }
            return;
        };
        let backend = r.backend.clone();
        let written = Written {
            hash: hash(clip.content.bytes()),
            id,
            sensitive: clip.sensitive,
            image: matches!(clip.content, Content::Image { .. }),
        };
        let len = clip.content.bytes().len();
        let opts = WriteOptions {
            marker: Some(clip.origin_marker()),
            sensitive: clip.sensitive,
        };
        let again = keep.then(|| clip.clone());
        // Set before writing: the marker event is processed after this returns anyway, and a
        // backend that loses the marker still hits layer b.
        let previous = self.last_written.replace(written);
        let write = match clip.content {
            Content::Text(text) => backend.write_text(text, opts),
            Content::Image { format, data } => backend.write_image(format.mime(), data, opts),
        };
        match self.bounded(WRITE_TIMEOUT, write).await {
            Ok(()) => {
                tracing::debug!(item = %id, len, sensitive = clip.sensitive, "received item applied");
                self.owned = true;
                self.orphan = false;
                self.missed_clear = false;
                self.last_submitted = None;
                self.await_own = Some(Instant::now() + OWN_EVENT_WAIT);
                self.count(|c| c.applied += 1);
                let _ = self.events.send(GlueEvent::Applied {
                    id,
                    from: clip.from,
                });
            }
            Err(e) => {
                self.last_written = previous;
                tracing::warn!(item = %id, error = %e, "received item not applied");
                self.count(|c| c.apply_failed += 1);
                // The session may just be closing; its end and the next backend follow.
                self.kept = again.map(|c| (c, arrived));
                if let ClipboardError::Lost(r) = e {
                    self.lost(r).await;
                } else {
                    self.clear_superseded().await;
                }
            }
        }
    }

    /// A newer item was received but not written. It took the place of the TTL clear of the one
    /// before (05 §5.8), so a password of ours that is still on the clipboard goes now.
    async fn clear_superseded(&mut self) {
        if self.orphan {
            return self.clear_orphan().await;
        }
        let ours = self.owned && self.last_written.is_some_and(|w| w.sensitive);
        let Some(r) = self.run.as_ref().filter(|_| ours) else {
            return;
        };
        let backend = r.backend.clone();
        self.clear_ours(backend.as_ref()).await;
    }

    async fn clear(&mut self, clear: ClearClip) {
        let id = clear.id;
        if self.orphan && self.last_written.is_some_and(|w| w.id == id) {
            return self.clear_orphan().await;
        }
        let ours = self.last_written.filter(|w| self.owned && w.id == id);
        let (Some(r), Some(written)) = (self.run.as_ref(), ours) else {
            tracing::debug!(item = %id, "TTL elapsed; the clipboard no longer holds the item");
            return;
        };
        let backend = r.backend.clone();
        let (kind, cap) = self.read_back(written);
        let read = Box::pin(read_kind(backend.as_ref(), kind, cap));
        match self.bounded(READ_TIMEOUT, read).await {
            Ok(t) if t.own_marker && clear.matches_content(&t.content) => {}
            Err(ClipboardError::Lost(r)) => return self.lost(r).await,
            Ok(_) | Err(_) => {
                tracing::debug!(item = %id, "TTL elapsed; content changed, not cleared");
                return;
            }
        }
        self.clear_ours(backend.as_ref()).await;
    }

    /// How to read back what we wrote. An image also when images were switched off since.
    fn read_back(&self, written: Written) -> (Kind, usize) {
        if written.image {
            (Kind::Image, DEFAULT_MAX_IMAGE_BYTES as usize)
        } else {
            (Kind::Text, self.settings.text_cap)
        }
    }

    /// Clears the orphaned password now, or with the initial event of the next backend: only
    /// then can the clipboard be read.
    async fn clear_orphan(&mut self) {
        if self.run.is_some() && self.last_sel.is_some() {
            self.clear_missed().await;
        } else {
            self.missed_clear = true;
        }
    }

    /// Replaces our password with an empty text if the clipboard still holds it. Its source went
    /// with the old backend, so `clear` would refuse.
    async fn clear_missed(&mut self) {
        let Some(written) = self.last_written else {
            return;
        };
        let Some(r) = &self.run else {
            return;
        };
        let backend = r.backend.clone();
        let (kind, cap) = self.read_back(written);
        let read = Box::pin(read_kind(backend.as_ref(), kind, cap));
        match self.bounded(READ_TIMEOUT, read).await {
            Ok(t) if hash(t.content.bytes()) == written.hash => {}
            Err(ClipboardError::Lost(r)) => return self.lost(r).await,
            Ok(_) | Err(_) => return,
        }
        let opts = WriteOptions {
            marker: Some(written.id.to_string()),
            sensitive: false,
        };
        let write = backend.write_text(String::new(), opts);
        match self.bounded(WRITE_TIMEOUT, write).await {
            Ok(()) => {
                self.orphan = false;
                self.await_own = Some(Instant::now() + OWN_EVENT_WAIT);
                self.count(|c| c.cleared += 1);
            }
            Err(ClipboardError::Lost(r)) => self.lost(r).await,
            Err(e) => tracing::info!(error = %e, "clear not possible"),
        }
    }

    /// Clears what we wrote last, if our source still owns the selection.
    async fn clear_ours(&mut self, backend: &dyn ClipboardBackend) {
        match self.bounded(WRITE_TIMEOUT, backend.clear()).await {
            Ok(true) => {
                tracing::debug!("received item cleared");
                self.owned = false;
                self.count(|c| c.cleared += 1);
            }
            Ok(false) => tracing::debug!("another owner, not cleared"),
            Err(ClipboardError::Lost(r)) => self.lost(r).await,
            Err(e) => tracing::info!(error = %e, "clear not possible"),
        }
    }

    async fn send_now(&mut self) -> Result<(), SendNowError> {
        if self.run.is_none() {
            return Err(SendNowError::NoBackend);
        }
        // Without the MIME list (no event since attach yet) sensitivity is unknown: refuse
        // rather than risk sending a password-manager item.
        let Some(sel) = self.last_sel.clone() else {
            return Err(SendNowError::Empty);
        };
        if sel.own_marker {
            return Err(SendNowError::OwnItem);
        }
        let Some(kind) = self.kind_of(&sel) else {
            return Err(SendNowError::Empty);
        };
        if sel.sensitive && !self.settings.sync_sensitive {
            return Err(SendNowError::Sensitive);
        }
        let read = match self.read_current(kind).await {
            Err(SendNowError::Changed) => self.read_current(kind).await?,
            r => r?,
        };
        match self.submit(read, ClipSource::Manual) {
            SubmitResult::Queued => Ok(()),
            SubmitResult::Skipped(r) => Err(SendNowError::Skipped(r)),
        }
    }
}
