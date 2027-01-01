// SPDX-License-Identifier: GPL-3.0-or-later
//! Every message type of `proto/nibble/v1`: `[type selector, body...]`; decode, re-encode,
//! decode again, expect equal values and a stable second encoding.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_proto::message::{MESSAGE_NAMES, reencode_by_name};

fuzz_target!(|data: &[u8]| {
    let [sel, body @ ..] = data else {
        return;
    };
    let name = MESSAGE_NAMES[usize::from(*sel) % MESSAGE_NAMES.len()];
    let Some(Ok(first)) = reencode_by_name(name, body) else {
        return;
    };
    // The re-encoding decodes again (through the same checks) and re-encodes to the same
    // bytes: prost output is deterministic for a given value.
    let second = reencode_by_name(name, &first)
        .expect("known name")
        .expect("re-encoded message decodes");
    assert_eq!(first, second, "{name}");
});
