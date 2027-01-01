// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared folders (11 §11.8): how the app opens them, adapted to the core's trait, and what the
//! app is told about the folders of others.
//!
//! Names of folders and files are private: no `Debug` output (`toString()` in Kotlin) shows one.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use nibble_core as core;

use crate::files::{OpenFile, StorageError, guard, opened};

/// Why a folder cannot be shared. See `nibble_core::ShareError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum ShareError {
    #[error("the folder does not exist or cannot be opened")]
    Missing,
    #[error("the whole disk cannot be shared")]
    Root,
    #[error("the home folder cannot be shared: choose a folder in it")]
    Home,
    #[error("hidden folders and what is in them cannot be shared")]
    Hidden,
    #[error("this folder belongs to the system or to Nibble Link")]
    Protected,
    #[error("the path of the folder has characters that are not supported")]
    Path,
    #[error("the folder is shared already")]
    Already,
    #[error("too many shared folders")]
    TooMany,
    #[error("this system cannot share folders safely")]
    Unsupported,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for ShareError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Missing
    }
}

impl From<ShareError> for core::ShareError {
    fn from(e: ShareError) -> Self {
        match e {
            ShareError::Missing => Self::Missing,
            ShareError::Root => Self::Root,
            ShareError::Home => Self::Home,
            ShareError::Hidden => Self::Hidden,
            ShareError::Protected => Self::Protected,
            ShareError::Path => Self::Path,
            ShareError::Already => Self::Already,
            ShareError::TooMany => Self::TooMany,
            ShareError::Unsupported => Self::Unsupported,
        }
    }
}

impl From<core::ShareError> for ShareError {
    fn from(e: core::ShareError) -> Self {
        use core::ShareError as E;
        match e {
            E::Missing => Self::Missing,
            E::Root => Self::Root,
            E::Home => Self::Home,
            E::Hidden => Self::Hidden,
            E::Protected => Self::Protected,
            E::Path => Self::Path,
            E::Already => Self::Already,
            E::TooMany => Self::TooMany,
            E::Unsupported => Self::Unsupported,
        }
    }
}

/// See `nibble_core::SharedRoot`.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct SharedRoot {
    pub location: String,
    pub name: String,
}

impl fmt::Debug for SharedRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedRoot")
    }
}

/// See `nibble_core::SharedFolder`.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct SharedFolder {
    pub id: u32,
    pub name: String,
    pub location: String,
}

impl fmt::Debug for SharedFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SharedFolder({})", self.id)
    }
}

impl From<core::SharedFolder> for SharedFolder {
    fn from(s: core::SharedFolder) -> Self {
        Self {
            id: s.id,
            name: s.name,
            location: s.location,
        }
    }
}

/// How the app opens shared folders (`nibble_core::FolderSharing`, whose rules it must keep: every
/// call looks at the place again from the shared folder down, and any doubt is an error). Never
/// called on the main thread.
#[uniffi::export(with_foreign)]
pub trait FolderSharing: Send + Sync {
    fn resolve(&self, folder: String) -> Result<SharedRoot, ShareError>;
    /// Start to list the folder at `path`, the names below the shared one.
    fn list(
        &self,
        location: String,
        path: Vec<String>,
    ) -> Result<Arc<dyn FolderReader>, StorageError>;
    /// Open the regular file at `path` for reading.
    fn open(&self, location: String, path: Vec<String>) -> Result<Arc<dyn OpenFile>, StorageError>;
}

/// A folder being listed.
#[uniffi::export(with_foreign)]
pub trait FolderReader: Send + Sync {
    /// The next entries, a few hundred at most; `None`: that was all.
    fn next_block(&self) -> Result<Option<FolderBlock>, StorageError>;
    /// The core is done with this object.
    fn release(&self) -> Result<(), StorageError>;
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct FolderBlock {
    pub entries: Vec<FolderEntry>,
    /// Files and folders whose names are no text.
    pub left_out: u32,
}

impl fmt::Debug for FolderBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FolderBlock({})", self.entries.len())
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct FolderEntry {
    pub name: String,
    pub folder: bool,
    pub size: u64,
    /// Milliseconds since 1970 UTC; 0: not known.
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

// ----- the side that looks -----

/// See `nibble_core::ListingEntry`. The name is **untrusted**.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct ListingEntry {
    pub name: String,
    pub folder: bool,
    pub size: u64,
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

/// Why a folder of another device cannot be shown. See `nibble_core::BrowseError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BrowseFailure {
    NotShared,
    NotAvailable,
    Busy,
    Unreachable,
    Invalid,
}

/// The answer to `browse`.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
#[uniffi::export(Debug)]
pub enum BrowseResult {
    /// Folders first, then by name. See `nibble_core::Listing`.
    Listed {
        entries: Vec<ListingEntry>,
        more: bool,
        left_out: u32,
    },
    Failed {
        reason: BrowseFailure,
    },
}

impl fmt::Debug for BrowseResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Listed { entries, .. } => write!(f, "Listed({})", entries.len()),
            Self::Failed { reason } => write!(f, "Failed({reason:?})"),
        }
    }
}

impl From<Result<core::Listing, core::BrowseError>> for BrowseResult {
    fn from(r: Result<core::Listing, core::BrowseError>) -> Self {
        use core::BrowseError as E;
        match r {
            Ok(l) => Self::Listed {
                more: l.more,
                left_out: l.left_out,
                entries: l
                    .entries
                    .into_iter()
                    .map(|e| ListingEntry {
                        name: e.name,
                        folder: e.folder,
                        size: e.size,
                        modified_ms: e.modified_ms,
                        id: e.id,
                    })
                    .collect(),
            },
            Err(e) => Self::Failed {
                reason: match e {
                    E::NotShared => BrowseFailure::NotShared,
                    E::NotAvailable => BrowseFailure::NotAvailable,
                    E::Busy => BrowseFailure::Busy,
                    E::Unreachable => BrowseFailure::Unreachable,
                    E::Invalid => BrowseFailure::Invalid,
                },
            },
        }
    }
}

/// A file to copy from a shared folder, as listed.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct CopyFile {
    pub name: String,
    pub size: u64,
}

impl fmt::Debug for CopyFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CopyFile({})", self.size)
    }
}

// ----- adapters -----

pub(crate) struct Folders(pub Arc<dyn FolderSharing>);

impl core::FolderSharing for Folders {
    fn resolve(&self, folder: &str) -> Result<core::SharedRoot, core::ShareError> {
        // A panic (a broken reply from the app's side) is a refusal like any other.
        let root = catch_unwind(AssertUnwindSafe(|| self.0.resolve(folder.to_owned())))
            .unwrap_or(Err(ShareError::Missing))?;
        Ok(core::SharedRoot {
            location: root.location,
            name: root.name,
            // Android's tree names its volume.
            volume: None,
        })
    }

    fn list(
        &self,
        location: &str,
        _volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn core::FolderReader>, core::FileError> {
        let reader = guard(|| self.0.list(location.to_owned(), path))?;
        Ok(Arc::new(Reader(reader)))
    }

    fn open(
        &self,
        location: &str,
        _volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn core::OpenFile>, core::FileError> {
        let file = guard(|| self.0.open(location.to_owned(), path))?;
        Ok(opened(file))
    }
}

struct Reader(Arc<dyn FolderReader>);

impl core::FolderReader for Reader {
    fn next(&self) -> Result<Option<core::FolderBlock>, core::FileError> {
        let block = guard(|| self.0.next_block())?;
        Ok(block.map(|b| core::FolderBlock {
            left_out: b.left_out,
            entries: b
                .entries
                .into_iter()
                .map(|e| core::FolderEntry {
                    name: e.name,
                    folder: e.folder,
                    size: e.size,
                    modified_ms: e.modified_ms,
                })
                .collect(),
        }))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = guard(|| self.0.release());
    }
}
