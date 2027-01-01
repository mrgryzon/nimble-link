// SPDX-License-Identifier: GPL-3.0-or-later
//! The [`ClipboardBackend`] trait and its event, option and error types.

use std::future::Future;
use std::pin::Pin;

use tokio::sync::mpsc;

use crate::detect::BackendKind;
use crate::mime;

/// Boxed future returned by the trait methods (see the crate docs for why not `async fn`).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Capacity of the event channel returned by [`ClipboardBackend::take_events`].
pub const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Errors of clipboard operations. Never contains clipboard content.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardError {
    /// The selection holds more than `max_bytes` (reading stopped at the cap).
    #[error("clipboard content larger than {max_bytes} bytes")]
    TooLarge {
        /// The cap that was exceeded.
        max_bytes: usize,
    },
    /// The text MIME's data is not valid UTF-8.
    #[error("clipboard text is not valid UTF-8")]
    InvalidUtf8,
    /// The selection is empty or holds zero bytes of text.
    #[error("clipboard is empty")]
    Empty,
    /// The selection offers no usable text MIME (see [`crate::mime::best_text_mime`]), or it
    /// disappeared between the event and the read (another copy replaced it).
    #[error("clipboard has no text")]
    NoText,
    /// The selection has no image form, or has text (which wins,
    /// [`crate::mime::best_image_mime`]).
    #[error("clipboard has no image")]
    NoImage,
    /// The selection changed while it was read, so what was read is dropped. A `Selection` event
    /// for the new content follows.
    #[error("the clipboard changed while it was read")]
    Changed,
    /// The backend cannot do this.
    #[error("not supported by this backend")]
    Unsupported,
    /// I/O error while reading or serving data.
    #[error("clipboard I/O error: {0}")]
    Io(String),
    /// The backend is gone (it already emitted [`ClipboardEvent::Lost`]).
    #[error("clipboard backend lost: {0}")]
    Lost(String),
    /// Any other backend failure (protocol error, request denied, timeout).
    #[error("clipboard backend error: {0}")]
    Backend(String),
}

/// A change of the CLIPBOARD selection (PRIMARY is never reported).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionEvent {
    /// The MIME types offered by the new owner, in the owner's order. Empty: the selection now
    /// has no owner (cleared). Never contains content.
    pub mimes: Vec<String>,
    /// `true` for the state that exists when the backend attaches (Wayland: the events the
    /// compositor sends on creating the data device; X11: the owner found at start; portal: the
    /// first report). It is state, not a user copy: the daemon must not sync it as a change.
    pub initial: bool,
    /// The offer carries [`crate::MARKER_MIME`]: written by a Nibble Link process on this machine
    /// (ours or another instance). The daemon ignores it (echo, docs/protocol/05 §5.9).
    pub own_marker: bool,
    /// The MIME list carries [`crate::SENSITIVE_HINT_MIME`] (docs/protocol/05 §5.8).
    pub sensitive: bool,
}

impl SelectionEvent {
    /// Builds an event from a MIME list, computing `own_marker` and `sensitive`.
    pub fn new(mimes: Vec<String>, initial: bool) -> Self {
        let own_marker = mime::has_marker(&mimes);
        let sensitive = mime::is_sensitive(&mimes);
        Self {
            mimes,
            initial,
            own_marker,
            sensitive,
        }
    }

    /// The text MIME [`ClipboardBackend::read_text`] would read, if any.
    pub fn text_mime(&self) -> Option<&str> {
        mime::best_text_mime(&self.mimes)
    }

    /// The image [`ClipboardBackend::read_image`] would read, if any (canonical name). `None`
    /// when the selection has text.
    pub fn image_mime(&self) -> Option<&'static str> {
        mime::best_image_mime(&self.mimes).map(|(_, canonical)| canonical)
    }

    /// `true` if the daemon should consider syncing it: not initial, not our echo, has text.
    /// (Sensitivity and policy are still the daemon's decision.)
    pub fn is_foreign_text_change(&self) -> bool {
        !self.initial && !self.own_marker && self.text_mime().is_some()
    }
}

/// What [`ClipboardBackend::read_text`] read: the text and the facts of the offer it came from.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadText {
    /// Validated, non-empty text.
    pub text: String,
    /// The offer carries [`crate::SENSITIVE_HINT_MIME`] (docs/protocol/05 §5.8).
    pub sensitive: bool,
    /// The offer was written by a Nibble Link process (docs/protocol/05 §5.9).
    pub own_marker: bool,
}

impl ReadText {
    /// `text` as read from an offer with this MIME list.
    pub fn new(text: String, mimes: &[String]) -> Self {
        Self {
            text,
            sensitive: mime::is_sensitive(mimes),
            own_marker: mime::has_marker(mimes),
        }
    }
}

impl std::fmt::Debug for ReadText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the text.
        f.debug_struct("ReadText")
            .field("len", &self.text.len())
            .field("sensitive", &self.sensitive)
            .field("own_marker", &self.own_marker)
            .finish()
    }
}

/// What [`ClipboardBackend::read_image`] read: the bytes, untouched, and the facts of the offer.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadImage {
    /// One of [`crate::IMAGE_MIMES`].
    pub mime: &'static str,
    /// Non-empty; not checked further.
    pub data: Vec<u8>,
    /// As [`ReadText::sensitive`].
    pub sensitive: bool,
    /// As [`ReadText::own_marker`].
    pub own_marker: bool,
}

impl ReadImage {
    /// `data` as read from an offer with this MIME list; `Err(Empty)` for no bytes.
    pub fn new(
        mime: &'static str,
        data: Vec<u8>,
        mimes: &[String],
    ) -> Result<Self, ClipboardError> {
        if data.is_empty() {
            return Err(ClipboardError::Empty);
        }
        Ok(Self {
            mime,
            data,
            sensitive: mime::is_sensitive(mimes),
            own_marker: mime::has_marker(mimes),
        })
    }
}

impl std::fmt::Debug for ReadImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the image.
        f.debug_struct("ReadImage")
            .field("mime", &self.mime)
            .field("len", &self.data.len())
            .field("sensitive", &self.sensitive)
            .field("own_marker", &self.own_marker)
            .finish()
    }
}

/// Everything a backend reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// The CLIPBOARD selection changed (or, with `initial`, its state at attach).
    Selection(SelectionEvent),
    /// Our source (from `write_text`) was replaced by another owner. Informational: a
    /// [`Selection`](Self::Selection) event for the replacement follows or precedes it (order is
    /// not guaranteed). The backend has already dropped the source.
    Cancelled,
    /// The backend died for good (compositor gone, portal session closed, X server gone). Last
    /// event; the channel closes after it. The daemon re-runs detection and starts a new backend.
    Lost(String),
    /// The user ended the clipboard access (GNOME's "stop sharing" button). Last event; the
    /// channel closes after it. The daemon connects again only when the user asks.
    Stopped,
    /// The screen was locked and the desktop ended the access with it (GNOME). Last event; the
    /// channel closes after it. The daemon connects again, which waits for the unlock.
    Locked,
    /// A recoverable fault (a failed serve to one reader, a malformed offer). The backend keeps
    /// running. For logging and metrics; no action required.
    Failed(String),
}

/// Options of [`ClipboardBackend::write_text`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// Content of [`crate::MARKER_MIME`], `<origin base32>.<counter>` (docs/protocol/05 §5.9).
    /// `None`: no marker is offered, so the write cannot be recognised as an echo.
    pub marker: Option<String>,
    /// Also offer [`crate::SENSITIVE_HINT_MIME`] = `secret` so clipboard managers skip the item.
    pub sensitive: bool,
}

/// A clipboard backend. See the [crate docs](crate) for the contract.
///
/// Object safe: use as `Arc<dyn ClipboardBackend>`.
pub trait ClipboardBackend: Send + Sync + 'static {
    /// Which implementation this is.
    fn kind(&self) -> BackendKind;

    /// Takes the event stream. Returns `Some` the first time and `None` afterwards.
    /// Events start flowing once the backend is attached (the `initial` ones first).
    /// The channel is bounded ([`EVENT_CHANNEL_CAPACITY`]): drain it promptly. While it is full a
    /// backend may drop everything but the newest `Selection` and `Lost`.
    fn take_events(&self) -> Option<mpsc::Receiver<ClipboardEvent>>;

    /// Reads the **current** selection as text, off the event thread, reading at most
    /// `max_bytes` bytes of the chosen MIME (`TooLarge` beyond that; nothing larger is buffered).
    /// Picks the best text MIME ([`crate::mime::best_text_mime`]) and returns validated, non-empty
    /// UTF-8, unmodified (no newline or BOM handling). The selection may have changed since the
    /// event, so decide from [`ReadText`], whose facts belong to the offer that was read, and never
    /// from the event. `Err(Changed)` if a backend cannot tell which offer the text came from.
    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>>;

    /// Becomes the selection owner offering `text` as text (all of [`crate::TEXT_MIMES_WRITE`]),
    /// plus the marker and hint MIMEs per `opts`. The source is kept and served (never blocking
    /// the event loop) until another owner replaces it ([`ClipboardEvent::Cancelled`]), `clear`
    /// or `shutdown`. Resolves once the selection is set. A `Selection` event with `own_marker`
    /// (when a marker was given) usually follows; the daemon ignores it.
    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>>;

    /// [`read_text`](Self::read_text) for the image of a selection without text
    /// ([`crate::mime::best_image_mime`]; `NoImage` otherwise). At most `max_bytes`.
    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>>;

    /// [`write_text`](Self::write_text) for an image: offers `data` under `mime` (one of
    /// [`crate::IMAGE_MIMES`]) only, plus the marker and hint. `data` is shared, not copied.
    fn write_image(
        &self,
        mime: &'static str,
        data: std::sync::Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>>;

    /// Clears the selection **only if our source is still the owner** (TTL clears of sensitive
    /// items, docs/protocol/05 §5.8). `Ok(true)` if cleared, `Ok(false)` if someone else owns it
    /// now (nothing done). The portal replaces the item with an empty text instead of dropping the
    /// selection, because GNOME would bring the old text back.
    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>>;

    /// Stops the backend. Selections served by it vanish (ADR 0003 #4: exit clears everywhere).
    /// Idempotent. No `Lost` event is sent for a requested shutdown; the channel just closes.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_text_debug_has_no_content() {
        let mimes = [crate::SENSITIVE_HINT_MIME.to_owned()];
        let r = ReadText::new("hunter2".into(), &mimes);
        assert!(r.sensitive && !r.own_marker);
        let d = format!("{r:?}");
        assert!(!d.contains("hunter2") && d.contains("len: 7"), "{d}");
    }
}
