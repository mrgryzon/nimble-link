// SPDX-License-Identifier: GPL-3.0-or-later
//! Frame decoder (03 §3.6): arbitrary bytes, chunking and cap; never panics, never holds more
//! than the cap, chunking-independent, accepted frames re-encode to the consumed bytes.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| nibble_fuzz::readers::frame_decoder(data));
