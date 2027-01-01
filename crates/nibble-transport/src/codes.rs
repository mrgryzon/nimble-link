// SPDX-License-Identifier: GPL-3.0-or-later
//! QUIC application error codes: connection close codes (docs/protocol/07 §7.2) and stream
//! reset / stop-sending codes (07 §7.4).

use std::fmt;

use quinn::VarInt;

/// A connection close code (07 §7.2). Unknown received codes are kept as [`CloseCode::Other`]
/// and treated as `PROTOCOL_VIOLATION` for logging and backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloseCode {
    /// 0x0: normal end.
    NoError,
    /// 0x1: malformed frame or protobuf, wrong first message, stream misuse, ...
    ProtocolViolation,
    /// 0x2: the peer's `proto_minor` is below our minimum.
    UnsupportedVersion,
    /// 0x3: sent after `Unpair`.
    Unpaired,
    /// 0x4: deduplication closed the losing connection (03 §3.4).
    DuplicateConnection,
    /// 0x5: no `Hello` within 5 s.
    HelloTimeout,
    /// 0x6: the peer keeps sending far above the rate limits.
    RateLimited,
    /// 0x7: a control frame over 64 KiB.
    FrameTooLarge,
    /// 0x8: the process is stopping.
    ShuttingDown,
    /// 0x10: pairing completed (sent by R).
    Paired,
    /// 0x11: pairing failed.
    PairingFailed,
    /// Any other code (received only).
    Other(u64),
}

impl CloseCode {
    /// The numeric code.
    pub fn as_u64(self) -> u64 {
        match self {
            CloseCode::NoError => 0x0,
            CloseCode::ProtocolViolation => 0x1,
            CloseCode::UnsupportedVersion => 0x2,
            CloseCode::Unpaired => 0x3,
            CloseCode::DuplicateConnection => 0x4,
            CloseCode::HelloTimeout => 0x5,
            CloseCode::RateLimited => 0x6,
            CloseCode::FrameTooLarge => 0x7,
            CloseCode::ShuttingDown => 0x8,
            CloseCode::Paired => 0x10,
            CloseCode::PairingFailed => 0x11,
            CloseCode::Other(c) => c,
        }
    }

    /// Parse a received code.
    pub fn from_u64(code: u64) -> Self {
        match code {
            0x0 => CloseCode::NoError,
            0x1 => CloseCode::ProtocolViolation,
            0x2 => CloseCode::UnsupportedVersion,
            0x3 => CloseCode::Unpaired,
            0x4 => CloseCode::DuplicateConnection,
            0x5 => CloseCode::HelloTimeout,
            0x6 => CloseCode::RateLimited,
            0x7 => CloseCode::FrameTooLarge,
            0x8 => CloseCode::ShuttingDown,
            0x10 => CloseCode::Paired,
            0x11 => CloseCode::PairingFailed,
            c => CloseCode::Other(c),
        }
    }

    /// As a QUIC varint.
    pub fn varint(self) -> VarInt {
        VarInt::from_u64(self.as_u64()).unwrap_or(VarInt::from_u32(0x1))
    }

    /// The ASCII reason phrase we send with this code (≤ 64 bytes, no data, 03 §3.8).
    pub fn reason(self) -> &'static [u8] {
        match self {
            CloseCode::NoError => b"",
            CloseCode::ProtocolViolation => b"protocol violation",
            CloseCode::UnsupportedVersion => b"unsupported version",
            CloseCode::Unpaired => b"unpaired",
            CloseCode::DuplicateConnection => b"duplicate connection",
            CloseCode::HelloTimeout => b"hello timeout",
            CloseCode::RateLimited => b"rate limited",
            CloseCode::FrameTooLarge => b"frame too large",
            CloseCode::ShuttingDown => b"shutting down",
            CloseCode::Paired => b"paired",
            CloseCode::PairingFailed => b"pairing failed",
            CloseCode::Other(_) => b"",
        }
    }
}

impl fmt::Display for CloseCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CloseCode::NoError => f.write_str("NO_ERROR"),
            CloseCode::ProtocolViolation => f.write_str("PROTOCOL_VIOLATION"),
            CloseCode::UnsupportedVersion => f.write_str("UNSUPPORTED_VERSION"),
            CloseCode::Unpaired => f.write_str("UNPAIRED"),
            CloseCode::DuplicateConnection => f.write_str("DUPLICATE_CONNECTION"),
            CloseCode::HelloTimeout => f.write_str("HELLO_TIMEOUT"),
            CloseCode::RateLimited => f.write_str("RATE_LIMITED"),
            CloseCode::FrameTooLarge => f.write_str("FRAME_TOO_LARGE"),
            CloseCode::ShuttingDown => f.write_str("SHUTTING_DOWN"),
            CloseCode::Paired => f.write_str("PAIRED"),
            CloseCode::PairingFailed => f.write_str("PAIRING_FAILED"),
            CloseCode::Other(c) => write!(f, "unknown(0x{c:x})"),
        }
    }
}

/// A stream reset / stop-sending code (07 §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamCode {
    /// 0x100: no longer wanted (unknown `transfer_id`, stall, superseded, header timeout).
    Cancelled,
    /// 0x101: header or data larger than allowed or announced.
    TooLarge,
    /// 0x102: reserved (resumable transfers).
    HashMismatch,
    /// 0x103: the sender no longer holds the data.
    NotAvailable,
    /// 0x104: the stream kind is unknown or not negotiated.
    UnknownStreamKind,
    /// 0x105: too many requests to a shared folder now.
    Busy,
    /// Any other code (received only).
    Other(u64),
}

impl StreamCode {
    /// The numeric code.
    pub fn as_u64(self) -> u64 {
        match self {
            StreamCode::Cancelled => 0x100,
            StreamCode::TooLarge => 0x101,
            StreamCode::HashMismatch => 0x102,
            StreamCode::NotAvailable => 0x103,
            StreamCode::UnknownStreamKind => 0x104,
            StreamCode::Busy => 0x105,
            StreamCode::Other(c) => c,
        }
    }

    /// Parse a received code.
    pub fn from_u64(code: u64) -> Self {
        match code {
            0x100 => StreamCode::Cancelled,
            0x101 => StreamCode::TooLarge,
            0x102 => StreamCode::HashMismatch,
            0x103 => StreamCode::NotAvailable,
            0x104 => StreamCode::UnknownStreamKind,
            0x105 => StreamCode::Busy,
            c => StreamCode::Other(c),
        }
    }

    /// As a QUIC varint.
    pub fn varint(self) -> VarInt {
        VarInt::from_u64(self.as_u64()).unwrap_or(VarInt::from_u32(0x100))
    }
}

/// TLS alert `bad_certificate` (42) as a QUIC transport error code (0x100 + alert, RFC 9001
/// §4.8). A server that rejects our client key sends it, and with TLS 1.3 it arrives after the
/// client already considers the handshake complete (ADR 0002).
pub const TLS_BAD_CERTIFICATE: u64 = 0x100 + 42;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for c in [
            0x0u64, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x10, 0x11, 0x9, 0x42,
        ] {
            assert_eq!(CloseCode::from_u64(c).as_u64(), c);
        }
        for c in [0x100u64, 0x101, 0x102, 0x103, 0x104, 0x105, 0x106] {
            assert_eq!(StreamCode::from_u64(c).as_u64(), c);
        }
        for c in [
            CloseCode::NoError,
            CloseCode::ProtocolViolation,
            CloseCode::UnsupportedVersion,
            CloseCode::Unpaired,
            CloseCode::DuplicateConnection,
            CloseCode::HelloTimeout,
            CloseCode::RateLimited,
            CloseCode::FrameTooLarge,
            CloseCode::ShuttingDown,
            CloseCode::Paired,
            CloseCode::PairingFailed,
        ] {
            assert!(c.reason().len() <= 64 && c.reason().is_ascii());
        }
    }
}
