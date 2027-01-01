// SPDX-License-Identifier: GPL-3.0-or-later
//! GNOME backend: `org.freedesktop.portal.RemoteDesktop` + `org.freedesktop.portal.Clipboard`
//! through `ashpd` (feature `portal`; ADR 0004, accepted for GNOME by ADR 0011 #6).
//!
//! # Session
//!
//! [`PortalBackend::connect`] runs `CreateSession`, `SelectDevices` (**keyboard only**,
//! `persist_mode=2`, the stored restore token), `RequestClipboard` and `Start`. `Start` shows the
//! GNOME dialog ("Allow Remote Interaction", the portal's wording for the grant a clipboard
//! session needs) the first time; with a valid token it returns without a dialog. **The backend
//! never calls a `Notify*` method: no input is ever injected.** The newest restore token is handed
//! to the caller's [`RestoreTokenStore`] after every `Start`. Tokens are secrets: never logged,
//! never in `Debug` output.
//!
//! # End of the session
//!
//! A screen lock and GNOME's "stop sharing" button both close the session. The screen saver
//! (`org.gnome.ScreenSaver`) tells them apart: [`ClipboardEvent::Locked`] or
//! [`ClipboardEvent::Stopped`] (also without a screen saver). A portal that goes away is
//! [`ClipboardEvent::Lost`].
//!
//! # Consent events
//!
//! [`ConsentEvent`]s go to the caller's hook so the daemon can raise a re-consent notification:
//! `Requested` (no token, a dialog is expected), `Revoked` (a stored token did not restore
//! within [`RESTORE_FAST`]: the old grant is gone and the portal is asking again; the stale token
//! is cleared), then `Granted` or `Denied` (cancelled, or "Allow Clipboard Access" off; the token
//! is cleared and `connect` returns an error: no retry loop here, the daemon decides). Timing is
//! the signal because the portal does not say whether it asked (ADR 0004: restore 2 to 10 ms,
//! dialog 5 s and more).
//!
//! # Events
//!
//! The portal has no call that returns the state at attach, but Mutter announces an existing
//! owner once, with a `SelectionOwnerChanged` right after the session starts, and nothing if
//! there is none. So the `initial` event is held back: the first change within
//! [`INITIAL_WINDOW`] after `Start` is it, and without one an **empty** selection is sent when
//! the window ends. A change that says our session is the owner is never taken for the initial
//! one (we wrote in the window). A real copy within the window is taken for state and not synced.
//! Every later change is a normal one.
//! `SelectionOwnerChanged` is parsed from the raw message (ashpd 0.14.3's typed stream drops
//! GNOME 48's `(as)` MIME list). `session_is_owner = true` sets `own_marker` even if the marker
//! MIME is not in the list (our own `SetSelection`); a non-owner event after our source was
//! confirmed yields `Cancelled` and drops the source. GNOME may send an empty event and then a
//! stale one with the previous text when an owner exits: de-duplication by content hash is the
//! daemon's job, this backend passes both on. `SelectionRead` after a vanished owner
//! can fail (`EAGAIN`): reported as a normal read error.
//!
//! # Reading and clearing
//!
//! `SelectionRead` does not say which offer it read, so the text is dropped (`Changed`) if an owner
//! change was reported since before the call; one that is on its way gets [`CHANGE_SETTLE`] to
//! arrive. Mutter refuses to read the session's own selection, and xdg-desktop-portal-gnome 48
//! crashes on that answer, so our own text is taken from memory.
//!
//! Mutter's clipboard manager keeps a copy of every text and offers it again when the owner goes
//! away. An empty (or missing) MIME list therefore brings a password back, without its hint. So
//! `clear` offers an empty text, which also replaces Mutter's copy (seen with GNOME 48.7).
//! `shutdown` does the same with a password of ours. `Drop` cannot wait for it: a backend that is
//! dropped without `shutdown` leaves its last text in Mutter's copy.
//!
//! # Passwords in Mutter's copy
//!
//! The copy has one MIME type: `text/plain;charset=utf-8`, or `text/plain` if the owner did not
//! offer the former (an image comes back as that image type). Every new owner replaces it, also one
//! whose content Mutter does not keep. A password manager that clears the clipboard or exits so
//! brings its password back as ordinary text. Therefore an offer of exactly one of those two types
//! is reported as `sensitive`, in the event and in [`ReadText`], unless the last text offer before
//! it had no hint. Nothing seen yet counts as a password. The cost: a program that offers only that
//! one type is skipped after a password and after connecting, until a text with more types is
//! copied.
//!
//! # Serving
//!
//! `SelectionTransfer(mime, serial)` is answered at once from a separate task (bounded by
//! [`MAX_SERVES`], each with a total timeout): `SelectionWrite`, write the bytes, then
//! `SelectionWriteDone(success)`. Unknown MIMEs, transfers with no source (stale) and a full
//! serve queue get `SelectionWriteDone(false)`. The event loop never waits for a reader.

mod api;

use std::fmt;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use self::api::{AshpdApi, OwnerChange, PortalApi, PortalSignal, StartError};
use crate::backend::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, EVENT_CHANNEL_CAPACITY, ReadImage,
    ReadText, SelectionEvent, WriteOptions,
};
use crate::detect::BackendKind;
use crate::limits::decode_text;
use crate::mime::{
    self, MARKER_MIME, SENSITIVE_HINT_MIME, SENSITIVE_HINT_VALUE, TEXT_MIMES_WRITE, TEXT_UTF8_MIME,
    best_image_mime, best_text_mime,
};
use crate::outbox::Outbox;

/// How long after `Start` the first `SelectionOwnerChanged` is the state at attach.
pub const INITIAL_WINDOW: Duration = Duration::from_secs(1);
/// A `Start` with a stored token that takes longer than this is assumed to be showing a dialog.
pub const RESTORE_FAST: Duration = Duration::from_millis(1500);
/// Maximum number of concurrently served `SelectionTransfer` requests.
pub const MAX_SERVES: usize = 4;
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const SERVE_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after the portal closed the session a screen lock may still be reported.
const LOCK_REPORT_WAIT: Duration = Duration::from_secs(2);
/// Time allowed for replacing a password of ours at `shutdown`.
const SHUTDOWN_CLEAR_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a read waits for the signal of a change that happened before it. The portal sends that
/// signal before the answer, so this only covers its way through our own tasks and an XWayland
/// owner that changed during the read.
const CHANGE_SETTLE: Duration = Duration::from_millis(100);
/// Time allowed for the portal to hand out the fd of a read or write.
const FD_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the portal restore token lives. Synchronous and quick; the daemon adapts its
/// `SecretStore`. The token is a secret (a grant of remote interaction for any process that
/// presents it): implementations must not log it.
pub trait RestoreTokenStore: Send + Sync {
    /// The stored token, if any.
    fn load(&self) -> Option<String>;
    /// Replaces the stored token (called after every successful `Start`).
    fn store(&self, token: &str);
    /// Forgets the token (revoked or denied).
    fn clear(&self);
}

/// In-memory [`RestoreTokenStore`] for tests and tools. Not persistent.
#[derive(Default)]
pub struct MemoryTokenStore(Mutex<Option<String>>);

impl MemoryTokenStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// A store that already holds `token`.
    pub fn with_token(token: impl Into<String>) -> Self {
        Self(Mutex::new(Some(token.into())))
    }
}

impl fmt::Debug for MemoryTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let has = self.0.lock().map(|g| g.is_some()).unwrap_or(false);
        f.debug_struct("MemoryTokenStore")
            .field("token", &if has { "<redacted>" } else { "<none>" })
            .finish()
    }
}

impl RestoreTokenStore for MemoryTokenStore {
    fn load(&self) -> Option<String> {
        self.0.lock().expect("token mutex").clone()
    }
    fn store(&self, token: &str) {
        *self.0.lock().expect("token mutex") = Some(token.to_owned());
    }
    fn clear(&self) {
        *self.0.lock().expect("token mutex") = None;
    }
}

/// What the user was asked, reported to the `on_consent` hook of [`PortalBackend::connect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentEvent {
    /// No stored token: the portal will show its consent dialog. Tell the user why first.
    Requested,
    /// The consent was given (or restored silently). A new token was stored.
    Granted,
    /// The user cancelled, or turned clipboard access off. The token was cleared; `connect`
    /// fails.
    Denied,
    /// A stored token did not restore quickly: the earlier grant was revoked and the portal asks
    /// again. The stale token was cleared. `Granted` or `Denied` follows.
    Revoked,
}

type ConsentHook = Arc<dyn Fn(ConsentEvent) + Send + Sync>;

struct Source {
    /// (MIME, bytes) for every offered MIME.
    items: Vec<(String, Arc<[u8]>)>,
    /// We saw `session_is_owner = true` for it.
    confirmed: bool,
}

impl Source {
    fn get(&self, mime: &str) -> Option<Arc<[u8]>> {
        self.items
            .iter()
            .find(|(m, _)| mime::offers(std::slice::from_ref(m), mime))
            .map(|(_, d)| Arc::clone(d))
    }
}

/// Whether this may be the copy that Mutter's clipboard manager offers after an owner went away
/// (module docs).
fn is_mutter_copy(mimes: &[String]) -> bool {
    matches!(mimes, [m] if m == TEXT_UTF8_MIME || m == "text/plain")
}

#[derive(Default)]
struct Shared {
    source: Option<Source>,
    /// MIME list of the most recent `SelectionOwnerChanged`.
    current_mimes: Vec<String>,
    /// `session_is_owner` of that change.
    session_owns: bool,
    /// `sensitive` of the event for that change.
    current_sensitive: bool,
    /// The last text offer that was not Mutter's copy had no password hint, so a copy is safe.
    /// False until one was seen.
    copy_is_safe: bool,
    /// The last image offer that was not Mutter's copy had a password hint.
    image_hinted: bool,
    lost: Option<String>,
    stopped: bool,
}

impl Shared {
    /// Maps a `SelectionOwnerChanged` to the event and whether our source was cancelled.
    fn on_owner_changed(&mut self, c: OwnerChange) -> (ClipboardEvent, bool) {
        let owner = c.session_is_owner == Some(true);
        let mut ev = SelectionEvent::new(c.mimes.clone(), false);
        if owner {
            // Our own SetSelection: the marker may be missing from a short list, ownership wins.
            ev.own_marker = true;
        }
        let hint = ev.sensitive
            || owner
                && self
                    .source
                    .as_ref()
                    .is_some_and(|s| s.get(SENSITIVE_HINT_MIME).is_some());
        // Images: only a copy that follows a hinted image counts. Unlike text, nothing seen yet
        // is no password, or every screenshot (one type) would be skipped.
        let image_copy = !owner && c.mimes.len() == 1 && ev.image_mime().is_some();
        if hint {
            self.copy_is_safe = false;
            if ev.image_mime().is_some() {
                self.image_hinted = true;
            }
        } else if !owner && is_mutter_copy(&ev.mimes) {
            ev.sensitive = !self.copy_is_safe;
        } else if image_copy {
            ev.sensitive = self.image_hinted;
        } else if ev.text_mime().is_some() {
            self.copy_is_safe = true;
        } else if ev.image_mime().is_some() {
            self.image_hinted = false;
        }
        self.current_sensitive = ev.sensitive;
        self.current_mimes = c.mimes;
        self.session_owns = owner;
        let mut cancelled = false;
        if owner {
            if let Some(src) = self.source.as_mut() {
                src.confirmed = true;
            }
        } else if self.source.as_ref().is_some_and(|s| s.confirmed) {
            // Someone else (or nobody) owns it now. Before our own event was seen, a non-owner
            // event may still be about the previous owner and must not drop a fresh source.
            self.source = None;
            cancelled = true;
        }
        (ClipboardEvent::Selection(ev), cancelled)
    }

    fn data_for(&self, mime: &str) -> Option<Arc<[u8]>> {
        self.source.as_ref()?.get(mime)
    }
}

struct Inner {
    api: Arc<dyn PortalApi>,
    shared: Mutex<Shared>,
    /// Raised, with `shared` locked, on every `SelectionOwnerChanged`.
    changes: watch::Sender<()>,
    serves: Arc<Semaphore>,
    /// Serialises `write_text`, `clear` and `shutdown`.
    write_lock: tokio::sync::Mutex<()>,
    rx: Mutex<Option<mpsc::Receiver<ClipboardEvent>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

/// The GNOME portal clipboard backend. See the [module docs](self).
pub struct PortalBackend {
    inner: Arc<Inner>,
}

impl fmt::Debug for PortalBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortalBackend").finish_non_exhaustive()
    }
}

impl PortalBackend {
    /// Opens the portal session (see the module docs). Needs a tokio runtime and a session bus
    /// with the portals. Awaits the user's decision when a dialog is shown (no timeout: drop the
    /// future to give up). While the screen is locked, waits for the unlock first: GNOME gives
    /// out no session then. `on_consent` is called inline, keep it short.
    ///
    /// # Errors
    ///
    /// `Backend` if the portal is missing, consent is denied or `Start` fails.
    pub async fn connect(
        store: Arc<dyn RestoreTokenStore>,
        on_consent: Arc<dyn Fn(ConsentEvent) + Send + Sync>,
    ) -> Result<Self, ClipboardError> {
        let api = AshpdApi::new().await.map_err(ClipboardError::Backend)?;
        Self::connect_with(Arc::new(api), store, on_consent).await
    }

    async fn connect_with(
        api: Arc<dyn PortalApi>,
        store: Arc<dyn RestoreTokenStore>,
        on_consent: ConsentHook,
    ) -> Result<Self, ClipboardError> {
        api.wait_screen(false).await;
        let token = store.load();
        if token.is_none() {
            on_consent(ConsentEvent::Requested);
        }
        let res = {
            let mut start = api.start(token.clone());
            if token.is_some() {
                match timeout(RESTORE_FAST, &mut start).await {
                    Ok(r) => r,
                    Err(_) => {
                        store.clear();
                        on_consent(ConsentEvent::Revoked);
                        start.await
                    }
                }
            } else {
                start.await
            }
        };
        let (started, signals) = match res {
            Ok(v) => v,
            Err(StartError::Denied) => {
                store.clear();
                on_consent(ConsentEvent::Denied);
                return Err(ClipboardError::Backend("portal consent denied".into()));
            }
            Err(StartError::Failed(e)) => return Err(ClipboardError::Backend(e)),
        };
        if !started.clipboard_enabled {
            api.close().await;
            store.clear();
            on_consent(ConsentEvent::Denied);
            return Err(ClipboardError::Backend(
                "portal did not enable clipboard access for the session".into(),
            ));
        }
        // Tokens may be single-use: always keep the newest.
        if let Some(t) = started.restore_token.as_deref() {
            store.store(t);
        }
        on_consent(ConsentEvent::Granted);

        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let inner = Arc::new(Inner {
            api,
            shared: Mutex::new(Shared::default()),
            changes: watch::Sender::new(()),
            serves: Arc::new(Semaphore::new(MAX_SERVES)),
            write_lock: tokio::sync::Mutex::new(()),
            rx: Mutex::new(Some(rx)),
            task: Mutex::new(None),
        });
        let handle = tokio::spawn(run(Arc::clone(&inner), signals, tx));
        *inner.task.lock().expect("task mutex") = Some(handle);
        Ok(Self { inner })
    }

    fn check_alive(&self) -> Result<(), ClipboardError> {
        let sh = self.inner.shared.lock().expect("shared mutex");
        match &sh.lost {
            Some(why) => Err(ClipboardError::Lost(why.clone())),
            None if sh.stopped => Err(ClipboardError::Lost("backend shut down".into())),
            None => Ok(()),
        }
    }

    /// Takes the selection with a new source: `body` as text, or as `image`. The caller holds
    /// the write lock.
    async fn offer(
        &self,
        body: Arc<[u8]>,
        image: Option<&'static str>,
        opts: WriteOptions,
    ) -> Result<(), ClipboardError> {
        let body_mimes = match &image {
            Some(mime) => std::slice::from_ref(mime),
            None => &TEXT_MIMES_WRITE,
        };
        let mut items: Vec<(String, Arc<[u8]>)> = body_mimes
            .iter()
            .map(|m| ((*m).to_owned(), Arc::clone(&body)))
            .collect();
        if let Some(marker) = opts.marker {
            items.push((MARKER_MIME.to_owned(), marker.into_bytes().into()));
        }
        if opts.sensitive {
            items.push((
                SENSITIVE_HINT_MIME.to_owned(),
                SENSITIVE_HINT_VALUE.as_bytes().into(),
            ));
        }
        let mimes: Vec<String> = items.iter().map(|(m, _)| m.clone()).collect();
        // Installed first: Mutter asks for the data right after SetSelection returns.
        self.inner.shared.lock().expect("shared mutex").source = Some(Source {
            items,
            confirmed: false,
        });
        if let Err(e) = self.inner.api.set_selection(mimes).await {
            self.inner.shared.lock().expect("shared mutex").source = None;
            return Err(be(e));
        }
        Ok(())
    }

    /// Replaces our item with an empty text (module docs). False: we have none. The caller holds
    /// the write lock.
    async fn empty_ours(&self) -> Result<bool, ClipboardError> {
        let marker = {
            let sh = self.inner.shared.lock().expect("shared mutex");
            let Some(src) = &sh.source else {
                return Ok(false);
            };
            src.get(MARKER_MIME)
                .map(|m| String::from_utf8_lossy(&m).into_owned())
        };
        let opts = WriteOptions {
            marker,
            sensitive: false,
        };
        self.offer(Arc::from(&[][..]), None, opts).await?;
        Ok(true)
    }
}

/// What [`PortalBackend::read_selection`] got.
struct Got {
    data: Vec<u8>,
    mimes: Vec<String>,
    /// The canonical name, for an image.
    image: Option<&'static str>,
    /// From our own source.
    own: bool,
    /// The event for this offer said so (Mutter's copy of a password has no hint).
    sensitive: bool,
}

impl PortalBackend {
    async fn read_selection(&self, max_bytes: usize, image: bool) -> Result<Got, ClipboardError> {
        self.check_alive()?;
        let (mimes, chosen, own, sensitive, mut changes) = {
            let sh = self.inner.shared.lock().expect("shared mutex");
            let mimes: Vec<String> = match &sh.source {
                Some(src) => src.items.iter().map(|(m, _)| m.clone()).collect(),
                // Ours, but the source is gone (a failed write): there is nothing to read.
                None if sh.session_owns => return Err(ClipboardError::Empty),
                None => sh.current_mimes.clone(),
            };
            let chosen = if image {
                best_image_mime(&mimes).map(|(m, canonical)| (m.to_owned(), Some(canonical)))
            } else {
                best_text_mime(&mimes).map(|m| (m.to_owned(), None))
            };
            let own = sh
                .source
                .as_ref()
                .and_then(|src| src.get(chosen.as_ref().map_or("", |(m, _)| m)));
            let sensitive = sh.source.is_none() && sh.current_sensitive;
            (
                mimes,
                chosen,
                own,
                sensitive,
                self.inner.changes.subscribe(),
            )
        };
        let none = if image {
            ClipboardError::NoImage
        } else {
            ClipboardError::NoText
        };
        let (mime, image) = chosen.ok_or(none)?;
        let is_own = own.is_some();
        let data = match own {
            Some(d) => crate::read_capped(&d[..], max_bytes)?,
            None => match self.read_offer(mime.clone(), max_bytes).await {
                // Mutter gives nothing for an image of an X11 app that is asked for right as
                // the app takes the clipboard. Asked again, it does.
                Err(ClipboardError::Io(_)) if image.is_some() => {
                    self.read_offer(mime, max_bytes).await?
                }
                r => r?,
            },
        };
        if timeout(CHANGE_SETTLE, changes.changed()).await.is_ok() {
            return Err(ClipboardError::Changed);
        }
        Ok(Got {
            data,
            mimes,
            image,
            own: is_own,
            sensitive,
        })
    }
}

impl PortalBackend {
    /// One `SelectionRead` transfer.
    async fn read_offer(&self, mime: String, max_bytes: usize) -> Result<Vec<u8>, ClipboardError> {
        let fd = timeout(FD_TIMEOUT, self.inner.api.selection_read(mime))
            .await
            .map_err(|_| ClipboardError::Backend("SelectionRead timed out".into()))?
            .map_err(be)?;
        read_fd_capped(fd, max_bytes).await
    }
}

impl Drop for PortalBackend {
    fn drop(&mut self) {
        let already = {
            let mut sh = self.inner.shared.lock().expect("shared mutex");
            std::mem::replace(&mut sh.stopped, true)
        };
        if let Some(t) = self.inner.task.lock().expect("task mutex").take() {
            t.abort();
        }
        if !already && let Ok(h) = tokio::runtime::Handle::try_current() {
            let api = Arc::clone(&self.inner.api);
            h.spawn(async move { api.close().await });
        }
    }
}

/// The event loop: signals in, events out. Never waits for a reader, a writer or room in the event
/// channel: the consumer may be waiting for a read, whose answer needs the signals to be drained.
async fn run(
    inner: Arc<Inner>,
    mut signals: mpsc::Receiver<PortalSignal>,
    tx: mpsc::Sender<ClipboardEvent>,
) {
    let mut outbox = Outbox::new(tx.clone());
    // Open until the initial event is out (module docs).
    let mut initial_by = Some(Instant::now() + INITIAL_WINDOW);
    let end = loop {
        let signal = tokio::select! {
            permit = tx.reserve(), if outbox.has_pending() => {
                let Ok(permit) = permit else { return };
                if let Some(ev) = outbox.take_pending() {
                    permit.send(ev);
                }
                continue;
            }
            s = signals.recv() => s,
            () = tokio::time::sleep_until(initial_by.unwrap_or_else(Instant::now)),
                if initial_by.is_some() =>
            {
                initial_by = None;
                outbox.push(empty_initial());
                continue;
            }
        };
        match signal {
            Some(PortalSignal::OwnerChanged(c)) => {
                let first = initial_by.take().is_some();
                let ours = c.session_is_owner == Some(true);
                let (mut ev, cancelled) = {
                    let mut sh = inner.shared.lock().expect("shared mutex");
                    inner.changes.send_replace(());
                    sh.on_owner_changed(c)
                };
                if first {
                    match &mut ev {
                        ClipboardEvent::Selection(s) if !ours => s.initial = true,
                        _ => outbox.push(empty_initial()),
                    }
                }
                outbox.push(ev);
                if cancelled {
                    outbox.push(ClipboardEvent::Cancelled);
                }
                if tx.is_closed() {
                    return;
                }
            }
            Some(PortalSignal::Transfer { mime, serial }) => {
                let data = inner.shared.lock().expect("shared mutex").data_for(&mime);
                let permit = Arc::clone(&inner.serves).try_acquire_owned().ok();
                let api = Arc::clone(&inner.api);
                let weak = tx.downgrade();
                tokio::spawn(async move {
                    let out = match (data, permit) {
                        (Some(d), Some(_permit)) => serve(api.as_ref(), serial, &d).await,
                        (None, _) => Err("transfer for an unknown MIME or without a source".into()),
                        (_, None) => Err("too many concurrent transfers".into()),
                    };
                    let ok = out.is_ok();
                    let _ = api.selection_write_done(serial, ok).await;
                    if let Err(e) = out
                        && let Some(tx) = weak.upgrade()
                    {
                        let _ = tx.try_send(ClipboardEvent::Failed(format!("serving a read: {e}")));
                    }
                });
            }
            Some(PortalSignal::Closed) => break None,
            Some(PortalSignal::Gone) => break Some("the portal went away".to_owned()),
            None => break Some("portal signal stream ended".to_owned()),
        }
    };
    let (last, why) = match end {
        Some(why) => (ClipboardEvent::Lost(why.clone()), why),
        // GNOME closes the session on a screen lock and on its stop button. It does not say
        // which, and the lock may be reported after the close.
        None => match timeout(LOCK_REPORT_WAIT, inner.api.wait_screen(true)).await {
            Ok(()) => (ClipboardEvent::Locked, "the screen was locked".to_owned()),
            Err(_) => (ClipboardEvent::Stopped, "sharing was stopped".to_owned()),
        },
    };
    let stopped = {
        let mut sh = inner.shared.lock().expect("shared mutex");
        sh.source = None;
        if sh.stopped {
            true
        } else {
            sh.lost = Some(why);
            false
        }
    };
    if !stopped {
        if initial_by.is_some() {
            outbox.push(empty_initial());
        }
        if let Some(ev) = outbox.take_pending() {
            let _ = tx.send(ev).await;
        }
        let _ = tx.send(last).await;
    }
}

/// The initial event when the portal announced no owner.
fn empty_initial() -> ClipboardEvent {
    ClipboardEvent::Selection(SelectionEvent::new(Vec::new(), true))
}

async fn serve(api: &dyn PortalApi, serial: u32, data: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + SERVE_TOTAL_TIMEOUT;
    let fd = timeout(FD_TIMEOUT, api.selection_write(serial))
        .await
        .map_err(|_| "SelectionWrite timed out".to_owned())??;
    timeout_at(deadline, write_all_fd(fd, data))
        .await
        .map_err(|_| "writing timed out".to_owned())?
        .map_err(|e| format!("write: {e}"))
}

fn is_fifo(fd: &OwnedFd) -> bool {
    fd.try_clone()
        .and_then(|fd| File::from(fd).metadata())
        .map(|m| m.file_type().is_fifo())
        .unwrap_or(false)
}

/// Writes `data` to the fd without ever blocking a runtime thread (pipes: non-blocking I/O;
/// anything else: a blocking thread, bounded by the caller's timeout).
async fn write_all_fd(fd: OwnedFd, data: &[u8]) -> std::io::Result<()> {
    if is_fifo(&fd) {
        let mut tx = pipe::Sender::from_owned_fd(fd)?;
        tx.write_all(data).await?;
        tx.flush().await
    } else {
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut f = File::from(fd);
            f.write_all(&data)?;
            f.flush()
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

/// Reads at most `max` bytes (`TooLarge` beyond; at most `max + 1` are buffered) with an idle and
/// a total timeout, so a hung source cannot hang us. Same cap semantics as
/// [`crate::read_capped`].
async fn read_fd_capped(fd: OwnedFd, max: usize) -> Result<Vec<u8>, ClipboardError> {
    let io = |e: std::io::Error| ClipboardError::Io(e.to_string());
    if !is_fifo(&fd) {
        // Not a pipe: blocking read on a thread, only the total timeout applies.
        let job = tokio::task::spawn_blocking(move || crate::read_capped(File::from(fd), max));
        return match timeout(READ_TOTAL_TIMEOUT, job).await {
            Ok(r) => r.map_err(|e| ClipboardError::Io(e.to_string()))?,
            Err(_) => Err(ClipboardError::Io("read timed out".into())),
        };
    }
    let mut rx = pipe::Receiver::from_owned_fd(fd).map_err(io)?;
    let deadline = Instant::now() + READ_TOTAL_TIMEOUT;
    let limit = max.saturating_add(1);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < limit {
        let want = chunk.len().min(limit - buf.len());
        let idle = Instant::now() + READ_IDLE_TIMEOUT;
        let n = timeout_at(idle.min(deadline), rx.read(&mut chunk[..want]))
            .await
            .map_err(|_| ClipboardError::Io("read timed out".into()))?
            .map_err(io)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if buf.len() > max {
        return Err(ClipboardError::TooLarge { max_bytes: max });
    }
    Ok(buf)
}

fn be<E: fmt::Display>(e: E) -> ClipboardError {
    ClipboardError::Backend(e.to_string())
}

impl ClipboardBackend for PortalBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Portal
    }

    fn take_events(&self) -> Option<mpsc::Receiver<ClipboardEvent>> {
        self.inner.rx.lock().expect("rx mutex").take()
    }

    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>> {
        Box::pin(async move {
            let got = self.read_selection(max_bytes, false).await?;
            let text = decode_text(got.data)?;
            let mut read = ReadText::new(text, &got.mimes);
            read.own_marker |= got.own;
            read.sensitive |= got.sensitive;
            Ok(read)
        })
    }

    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>> {
        Box::pin(async move {
            let got = self.read_selection(max_bytes, true).await?;
            let mime = got.image.ok_or(ClipboardError::NoImage)?;
            let mut read = ReadImage::new(mime, got.data, &got.mimes)?;
            read.own_marker |= got.own;
            read.sensitive |= got.sensitive;
            Ok(read)
        })
    }

    fn write_image(
        &self,
        mime: &'static str,
        data: Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            self.check_alive()?;
            let _g = self.inner.write_lock.lock().await;
            self.offer(data, Some(mime), opts).await
        })
    }

    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            self.check_alive()?;
            let _g = self.inner.write_lock.lock().await;
            self.offer(text.into_bytes().into(), None, opts).await
        })
    }

    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>> {
        Box::pin(async move {
            self.check_alive()?;
            let _g = self.inner.write_lock.lock().await;
            self.empty_ours().await
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _g = self.inner.write_lock.lock().await;
            let password = {
                let sh = self.inner.shared.lock().expect("shared mutex");
                let src = sh.source.as_ref().filter(|_| !sh.stopped);
                src.is_some_and(|s| s.get(SENSITIVE_HINT_MIME).is_some())
            };
            if password {
                // On failure our copy is gone anyway; Mutter's may stay.
                let _ = timeout(SHUTDOWN_CLEAR_TIMEOUT, self.empty_ours()).await;
            }
            {
                let mut sh = self.inner.shared.lock().expect("shared mutex");
                if std::mem::replace(&mut sh.stopped, true) {
                    return;
                }
                sh.source = None;
            }
            if let Some(t) = self.inner.task.lock().expect("task mutex").take() {
                t.abort();
            }
            self.inner.api.close().await;
        })
    }
}

#[cfg(test)]
mod tests;
