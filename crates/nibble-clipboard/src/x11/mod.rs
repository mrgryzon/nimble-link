// SPDX-License-Identifier: GPL-3.0-or-later
//! X11 backend (XFixes + selection ownership), implementing [`ClipboardBackend`].
//!
//! # Threads
//!
//! One backend owns four short-lived-per-task threads, each with the connection it needs, so no
//! thread ever waits for a foreign client while another has work:
//!
//! - **event thread** (connection 1, owner window): XFixes owner changes, `SelectionClear`,
//!   serving `SelectionRequest` (TARGETS, TIMESTAMP, text, marker, hint) and INCR sends, advanced
//!   by `PropertyNotify`. It only does non-blocking requests. API calls on other threads share the
//!   connection (`RustConnection` is thread-safe).
//! - **targets worker** (connection 2): on each owner change asks the owner for TARGETS (2 s
//!   timeout) and emits the `Selection` event. Jobs that pile up behind a slow owner coalesce
//!   into the newest one, because a TARGETS query always reaches the current owner anyway.
//! - **reader** (connection 3, used by `read_text` under a mutex): TARGETS, the best text target,
//!   INCR, byte cap, then the owner and TARGETS again: a request always reaches the current owner,
//!   so a change in between gives `Changed`.
//! - **emitter**: forwards events from an unbounded queue into the bounded channel with
//!   `blocking_send`, so a daemon that is slow to drain never stalls serving.
//!
//! A fourth, tiny ticker thread wakes the event thread while INCR sends are pending, so dead
//! requestors time out.
//!
//! # Semantics worth knowing
//!
//! - PRIMARY is never selected, so it never produces events.
//! - `Selection` events list TARGETS atoms as names, minus the protocol-only `TARGETS`,
//!   `TIMESTAMP`, `MULTIPLE` and `SAVE_TARGETS`. Our own writes come back as events with
//!   `own_marker` (when a marker was written).
//! - Replacing our own source by `write_text` does not emit `Cancelled` (X does not tell us).
//! - Text targets are the exact [`TEXT_MIMES_WRITE`]; `STRING` (Latin-1) and `MULTIPLE` are not
//!   served. Values above [`INCR_MAX`] bytes (or a quarter of the server's maximum request) go
//!   out via INCR.
//! - `shutdown` hands a non-sensitive item to a running clipboard manager (`SAVE_TARGETS`).

mod atoms;
mod owner;
mod requestor;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc as tmpsc, oneshot};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_FROM_PARENT, CURRENT_TIME, NONE};

use self::atoms::{Atoms, Names};
use self::requestor::{FetchError, Requestor};
use crate::backend::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, EVENT_CHANNEL_CAPACITY, ReadImage,
    ReadText, SelectionEvent, WriteOptions,
};
use crate::detect::BackendKind;
use crate::limits::decode_text;
use crate::mime::{IMAGE_MIMES, best_image_mime, best_text_mime};

/// Largest value sent in one property write; bigger ones use INCR (also the INCR chunk size).
/// Smaller if the server's maximum request is smaller than four times this.
pub const INCR_MAX: usize = 256 * 1024;
const TS_TIMEOUT: Duration = Duration::from_secs(2);
const SAVE_TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(250);

/// Our current selection source.
struct Source {
    data: Arc<[u8]>,
    /// The image's one target; `None`: `data` is text.
    image: Option<Atom>,
    marker: Option<Vec<u8>>,
    sensitive: bool,
    /// Server time at which we acquired the selection.
    time: u32,
}

impl Source {
    /// The targets that carry the data.
    fn body_targets<'a>(&'a self, a: &'a Atoms) -> &'a [Atom] {
        match &self.image {
            Some(t) => std::slice::from_ref(t),
            None => &a.text_write,
        }
    }

    /// The TARGETS value: protocol targets, the data targets, then marker and hint.
    fn targets(&self, a: &Atoms) -> Vec<Atom> {
        let mut v = vec![a.targets, a.timestamp];
        v.extend(self.body_targets(a));
        if self.marker.is_some() {
            v.push(a.marker);
        }
        if self.sensitive {
            v.push(a.hint);
        }
        v
    }
}

#[derive(Default)]
struct Shared {
    source: Option<Arc<Source>>,
    ts_waiter: Option<Sender<u32>>,
    save_waiter: Option<Sender<bool>>,
}

enum Job {
    Query,
    Empty,
}

struct Inner {
    conn: RustConnection,
    win: Window,
    atoms: Arc<Atoms>,
    shared: Mutex<Shared>,
    /// Serialises `write_text`, `clear` and `shutdown`.
    write_lock: Mutex<()>,
    reader: Mutex<Requestor>,
    stop: AtomicBool,
    lost: Mutex<Option<String>>,
    /// INCR transfers in flight (the ticker wakes the event thread while non-zero).
    pending: AtomicUsize,
    incr_threshold: usize,
    rx: Mutex<Option<tmpsc::Receiver<ClipboardEvent>>>,
}

/// The X11 clipboard backend. See the [module docs](self).
pub struct X11Backend {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for X11Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X11Backend").finish_non_exhaustive()
    }
}

fn be<E: std::fmt::Display>(e: E) -> ClipboardError {
    ClipboardError::Backend(e.to_string())
}

fn lost<E: std::fmt::Display>(e: E) -> ClipboardError {
    ClipboardError::Lost(e.to_string())
}

/// Runs `f` on a fresh thread and awaits its result (never blocks the async runtime).
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ClipboardError> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("nibble-x11-op".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| ClipboardError::Io(e.to_string()))?;
    rx.await
        .map_err(|_| ClipboardError::Backend("x11 worker thread died".into()))
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), ClipboardError> {
    std::thread::Builder::new()
        .name(format!("nibble-x11-{name}"))
        .spawn(f)
        .map(|_| ())
        .map_err(|e| ClipboardError::Io(e.to_string()))
}

impl X11Backend {
    /// Connects to the X server (`None`: `$DISPLAY`), creates the owner window, starts the
    /// threads and queues the `initial` event.
    pub async fn connect(display: Option<&str>) -> Result<Self, ClipboardError> {
        let display = display.map(str::to_owned);
        blocking(move || Self::connect_blocking(display.as_deref())).await?
    }

    fn connect_blocking(display: Option<&str>) -> Result<Self, ClipboardError> {
        let (conn, screen) = RustConnection::connect(display)
            .map_err(|e| ClipboardError::Backend(format!("cannot connect to X: {e}")))?;
        let root = conn.setup().roots[screen].root;
        let atoms = Arc::new(Atoms::intern(&conn).map_err(be)?);
        let names = Arc::new(Names::default());
        let win = conn.generate_id().map_err(be)?;
        conn.create_window(
            COPY_FROM_PARENT as u8,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(be)?;
        conn.xfixes_query_version(5, 0)
            .map_err(be)?
            .reply()
            .map_err(|e| ClipboardError::Backend(format!("XFixes unavailable: {e}")))?;
        conn.xfixes_select_selection_input(
            root,
            atoms.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )
        .map_err(be)?;
        // Observe the owner after selecting: XFixes events up to this request's sequence number
        // are covered by the initial event and are skipped by the event thread.
        let cookie = conn.get_selection_owner(atoms.clipboard).map_err(be)?;
        let skip_until = cookie.sequence_number();
        let owner = cookie.reply().map_err(be)?.owner;

        let worker = Requestor::connect(display, atoms.clone(), names.clone())?;
        let reader = Requestor::connect(display, atoms.clone(), names)?;

        let (emit, queue) = mpsc::channel::<ClipboardEvent>();
        let mut initial = Vec::new();
        if owner != NONE {
            match worker.query_target_names() {
                Ok(Some(v)) => initial = v.into_iter().map(|(_, n)| n).collect(),
                Ok(None) => {}
                Err(_) => {
                    let _ = emit.send(ClipboardEvent::Failed(
                        "the selection owner did not answer TARGETS at start".into(),
                    ));
                }
            }
        }
        let _ = emit.send(ClipboardEvent::Selection(SelectionEvent::new(
            initial, true,
        )));

        let max_req = conn.maximum_request_bytes();
        let (tx, rx) = tmpsc::channel(EVENT_CHANNEL_CAPACITY);
        let inner = Arc::new(Inner {
            conn,
            win,
            atoms,
            shared: Mutex::new(Shared::default()),
            write_lock: Mutex::new(()),
            reader: Mutex::new(reader),
            stop: AtomicBool::new(false),
            lost: Mutex::new(None),
            pending: AtomicUsize::new(0),
            incr_threshold: (max_req / 4).clamp(4096, INCR_MAX),
            rx: Mutex::new(Some(rx)),
        });
        let (jobs, job_rx) = mpsc::channel::<Job>();

        spawn("emit", move || {
            for ev in queue {
                let last = matches!(ev, ClipboardEvent::Lost(_));
                if tx.blocking_send(ev).is_err() || last {
                    break;
                }
            }
        })?;
        let (i, e) = (inner.clone(), emit.clone());
        spawn("targets", move || targets_worker(&i, &worker, &job_rx, &e))?;
        let (i, e) = (inner.clone(), emit);
        spawn("events", move || {
            owner::EventThread {
                inner: i,
                emit: e,
                jobs,
                skip_until,
            }
            .run();
        })?;
        let i = inner.clone();
        spawn("tick", move || {
            while !i.stop.load(Ordering::Acquire) && i.lost.lock().is_ok_and(|l| l.is_none()) {
                std::thread::sleep(TICK);
                if i.pending.load(Ordering::Acquire) > 0 {
                    i.wake();
                }
            }
        })?;
        Ok(Self { inner })
    }
}

fn targets_worker(
    inner: &Inner,
    req: &Requestor,
    jobs: &Receiver<Job>,
    emit: &Sender<ClipboardEvent>,
) {
    while let Ok(mut job) = jobs.recv() {
        while let Ok(newer) = jobs.try_recv() {
            job = newer;
        }
        if inner.stop.load(Ordering::Acquire) {
            return;
        }
        let ev = match job {
            Job::Empty => Some(ClipboardEvent::Selection(SelectionEvent::new(
                Vec::new(),
                false,
            ))),
            Job::Query => match req.query_target_names() {
                Ok(Some(v)) => Some(ClipboardEvent::Selection(SelectionEvent::new(
                    v.into_iter().map(|(_, n)| n).collect(),
                    false,
                ))),
                // Gone again (a clear follows) or no TARGETS support.
                Ok(None) => None,
                Err(FetchError::Conn(_)) => return, // the event thread reports the loss
                Err(_) => Some(ClipboardEvent::Failed(
                    "the selection owner did not answer TARGETS".into(),
                )),
            },
        };
        if let Some(ev) = ev {
            let _ = emit.send(ev);
        }
    }
}

impl Inner {
    fn check_alive(&self) -> Result<(), ClipboardError> {
        if let Some(r) = self.lost.lock().expect("lost mutex").clone() {
            return Err(ClipboardError::Lost(r));
        }
        if self.stop.load(Ordering::Acquire) {
            return Err(ClipboardError::Lost("shut down".into()));
        }
        Ok(())
    }

    /// Wakes the event thread (stop flag, expiry check) with a message to our own window.
    fn wake(&self) {
        let ev = ClientMessageEvent::new(32, self.win, self.atoms.req_prop, [0u32; 5]);
        let _ = self
            .conn
            .send_event(false, self.win, EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    fn owner_is_us(&self) -> Result<bool, ClipboardError> {
        let r = self
            .conn
            .get_selection_owner(self.atoms.clipboard)
            .map_err(lost)?
            .reply()
            .map_err(lost)?;
        Ok(r.owner == self.win)
    }

    /// A real server timestamp, from a zero-length property append on our window.
    fn timestamp(&self) -> Result<u32, ClipboardError> {
        let (tx, rx) = mpsc::channel();
        self.shared.lock().expect("shared mutex").ts_waiter = Some(tx);
        self.conn
            .change_property8(
                PropMode::APPEND,
                self.win,
                self.atoms.ts_prop,
                AtomEnum::STRING,
                &[],
            )
            .map_err(lost)?;
        self.conn.flush().map_err(lost)?;
        let t = rx.recv_timeout(TS_TIMEOUT);
        self.shared.lock().expect("shared mutex").ts_waiter = None;
        t.map_err(|_| ClipboardError::Backend("no server timestamp".into()))
    }

    fn read_blocking(&self, max: usize) -> Result<ReadText, ClipboardError> {
        let choose = |names: &[String]| {
            let chosen = best_text_mime(names).ok_or(ClipboardError::NoText)?;
            Ok((chosen.to_owned(), ()))
        };
        let (bytes, (), names) = self.read_target(max, choose)?;
        Ok(ReadText::new(decode_text(bytes)?, &names))
    }

    fn read_image_blocking(&self, max: usize) -> Result<ReadImage, ClipboardError> {
        let choose = |names: &[String]| {
            let (listed, mime) = best_image_mime(names).ok_or(ClipboardError::NoImage)?;
            Ok((listed.to_owned(), mime))
        };
        let (bytes, mime, names) = self.read_target(max, choose)?;
        ReadImage::new(mime, bytes, &names)
    }

    /// The bytes of the target `choose` picks from the owner's list, and that list. `Changed` if
    /// the owner or its list was another one afterwards.
    fn read_target<T>(
        &self,
        max: usize,
        choose: impl FnOnce(&[String]) -> Result<(String, T), ClipboardError>,
    ) -> Result<(Vec<u8>, T, Vec<String>), ClipboardError> {
        self.check_alive()?;
        let r = self.reader.lock().expect("reader mutex");
        let owner = r.owner().map_err(|e| e.into_clipboard(max))?;
        let targets = r
            .query_target_names()
            .map_err(|e| e.into_clipboard(max))?
            .ok_or(ClipboardError::Empty)?;
        let names: Vec<String> = targets.iter().map(|(_, n)| n.clone()).collect();
        let (chosen, what) = choose(&names)?;
        let atom = targets
            .iter()
            .find(|(_, n)| *n == chosen)
            .map(|(a, _)| *a)
            .ok_or(ClipboardError::Changed)?;
        let bytes = r.fetch(atom, max).map_err(|e| e.into_clipboard(max))?;
        let after = r.query_target_names().map_err(|e| e.into_clipboard(max))?;
        let owner_after = r.owner().map_err(|e| e.into_clipboard(max))?;
        if after.as_ref() != Some(&targets) || owner_after != owner {
            return Err(ClipboardError::Changed);
        }
        Ok((bytes, what, names))
    }

    fn write_blocking(
        &self,
        data: Arc<[u8]>,
        image: Option<&str>,
        opts: WriteOptions,
    ) -> Result<(), ClipboardError> {
        let image = match image {
            Some(mime) => Some(
                IMAGE_MIMES
                    .iter()
                    .position(|m| *m == mime)
                    .map(|i| self.atoms.images[i])
                    .ok_or(ClipboardError::Unsupported)?,
            ),
            None => None,
        };
        let _g = self.write_lock.lock().expect("write mutex");
        self.check_alive()?;
        let time = self.timestamp()?;
        let new = Arc::new(Source {
            data,
            image,
            marker: opts.marker.map(String::into_bytes),
            sensitive: opts.sensitive,
            time,
        });
        // The source is in place before ownership, so the first request is already served.
        let prev = self
            .shared
            .lock()
            .expect("shared mutex")
            .source
            .replace(new);
        self.conn
            .set_selection_owner(self.win, self.atoms.clipboard, time)
            .map_err(lost)?;
        self.conn.flush().map_err(lost)?;
        if self.owner_is_us()? {
            Ok(())
        } else {
            self.shared.lock().expect("shared mutex").source = prev;
            Err(ClipboardError::Backend(
                "could not become the selection owner".into(),
            ))
        }
    }

    fn clear_blocking(&self) -> Result<bool, ClipboardError> {
        let _g = self.write_lock.lock().expect("write mutex");
        self.check_alive()?;
        // Drop the source first: the SelectionClear this may cause is then ignored.
        let had = self.shared.lock().expect("shared mutex").source.take();
        if had.is_none() || !self.owner_is_us()? {
            return Ok(false);
        }
        self.conn
            .set_selection_owner(NONE, self.atoms.clipboard, CURRENT_TIME)
            .map_err(lost)?;
        self.conn.flush().map_err(lost)?;
        Ok(true)
    }

    /// Asks a running clipboard manager to take over a non-sensitive item (ICCCM 2.6.3).
    fn save_to_manager(&self) {
        let a = &self.atoms;
        let Some(src) = self.shared.lock().expect("shared mutex").source.clone() else {
            return;
        };
        let manager = self
            .conn
            .get_selection_owner(a.clipboard_manager)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(NONE, |r| r.owner);
        if src.sensitive || manager == NONE || !self.owner_is_us().unwrap_or(false) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.shared.lock().expect("shared mutex").save_waiter = Some(tx);
        let sent = self
            .conn
            .change_property32(
                PropMode::REPLACE,
                self.win,
                a.save_prop,
                AtomEnum::ATOM,
                src.body_targets(a),
            )
            .and_then(|_| {
                self.conn.convert_selection(
                    self.win,
                    a.clipboard_manager,
                    a.save_targets,
                    a.save_prop,
                    src.time,
                )
            })
            .is_ok()
            && self.conn.flush().is_ok();
        // The event thread keeps serving the manager's requests while we wait.
        if sent {
            let _ = rx.recv_timeout(SAVE_TIMEOUT);
        }
        self.shared.lock().expect("shared mutex").save_waiter = None;
    }

    fn shutdown_blocking(&self) {
        let _g = self.write_lock.lock().expect("write mutex");
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        if self.check_alive().is_ok() {
            self.save_to_manager();
            if self.owner_is_us().unwrap_or(false) {
                let _ = self
                    .conn
                    .set_selection_owner(NONE, self.atoms.clipboard, CURRENT_TIME);
            }
            let _ = self.conn.flush();
        }
        self.shared.lock().expect("shared mutex").source = None;
        self.stop.store(true, Ordering::Release);
        self.wake();
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.wake();
    }
}

impl ClipboardBackend for X11Backend {
    fn kind(&self) -> BackendKind {
        BackendKind::X11
    }

    fn take_events(&self) -> Option<tmpsc::Receiver<ClipboardEvent>> {
        self.inner.rx.lock().expect("rx mutex").take()
    }

    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>> {
        Box::pin(async move {
            let inner = self.inner.clone();
            blocking(move || inner.read_blocking(max_bytes)).await?
        })
    }

    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            let inner = self.inner.clone();
            let data = text.into_bytes().into();
            blocking(move || inner.write_blocking(data, None, opts)).await?
        })
    }

    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>> {
        Box::pin(async move {
            let inner = self.inner.clone();
            blocking(move || inner.read_image_blocking(max_bytes)).await?
        })
    }

    fn write_image(
        &self,
        mime: &'static str,
        data: Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            let inner = self.inner.clone();
            blocking(move || inner.write_blocking(data, Some(mime), opts)).await?
        })
    }

    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>> {
        Box::pin(async move {
            let inner = self.inner.clone();
            blocking(move || inner.clear_blocking()).await?
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let inner = self.inner.clone();
            let _ = blocking(move || inner.shutdown_blocking()).await;
        })
    }
}
