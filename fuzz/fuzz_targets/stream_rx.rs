// SPDX-License-Identifier: GPL-3.0-or-later
//! Stream reassembly and pull verification (03 §3.7): the sans-I/O receiver of one incoming
//! non-control stream, fed arbitrary chunks against an arbitrary session context. No panic;
//! never more buffered than the header cap (before the header) or the expected size (after);
//! `Complete` only with the exact size and a matching content hash. For a `FILE` stream: never more passed on
//! than the expected size, and complete only with exactly that and 32 bytes more.
#![no_main]

use std::collections::BTreeMap;

use arbitrary::Arbitrary;
use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use nibble_crypto::content_hash;
use nibble_proto::limits::STREAM_HEADER_FRAME_CAP;
use nibble_proto::message::WireMessage;
use nibble_proto::v1::StreamHeader;
use nibble_transport::PullExpect;
use nibble_transport::event::PullResult;
use nibble_transport::stream_rx::{
    FileSlot, IncomingStream, Outcome, PullSlot, Step, StreamContext,
};

const MIME: &str = "text/plain;charset=utf-8";
const IMAGE_MIME: &str = "image/png";

#[derive(Debug, Arbitrary)]
struct Slot {
    /// Offered content (taken as UTF-8, lossy, so most slots have a valid hash).
    text: Vec<u8>,
    /// Announced size differs from the content length by this much.
    size_skew: i8,
    taken: bool,
    /// The content as it is, as an image.
    image: bool,
}

#[derive(Debug, Arbitrary)]
enum Head {
    /// Arbitrary bytes as the header.
    Raw(Vec<u8>),
    /// A well-formed header.
    Built {
        kind: u8,
        id_slot: u8,
        size_skew: i8,
        use_slot_size: bool,
    },
}

#[derive(Debug, Arbitrary)]
enum End {
    Fin,
    Reset(u64),
    /// The stream is left open.
    Open,
}

#[derive(Debug, Arbitrary)]
struct Input {
    pull_negotiated: bool,
    /// Expected size of the file pull (its ID is 9), and whether a stream has it already.
    file: Option<(u16, bool)>,
    slots: Vec<Slot>,
    head: Head,
    /// Payload bytes: the target slot's content when `payload_ok`, else `junk`.
    payload_ok: bool,
    junk: Vec<u8>,
    extra: Vec<u8>,
    chunk_seed: u8,
    end: End,
}

struct Ctx {
    pull: bool,
    slots: BTreeMap<u64, PullSlot>,
    file: Option<FileSlot>,
}

impl StreamContext for Ctx {
    fn pull_negotiated(&self) -> bool {
        self.pull
    }
    fn pull(&self, id: u64) -> Option<PullSlot> {
        self.slots.get(&id).cloned()
    }
    fn files_negotiated(&self) -> bool {
        self.file.is_some()
    }
    fn file_pull(&self) -> Option<FileSlot> {
        self.file
    }
}

fn skew(n: u64, d: i8) -> u64 {
    n.saturating_add_signed(i64::from(d))
}

fuzz_target!(|input: Input| {
    let mut slots = BTreeMap::new();
    let mut contents = BTreeMap::new();
    for (i, s) in input.slots.iter().take(8).enumerate() {
        let (mime, data) = if s.image {
            (IMAGE_MIME, s.text.clone())
        } else {
            (
                MIME,
                String::from_utf8_lossy(&s.text).into_owned().into_bytes(),
            )
        };
        let Ok(hash) = content_hash(mime, &data) else {
            continue;
        };
        let id = i as u64;
        slots.insert(
            id,
            PullSlot {
                expect: PullExpect {
                    mime: mime.into(),
                    size: skew(data.len() as u64, s.size_skew),
                    hash,
                },
                taken: s.taken,
            },
        );
        contents.insert(id, data);
    }
    let ctx = Ctx {
        pull: input.pull_negotiated,
        slots,
        file: input.file.map(|(size, taken)| FileSlot {
            transfer_id: 9,
            size: size.into(),
            taken,
        }),
    };

    let mut bytes = Vec::new();
    let mut target = None;
    match &input.head {
        Head::Raw(raw) => bytes.extend_from_slice(raw),
        Head::Built {
            kind,
            id_slot,
            size_skew,
            use_slot_size,
        } => {
            let id = u64::from(*id_slot % 10);
            let file = ctx.file.filter(|f| f.transfer_id == id).map(|f| f.size);
            let size = match (ctx.slots.get(&id), use_slot_size) {
                (None, true) if file.is_some() => file.unwrap_or_default(),
                (Some(s), true) => s.expect.size,
                (Some(s), false) => skew(s.expect.size, *size_skew),
                (None, _) => u64::from(*id_slot),
            };
            let h = StreamHeader {
                // 1 is CLIP_PAYLOAD, 2 is FILE; other values exercise unknown kinds.
                kind: i32::from(*kind % 4),
                transfer_id: id,
                size,
            };
            let mut b = BytesMut::new();
            if h.encode_frame(&mut b).is_ok() {
                bytes.extend_from_slice(&b);
                target = Some(id);
            }
        }
    }
    if input.payload_ok
        && let Some(c) = target.and_then(|id| contents.get(&id))
    {
        bytes.extend_from_slice(c);
    } else {
        bytes.extend_from_slice(&input.junk);
    }
    bytes.extend_from_slice(&input.extra);

    let file_size = ctx.file.map_or(0, |f| f.size);
    let mut stream = IncomingStream::new();
    let mut decided = None;
    for chunk in nibble_fuzz::chunks(input.chunk_seed, &bytes) {
        let before = stream.buffered();
        let step = stream.feed(chunk, &ctx);
        assert!(stream.file_bytes() <= file_size, "more than the file");
        match step {
            Step::More => {
                let b = stream.buffered();
                // Before the header: at most one header frame (cap + 1 length byte). After:
                // at most the expected size of the one accepted slot.
                let max = ctx
                    .slots
                    .values()
                    .map(|s| s.expect.size as usize)
                    .max()
                    .unwrap_or(0)
                    .max(STREAM_HEADER_FRAME_CAP as usize + 1);
                assert!(b <= max, "buffered {b} (before {before}) above {max}");
            }
            Step::Done(o) => {
                decided = Some(o);
                break;
            }
        }
    }
    if decided.is_none() {
        let step = match input.end {
            End::Fin => Some(stream.fin()),
            End::Reset(c) => Some(stream.reset(c)),
            End::Open => None,
        };
        if let Some(Step::Done(o)) = step {
            decided = Some(o);
        }
    }

    if let Some(Outcome::FileFinished(Ok(hash))) = &decided {
        assert_eq!(stream.file_bytes(), file_size);
        assert!(bytes.windows(32).any(|w| w == hash));
    }
    if let Some(Outcome::Finished(PullResult::Ok(data))) = decided {
        // Complete: some slot must match both the length and the hash.
        let ok = ctx.slots.values().any(|s| {
            s.expect.size == data.len() as u64
                && content_hash(&s.expect.mime, &data).is_ok_and(|h| h == s.expect.hash)
        });
        assert!(ok, "complete without a matching size and hash");
    }
});
