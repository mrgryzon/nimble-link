// SPDX-License-Identifier: GPL-3.0-or-later
//! Framing and per-stream message reading (docs/protocol/03 §3.6, 04).

use bytes::{Bytes, BytesMut};
use nibble_proto::frame::{encode_frame, varint_len};
use nibble_proto::v1::{envelope, pair_envelope};
use nibble_proto::{FrameDecoder, FrameError, MessageReader, ReadError, WireMessage, validate};

use crate::{CAPS, chunks};

/// Outcome of feeding a whole stream to a decoder.
type FrameRun = (Vec<Bytes>, Option<FrameError>, usize);

fn assert_bounded(dec: &FrameDecoder) {
    let cap = dec.cap() as usize;
    assert!(dec.buffered() <= cap, "buffered above cap");
    assert!(dec.allocated() <= cap, "allocated above cap");
    assert!(
        dec.buffered() <= dec.allocated(),
        "buffered above allocation"
    );
}

/// Feed `chunks` through `decode`, collecting frames, the first error and the bytes consumed.
fn run_slices(dec: &mut FrameDecoder, pieces: &[&[u8]]) -> FrameRun {
    let mut frames = Vec::new();
    let mut consumed = 0;
    for piece in pieces {
        let mut input: &[u8] = piece;
        loop {
            let before = input.len();
            let res = dec.decode(&mut input);
            consumed += before - input.len();
            assert_bounded(dec);
            match res {
                Ok(Some(f)) => {
                    assert!(f.len() <= dec.cap() as usize, "frame above cap");
                    frames.push(f);
                }
                Ok(None) => break,
                Err(e) => {
                    // Sticky: the same error again, nothing more consumed.
                    let mut more: &[u8] = &[0x01, 0xff];
                    assert_eq!(dec.decode(&mut more), Err(e));
                    assert_eq!(more.len(), 2);
                    assert_eq!(dec.finish(), Err(e));
                    return (frames, Some(e), consumed);
                }
            }
        }
    }
    (frames, None, consumed)
}

fn run_buf(dec: &mut FrameDecoder, pieces: &[&[u8]]) -> FrameRun {
    let mut frames = Vec::new();
    let mut buf = BytesMut::new();
    let mut consumed = 0;
    for piece in pieces {
        buf.extend_from_slice(piece);
        loop {
            let before = buf.len();
            let res = dec.decode_buf(&mut buf);
            consumed += before - buf.len();
            assert_bounded(dec);
            match res {
                Ok(Some(f)) => frames.push(f),
                Ok(None) => break,
                Err(e) => return (frames, Some(e), consumed),
            }
        }
    }
    (frames, None, consumed)
}

/// `[cap selector, chunk seed, stream...]`: decode with arbitrary chunking and compare with the
/// one-shot result; re-encode every frame and compare with the input; check the memory bound.
pub fn frame_decoder(data: &[u8]) {
    let [cap_sel, seed, stream @ ..] = data else {
        return;
    };
    let cap = CAPS[usize::from(*cap_sel) % CAPS.len()];
    let pieces = chunks(*seed, stream);

    let mut dec = FrameDecoder::new(cap);
    let (frames, err, consumed) = run_slices(&mut dec, &pieces);

    // Chunking must not change the result.
    let mut whole = FrameDecoder::new(cap);
    let (w_frames, w_err, w_consumed) = run_slices(&mut whole, &[stream]);
    assert_eq!(frames, w_frames);
    assert_eq!(err, w_err);
    assert_eq!(consumed, w_consumed);

    // The BytesMut entry point agrees with the slice one.
    let mut dec_buf = FrameDecoder::new(cap);
    let (b_frames, b_err, b_consumed) = run_buf(&mut dec_buf, &pieces);
    assert_eq!(frames, b_frames);
    assert_eq!(err, b_err);
    assert_eq!(consumed, b_consumed);

    // Accepted frames use minimal prefixes, so re-encoding gives the consumed input back.
    let mut reenc = Vec::new();
    for f in &frames {
        encode_frame(f, cap, &mut reenc).expect("decoded frame is within the cap");
    }
    let frame_bytes: usize = frames
        .iter()
        .map(|f| varint_len(f.len() as u64) + f.len())
        .sum();
    assert_eq!(reenc.len(), frame_bytes);
    assert_eq!(reenc[..], stream[..reenc.len()]);

    // End of stream: truncation iff we stopped inside a frame.
    match err {
        Some(e) => assert_eq!(dec.finish(), Err(e)),
        None => assert_eq!(dec.finish().is_ok(), dec.at_boundary()),
    }
}

/// Read every message of `M` in `stream`, chunked by `seed`; returns the messages and whether
/// the reader failed.
fn read_all<M: WireMessage + Clone>(seed: u8, stream: &[u8]) -> (Vec<M>, Option<ReadError>, usize) {
    let mut reader = MessageReader::<M>::new();
    let mut msgs = Vec::new();
    let mut consumed = 0;
    for piece in chunks(seed, stream) {
        let mut input: &[u8] = piece;
        loop {
            let before = input.len();
            let res = reader.read(&mut input);
            consumed += before - input.len();
            assert_bounded(reader.frames());
            match res {
                Ok(Some(m)) => msgs.push(m),
                Ok(None) => break,
                Err(e) => return (msgs, Some(e), consumed),
            }
        }
    }
    (msgs, None, consumed)
}

/// `[chunk seed, stream...]` read as the messages of stream kind `M`: no panic, the same result
/// for any chunking and for `read_buf`, Debug and `kind()` never panic, and every message
/// survives encode → decode. `extra` runs the structural validation of the message type.
pub fn message_reader<M>(data: &[u8], extra: impl Fn(&M))
where
    M: WireMessage + Clone + PartialEq + std::fmt::Debug,
{
    let [seed, stream @ ..] = data else {
        return;
    };
    let (msgs, err, consumed) = read_all::<M>(*seed, stream);
    let (w_msgs, w_err, w_consumed) = read_all::<M>(0, stream);
    assert_eq!(msgs, w_msgs);
    assert_eq!(err, w_err);
    assert_eq!(consumed, w_consumed);

    // read_buf: feed the stream in the same pieces.
    let mut reader = MessageReader::<M>::new();
    let mut buf = BytesMut::new();
    let mut b_msgs = Vec::new();
    let mut b_err = None;
    'outer: for piece in chunks(*seed, stream) {
        buf.extend_from_slice(piece);
        loop {
            match reader.read_buf(&mut buf) {
                Ok(Some(m)) => b_msgs.push(m),
                Ok(None) => break,
                Err(e) => {
                    b_err = Some(e);
                    break 'outer;
                }
            }
        }
    }
    assert_eq!(msgs, b_msgs);
    assert_eq!(err, b_err);

    if let Some(e) = &err {
        let _ = (format!("{e} {e:?}"), e.kind());
        if matches!(e, ReadError::Frame(_)) {
            assert!(reader.finish().is_err());
        }
    }
    for m in &msgs {
        let _ = format!("{m:?}");
        extra(m);
        // Round trip through our own encoder. `check` is what the reader applied, so it holds.
        let mut out = BytesMut::new();
        m.encode_frame(&mut out)
            .expect("a decoded message fits its frame cap");
        let mut input: &[u8] = &out;
        let again = MessageReader::<M>::new()
            .read(&mut input)
            .expect("re-encoded message decodes")
            .expect("one whole frame");
        assert_eq!(&again, m);
        assert!(input.is_empty());
    }
}

/// Structural validation of every message an `Envelope` can carry (04 §4.4, 02 §2.4).
pub fn check_envelope(env: &nibble_proto::v1::Envelope) {
    match &env.body {
        Some(envelope::Body::ClipOffer(o)) => {
            if let Err(e) = validate::clip_offer(o) {
                let _ = (format!("{e} {e:?}"), e.has_valid_id());
            }
            let _ = validate::sensitivity(o.sensitivity);
            let _ = validate::clip_source(o.source);
            let _ = validate::ttl_seconds(o.ttl_seconds);
        }
        Some(envelope::Body::ClipRequest(r)) => {
            let _ = validate::clip_request(r);
        }
        Some(envelope::Body::FileOffer(o)) => {
            if let Err(e) = validate::file_offer(o) {
                let _ = format!("{e} {e:?}");
            } else {
                assert!(o.files.iter().all(|f| !f.name.contains(['/', '\0'])));
            }
        }
        Some(envelope::Body::DiscKey(u)) => {
            let _ = validate::discovery_key_update(u);
        }
        Some(envelope::Body::Hello(h)) => {
            let l = validate::EffectiveLimits::from_wire(h.limits.as_ref());
            assert!(l.max_clip_bytes > 0 && l.max_offer_rate > 0 && l.max_offer_burst > 0);
            assert!(
                (nibble_proto::limits::receive::MIN_MAX_INLINE_BYTES
                    ..=nibble_proto::limits::receive::MAX_MAX_INLINE_BYTES)
                    .contains(&l.max_inline_bytes)
            );
            let _ = validate::truncate_utf8(&h.display_name, nibble_proto::limits::MAX_NAME_BYTES);
        }
        _ => {}
    }
}

/// Structural validation of the pairing messages (02 §2.4, §2.7), and the PAKE on any share that
/// passes it.
pub fn check_pair(env: &nibble_proto::v1::PairEnvelope) {
    match &env.body {
        Some(pair_envelope::Body::Req(r)) => {
            if let Err(e) = validate::pair_request(r) {
                let _ = (e.reject_reason(), format!("{e}"));
            }
            if validate::code_request(r).is_ok() {
                let key = nibble_crypto::Identity::from_secret_bytes(&[1; 32])
                    .expect("a key")
                    .public_key();
                let code = nibble_crypto::PairingCode::parse("12345678").expect("8 digits");
                let binding = nibble_crypto::ChannelBinding::from_bytes([2; 32]);
                let _ = nibble_crypto::code_respond(&code, &binding, &key, &key, &r.share);
            }
        }
        Some(pair_envelope::Body::Acc(a)) => {
            let _ = validate::pair_accept(a);
        }
        Some(pair_envelope::Body::Share(s)) => {
            let _ = validate::pair_share(s);
        }
        Some(pair_envelope::Body::Confirm(c)) => {
            let _ = validate::pair_confirm(c);
        }
        Some(pair_envelope::Body::Done(d)) => {
            let _ = validate::code_complete(d);
        }
        _ => {}
    }
}

/// Structural validation of a stream header (03 §3.7).
pub fn check_stream_header(h: &nibble_proto::v1::StreamHeader) {
    let _ = validate::stream_kind(h);
}
