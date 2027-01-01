// SPDX-License-Identifier: GPL-3.0-or-later
//! The identity-loss guard.
//!
//! `nibble_platform_linux::open_secret_store_with` picks the Secret Service when it is usable
//! and the 0600 file store otherwise, and never migrates back (secrets.rs, "Migration"). If the
//! keyring that held the identity is locked or gone at a later start, the file store has no
//! identity and `Core::new` would silently create a new one: every peer would then reject this
//! device, and the user would not know why.
//!
//! So after every successful start the daemon writes a marker (`identity.json`, 0600: device ID
//! and which store held the identity; no secret). Before `Core::new` it checks: if the marker
//! exists and the store has no identity, the daemon refuses to start, with a message (stderr or
//! journal, and a desktop notification) that says how to recover: unlock the keyring and
//! restart, or `nibbled --reset-identity` to become a new device.

use std::path::{Path, PathBuf};

use nibble_core::store::keys;
use nibble_core::{DeviceId, SecretStore};
use nibble_platform_linux::SecretBackend;
use serde::{Deserialize, Serialize};

use crate::settings::atomic_write;

/// The marker file in the data directory.
pub const MARKER_FILE: &str = "identity.json";

/// What the marker records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// The device ID of the stored identity (not secret).
    pub device_id: String,
    /// `secret-service` or `file`.
    pub store: String,
}

/// The name of a [`SecretBackend`] in the marker.
pub fn store_name(b: &SecretBackend) -> &'static str {
    match b {
        SecretBackend::SecretService => "secret-service",
        SecretBackend::File { .. } => "file",
    }
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(MARKER_FILE)
}

/// The marker, if there is a readable one.
pub fn read_marker(data_dir: &Path) -> Option<Marker> {
    let b = std::fs::read(path(data_dir)).ok()?;
    serde_json::from_slice(&b).ok()
}

/// Record that `store` holds the identity of `device`.
pub fn record(data_dir: &Path, device: &DeviceId, store: &SecretBackend) -> std::io::Result<()> {
    let m = Marker {
        device_id: device.to_string(),
        store: store_name(store).to_owned(),
    };
    let current = read_marker(data_dir);
    if current.as_ref() == Some(&m) {
        return Ok(());
    }
    atomic_write(
        &path(data_dir),
        &serde_json::to_vec_pretty(&m).map_err(std::io::Error::other)?,
    )
}

/// The guard refused to start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct IdentityMissing(pub String);

/// Run the check before `Core::new`. With `reset`, a missing identity is accepted (the marker
/// is removed and a new identity will be created).
pub fn check(
    data_dir: &Path,
    secrets: &dyn SecretStore,
    backend: &SecretBackend,
    reset: bool,
) -> Result<(), IdentityMissing> {
    let Some(marker) = read_marker(data_dir) else {
        // A marker that exists but cannot be read still counts: refuse rather than guess.
        if path(data_dir).exists() && !reset {
            return Err(IdentityMissing(format!(
                "{} exists but cannot be read; fix or remove it, or start once with \
                 --reset-identity",
                path(data_dir).display()
            )));
        }
        return Ok(());
    };
    match secrets.load(keys::IDENTITY) {
        // A present identity is the normal case; a store error is reported by Core::new.
        Ok(Some(_)) | Err(_) => return Ok(()),
        Ok(None) => {}
    }
    if reset {
        tracing::warn!(
            old_device = %marker.device_id,
            "--reset-identity: the old identity is gone; this device starts with a new one \
             and every peer has to pair again"
        );
        let _ = std::fs::remove_file(path(data_dir));
        return Ok(());
    }
    let now = store_name(backend);
    let why = match (marker.store.as_str(), backend) {
        ("secret-service", SecretBackend::File { reason }) => format!(
            "the identity of this device ({}) is kept in the Secret Service (keyring), which is \
             not usable now: {reason}. Unlock or start the keyring (GNOME Keyring, KWallet, \
             KeePassXC) and start nibbled again",
            marker.device_id
        ),
        (was, _) => format!(
            "the identity of this device ({}) was kept in the {was} store, but the {now} store \
             has none now (deleted keyring item or secrets file?). Restore it and start nibbled \
             again",
            marker.device_id
        ),
    };
    Err(IdentityMissing(format!(
        "refusing to create a new device identity: {why}. To give up the old identity instead \
         (every paired device must pair again), start once with `nibbled --reset-identity`"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_core::FileSecretStore;

    fn file() -> SecretBackend {
        SecretBackend::File {
            reason: "the default collection is locked".into(),
        }
    }

    #[test]
    fn first_start_and_present_identity_pass() {
        let d = tempfile::tempdir().unwrap();
        let s = FileSecretStore::in_data_dir(d.path()).unwrap();
        assert_eq!(check(d.path(), &s, &file(), false), Ok(()));
        s.store(keys::IDENTITY, &[7; 32]).unwrap();
        let id: DeviceId = "aaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap();
        record(d.path(), &id, &SecretBackend::SecretService).unwrap();
        assert_eq!(check(d.path(), &s, &file(), false), Ok(()));
        let m = read_marker(d.path()).unwrap();
        assert_eq!(m.store, "secret-service");
        assert_eq!(m.device_id, id.to_string());
    }

    /// The Secret Service held the identity; now it is locked and the file store is empty.
    #[test]
    fn refuses_a_silent_new_identity() {
        let d = tempfile::tempdir().unwrap();
        let s = FileSecretStore::in_data_dir(d.path()).unwrap();
        let id: DeviceId = "aaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap();
        record(d.path(), &id, &SecretBackend::SecretService).unwrap();
        let e = check(d.path(), &s, &file(), false).unwrap_err();
        assert!(e.0.contains("keyring"), "{e}");
        assert!(e.0.contains("locked"), "{e}");
        assert!(e.0.contains("--reset-identity"), "{e}");
        // The file store lost it.
        record(d.path(), &id, &file()).unwrap();
        let e = check(d.path(), &s, &file(), false).unwrap_err();
        assert!(e.0.contains("file store"), "{e}");
        // --reset-identity accepts it and removes the marker.
        assert_eq!(check(d.path(), &s, &file(), true), Ok(()));
        assert!(read_marker(d.path()).is_none());
        assert_eq!(check(d.path(), &s, &file(), false), Ok(()));
    }

    #[test]
    fn unreadable_marker_refuses() {
        let d = tempfile::tempdir().unwrap();
        let s = FileSecretStore::in_data_dir(d.path()).unwrap();
        std::fs::write(d.path().join(MARKER_FILE), b"garbage").unwrap();
        assert!(check(d.path(), &s, &file(), false).is_err());
        assert_eq!(check(d.path(), &s, &file(), true), Ok(()));
    }
}
