// SPDX-License-Identifier: GPL-3.0-or-later
//! Test-vector loader and runner, fake clipboard, in-process N-peer harness and raw attacker
//! (a dev-only crate).
//!
//! - [`vectors`]: loads every `testvectors/*.json` and runs each vector through the real code.
//! - [`harness`]: N `nibble-core` instances on loopback with fake clipboards.
//! - [`raw`]: a scripted QUIC client for malicious-peer tests.
#![forbid(unsafe_code)]

pub mod harness;
pub mod raw;
pub mod vectors;
