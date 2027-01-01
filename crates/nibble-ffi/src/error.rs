// SPDX-License-Identifier: GPL-3.0-or-later

use nibble_core::{CoreError, SecretError};

/// Errors of [`crate::NibbleCore`]: the `CoreError` cases, plus bad arguments at this boundary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("data directory: {detail}")]
    DataDir { detail: String },
    #[error("the data directory is in use by another instance")]
    DataDirInUse,
    #[error("{detail}")]
    Secrets { detail: String },
    #[error("the stored identity is invalid")]
    Identity,
    #[error("runtime: {detail}")]
    Runtime { detail: String },
    /// The kind of error only; the link itself is never echoed.
    #[error("not a valid pairing link ({detail})")]
    InvalidLink { detail: String },
    /// What was typed is not 8 digits; it is never echoed.
    #[error("not a pairing code (expected 8 digits)")]
    InvalidCode,
    #[error("this is this device's own pairing link")]
    OwnLink,
    #[error("a pairing attempt is already running")]
    PairingBusy,
    #[error("the core is not running")]
    NotRunning,
    #[error("no such peer")]
    UnknownPeer,
    #[error("not a valid device ID")]
    InvalidDeviceId,
    #[error("not a valid address")]
    InvalidAddress,
    #[error("invalid setting: {detail}")]
    InvalidSetting { detail: String },
    /// A waiting item was taken, discarded, replaced by a newer one, or its time was over.
    #[error("the item is not there any more")]
    UnknownClip,
    #[error("files are not supported here")]
    FilesUnsupported,
    #[error("1 to 128 files can be sent at once")]
    FileCount,
    /// The folder for received files cannot be used.
    #[error("the folder cannot be used: {detail}")]
    FileFolder { detail: String },
}

impl From<CoreError> for FfiError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::DataDir(detail) => Self::DataDir { detail },
            CoreError::DataDirInUse => Self::DataDirInUse,
            CoreError::Secrets(e) => Self::from(e),
            CoreError::Identity => Self::Identity,
            CoreError::Runtime(detail) => Self::Runtime { detail },
            CoreError::InvalidLink(detail) => Self::InvalidLink {
                detail: detail.to_owned(),
            },
            CoreError::InvalidCode => Self::InvalidCode,
            CoreError::OwnLink => Self::OwnLink,
            CoreError::PairingBusy => Self::PairingBusy,
            CoreError::NotRunning => Self::NotRunning,
            CoreError::UnknownPeer => Self::UnknownPeer,
            CoreError::InvalidAddress => Self::InvalidAddress,
            CoreError::InvalidSetting(detail) => Self::InvalidSetting {
                detail: detail.to_owned(),
            },
            CoreError::UnknownClip => Self::UnknownClip,
            CoreError::FilesUnsupported => Self::FilesUnsupported,
            CoreError::FileCount => Self::FileCount,
            CoreError::FileFolder(e) => Self::FileFolder {
                detail: e.to_string(),
            },
        }
    }
}

impl From<SecretError> for FfiError {
    fn from(e: SecretError) -> Self {
        Self::Secrets {
            detail: e.to_string(),
        }
    }
}

/// What a callback implemented by the app fails with. An exception of any other type arrives as
/// this too; its text is dropped, because it could hold a secret or clipboard text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CallbackError {
    #[error("the platform callback failed")]
    Failed,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for CallbackError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed
    }
}
