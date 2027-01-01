// SPDX-License-Identifier: GPL-3.0-or-later
//! `Envelope`s on the control stream: framing, decode, `check`, structural validation.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_fuzz::readers::{check_envelope, message_reader};
use nibble_proto::v1::Envelope;

fuzz_target!(|data: &[u8]| message_reader::<Envelope>(data, check_envelope));
