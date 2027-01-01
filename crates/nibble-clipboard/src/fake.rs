// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory [`ClipboardBackend`] for tests of the daemon and the testkit.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::mpsc;

use crate::backend::{
    BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, EVENT_CHANNEL_CAPACITY, ReadImage,
    ReadText, SelectionEvent, WriteOptions,
};
use crate::detect::BackendKind;
use crate::limits::decode_text;
use crate::mime::{
    MARKER_MIME, SENSITIVE_HINT_MIME, TEXT_MIMES_WRITE, best_image_mime, best_text_mime,
};

#[derive(Clone, Debug)]
struct Content {
    mimes: Vec<String>,
    /// Bytes of the best text MIME, else of the best image MIME.
    data: Vec<u8>,
    /// Set when the content was written through `write_text`.
    ours: bool,
}

struct State {
    current: Option<Content>,
    tx: Option<mpsc::Sender<ClipboardEvent>>,
    rx: Option<mpsc::Receiver<ClipboardEvent>>,
    lost: Option<String>,
    shut_down: bool,
    writes: Vec<(String, WriteOptions)>,
    image_writes: Vec<ImageWrite>,
}

/// One `write_image`: MIME, bytes, options.
type ImageWrite = (&'static str, Arc<[u8]>, WriteOptions);

/// In-memory clipboard with test controls. Cheap to clone (shared state).
#[derive(Clone)]
pub struct FakeBackend {
    kind: BackendKind,
    st: Arc<Mutex<State>>,
}

impl std::fmt::Debug for FakeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never prints clipboard content.
        f.debug_struct("FakeBackend")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackend {
    /// Empty clipboard, reports [`BackendKind::ExtDataControl`].
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            kind: BackendKind::ExtDataControl,
            st: Arc::new(Mutex::new(State {
                current: None,
                tx: Some(tx),
                rx: Some(rx),
                lost: None,
                shut_down: false,
                writes: Vec::new(),
                image_writes: Vec::new(),
            })),
        }
    }

    /// Like [`new`](Self::new) but the clipboard already holds `text` from another application;
    /// the `initial` event is queued as a real backend would on attach.
    pub fn with_initial_text(text: &str) -> Self {
        let f = Self::new();
        let mimes = text_mimes(false);
        f.set_foreign(mimes, text.as_bytes().to_vec(), true);
        f
    }

    /// Overrides the reported kind.
    pub fn with_kind(mut self, kind: BackendKind) -> Self {
        self.kind = kind;
        self
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().expect("fake backend mutex poisoned")
    }

    fn emit(st: &State, ev: ClipboardEvent) {
        if let Some(tx) = &st.tx {
            let _ = tx.try_send(ev);
        }
    }

    fn set_foreign(&self, mimes: Vec<String>, data: Vec<u8>, initial: bool) {
        let mut st = self.lock();
        if st.lost.is_some() || st.shut_down {
            return;
        }
        let replaced_ours = st.current.as_ref().is_some_and(|c| c.ours);
        st.current = Some(Content {
            mimes: mimes.clone(),
            data,
            ours: false,
        });
        if replaced_ours {
            Self::emit(&st, ClipboardEvent::Cancelled);
        }
        Self::emit(
            &st,
            ClipboardEvent::Selection(SelectionEvent::new(mimes, initial)),
        );
    }

    /// Another application copies `text` (plain text MIMEs only). Emits `Cancelled` first if our
    /// source was the owner, then the `Selection` event.
    pub fn simulate_foreign_copy(&self, text: &str) {
        self.set_foreign(text_mimes(false), text.as_bytes().to_vec(), false);
    }

    /// A password manager copies `text` (text MIMEs plus the hint MIME).
    pub fn simulate_sensitive_copy(&self, text: &str) {
        self.set_foreign(text_mimes(true), text.as_bytes().to_vec(), false);
    }

    /// Another application copies arbitrary MIMEs; `data` is the bytes of the best text or image MIME.
    pub fn simulate_copy_mimes(&self, mimes: &[&str], data: &[u8]) {
        self.set_foreign(
            mimes.iter().map(|s| s.to_string()).collect(),
            data.to_vec(),
            false,
        );
    }

    /// Another application copies text with the marker MIME (a second Nibble Link instance).
    pub fn simulate_marked_copy(&self, text: &str) {
        let mut m = text_mimes(false);
        m.push(MARKER_MIME.to_string());
        self.set_foreign(m, text.as_bytes().to_vec(), false);
    }

    /// The owner clears the selection (an event with an empty MIME list).
    pub fn simulate_clear_by_other(&self) {
        let mut st = self.lock();
        if st.current.take().is_some_and(|c| c.ours) {
            Self::emit(&st, ClipboardEvent::Cancelled);
        }
        Self::emit(
            &st,
            ClipboardEvent::Selection(SelectionEvent::new(Vec::new(), false)),
        );
    }

    /// Our source is cancelled without a replacement being reported (event only).
    pub fn simulate_cancel(&self) {
        let mut st = self.lock();
        if st.current.as_ref().is_some_and(|c| c.ours) {
            st.current = None;
        }
        Self::emit(&st, ClipboardEvent::Cancelled);
    }

    /// The backend dies: `Lost` is emitted, the channel closes, later calls fail with `Lost`.
    pub fn simulate_loss(&self, reason: &str) {
        let mut st = self.lock();
        if st.lost.is_some() {
            return;
        }
        st.lost = Some(reason.to_string());
        Self::emit(&st, ClipboardEvent::Lost(reason.to_string()));
        st.tx = None;
    }

    /// The desktop ends the access: `end` ([`ClipboardEvent::Stopped`] or
    /// [`ClipboardEvent::Locked`]) is emitted and the channel closes.
    pub fn simulate_end(&self, end: ClipboardEvent) {
        let mut st = self.lock();
        st.lost = Some("ended".into());
        Self::emit(&st, end);
        st.tx = None;
    }

    /// A recoverable fault is reported.
    pub fn simulate_failure(&self, reason: &str) {
        Self::emit(&self.lock(), ClipboardEvent::Failed(reason.to_string()));
    }

    /// What the daemon wrote so far (text, options), oldest first. Test-only: real backends
    /// never expose content this way.
    pub fn writes(&self) -> Vec<(String, WriteOptions)> {
        self.lock().writes.clone()
    }

    /// The images the daemon wrote so far (MIME, bytes, options), oldest first.
    pub fn image_writes(&self) -> Vec<ImageWrite> {
        self.lock().image_writes.clone()
    }

    /// MIME list currently offered, as another application would see it.
    pub fn current_mimes(&self) -> Vec<String> {
        self.lock()
            .current
            .as_ref()
            .map(|c| c.mimes.clone())
            .unwrap_or_default()
    }

    /// Whether our source currently owns the selection.
    pub fn owns_selection(&self) -> bool {
        self.lock().current.as_ref().is_some_and(|c| c.ours)
    }

    /// Whether `shutdown` was called.
    pub fn is_shut_down(&self) -> bool {
        self.lock().shut_down
    }

    /// Takes the selection with our own content, as a real backend's write does.
    fn own(st: &mut State, mut mimes: Vec<String>, data: Vec<u8>, opts: &WriteOptions) {
        if opts.sensitive {
            mimes.push(SENSITIVE_HINT_MIME.to_string());
        }
        if opts.marker.is_some() {
            mimes.push(MARKER_MIME.to_string());
        }
        // Replacing our own source cancels the old one, as on Wayland.
        if st.current.as_ref().is_some_and(|c| c.ours) {
            Self::emit(st, ClipboardEvent::Cancelled);
        }
        st.current = Some(Content {
            mimes: mimes.clone(),
            data,
            ours: true,
        });
        Self::emit(
            st,
            ClipboardEvent::Selection(SelectionEvent::new(mimes, false)),
        );
    }

    fn check_alive(st: &State) -> Result<(), ClipboardError> {
        match &st.lost {
            Some(r) => Err(ClipboardError::Lost(r.clone())),
            None if st.shut_down => Err(ClipboardError::Lost("shut down".into())),
            None => Ok(()),
        }
    }
}

fn text_mimes(sensitive: bool) -> Vec<String> {
    let mut m: Vec<String> = TEXT_MIMES_WRITE.iter().map(|s| s.to_string()).collect();
    if sensitive {
        m.push(SENSITIVE_HINT_MIME.to_string());
    }
    m
}

impl ClipboardBackend for FakeBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn take_events(&self) -> Option<mpsc::Receiver<ClipboardEvent>> {
        self.lock().rx.take()
    }

    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>> {
        Box::pin(async move {
            let st = self.lock();
            Self::check_alive(&st)?;
            let c = st.current.as_ref().ok_or(ClipboardError::Empty)?;
            best_text_mime(&c.mimes).ok_or(ClipboardError::NoText)?;
            if c.data.len() > max_bytes {
                return Err(ClipboardError::TooLarge { max_bytes });
            }
            let text = decode_text(c.data.clone())?;
            Ok(ReadText::new(text, &c.mimes))
        })
    }

    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            let mut st = self.lock();
            Self::check_alive(&st)?;
            Self::own(&mut st, text_mimes(false), text.clone().into_bytes(), &opts);
            st.writes.push((text, opts));
            Ok(())
        })
    }

    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>> {
        Box::pin(async move {
            let st = self.lock();
            Self::check_alive(&st)?;
            let c = st.current.as_ref().ok_or(ClipboardError::Empty)?;
            let (_, mime) = best_image_mime(&c.mimes).ok_or(ClipboardError::NoImage)?;
            if c.data.len() > max_bytes {
                return Err(ClipboardError::TooLarge { max_bytes });
            }
            ReadImage::new(mime, c.data.clone(), &c.mimes)
        })
    }

    fn write_image(
        &self,
        mime: &'static str,
        data: Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            let mut st = self.lock();
            Self::check_alive(&st)?;
            Self::own(&mut st, vec![mime.to_string()], data.to_vec(), &opts);
            st.image_writes.push((mime, data, opts));
            Ok(())
        })
    }

    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>> {
        Box::pin(async move {
            let mut st = self.lock();
            Self::check_alive(&st)?;
            if !st.current.as_ref().is_some_and(|c| c.ours) {
                return Ok(false);
            }
            st.current = None;
            Self::emit(
                &st,
                ClipboardEvent::Selection(SelectionEvent::new(Vec::new(), false)),
            );
            Ok(true)
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut st = self.lock();
            st.shut_down = true;
            if st.current.as_ref().is_some_and(|c| c.ours) {
                st.current = None;
            }
            st.tx = None;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::offers;

    async fn next(rx: &mut mpsc::Receiver<ClipboardEvent>) -> ClipboardEvent {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("event")
            .expect("open")
    }

    fn sel(ev: ClipboardEvent) -> SelectionEvent {
        match ev {
            ClipboardEvent::Selection(s) => s,
            e => panic!("expected selection, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn events_taken_once_and_initial_flagged() {
        let f = FakeBackend::with_initial_text("old");
        let mut rx = f.take_events().unwrap();
        assert!(f.take_events().is_none());
        let s = sel(next(&mut rx).await);
        assert!(s.initial && !s.is_foreign_text_change());
        assert_eq!(f.read_text(100).await.unwrap().text, "old");
    }

    #[tokio::test]
    async fn foreign_copy_and_sensitive() {
        let f = FakeBackend::new();
        let mut rx = f.take_events().unwrap();
        f.simulate_foreign_copy("hello");
        let s = sel(next(&mut rx).await);
        assert!(s.is_foreign_text_change() && !s.sensitive && !s.own_marker);
        assert_eq!(s.text_mime(), Some("text/plain;charset=utf-8"));
        f.simulate_sensitive_copy("pw");
        let s = sel(next(&mut rx).await);
        assert!(s.sensitive && s.is_foreign_text_change());
        assert!(f.read_text(10).await.unwrap().sensitive);
        f.simulate_marked_copy("m");
        let r = f.read_text(10).await.unwrap();
        assert!(r.own_marker && !r.sensitive);
    }

    #[tokio::test]
    async fn own_write_echoes_with_marker_and_cancel_on_replace() {
        let f = FakeBackend::new();
        let mut rx = f.take_events().unwrap();
        let opts = WriteOptions {
            marker: Some("ABC.1".into()),
            sensitive: true,
        };
        f.write_text("x".into(), opts).await.unwrap();
        let s = sel(next(&mut rx).await);
        assert!(s.own_marker && s.sensitive && !s.is_foreign_text_change());
        assert!(f.owns_selection());
        f.simulate_foreign_copy("y");
        assert_eq!(next(&mut rx).await, ClipboardEvent::Cancelled);
        assert!(!sel(next(&mut rx).await).own_marker);
        assert!(!f.owns_selection());
        assert_eq!(f.read_text(10).await.unwrap().text, "y");
    }

    #[tokio::test]
    async fn write_without_marker_has_no_marker_mime() {
        let f = FakeBackend::new();
        f.write_text("x".into(), WriteOptions::default())
            .await
            .unwrap();
        assert!(!offers(&f.current_mimes(), MARKER_MIME));
        assert!(!offers(&f.current_mimes(), SENSITIVE_HINT_MIME));
    }

    #[tokio::test]
    async fn clear_only_when_owner() {
        let f = FakeBackend::new();
        f.write_text("x".into(), WriteOptions::default())
            .await
            .unwrap();
        assert!(f.clear().await.unwrap());
        assert_eq!(f.read_text(10).await, Err(ClipboardError::Empty));
        f.simulate_foreign_copy("z");
        assert!(!f.clear().await.unwrap());
        assert_eq!(f.read_text(10).await.unwrap().text, "z");
    }

    #[tokio::test]
    async fn read_cap_and_validation() {
        let f = FakeBackend::new();
        f.simulate_foreign_copy("12345");
        assert_eq!(f.read_text(5).await.unwrap().text, "12345");
        assert_eq!(
            f.read_text(4).await,
            Err(ClipboardError::TooLarge { max_bytes: 4 })
        );
        f.simulate_copy_mimes(&["text/plain"], &[0xff, 0xfe]);
        assert_eq!(f.read_text(10).await, Err(ClipboardError::InvalidUtf8));
        f.simulate_copy_mimes(&["image/png"], b"x");
        assert_eq!(f.read_text(10).await, Err(ClipboardError::NoText));
    }

    #[tokio::test]
    async fn marked_foreign_copy_is_echo() {
        let f = FakeBackend::new();
        let mut rx = f.take_events().unwrap();
        f.simulate_marked_copy("t");
        let s = sel(next(&mut rx).await);
        assert!(s.own_marker && !s.is_foreign_text_change());
    }

    #[tokio::test]
    async fn cancel_and_loss() {
        let f = FakeBackend::new();
        let mut rx = f.take_events().unwrap();
        f.write_text("x".into(), WriteOptions::default())
            .await
            .unwrap();
        let _ = next(&mut rx).await;
        f.simulate_cancel();
        assert_eq!(next(&mut rx).await, ClipboardEvent::Cancelled);
        f.simulate_failure("bad offer");
        assert_eq!(
            next(&mut rx).await,
            ClipboardEvent::Failed("bad offer".into())
        );
        f.simulate_loss("compositor gone");
        assert_eq!(
            next(&mut rx).await,
            ClipboardEvent::Lost("compositor gone".into())
        );
        assert!(rx.recv().await.is_none());
        assert!(matches!(f.read_text(1).await, Err(ClipboardError::Lost(_))));
        assert!(matches!(
            f.write_text("a".into(), WriteOptions::default()).await,
            Err(ClipboardError::Lost(_))
        ));
    }

    #[tokio::test]
    async fn shutdown_closes_channel_without_lost() {
        let f = FakeBackend::new();
        let mut rx = f.take_events().unwrap();
        f.write_text("x".into(), WriteOptions::default())
            .await
            .unwrap();
        let _ = next(&mut rx).await;
        f.shutdown().await;
        f.shutdown().await;
        assert!(rx.recv().await.is_none());
        assert!(f.is_shut_down() && !f.owns_selection());
    }

    #[tokio::test]
    async fn usable_as_dyn_in_a_task() {
        let b: Arc<dyn ClipboardBackend> = Arc::new(FakeBackend::new());
        let b2 = b.clone();
        let h = tokio::spawn(async move {
            b2.write_text("t".into(), WriteOptions::default())
                .await
                .unwrap();
            b2.read_text(8).await
        });
        assert_eq!(h.await.unwrap().unwrap().text, "t");
    }
}
