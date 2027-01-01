// SPDX-License-Identifier: GPL-3.0-or-later
//! `PairEnvelope`s on the pairing stream: framing, decode, structural validation.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_fuzz::readers::{check_pair, message_reader};
use nibble_proto::v1::PairEnvelope;

fuzz_target!(|data: &[u8]| message_reader::<PairEnvelope>(data, check_pair));
