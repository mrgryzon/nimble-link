// SPDX-License-Identifier: GPL-3.0-or-later
//! The receive path and the engine: arbitrary offers (structured or raw `ClipOffer` bytes),
//! receiver state and event sequences. No panic; foreign or reflected offers are never applied;
//! only own items are ever offered or served.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_fuzz::scenario::{Scenario, run};

fuzz_target!(|scenario: Scenario| run(&scenario));
