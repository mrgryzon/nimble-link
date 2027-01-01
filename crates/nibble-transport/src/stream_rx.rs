// SPDX-License-Identifier: GPL-3.0-or-later
//! Sans-I/O receive logic for the non-control streams of 03 §3.7.
//!
//! The session task owns the QUIC streams, timers and the table of outstanding pulls; this
//! module only decides. Three stages, each pure:
//!
//! 1. [`HeaderRx`] reads the `StreamHeader` from arbitrary chunks (cap: one frame).
//! 2. [`admit`] checks the header against the session's context (negotiated kinds,
//!    outstanding pulls) and says how to reject the stream or whether to accept it.
//! 3. [`PayloadRx`] collects exactly `size` bytes (never more are buffered), then verifies the
//!    content hash at FIN. For a `FILE` stream it is [`FileRx`], which passes the bytes on and keeps
//!    only the hash at the end.
//!
//! [`IncomingStream`] chains the three for one stream (used by the fuzz target and tests).
//! Nothing here logs content or hashes (07 §7.6).

use nibble_crypto::content::content_hash;
use nibble_proto::limits::FILE_HASH_BYTES;
use nibble_proto::v1::{StreamHeader, StreamKind};
use nibble_proto::{FrameError, ReadError, StreamHeaderReader};

use crate::codes::StreamCode;
use crate::event::{PullFailure, PullResult};
use crate::session::PullExpect;

/// Progress of [`HeaderRx::feed`].
#[derive(Debug, Clone, PartialEq)]
pub enum HeaderStep {
    /// More bytes are needed.
    More,
    /// The header is complete; `rest` are the bytes after it in the same chunk.
    Done { header: StreamHeader, rest: Vec<u8> },
    /// The header frame exceeds the cap: stop the stream with `TOO_LARGE`.
    TooLarge,
    /// The header message does not decode: fatal, close with `PROTOCOL_VIOLATION`.
    Decode,
    /// The frame itself is malformed: treated like an ended stream (stop with `CANCELLED`).
    Malformed,
}

/// Incremental reader of the `StreamHeader` that opens every non-control stream.
#[derive(Debug, Default)]
pub struct HeaderRx {
    reader: StreamHeaderReader,
}

impl HeaderRx {
    /// A fresh reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next chunk.
    pub fn feed(&mut self, chunk: &[u8]) -> HeaderStep {
        let mut input = chunk;
        match self.reader.read(&mut input) {
            Ok(Some(header)) => HeaderStep::Done {
                header,
                rest: input.to_vec(),
            },
            Ok(None) => HeaderStep::More,
            Err(ReadError::Frame(FrameError::FrameTooLarge { .. })) => HeaderStep::TooLarge,
            Err(ReadError::Frame(_)) => HeaderStep::Malformed,
            Err(ReadError::Message(_)) => HeaderStep::Decode,
        }
    }

    /// Bytes currently buffered (bounded by the header frame cap).
    pub fn buffered(&self) -> usize {
        self.reader.frames().buffered()
    }
}

/// What the session knows about an outstanding pull, for [`admit`].
#[derive(Debug, Clone)]
pub struct PullSlot {
    /// What the pull must deliver.
    pub expect: PullExpect,
    /// A stream already serves this transfer.
    pub taken: bool,
}

/// What the session knows about its outstanding file pull (there is at most one).
#[derive(Debug, Clone, Copy)]
pub struct FileSlot {
    /// Its `transfer_id`.
    pub transfer_id: u64,
    /// Bytes expected, without the hash.
    pub size: u64,
    /// A stream already serves this transfer.
    pub taken: bool,
}

/// The session's context for one incoming stream.
pub trait StreamContext {
    /// `CLIP_PAYLOAD` streams are negotiated (the `pull` capability is effective).
    fn pull_negotiated(&self) -> bool;
    /// The outstanding pull with this `transfer_id`.
    fn pull(&self, transfer_id: u64) -> Option<PullSlot>;
    /// We may receive files (`file.push` is effective in this direction).
    fn files_negotiated(&self) -> bool;
    /// The outstanding file pull.
    fn file_pull(&self) -> Option<FileSlot>;
}

/// Decision about a stream whose header arrived.
#[derive(Debug)]
pub enum Admit {
    /// Stop the stream with this code; the session goes on.
    Reject(StreamCode),
    /// The announced size differs from the offer: stop with the code and fail the pull
    /// (`SizeMismatch`).
    SizeMismatch(StreamCode),
    /// Accept: read the payload with this receiver.
    Accept(PayloadRx),
    /// Accept a file: read it with this receiver, starting with the bytes after the header.
    AcceptFile(FileRx),
}

/// Check a header against the context (03 §3.7), in this order: kind known and negotiated,
/// `transfer_id` outstanding, not already served, size equals the offered size.
pub fn admit(header: &StreamHeader, rest: &[u8], ctx: &dyn StreamContext) -> Admit {
    match nibble_proto::validate::stream_kind(header) {
        Ok(StreamKind::ClipPayload) if ctx.pull_negotiated() => {}
        Ok(StreamKind::File) if ctx.files_negotiated() => return admit_file(header, ctx),
        _ => return Admit::Reject(StreamCode::UnknownStreamKind),
    }
    let Some(slot) = ctx.pull(header.transfer_id) else {
        return Admit::Reject(StreamCode::Cancelled);
    };
    if slot.taken {
        return Admit::Reject(StreamCode::Cancelled);
    }
    if header.size != slot.expect.size {
        return size_mismatch(header.size, slot.expect.size);
    }
    Admit::Accept(PayloadRx::new(slot.expect, rest))
}

fn admit_file(header: &StreamHeader, ctx: &dyn StreamContext) -> Admit {
    match ctx.file_pull() {
        Some(s) if s.transfer_id == header.transfer_id && !s.taken => {
            if header.size == s.size {
                Admit::AcceptFile(FileRx::new(s.size))
            } else {
                size_mismatch(header.size, s.size)
            }
        }
        _ => Admit::Reject(StreamCode::Cancelled),
    }
}

fn size_mismatch(announced: u64, expected: u64) -> Admit {
    Admit::SizeMismatch(if announced > expected {
        StreamCode::TooLarge
    } else {
        StreamCode::Cancelled
    })
}

/// Splits a `FILE` stream into exactly `size` bytes of the file, which it passes on at once, and the
/// hash after them. It never passes on a byte more than `size`.
#[derive(Debug)]
pub struct FileRx {
    left: u64,
    hash: [u8; FILE_HASH_BYTES],
    hash_len: usize,
}

impl FileRx {
    /// A stream of `size` bytes and the hash.
    pub fn new(size: u64) -> Self {
        FileRx {
            left: size,
            hash: [0; FILE_HASH_BYTES],
            hash_len: 0,
        }
    }

    /// Take the next chunk of the stream; returns the part that belongs to the file.
    pub fn push<'a>(&mut self, chunk: &'a [u8]) -> Result<&'a [u8], PullFailure> {
        let n = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(chunk.len());
        let (data, tail) = chunk.split_at(n);
        if tail.len() > FILE_HASH_BYTES - self.hash_len {
            return Err(PullFailure::TooLong);
        }
        self.left -= n as u64;
        self.hash[self.hash_len..][..tail.len()].copy_from_slice(tail);
        self.hash_len += tail.len();
        Ok(data)
    }

    /// FIN arrived: the hash, if everything was there.
    pub fn finish(&self) -> Result<[u8; FILE_HASH_BYTES], PullFailure> {
        if self.hash_len == FILE_HASH_BYTES {
            Ok(self.hash)
        } else {
            Err(PullFailure::Short)
        }
    }
}

/// Collects the payload of one pull: exactly `expect.size` bytes, then FIN, then the hash.
pub struct PayloadRx {
    expect: PullExpect,
    data: Vec<u8>,
    failed: bool,
}

impl std::fmt::Debug for PayloadRx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayloadRx")
            .field("size", &self.expect.size)
            .field("buffered", &self.data.len())
            .finish_non_exhaustive()
    }
}

/// Initial allocation cap; the buffer grows with the data, never beyond `size`.
const INITIAL_CAP: usize = 64 * 1024;

impl PayloadRx {
    /// Start with the bytes that followed the header. If they already exceed the size the
    /// receiver is failed ([`Self::push`] and [`Self::finish`] report `TooLong`).
    pub fn new(expect: PullExpect, first: &[u8]) -> Self {
        let size = usize::try_from(expect.size).unwrap_or(usize::MAX);
        let mut rx = PayloadRx {
            data: Vec::with_capacity(size.min(INITIAL_CAP)),
            expect,
            failed: false,
        };
        if first.len() > size {
            rx.failed = true;
        } else {
            rx.append(first);
        }
        rx
    }

    /// Append within `size`. The buffer doubles with the data received, but its capacity never
    /// goes beyond the announced size.
    fn append(&mut self, chunk: &[u8]) {
        let need = self.data.len() + chunk.len();
        if need > self.data.capacity() {
            let target = need.max(self.data.capacity().saturating_mul(2).min(self.size()));
            self.data.reserve_exact(target - self.data.len());
        }
        self.data.extend_from_slice(chunk);
    }

    fn size(&self) -> usize {
        usize::try_from(self.expect.size).unwrap_or(usize::MAX)
    }

    /// `Some(TooLong)` if the data already exceeded the size (decided at [`Self::new`]).
    pub fn failure(&self) -> Option<PullResult> {
        self.failed
            .then_some(PullResult::Unavailable(PullFailure::TooLong))
    }

    /// How many bytes to read next: the rest plus one, so that an extra byte is noticed
    /// without buffering more than `size`.
    pub fn want(&self) -> usize {
        self.size() - self.data.len() + 1
    }

    /// Bytes buffered so far (never above `size`).
    pub fn buffered(&self) -> usize {
        self.data.len()
    }

    /// Add a chunk. `Some(TooLong)` ends the transfer (stop the stream with `TOO_LARGE`);
    /// the chunk is not buffered then.
    pub fn push(&mut self, chunk: &[u8]) -> Option<PullResult> {
        if self.failed || self.data.len() + chunk.len() > self.size() {
            self.failed = true;
            return Some(PullResult::Unavailable(PullFailure::TooLong));
        }
        self.append(chunk);
        None
    }

    /// The sender reset the stream with `code`.
    pub fn reset(self, code: u64) -> PullResult {
        PullResult::Unavailable(PullFailure::Reset(StreamCode::from_u64(code)))
    }

    /// FIN arrived: short, hash mismatch or complete.
    pub fn finish(self) -> PullResult {
        if self.failed {
            return PullResult::Unavailable(PullFailure::TooLong);
        }
        if self.data.len() < self.size() {
            return PullResult::Unavailable(PullFailure::Short);
        }
        match content_hash(&self.expect.mime, &self.data) {
            Ok(h) if h == self.expect.hash => PullResult::Ok(self.data),
            _ => PullResult::Invalid,
        }
    }
}

/// How an [`IncomingStream`] ended.
#[derive(Debug)]
pub enum Outcome {
    /// Stop the stream with this code, the session goes on.
    Rejected(StreamCode),
    /// Fatal: close the connection with `PROTOCOL_VIOLATION`.
    Violation,
    /// The announced size differs from the offer; stop with the code, fail the pull.
    SizeMismatch(StreamCode),
    /// The transfer ended with this result.
    Finished(PullResult),
    /// A file transfer ended: the hash that came, or why it failed.
    FileFinished(Result<[u8; FILE_HASH_BYTES], PullFailure>),
}

/// Progress of [`IncomingStream::feed`].
#[derive(Debug)]
pub enum Step {
    /// More input is needed.
    More,
    /// Decided; further input is ignored.
    Done(Outcome),
}

enum Phase {
    Header(HeaderRx),
    Payload(PayloadRx),
    File(FileRx),
    Done,
}

/// One incoming non-control stream, header to result.
pub struct IncomingStream {
    phase: Phase,
    file_bytes: u64,
}

impl std::fmt::Debug for IncomingStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IncomingStream")
    }
}

impl Default for IncomingStream {
    fn default() -> Self {
        Self::new()
    }
}

impl IncomingStream {
    /// A stream whose first byte has not arrived.
    pub fn new() -> Self {
        IncomingStream {
            phase: Phase::Header(HeaderRx::new()),
            file_bytes: 0,
        }
    }

    /// Bytes of a file passed on so far (never above the expected size).
    pub fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// Bytes buffered (header bytes before the header, payload bytes after).
    pub fn buffered(&self) -> usize {
        match &self.phase {
            Phase::Header(h) => h.buffered(),
            Phase::Payload(p) => p.buffered(),
            Phase::File(_) | Phase::Done => 0,
        }
    }

    /// Feed a chunk of stream data.
    pub fn feed(&mut self, chunk: &[u8], ctx: &dyn StreamContext) -> Step {
        match &mut self.phase {
            Phase::Done => Step::More,
            Phase::Header(rx) => match rx.feed(chunk) {
                HeaderStep::More => Step::More,
                HeaderStep::TooLarge => self.done(Outcome::Rejected(StreamCode::TooLarge)),
                HeaderStep::Malformed => self.done(Outcome::Rejected(StreamCode::Cancelled)),
                HeaderStep::Decode => self.done(Outcome::Violation),
                HeaderStep::Done { header, rest } => match admit(&header, &rest, ctx) {
                    Admit::Reject(c) => self.done(Outcome::Rejected(c)),
                    Admit::SizeMismatch(c) => self.done(Outcome::SizeMismatch(c)),
                    Admit::Accept(p) => match p.failure() {
                        Some(r) => self.done(Outcome::Finished(r)),
                        None => {
                            self.phase = Phase::Payload(p);
                            Step::More
                        }
                    },
                    Admit::AcceptFile(f) => {
                        self.phase = Phase::File(f);
                        self.feed(&rest, ctx)
                    }
                },
            },
            Phase::File(f) => match f.push(chunk) {
                Ok(data) => {
                    self.file_bytes += data.len() as u64;
                    Step::More
                }
                Err(e) => self.done(Outcome::FileFinished(Err(e))),
            },
            Phase::Payload(p) => match p.push(chunk) {
                Some(r) => self.done(Outcome::Finished(r)),
                None => Step::More,
            },
        }
    }

    /// The sender finished the stream (FIN).
    pub fn fin(&mut self) -> Step {
        match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Header(_) => Step::Done(Outcome::Rejected(StreamCode::Cancelled)),
            Phase::Payload(p) => Step::Done(Outcome::Finished(p.finish())),
            Phase::File(f) => Step::Done(Outcome::FileFinished(f.finish())),
            Phase::Done => Step::More,
        }
    }

    /// The sender reset the stream with `code`.
    pub fn reset(&mut self, code: u64) -> Step {
        match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Header(_) => Step::Done(Outcome::Rejected(StreamCode::Cancelled)),
            Phase::Payload(p) => Step::Done(Outcome::Finished(p.reset(code))),
            Phase::File(_) => Step::Done(Outcome::FileFinished(Err(PullFailure::Reset(
                StreamCode::from_u64(code),
            )))),
            Phase::Done => Step::More,
        }
    }

    fn done(&mut self, o: Outcome) -> Step {
        self.phase = Phase::Done;
        Step::Done(o)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::BytesMut;
    use nibble_proto::message::WireMessage;

    use super::*;

    const MIME: &str = "text/plain;charset=utf-8";

    struct Ctx {
        pull: bool,
        pulls: BTreeMap<u64, PullSlot>,
        file: Option<FileSlot>,
    }

    impl StreamContext for Ctx {
        fn pull_negotiated(&self) -> bool {
            self.pull
        }
        fn pull(&self, id: u64) -> Option<PullSlot> {
            self.pulls.get(&id).cloned()
        }
        fn files_negotiated(&self) -> bool {
            self.file.is_some()
        }
        fn file_pull(&self) -> Option<FileSlot> {
            self.file
        }
    }

    fn expect(data: &[u8]) -> PullExpect {
        PullExpect {
            mime: MIME.into(),
            size: data.len() as u64,
            hash: content_hash(MIME, data).unwrap(),
        }
    }

    fn ctx(data: &[u8]) -> Ctx {
        let mut pulls = BTreeMap::new();
        pulls.insert(
            7,
            PullSlot {
                expect: expect(data),
                taken: false,
            },
        );
        Ctx {
            pull: true,
            pulls,
            file: None,
        }
    }

    fn header(kind: StreamKind, id: u64, size: u64) -> Vec<u8> {
        let h = StreamHeader {
            kind: kind as i32,
            transfer_id: id,
            size,
        };
        let mut b = BytesMut::new();
        h.encode_frame(&mut b).unwrap();
        b.to_vec()
    }

    fn run(c: &Ctx, bytes: &[u8], chunk: usize, end: Option<u64>) -> Outcome {
        let mut s = IncomingStream::new();
        for part in bytes.chunks(chunk) {
            if let Step::Done(o) = s.feed(part, c) {
                return o;
            }
        }
        match end {
            None => s.fin(),
            Some(code) => s.reset(code),
        }
        .done()
    }

    impl Step {
        fn done(self) -> Outcome {
            match self {
                Step::Done(o) => o,
                Step::More => panic!("not decided"),
            }
        }
    }

    fn stream(kind: StreamKind, id: u64, size: u64, payload: &[u8]) -> Vec<u8> {
        let mut v = header(kind, id, size);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn complete_for_every_chunking() {
        let data = b"hello world";
        let c = ctx(data);
        let bytes = stream(StreamKind::ClipPayload, 7, data.len() as u64, data);
        for chunk in [1, 2, 3, 5, 64, 1000] {
            match run(&c, &bytes, chunk, None) {
                Outcome::Finished(PullResult::Ok(d)) => assert_eq!(d, data),
                o => panic!("chunk {chunk}: {o:?}"),
            }
        }
    }

    fn file_ctx(transfer_id: u64, size: u64, taken: bool) -> Ctx {
        Ctx {
            file: Some(FileSlot {
                transfer_id,
                size,
                taken,
            }),
            ..ctx(b"abc")
        }
    }

    #[test]
    fn a_file_for_every_chunking() {
        let c = file_ctx(9, 5, false);
        let hash = [0xab; 32];
        let body = [&b"hello"[..], &hash].concat();
        let bytes = stream(StreamKind::File, 9, 5, &body);
        for chunk in [1, 2, 3, 7, 31, 33, 1000] {
            assert!(matches!(
                run(&c, &bytes, chunk, None),
                Outcome::FileFinished(Ok(h)) if h == hash
            ));
        }
        // An empty file is only its hash.
        let bytes = stream(StreamKind::File, 9, 0, &hash);
        assert!(matches!(
            run(&file_ctx(9, 0, false), &bytes, 5, None),
            Outcome::FileFinished(Ok(h)) if h == hash
        ));
    }

    #[test]
    fn a_file_too_long_or_short_or_reset() {
        let c = file_ctx(9, 5, false);
        let long = stream(StreamKind::File, 9, 5, &[7; 5 + 32 + 1]);
        let short = stream(StreamKind::File, 9, 5, &[7; 5 + 31]);
        for chunk in [1, 6, 1000] {
            assert!(matches!(
                run(&c, &long, chunk, None),
                Outcome::FileFinished(Err(PullFailure::TooLong))
            ));
            assert!(matches!(
                run(&c, &short, chunk, None),
                Outcome::FileFinished(Err(PullFailure::Short))
            ));
        }
        assert!(matches!(
            run(&c, &short, 1000, Some(0x103)),
            Outcome::FileFinished(Err(PullFailure::Reset(StreamCode::NotAvailable)))
        ));
    }

    #[test]
    fn file_header_checks() {
        let h = |id, size| header(StreamKind::File, id, size);
        // Not negotiated, another transfer, a second stream, another size.
        assert!(matches!(
            run(&ctx(b"abc"), &h(7, 3), 100, None),
            Outcome::Rejected(StreamCode::UnknownStreamKind)
        ));
        for (c, id) in [(file_ctx(9, 5, false), 7), (file_ctx(9, 5, true), 9)] {
            assert!(matches!(
                run(&c, &h(id, 5), 100, None),
                Outcome::Rejected(StreamCode::Cancelled)
            ));
        }
        let c = file_ctx(9, 5, false);
        assert!(matches!(
            run(&c, &h(9, 6), 100, None),
            Outcome::SizeMismatch(StreamCode::TooLarge)
        ));
        assert!(matches!(
            run(&c, &h(9, 4), 100, None),
            Outcome::SizeMismatch(StreamCode::Cancelled)
        ));
    }

    #[test]
    fn empty_payload_is_invalid() {
        // Empty text has no content hash, so a zero-size rep can never verify.
        let mut c = ctx(b"a");
        c.pulls.get_mut(&7).unwrap().expect.size = 0;
        let bytes = stream(StreamKind::ClipPayload, 7, 0, b"");
        assert!(matches!(
            run(&c, &bytes, 1000, None),
            Outcome::Finished(PullResult::Invalid)
        ));
    }

    #[test]
    fn unknown_or_unnegotiated_kind() {
        let mut c = ctx(b"abc");
        let bytes = stream(StreamKind::ClipPayload, 7, 3, b"abc");
        let mut bad = bytes.clone();
        // kind = 99: field 1 varint is the first byte after the length prefix.
        bad[2] = 99;
        assert!(matches!(
            run(&c, &bad, 100, None),
            Outcome::Rejected(StreamCode::UnknownStreamKind)
        ));
        let unspecified = stream(StreamKind::Unspecified, 7, 3, b"abc");
        assert!(matches!(
            run(&c, &unspecified, 100, None),
            Outcome::Rejected(StreamCode::UnknownStreamKind)
        ));
        c.pull = false;
        assert!(matches!(
            run(&c, &bytes, 100, None),
            Outcome::Rejected(StreamCode::UnknownStreamKind)
        ));
    }

    #[test]
    fn unknown_transfer_id_and_second_stream() {
        let mut c = ctx(b"abc");
        let other = stream(StreamKind::ClipPayload, 8, 3, b"abc");
        assert!(matches!(
            run(&c, &other, 100, None),
            Outcome::Rejected(StreamCode::Cancelled)
        ));
        c.pulls.get_mut(&7).unwrap().taken = true;
        let bytes = stream(StreamKind::ClipPayload, 7, 3, b"abc");
        assert!(matches!(
            run(&c, &bytes, 100, None),
            Outcome::Rejected(StreamCode::Cancelled)
        ));
    }

    #[test]
    fn size_mismatch_codes() {
        let c = ctx(b"abc");
        assert!(matches!(
            run(&c, &header(StreamKind::ClipPayload, 7, 4), 100, None),
            Outcome::SizeMismatch(StreamCode::TooLarge)
        ));
        assert!(matches!(
            run(&c, &header(StreamKind::ClipPayload, 7, 2), 100, None),
            Outcome::SizeMismatch(StreamCode::Cancelled)
        ));
    }

    #[test]
    fn header_too_large_decode_and_ended() {
        let c = ctx(b"abc");
        // Length prefix 65 > cap 64.
        assert!(matches!(
            run(&c, &[65, 0, 0], 1, None),
            Outcome::Rejected(StreamCode::TooLarge)
        ));
        // A frame whose body is not a valid message (truncated field).
        assert!(matches!(
            run(&c, &[2, 0x0a, 0x05], 1, None),
            Outcome::Violation
        ));
        // Ends inside the header, by FIN and by reset.
        assert!(matches!(
            run(&c, &[10, 8], 1, None),
            Outcome::Rejected(StreamCode::Cancelled)
        ));
        assert!(matches!(
            run(&c, &[], 1, Some(5)),
            Outcome::Rejected(StreamCode::Cancelled)
        ));
    }

    #[test]
    fn too_long_in_header_chunk_and_later() {
        let c = ctx(b"abc");
        let bytes = stream(StreamKind::ClipPayload, 7, 3, b"abcd");
        for chunk in [1, 1000] {
            assert!(matches!(
                run(&c, &bytes, chunk, None),
                Outcome::Finished(PullResult::Unavailable(PullFailure::TooLong))
            ));
        }
    }

    #[test]
    fn short_at_fin_and_reset() {
        let c = ctx(b"abc");
        let bytes = stream(StreamKind::ClipPayload, 7, 3, b"ab");
        assert!(matches!(
            run(&c, &bytes, 100, None),
            Outcome::Finished(PullResult::Unavailable(PullFailure::Short))
        ));
        assert!(matches!(
            run(&c, &bytes, 100, Some(0x102)),
            Outcome::Finished(PullResult::Unavailable(PullFailure::Reset(_)))
        ));
    }

    #[test]
    fn hash_mismatch_is_invalid() {
        let c = ctx(b"abc");
        let bytes = stream(StreamKind::ClipPayload, 7, 3, b"abd");
        assert!(matches!(
            run(&c, &bytes, 100, None),
            Outcome::Finished(PullResult::Invalid)
        ));
    }

    #[test]
    fn buffer_never_exceeds_size() {
        let c = ctx(b"abc");
        let mut s = IncomingStream::new();
        let _ = s.feed(&header(StreamKind::ClipPayload, 7, 3), &c);
        assert!(matches!(s.feed(&[0; 2], &c), Step::More));
        assert_eq!(s.buffered(), 2);
        assert!(matches!(s.feed(&[0; 5], &c), Step::Done(_)));
        assert!(s.buffered() <= 3);
    }

    #[test]
    fn capacity_stays_within_the_announced_size() {
        let data = vec![7u8; 300_000];
        let mut expect = expect(&data);
        expect.mime = "image/png".into();
        expect.hash = content_hash("image/png", &data).unwrap();
        let mut rx = PayloadRx::new(expect, &data[..10]);
        for chunk in data[10..].chunks(7_000) {
            assert!(rx.push(chunk).is_none());
            assert!(rx.data.capacity() <= data.len(), "{}", rx.data.capacity());
        }
        assert!(matches!(rx.finish(), PullResult::Ok(d) if d == data));
    }

    #[test]
    fn huge_announced_size_does_not_preallocate() {
        let big = PullExpect {
            mime: MIME.into(),
            size: u64::MAX,
            hash: content_hash(MIME, b"a").unwrap(),
        };
        let rx = PayloadRx::new(big, b"x");
        assert!(rx.data.capacity() <= INITIAL_CAP);
    }
}
