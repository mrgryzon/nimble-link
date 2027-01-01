// SPDX-License-Identifier: GPL-3.0-or-later
//! Looking through the shared folders of a paired device, and sharing ours (docs/protocol/11 §11.8).
//!
//! - [`serve`]: what a device that looks may see, and its limits. The actor owns it.
//! - [`local`]: how a shared folder is opened on Linux.
//!
//! The other direction is small: a list is one call to the transport ([`crate::Core::browse`]), and a
//! copy is an incoming transfer of [`crate::files`].
//!
//! Names of folders and files are private: never in a log.

#[cfg(target_os = "linux")]
mod local;
pub(crate) mod serve;

use std::fmt;
use std::sync::Arc;

use nibble_proto::validate::fs_name;
use nibble_transport::{FsError, FsList, PullError, PullFailure, StreamCode};

use crate::files::{FileError, OpenFile, sendable_name};

#[cfg(target_os = "linux")]
pub use local::LocalShares;
#[cfg(target_os = "linux")]
pub(crate) use local::is_hidden;

/// Folders that can be shared at once.
pub const MAX_SHARED_FOLDERS: usize = 64;

/// A folder the user shares.
#[derive(Clone, PartialEq, Eq)]
pub struct SharedFolder {
    /// Names it for other devices and for [`crate::Core::unshare_folder`]. Random, never 0.
    pub id: u32,
    /// What other devices see.
    pub name: String,
    /// Where it is: on Linux the path without symbolic links. Never sent.
    pub location: String,
    /// [`SharedRoot::volume`] of when it was shared.
    pub volume: Option<u64>,
}

impl fmt::Debug for SharedFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SharedFolder({})", self.id)
    }
}

/// Why a folder cannot be shared. The text is meant for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ShareError {
    /// It does not exist, is no folder, or cannot be opened.
    #[error("the folder does not exist or cannot be opened")]
    Missing,
    /// The root of the disk.
    #[error("the whole disk cannot be shared")]
    Root,
    /// The home folder, or one that contains it.
    #[error("the home folder cannot be shared: choose a folder in it")]
    Home,
    /// It is hidden, or in a hidden folder.
    #[error("hidden folders and what is in them cannot be shared")]
    Hidden,
    /// It belongs to this app or to the system, or contains such a folder.
    #[error("this folder belongs to the system or to Nibble Link")]
    Protected,
    /// The path cannot be used.
    #[error("the path of the folder has characters that are not supported")]
    Path,
    /// It is shared already.
    #[error("the folder is shared already")]
    Already,
    /// [`MAX_SHARED_FOLDERS`].
    #[error("too many shared folders")]
    TooMany,
    /// The system has no safe way to open what is in it.
    #[error("this system cannot share folders safely")]
    Unsupported,
}

/// A folder the user picked, after [`FolderSharing::resolve`].
#[derive(Clone, PartialEq, Eq)]
pub struct SharedRoot {
    /// Stored, and given back at each request.
    pub location: String,
    /// The name of the folder.
    pub name: String,
    /// The disk the folder is on, if it may be exchanged for another one at the same place: stored,
    /// given back at each request, and the folder is not available on any other. `None`: not checked.
    pub volume: Option<u64>,
}

impl fmt::Debug for SharedRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedRoot")
    }
}

/// How this platform opens shared folders. The Linux implementation is [`LocalShares`]; another
/// platform brings its own ([`crate::PlatformHooks::folder_sharing`]). No method is called from an
/// async thread.
///
/// **Every method looks at the place again, from the shared folder down.** `path` holds the names below
/// it, outermost first; the core has checked that each is an acceptable file name without a leading dot.
/// An implementation never follows a link and answers any doubt with an error; which one makes no
/// difference to the other device.
pub trait FolderSharing: Send + Sync {
    /// Can the user share this folder?
    fn resolve(&self, folder: &str) -> Result<SharedRoot, ShareError>;
    /// Start to list the folder at `path`.
    fn list(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn FolderReader>, FileError>;
    /// Open the regular file at `path` for reading.
    fn open(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn OpenFile>, FileError>;
    /// Would a request find the shared folder now? For the user's own list.
    fn available(&self, location: &str, volume: Option<u64>) -> bool {
        self.list(location, volume, Vec::new()).is_ok()
    }
}

/// A folder being listed.
pub trait FolderReader: Send + Sync {
    /// The next entries, a few hundred at most. `None`: that was all.
    fn next(&self) -> Result<Option<FolderBlock>, FileError>;
}

/// Some entries of a folder: regular files and folders only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderBlock {
    /// The entries. The core leaves out hidden ones and counts names it cannot send.
    pub entries: Vec<FolderEntry>,
    /// Files and folders whose names are no text.
    pub left_out: u32,
}

/// A file or folder in a folder.
#[derive(Clone, PartialEq, Eq)]
pub struct FolderEntry {
    /// Its name.
    pub name: String,
    /// A folder.
    pub folder: bool,
    /// Bytes (files).
    pub size: u64,
    /// Time of the last change, milliseconds since 1970 UTC; 0: not known.
    pub modified_ms: i64,
}

impl fmt::Debug for FolderEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderEntry")
            .field("folder", &self.folder)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// The name other devices see for a picked folder: acceptable, not hidden and not `taken`.
pub(crate) fn shared_name(name: &str, taken: &[SharedFolder]) -> String {
    let name = sendable_name(name.trim_start_matches('.'));
    let free = |n: &str| fs_name(n) && taken.iter().all(|f| f.name != n);
    let numbered = (2..).map(|n| {
        let mut end = name.len().min(240);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        format!("{} ({n})", &name[..end])
    });
    std::iter::once(name.clone())
        .chain(numbered)
        .find(|n| free(n))
        .expect("endless")
}

// ----- the side that looks -----

/// Names one [`crate::Core::browse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BrowseId(pub u64);

/// What another device has in a folder (or its shared folders). **Untrusted** text, checked for control
/// and bidirectional characters (11 §11.3): show it as plain text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Folders first, then by name.
    pub entries: Vec<ListingEntry>,
    /// The folder has more than this.
    pub more: bool,
    /// Files and folders that are not shown because of their names.
    pub left_out: u32,
}

/// One line of a [`Listing`].
#[derive(Clone, PartialEq, Eq)]
pub struct ListingEntry {
    /// Its name.
    pub name: String,
    /// A folder.
    pub folder: bool,
    /// Bytes (files).
    pub size: u64,
    /// Time of the last change, milliseconds since 1970 UTC; 0: not known.
    pub modified_ms: i64,
    /// In the list of shared folders: the ID to look into it. Else 0.
    pub id: u32,
}

impl fmt::Debug for ListingEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListingEntry")
            .field("folder", &self.folder)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl From<FsList> for Listing {
    fn from(l: FsList) -> Self {
        let mut entries: Vec<ListingEntry> = l
            .entries
            .into_iter()
            .map(|e| ListingEntry {
                folder: e.kind == nibble_proto::v1::FsEntryKind::Folder as i32,
                name: e.name,
                size: e.size,
                modified_ms: e.modified_ms,
                id: e.folder,
            })
            .collect();
        entries.sort_by_cached_key(|e| (!e.folder, e.name.to_lowercase(), e.name.clone()));
        Listing {
            entries,
            more: l.more,
            left_out: l.left_out,
        }
    }
}

/// Why a folder of another device cannot be shown. The text is meant for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BrowseError {
    /// It does not let this device look.
    #[error("the other device does not share folders with this device")]
    NotShared,
    /// It refused: the folder is gone or never was there. It does not say.
    #[error("the folder is not available")]
    NotAvailable,
    /// Too many requests.
    #[error("the other device is busy")]
    Busy,
    /// Not connected, or the connection ended.
    #[error("the other device is not reachable")]
    Unreachable,
    /// The answer breaks the protocol.
    #[error("the other device sent an answer that is not valid")]
    Invalid,
}

impl From<FsError> for BrowseError {
    fn from(e: FsError) -> Self {
        match e {
            FsError::Start(PullError::NotNegotiated)
            | FsError::Failed(PullFailure::Reset(StreamCode::UnknownStreamKind)) => Self::NotShared,
            FsError::Failed(PullFailure::Reset(StreamCode::Busy)) => Self::Busy,
            FsError::Failed(PullFailure::Reset(_)) => Self::NotAvailable,
            FsError::Start(PullError::TooLarge) => Self::NotAvailable,
            FsError::Start(_)
            | FsError::Failed(PullFailure::SessionEnded | PullFailure::Stalled) => {
                Self::Unreachable
            }
            FsError::Failed(_) | FsError::Invalid => Self::Invalid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_names_are_acceptable_and_unique() {
        let mut taken: Vec<SharedFolder> = Vec::new();
        for (name, want) in [
            ("Scans", "Scans"),
            ("Scans", "Scans (2)"),
            ("Scans", "Scans (3)"),
            ("..x", "x"),
            ("...", "file"),
            ("a\nb", "a_b"),
        ] {
            let got = shared_name(name, &taken);
            assert_eq!(got, want);
            taken.push(SharedFolder {
                id: 1,
                name: got,
                location: String::new(),
                volume: None,
            });
        }
        let long = "ä".repeat(127);
        let first = shared_name(&long, &[]);
        taken.push(SharedFolder {
            id: 1,
            name: first,
            location: String::new(),
            volume: None,
        });
        let second = shared_name(&long, &taken);
        assert!(fs_name(&second) && second.ends_with(" (2)"));
    }
}
