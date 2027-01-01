// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop notifications through `org.freedesktop.Notifications` (`notify-rust`).
//!
//! Only a waiting copy carries content, the start of its text ([`nibble_core::Preview`]); every
//! other [`nibble_core::Notification`] cannot. Names of peers and files, and that text, are
//! untrusted: [`render`] strips control, bidi and invisible characters, replaces what could become
//! markup and truncates; the rest is escaped (notification servers render a subset of HTML in the
//! body). Nothing of it is logged.
//!
//! [`DesktopNotifier::notify`] never blocks: it applies the [`Limiter`], then queues the
//! rendered text for a worker thread (own current-thread runtime); when the queue is full or
//! the notification service is missing the notification is dropped (logged at debug).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nibble_core::{Buttons, Notification, Notifier, WaitingKind};
use tokio::sync::mpsc;
use tokio::task::{JoinSet, LocalSet};

use crate::secrets::APP_ID;

/// Human-readable application name shown by the notification server.
const APP_NAME: &str = "Nibble Link";
/// At most one "clip received" notification per peer per this long.
pub const CLIP_WINDOW: Duration = Duration::from_secs(10);
/// Repeats of the same non-clip notification are suppressed for this long.
pub const OTHER_WINDOW: Duration = Duration::from_secs(60);
const MAX_NAME_CHARS: usize = 48;
/// Characters of a waiting text that a notification shows.
const MAX_PREVIEW_CHARS: usize = 100;
const QUEUE: usize = 16;
/// File names listed in one notification.
const MAX_FILES: usize = 3;
/// Notifications with buttons that are waited for at a time; the buttons of further ones do nothing.
const MAX_WAITING: usize = 32;
/// A question stays as long as the core waits for the answer.
const ASK_MS: u32 = 5 * 60 * 1000;

/// Text of a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Title.
    pub summary: String,
    /// Body (plain text with `&` escaped; names from a peer have no `<` or `>`).
    pub body: String,
    /// The sender exits right after it: it must stay on screen without it.
    pub lasting: bool,
    /// The body shows copied text: no desktop should write it to disk.
    pub content: bool,
}

// The set of `text::hidden` in `nibble-gtk` (the window) and of `Pairing.kt` (the app):
// controls (and so newlines), bidi, zero-width, and the line and paragraph separators.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn clean_name(name: &str) -> String {
    let shown = name.chars().filter(|&c| !hidden(c)).take(MAX_NAME_CHARS);
    let t = inert(shown.collect::<String>().trim());
    if t.is_empty() {
        "Unnamed device".into()
    } else {
        t
    }
}

/// A name that another device chose, as body text. Escaping alone is not enough: some servers
/// (DankMaterialShell) decode `&lt;` first and read markup afterwards. So `<` and `>` become
/// look-alikes, and `&` a `+` where it starts an entity: not every font has a look-alike for it.
/// Other `&` stay, so that a link is still the same link.
fn inert(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.char_indices() {
        out.push(match c {
            '&' if starts_entity(&name[i + 1..]) => '+',
            '<' => '\u{2039}',
            '>' => '\u{203a}',
            c => c,
        });
    }
    escape(&out)
}

/// Whether `&` before `rest` could be read as an entity, such as `&lt;` or `&#60;`.
fn starts_entity(rest: &str) -> bool {
    rest.split_once(|c: char| !c.is_alphanumeric() && c != '#')
        .is_some_and(|(name, _)| !name.is_empty() && rest[name.len()..].starts_with(';'))
}

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

/// A name for the title, which is plain text: nothing is escaped, and nothing in it can be
/// read as markup.
fn title_name(name: &str) -> String {
    let shown = name.chars().filter(|&c| !hidden(c)).take(MAX_NAME_CHARS);
    let t = shown.collect::<String>();
    let t = t
        .trim()
        .replace('&', "+")
        .replace('<', "\u{2039}")
        .replace('>', "\u{203a}");
    if t.is_empty() {
        "Unnamed device".into()
    } else {
        t
    }
}

/// The start of a text on one line, inert. Line breaks and runs of space become one space.
fn clean_preview(text: &str) -> String {
    let mut out = String::new();
    let (mut count, mut space) = (0, false);
    for c in text.chars() {
        if c.is_whitespace() {
            space = count > 0;
            continue;
        }
        if hidden(c) {
            continue;
        }
        if count + usize::from(space) >= MAX_PREVIEW_CHARS {
            out.push('\u{2026}');
            break;
        }
        if std::mem::take(&mut space) {
            out.push(' ');
            count += 1;
        }
        out.push(c);
        count += 1;
    }
    inert(&out)
}

/// A file name; a long one is cut in the middle, so that its extension is visible.
fn clean_file(name: &str) -> String {
    let c: Vec<char> = name.chars().filter(|&c| !hidden(c)).collect();
    if c.len() <= MAX_NAME_CHARS {
        return inert(&c.iter().collect::<String>());
    }
    let (start, end) = (&c[..MAX_NAME_CHARS - 17], &c[c.len() - 16..]);
    inert(
        &start
            .iter()
            .chain(&['\u{2026}'])
            .chain(end)
            .collect::<String>(),
    )
}

fn file_list(names: &[String]) -> String {
    let mut lines: Vec<String> = names
        .iter()
        .take(MAX_FILES)
        .map(|n| clean_file(n))
        .collect();
    if names.len() > MAX_FILES {
        lines.push(format!("and {} more", names.len() - MAX_FILES));
    }
    lines.join("\n")
}

fn files(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

fn size(bytes: u64) -> String {
    // Below 1 kB, as the window says it.
    match bytes {
        1 => return "1 byte".into(),
        0..1000 => return format!("{bytes} bytes"),
        _ => {}
    }
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    let (mut n, mut unit) = (bytes as f64 / 1e3, 0);
    while n >= 999.5 && unit + 1 < UNITS.len() {
        n /= 1e3;
        unit += 1;
    }
    let digits = usize::from(n < 9.95);
    format!("{n:.digits$} {}", UNITS[unit])
}

/// The text for `n`. Pure; the only input from outside are the sanitized names.
pub fn render(n: &Notification) -> Rendered {
    let (summary, body) = match n {
        Notification::ClipReceived { peer_name } => (
            "Clipboard received".to_string(),
            format!("From {}", clean_name(peer_name)),
        ),
        Notification::ClipWaiting {
            peer_name,
            kind,
            size: bytes,
            preview,
        } => {
            let what = match kind {
                WaitingKind::Text => "Text",
                WaitingKind::Picture => "Picture",
                WaitingKind::Password => "Password",
            };
            let body = match (kind, preview) {
                // Neither its text nor how long it is.
                (WaitingKind::Password, _) => "It is not shown".to_string(),
                (WaitingKind::Text, Some(p)) if !clean_preview(&p.0).is_empty() => {
                    clean_preview(&p.0)
                }
                _ => format!("{what}, {}", size(*bytes)),
            };
            (format!("{what} from {}", title_name(peer_name)), body)
        }
        Notification::ClipNotTaken { gone: true } => (
            "Nothing copied".to_string(),
            "It is no longer there".to_string(),
        ),
        Notification::ClipNotTaken { gone: false } => (
            "Nothing copied".to_string(),
            "The clipboard is not available. Open Nibble Link to try again".to_string(),
        ),
        Notification::PairingRequest { peer_name } => (
            "Pairing request".to_string(),
            format!("{} wants to pair with this device", clean_name(peer_name)),
        ),
        Notification::PairingSucceeded { peer_name } => (
            "Paired".to_string(),
            format!("{} is now paired", clean_name(peer_name)),
        ),
        Notification::PairingFailed { peer_name } => (
            "Pairing failed".to_string(),
            match peer_name {
                Some(p) => format!("Pairing with {} did not complete", clean_name(p)),
                None => "A pairing attempt did not complete".to_string(),
            },
        ),
        Notification::PortalReconsentNeeded => (
            "Clipboard access needed".to_string(),
            "Allow clipboard access again in the desktop prompt to keep syncing".to_string(),
        ),
        Notification::ClipboardStopped => (
            "Clipboard sync stopped".to_string(),
            "Clipboard access is not allowed. Open Nibble Link to allow it again".to_string(),
        ),
        Notification::BackendUnavailable { backend } => (
            "Clipboard backend unavailable".to_string(),
            format!(
                "The {} clipboard backend is not working",
                clean_name(backend)
            ),
        ),
        Notification::IdentityUnavailable => (
            "Nibble Link cannot start".to_string(),
            "The keyring holding this device's identity is locked or missing. \
             Unlock it, then press Start in Nibble Link"
                .to_string(),
        ),
        Notification::FilesAsked {
            peer_name,
            names,
            total_bytes,
            ..
        } => (
            format!("Save {}?", files(names.len())),
            format!(
                "{} wants to send {}:\n{}",
                clean_name(peer_name),
                size(*total_bytes),
                file_list(names)
            ),
        ),
        Notification::FilesReceived {
            peer_name,
            names,
            failed,
            ..
        } => {
            let mut body = format!("From {}:\n{}", clean_name(peer_name), file_list(names));
            if *failed > 0 {
                body.push_str(&format!("\n{} could not be saved", files(*failed)));
            }
            (format!("{} received", files(names.len())), body)
        }
        Notification::FilesNotSaved {
            peer_name, reason, ..
        } => (
            "Files not saved".to_string(),
            format!("From {}: {reason}", clean_name(peer_name)),
        ),
        // Our own setting: escaped, and otherwise as it is, so that it can be found.
        Notification::FolderNotOpened { folder } => {
            ("No app to open the folder".to_string(), escape(folder))
        }
        _ => (
            "Nibble Link".to_string(),
            "Something needs your attention".to_string(),
        ),
    };
    let lasting = matches!(n, Notification::IdentityUnavailable);
    Rendered {
        summary,
        body,
        lasting,
        content: matches!(
            n,
            Notification::ClipWaiting {
                kind: WaitingKind::Text,
                preview: Some(_),
                ..
            }
        ),
    }
}

/// Whether the desktop (`XDG_CURRENT_DESKTOP`) keeps its list of notifications in memory only.
/// DankMaterialShell, for one, writes everything that is not transient to a file.
fn list_is_in_memory(desktop: &str) -> bool {
    desktop
        .split(':')
        .any(|d| d.eq_ignore_ascii_case("gnome") || d.eq_ignore_ascii_case("kde"))
}

/// Rate limiting: one clip notification per peer per [`CLIP_WINDOW`] (later ones in the window
/// are coalesced away, not queued), one of each other kind per [`OTHER_WINDOW`].
#[derive(Debug, Default)]
pub struct Limiter {
    last: HashMap<String, Instant>,
}

impl Limiter {
    /// Should `n` be shown at `now`? Records it if so.
    pub fn allow(&mut self, n: &Notification, now: Instant) -> bool {
        let (key, window) = match n {
            Notification::ClipReceived { peer_name } => (format!("clip:{peer_name}"), CLIP_WINDOW),
            // One of each per transfer, and the core limits those; or one per press of a button.
            Notification::ClipWaiting { .. }
            | Notification::ClipNotTaken { .. }
            | Notification::FilesAsked { .. }
            | Notification::FilesReceived { .. }
            | Notification::FolderNotOpened { .. } => return true,
            Notification::FilesNotSaved { peer_name, .. } => {
                (format!("not-saved:{peer_name}"), CLIP_WINDOW)
            }
            other => (format!("{other:?}"), OTHER_WINDOW),
        };
        if self.last.len() > 256 {
            self.last
                .retain(|_, t| now.duration_since(*t) < OTHER_WINDOW);
        }
        match self.last.get(&key) {
            Some(t) if now.saturating_duration_since(*t) < window => false,
            _ => {
                self.last.insert(key, now);
                true
            }
        }
    }
}

/// The notify-rust [`Notifier`]: rate-limited, queued, shown on a worker thread.
pub struct DesktopNotifier {
    limiter: Mutex<Limiter>,
    tx: mpsc::Sender<Job>,
}

struct Job {
    text: Rendered,
    timeout_ms: u32,
    buttons: Option<Buttons>,
}

impl std::fmt::Debug for DesktopNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DesktopNotifier")
    }
}

impl Default for DesktopNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopNotifier {
    /// Start the worker thread. Works without a notification service (notifications are then
    /// dropped with a debug log).
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(QUEUE);
        let spawned = std::thread::Builder::new()
            .name("nibble-notify".into())
            .spawn(move || worker(rx));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "could not start the notification thread");
        }
        Self {
            limiter: Mutex::new(Limiter::default()),
            tx,
        }
    }
}

fn worker(mut rx: mpsc::Receiver<Job>) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    LocalSet::new().block_on(&rt, async {
        let mut waiting = JoinSet::new();
        while let Some(job) = rx.recv().await {
            while waiting.try_join_next().is_some() {}
            let Some(handle) = show(&job).await else {
                continue;
            };
            // Without buttons the handle is dropped, and with it the connection.
            if let Some(b) = job.buttons
                && waiting.len() < MAX_WAITING
            {
                waiting.spawn_local(wait(handle, b));
            }
        }
    });
}

fn build(job: &Job, desktop: &str) -> notify_rust::Notification {
    let r = &job.text;
    let mut n = notify_rust::Notification::new();
    n.appname(APP_NAME)
        .summary(&r.summary)
        .body(&r.body)
        .icon(APP_ID)
        .timeout(notify_rust::Timeout::Milliseconds(job.timeout_ms));
    if r.lasting {
        // GNOME Shell drops a notification that names a known application as soon as its
        // sender leaves the bus, so this one does not name it.
        n.urgency(notify_rust::Urgency::Critical);
    } else {
        n.hint(notify_rust::Hint::DesktopEntry(APP_ID.into()));
    }
    if r.content && !list_is_in_memory(desktop) {
        n.hint(notify_rust::Hint::Transient(true));
    }
    // First, because DankMaterialShell takes the first action for a click on the title.
    if job.buttons.as_ref().is_some_and(|b| b.clicked.is_some()) {
        n.action("default", "Open");
    }
    for (i, label) in job.buttons.iter().flat_map(|b| b.labels).enumerate() {
        n.action(&i.to_string(), label);
    }
    n
}

async fn show(job: &Job) -> Option<notify_rust::NotificationHandle> {
    let n = build(
        job,
        &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
    );
    match tokio::time::timeout(Duration::from_secs(5), n.show_async()).await {
        Ok(Ok(h)) => return Some(h),
        Ok(Err(e)) => tracing::debug!(error = %e, "notification not shown"),
        Err(_) => tracing::debug!("notification service timed out"),
    }
    None
}

/// Wait for a button, or until the notification is closed or not wanted any more.
async fn wait(handle: notify_rust::NotificationHandle, b: Buttons) {
    let Buttons {
        labels,
        pressed,
        clicked,
        withdraw,
    } = b;
    let action = handle.wait_for_action_async(|r| match r {
        notify_rust::NotificationResponse::Action(a) => {
            if let Some(i) = a.parse().ok().filter(|i| *i < labels.len()) {
                pressed(i);
            }
        }
        notify_rust::NotificationResponse::Default => {
            if let Some(clicked) = clicked {
                clicked();
            }
        }
        _ => {}
    });
    let withdrawn = async {
        match withdraw {
            Some(w) => drop(w.await),
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        () = action => {}
        () = withdrawn => {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle.close_async()).await;
        }
    }
}

impl DesktopNotifier {
    fn queue(&self, n: &Notification, buttons: Option<Buttons>) {
        let allowed = self
            .limiter
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .allow(n, Instant::now());
        let job = Job {
            text: render(n),
            timeout_ms: match n {
                Notification::FilesAsked { .. } | Notification::ClipWaiting { .. } => ASK_MS,
                _ => 5000,
            },
            buttons,
        };
        if allowed && self.tx.try_send(job).is_err() {
            tracing::debug!("notification queue full or stopped; dropped");
        }
    }
}

impl Notifier for DesktopNotifier {
    fn notify(&self, n: Notification) {
        self.queue(&n, None);
    }

    fn notify_with(&self, n: Notification, buttons: Buttons) {
        self.queue(&n, Some(buttons));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(p: &str) -> Notification {
        Notification::ClipReceived {
            peer_name: p.into(),
        }
    }

    #[test]
    fn render_has_only_peer_name_and_escapes() {
        let r = render(&clip("<b>Pwn</b>\n&\u{7}x"));
        assert_eq!(r.summary, "Clipboard received");
        assert_eq!(r.body, "From \u{2039}b\u{203a}Pwn\u{2039}/b\u{203a}&amp;x");
        let long = render(&clip(&"a".repeat(500)));
        assert!(long.body.len() < 100);
        assert_eq!(render(&clip("\n")).body, "From Unnamed device");
        for n in [
            Notification::PairingRequest {
                peer_name: "P".into(),
            },
            Notification::PairingSucceeded {
                peer_name: "P".into(),
            },
            Notification::PairingFailed { peer_name: None },
            Notification::PairingFailed {
                peer_name: Some("P".into()),
            },
            Notification::PortalReconsentNeeded,
            Notification::ClipboardStopped,
            Notification::BackendUnavailable {
                backend: "portal".into(),
            },
        ] {
            let r = render(&n);
            assert!(!r.summary.is_empty() && !r.body.is_empty());
        }
    }

    #[test]
    fn a_waiting_copy_shows_the_start_of_its_text() {
        let waiting = |kind, preview: Option<&str>| {
            render(&Notification::ClipWaiting {
                peer_name: "<b>A&B</b>\u{202e}".into(),
                kind,
                size: 1_200,
                preview: preview.map(|p| nibble_core::Preview(p.into())),
            })
        };
        let r = waiting(
            WaitingKind::Text,
            Some("  one\r\n\ttwo\u{2028}\u{202e}<a href=x>three\u{7}  "),
        );
        assert_eq!(
            r.summary,
            "Text from \u{2039}b\u{203a}A+B\u{2039}/b\u{203a}"
        );
        assert_eq!(r.body, "one two \u{2039}a href=x\u{203a}three");
        let long = waiting(WaitingKind::Text, Some(&"word ".repeat(100_000))).body;
        assert!(long.chars().count() <= MAX_PREVIEW_CHARS + 1, "{long}");
        assert!(long.ends_with('\u{2026}'), "{long}");
        // Nothing in between can hide that there is more.
        let gap = format!("ls -la{}; more", " ".repeat(2_000));
        assert_eq!(waiting(WaitingKind::Text, Some(&gap)).body, "ls -la ; more");
        let gap = format!("{}; more{}", "a".repeat(99), "\u{200b}".repeat(2_000));
        assert!(
            waiting(WaitingKind::Text, Some(&gap))
                .body
                .ends_with('\u{2026}')
        );
        let hidden = "\u{200b}".repeat(3);
        assert_eq!(
            waiting(WaitingKind::Text, Some(&hidden)).body,
            "Text, 1.2 kB"
        );
        let exact = "x".repeat(MAX_PREVIEW_CHARS);
        assert_eq!(waiting(WaitingKind::Text, Some(&exact)).body, exact);
        assert_eq!(waiting(WaitingKind::Text, None).body, "Text, 1.2 kB");
        assert_eq!(waiting(WaitingKind::Picture, None).body, "Picture, 1.2 kB");
        // Also if someone hands its text in.
        let r = waiting(WaitingKind::Password, Some("hunter2"));
        assert!(r.summary.starts_with("Password from "));
        assert_eq!(r.body, "It is not shown");
        // Nothing of the text in what a log would print.
        let n = Notification::ClipWaiting {
            peer_name: "P".into(),
            kind: WaitingKind::Text,
            size: 7,
            preview: Some(nibble_core::Preview("hunter2".into())),
        };
        assert!(!format!("{n:?}").contains("hunter2"));
    }

    #[test]
    fn render_drops_bidi_and_invisible_characters() {
        let name = "a\u{202e}b\u{200b}c\u{2066}d\u{2028}e\u{feff}f\u{061c}g\u{2060}h\u{200f}";
        assert_eq!(render(&clip(name)).body, "From abcdefgh");
        assert_eq!(
            render(&clip("\u{202e}\u{200b}")).body,
            "From Unnamed device"
        );
    }

    #[test]
    fn file_names_are_plain_text() {
        let ask = |names: &[&str]| {
            render(&Notification::FilesAsked {
                id: nibble_core::TransferId(1),
                peer_name: "<i>P</i>".into(),
                names: names.iter().map(|n| (*n).into()).collect(),
                total_bytes: 1_234_567,
            })
        };
        let r = ask(&["<a href=\"x\">a</a>\u{202e}gpj.exe", "b", "c", "d", "e"]);
        assert_eq!(r.summary, "Save 5 files?");
        assert_eq!(
            r.body,
            "\u{2039}i\u{203a}P\u{2039}/i\u{203a} wants to send 1.2 MB:\n\
             \u{2039}a href=\"x\"\u{203a}a\u{2039}/a\u{203a}gpj.exe\nb\nc\nand 2 more"
        );
        let long = ask(&[&format!("{}.pdf.exe", "a".repeat(200))]).body;
        assert!(long.ends_with("aaaa.pdf.exe") && long.len() < 100, "{long}");
        let r = render(&Notification::FilesReceived {
            id: nibble_core::TransferId(1),
            peer_name: "P".into(),
            names: vec!["a (1).txt".into()],
            failed: 2,
        });
        assert_eq!(r.summary, "1 file received");
        assert_eq!(r.body, "From P:\na (1).txt\n2 files could not be saved");
        assert_eq!(
            (size(0), size(1), size(11)),
            ("0 bytes".into(), "1 byte".into(), "11 bytes".into())
        );
        assert_eq!(
            (size(999), size(1000)),
            ("999 bytes".into(), "1.0 kB".into())
        );
        assert_eq!(size(999_960), "1.0 MB");
        assert_eq!(size(5_400_000_000_000_000), "5400 TB");
    }

    /// A server that decodes entities before it reads markup must find none, in every message.
    #[test]
    fn names_never_become_markup() {
        let lt = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">");
        let amp = |s: &str| s.replace("&amp;", "&");
        let decodings = |s: &str| {
            let once = [amp(&lt(s)), lt(&amp(s))];
            let twice = once.iter().flat_map(|s| [amp(&lt(s)), lt(&amp(s))]);
            twice.chain(once.clone()).collect::<Vec<_>>()
        };
        let long = format!("{}&lt;b&gt;.txt", "a".repeat(60));
        for name in [
            "<b>bold<b> &amp; x.txt",
            "<a href=https://example.org>LINK</a>",
            "&lt;b&gt;",
            "&amp;lt;b&amp;gt;",
            "&#60;b&#62;",
            &long,
        ] {
            let peer_name = name.to_string();
            let names = vec![name.to_string()];
            let id = nibble_core::TransferId(1);
            for n in [
                clip(name),
                Notification::PairingRequest {
                    peer_name: peer_name.clone(),
                },
                Notification::PairingSucceeded {
                    peer_name: peer_name.clone(),
                },
                Notification::PairingFailed {
                    peer_name: Some(peer_name.clone()),
                },
                Notification::FilesAsked {
                    id,
                    peer_name: peer_name.clone(),
                    names: names.clone(),
                    total_bytes: 1,
                },
                Notification::FilesReceived {
                    id,
                    peer_name: peer_name.clone(),
                    names,
                    failed: 0,
                },
                Notification::FilesNotSaved {
                    id,
                    peer_name,
                    reason: nibble_core::FileFailure::Storage,
                },
            ] {
                let r = render(&n);
                assert!(!r.summary.contains(['<', '&']), "{}", r.summary);
                for seen in decodings(&r.body).iter().chain([&r.body]) {
                    assert!(!seen.contains(['<', '>']), "{seen}");
                    assert!(!seen.contains("&lt") && !seen.contains("&#"), "{seen}");
                }
            }
        }
        assert_eq!(render(&clip("&lt;b&gt;")).body, "From +lt;b+gt;");
        // Only what could be an entity changes: a link stays the same link.
        let link = "https://example.org/?a=1&b=2;c&d&;";
        assert_eq!(inert(link), link.replace('&', "&amp;"));
        assert_eq!(inert("&&amp;&#x3c;;"), "&amp;+amp;+#x3c;;");
        // An ordinary name stays, escaped.
        assert_eq!(render(&clip("R&D.pdf")).body, "From R&amp;D.pdf");
    }

    #[test]
    fn copied_text_is_not_kept_by_a_desktop_that_writes_it_to_disk() {
        let transient = |preview: Option<&str>, desktop| {
            let job = Job {
                text: render(&Notification::ClipWaiting {
                    peer_name: "P".into(),
                    kind: WaitingKind::Text,
                    size: 3,
                    preview: preview.map(|p| nibble_core::Preview(p.into())),
                }),
                timeout_ms: ASK_MS,
                buttons: Some(Buttons {
                    labels: &["Copy", "Discard"],
                    pressed: Box::new(|_| {}),
                    clicked: Some(Box::new(|| {})),
                    withdraw: None,
                }),
            };
            let n = build(&job, desktop);
            // The click on the notification itself comes first.
            assert_eq!(n.actions[0], "default");
            n.hints.contains(&notify_rust::Hint::Transient(true))
        };
        assert!(transient(Some("abc"), "niri"));
        assert!(transient(Some("abc"), ""));
        assert!(!transient(Some("abc"), "ubuntu:GNOME"));
        assert!(!transient(Some("abc"), "KDE"));
        assert!(!transient(None, "niri"));
    }

    #[test]
    fn clip_notifications_are_limited_per_peer() {
        let mut l = Limiter::default();
        let t = Instant::now();
        assert!(l.allow(&clip("A"), t));
        assert!(!l.allow(&clip("A"), t + Duration::from_secs(9)));
        assert!(l.allow(&clip("B"), t + Duration::from_secs(9)));
        assert!(l.allow(&clip("A"), t + CLIP_WINDOW));
        let p = Notification::PortalReconsentNeeded;
        assert!(l.allow(&p, t));
        assert!(!l.allow(&p, t + Duration::from_secs(30)));
        assert!(l.allow(&p, t + OTHER_WINDOW));
        // Pairing events of different peers are independent.
        let a = Notification::PairingSucceeded {
            peer_name: "A".into(),
        };
        let b = Notification::PairingSucceeded {
            peer_name: "B".into(),
        };
        assert!(l.allow(&a, t) && l.allow(&b, t));
    }

    #[test]
    fn notify_never_blocks_without_a_service() {
        let n = DesktopNotifier::new();
        for i in 0..100 {
            n.notify(Notification::PairingFailed {
                peer_name: Some(format!("p{i}")),
            });
        }
    }

    #[test]
    #[ignore = "shows one real notification on the session bus"]
    fn shows_a_real_notification() {
        let n = DesktopNotifier::new();
        n.notify(Notification::PairingSucceeded {
            peer_name: "Test phone".into(),
        });
        std::thread::sleep(Duration::from_secs(2));
    }
}
