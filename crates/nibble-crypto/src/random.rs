// SPDX-License-Identifier: GPL-3.0-or-later
//! Random bytes from the system CSPRNG (aws-lc-rs `SystemRandom`, seeded by the OS).

use aws_lc_rs::rand::{SecureRandom, SystemRandom};

/// 16 random bytes, for example the ID of an offer of files.
pub fn random_id() -> [u8; 16] {
    let mut id = [0; 16];
    fill_random(&mut id);
    id
}

/// Fill `out` with random bytes. A failing system RNG is not recoverable: panic.
pub(crate) fn fill_random(out: &mut [u8]) {
    SystemRandom::new()
        .fill(out)
        .expect("system random number generator failed");
}
