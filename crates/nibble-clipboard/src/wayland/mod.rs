// SPDX-License-Identifier: GPL-3.0-or-later
//! Wayland data-control backend: `ext_data_control_manager_v1` (bound at v1) and
//! `zwlr_data_control_manager_v1` (bound at v2, so PRIMARY events arrive and are ignored
//! cleanly), through one code path. Ext is preferred when both exist (ADR 0003 #1).
//!
//! # Threads
//!
//! One event thread (`nibble-wl-events`) owns the connection, blocks in `poll` on the Wayland
//! socket and an eventfd, and runs every callback. Commands from the async side (read, write,
//! clear, shutdown) arrive through an mpsc channel plus an eventfd wake-up. The event thread
//! never blocks on clipboard data or on a slow consumer of the events ([`Outbox`]): reads happen on
//! a short-lived reader thread (idle timeout, byte cap) and each `send` request is served by its own writer thread (non-blocking writes
//! with an idle timeout), so a hung reader or a large item never stalls events (ADR 0003 #7).

mod proto;

use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::io::Errno;
use tokio::sync::{mpsc, oneshot};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::{Connection, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;

use self::proto::{Mgr, Served, State, SyncCb};
use crate::backend::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, EVENT_CHANNEL_CAPACITY, ReadImage,
    ReadText, WriteOptions,
};
use crate::detect::{BackendKind, EXT_GLOBAL, WLR_GLOBAL};
use crate::limits::{decode_text, read_capped};
use crate::mime::{best_image_mime, best_text_mime};
use crate::outbox::Outbox;

/// How long `connect` waits for the compositor's first answers.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A selection reader that delivers no byte for this long is given up on.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for one whole read, however slowly the bytes trickle in.
const READ_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the event thread looks for room in the full event channel.
const ROOM_POLL: Duration = Duration::from_millis(20);

/// Which data-control protocol to use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProtocolPreference {
    /// Ext if advertised, else wlr.
    #[default]
    Auto,
    /// Only `ext_data_control_manager_v1`.
    Ext,
    /// Only `zwlr_data_control_manager_v1`.
    Wlr,
}

enum Cmd {
    Read {
        max_bytes: usize,
        image: bool,
        reply: oneshot::Sender<Result<Raw, ClipboardError>>,
    },
    Write {
        served: Served,
        reply: oneshot::Sender<Result<(), ClipboardError>>,
    },
    Clear {
        reply: oneshot::Sender<Result<bool, ClipboardError>>,
    },
    Shutdown {
        ack: Option<oneshot::Sender<()>>,
    },
}

/// The bytes of one MIME of the current offer, and that offer's MIME list.
struct Raw {
    data: Vec<u8>,
    mimes: Vec<String>,
    /// The canonical name, for an image.
    image: Option<&'static str>,
}

/// The Wayland data-control backend. See the [module docs](self).
pub struct WaylandBackend {
    kind: BackendKind,
    cmds: Mutex<std_mpsc::Sender<Cmd>>,
    wake: OwnedFd,
    events: Mutex<Option<mpsc::Receiver<ClipboardEvent>>>,
    stop: Arc<AtomicBool>,
    lost: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for WaylandBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandBackend")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl WaylandBackend {
    /// Connects to `$WAYLAND_DISPLAY` and attaches to the first seat's data device.
    pub async fn connect(pref: ProtocolPreference) -> Result<Arc<Self>, ClipboardError> {
        Self::start(
            || Connection::connect_to_env().map_err(|e| ClipboardError::Backend(e.to_string())),
            pref,
        )
        .await
    }

    /// Like [`connect`](Self::connect) but to an explicit socket path (tests, nested sessions);
    /// does not read the environment.
    pub async fn connect_to_socket(
        path: &Path,
        pref: ProtocolPreference,
    ) -> Result<Arc<Self>, ClipboardError> {
        let path = path.to_owned();
        Self::start(
            move || {
                let s = std::os::unix::net::UnixStream::connect(&path)
                    .map_err(|e| ClipboardError::Backend(format!("connect: {e}")))?;
                Connection::from_socket(s).map_err(|e| ClipboardError::Backend(e.to_string()))
            },
            pref,
        )
        .await
    }

    async fn start(
        connect: impl FnOnce() -> Result<Connection, ClipboardError> + Send + 'static,
        pref: ProtocolPreference,
    ) -> Result<Arc<Self>, ClipboardError> {
        let wake = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(|e| ClipboardError::Io(e.to_string()))?;
        let wake_thread = wake
            .try_clone()
            .map_err(|e| ClipboardError::Io(e.to_string()))?;
        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let lost = Arc::new(Mutex::new(None));
        let (stop_t, lost_t) = (stop.clone(), lost.clone());
        std::thread::Builder::new()
            .name("nibble-wl-events".into())
            .spawn(move || {
                let mut setup = match setup(connect, pref, ev_tx) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                if ready_tx.send(Ok(setup.kind)).is_err() {
                    return; // `connect` gave up
                }
                let exit = event_loop(&mut setup, &cmd_rx, &wake_thread);
                if let Exit::Lost(why) = exit {
                    if let Ok(mut g) = lost_t.lock() {
                        *g = Some(why.clone());
                    }
                    // Dropping `cmd_rx` and the connection fails the running, queued and later
                    // commands: the futures report the loss while `Lost` still waits for room.
                    drop(cmd_rx);
                    let Setup {
                        conn, queue, state, ..
                    } = setup;
                    let outbox = state.into_outbox();
                    drop((queue, conn));
                    send_last(outbox, ClipboardEvent::Lost(why), &stop_t);
                }
            })
            .map_err(|e| ClipboardError::Io(e.to_string()))?;
        let kind = match tokio::time::timeout(CONNECT_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(kind))) => kind,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(_)) => return Err(ClipboardError::Backend("event thread died".into())),
            Err(_) => {
                return Err(ClipboardError::Backend(
                    "compositor did not answer in time".into(),
                ));
            }
        };
        Ok(Arc::new(Self {
            kind,
            cmds: Mutex::new(cmd_tx),
            wake,
            events: Mutex::new(Some(ev_rx)),
            stop,
            lost,
        }))
    }

    fn send_cmd(&self, cmd: Cmd) -> Result<(), ClipboardError> {
        let sent = self.cmds.lock().ok().map(|c| c.send(cmd));
        if !matches!(sent, Some(Ok(()))) {
            return Err(self.gone());
        }
        // An eventfd counter write only fails when it would overflow; the thread is then awake.
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
        Ok(())
    }

    fn gone(&self) -> ClipboardError {
        match self.lost.lock().ok().and_then(|g| g.clone()) {
            Some(why) => ClipboardError::Lost(why),
            None => ClipboardError::Backend("backend shut down".into()),
        }
    }

    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, ClipboardError>>) -> Cmd,
    ) -> Result<T, ClipboardError> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(make(tx))?;
        match rx.await {
            Ok(r) => r,
            Err(_) => Err(self.gone()),
        }
    }
}

impl Drop for WaylandBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.send_cmd(Cmd::Shutdown { ack: None });
    }
}

impl ClipboardBackend for WaylandBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn take_events(&self) -> Option<mpsc::Receiver<ClipboardEvent>> {
        self.events.lock().ok()?.take()
    }

    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>> {
        Box::pin(async move {
            let raw = self
                .request(move |reply| Cmd::Read {
                    max_bytes,
                    image: false,
                    reply,
                })
                .await?;
            decode_text(raw.data).map(|text| ReadText::new(text, &raw.mimes))
        })
    }

    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>> {
        Box::pin(async move {
            let raw = self
                .request(move |reply| Cmd::Read {
                    max_bytes,
                    image: true,
                    reply,
                })
                .await?;
            let mime = raw.image.ok_or(ClipboardError::NoImage)?;
            ReadImage::new(mime, raw.data, &raw.mimes)
        })
    }

    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        let served = Served {
            body: text.into_bytes().into(),
            image: None,
            marker: opts.marker,
            hint: opts.sensitive,
        };
        Box::pin(self.request(move |reply| Cmd::Write { served, reply }))
    }

    fn write_image(
        &self,
        mime: &'static str,
        data: Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        let served = Served {
            body: data,
            image: Some(mime),
            marker: opts.marker,
            hint: opts.sensitive,
        };
        Box::pin(self.request(move |reply| Cmd::Write { served, reply }))
    }

    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>> {
        Box::pin(self.request(|reply| Cmd::Clear { reply }))
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.stop.store(true, Ordering::Relaxed);
            let (ack, rx) = oneshot::channel();
            if self.send_cmd(Cmd::Shutdown { ack: Some(ack) }).is_ok() {
                let _ = rx.await;
            }
        })
    }
}

struct Setup {
    kind: BackendKind,
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
}

fn setup(
    connect: impl FnOnce() -> Result<Connection, ClipboardError>,
    pref: ProtocolPreference,
    tx: mpsc::Sender<ClipboardEvent>,
) -> Result<Setup, ClipboardError> {
    let be = |e: &dyn std::fmt::Display| ClipboardError::Backend(e.to_string());
    let conn = connect()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|e| be(&e))?;
    let qh = queue.handle();
    let (mut has_ext, mut has_wlr) = (false, false);
    let mut seats = Vec::new();
    globals.contents().with_list(|l| {
        for g in l {
            match g.interface.as_str() {
                EXT_GLOBAL => has_ext = true,
                WLR_GLOBAL => has_wlr = true,
                "wl_seat" => seats.push(g.name),
                _ => {}
            }
        }
    });
    let use_ext = match pref {
        ProtocolPreference::Auto => has_ext,
        ProtocolPreference::Ext => has_ext,
        ProtocolPreference::Wlr => false,
    };
    let (mgr, kind) = if use_ext {
        let m: ExtDataControlManagerV1 = globals.bind(&qh, 1..=1, ()).map_err(|e| be(&e))?;
        (Mgr::Ext(m), BackendKind::ExtDataControl)
    } else if has_wlr && pref != ProtocolPreference::Ext {
        let m: ZwlrDataControlManagerV1 = globals.bind(&qh, 1..=2, ()).map_err(|e| be(&e))?;
        (Mgr::Wlr(m), BackendKind::WlrDataControl)
    } else {
        return Err(ClipboardError::Unsupported);
    };
    let mut state = State::new(Outbox::new(tx), mgr, globals.registry().clone(), seats);
    state.attach_any_seat(&qh);
    // First round trip: the device sends its offers and the current selection (the `initial`
    // event). Second: everything those provoked.
    queue.roundtrip(&mut state).map_err(|e| be(&e))?;
    queue.roundtrip(&mut state).map_err(|e| be(&e))?;
    if state.has_seat_candidate() {
        state.ensure_initial();
    }
    Ok(Setup {
        kind,
        conn,
        queue,
        state,
    })
}

enum Exit {
    Shutdown,
    Lost(String),
}

/// Sends the pending event and then `last`, waiting for room until the backend is shut down.
fn send_last(mut outbox: Outbox, last: ClipboardEvent, stop: &AtomicBool) {
    let tx = outbox.sender();
    for mut ev in outbox.take_pending().into_iter().chain([last]) {
        while let Err(mpsc::error::TrySendError::Full(back)) = tx.try_send(ev) {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            ev = back;
            std::thread::sleep(ROOM_POLL);
        }
    }
}

fn event_loop(s: &mut Setup, cmds: &std_mpsc::Receiver<Cmd>, wake: &OwnedFd) -> Exit {
    let qh = s.queue.handle();
    loop {
        if let Err(e) = s.queue.dispatch_pending(&mut s.state) {
            return Exit::Lost(e.to_string());
        }
        // Drain the wake-up first, then the commands: a command sent after the drain
        // re-arms the eventfd, so none is missed.
        let mut buf = [0u8; 8];
        let _ = rustix::io::read(wake, &mut buf);
        while let Ok(cmd) = cmds.try_recv() {
            if let Some(exit) = handle_cmd(s, &qh, cmd) {
                return exit;
            }
        }
        let mut want_out = false;
        match s.conn.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                want_out = true;
            }
            Err(e) => return Exit::Lost(e.to_string()),
        }
        let Some(guard) = s.conn.prepare_read() else {
            continue; // events are already queued
        };
        let conn_fd = guard.connection_fd();
        let mut flags = PollFlags::IN;
        if want_out {
            flags |= PollFlags::OUT;
        }
        let mut fds = [
            PollFd::new(&conn_fd, flags),
            PollFd::new(wake, PollFlags::IN),
        ];
        s.state.outbox.flush();
        let room_poll = Timespec {
            tv_sec: 0,
            tv_nsec: ROOM_POLL.subsec_nanos().into(),
        };
        let timeout = s.state.outbox.has_pending().then_some(&room_poll);
        match poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(e) => return Exit::Lost(format!("poll: {e}")),
        }
        let readable = fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Exit::Lost(e.to_string()),
            }
        } else {
            drop(guard);
        }
    }
}

/// Runs one command on the event thread. `Some` ends the loop.
fn handle_cmd(s: &mut Setup, qh: &QueueHandle<State>, cmd: Cmd) -> Option<Exit> {
    match cmd {
        Cmd::Read {
            max_bytes,
            image,
            reply,
        } => start_read(s, max_bytes, image, reply),
        Cmd::Write { served, reply } => {
            if s.state.install_source(qh, Arc::new(served)) {
                sync_then(s, qh, move || {
                    let _ = reply.send(Ok(()));
                });
            } else {
                let _ = reply.send(Err(ClipboardError::Backend("no seat".into())));
            }
        }
        Cmd::Clear { reply } => match s.state.clear_ours() {
            Some(cleared) => sync_then(s, qh, move || {
                let _ = reply.send(Ok(cleared));
            }),
            None => {
                let _ = reply.send(Err(ClipboardError::Backend("no seat".into())));
            }
        },
        Cmd::Shutdown { ack } => {
            s.state.shutdown();
            let _ = s.conn.flush();
            if let Some(a) = ack {
                let _ = a.send(());
            }
            return Some(Exit::Shutdown);
        }
    }
    None
}

/// Runs `f` on the event thread when the compositor has processed everything sent so far.
fn sync_then(s: &Setup, qh: &QueueHandle<State>, f: impl FnOnce() + Send + 'static) {
    let cb = SyncCb(Mutex::new(Some(Box::new(f))));
    let _ = s.conn.display().sync(qh, cb);
}

fn start_read(
    s: &mut Setup,
    max_bytes: usize,
    image: bool,
    reply: oneshot::Sender<Result<Raw, ClipboardError>>,
) {
    let fail = |reply: oneshot::Sender<Result<Raw, ClipboardError>>, e| {
        let _ = reply.send(Err(e));
    };
    let Some((off, mimes)) = s.state.current_text_offer() else {
        return fail(reply, ClipboardError::Empty);
    };
    let (mime, image) = if image {
        match best_image_mime(&mimes) {
            Some((listed, canonical)) => (listed, Some(canonical)),
            None => return fail(reply, ClipboardError::NoImage),
        }
    } else {
        match best_text_mime(&mimes) {
            Some(m) => (m, None),
            None => return fail(reply, ClipboardError::NoText),
        }
    };
    let (rd, wr) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => return fail(reply, ClipboardError::Io(e.to_string())),
    };
    off.receive(mime, wr.as_fd());
    drop(wr); // the compositor holds the only write end now
    if let Err(e) = s.conn.flush()
        && !matches!(&e, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
    {
        return fail(reply, ClipboardError::Backend(e.to_string()));
    }
    let r = std::thread::Builder::new()
        .name("nibble-wl-read".into())
        .spawn(move || {
            let timed_out = Arc::new(AtomicBool::new(false));
            let reader = TimeoutReader::new(OwnedFd::from(rd), timed_out.clone());
            let res = match read_capped(reader, max_bytes) {
                Ok(data) => Ok(Raw { data, mimes, image }),
                Err(_) if timed_out.load(Ordering::Relaxed) => {
                    Err(ClipboardError::Backend("read timed out".into()))
                }
                Err(e) => Err(e),
            };
            let _ = reply.send(res);
        });
    if r.is_err() {
        // The closure, with `reply`, is dropped: the future reports the backend as gone.
    }
}

/// A pipe reader with an idle and a total timeout, so a hung source cannot hang us.
struct TimeoutReader {
    fd: OwnedFd,
    started: Instant,
    last_progress: Instant,
    idle: Duration,
    total: Duration,
    timed_out: Arc<AtomicBool>,
}

impl TimeoutReader {
    fn new(fd: OwnedFd, timed_out: Arc<AtomicBool>) -> Self {
        Self::with_limits(fd, timed_out, READ_IDLE_TIMEOUT, READ_TOTAL_TIMEOUT)
    }

    fn with_limits(
        fd: OwnedFd,
        timed_out: Arc<AtomicBool>,
        idle: Duration,
        total: Duration,
    ) -> Self {
        let now = Instant::now();
        Self {
            fd,
            started: now,
            last_progress: now,
            idle,
            total,
            timed_out,
        }
    }
}

impl Read for TimeoutReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let left = self
                .idle
                .saturating_sub(self.last_progress.elapsed())
                .min(self.total.saturating_sub(self.started.elapsed()));
            if left.is_zero() {
                self.timed_out.store(true, Ordering::Relaxed);
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let ts = Timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: i64::from(left.subsec_nanos()) as _,
            };
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => continue, // re-evaluates the deadlines
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            match rustix::io::read(&self.fd, &mut *buf) {
                Ok(n) => {
                    self.last_progress = Instant::now();
                    return Ok(n);
                }
                Err(Errno::INTR | Errno::AGAIN) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn hung_source_times_out() {
        let (rd, _wr) = std::io::pipe().unwrap(); // the write end stays open and silent
        let flag = Arc::new(AtomicBool::new(false));
        let r = TimeoutReader::with_limits(
            OwnedFd::from(rd),
            flag.clone(),
            Duration::from_millis(100),
            Duration::from_secs(5),
        );
        let t = Instant::now();
        assert!(read_capped(r, 1024).is_err());
        assert!(flag.load(Ordering::Relaxed));
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn trickling_source_hits_total_timeout() {
        let (rd, mut wr) = std::io::pipe().unwrap();
        let t = std::thread::spawn(move || {
            for _ in 0..50 {
                if wr.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        });
        let flag = Arc::new(AtomicBool::new(false));
        let r = TimeoutReader::with_limits(
            OwnedFd::from(rd),
            flag.clone(),
            Duration::from_millis(500),
            Duration::from_millis(200),
        );
        assert!(read_capped(r, 1 << 20).is_err());
        assert!(flag.load(Ordering::Relaxed));
        let _ = t.join();
    }

    #[test]
    fn complete_read_and_cap() {
        let (rd, mut wr) = std::io::pipe().unwrap();
        wr.write_all(b"hello").unwrap();
        drop(wr);
        let flag = Arc::new(AtomicBool::new(false));
        let r = TimeoutReader::new(OwnedFd::from(rd), flag.clone());
        assert_eq!(read_capped(r, 5).unwrap(), b"hello");
        assert!(!flag.load(Ordering::Relaxed));

        let (rd, mut wr) = std::io::pipe().unwrap();
        wr.write_all(b"hello!").unwrap();
        drop(wr);
        let r = TimeoutReader::new(OwnedFd::from(rd), flag);
        assert_eq!(
            read_capped(r, 5),
            Err(ClipboardError::TooLarge { max_bytes: 5 })
        );
    }
}
