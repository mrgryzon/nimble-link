// SPDX-License-Identifier: GPL-3.0-or-later
//! Property tests of the framing codec: round trips in random chunkings, and random input never
//! panics, never buffers above the cap and gives the same result however it is chunked.

use bytes::BytesMut;
use nibble_proto::frame::encode_frame;
use nibble_proto::limits::{CONTROL_FRAME_CAP, PAIRING_FRAME_CAP, STREAM_HEADER_FRAME_CAP};
use nibble_proto::v1::{DeviceInfoUpdate, Envelope, Ping, envelope};
use nibble_proto::{ControlReader, FrameDecoder, FrameError, PairReader, WireMessage};
use proptest::prelude::*;

fn caps() -> impl Strategy<Value = u32> {
    prop_oneof![
        Just(STREAM_HEADER_FRAME_CAP),
        Just(PAIRING_FRAME_CAP),
        Just(CONTROL_FRAME_CAP),
        0u32..300,
    ]
}

/// Split `data` at the given (sorted, deduplicated) cut points.
fn chunks<'a>(data: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
    let mut points: Vec<usize> = cuts.iter().map(|c| c % (data.len() + 1)).collect();
    points.sort_unstable();
    points.dedup();
    let mut out = Vec::new();
    let mut start = 0;
    for p in points {
        out.push(&data[start..p]);
        start = p;
    }
    out.push(&data[start..]);
    out
}

#[derive(Debug, PartialEq)]
struct Run {
    frames: Vec<Vec<u8>>,
    end: Result<(), FrameError>,
}

/// Decode `pieces` with `decode` (slice API) or `decode_buf`, checking the buffer bounds after
/// every call.
fn run(cap: u32, pieces: &[&[u8]], use_buf: bool, fin: bool) -> Run {
    let mut dec = FrameDecoder::new(cap);
    let mut frames = Vec::new();
    let mut buf = BytesMut::new();
    for piece in pieces {
        let mut input = *piece;
        if use_buf {
            buf.extend_from_slice(piece);
        }
        loop {
            let r = if use_buf {
                dec.decode_buf(&mut buf)
            } else {
                dec.decode(&mut input)
            };
            assert!(dec.allocated() <= cap as usize, "allocated above cap");
            assert!(dec.buffered() <= cap as usize, "buffered above cap");
            match r {
                Ok(Some(f)) => {
                    assert!(f.len() <= cap as usize);
                    frames.push(f.to_vec());
                }
                Ok(None) => break,
                Err(e) => {
                    return Run {
                        frames,
                        end: Err(e),
                    };
                }
            }
        }
    }
    let end = if fin { dec.finish() } else { Ok(()) };
    Run { frames, end }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn round_trip_any_chunking(
        cap in caps(),
        bodies in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..400), 0..8),
        cuts in prop::collection::vec(any::<usize>(), 0..16),
        use_buf in any::<bool>(),
    ) {
        let bodies: Vec<Vec<u8>> = bodies
            .into_iter()
            .map(|mut b| { b.truncate(cap as usize); b })
            .collect();
        let mut wire = Vec::new();
        for b in &bodies {
            encode_frame(b, cap, &mut wire).unwrap();
        }
        let got = run(cap, &chunks(&wire, &cuts), use_buf, true);
        prop_assert_eq!(got, Run { frames: bodies, end: Ok(()) });
    }

    #[test]
    fn random_bytes_never_panic_and_chunking_does_not_matter(
        cap in caps(),
        data in prop::collection::vec(any::<u8>(), 0..600),
        cuts in prop::collection::vec(any::<usize>(), 0..16),
        use_buf in any::<bool>(),
        fin in any::<bool>(),
    ) {
        let whole = run(cap, &[&data], false, fin);
        let split = run(cap, &chunks(&data, &cuts), use_buf, fin);
        prop_assert_eq!(whole, split);
    }

    /// A random length prefix is accepted iff it is minimal and <= cap; an oversize one is
    /// rejected after at most 3 bytes for every v1 cap.
    #[test]
    fn prefix_checks(len in any::<u64>(), cap in caps(), pad in 0usize..3) {
        let mut prefix = Vec::new();
        nibble_proto::frame::encode_varint(len, &mut prefix);
        prefix.extend(std::iter::repeat_n(0u8, pad));
        let mut dec = FrameDecoder::new(cap);
        let mut input = &prefix[..];
        let r = dec.decode(&mut input);
        let consumed = prefix.len() - input.len();
        if len > u64::from(cap) {
            prop_assert!(
                matches!(r, Err(FrameError::FrameTooLarge { .. })),
                "len {len} cap {cap}: {r:?}"
            );
            if cap <= CONTROL_FRAME_CAP {
                prop_assert!(consumed <= 3);
            }
            prop_assert_eq!(dec.allocated(), 0);
        } else {
            prop_assert!(r.is_ok());
        }
    }

    #[test]
    fn control_reader_random_bytes(data in prop::collection::vec(any::<u8>(), 0..2000)) {
        let mut r = ControlReader::new();
        let mut input = &data[..];
        while let Ok(Some(_)) = r.read(&mut input) {}
        let mut r = PairReader::new();
        let mut input = &data[..];
        while let Ok(Some(_)) = r.read(&mut input) {}
    }

    #[test]
    fn envelope_round_trip(
        msgs in prop::collection::vec((any::<u64>(), any::<u64>(), ".{0,20}"), 0..10),
        cuts in prop::collection::vec(any::<usize>(), 0..16),
    ) {
        let envs: Vec<Envelope> = msgs
            .into_iter()
            .map(|(id, nonce, name)| Envelope {
                msg_id: id,
                body: Some(if nonce % 2 == 0 {
                    envelope::Body::Ping(Ping { nonce })
                } else {
                    envelope::Body::DeviceInfo(DeviceInfoUpdate { display_name: name })
                }),
            })
            .collect();
        let mut wire = BytesMut::new();
        for e in &envs {
            e.encode_frame(&mut wire).unwrap();
        }
        let mut r = ControlReader::new();
        let mut got = Vec::new();
        for mut piece in chunks(&wire, &cuts) {
            while let Some(e) = r.read(&mut piece).unwrap() {
                got.push(e);
            }
        }
        r.finish().unwrap();
        prop_assert_eq!(got, envs);
    }
}
