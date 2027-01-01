// SPDX-License-Identifier: GPL-3.0-or-later
//! [`SecretServiceStore`] (freedesktop Secret Service through `oo7`) and the probe-and-fallback
//! constructor [`open_secret_store`].
//!
//! # Threading
//!
//! [`nibble_core::SecretStore`] is synchronous and is called from inside the core's tokio
//! runtime, where `block_on` would panic. The store therefore runs all D-Bus work on one
//! dedicated thread with its own current-thread runtime and talks to it over channels; every
//! call waits at most [`CALL_TIMEOUT`]. A call from any context (plain thread, tokio worker)
//! is safe, at the price of blocking that thread for the duration of the call.
//!
//! # Choice of backend
//!
//! [`open_secret_store`] probes once: it connects to the session bus, finds the `default`
//! collection and checks that it is **unlocked** (the probe never prompts: a locked collection
//! counts as unavailable). If that works, the Secret Service is used for the whole run; otherwise the
//! 0600 [`FileSecretStore`] in `<data_dir>/secrets`. It never switches mid-run, so secrets do not
//! split across stores. The choice is logged (`tracing`, no secrets) and returned by
//! [`open_secret_store_with`].
//!
//! # Unlocking
//!
//! The one thing that may prompt is [`unlock_default_collection`]. The daemon calls it before the
//! probe, only when it knows that the Secret Service holds its identity (a keyring that stayed
//! locked at login would otherwise stop it for no visible reason).
//!
//! # Migration
//!
//! With the Secret Service active, `load(key)` that finds nothing there but finds a file
//! secret in `<data_dir>/secrets` copies it into the service, re-reads it to verify, and only
//! then deletes the file. A file with a wide mode is not migrated (the load error is returned,
//! as the file store does). There is no migration back: if the Secret Service later becomes
//! unavailable at startup, the daemon falls back to the file store, which no longer has the
//! identity, and would create a new one. The caller should treat "identity missing although a
//! Secret Service backend was used before" as an error to show the user (that decision is the
//! daemon's; this crate cannot know the history).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use nibble_core::{FileSecretStore, SecretError, SecretStore};
use zeroize::Zeroizing;

/// The application ID used in item attributes and notifications.
pub const APP_ID: &str = "io.github.mrgryzon.Nibble";

/// How long one call, or the startup probe, may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`unlock_default_collection`] waits for a Secret Service that is still starting.
const SERVICE_WAIT: Duration = Duration::from_secs(10);

/// A prompt "dismissed" sooner than this was not answered by anyone: at login, gnome-keyring
/// reports that while the desktop cannot show the prompt yet.
const NOT_A_PERSON: Duration = Duration::from_secs(1);

/// Who shows gnome-keyring's prompts: GNOME Shell, or a small program that D-Bus starts when nobody
/// has the name.
const PROMPTER: &str = "org.gnome.keyring.SystemPrompter";

/// How long to wait for GNOME Shell to take that name, and how long unseen prompts are repeated.
const PROMPTER_WAIT: Duration = Duration::from_secs(20);

const SCHEMA: &str = "io.github.mrgryzon.Nibble.Secret";

/// Which store [`open_secret_store_with`] picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretBackend {
    /// The freedesktop Secret Service.
    SecretService,
    /// The 0600 file store, with the reason the Secret Service was not used.
    File {
        /// Why (for the log and the UI).
        reason: String,
    },
}

type Reply = mpsc::SyncSender<Result<Option<Zeroizing<Vec<u8>>>, SecretError>>;

enum Op {
    Load,
    Store(Zeroizing<Vec<u8>>),
    Delete,
}

struct Request {
    key: String,
    op: Op,
    reply: Reply,
}

/// Secrets in the Secret Service (GNOME Keyring, KWallet, KeePassXC, ...): one item per key
/// with attributes `application = io.github.mrgryzon.Nibble`, `key = <name>`, the generic
/// schema attribute, and the label `Nibble Link: <name>`.
pub struct SecretServiceStore {
    tx: tokio::sync::mpsc::UnboundedSender<Request>,
    /// File secrets of an older run that move into the service on first load.
    legacy: Option<FileSecretStore>,
}

impl std::fmt::Debug for SecretServiceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretServiceStore")
    }
}

fn attrs(key: &str) -> HashMap<&str, &str> {
    HashMap::from([
        ("xdg:schema", SCHEMA),
        ("application", APP_ID),
        ("key", key),
    ])
}

fn backend_err(e: impl std::fmt::Display) -> SecretError {
    SecretError::Backend(format!("secret service: {e}"))
}

async fn find(
    col: &oo7::dbus::Collection,
    key: &str,
) -> Result<Option<oo7::dbus::Item>, SecretError> {
    let search: HashMap<&str, &str> = HashMap::from([("application", APP_ID), ("key", key)]);
    let mut items = col.search_items(&search).await.map_err(backend_err)?;
    Ok(if items.is_empty() {
        None
    } else {
        Some(items.swap_remove(0))
    })
}

async fn handle(
    col: &oo7::dbus::Collection,
    req: &Request,
) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
    match &req.op {
        Op::Load => match find(col, &req.key).await? {
            None => Ok(None),
            Some(item) => {
                let s = item.secret().await.map_err(backend_err)?;
                Ok(Some(Zeroizing::new(s.as_bytes().to_vec())))
            }
        },
        Op::Store(v) => {
            col.create_item(
                &format!("Nibble Link: {}", req.key),
                &attrs(&req.key),
                oo7::Secret::blob(v.as_slice()),
                true,
                None,
            )
            .await
            .map_err(backend_err)?;
            Ok(None)
        }
        Op::Delete => {
            if let Some(item) = find(col, &req.key).await? {
                item.delete(None).await.map_err(backend_err)?;
            }
            Ok(None)
        }
    }
}

async fn connect(bus: Option<&str>) -> Result<oo7::zbus::Connection, String> {
    let b = match bus {
        Some(a) => oo7::zbus::connection::Builder::address(a),
        None => oo7::zbus::connection::Builder::session(),
    };
    b.method_timeout(CALL_TIMEOUT)
        .build()
        .await
        .map_err(|e| format!("cannot connect to the session bus ({e})"))
}

async fn default_collection(bus: Option<&str>) -> Result<oo7::dbus::Collection, String> {
    let cnx = connect(bus).await?;
    let service = oo7::dbus::Service::new_with_connection(&cnx)
        .await
        .map_err(|e| format!("no Secret Service on the session bus ({e})"))?;
    service
        .with_alias(oo7::dbus::Service::DEFAULT_COLLECTION)
        .await
        .map_err(|e| format!("cannot read the default collection ({e})"))?
        .ok_or_else(|| "no default collection".to_string())
}

async fn probe(bus: Option<String>) -> Result<oo7::dbus::Collection, String> {
    let col = default_collection(bus.as_deref()).await?;
    if col.is_locked().await.map_err(|e| e.to_string())? {
        return Err("the default collection is locked".into());
    }
    Ok(col)
}

/// On GNOME, wait until the shell can show prompts. Asking earlier makes D-Bus start the other
/// prompter beside it: two prompts, and the one in front does nothing.
async fn wait_for_prompter(bus: Option<&str>) {
    let gnome = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("gnome")));
    if !gnome {
        return;
    }
    let Ok(cnx) = connect(bus).await else { return };
    let Ok(dbus) = oo7::zbus::fdo::DBusProxy::new(&cnx).await else {
        return;
    };
    let start = tokio::time::Instant::now();
    while start.elapsed() < PROMPTER_WAIT {
        let Ok(name) = PROMPTER.try_into() else {
            return;
        };
        if !matches!(dbus.name_has_owner(name).await, Ok(false)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tracing::debug!("secrets: GNOME Shell offers no keyring prompt");
}

/// Have the Secret Service unlock the default collection, with its own prompt, and wait at most
/// `wait` for the answer. Nothing happens if it is unlocked already. A service that is not up yet
/// gets a few of those seconds, and so does a desktop that cannot show the prompt yet. Cancel by
/// dropping the future.
///
/// The error says why the collection is still not usable (dismissed, timed out, no service).
pub async fn unlock_default_collection(bus: Option<&str>, wait: Duration) -> Result<(), String> {
    let start = tokio::time::Instant::now();
    let col = loop {
        match default_collection(bus).await {
            Ok(c) => break c,
            Err(e) if start.elapsed() >= SERVICE_WAIT.min(wait) => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    };
    if !col.is_locked().await.map_err(|e| e.to_string())? {
        return Ok(());
    }
    wait_for_prompter(bus).await;
    // Something else may have had it unlocked meanwhile; then this asks nobody.
    tracing::info!("secrets: the keyring is locked, asking to unlock it");
    let first = tokio::time::Instant::now();
    let unlock = async {
        loop {
            let asked = tokio::time::Instant::now();
            match col.unlock(None).await {
                Err(oo7::dbus::Error::Dismissed)
                    if asked.elapsed() < NOT_A_PERSON && first.elapsed() < PROMPTER_WAIT =>
                {
                    tracing::debug!("secrets: no prompt could be shown, asking again");
                    tokio::time::sleep(NOT_A_PERSON).await;
                }
                r => return r,
            }
        }
    };
    match tokio::time::timeout_at(first + wait, unlock).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("the keyring was not unlocked ({e})")),
        Err(_) => Err("the keyring was not unlocked in time".into()),
    }
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key.starts_with('.')
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

impl SecretServiceStore {
    /// Probe the Secret Service (at most [`CALL_TIMEOUT`]) and start its worker thread.
    /// `legacy` is an existing file store whose secrets migrate on first load.
    pub fn connect(legacy: Option<FileSecretStore>) -> Result<Self, String> {
        Self::connect_at(None, legacy)
    }

    /// [`SecretServiceStore::connect`] on an explicit D-Bus address instead of the session
    /// bus (tests, unusual setups).
    pub fn connect_at(bus: Option<&str>, legacy: Option<FileSecretStore>) -> Result<Self, String> {
        let bus = bus.map(str::to_owned);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        std::thread::Builder::new()
            .name("nibble-secrets".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let col = match probe(bus).await {
                        Ok(c) => {
                            let _ = ready_tx.send(Ok(()));
                            c
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    while let Some(req) = rx.recv().await {
                        let r = handle(&col, &req).await;
                        let _ = req.reply.try_send(r);
                    }
                });
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(CALL_TIMEOUT) {
            Ok(Ok(())) => Ok(Self { tx, legacy }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the Secret Service did not answer in time".into()),
        }
    }

    fn call(&self, key: &str, op: Op) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
        if !valid_key(key) {
            return Err(SecretError::InvalidKey);
        }
        let (reply, rx) = mpsc::sync_channel(1);
        self.tx
            .send(Request {
                key: key.to_string(),
                op,
                reply,
            })
            .map_err(|_| backend_err("worker stopped"))?;
        rx.recv_timeout(CALL_TIMEOUT)
            .map_err(|_| backend_err("timed out"))?
    }

    fn migrate(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
        let Some(file) = &self.legacy else {
            return Ok(None);
        };
        let Some(v) = file.load(key)? else {
            return Ok(None);
        };
        self.call(key, Op::Store(Zeroizing::new(v.to_vec())))?;
        // Verify before removing the only other copy.
        if self.call(key, Op::Load)?.as_deref() == Some(&*v) {
            file.delete(key)?;
            tracing::info!(key, "migrated a file secret into the Secret Service");
        }
        Ok(Some(v))
    }
}

impl SecretStore for SecretServiceStore {
    fn load(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
        match self.call(key, Op::Load)? {
            Some(v) => Ok(Some(v)),
            None => self.migrate(key),
        }
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        self.call(key, Op::Store(Zeroizing::new(value.to_vec())))?;
        // A stale file copy must not resurrect after a later delete.
        if let Some(f) = &self.legacy {
            f.delete(key)?;
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.call(key, Op::Delete)?;
        if let Some(f) = &self.legacy {
            f.delete(key)?;
        }
        Ok(())
    }
}

/// [`open_secret_store_with`] without the choice report.
pub fn open_secret_store(data_dir: &Path) -> Result<Arc<dyn SecretStore>, SecretError> {
    open_secret_store_with(data_dir).map(|(s, _)| s)
}

/// Probe the Secret Service once and return it, or the file store in `<data_dir>/secrets`.
/// Blocks for at most about [`CALL_TIMEOUT`]; call it before `Core::new`, from any thread.
/// Fails only if the fallback file store cannot be created.
pub fn open_secret_store_with(
    data_dir: &Path,
) -> Result<(Arc<dyn SecretStore>, SecretBackend), SecretError> {
    open_secret_store_at(None, data_dir)
}

/// [`open_secret_store_with`] on an explicit D-Bus address (`None`: the session bus).
pub fn open_secret_store_at(
    bus: Option<&str>,
    data_dir: &Path,
) -> Result<(Arc<dyn SecretStore>, SecretBackend), SecretError> {
    let dir = data_dir.join("secrets");
    // Do not create the directory when the Secret Service works.
    let legacy = if dir.is_dir() {
        FileSecretStore::new(&dir).ok()
    } else {
        None
    };
    match SecretServiceStore::connect_at(bus, legacy) {
        Ok(s) => {
            tracing::info!("secrets: using the Secret Service");
            Ok((Arc::new(s), SecretBackend::SecretService))
        }
        Err(reason) => {
            tracing::warn!(%reason, "secrets: Secret Service unavailable, using 0600 files");
            let f = FileSecretStore::new(&dir)?;
            Ok((Arc::new(f), SecretBackend::File { reason }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_files_when_the_bus_is_unreachable() {
        let d = tempfile::tempdir().unwrap();
        let (s, backend) =
            open_secret_store_at(Some("unix:path=/nonexistent/nibble-bus"), d.path()).unwrap();
        assert!(matches!(backend, SecretBackend::File { .. }), "{backend:?}");
        s.store("identity", b"seed").unwrap();
        assert_eq!(s.load("identity").unwrap().unwrap().as_slice(), b"seed");
        assert!(d.path().join("secrets/identity").is_file());
    }

    #[test]
    fn invalid_keys_are_rejected_without_a_bus() {
        let d = tempfile::tempdir().unwrap();
        let (s, _) = open_secret_store_at(Some("unix:path=/nonexistent/x"), d.path()).unwrap();
        assert_eq!(s.load("../x"), Err(SecretError::InvalidKey));
    }

    /// Needs a session bus with an unlocked Secret Service. Run:
    /// `dbus-run-session -- sh -c 'echo pw | gnome-keyring-daemon --unlock --components=secrets
    /// >/dev/null; cargo test -p nibble-platform-linux -- --ignored real_secret_service'`
    /// (or use `crates/nibble-platform-linux/tests/secret-service.sh`).
    #[test]
    #[ignore = "needs a Secret Service on the session bus"]
    fn real_secret_service_round_trip_and_migration() {
        let d = tempfile::tempdir().unwrap();
        // A file secret from an older run, migrated on first load.
        let files = FileSecretStore::in_data_dir(d.path()).unwrap();
        files.store("migrate-me", b"old").unwrap();
        let (s, backend) = open_secret_store_with(d.path()).unwrap();
        assert_eq!(backend, SecretBackend::SecretService);
        let key = format!("test-{}", std::process::id());
        assert_eq!(s.load(&key).unwrap(), None);
        s.store(&key, b"one").unwrap();
        s.store(&key, b"two").unwrap();
        assert_eq!(s.load(&key).unwrap().unwrap().as_slice(), b"two");
        // From inside a tokio runtime too.
        let s2 = s.clone();
        let k2 = key.clone();
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                tokio::spawn(async move { s2.load(&k2).unwrap().unwrap().to_vec() })
                    .await
                    .unwrap()
            });
        s.delete(&key).unwrap();
        s.delete(&key).unwrap();
        assert_eq!(s.load(&key).unwrap(), None);
        assert_eq!(s.load("migrate-me").unwrap().unwrap().as_slice(), b"old");
        assert!(!d.path().join("secrets/migrate-me").exists());
        s.delete("migrate-me").unwrap();
    }
}
