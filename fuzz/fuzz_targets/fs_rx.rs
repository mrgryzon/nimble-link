// SPDX-License-Identifier: GPL-3.0-or-later
//! `FS_RPC` streams (11 §11.9): what comes from a device that looks into our shared folders, and
//! what comes back from one that shares. `[side][chunk seed][stream]`. No panic; a request passes the
//! check only with names that cannot leave the folder; a list keeps at most 10000 entries, all of
//! them checked, and is complete only with an end.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_proto::limits::{MAX_FS_DEPTH, MAX_FS_ENTRIES};
use nibble_proto::validate;
use nibble_transport::fs::{FsListRx, FsRequestRx};

fn harmless(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0', '\n'])
}

fuzz_target!(|data: &[u8]| {
    let [side, seed, stream @ ..] = data else {
        return;
    };
    if *side == 0 {
        let mut rx = FsRequestRx::new();
        for c in nibble_fuzz::chunks(*seed, stream) {
            if rx.feed(c).is_err() {
                return;
            }
        }
        if let Ok(r) = rx.finish()
            && validate::fs_request(&r)
        {
            assert!(r.path.len() <= MAX_FS_DEPTH);
            assert!(r.path.iter().all(|n| harmless(n)));
            assert!(r.folder != 0 || (r.path.is_empty() && !r.read));
            assert!(!r.read || !r.path.is_empty());
        }
        return;
    }
    let top = *side == 1;
    let mut rx = FsListRx::new(top);
    // Often enough to reach the bound on entries.
    for _ in 0..(*side).max(1) {
        for c in nibble_fuzz::chunks(*seed, stream) {
            match rx.feed(c) {
                Ok(false) => {}
                Ok(true) => {
                    assert!(rx.finish().is_ok_and(|l| l.more));
                    return;
                }
                Err(_) => return,
            }
        }
    }
    if let Ok(l) = rx.finish() {
        assert!(l.entries.len() <= MAX_FS_ENTRIES);
        for e in &l.entries {
            assert!(harmless(&e.name));
            assert!(!top || e.folder != 0);
        }
    }
});
