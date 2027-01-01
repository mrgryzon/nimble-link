// SPDX-License-Identifier: GPL-3.0-or-later
//! Top-level messages per stream kind: framing + protobuf decoding + the structural checks
//! whose failure is fatal for the stream (docs/protocol/03 §3.6, 04).
//!
//! | Stream | Message | Cap | Fatal checks here |
//! |---|---|---|---|
//! | control (`nibble/1`) | [`Envelope`] | [`CONTROL_FRAME_CAP`] | protobuf, `Hello.caps` / `CapabilityUpdate.caps` limits (04 §4.3) |
//! | pairing (`nibble-pair/1`) | [`PairEnvelope`] | [`PAIRING_FRAME_CAP`] | protobuf |
//! | any other stream | [`StreamHeader`] (first frame only) | [`STREAM_HEADER_FRAME_CAP`] | protobuf |
//! | `FS_RPC`, after the header | [`FsRequest`] | [`FS_REQUEST_FRAME_CAP`] | protobuf |
//! | `FS_RPC`, the answer | [`FsReply`] | [`FS_REPLY_FRAME_CAP`] | protobuf |
//!
//! An unknown or empty `Envelope.body` / `PairEnvelope.body` is *not* an error here
//! (`body == None`): 04 §4.1 answers it with `Error{UNSUPPORTED}`, 02 §2.4 with `PairReject`.
//! Non-fatal value checks are in [`crate::validate`].

use std::marker::PhantomData;

use bytes::{Bytes, BytesMut};
use prost::Message;

use crate::frame::{FrameDecoder, FrameError, FrameTooLarge, encode_message_frame};
use crate::limits::{
    CONTROL_FRAME_CAP, FS_REPLY_FRAME_CAP, FS_REQUEST_FRAME_CAP, MAX_CAP_NAME_BYTES,
    MAX_CAP_PARAM_BYTES, MAX_CAP_PARAMS, MAX_CAPS, PAIRING_FRAME_CAP, STREAM_HEADER_FRAME_CAP,
};
use crate::v1::{Capability, Envelope, FsReply, FsRequest, PairEnvelope, StreamHeader, envelope};

/// A frame body is not an acceptable message. Fatal for the stream (`PROTOCOL_VIOLATION`
/// on the control stream, `PAIRING_FAILED` on the pairing stream, a failed transfer otherwise).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MessageError {
    /// Not a valid protobuf encoding of the message (includes invalid UTF-8 in strings).
    /// prost's error names only fields and wire types, never data.
    #[error("protobuf decode failed: {0}")]
    Decode(#[from] prost::DecodeError),
    /// `Hello.caps` or `CapabilityUpdate.caps` violates 04 §4.3.
    #[error("invalid capability list: {0}")]
    Caps(#[from] CapsError),
}

impl MessageError {
    /// Error kind name used by the `messages` test vectors (docs/protocol/10 §10.3).
    pub fn kind(&self) -> &'static str {
        match self {
            MessageError::Decode(_) => "decode_failed",
            MessageError::Caps(_) => "invalid_caps",
        }
    }
}

/// A capability list violates the limits of 04 §4.3. Indices refer to the list's entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CapsError {
    /// More than [`MAX_CAPS`] entries.
    #[error("{count} capabilities, at most {MAX_CAPS} allowed")]
    TooMany {
        /// Number of entries.
        count: usize,
    },
    /// `name` longer than [`MAX_CAP_NAME_BYTES`].
    #[error("capability {index}: name longer than {MAX_CAP_NAME_BYTES} bytes")]
    NameTooLong {
        /// Entry index.
        index: usize,
    },
    /// `version` is 0.
    #[error("capability {index}: version 0")]
    ZeroVersion {
        /// Entry index.
        index: usize,
    },
    /// More than [`MAX_CAP_PARAMS`] params.
    #[error("capability {index}: more than {MAX_CAP_PARAMS} params")]
    TooManyParams {
        /// Entry index.
        index: usize,
    },
    /// A param key or value longer than [`MAX_CAP_PARAM_BYTES`].
    #[error("capability {index}: param key or value longer than {MAX_CAP_PARAM_BYTES} bytes")]
    ParamTooLong {
        /// Entry index.
        index: usize,
    },
}

/// Check a `Hello.caps` / `CapabilityUpdate.caps` list (04 §4.3). Duplicated names are allowed
/// here (only the first counts, which is negotiation logic).
pub fn check_caps(caps: &[Capability]) -> Result<(), CapsError> {
    if caps.len() > MAX_CAPS {
        return Err(CapsError::TooMany { count: caps.len() });
    }
    for (index, cap) in caps.iter().enumerate() {
        if cap.name.len() > MAX_CAP_NAME_BYTES {
            return Err(CapsError::NameTooLong { index });
        }
        if cap.version == 0 {
            return Err(CapsError::ZeroVersion { index });
        }
        if cap.params.len() > MAX_CAP_PARAMS {
            return Err(CapsError::TooManyParams { index });
        }
        if cap
            .params
            .iter()
            .any(|(k, v)| k.len() > MAX_CAP_PARAM_BYTES || v.len() > MAX_CAP_PARAM_BYTES)
        {
            return Err(CapsError::ParamTooLong { index });
        }
    }
    Ok(())
}

/// A message that is sent as the frames of one stream kind.
pub trait WireMessage: Message + Default + Sized {
    /// Frame cap of the stream (03 §3.6).
    const FRAME_CAP: u32;

    /// Structural checks whose failure is fatal for the stream. Default: none.
    fn check(&self) -> Result<(), MessageError> {
        Ok(())
    }

    /// Decode one frame body: protobuf, then [`check`](Self::check).
    fn decode_body(body: &[u8]) -> Result<Self, MessageError> {
        let msg = Self::decode(body)?;
        msg.check()?;
        Ok(msg)
    }

    /// Append `self` as one frame to `dst`, enforcing [`FRAME_CAP`](Self::FRAME_CAP).
    fn encode_frame(&self, dst: &mut BytesMut) -> Result<(), FrameTooLarge> {
        encode_message_frame(self, Self::FRAME_CAP, dst)
    }
}

impl WireMessage for Envelope {
    const FRAME_CAP: u32 = CONTROL_FRAME_CAP;

    fn check(&self) -> Result<(), MessageError> {
        match &self.body {
            Some(envelope::Body::Hello(h)) => check_caps(&h.caps)?,
            Some(envelope::Body::CapUpdate(u)) => check_caps(&u.caps)?,
            _ => {}
        }
        Ok(())
    }
}

impl WireMessage for PairEnvelope {
    const FRAME_CAP: u32 = PAIRING_FRAME_CAP;
}

impl WireMessage for StreamHeader {
    const FRAME_CAP: u32 = STREAM_HEADER_FRAME_CAP;
}

impl WireMessage for FsRequest {
    const FRAME_CAP: u32 = FS_REQUEST_FRAME_CAP;
}

impl WireMessage for FsReply {
    const FRAME_CAP: u32 = FS_REPLY_FRAME_CAP;
}

/// Reading a stream of messages failed. Fatal for the stream.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Framing failed (oversize, non-minimal prefix, truncation).
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// A frame body is not a valid message.
    #[error(transparent)]
    Message(#[from] MessageError),
}

impl ReadError {
    /// Error kind name used by the test vectors (`framing` or `messages` area).
    pub fn kind(&self) -> &'static str {
        match self {
            ReadError::Frame(e) => e.kind(),
            ReadError::Message(e) => e.kind(),
        }
    }
}

/// Incremental reader of the messages `M` on one stream: a [`FrameDecoder`] with `M`'s cap and
/// [`WireMessage::decode_body`] for each frame. Every error is fatal for the stream: after one,
/// stop reading and close or reset as 03 §3.6 says.
#[derive(Debug)]
pub struct MessageReader<M> {
    frames: FrameDecoder,
    _msg: PhantomData<fn() -> M>,
}

/// `Envelope`s on the control stream.
pub type ControlReader = MessageReader<Envelope>;
/// `PairEnvelope`s on the pairing stream.
pub type PairReader = MessageReader<PairEnvelope>;
/// The `StreamHeader` at the start of every other stream. Read one message, then treat the
/// rest of the input as the stream's raw content.
pub type StreamHeaderReader = MessageReader<StreamHeader>;

impl<M: WireMessage> Default for MessageReader<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: WireMessage> MessageReader<M> {
    /// A reader at the start of a stream.
    pub const fn new() -> Self {
        Self {
            frames: FrameDecoder::new(M::FRAME_CAP),
            _msg: PhantomData,
        }
    }

    /// Consume bytes from `input` until one message is complete or `input` is used up
    /// (`Ok(None)`). Bytes after the message stay in `input`.
    pub fn read(&mut self, input: &mut &[u8]) -> Result<Option<M>, ReadError> {
        self.frames.decode(input)?.map(|b| decode(&b)).transpose()
    }

    /// Like [`read`](Self::read), on a `BytesMut` (consumed bytes are removed).
    pub fn read_buf(&mut self, buf: &mut BytesMut) -> Result<Option<M>, ReadError> {
        self.frames.decode_buf(buf)?.map(|b| decode(&b)).transpose()
    }

    /// The stream ended: `Err` if it ended inside a frame.
    pub fn finish(&self) -> Result<(), ReadError> {
        Ok(self.frames.finish()?)
    }

    /// The underlying frame decoder (buffer statistics).
    pub fn frames(&self) -> &FrameDecoder {
        &self.frames
    }
}

/// Full protobuf names of every message type in `proto/nibble/v1`, sorted.
pub const MESSAGE_NAMES: &[&str] = &[
    "nibble.v1.Capability",
    "nibble.v1.CapabilityUpdate",
    "nibble.v1.ClipAck",
    "nibble.v1.ClipItemId",
    "nibble.v1.ClipOffer",
    "nibble.v1.ClipRep",
    "nibble.v1.ClipRequest",
    "nibble.v1.DeviceInfoUpdate",
    "nibble.v1.DiscoveryKeyUpdate",
    "nibble.v1.Envelope",
    "nibble.v1.Error",
    "nibble.v1.FileAnswer",
    "nibble.v1.FileCancel",
    "nibble.v1.FileDone",
    "nibble.v1.FileEntry",
    "nibble.v1.FileOffer",
    "nibble.v1.FileRequest",
    "nibble.v1.FsEntry",
    "nibble.v1.FsReply",
    "nibble.v1.FsRequest",
    "nibble.v1.Hello",
    "nibble.v1.Limits",
    "nibble.v1.PairAccept",
    "nibble.v1.PairComplete",
    "nibble.v1.PairConfirm",
    "nibble.v1.PairEnvelope",
    "nibble.v1.PairReject",
    "nibble.v1.PairRequest",
    "nibble.v1.PairShare",
    "nibble.v1.Ping",
    "nibble.v1.Pong",
    "nibble.v1.StreamHeader",
    "nibble.v1.Unpair",
];

/// Decode `body` as the message named `full_name` (e.g. `nibble.v1.Envelope`) and encode it
/// again. The top-level messages ([`WireMessage`] impls) go through
/// [`WireMessage::decode_body`], all others through plain protobuf decoding. `None` for an
/// unknown name. For test vectors and fuzzing.
pub fn reencode_by_name(full_name: &str, body: &[u8]) -> Option<Result<Vec<u8>, MessageError>> {
    use crate::v1;
    fn plain<M: Message + Default>(body: &[u8]) -> Result<Vec<u8>, MessageError> {
        Ok(M::decode(body)?.encode_to_vec())
    }
    fn wire<M: WireMessage>(body: &[u8]) -> Result<Vec<u8>, MessageError> {
        Ok(M::decode_body(body)?.encode_to_vec())
    }
    Some(match full_name.strip_prefix("nibble.v1.")? {
        "Capability" => plain::<v1::Capability>(body),
        "CapabilityUpdate" => plain::<v1::CapabilityUpdate>(body),
        "ClipAck" => plain::<v1::ClipAck>(body),
        "ClipItemId" => plain::<v1::ClipItemId>(body),
        "ClipOffer" => plain::<v1::ClipOffer>(body),
        "ClipRep" => plain::<v1::ClipRep>(body),
        "ClipRequest" => plain::<v1::ClipRequest>(body),
        "DeviceInfoUpdate" => plain::<v1::DeviceInfoUpdate>(body),
        "DiscoveryKeyUpdate" => plain::<v1::DiscoveryKeyUpdate>(body),
        "Envelope" => wire::<v1::Envelope>(body),
        "Error" => plain::<v1::Error>(body),
        "FileAnswer" => plain::<v1::FileAnswer>(body),
        "FileCancel" => plain::<v1::FileCancel>(body),
        "FileDone" => plain::<v1::FileDone>(body),
        "FileEntry" => plain::<v1::FileEntry>(body),
        "FileOffer" => plain::<v1::FileOffer>(body),
        "FileRequest" => plain::<v1::FileRequest>(body),
        "FsEntry" => plain::<v1::FsEntry>(body),
        "FsReply" => wire::<v1::FsReply>(body),
        "FsRequest" => wire::<v1::FsRequest>(body),
        "Hello" => plain::<v1::Hello>(body),
        "Limits" => plain::<v1::Limits>(body),
        "PairAccept" => plain::<v1::PairAccept>(body),
        "PairComplete" => plain::<v1::PairComplete>(body),
        "PairConfirm" => plain::<v1::PairConfirm>(body),
        "PairEnvelope" => wire::<v1::PairEnvelope>(body),
        "PairReject" => plain::<v1::PairReject>(body),
        "PairRequest" => plain::<v1::PairRequest>(body),
        "PairShare" => plain::<v1::PairShare>(body),
        "Ping" => plain::<v1::Ping>(body),
        "Pong" => plain::<v1::Pong>(body),
        "StreamHeader" => wire::<v1::StreamHeader>(body),
        "Unpair" => plain::<v1::Unpair>(body),
        _ => return None,
    })
}

fn decode<M: WireMessage>(body: &Bytes) -> Result<M, ReadError> {
    Ok(M::decode_body(body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{Hello, Ping, StreamKind};

    fn cap(name: &str, version: u32) -> Capability {
        Capability {
            name: name.into(),
            version,
            params: Default::default(),
        }
    }

    fn hello(caps: Vec<Capability>) -> Envelope {
        Envelope {
            msg_id: 1,
            body: Some(envelope::Body::Hello(Hello {
                caps,
                ..Default::default()
            })),
        }
    }

    #[test]
    fn control_round_trip_in_two_chunks() {
        let msgs = [
            hello(vec![cap("clip.text", 1)]),
            Envelope {
                msg_id: 2,
                body: Some(envelope::Body::Ping(Ping { nonce: 7 })),
            },
            Envelope::default(),
        ];
        let mut wire = BytesMut::new();
        for m in &msgs {
            m.encode_frame(&mut wire).unwrap();
        }
        let (a, b) = wire.split_at(5);
        let mut reader = ControlReader::new();
        let mut got = Vec::new();
        for mut chunk in [a, b] {
            while let Some(m) = reader.read(&mut chunk).unwrap() {
                got.push(m);
            }
        }
        reader.finish().unwrap();
        assert_eq!(got, msgs);
    }

    #[test]
    fn caps_limits_are_fatal() {
        assert!(Envelope::decode_body(&hello(vec![cap("x", 1); 32]).encode_to_vec()).is_ok());
        let cases = [
            (
                hello(vec![cap("x", 1); 33]),
                CapsError::TooMany { count: 33 },
            ),
            (
                hello(vec![cap("a", 1), cap(&"n".repeat(65), 1)]),
                CapsError::NameTooLong { index: 1 },
            ),
            (
                hello(vec![cap("a", 0)]),
                CapsError::ZeroVersion { index: 0 },
            ),
        ];
        for (env, want) in cases {
            assert_eq!(
                Envelope::decode_body(&env.encode_to_vec()),
                Err(MessageError::Caps(want))
            );
        }
        let mut c = cap("a", 1);
        c.params = (0..9).map(|i| (i.to_string(), String::new())).collect();
        assert_eq!(check_caps(&[c]), Err(CapsError::TooManyParams { index: 0 }));
        let mut c = cap("a", 1);
        c.params.insert("k".into(), "v".repeat(65));
        assert_eq!(check_caps(&[c]), Err(CapsError::ParamTooLong { index: 0 }));
    }

    #[test]
    fn stream_header_then_raw_bytes() {
        let hdr = StreamHeader {
            kind: StreamKind::ClipPayload as i32,
            transfer_id: 3,
            size: 5,
        };
        let mut wire = BytesMut::new();
        hdr.encode_frame(&mut wire).unwrap();
        wire.extend_from_slice(b"hello");
        let mut reader = StreamHeaderReader::new();
        let mut input = &wire[..];
        assert_eq!(reader.read(&mut input).unwrap(), Some(hdr));
        assert_eq!(input, b"hello");
    }

    #[test]
    fn every_message_name_dispatches() {
        for name in MESSAGE_NAMES {
            assert_eq!(reencode_by_name(name, &[]), Some(Ok(vec![])), "{name}");
        }
        assert_eq!(reencode_by_name("nibble.v1.Nope", &[]), None);
    }

    #[test]
    fn invalid_utf8_is_decode_failed() {
        // Envelope{hello{display_name = "\xff"}}
        let body = [0x52, 0x03, 0x1a, 0x01, 0xff];
        let err = Envelope::decode_body(&body).unwrap_err();
        assert_eq!(err.kind(), "decode_failed");
    }

    #[test]
    fn errors_do_not_show_data() {
        let body = [0x52, 0x03, 0x1a, 0x01, 0xff];
        let err = Envelope::decode_body(&body).unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(!text.contains("255") && !text.contains("\\xff") && !text.contains("0xff"));
    }
}
