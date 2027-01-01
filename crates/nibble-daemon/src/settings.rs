// SPDX-License-Identifier: GPL-3.0-or-later
//! Daemon settings (`daemon.json` in the data directory): what only the daemon uses. The core
//! persists its own [`nibble_core::Settings`] (name, extra local prefixes) in `state.json`.
//!
//! The file is JSON, mode 0600, written atomically (temporary file, `fsync`, rename), like the
//! core's store. A missing file means defaults; an unreadable or invalid one is reported and
//! replaced by defaults on the next save (it holds no secrets and nothing irreplaceable).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::wheretosync::{MAX_NETWORKS, SavedNetwork, WhereToSync};

/// The file name in the data directory.
pub const FILE_NAME: &str = "daemon.json";
/// Default and largest text cap: the local send limit of 05 §5.7 (1 MiB).
pub const MAX_TEXT_CAP: u32 = 1 << 20;
/// Smallest text cap a user can set.
pub const MIN_TEXT_CAP: u32 = 1 << 10;
/// Largest file read back.
const MAX_FILE_BYTES: u64 = 64 << 10;

/// Which clipboard backend to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BackendChoice {
    /// Detect (ext, then wlr, then portal, then X11; `nibble_clipboard::detect`).
    #[default]
    Auto,
    /// Wayland `ext-data-control-v1` only.
    Ext,
    /// Wayland `wlr-data-control-unstable-v1` only.
    Wlr,
    /// X11 XFixes.
    X11,
    /// xdg-desktop-portal Clipboard (GNOME).
    Portal,
    /// An in-memory clipboard (tests, measurements).
    Fake,
    /// No clipboard at all (a headless peer that only keeps the mesh and the D-Bus API).
    None,
}

impl BackendChoice {
    /// The name used in settings, D-Bus and the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ext => "ext",
            Self::Wlr => "wlr",
            Self::X11 => "x11",
            Self::Portal => "portal",
            Self::Fake => "fake",
            Self::None => "none",
        }
    }

    /// Parse [`BackendChoice::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::Auto,
            Self::Ext,
            Self::Wlr,
            Self::X11,
            Self::Portal,
            Self::Fake,
            Self::None,
        ]
        .into_iter()
        .find(|c| c.as_str() == s)
    }
}

/// The persisted daemon settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonSettings {
    /// No capture and no apply while set (the core keeps running).
    pub paused: bool,
    /// Read and submit local copies that carry the password-manager hint (05 §5.8). Default
    /// off: such copies are skipped without reading their content. Even when on, the core
    /// sends them only to peers with `send_sensitive`.
    pub sync_sensitive: bool,
    /// Largest local text read from the clipboard, in bytes ([`MIN_TEXT_CAP`]..=[`MAX_TEXT_CAP`]).
    pub text_cap_bytes: u32,
    /// Send and receive images (up to 20 MiB). On by default.
    pub sync_images: bool,
    /// The clipboard backend (the command line overrides it for one run).
    pub backend: BackendChoice,
    /// Show desktop notifications.
    pub notifications: bool,
    /// Show the start of a waiting text in its notification. On by default.
    pub notification_text: bool,
    /// Show the status-notifier tray icon (`nibbled` built with the `tray` feature, and not
    /// started with `--no-tray`).
    pub tray: bool,
    /// After GNOME's "stop sharing", stay stopped also when the daemon starts again.
    pub stay_stopped: bool,
    /// Not a setting: the user stopped the sharing and has not allowed it again.
    pub sharing_stopped: bool,
    /// Where to sync (03 §3.4a).
    pub where_to_sync: WhereToSync,
    /// The networks to sync on with [`WhereToSync::Chosen`]. Their names are private.
    pub networks: Vec<SavedNetwork>,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            paused: false,
            sync_sensitive: false,
            text_cap_bytes: MAX_TEXT_CAP,
            sync_images: true,
            backend: BackendChoice::Auto,
            notifications: true,
            notification_text: true,
            tray: true,
            stay_stopped: false,
            sharing_stopped: false,
            where_to_sync: WhereToSync::Every,
            networks: Vec::new(),
        }
    }
}

impl DaemonSettings {
    /// Check the values (the text cap range).
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(MIN_TEXT_CAP..=MAX_TEXT_CAP).contains(&self.text_cap_bytes) {
            return Err("text cap must be between 1 KiB and 1 MiB");
        }
        if self.networks.len() > MAX_NETWORKS {
            return Err("too many networks");
        }
        Ok(())
    }
}

/// Load and save [`DaemonSettings`].
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// The store in `data_dir`.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(FILE_NAME),
        }
    }

    /// The file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored settings, defaults if there are none. A problem (unreadable, invalid,
    /// wide mode) is returned next to the defaults, never as an error: settings are not secret.
    pub fn load(&self) -> (DaemonSettings, Option<String>) {
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (DaemonSettings::default(), None);
            }
            Err(e) => return (DaemonSettings::default(), Some(format!("{FILE_NAME}: {e}"))),
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return (
                DaemonSettings::default(),
                Some(format!("{FILE_NAME}: not a regular file of a sane size")),
            );
        }
        let parsed = fs::read(&self.path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<DaemonSettings>(&b).map_err(|e| e.to_string()))
            .and_then(|s| s.validate().map(|()| s).map_err(str::to_owned));
        match parsed {
            Ok(s) => (s, None),
            Err(e) => (
                DaemonSettings::default(),
                Some(format!("{FILE_NAME}: {e}; using defaults")),
            ),
        }
    }

    /// Write `s` atomically with mode 0600.
    pub fn save(&self, s: &DaemonSettings) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(s).map_err(io::Error::other)?;
        atomic_write(&self.path, &data)
    }
}

/// Write `data` to `path` through a 0600 temporary file in the same directory, `fsync` it,
/// rename it over `path` and `fsync` the directory.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Create `dir` (and parents) if needed and set it to 0700.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_mode_and_defaults() {
        let d = tempfile::tempdir().unwrap();
        let st = SettingsStore::new(d.path());
        assert_eq!(st.load(), (DaemonSettings::default(), None));
        let s = DaemonSettings {
            paused: true,
            sync_sensitive: true,
            text_cap_bytes: 4096,
            sync_images: false,
            backend: BackendChoice::Wlr,
            notifications: false,
            notification_text: false,
            tray: false,
            stay_stopped: true,
            sharing_stopped: true,
            where_to_sync: WhereToSync::Chosen,
            networks: vec![SavedNetwork {
                id: "wifi:61".into(),
                name: "a".into(),
            }],
        };
        st.save(&s).unwrap();
        assert_eq!(st.load(), (s.clone(), None));
        let mode = fs::metadata(st.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let json = fs::read_to_string(st.path()).unwrap();
        assert!(json.contains("\"backend\": \"wlr\""), "{json}");
        assert!(json.contains("\"where_to_sync\": \"chosen\""), "{json}");
    }

    #[test]
    fn invalid_files_give_defaults_and_a_problem() {
        let d = tempfile::tempdir().unwrap();
        let st = SettingsStore::new(d.path());
        for bad in [
            &b"{"[..],
            br#"{"text_cap_bytes": 5}"#,
            br#"{"unknown": 1}"#,
            br#"{"backend": "wayland"}"#,
        ] {
            fs::write(st.path(), bad).unwrap();
            let (s, problem) = st.load();
            assert_eq!(s, DaemonSettings::default());
            assert!(problem.is_some(), "{}", String::from_utf8_lossy(bad));
        }
        // Missing fields take their defaults.
        fs::write(st.path(), br#"{"paused": true}"#).unwrap();
        let (s, problem) = st.load();
        assert!(s.paused && problem.is_none());
        assert_eq!(s.text_cap_bytes, MAX_TEXT_CAP);
    }

    /// A file from before "where to sync" keeps syncing on every network.
    #[test]
    fn an_old_file_syncs_everywhere() {
        let d = tempfile::tempdir().unwrap();
        let st = SettingsStore::new(d.path());
        let old = br#"{"paused": false, "sync_sensitive": false, "text_cap_bytes": 4096,
            "sync_images": true, "backend": "auto", "notifications": true, "tray": true,
            "stay_stopped": false, "sharing_stopped": false}"#;
        fs::write(st.path(), old).unwrap();
        let (s, problem) = st.load();
        assert_eq!(problem, None);
        assert_eq!(s.where_to_sync, WhereToSync::Every);
        assert!(s.networks.is_empty());
        assert!(s.notification_text);
    }

    #[test]
    fn backend_names_round_trip() {
        for c in [
            BackendChoice::Auto,
            BackendChoice::Ext,
            BackendChoice::Wlr,
            BackendChoice::X11,
            BackendChoice::Portal,
            BackendChoice::Fake,
            BackendChoice::None,
        ] {
            assert_eq!(BackendChoice::parse(c.as_str()), Some(c));
        }
        assert_eq!(BackendChoice::parse("wayland"), None);
    }
}
