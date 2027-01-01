// SPDX-License-Identifier: GPL-3.0-or-later
//! The real [`Connector`]: backend detection (`nibble_clipboard::detect_backend`) and the
//! connect functions of the backends, by [`BackendChoice`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use nibble_clipboard::{
    BackendKind, BoxFuture, ClipboardBackend, ConsentEvent, FakeBackend, PortalBackend,
    ProtocolPreference, RestoreTokenStore, WaylandBackend, X11Backend,
};
use nibble_core::{Notification, Notifier, SecretStore};

use crate::glue::{ConnectError, Connected, Connector};
use crate::settings::BackendChoice;

/// Connects the configured backend. The choice is shared so a settings change applies on the
/// next connect ([`crate::glue::Glue::reconnect`]).
pub struct SystemConnector {
    choice: Arc<RwLock<BackendChoice>>,
    secrets: Arc<dyn SecretStore>,
    notifier: Arc<dyn Notifier>,
}

impl std::fmt::Debug for SystemConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemConnector")
            .field("choice", &self.choice)
            .finish_non_exhaustive()
    }
}

impl SystemConnector {
    /// A connector reading `choice` on every connect. `secrets` holds the portal restore
    /// token; `notifier` gets the portal consent notifications.
    pub fn new(
        choice: Arc<RwLock<BackendChoice>>,
        secrets: Arc<dyn SecretStore>,
        notifier: Arc<dyn Notifier>,
    ) -> Self {
        Self {
            choice,
            secrets,
            notifier,
        }
    }
}

/// The SecretStore key of the portal restore token (a grant of remote interaction: a secret).
pub const PORTAL_TOKEN_KEY: &str = "portal-restore-token";

/// [`RestoreTokenStore`] over the daemon's [`SecretStore`]. The token is never logged and
/// never in `Debug` output.
pub struct SecretTokenStore(Arc<dyn SecretStore>);

impl SecretTokenStore {
    /// A token store in `secrets` under [`PORTAL_TOKEN_KEY`].
    pub fn new(secrets: Arc<dyn SecretStore>) -> Self {
        Self(secrets)
    }
}

impl std::fmt::Debug for SecretTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretTokenStore").finish_non_exhaustive()
    }
}

impl RestoreTokenStore for SecretTokenStore {
    fn load(&self) -> Option<String> {
        match self.0.load(PORTAL_TOKEN_KEY) {
            Ok(Some(v)) => String::from_utf8(v.to_vec()).ok().filter(|t| !t.is_empty()),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(error = %e, "portal restore token not readable");
                None
            }
        }
    }
    fn store(&self, token: &str) {
        if let Err(e) = self.0.store(PORTAL_TOKEN_KEY, token.as_bytes()) {
            tracing::warn!(error = %e, "portal restore token not saved");
        }
    }
    fn clear(&self) {
        if let Err(e) = self.0.delete(PORTAL_TOKEN_KEY) {
            tracing::warn!(error = %e, "portal restore token not deleted");
        }
    }
}

fn err(backend: &str, reason: impl Into<String>, retry: bool) -> ConnectError {
    ConnectError {
        backend: backend.to_owned(),
        reason: reason.into(),
        retry,
        denied: false,
    }
}

async fn wayland(pref: ProtocolPreference, name: &str) -> Result<Connected, ConnectError> {
    let b = WaylandBackend::connect(pref)
        .await
        .map_err(|e| err(name, e.to_string(), true))?;
    let name = b.kind().to_string();
    Ok(Connected {
        backend: b,
        name,
        degraded: false,
    })
}

async fn x11(degraded: bool) -> Result<Connected, ConnectError> {
    let b = X11Backend::connect(None)
        .await
        .map_err(|e| err("x11", e.to_string(), true))?;
    Ok(Connected {
        backend: Arc::new(b),
        name: "x11".into(),
        degraded,
    })
}

impl SystemConnector {
    /// The portal backend. `connect` waits for the consent dialog without a timeout (ADR 0011
    /// #40); the glue runs it in its own task. A denial is final until the user acts
    /// (`RetryBackend` or a settings change): no retry loop.
    async fn portal(&self) -> Result<Connected, ConnectError> {
        let denied = Arc::new(AtomicBool::new(false));
        let hook: Arc<dyn Fn(ConsentEvent) + Send + Sync> = {
            let notifier = self.notifier.clone();
            let denied = denied.clone();
            Arc::new(move |ev| match ev {
                ConsentEvent::Requested | ConsentEvent::Revoked => {
                    tracing::info!(event = ?ev, "portal consent needed");
                    notifier.notify(Notification::PortalReconsentNeeded);
                }
                ConsentEvent::Granted => tracing::info!("portal consent granted"),
                // The glue raises `BackendUnavailable` for the failed connect.
                ConsentEvent::Denied => {
                    tracing::warn!("portal consent denied; not asking again until RetryBackend");
                    denied.store(true, Ordering::SeqCst);
                }
            })
        };
        let store = Arc::new(SecretTokenStore::new(self.secrets.clone()));
        match PortalBackend::connect(store, hook).await {
            Ok(b) => Ok(Connected {
                backend: Arc::new(b),
                name: "portal".into(),
                degraded: false,
            }),
            Err(_) if denied.load(Ordering::SeqCst) => Err(ConnectError {
                denied: true,
                ..err("portal", "clipboard access was not allowed", false)
            }),
            Err(e) => Err(err("portal", e.to_string(), true)),
        }
    }

    async fn connect_kind(
        &self,
        kind: BackendKind,
        degraded: bool,
    ) -> Result<Connected, ConnectError> {
        match kind {
            BackendKind::ExtDataControl => {
                wayland(ProtocolPreference::Ext, "ext-data-control").await
            }
            BackendKind::WlrDataControl => {
                wayland(ProtocolPreference::Wlr, "wlr-data-control").await
            }
            BackendKind::X11 => x11(degraded).await,
            BackendKind::Portal => self.portal().await,
        }
    }
}
impl Connector for SystemConnector {
    fn connect(&self) -> BoxFuture<'_, Result<Connected, ConnectError>> {
        let choice = *self.choice.read().unwrap_or_else(|p| p.into_inner());
        Box::pin(async move {
            match choice {
                BackendChoice::Auto => {
                    let (_probe, det) = nibble_clipboard::detect_backend().await;
                    match det {
                        Some(d) => {
                            tracing::info!(backend = %d.kind, degraded = d.degraded,
                                "clipboard backend detected");
                            self.connect_kind(d.kind, d.degraded).await
                        }
                        None => Err(err("auto", "no clipboard backend found", true)),
                    }
                }
                BackendChoice::Ext => self.connect_kind(BackendKind::ExtDataControl, false).await,
                BackendChoice::Wlr => self.connect_kind(BackendKind::WlrDataControl, false).await,
                BackendChoice::X11 => x11(false).await,
                BackendChoice::Portal => self.portal().await,
                BackendChoice::Fake => Ok(Connected {
                    backend: Arc::new(FakeBackend::new()),
                    name: "fake".into(),
                    degraded: false,
                }),
                BackendChoice::None => Err(err("none", "the clipboard is disabled", false)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_roundtrip_in_the_secret_store_and_debug_hides_it() {
        let dir = tempfile::tempdir().unwrap();
        let secrets: Arc<dyn SecretStore> =
            Arc::new(nibble_core::FileSecretStore::new(dir.path().join("s")).unwrap());
        let t = SecretTokenStore::new(secrets.clone());
        assert_eq!(t.load(), None);
        t.store("tok-1");
        t.store("tok-2");
        assert_eq!(t.load().as_deref(), Some("tok-2"));
        assert!(secrets.load(PORTAL_TOKEN_KEY).unwrap().is_some());
        assert!(!format!("{t:?}").contains("tok"));
        t.clear();
        assert_eq!(t.load(), None);
    }
}
