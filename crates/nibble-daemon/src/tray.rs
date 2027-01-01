// SPDX-License-Identifier: GPL-3.0-or-later
//! The status-notifier tray (`StatusNotifierItem` through ksni), in-process in `nibbled`.
//!
//! It shows the sync state, offers "Send clipboard now", "Pause syncing" and "Open Nibble
//! Link", and calls the daemon's handles directly (not through D-Bus). There is deliberately no
//! "Quit": `nibbled` is a service that systemd or D-Bus activation restarts, so a quit item
//! would only look like it worked. "Pause syncing" is the way to stop it.
//!
//! The tray never shows or logs clipboard content, sizes or hashes; peers appear only as a
//! count (peer names are untrusted input and stay out of the menu).
//!
//! Without a `org.kde.StatusNotifierWatcher` (GNOME without an extension, a bare session) the
//! tray waits quietly: ksni registers when a watcher appears. That is logged once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ksni::menu::{CheckmarkItem, StandardItem};
use ksni::{Category, MenuItem, OfflineReason, Status, ToolTip, Tray, TrayMethods};
use nibble_core::PeerState;
use tokio::sync::Notify;

use crate::daemon::{CoreRun, Daemon};
use crate::glue::BackendState;
use crate::gui;

/// The id of the item (the application ID).
pub const TRAY_ID: &str = "io.github.mrgryzon.Nibble";
/// How long a send result stays in the menu and tooltip.
const NOTE_LIFETIME: Duration = Duration::from_secs(6);

// ----- the pure model -----

/// How the core is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    /// Starting.
    Starting,
    /// Listening.
    Running,
    /// Stopped.
    Stopped,
    /// Starting failed.
    Failed,
}

/// Everything the menu depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    /// The core.
    pub core: CoreState,
    /// The clipboard backend.
    pub backend: BackendState,
    /// Sync is paused.
    pub paused: bool,
    /// Peers with a session.
    pub connected: usize,
    /// Why nothing is listening ([`Daemon::silent_reason`]; empty: it is).
    pub silent: &'static str,
    /// A short result of the last action (a refusal reason, never content), if recent.
    pub note: Option<String>,
}

/// What a menu entry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Read the clipboard and send it (D-Bus `SendClipboardNow`).
    SendNow,
    /// Pause or resume.
    TogglePause,
    /// Start the GUI.
    OpenGui,
}

/// A menu entry, independent of ksni.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A disabled text line.
    Label(String),
    /// A separator.
    Separator,
    /// A button.
    Button {
        /// What it does.
        action: Action,
        /// Its text.
        label: &'static str,
        /// Clickable.
        enabled: bool,
    },
    /// A checkmark.
    Check {
        /// What it does.
        action: Action,
        /// Its text.
        label: &'static str,
        /// Ticked.
        checked: bool,
    },
}

/// The first menu line and the tooltip text.
pub fn status_line(s: &TrayState) -> String {
    let head = match s.core {
        CoreState::Starting => return "Starting".to_owned(),
        CoreState::Stopped => return "Stopped".to_owned(),
        CoreState::Failed => return "Sync could not start".to_owned(),
        CoreState::Running if s.paused => "Paused",
        // "Where to sync": the window says how to change it.
        CoreState::Running if s.silent == "waiting-for-device" => {
            return "Not syncing: waiting for a paired device".to_owned();
        }
        CoreState::Running if !s.silent.is_empty() => {
            return "Not syncing: this network is not chosen".to_owned();
        }
        CoreState::Running => match s.backend {
            BackendState::Running => "Syncing",
            BackendState::Connecting => "Connecting to the clipboard",
            BackendState::Unavailable => "Clipboard unavailable",
            BackendState::Stopped | BackendState::Denied => "Clipboard access stopped",
            BackendState::Disabled => "No clipboard (receive only)",
        },
    };
    let peers = match s.connected {
        0 => "no devices connected".to_owned(),
        1 => "1 device connected".to_owned(),
        n => format!("{n} devices connected"),
    };
    format!("{head}, {peers}")
}

/// How the item looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    Normal,
    /// Nothing is connected: the tiles are not joined, as in the window.
    Waiting,
    Paused,
    Attention,
}

fn look(s: &TrayState) -> Look {
    match (s.core, s.paused, s.backend) {
        (CoreState::Failed, ..)
        | (
            CoreState::Running,
            _,
            BackendState::Unavailable | BackendState::Stopped | BackendState::Denied,
        ) => Look::Attention,
        (CoreState::Running, true, _) => Look::Paused,
        _ if s.connected == 0 => Look::Waiting,
        _ => Look::Normal,
    }
}

const ICON_ATTENTION: &str = "io.github.mrgryzon.Nibble-attention";

/// The icon for the state: our own coloured ones (packaging/icons), since not every panel
/// recolours a symbolic icon.
pub fn icon_name(s: &TrayState) -> &'static str {
    match look(s) {
        // Not the plain name: Plasma would take its one-colour `-symbolic` icon, and not recolour it.
        Look::Normal => "io.github.mrgryzon.Nibble-linked",
        Look::Waiting => "io.github.mrgryzon.Nibble-waiting",
        Look::Paused => "io.github.mrgryzon.Nibble-paused",
        Look::Attention => ICON_ATTENTION,
    }
}

/// The item's status: a hint for the host (attention on trouble). Not `Passive` when paused: Plasma
/// hides such an item, and with it the sign that nothing syncs.
pub fn item_status(s: &TrayState) -> Status {
    match look(s) {
        Look::Normal | Look::Waiting | Look::Paused => Status::Active,
        Look::Attention => Status::NeedsAttention,
    }
}

/// The menu for a state.
pub fn menu_model(s: &TrayState) -> Vec<Entry> {
    let mut v = vec![Entry::Label(status_line(s))];
    if let Some(n) = &s.note {
        v.push(Entry::Label(n.clone()));
    }
    v.push(Entry::Separator);
    v.push(Entry::Button {
        action: Action::SendNow,
        label: "Send clipboard now",
        enabled: s.core == CoreState::Running && !s.paused && s.backend != BackendState::Disabled,
    });
    v.push(Entry::Check {
        action: Action::TogglePause,
        label: "Pause syncing",
        checked: s.paused,
    });
    v.push(Entry::Separator);
    v.push(Entry::Button {
        action: Action::OpenGui,
        label: "Open Nibble Link",
        enabled: true,
    });
    v
}

fn snapshot(d: &Daemon, note: Option<String>) -> TrayState {
    let core = match &*d.core_run().borrow() {
        CoreRun::Starting => CoreState::Starting,
        CoreRun::Running(_) | CoreRun::Silent => CoreState::Running,
        CoreRun::Stopped => CoreState::Stopped,
        CoreRun::Failed(_) => CoreState::Failed,
    };
    TrayState {
        core,
        backend: d.glue_status().state,
        paused: d.paused(),
        connected: d
            .core()
            .peers()
            .iter()
            .filter(|p| p.state == PeerState::Connected)
            .count(),
        silent: d.silent_reason(),
        note,
    }
}

// ----- actions -----

struct Shared {
    daemon: Arc<Daemon>,
    rt: tokio::runtime::Handle,
    /// The daemon's session bus.
    bus: Option<zbus::Connection>,
    note: Mutex<Option<(Instant, String)>>,
    wake: Notify,
    /// `watcher_offline` was logged.
    logged_offline: AtomicBool,
}

impl Shared {
    fn set_note(&self, text: String) {
        *self.note.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((Instant::now() + NOTE_LIFETIME, text));
        self.wake.notify_one();
    }

    /// The current note and when it expires (expired ones are dropped).
    fn note(&self) -> Option<(Instant, String)> {
        let mut g = self.note.lock().unwrap_or_else(|p| p.into_inner());
        if g.as_ref().is_some_and(|(t, _)| *t <= Instant::now()) {
            *g = None;
        }
        g.clone()
    }

    fn perform(self: &Arc<Self>, a: Action) {
        let this = self.clone();
        match a {
            Action::TogglePause => {
                self.rt.spawn(async move {
                    let now = this.daemon.paused();
                    if let Err(e) = this.daemon.set_paused(!now) {
                        this.set_note(format!("Not changed: {e}"));
                    }
                });
            }
            Action::SendNow => {
                self.rt.spawn(async move {
                    match this.daemon.send_clipboard_now().await {
                        Ok(()) if this.daemon.anyone_to_send_to() => {
                            this.set_note("Clipboard sent".to_owned());
                        }
                        Ok(()) => this.set_note("No connected device can get it".to_owned()),
                        Err(e) => this.set_note(format!("Not sent: {e}")),
                    }
                });
            }
            Action::OpenGui => {
                // Only known while ksni handles the click, so it is read before the spawn.
                let token = ksni::current_xdg_activation_token();
                self.rt
                    .spawn(async move { gui::open_gui(this.bus.as_ref(), token).await });
            }
        }
    }
}

// ----- the ksni item -----

struct NibbleTray {
    state: TrayState,
    shared: Arc<Shared>,
}

impl Tray for NibbleTray {
    fn id(&self) -> String {
        TRAY_ID.into()
    }
    fn category(&self) -> Category {
        Category::ApplicationStatus
    }
    fn title(&self) -> String {
        "Nibble Link".into()
    }
    fn status(&self) -> Status {
        item_status(&self.state)
    }
    fn icon_name(&self) -> String {
        icon_name(&self.state).into()
    }
    fn attention_icon_name(&self) -> String {
        ICON_ATTENTION.into()
    }
    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Nibble Link".into(),
            description: match &self.state.note {
                Some(n) => format!("{}\n{n}", status_line(&self.state)),
                None => status_line(&self.state),
            },
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        self.shared.perform(Action::OpenGui);
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        menu_model(&self.state)
            .into_iter()
            .map(|e| match e {
                Entry::Label(label) => StandardItem {
                    label,
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                Entry::Separator => MenuItem::Separator,
                Entry::Button {
                    action,
                    label,
                    enabled,
                } => StandardItem {
                    label: label.into(),
                    enabled,
                    activate: Box::new(move |t: &mut Self| t.shared.perform(action)),
                    ..Default::default()
                }
                .into(),
                Entry::Check {
                    action,
                    label,
                    checked,
                } => CheckmarkItem {
                    label: label.into(),
                    checked,
                    activate: Box::new(move |t: &mut Self| t.shared.perform(action)),
                    ..Default::default()
                }
                .into(),
            })
            .collect()
    }
    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        // Keep waiting: a host (a shell extension, the panel) may start later.
        if !self.shared.logged_offline.swap(true, Ordering::Relaxed) {
            tracing::info!(
                ?reason,
                "no StatusNotifierWatcher; the tray appears when one starts"
            );
        }
        true
    }
    fn watcher_online(&self) {
        tracing::info!("StatusNotifierWatcher is available");
    }
}

/// Ends the item when the task is dropped or aborted.
struct Stop(ksni::Handle<NibbleTray>);

impl Drop for Stop {
    fn drop(&mut self) {
        // The request is sent now; nothing needs to wait for the answer.
        drop(self.0.shutdown());
    }
}

/// Run the tray while the `Tray` setting is on: create or remove the item as it changes and
/// keep it current. Returns when the daemon's event sources end. A failure to start (no session
/// bus) is logged once and not retried until the setting is toggled.
pub async fn run(d: Arc<Daemon>, bus: Option<zbus::Connection>) {
    let shared = Arc::new(Shared {
        daemon: d.clone(),
        rt: tokio::runtime::Handle::current(),
        bus,
        note: Mutex::new(None),
        wake: Notify::new(),
        logged_offline: AtomicBool::new(false),
    });
    let mut changes = d.subscribe_changes();
    let mut glue = d.glue().subscribe();
    let mut core = d.core_run();
    let mut item: Option<Stop> = None;
    let mut failed = false;
    let mut last: Option<TrayState> = None;
    loop {
        let want = d.tray_enabled();
        if !want {
            failed = false;
            last = None;
            item = None;
        }
        if want && item.is_none() && !failed {
            let note = shared.note().map(|(_, n)| n);
            let tray = NibbleTray {
                state: snapshot(&d, note),
                shared: shared.clone(),
            };
            match tray.assume_sni_available(true).spawn().await {
                Ok(h) => {
                    tracing::info!("tray item created");
                    last = None;
                    item = Some(Stop(h));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "no tray; set Tray off to silence this");
                    failed = true;
                }
            }
        }
        let expiry = shared.note().map(|(t, _)| t);
        if let Some(Stop(h)) = &item {
            if h.is_closed() {
                tracing::warn!("the tray stopped");
                item = None;
                failed = true;
            } else {
                let st = snapshot(&d, expiry.and_then(|_| shared.note().map(|(_, n)| n)));
                if last.as_ref() != Some(&st) {
                    last = Some(st.clone());
                    h.update(|t| t.state = st).await;
                }
            }
        }
        tokio::select! {
            r = changes.changed() => if r.is_err() { return },
            r = glue.changed() => if r.is_err() { return },
            r = core.changed() => if r.is_err() { return },
            () = shared.wake.notified() => {},
            () = async {
                match expiry {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending().await,
                }
            } => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> TrayState {
        TrayState {
            core: CoreState::Running,
            backend: BackendState::Running,
            paused: false,
            connected: 2,
            silent: "",
            note: None,
        }
    }

    fn labels(s: &TrayState) -> Vec<String> {
        menu_model(s)
            .into_iter()
            .map(|e| match e {
                Entry::Label(l) => l,
                Entry::Separator => "-".into(),
                Entry::Button { label, .. } | Entry::Check { label, .. } => label.into(),
            })
            .collect()
    }

    #[test]
    fn status_lines() {
        assert_eq!(status_line(&st()), "Syncing, 2 devices connected");
        let mut s = st();
        s.connected = 1;
        assert_eq!(status_line(&s), "Syncing, 1 device connected");
        s.connected = 0;
        s.paused = true;
        assert_eq!(status_line(&s), "Paused, no devices connected");
        s.paused = false;
        s.backend = BackendState::Unavailable;
        assert_eq!(
            status_line(&s),
            "Clipboard unavailable, no devices connected"
        );
        s.backend = BackendState::Connecting;
        assert!(status_line(&s).starts_with("Connecting"));
        s.backend = BackendState::Disabled;
        assert!(status_line(&s).starts_with("No clipboard"));
        for (core, text) in [
            (CoreState::Starting, "Starting"),
            (CoreState::Stopped, "Stopped"),
            (CoreState::Failed, "Sync could not start"),
        ] {
            s.core = core;
            assert_eq!(status_line(&s), text);
        }
    }

    #[test]
    fn a_silent_device_says_why() {
        let mut s = st();
        s.connected = 0;
        s.silent = "waiting-for-device";
        assert_eq!(status_line(&s), "Not syncing: waiting for a paired device");
        s.silent = "network-not-chosen";
        assert_eq!(status_line(&s), "Not syncing: this network is not chosen");
        s.paused = true;
        assert!(status_line(&s).starts_with("Paused"));
    }

    #[test]
    fn menu_shape_and_labels() {
        assert_eq!(
            labels(&st()),
            [
                "Syncing, 2 devices connected",
                "-",
                "Send clipboard now",
                "Pause syncing",
                "-",
                "Open Nibble Link"
            ]
        );
        assert!(!labels(&st()).iter().any(|l| l.contains("Quit")));
    }

    #[test]
    fn pause_is_a_checkmark_and_send_follows_the_state() {
        let mut s = st();
        s.paused = true;
        let m = menu_model(&s);
        assert!(m.contains(&Entry::Check {
            action: Action::TogglePause,
            label: "Pause syncing",
            checked: true
        }));
        // Off means off (ADR 0011 #53).
        assert!(m.contains(&Entry::Button {
            action: Action::SendNow,
            label: "Send clipboard now",
            enabled: false
        }));
        s.backend = BackendState::Disabled;
        s.paused = false;
        assert!(menu_model(&s).contains(&Entry::Button {
            action: Action::SendNow,
            label: "Send clipboard now",
            enabled: false
        }));
        s.backend = BackendState::Running;
        s.core = CoreState::Starting;
        assert!(menu_model(&s).iter().any(|e| matches!(
            e,
            Entry::Button {
                action: Action::SendNow,
                enabled: false,
                ..
            }
        )));
    }

    #[test]
    fn a_note_is_a_second_line() {
        let mut s = st();
        s.note = Some("Not sent: the clipboard holds no text".into());
        assert_eq!(labels(&s)[1], "Not sent: the clipboard holds no text");
        assert_eq!(labels(&s).len(), 7);
    }

    #[test]
    fn icons_and_item_status() {
        let mut s = st();
        assert_eq!(
            (icon_name(&s), item_status(&s)),
            ("io.github.mrgryzon.Nibble-linked", Status::Active)
        );
        let connected = std::mem::take(&mut s.connected);
        assert_eq!(icon_name(&s), "io.github.mrgryzon.Nibble-waiting");
        assert_eq!(item_status(&s), Status::Active);
        s.paused = true;
        assert_eq!(icon_name(&s), "io.github.mrgryzon.Nibble-paused");
        s.connected = connected;
        assert_eq!(icon_name(&s), "io.github.mrgryzon.Nibble-paused");
        assert_eq!(item_status(&s), Status::Active);
        s.paused = false;
        s.backend = BackendState::Unavailable;
        assert_eq!(icon_name(&s), "io.github.mrgryzon.Nibble-attention");
        assert_eq!(item_status(&s), Status::NeedsAttention);
        s.backend = BackendState::Running;
        s.core = CoreState::Failed;
        assert_eq!(item_status(&s), Status::NeedsAttention);
    }
}
