// SPDX-License-Identifier: GPL-3.0-or-later
//! The clipboard backend contract of Nibble Link, backend detection, and a fake backend.
//!
//! This crate does not depend on `nibble-core`. The real backends: Wayland data-control
//! ext/wlr ([`WaylandBackend`], feature `wayland`), X11 ([`X11Backend`], feature `x11`), portal
//! ([`PortalBackend`], feature `portal`). The daemon drives them only through
//! [`ClipboardBackend`].
//!
//! # Contract (read this before implementing a backend)
//!
//! **Scope.** Only the CLIPBOARD selection: text, or one image where a copy has no text. PRIMARY is bound where the protocol
//! needs it (wlr manager v2) but never reported.
//!
//! **Async style.** Methods return [`BoxFuture`] (`Pin<Box<dyn Future + Send>>`) instead of
//! `async fn`, so the trait is object safe and works as `Arc<dyn ClipboardBackend>` shared with a
//! tokio task, without the `async_trait` dependency. A backend owns whatever thread its
//! library needs (Wayland event loop, X11 loop, zbus task); the futures only talk to it through
//! channels and `spawn_blocking`/dedicated threads. Futures are cancel-safe: dropping one never
//! leaves the selection half-written. Construction is the backend's own `async fn connect(..)`,
//! not part of the trait.
//!
//! **Thread model.** Backend callbacks (Wayland dispatch, X11 events) run on the backend's thread
//! and must never block: reading a selection and serving `send` requests happen on separate
//! threads or non-blockingly (ADR 0003: a blocking write into a pipe stalls the event loop).
//! Events are delivered through the bounded channel from [`ClipboardBackend::take_events`], taken
//! once by the daemon. The thread that answers reads must never wait for room in it: the daemon
//! may be waiting for that read.
//!
//! **Events** ([`ClipboardEvent`]):
//! - [`SelectionEvent`] per CLIPBOARD change, with the offered MIME list (never content).
//! - `initial = true` for the state present when the backend attaches (Wayland sends the current
//!   selection right after the data device is created; ADR 0003 #4). The backend should send
//!   exactly one `initial` event (possibly with an empty list) before any other and never again.
//!   The daemon treats it as state, not as a user copy.
//! - `own_marker`: the offer contains [`MARKER_MIME`]. Data-control gives the owner no source
//!   identity for its own events (ADR 0003 #3), so the marker is the echo test. Foreign sources
//!   never have it. Every Nibble Link write offers it (when `WriteOptions::marker` is set).
//! - `sensitive`: the list contains [`SENSITIVE_HINT_MIME`] (docs/protocol/05 §5.8), decided
//!   before any content is read, see [`is_sensitive`].
//! - [`ClipboardEvent::Cancelled`]: our source was replaced; the backend already dropped it.
//! - [`ClipboardEvent::Lost`]: the backend is dead for good; last event, then the channel closes.
//!   The daemon re-runs detection ([`probe`] + [`detect`]) and starts a new backend.
//!   [`ClipboardEvent::Stopped`] and [`ClipboardEvent::Locked`] end a backend the same way (GNOME
//!   portal).
//!   [`ClipboardEvent::Failed`] is recoverable and informational.
//!
//! **Reading.** [`ClipboardBackend::read_text`] reads the *current* selection with a hard byte
//! cap; the backend stops reading at `max_bytes + 1` ([`read_capped`] does this for any
//! `std::io::Read`) and reports `TooLarge`. Output is validated non-empty UTF-8 ([`decode_text`]).
//! The text MIME is chosen with [`best_text_mime`]. Reading may race with a newer copy, so the
//! result ([`ReadText`]) says whether the offer that was read was sensitive or our own; callers
//! decide from that, not from the event. [`ClipboardBackend::read_image`] is the same for the image
//! of a selection without text ([`best_image_mime`]).
//!
//! **Writing.** [`ClipboardBackend::write_text`] offers [`TEXT_MIMES_WRITE`] (and
//! [`ClipboardBackend::write_image`] the image's one MIME type), the marker and the hint, keeps serving until replaced (the selection is empty once the process exits, ADR 0003
//! #4, so the daemon must stay alive while an applied item should be pasteable).
//! [`ClipboardBackend::clear`] clears only our own source; the portal replaces it with an empty text.
//!
//! **Logging.** Never log content, hashes of content, or MIME lists of password items beyond the
//! boolean flag. Lengths and item ids only (docs/protocol/07 §7.6). [`ClipboardError`] never
//! carries content.
//!
//! # Detection
//!
//! [`detect`] / [`choose_backend`] are pure functions over a [`Probe`] (Wayland globals, portal,
//! X11). The probes ([`probe`], features `wayland`, `x11`, `portal`) fill it with timeouts and
//! never hang. Exactly one backend is chosen; X11 inside a Wayland session is only the degraded
//! last resort ([`Detection::degraded`]).
//!
//! # Testing
//!
//! [`FakeBackend`] (feature `fake`, always in this crate's tests) implements the trait in memory
//! with controls for foreign and sensitive copies, echo, cancel, loss and failure.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod backend;
mod detect;
#[cfg(any(test, feature = "fake"))]
mod fake;
mod limits;
mod mime;
#[cfg(any(feature = "wayland", feature = "portal"))]
mod outbox;
#[cfg(feature = "portal")]
mod portal;
mod probe;
#[cfg(feature = "wayland")]
mod wayland;
#[cfg(feature = "x11")]
mod x11;

pub use backend::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, EVENT_CHANNEL_CAPACITY, ReadImage,
    ReadText, SelectionEvent, WriteOptions,
};
pub use detect::{
    BackendKind, Detection, EXT_GLOBAL, Probe, WLR_GLOBAL, WaylandProbe, choose_backend, detect,
};
#[cfg(any(test, feature = "fake"))]
pub use fake::FakeBackend;
pub use limits::{decode_text, read_capped};
pub use mime::{
    IMAGE_MIMES, MARKER_MIME, SENSITIVE_HINT_MIME, SENSITIVE_HINT_VALUE, TEXT_MIMES_READ,
    TEXT_MIMES_WRITE, TEXT_UTF8_MIME, best_image_mime, best_text_mime, has_marker, is_sensitive,
    offers,
};
#[cfg(feature = "portal")]
pub use portal::{ConsentEvent, MemoryTokenStore, PortalBackend, RestoreTokenStore};
pub use probe::{
    DEFAULT_PROBE_TIMEOUT, detect_backend, probe, probe_portal, probe_wayland, probe_x11,
};
#[cfg(feature = "wayland")]
pub use wayland::{ProtocolPreference, WaylandBackend};
#[cfg(feature = "x11")]
pub use x11::X11Backend;
