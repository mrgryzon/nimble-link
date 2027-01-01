// SPDX-License-Identifier: GPL-3.0-or-later
//! Files (11): the storage and the sources the app implements, their adapters to the core's
//! traits, and the types of the events. Bytes cross in blocks; no file descriptor does.
//!
//! A file name is private: no `Debug` output here shows one.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use nibble_core as core;

/// What a file callback failed with. An exception of any other type arrives as `Failed`; its
/// text is dropped, because it could hold a file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum StorageError {
    #[error("it does not exist")]
    Missing,
    #[error("no permission")]
    Denied,
    #[error("the disk is full")]
    Full,
    #[error("not a regular file")]
    WrongKind,
    /// A file cannot get its name there without the risk of replacing another one.
    #[error("no safe way to name the file")]
    NoSafeName,
    #[error("the file access failed")]
    Failed,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for StorageError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed
    }
}

impl From<StorageError> for core::FileError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Missing => Self::Missing,
            StorageError::Denied => Self::Denied,
            StorageError::Full => Self::Full,
            StorageError::WrongKind => Self::WrongKind,
            StorageError::NoSafeName => Self::NoSafeName,
            StorageError::Failed => Self::Other("the platform file access failed".into()),
        }
    }
}

/// Where received files go (`nibble_core::FileStorage`). Never called on the main thread,
/// except `default_folder`, which the constructor of the core asks for.
#[uniffi::export(with_foreign)]
pub trait FileStorage: Send + Sync {
    fn default_folder(&self) -> Result<String, StorageError>;
    fn open_folder(&self, folder: String) -> Result<Arc<dyn FileFolder>, StorageError>;
}

/// `partial` is a name of the core's own making; an implementation checks that.
#[uniffi::export(with_foreign)]
pub trait FileFolder: Send + Sync {
    /// A new, empty, unfinished file.
    fn create(&self, partial: String) -> Result<Arc<dyn PartialFile>, StorageError>;
    /// An unfinished file from before; `Missing` if there is none.
    fn reopen(&self, partial: String) -> Result<Arc<dyn PartialFile>, StorageError>;
    /// Delete an unfinished file; a missing one is no error.
    fn delete(&self, partial: String) -> Result<(), StorageError>;
    fn free_space(&self) -> Result<u64, StorageError>;
}

#[uniffi::export(with_foreign)]
pub trait PartialFile: Send + Sync {
    fn size(&self) -> Result<u64, StorageError>;
    /// Up to `max` bytes from `offset`; empty at the end.
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, StorageError>;
    /// Write all of `data` at `offset`.
    fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<(), StorageError>;
    /// Make it durable and give it its name, without replacing anything. Returns the name it got.
    fn finish(&self, name: String) -> Result<String, StorageError>;
    /// The core is done with this object.
    fn release(&self) -> Result<(), StorageError>;
}

/// A file to send: opened again for each request.
#[uniffi::export(with_foreign)]
pub trait FileSource: Send + Sync {
    fn open(&self) -> Result<Arc<dyn OpenFile>, StorageError>;
}

#[uniffi::export(with_foreign)]
pub trait OpenFile: Send + Sync {
    fn info(&self) -> Result<FileInfo, StorageError>;
    /// Up to `max` bytes from `offset`; empty at the end.
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, StorageError>;
    /// The core is done with this object.
    fn release(&self) -> Result<(), StorageError>;
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct FileInfo {
    /// Without a path; the core replaces what a receiver would refuse.
    pub name: String,
    pub size: u64,
    /// Changes whenever the content may have changed.
    pub stamp: String,
}

impl fmt::Debug for FileInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileInfo")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Calls a callback; a panic (a broken reply from the app's side) is a failure like any other.
pub(crate) fn guard<T>(
    call: impl FnOnce() -> Result<T, StorageError>,
) -> Result<T, core::FileError> {
    catch_unwind(AssertUnwindSafe(call))
        .unwrap_or(Err(StorageError::Failed))
        .map_err(Into::into)
}

/// No more than was asked for, whatever the app returns.
fn block(mut data: Vec<u8>, max: u32) -> Vec<u8> {
    data.truncate(max as usize);
    data
}

pub(crate) struct Storage(pub Arc<dyn FileStorage>);

impl core::FileStorage for Storage {
    fn default_folder(&self) -> Result<String, core::FileError> {
        guard(|| self.0.default_folder())
    }

    fn open_folder(&self, folder: &str) -> Result<Arc<dyn core::FileFolder>, core::FileError> {
        let folder = guard(|| self.0.open_folder(folder.to_owned()))?;
        Ok(Arc::new(Folder(folder)))
    }
}

struct Folder(Arc<dyn FileFolder>);

impl core::FileFolder for Folder {
    fn create(&self, partial: &str) -> Result<Arc<dyn core::PartialFile>, core::FileError> {
        let file = guard(|| self.0.create(partial.to_owned()))?;
        Ok(Arc::new(Partial(file)))
    }

    fn reopen(&self, partial: &str) -> Result<Arc<dyn core::PartialFile>, core::FileError> {
        let file = guard(|| self.0.reopen(partial.to_owned()))?;
        Ok(Arc::new(Partial(file)))
    }

    fn delete(&self, partial: &str) -> Result<(), core::FileError> {
        guard(|| self.0.delete(partial.to_owned()))
    }

    fn free_space(&self) -> Result<u64, core::FileError> {
        guard(|| self.0.free_space())
    }
}

struct Partial(Arc<dyn PartialFile>);

impl core::PartialFile for Partial {
    fn size(&self) -> Result<u64, core::FileError> {
        guard(|| self.0.size())
    }

    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, core::FileError> {
        guard(|| self.0.read_at(offset, max)).map(|d| block(d, max))
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), core::FileError> {
        guard(|| self.0.write_at(offset, data.to_vec()))
    }

    fn finish(&self, name: &str) -> Result<String, core::FileError> {
        guard(|| self.0.finish(name.to_owned()))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = guard(|| self.0.release());
    }
}

pub(crate) fn source(source: Arc<dyn FileSource>) -> Arc<dyn core::FileSource> {
    Arc::new(Source(source))
}

struct Source(Arc<dyn FileSource>);

impl core::FileSource for Source {
    fn open(&self) -> Result<Arc<dyn core::OpenFile>, core::FileError> {
        let file = guard(|| self.0.open())?;
        Ok(opened(file))
    }
}

pub(crate) fn opened(file: Arc<dyn OpenFile>) -> Arc<dyn core::OpenFile> {
    Arc::new(Opened(file))
}

struct Opened(Arc<dyn OpenFile>);

impl core::OpenFile for Opened {
    fn info(&self) -> Result<core::FileInfo, core::FileError> {
        let i = guard(|| self.0.info())?;
        Ok(core::FileInfo {
            name: i.name,
            size: i.size,
            stamp: i.stamp,
        })
    }

    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, core::FileError> {
        guard(|| self.0.read_at(offset, max)).map(|d| block(d, max))
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = guard(|| self.0.release());
    }
}

/// What happens with files a peer sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FileAccess {
    Save,
    Ask,
    Off,
}

impl From<core::FileAccess> for FileAccess {
    fn from(a: core::FileAccess) -> Self {
        match a {
            core::FileAccess::Save => Self::Save,
            core::FileAccess::Ask => Self::Ask,
            core::FileAccess::Off => Self::Off,
        }
    }
}

impl From<FileAccess> for core::FileAccess {
    fn from(a: FileAccess) -> Self {
        match a {
            FileAccess::Save => Self::Save,
            FileAccess::Ask => Self::Ask,
            FileAccess::Off => Self::Off,
        }
    }
}

/// See `nibble_core::FileFailure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FileFailure {
    Declined,
    NotAccepted,
    NoAnswer,
    Busy,
    Invalid,
    Changed,
    Unreadable,
    Unavailable,
    Unreachable,
    Corrupt,
    NoSpace,
    FolderMissing,
    NoSafeName,
    Storage,
    Cancelled,
    CancelledByPeer,
    PeerRemoved,
}

impl From<core::FileFailure> for FileFailure {
    fn from(f: core::FileFailure) -> Self {
        use core::FileFailure as F;
        match f {
            F::Declined => Self::Declined,
            F::NotAccepted => Self::NotAccepted,
            F::NoAnswer => Self::NoAnswer,
            F::Busy => Self::Busy,
            F::Invalid => Self::Invalid,
            F::Changed => Self::Changed,
            F::Unreadable => Self::Unreadable,
            F::Unavailable => Self::Unavailable,
            F::Unreachable => Self::Unreachable,
            F::Corrupt => Self::Corrupt,
            F::NoSpace => Self::NoSpace,
            // `FolderHidden` is Linux only: Android's storage has its own rules.
            F::FolderMissing | F::FolderHidden => Self::FolderMissing,
            F::NoSafeName => Self::NoSafeName,
            F::Storage => Self::Storage,
            F::Cancelled => Self::Cancelled,
            F::CancelledByPeer => Self::CancelledByPeer,
            F::PeerRemoved => Self::PeerRemoved,
        }
    }
}

/// The file number `index` was not sent or stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FailedFile {
    pub index: u32,
    pub reason: FileFailure,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FilePhase {
    /// Incoming: the user has to answer.
    Asking,
    Waiting,
    Running,
    /// Over; reported once.
    Ended {
        /// Incoming: the names under which files were stored.
        saved: Vec<String>,
        failed: Vec<FailedFile>,
    },
}

impl fmt::Debug for FilePhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Asking => f.write_str("Asking"),
            Self::Waiting => f.write_str("Waiting"),
            Self::Running => f.write_str("Running"),
            Self::Ended { saved, failed } => f
                .debug_struct("Ended")
                .field("saved", &saved.len())
                .field("failed", failed)
                .finish(),
        }
    }
}

/// The files sent together, in one direction.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct FileTransfer {
    pub id: u64,
    pub peer: String,
    pub incoming: bool,
    /// **Untrusted** when incoming: show them as plain text.
    pub names: Vec<String>,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub done_files: u32,
    /// Where received files go.
    pub folder: Option<String>,
    pub phase: FilePhase,
}

impl fmt::Debug for FileTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileTransfer")
            .field("id", &self.id)
            .field("incoming", &self.incoming)
            .field("files", &self.names.len())
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl From<core::FileTransfer> for FileTransfer {
    fn from(t: core::FileTransfer) -> Self {
        Self {
            id: t.id.0,
            peer: t.peer.to_string(),
            incoming: t.incoming,
            names: t.names,
            total_bytes: t.total_bytes,
            done_bytes: t.done_bytes,
            done_files: t.done_files,
            folder: t.folder,
            phase: match t.phase {
                core::FilePhase::Asking => FilePhase::Asking,
                core::FilePhase::Waiting => FilePhase::Waiting,
                core::FilePhase::Running => FilePhase::Running,
                core::FilePhase::Ended { saved, failed } => FilePhase::Ended {
                    saved,
                    failed: failed
                        .into_iter()
                        .map(|(index, reason)| FailedFile {
                            index,
                            reason: reason.into(),
                        })
                        .collect(),
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FileEvent {
    /// Answer with `answer_files`; an unanswered question ends after 5 minutes.
    Asked {
        transfer: FileTransfer,
    },
    Progress {
        transfer: FileTransfer,
    },
    Ended {
        transfer: FileTransfer,
    },
}

impl From<core::FileEvent> for FileEvent {
    fn from(e: core::FileEvent) -> Self {
        match e {
            core::FileEvent::Asked(t) => Self::Asked { transfer: t.into() },
            core::FileEvent::Progress(t) => Self::Progress { transfer: t.into() },
            core::FileEvent::Ended(t) => Self::Ended { transfer: t.into() },
        }
    }
}
