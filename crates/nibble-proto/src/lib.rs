// SPDX-License-Identifier: GPL-3.0-or-later
//! Wire types (prost), varint framing codec and size limits. No I/O.
//!
//! Layers, bottom up:
//! - [`v1`]: the prost types generated from `proto/nibble/v1` (`cargo xtask proto`).
//! - [`frame`]: `frame = varint(len) || body` with per-stream caps (docs/protocol/03 §3.6). An
//!   incremental [`FrameDecoder`] for bytes that arrive in arbitrary chunks, and an encoder.
//! - [`message`]: framing + protobuf decoding + the structural checks whose failure is fatal for
//!   the stream, per top-level message ([`ControlReader`], [`PairReader`],
//!   [`StreamHeaderReader`]).
//! - [`validate`]: the per-message value checks of docs/protocol/04 whose failure is *not* fatal
//!   (the caller picks the reply: `ClipAck{INVALID}`, `Error{BAD_REQUEST}`, `PairReject`, ...).
//! - [`limits`]: the numeric limits of docs/protocol/07 §7.1 that this layer needs.
//!
//! Session rules (which message is allowed when), sync semantics and crypto live in other crates.
//! Neither errors nor the `Debug` output of messages that carry clipboard data, content hashes,
//! MACs or discovery keys show those bytes (07 §7.6).
#![forbid(unsafe_code)]

pub mod frame;
pub mod limits;
pub mod message;
mod redact;
pub mod validate;

/// Generated prost types of package `nibble.v1` (docs/protocol/04).
#[allow(missing_docs, clippy::all, clippy::pedantic, rustdoc::all)]
pub mod v1 {
    include!("gen/nibble.v1.rs");
}

pub use frame::{FrameDecoder, FrameError, FrameTooLarge};
pub use message::{
    ControlReader, MessageError, MessageReader, PairReader, ReadError, StreamHeaderReader,
    WireMessage,
};
