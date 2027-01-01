// SPDX-License-Identifier: GPL-3.0-or-later
//! The thin seam between the backend logic and D-Bus.
//!
//! [`PortalApi`] is what the backend needs from the portal. [`AshpdApi`] implements it with
//! `ashpd`; the unit tests implement it with a scripted fake, so almost all logic is testable
//! without a session bus.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use ashpd::desktop::clipboard::{Clipboard, RequestClipboardOptions, SetSelectionOptions};
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use ashpd::zbus::fdo::DBusProxy;
use ashpd::zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::BoxFuture;

/// Result of a successful `Start`.
pub(crate) struct Started {
    /// The restore token of this `Start` (secret; the caller stores it, never logs it).
    pub restore_token: Option<String>,
    /// Whether the portal enabled the clipboard for the session.
    pub clipboard_enabled: bool,
}

/// Why `Start` did not produce a session.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    /// The user cancelled or denied the consent dialog.
    Denied,
    /// Anything else (portal missing, D-Bus error).
    Failed(String),
}

/// A `SelectionOwnerChanged` signal, reduced to what we use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerChange {
    pub mimes: Vec<String>,
    pub session_is_owner: Option<bool>,
}

/// Signals of the session, merged into one stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PortalSignal {
    OwnerChanged(OwnerChange),
    Transfer {
        mime: String,
        serial: u32,
    },
    /// The portal closed the session (screen lock, "stop sharing", revoked). Last signal.
    Closed,
    /// The portal lost its bus name (crash, restart). Last signal.
    Gone,
}

/// Capacity of the merged signal channel.
const SIGNAL_CAPACITY: usize = 64;

/// What the backend needs from the portal. Errors are plain strings (never content).
pub(crate) trait PortalApi: Send + Sync + 'static {
    /// Creates the session, selects keyboard-only devices with `persist_mode=2` and the token,
    /// requests the clipboard and starts. The signal receiver exists before `Start` returns, so
    /// no early event is lost. May block on the consent dialog.
    fn start(
        &self,
        restore_token: Option<String>,
    ) -> BoxFuture<'_, Result<(Started, mpsc::Receiver<PortalSignal>), StartError>>;
    fn selection_read(&self, mime: String) -> BoxFuture<'_, Result<OwnedFd, String>>;
    fn set_selection(&self, mimes: Vec<String>) -> BoxFuture<'_, Result<(), String>>;
    fn selection_write(&self, serial: u32) -> BoxFuture<'_, Result<OwnedFd, String>>;
    fn selection_write_done(&self, serial: u32, success: bool)
    -> BoxFuture<'_, Result<(), String>>;
    /// Returns when the screen saver is active (the screen is locked) as `locked` says.
    /// Without a screen saver the screen is never locked.
    fn wait_screen(&self, locked: bool) -> BoxFuture<'_, ()>;
    /// Closes the session and stops the signal forwarding. Idempotent.
    fn close(&self) -> BoxFuture<'_, ()>;
}

struct Live {
    session: Arc<Session<RemoteDesktop>>,
    tasks: Vec<JoinHandle<()>>,
}

/// [`PortalApi`] over `ashpd`. Only these calls are ever made: `CreateSession`, `SelectDevices`,
/// `RequestClipboard`, `Start`, the clipboard calls and `Close`. No `Notify*` input method.
pub(crate) struct AshpdApi {
    rd: RemoteDesktop,
    cb: Arc<Clipboard>,
    live: Mutex<Option<Live>>,
}

fn s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

impl AshpdApi {
    pub(crate) async fn new() -> Result<Self, String> {
        let rd = RemoteDesktop::new()
            .await
            .map_err(|e| format!("RemoteDesktop portal not available: {e}"))?;
        let cb = Clipboard::new()
            .await
            .map_err(|e| format!("Clipboard portal not available: {e}"))?;
        Ok(Self {
            rd,
            cb: Arc::new(cb),
            live: Mutex::new(None),
        })
    }

    fn session(&self) -> Result<Arc<Session<RemoteDesktop>>, String> {
        self.live
            .lock()
            .expect("live mutex")
            .as_ref()
            .map(|l| Arc::clone(&l.session))
            .ok_or_else(|| "no portal session".to_owned())
    }

    async fn start_inner(
        &self,
        restore_token: Option<String>,
    ) -> Result<(Started, mpsc::Receiver<PortalSignal>), StartError> {
        fn fail(what: &str, e: impl std::fmt::Display) -> StartError {
            StartError::Failed(format!("{what}: {e}"))
        }
        let session = self
            .rd
            .create_session(Default::default())
            .await
            .map_err(|e| fail("CreateSession", e))?;
        // Keyboard only, the least the dialog accepts (ADR 0004); the grant is remembered until
        // revoked. We never send input.
        let sel = SelectDevicesOptions::default()
            .set_devices(Some(DeviceType::KEYBOARD))
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(restore_token.as_deref());
        self.rd
            .select_devices(&session, sel)
            .await
            .map_err(|e| fail("SelectDevices", e))?
            .response()
            .map_err(|e| fail("SelectDevices", e))?;

        // The forwarding task subscribes before Start so no early signal is lost.
        // SelectionOwnerChanged is parsed from the raw message: ashpd 0.14.3's typed stream drops
        // GNOME 48's `(as)` MIME list (ADR 0004).
        let session = Arc::new(session);
        let (tx, rx) = mpsc::channel(SIGNAL_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(forward(
            Arc::clone(&self.cb),
            Arc::clone(&session),
            tx,
            ready_tx,
        ));
        let abort = |task: &JoinHandle<()>| task.abort();
        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                abort(&task);
                return Err(StartError::Failed(format!("signals: {e}")));
            }
            Err(_) => return Err(StartError::Failed("signal task died".into())),
        }

        let result = async {
            self.cb
                .request(&session, RequestClipboardOptions::default())
                .await
                .map_err(|e| fail("RequestClipboard", e))?;
            match self
                .rd
                .start(&session, None, Default::default())
                .await
                .map_err(|e| fail("Start", e))?
                .response()
            {
                Ok(v) => Ok(Started {
                    restore_token: v.restore_token().map(str::to_owned),
                    clipboard_enabled: v.is_clipboard_enabled(),
                }),
                Err(ashpd::Error::Response(ResponseError::Cancelled)) => Err(StartError::Denied),
                Err(e) => Err(fail("Start", e)),
            }
        }
        .await;
        let out = match result {
            Ok(v) => v,
            Err(e) => {
                abort(&task);
                let _ = session.close().await;
                return Err(e);
            }
        };
        *self.live.lock().expect("live mutex") = Some(Live {
            session,
            tasks: vec![task],
        });
        Ok((out, rx))
    }
}

/// Subscribes to the clipboard and session signals, reports readiness, then merges them into
/// `tx` until the session closes or the receiver is dropped.
async fn forward(
    cb: Arc<Clipboard>,
    session: Arc<Session<RemoteDesktop>>,
    tx: mpsc::Sender<PortalSignal>,
    ready: oneshot::Sender<Result<(), String>>,
) {
    let streams = async {
        let raw = cb.receive_all_signals().await.map_err(s)?;
        let transfer = cb
            .receive_selection_transfer::<RemoteDesktop>()
            .await
            .map_err(s)?;
        let closed = session.receive_closed().await.map_err(s)?;
        let bus = DBusProxy::new(&Connection::session().await.map_err(s)?)
            .await
            .map_err(s)?;
        let gone = bus
            .receive_name_owner_changed_with_args(&[(0, "org.freedesktop.portal.Desktop")])
            .await
            .map_err(s)?;
        Ok::<_, String>((
            Box::pin(raw),
            Box::pin(transfer),
            Box::pin(closed),
            Box::pin(gone),
        ))
    }
    .await;
    let (mut raw, mut transfer, mut closed, mut gone) = match streams {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    loop {
        let sig = tokio::select! {
            Some(msg) = raw.next() => {
                if msg.header().member().map(|m| m.as_str()) != Some("SelectionOwnerChanged") {
                    continue;
                }
                match parse_owner_changed(&msg) {
                    Some(c) => PortalSignal::OwnerChanged(c),
                    None => continue,
                }
            }
            Some((_, mime, serial)) = transfer.next() => PortalSignal::Transfer { mime, serial },
            Some(_) = closed.next() => PortalSignal::Closed,
            Some(change) = gone.next() => {
                if change.args().is_ok_and(|a| a.old_owner().is_none()) {
                    continue; // it only appeared
                }
                PortalSignal::Gone
            }
            else => return,
        };
        let last = matches!(sig, PortalSignal::Closed | PortalSignal::Gone);
        if tx.send(sig).await.is_err() || last {
            return;
        }
    }
}

/// Returns when `org.gnome.ScreenSaver` is active as `locked` says; an error without one.
async fn wait_screen_saver(locked: bool) -> ashpd::zbus::Result<()> {
    let saver = Proxy::new(
        &Connection::session().await?,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await?;
    // Subscribed before the question, so no change is missed.
    let mut changes = saver.receive_signal("ActiveChanged").await?;
    if saver.call::<_, _, bool>("GetActive", &()).await? == locked {
        return Ok(());
    }
    while let Some(change) = changes.next().await {
        if change.body().deserialize::<bool>()? == locked {
            return Ok(());
        }
    }
    Err(ashpd::zbus::Error::Failure(
        "the screen saver went away".into(),
    ))
}

/// Parses the body of a raw `SelectionOwnerChanged` message `(o, a{sv})`. Accepts both the
/// spec's `as` and GNOME 48's `(as)` for `mime_types`. `None` if the body has another shape.
fn parse_owner_changed(msg: &ashpd::zbus::Message) -> Option<OwnerChange> {
    let body = msg.body();
    let (_, dict) = body
        .deserialize::<(OwnedObjectPath, HashMap<String, OwnedVariant>)>()
        .ok()?;
    let mimes = dict
        .get("mime_types")
        .and_then(|v| {
            let v = v.try_clone().ok()?;
            Vec::<String>::try_from(v.try_clone().ok()?)
                .ok()
                .or_else(|| <(Vec<String>,)>::try_from(v).ok().map(|t| t.0))
        })
        .unwrap_or_default();
    let session_is_owner = dict
        .get("session_is_owner")
        .and_then(|v| bool::try_from(v).ok());
    Some(OwnerChange {
        mimes,
        session_is_owner,
    })
}

impl PortalApi for AshpdApi {
    fn start(
        &self,
        restore_token: Option<String>,
    ) -> BoxFuture<'_, Result<(Started, mpsc::Receiver<PortalSignal>), StartError>> {
        Box::pin(self.start_inner(restore_token))
    }

    fn selection_read(&self, mime: String) -> BoxFuture<'_, Result<OwnedFd, String>> {
        Box::pin(async move {
            let session = self.session()?;
            let fd = self.cb.selection_read(&session, &mime).await.map_err(s)?;
            Ok(fd.into())
        })
    }

    fn set_selection(&self, mimes: Vec<String>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let session = self.session()?;
            let refs: Vec<&str> = mimes.iter().map(String::as_str).collect();
            self.cb
                .set_selection(
                    &session,
                    SetSelectionOptions::default().set_mime_types(&refs),
                )
                .await
                .map_err(s)
        })
    }

    fn selection_write(&self, serial: u32) -> BoxFuture<'_, Result<OwnedFd, String>> {
        Box::pin(async move {
            let session = self.session()?;
            let fd = self.cb.selection_write(&session, serial).await.map_err(s)?;
            Ok(fd.into())
        })
    }

    fn selection_write_done(
        &self,
        serial: u32,
        success: bool,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let session = self.session()?;
            self.cb
                .selection_write_done(&session, serial, success)
                .await
                .map_err(s)
        })
    }

    fn wait_screen(&self, locked: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if wait_screen_saver(locked).await.is_err() && locked {
                std::future::pending::<()>().await;
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let live = self.live.lock().expect("live mutex").take();
            if let Some(live) = live {
                for t in live.tasks {
                    t.abort();
                }
                let _ = live.session.close().await;
            }
        })
    }
}
