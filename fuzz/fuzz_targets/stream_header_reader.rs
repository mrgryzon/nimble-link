// SPDX-License-Identifier: GPL-3.0-or-later
//! The `StreamHeader` that opens every non-control stream.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_fuzz::readers::{check_stream_header, message_reader};
use nibble_proto::v1::StreamHeader;

fuzz_target!(|data: &[u8]| message_reader::<StreamHeader>(data, check_stream_header));
