// SPDX-License-Identifier: GPL-3.0-or-later
//! Large text end to end. Up to the inline limit (16 KiB) the text travels in the
//! offer; above it, through a pull stream (05 §5.6) up to the 1 MiB send limit. Bytes arrive
//! exactly, including multi-byte characters. (`nibble-core/tests/core_e2e.rs` also covers
//! 16 KiB + 1, 200 KiB and 1 MiB between two desktop cores.)

use nibble_core::{DeviceKind, LocalClip, SkipReason, SubmitResult};
use nibble_testkit::harness::{Net, pair};

/// `size` bytes of valid UTF-8 mixing 1, 2, 3 and 4 byte characters.
fn text_of(size: usize, salt: usize) -> String {
    let alphabet = ['a', 'ß', '€', '😀', 'Z', '\n', ' ', 'é'];
    let mut s = String::with_capacity(size);
    let mut k = salt;
    while s.len() < size {
        let c = alphabet[k % alphabet.len()];
        if s.len() + c.len_utf8() > size {
            s.push('x');
        } else {
            s.push(c);
        }
        k = k.wrapping_mul(31).wrapping_add(7);
    }
    assert_eq!(s.len(), size);
    s
}

#[test]
fn sizes_up_to_the_limit_arrive_intact_via_inline_or_pull() {
    // A phone and a PC, in both directions.
    let net = Net::new(&[DeviceKind::Desktop, DeviceKind::Phone]);
    let (a, b) = (&net.peers[0], &net.peers[1]);
    pair(a, b);
    let mut expected_pulls = [0u64; 2];
    for (i, (size, pulled)) in [
        (16 * 1024, false),
        (16 * 1024 + 1, true),
        (256 * 1024, true),
        (1 << 20, true),
    ]
    .into_iter()
    .enumerate()
    {
        for (from, to, dir) in [(a, b, 0usize), (b, a, 1)] {
            let text = text_of(size, i + dir);
            assert_eq!(from.copy(&text), SubmitResult::Queued, "{size}");
            let w = to.wait_clipboard(&text);
            assert_eq!(w.text.len(), size);
            assert_eq!(w.from, from.id());
            if pulled {
                expected_pulls[dir] += 1;
            }
            assert_eq!(
                from.counters(to.id()).pulls_served,
                expected_pulls[dir],
                "{size} bytes, direction {dir}: pull streams served"
            );
        }
    }
    // Over the send limit: refused locally, the caller is told, nothing is offered.
    let too_big = "x".repeat((1 << 20) + 1);
    assert_eq!(
        a.core().submit_local_clip(LocalClip::text(too_big)),
        SubmitResult::Skipped(SkipReason::TooLarge {
            size: (1 << 20) + 1
        })
    );
}
