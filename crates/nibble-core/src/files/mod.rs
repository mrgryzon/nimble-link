// SPDX-License-Identifier: GPL-3.0-or-later
//! Sending files between paired devices (docs/protocol/11): public types and platform traits.
//!
//! - [`state`]: which offers there are and what happens next. No I/O; the actor owns it.
//! - [`jobs`]: one task per running file. All file access happens on blocking threads.
//! - [`records`]: accepted offers on disk, so that a restarted receiver can go on.
//! - [`names`], [`local`]: how a file is stored, on Linux.
//!
//! File names are private: they are in the events and the records, never in a log.

pub(crate) mod jobs;
#[cfg(target_os = "linux")]
mod local;
mod names;
pub(crate) mod records;
pub(crate) mod state;

use std::fmt;
use std::sync::Arc;

use nibble_crypto::DeviceId;

#[cfg(target_os = "linux")]
pub use local::{LocalFile, LocalFiles};
pub use names::{sendable_name, stored_name};

/// Free space that receiving never uses (11 §11.6).
pub const FREE_SPACE_RESERVE: u64 = 1 << 30;

/// What happens with files a peer sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileAccess {
    /// Save them without asking.
    #[default]
    Save,
    /// Ask each time ([`FileEvent::Asked`]).
    Ask,
    /// Do not accept any.
    Off,
}

impl FileAccess {
    /// `save`, `ask` or `off`.
    pub fn as_str(self) -> &'static str {
        match self {
            FileAccess::Save => "save",
            FileAccess::Ask => "ask",
            FileAccess::Off => "off",
        }
    }

    /// The reverse of [`FileAccess::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [FileAccess::Save, FileAccess::Ask, FileAccess::Off]
            .into_iter()
            .find(|a| a.as_str() == s)
    }
}

/// Names one transfer (all files of one offer) while this core runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransferId(pub u64);

/// A transfer: the files sent together, in one direction.
#[derive(Clone, PartialEq, Eq)]
pub struct FileTransfer {
    /// Its ID.
    pub id: TransferId,
    /// The other device.
    pub peer: DeviceId,
    /// We receive.
    pub incoming: bool,
    /// The names as offered: **untrusted** text, checked for control and bidirectional
    /// characters (11 §11.3). Show it as plain text.
    pub names: Vec<String>,
    /// Bytes of all files.
    pub total_bytes: u64,
    /// Bytes on this side or the other, as far as we know.
    pub done_bytes: u64,
    /// Files that are over, stored or not.
    pub done_files: u32,
    /// Where received files go.
    pub folder: Option<String>,
    /// What it is doing.
    pub phase: FilePhase,
}

impl fmt::Debug for FileTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileTransfer")
            .field("id", &self.id)
            .field("peer", &self.peer)
            .field("incoming", &self.incoming)
            .field("files", &self.names.len())
            .field("total_bytes", &self.total_bytes)
            .field("done_bytes", &self.done_bytes)
            .field("done_files", &self.done_files)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

/// What a [`FileTransfer`] is doing.
#[derive(Clone, PartialEq, Eq)]
pub enum FilePhase {
    /// Incoming: the user has to answer ([`crate::Core::answer_files`]).
    Asking,
    /// Waiting for the other device: not connected, or its user is asked, or other files are first.
    Waiting,
    /// A file is on its way.
    Running,
    /// Over. Reported once; the transfer is not listed any more.
    Ended {
        /// Incoming: the names under which files were stored. Outgoing: the names of the files
        /// that arrived.
        saved: Vec<String>,
        /// Index and reason of each file that was not.
        failed: Vec<(u32, FileFailure)>,
    },
}

impl fmt::Debug for FilePhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FilePhase::Asking => f.write_str("Asking"),
            FilePhase::Waiting => f.write_str("Waiting"),
            FilePhase::Running => f.write_str("Running"),
            FilePhase::Ended { saved, failed } => f
                .debug_struct("Ended")
                .field("saved", &saved.len())
                .field("failed", failed)
                .finish(),
        }
    }
}

/// Why a file was not sent or stored. The text is meant for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FileFailure {
    /// The other device's user said no.
    #[error("the other device declined")]
    Declined,
    /// The other device does not accept files from this one.
    #[error("the other device does not accept files from this device")]
    NotAccepted,
    /// Nobody answered the question.
    #[error("nobody answered in time")]
    NoAnswer,
    /// Too many transfers at once.
    #[error("too many transfers at once")]
    Busy,
    /// The other device refused the names or the list.
    #[error("the other device does not accept these file names")]
    Invalid,
    /// The file changed after it was chosen.
    #[error("the file was changed while it was being sent")]
    Changed,
    /// Not a regular file, or it cannot be read.
    #[error("the file cannot be read")]
    Unreadable,
    /// The sender could not deliver it.
    #[error("the other device could not send the file")]
    Unavailable,
    /// The connection was gone too long.
    #[error("the other device was not reachable")]
    Unreachable,
    /// It arrived damaged, twice.
    #[error("the file arrived damaged")]
    Corrupt,
    /// The receiving disk is too full.
    #[error("not enough free space where the files are saved")]
    NoSpace,
    /// The folder for received files is not there.
    #[error("the folder for received files does not exist")]
    FolderMissing,
    /// The folder for received files is hidden, or in a hidden folder.
    #[error("hidden folders cannot be used: programs start from some of them")]
    FolderHidden,
    /// The folder's file system cannot guarantee that no file is replaced.
    #[error("the file system of the folder for received files is not suitable")]
    NoSafeName,
    /// The receiving device could not store it.
    #[error("the file could not be saved")]
    Storage,
    /// The user cancelled here.
    #[error("cancelled")]
    Cancelled,
    /// The other device's user cancelled.
    #[error("the other device cancelled")]
    CancelledByPeer,
    /// The two devices are not paired any more.
    #[error("the devices are not paired any more")]
    PeerRemoved,
}

/// Reported with [`crate::CoreListener::on_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEvent {
    /// The peer's setting is [`FileAccess::Ask`]: answer with [`crate::Core::answer_files`]. A
    /// question nobody answers ends after 5 minutes.
    Asked(FileTransfer),
    /// Started, went on (a few times per second) or stopped for now.
    Progress(FileTransfer),
    /// Over: [`FilePhase::Ended`].
    Ended(FileTransfer),
}

/// File access failed. `Other` never contains a name or path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileError {
    /// The folder or file does not exist.
    #[error("it does not exist")]
    Missing,
    /// No permission.
    #[error("no permission")]
    Denied,
    /// The disk is full, or a quota is used up.
    #[error("the disk is full")]
    Full,
    /// A hidden folder, or one in a hidden folder: not for received files.
    #[error("hidden folders cannot be used: programs start from some of them")]
    Hidden,
    /// Not a regular file (or not a folder).
    #[error("not a regular file")]
    WrongKind,
    /// A chosen folder in which no file can be made.
    #[error("files cannot be saved in this folder")]
    NotWritable,
    /// A file cannot be given its name there without the risk of replacing another one.
    #[error("the file system cannot store a file without the risk of replacing another one")]
    NoSafeName,
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl From<std::io::Error> for FileError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        match e.kind() {
            K::NotFound => FileError::Missing,
            K::PermissionDenied | K::ReadOnlyFilesystem => FileError::Denied,
            K::StorageFull | K::QuotaExceeded => FileError::Full,
            k => FileError::Other(k.to_string()),
        }
    }
}

/// Where received files go. The Linux implementation is [`LocalFiles`]; another platform brings its
/// own ([`crate::PlatformHooks::file_storage`]). No method is called from an async thread.
pub trait FileStorage: Send + Sync {
    /// The folder if the user chose none.
    fn default_folder(&self) -> Result<String, FileError>;
    /// Open a folder. The default folder is created if it is missing, another one is not.
    fn open_folder(&self, folder: &str) -> Result<Arc<dyn FileFolder>, FileError>;
    /// Whether files can be made in a folder that the user chooses. Asked when it is chosen, not
    /// at each transfer.
    fn check_writable(&self, _folder: &str) -> Result<(), FileError> {
        Ok(())
    }
}

/// An open folder. `partial` is always a name of the core's own making
/// (`.nibble-<32 hex digits>-<number>.part`); an implementation checks that.
pub trait FileFolder: Send + Sync {
    /// Create an unfinished file: new, private and not executable.
    fn create(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError>;
    /// Open an unfinished file from before. [`FileError::Missing`] if there is none.
    fn reopen(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError>;
    /// Delete an unfinished file; a missing one is no error.
    fn delete(&self, partial: &str) -> Result<(), FileError>;
    /// Free bytes for this user.
    fn free_space(&self) -> Result<u64, FileError>;
}

/// An unfinished file.
pub trait PartialFile: Send + Sync {
    /// Its size now.
    fn size(&self) -> Result<u64, FileError>;
    /// Up to `max` bytes from `offset`; empty at the end.
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, FileError>;
    /// Write all of `data` at `offset`.
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), FileError>;
    /// The file is complete: make it durable and give it its name. **Must not replace anything**:
    /// if the name is taken, it gets a number (11 §11.6). Returns the name it got.
    fn finish(&self, name: &str) -> Result<String, FileError>;
}

/// A file to send: opened again for each request, and closed after it.
pub trait FileSource: Send + Sync {
    /// Open it. Anything but a regular file is [`FileError::WrongKind`].
    fn open(&self) -> Result<Arc<dyn OpenFile>, FileError>;
}

/// A file opened for sending.
pub trait OpenFile: Send + Sync {
    /// What it is now.
    fn info(&self) -> Result<FileInfo, FileError>;
    /// Up to `max` bytes from `offset`; empty at the end.
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, FileError>;
}

/// Name, size and state of a file to send.
#[derive(Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// Its name, without a path.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// Changes whenever the content may have changed (time of change and the like).
    pub stamp: String,
}

impl fmt::Debug for FileInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileInfo")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
