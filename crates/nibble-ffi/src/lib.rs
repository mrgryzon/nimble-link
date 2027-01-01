// SPDX-License-Identifier: GPL-3.0-or-later
//! UniFFI wrapper around nibble-core for the Android app: a thin mapping of types, no logic.
//!
//! The Kotlin bindings are committed: run `cargo xtask bindings` after changing an export.
//!
//! Every [`NibbleCore`] method is non-blocking except two: the constructor (file I/O) and
//! [`NibbleCore::flush`] (waits for the queued commands). Events arrive on the [`CoreListener`]
//! from the core's event thread. Dropping the object never blocks.
#![forbid(unsafe_code)]

mod error;
mod events;
mod files;
mod foreign;
mod node;
mod share;
mod types;

pub use error::{CallbackError, FfiError};
pub use events::*;
pub use files::*;
pub use foreign::{CoreListener, PlatformHooks, SecretStore};
pub use node::NibbleCore;
pub use share::*;
pub use types::*;

uniffi::setup_scaffolding!();

/// The largest image that is sent or received, in bytes.
#[uniffi::export]
pub fn max_image_bytes() -> u64 {
    nibble_core::DEFAULT_MAX_IMAGE_BYTES
}

/// The name under which a received file is stored at the `number`th try (0: without one), in
/// at most `max_bytes` (11 §11.6). For names that the core handed to the storage.
#[uniffi::export]
pub fn stored_file_name(name: String, number: u32, max_bytes: u32) -> String {
    nibble_core::stored_name(&name, number, max_bytes as usize)
}

/// Version of the Rust library.
#[uniffi::export]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}
