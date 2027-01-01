// SPDX-License-Identifier: GPL-3.0-or-later
//! Framing: `frame = varint(len) || body` (docs/protocol/03 §3.6).
//!
//! - `varint` is the protobuf base-128 varint and must be minimal.
//! - `len` is checked against the stream's cap ([`crate::limits`]) while the varint is read:
//!   as soon as the bytes seen so far prove `len > cap`, decoding fails, before any byte of the
//!   body is buffered or allocated. For the v1 caps that takes at most 3 bytes.
//! - The body buffer is allocated only after `len` is known and within the cap, and only if
//!   the body does not already sit complete in the caller's buffer.

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// A frame could not be decoded. Fatal for the stream: the decoder stays failed.
///
/// The names map to the error kinds of the `framing` test vectors ([`FrameError::kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// The stream ended (FIN or reset) in the middle of a frame.
    #[error("stream ended in the middle of a frame")]
    Truncated,
    /// The length prefix is not minimally encoded.
    #[error("non-minimal varint length prefix")]
    NonMinimalVarint,
    /// The length prefix exceeds the stream's cap. `len_at_least` is what the prefix bytes read
    /// so far prove (the full length is not read once the cap is exceeded).
    #[error("frame length of at least {len_at_least} bytes exceeds the cap of {cap}")]
    FrameTooLarge {
        /// Lower bound of the announced length.
        len_at_least: u64,
        /// The stream's cap.
        cap: u32,
    },
}

impl FrameError {
    /// Error kind name used by the `framing` test vectors (docs/protocol/10 §10.3).
    pub fn kind(&self) -> &'static str {
        match self {
            FrameError::Truncated => "truncated",
            FrameError::NonMinimalVarint => "non_minimal_varint",
            FrameError::FrameTooLarge { .. } => "frame_too_large",
        }
    }
}

/// A body to encode is larger than the stream's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("frame body of {len} bytes exceeds the cap of {cap}")]
pub struct FrameTooLarge {
    /// Body length.
    pub len: usize,
    /// The stream's cap.
    pub cap: u32,
}

/// Largest number of bytes of a 64-bit varint.
const MAX_VARINT_BYTES: u32 = 10;

#[derive(Debug)]
enum State {
    /// Reading the length prefix: `value` of the `nbytes` bytes seen so far.
    Len { value: u64, nbytes: u32 },
    /// Reading a body of `len` bytes; `body` holds the bytes received so far. It is allocated
    /// (exactly `len`) only when the first part of the body has to be kept between calls.
    Body { len: usize, body: Vec<u8> },
    /// A previous call failed; every later call returns the same error.
    Failed(FrameError),
}

const START: State = State::Len {
    value: 0,
    nbytes: 0,
};

/// Incremental frame decoder for one stream.
///
/// Feed it whatever the transport delivers, in any chunking. The length prefix is kept as an
/// integer, the body buffer holds at most `cap` bytes, and nothing is allocated for a frame
/// whose length exceeds the cap.
///
/// ```
/// use nibble_proto::FrameDecoder;
///
/// let mut dec = FrameDecoder::new(64);
/// let mut input: &[u8] = &[0x02, 0xaa];
/// assert_eq!(dec.decode(&mut input), Ok(None)); // need more data
/// let mut input: &[u8] = &[0xbb, 0x00];
/// assert_eq!(dec.decode(&mut input).unwrap().as_deref(), Some(&[0xaa, 0xbb][..]));
/// assert_eq!(dec.decode(&mut input).unwrap().as_deref(), Some(&[][..])); // len 0 is valid
/// assert!(dec.finish().is_ok());
/// ```
#[derive(Debug)]
pub struct FrameDecoder {
    cap: u32,
    state: State,
}

impl FrameDecoder {
    /// A decoder for a stream whose frames may be at most `cap` bytes long
    /// (e.g. [`crate::limits::CONTROL_FRAME_CAP`]).
    pub const fn new(cap: u32) -> Self {
        Self { cap, state: START }
    }

    /// The cap this decoder enforces.
    pub const fn cap(&self) -> u32 {
        self.cap
    }

    /// True between frames: ending the stream here is not a truncation.
    pub fn at_boundary(&self) -> bool {
        matches!(self.state, State::Len { nbytes: 0, .. })
    }

    /// Body bytes of the current, incomplete frame held by the decoder.
    pub fn buffered(&self) -> usize {
        match &self.state {
            State::Body { body, .. } => body.len(),
            _ => 0,
        }
    }

    /// Heap bytes the decoder holds (capacity of its body buffer). Never above `cap`.
    pub fn allocated(&self) -> usize {
        match &self.state {
            State::Body { body, .. } => body.capacity(),
            _ => 0,
        }
    }

    /// Consume bytes from the front of `input` until one frame is complete (returned) or
    /// `input` is used up (`Ok(None)`: need more data). Bytes after a complete frame stay in
    /// `input`, so a caller can switch to raw bytes after a `StreamHeader`.
    pub fn decode(&mut self, input: &mut &[u8]) -> Result<Option<Bytes>, FrameError> {
        loop {
            match &mut self.state {
                State::Failed(err) => return Err(*err),
                State::Len { .. } if input.is_empty() => return Ok(None),
                State::Len { value, nbytes } => {
                    let byte = input[0];
                    input.advance(1);
                    match step_len(*value, *nbytes, byte, self.cap) {
                        Err(err) => return Err(self.fail(err)),
                        Ok(LenStep::More {
                            value: v,
                            nbytes: n,
                        }) => {
                            self.state = State::Len {
                                value: v,
                                nbytes: n,
                            };
                        }
                        Ok(LenStep::Done(0)) => {
                            self.state = START;
                            return Ok(Some(Bytes::new()));
                        }
                        Ok(LenStep::Done(len)) => {
                            self.state = State::Body {
                                len,
                                body: Vec::new(),
                            };
                        }
                    }
                }
                State::Body { len, body } => {
                    let missing = *len - body.len();
                    if body.is_empty() && input.len() >= missing {
                        // The whole body is here: one allocation of exactly `len`.
                        let frame = Bytes::copy_from_slice(&input[..missing]);
                        input.advance(missing);
                        self.state = START;
                        return Ok(Some(frame));
                    }
                    if input.is_empty() {
                        return Ok(None);
                    }
                    if body.capacity() == 0 {
                        body.reserve_exact(*len);
                    }
                    let take = missing.min(input.len());
                    body.extend_from_slice(&input[..take]);
                    input.advance(take);
                    if body.len() == *len {
                        let frame = Bytes::from(std::mem::take(body));
                        self.state = START;
                        return Ok(Some(frame));
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Like [`decode`](Self::decode), on a `BytesMut` the transport reads into. A body that is
    /// complete in `buf` is split off without copying; consumed bytes are removed from `buf`.
    pub fn decode_buf(&mut self, buf: &mut BytesMut) -> Result<Option<Bytes>, FrameError> {
        loop {
            match &self.state {
                State::Body { len, body } if body.is_empty() && buf.len() >= *len => {
                    let frame = buf.split_to(*len).freeze();
                    self.state = START;
                    return Ok(Some(frame));
                }
                State::Body { .. } | State::Failed(_) => {
                    let mut input: &[u8] = buf;
                    let before = input.len();
                    let out = self.decode(&mut input);
                    let used = before - input.len();
                    buf.advance(used);
                    return out;
                }
                State::Len { .. } => {
                    if buf.is_empty() {
                        return Ok(None);
                    }
                    // Feed exactly the prefix bytes, so the zero-copy branch above can take
                    // the body.
                    let mut input: &[u8] = &buf[..1];
                    let out = self.decode(&mut input);
                    buf.advance(1);
                    match out {
                        Ok(None) => continue,
                        other => return other,
                    }
                }
            }
        }
    }

    /// The stream has ended (FIN or reset). `Err(Truncated)` if it ended inside a frame; a
    /// decoder that has failed before returns its error again.
    pub fn finish(&self) -> Result<(), FrameError> {
        match &self.state {
            State::Failed(err) => Err(*err),
            _ if self.at_boundary() => Ok(()),
            _ => Err(FrameError::Truncated),
        }
    }

    fn fail(&mut self, err: FrameError) -> FrameError {
        self.state = State::Failed(err);
        err
    }
}

enum LenStep {
    More { value: u64, nbytes: u32 },
    Done(usize),
}

/// One byte of the length prefix.
fn step_len(value: u64, nbytes: u32, byte: u8, cap: u32) -> Result<LenStep, FrameError> {
    let shift = 7 * nbytes;
    let value = value | (u64::from(byte & 0x7f) << shift);
    let nbytes = nbytes + 1;
    if byte & 0x80 == 0 {
        if byte == 0 && nbytes > 1 {
            return Err(FrameError::NonMinimalVarint);
        }
        if value > u64::from(cap) {
            return Err(FrameError::FrameTooLarge {
                len_at_least: value,
                cap,
            });
        }
        // value <= cap <= u32::MAX, so this fits usize on every supported target.
        let len = usize::try_from(value).map_err(|_| FrameError::FrameTooLarge {
            len_at_least: value,
            cap,
        })?;
        return Ok(LenStep::Done(len));
    }
    // More groups follow. In a minimal encoding the last group is non-zero, so the final value
    // is at least `value + 2^(7 * nbytes)`.
    let len_at_least = value + (1u64 << (7 * nbytes));
    if len_at_least > u64::from(cap) || nbytes >= MAX_VARINT_BYTES {
        // `nbytes >= 10` cannot happen for caps that fit u32 (rejected by 5 bytes); kept as a
        // guard against shift overflow.
        return Err(FrameError::FrameTooLarge { len_at_least, cap });
    }
    Ok(LenStep::More { value, nbytes })
}

/// Append `value` as a minimal protobuf varint.
pub fn encode_varint(value: u64, dst: &mut impl BufMut) {
    prost::encoding::encode_varint(value, dst);
}

/// Length of the minimal varint encoding of `value`.
pub fn varint_len(value: u64) -> usize {
    prost::encoding::encoded_len_varint(value)
}

/// Append one frame with `body` to `dst`.
pub fn encode_frame(body: &[u8], cap: u32, dst: &mut impl BufMut) -> Result<(), FrameTooLarge> {
    check_len(body.len(), cap)?;
    encode_varint(body.len() as u64, dst);
    dst.put_slice(body);
    Ok(())
}

/// Append one frame holding the encoding of `msg` to `dst` (which grows as needed).
pub fn encode_message_frame(
    msg: &impl prost::Message,
    cap: u32,
    dst: &mut BytesMut,
) -> Result<(), FrameTooLarge> {
    let len = msg.encoded_len();
    check_len(len, cap)?;
    dst.reserve(varint_len(len as u64) + len);
    encode_varint(len as u64, dst);
    msg.encode_raw(dst);
    Ok(())
}

fn check_len(len: usize, cap: u32) -> Result<(), FrameTooLarge> {
    if u64::try_from(len).map_or(true, |l| l > u64::from(cap)) {
        Err(FrameTooLarge { len, cap })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{CONTROL_FRAME_CAP, PAIRING_FRAME_CAP, STREAM_HEADER_FRAME_CAP};

    fn decode_all(cap: u32, data: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        let mut dec = FrameDecoder::new(cap);
        let mut input = data;
        let mut out = Vec::new();
        while let Some(f) = dec.decode(&mut input)? {
            out.push(f.to_vec());
        }
        dec.finish()?;
        Ok(out)
    }

    #[test]
    fn empty_stream_is_fine() {
        assert_eq!(decode_all(64, &[]), Ok(vec![]));
    }

    #[test]
    fn zero_length_frames() {
        assert_eq!(decode_all(64, &[0, 0]), Ok(vec![vec![], vec![]]));
    }

    #[test]
    fn exactly_cap_is_accepted() {
        let mut data = vec![0x40];
        data.extend_from_slice(&[7; 64]);
        assert_eq!(
            decode_all(STREAM_HEADER_FRAME_CAP, &data),
            Ok(vec![vec![7; 64]])
        );
    }

    #[test]
    fn non_minimal_rejected() {
        assert_eq!(
            decode_all(CONTROL_FRAME_CAP, &[0x81, 0x00]),
            Err(FrameError::NonMinimalVarint)
        );
        assert_eq!(
            decode_all(CONTROL_FRAME_CAP, &[0x80, 0x00]),
            Err(FrameError::NonMinimalVarint)
        );
    }

    #[test]
    fn truncated_prefix_and_body() {
        assert_eq!(
            decode_all(CONTROL_FRAME_CAP, &[0x80]),
            Err(FrameError::Truncated)
        );
        assert_eq!(decode_all(64, &[0x02, 0x01]), Err(FrameError::Truncated));
    }

    /// The cap is enforced on the prefix: at most 3 prefix bytes are read for any v1 cap, and
    /// nothing is allocated.
    #[test]
    fn oversize_rejected_early_without_allocation() {
        for (cap, max_prefix) in [
            (STREAM_HEADER_FRAME_CAP, 1),
            (PAIRING_FRAME_CAP, 2),
            (CONTROL_FRAME_CAP, 3),
        ] {
            // Prefix of a huge length followed by lots of data.
            let mut data = vec![0xff; 10];
            data.extend_from_slice(&[0u8; 100_000]);
            let mut dec = FrameDecoder::new(cap);
            let mut input = &data[..];
            let err = dec.decode(&mut input).unwrap_err();
            assert!(matches!(err, FrameError::FrameTooLarge { .. }));
            let consumed = data.len() - input.len();
            assert!(consumed <= max_prefix, "cap {cap}: consumed {consumed}");
            assert_eq!(dec.allocated(), 0);
            assert_eq!(dec.buffered(), 0);
            // Stays failed.
            assert_eq!(dec.decode(&mut input), Err(err));
            assert_eq!(dec.finish(), Err(err));
        }
    }

    #[test]
    fn one_over_cap_rejected() {
        // 65537 = 0x81 0x80 0x04
        let err = decode_all(CONTROL_FRAME_CAP, &[0x81, 0x80, 0x04]).unwrap_err();
        assert_eq!(
            err,
            FrameError::FrameTooLarge {
                len_at_least: 65_537,
                cap: CONTROL_FRAME_CAP
            }
        );
    }

    #[test]
    fn partial_body_allocates_exactly_len() {
        let mut dec = FrameDecoder::new(CONTROL_FRAME_CAP);
        let mut input: &[u8] = &[0x80, 0x02, 1, 2, 3]; // len 256
        assert_eq!(dec.decode(&mut input), Ok(None));
        assert_eq!(dec.buffered(), 3);
        assert_eq!(dec.allocated(), 256);
        assert_eq!(dec.finish(), Err(FrameError::Truncated));
    }

    #[test]
    fn decode_buf_zero_copy_and_rest() {
        let mut buf = BytesMut::from(&[0x02, 0xaa, 0xbb, 0x01, 0xcc, 0x05][..]);
        let mut dec = FrameDecoder::new(64);
        assert_eq!(
            dec.decode_buf(&mut buf).unwrap().as_deref(),
            Some(&[0xaa, 0xbb][..])
        );
        assert_eq!(
            dec.decode_buf(&mut buf).unwrap().as_deref(),
            Some(&[0xcc][..])
        );
        assert_eq!(dec.decode_buf(&mut buf), Ok(None));
        assert!(buf.is_empty());
        assert_eq!(dec.allocated(), 0);
        buf.extend_from_slice(&[1, 2]);
        assert_eq!(dec.decode_buf(&mut buf), Ok(None));
        assert_eq!(dec.allocated(), 5);
        buf.extend_from_slice(&[3, 4, 5, 0x00]);
        assert_eq!(
            dec.decode_buf(&mut buf).unwrap().as_deref(),
            Some(&[1, 2, 3, 4, 5][..])
        );
        assert_eq!(&buf[..], &[0x00]);
    }

    #[test]
    fn encoder_checks_cap() {
        let mut out = Vec::new();
        assert_eq!(
            encode_frame(&[0; 65], STREAM_HEADER_FRAME_CAP, &mut out),
            Err(FrameTooLarge { len: 65, cap: 64 })
        );
        assert!(out.is_empty());
        encode_frame(&[9; 300], CONTROL_FRAME_CAP, &mut out).unwrap();
        assert_eq!(&out[..2], &[0xac, 0x02]);
        assert_eq!(varint_len(300), 2);
    }
}
