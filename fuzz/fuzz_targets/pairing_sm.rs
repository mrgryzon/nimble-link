// SPDX-License-Identifier: GPL-3.0-or-later
//! The pairing state machines (responder window and flow, initiator flow) driven by arbitrary
//! event sequences in the `nibble-core` simulation: no panic, `s` single use, at most one
//! success per window, nothing stored without valid MACs on both sides, nothing identifying
//! before the MAC check.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_fuzz::pairing::{PairingScenario, run};

fuzz_target!(|scenario: PairingScenario| run(&scenario));
