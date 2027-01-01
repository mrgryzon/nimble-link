// SPDX-License-Identifier: GPL-3.0-or-later
//! The event-thread state and the protocol glue: one code path for `ext-data-control-v1`
//! and `wlr-data-control-unstable-v1` (the two protocols have the same shape; a macro stamps
//! out the `Dispatch` impls, enums route the requests).

use std::collections::HashMap;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::backend::{ClipboardEvent, SelectionEvent};
use crate::mime::{MARKER_MIME, SENSITIVE_HINT_MIME, SENSITIVE_HINT_VALUE};
use crate::outbox::Outbox;

/// At most this many `send` requests are served at the same time (a local peer could spam them).
const MAX_SERVE_THREADS: usize = 16;
/// A reader that accepts no byte for this long is given up on.
const SERVE_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// A MIME list longer than this is truncated (memory bound against a hostile owner).
const MAX_OFFER_MIMES: usize = 512;

/// The manager we bound.
pub(super) enum Mgr {
    Ext(ExtDataControlManagerV1),
    /// Bound at version 2 when available so PRIMARY events arrive and can be ignored cleanly.
    Wlr(ZwlrDataControlManagerV1),
}

/// The data device of the seat.
pub(super) enum Dev {
    Ext(ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
}

/// Our data source.
pub(super) enum Src {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

/// An offer of someone else.
#[derive(Clone)]
pub(super) enum Off {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl Off {
    fn id(&self) -> ObjectId {
        match self {
            Off::Ext(o) => o.id(),
            Off::Wlr(o) => o.id(),
        }
    }

    pub(super) fn receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        match self {
            Off::Ext(o) => o.receive(mime.to_owned(), fd),
            Off::Wlr(o) => o.receive(mime.to_owned(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Off::Ext(o) => o.destroy(),
            Off::Wlr(o) => o.destroy(),
        }
    }
}

impl Src {
    fn offer(&self, mime: &str) {
        match self {
            Src::Ext(s) => s.offer(mime.to_owned()),
            Src::Wlr(s) => s.offer(mime.to_owned()),
        }
    }

    pub(super) fn destroy(&self) {
        match self {
            Src::Ext(s) => s.destroy(),
            Src::Wlr(s) => s.destroy(),
        }
    }
}

impl Dev {
    pub(super) fn set_selection(&self, src: Option<&Src>) {
        match (self, src) {
            (Dev::Ext(d), Some(Src::Ext(s))) => d.set_selection(Some(s)),
            (Dev::Wlr(d), Some(Src::Wlr(s))) => d.set_selection(Some(s)),
            (Dev::Ext(d), None) => d.set_selection(None),
            (Dev::Wlr(d), None) => d.set_selection(None),
            // A source is always created by the manager of the same family as the device.
            _ => {}
        }
    }

    fn destroy(&self) {
        // The wlr `destroy` request exists only from manager v2; ext has it from v1. A leaked
        // proxy of a dead seat costs nothing, so wlr is not destroyed.
        if let Dev::Ext(d) = self {
            d.destroy();
        }
    }
}

impl Mgr {
    fn get_data_device(&self, seat: &WlSeat, qh: &QueueHandle<State>) -> Dev {
        match self {
            Mgr::Ext(m) => Dev::Ext(m.get_data_device(seat, qh, ())),
            Mgr::Wlr(m) => Dev::Wlr(m.get_data_device(seat, qh, ())),
        }
    }

    fn create_source(&self, qh: &QueueHandle<State>, id: u64) -> Src {
        match self {
            Mgr::Ext(m) => Src::Ext(m.create_data_source(qh, id)),
            Mgr::Wlr(m) => Src::Wlr(m.create_data_source(qh, id)),
        }
    }
}

/// What we serve for a `write_text` or `write_image`.
pub(super) struct Served {
    pub(super) body: Arc<[u8]>,
    /// The image's one MIME type; `None`: `body` is text.
    pub(super) image: Option<&'static str>,
    pub(super) marker: Option<String>,
    pub(super) hint: bool,
}

impl std::fmt::Debug for Served {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the content.
        f.debug_struct("Served")
            .field("len", &self.body.len())
            .field("image", &self.image)
            .field("hint", &self.hint)
            .finish_non_exhaustive()
    }
}

impl Served {
    /// The MIME list we offer, in order.
    pub(super) fn mimes(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.body_mimes().to_vec();
        if self.marker.is_some() {
            v.push(MARKER_MIME);
        }
        if self.hint {
            v.push(SENSITIVE_HINT_MIME);
        }
        v
    }

    fn body_mimes(&self) -> &[&str] {
        match &self.image {
            Some(mime) => std::slice::from_ref(mime),
            None => &crate::mime::TEXT_MIMES_WRITE,
        }
    }

    /// The bytes for a requested MIME, or `None` if we never offered it.
    fn data_for(&self, mime: &str) -> Option<&[u8]> {
        if self.body_mimes().contains(&mime) {
            Some(&self.body)
        } else if mime == MARKER_MIME {
            self.marker.as_deref().map(str::as_bytes)
        } else if mime == SENSITIVE_HINT_MIME && self.hint {
            Some(SENSITIVE_HINT_VALUE.as_bytes())
        } else {
            None
        }
    }
}

pub(super) struct OurSource {
    pub(super) id: u64,
    pub(super) src: Src,
    pub(super) served: Arc<Served>,
}

struct OfferInfo {
    off: Off,
    mimes: Vec<String>,
}

pub(super) struct SeatState {
    pub(super) name: u32,
    pub(super) dev: Dev,
    seat: WlSeat,
}

/// Callback run when a `wl_display.sync` completes.
pub(super) struct SyncCb(pub(super) Mutex<Option<Box<dyn FnOnce() + Send>>>);

/// Everything the event thread owns.
pub(super) struct State {
    pub(super) outbox: Outbox,
    pub(super) mgr: Mgr,
    registry: WlRegistry,
    /// Seats advertised by the compositor: (global name).
    seats: Vec<u32>,
    pub(super) seat: Option<SeatState>,
    offers: HashMap<ObjectId, OfferInfo>,
    cur: Option<ObjectId>,
    /// The next `Selection` is the `initial` one.
    pending_initial: bool,
    initial_done: bool,
    pub(super) src: Option<OurSource>,
    next_src_id: u64,
    serving: Arc<AtomicUsize>,
}

impl State {
    pub(super) fn new(outbox: Outbox, mgr: Mgr, registry: WlRegistry, seats: Vec<u32>) -> Self {
        Self {
            outbox,
            mgr,
            registry,
            seats,
            seat: None,
            offers: HashMap::new(),
            cur: None,
            pending_initial: false,
            initial_done: false,
            src: None,
            next_src_id: 1,
            serving: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn into_outbox(self) -> Outbox {
        self.outbox
    }

    /// Binds the first known seat when none is attached.
    pub(super) fn attach_any_seat(&mut self, qh: &QueueHandle<State>) {
        if self.seat.is_some() {
            return;
        }
        let Some(&name) = self.seats.first() else {
            return;
        };
        let seat: WlSeat = self.registry.bind(name, 1, qh, ());
        let dev = self.mgr.get_data_device(&seat, qh);
        self.seat = Some(SeatState { name, dev, seat });
        if !self.initial_done {
            self.initial_done = true;
            self.pending_initial = true;
        }
    }

    /// Emits the empty `initial` event if the compositor did not send a selection by itself.
    pub(super) fn ensure_initial(&mut self) {
        if std::mem::take(&mut self.pending_initial) {
            self.outbox
                .push(ClipboardEvent::Selection(SelectionEvent::new(
                    Vec::new(),
                    true,
                )));
        }
    }

    pub(super) fn has_seat_candidate(&self) -> bool {
        !self.seats.is_empty()
    }

    fn detach_seat(&mut self, qh: &QueueHandle<State>, why: &str) {
        let Some(s) = self.seat.take() else { return };
        s.dev.destroy();
        drop(s.seat);
        for (_, i) in self.offers.drain() {
            i.off.destroy();
        }
        self.cur = None;
        if let Some(o) = self.src.take() {
            o.src.destroy();
            self.outbox.push(ClipboardEvent::Cancelled);
        }
        self.outbox
            .push(ClipboardEvent::Failed(format!("seat lost: {why}")));
        self.attach_any_seat(qh);
    }

    pub(super) fn current_text_offer(&self) -> Option<(Off, Vec<String>)> {
        let i = self.offers.get(self.cur.as_ref()?)?;
        Some((i.off.clone(), i.mimes.clone()))
    }

    /// Creates, fills and installs a source. Returns false if there is no seat.
    pub(super) fn install_source(&mut self, qh: &QueueHandle<State>, served: Arc<Served>) -> bool {
        let Some(seat) = &self.seat else { return false };
        let id = self.next_src_id;
        self.next_src_id += 1;
        let src = self.mgr.create_source(qh, id);
        for m in served.mimes() {
            src.offer(m);
        }
        seat.dev.set_selection(Some(&src));
        // The old source is replaced by the request above; destroying it now means its
        // `cancelled` is never reported as ours.
        if let Some(old) = self.src.replace(OurSource { id, src, served }) {
            old.src.destroy();
        }
        true
    }

    /// Clears the selection if our source still owns it. `None`: there is no seat.
    pub(super) fn clear_ours(&mut self) -> Option<bool> {
        let seat = self.seat.as_ref()?;
        let Some(ours) = self.src.take() else {
            return Some(false);
        };
        seat.dev.set_selection(None);
        ours.src.destroy();
        Some(true)
    }

    pub(super) fn shutdown(&mut self) {
        if let Some(o) = self.src.take() {
            o.src.destroy();
        }
    }

    fn on_data_offer(&mut self, off: Off) {
        self.offers.insert(
            off.id(),
            OfferInfo {
                off,
                mimes: Vec::new(),
            },
        );
    }

    fn on_offer_mime(&mut self, id: ObjectId, mime: String) {
        if let Some(i) = self.offers.get_mut(&id)
            && i.mimes.len() < MAX_OFFER_MIMES
        {
            i.mimes.push(mime);
        }
    }

    fn on_selection(&mut self, off: Option<Off>) {
        let new = off.as_ref().map(Off::id);
        let old = std::mem::replace(&mut self.cur, new.clone());
        let mimes = new
            .and_then(|id| self.offers.get(&id))
            .map(|i| i.mimes.clone())
            .unwrap_or_default();
        let initial = std::mem::take(&mut self.pending_initial);
        self.outbox
            .push(ClipboardEvent::Selection(SelectionEvent::new(
                mimes, initial,
            )));
        if let Some(old) = old
            && let Some(i) = self.offers.remove(&old)
        {
            i.off.destroy();
        }
    }

    /// PRIMARY is bound only because wlr manager v2 sends it; the offer is dropped unread.
    fn on_primary(&mut self, off: Option<Off>) {
        if let Some(o) = off {
            self.offers.remove(&o.id());
            o.destroy();
        }
    }

    fn on_send(&mut self, src_id: u64, mime: &str, fd: OwnedFd) {
        let Some(ours) = self.src.as_ref().filter(|o| o.id == src_id) else {
            return; // a stale source: dropping the fd closes it
        };
        if ours.served.data_for(mime).is_none() {
            return;
        }
        if self.serving.load(Ordering::Relaxed) >= MAX_SERVE_THREADS {
            self.outbox
                .push(ClipboardEvent::Failed("too many concurrent readers".into()));
            return;
        }
        self.serving.fetch_add(1, Ordering::Relaxed);
        let guard = ServeGuard(self.serving.clone());
        let served = ours.served.clone();
        let mime = mime.to_owned();
        let tx = self.outbox.sender();
        let spawned = std::thread::Builder::new()
            .name("nibble-wl-serve".into())
            .spawn(move || {
                let _guard = guard;
                let data = served.data_for(&mime).unwrap_or_default();
                if let Err(ServeError::Timeout) = serve(fd, data) {
                    let _ = tx.try_send(ClipboardEvent::Failed("reader stalled; gave up".into()));
                }
            });
        if spawned.is_err() {
            // The closure (with the guard) was dropped by the failed spawn.
            self.outbox
                .push(ClipboardEvent::Failed("cannot start serve thread".into()));
        }
    }

    fn on_cancelled(&mut self, src_id: u64) {
        if self.src.as_ref().is_some_and(|o| o.id == src_id)
            && let Some(o) = self.src.take()
        {
            o.src.destroy();
            self.outbox.push(ClipboardEvent::Cancelled);
        }
    }
}

struct ServeGuard(Arc<AtomicUsize>);
impl Drop for ServeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

enum ServeError {
    Timeout,
    Gone,
}

/// Writes `data` to the reader's pipe without ever blocking indefinitely. EPIPE (the reader
/// closed early) is not an error worth reporting.
fn serve(fd: OwnedFd, mut data: &[u8]) -> Result<(), ServeError> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix::io::{Errno, write};

    let flags = fcntl_getfl(&fd).map_err(|_| ServeError::Gone)?;
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK).map_err(|_| ServeError::Gone)?;
    let mut idle_since = Instant::now();
    while !data.is_empty() {
        match write(&fd, data) {
            Ok(n) => {
                data = &data[n..];
                idle_since = Instant::now();
            }
            Err(Errno::AGAIN) => {
                let left = SERVE_IDLE_TIMEOUT.saturating_sub(idle_since.elapsed());
                if left.is_zero() {
                    return Err(ServeError::Timeout);
                }
                let ts = Timespec {
                    tv_sec: left.as_secs() as _,
                    tv_nsec: i64::from(left.subsec_nanos()) as _,
                };
                let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                match poll(&mut fds, Some(&ts)) {
                    Ok(_) | Err(Errno::INTR) => {}
                    Err(_) => return Err(ServeError::Gone),
                }
            }
            Err(Errno::INTR) => {}
            Err(_) => return Err(ServeError::Gone),
        }
    }
    Ok(())
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        s: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == WlSeat::interface().name => {
                s.seats.push(name);
                s.attach_any_seat(qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                s.seats.retain(|n| *n != name);
                if s.seat.as_ref().is_some_and(|x| x.name == name) {
                    s.detach_seat(qh, "seat removed");
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCallback, SyncCb> for State {
    fn event(
        _: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        data: &SyncCb,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(f) = data.0.lock().ok().and_then(|mut g| g.take())
        {
            f();
        }
    }
}

macro_rules! family {
    ($V:ident, $Mgr:ty, $Dev:ty, $dev_mod:ident, $Src:ty, $src_mod:ident, $Off:ty, $off_mod:ident) => {
        impl Dispatch<$Mgr, ()> for State {
            fn event(
                _: &mut Self,
                _: &$Mgr,
                _: <$Mgr as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
        impl Dispatch<$Dev, ()> for State {
            fn event(
                s: &mut Self,
                _: &$Dev,
                e: $dev_mod::Event,
                _: &(),
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                match e {
                    $dev_mod::Event::DataOffer { id } => s.on_data_offer(Off::$V(id)),
                    $dev_mod::Event::Selection { id } => s.on_selection(id.map(Off::$V)),
                    $dev_mod::Event::PrimarySelection { id } => s.on_primary(id.map(Off::$V)),
                    $dev_mod::Event::Finished => s.detach_seat(qh, "device finished"),
                    _ => {}
                }
            }
            event_created_child!(State, $Dev, [
                $dev_mod::EVT_DATA_OFFER_OPCODE => ($Off, ()),
            ]);
        }
        impl Dispatch<$Off, ()> for State {
            fn event(
                s: &mut Self,
                o: &$Off,
                e: $off_mod::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $off_mod::Event::Offer { mime_type } = e {
                    s.on_offer_mime(o.id(), mime_type);
                }
            }
        }
        impl Dispatch<$Src, u64> for State {
            fn event(
                s: &mut Self,
                _: &$Src,
                e: $src_mod::Event,
                id: &u64,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match e {
                    $src_mod::Event::Send { mime_type, fd } => s.on_send(*id, &mime_type, fd),
                    $src_mod::Event::Cancelled => s.on_cancelled(*id),
                    _ => {}
                }
            }
        }
    };
}

family!(
    Ext,
    ExtDataControlManagerV1,
    ExtDataControlDeviceV1,
    ext_data_control_device_v1,
    ExtDataControlSourceV1,
    ext_data_control_source_v1,
    ExtDataControlOfferV1,
    ext_data_control_offer_v1
);
family!(
    Wlr,
    ZwlrDataControlManagerV1,
    ZwlrDataControlDeviceV1,
    zwlr_data_control_device_v1,
    ZwlrDataControlSourceV1,
    zwlr_data_control_source_v1,
    ZwlrDataControlOfferV1,
    zwlr_data_control_offer_v1
);
