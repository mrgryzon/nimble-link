// SPDX-License-Identifier: GPL-3.0-or-later
//! Framing of QUIC packets in a TCP stream (docs/protocol/03 §3.9): `u16 big endian length`,
//! then that many bytes. Lengths 0 and above [`MAX_PACKET`] end the connection.

use bytes::{Buf, BufMut, Bytes, BytesMut};

/// Longest QUIC packet on a TCP connection, for both directions. It bounds what one peer can make
/// us hold for a packet that is not complete, and leaves room above what we send today.
pub const MAX_PACKET: usize = 16_384;

const PREFIX: usize = 2;

/// A length the framing does not allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("packet length {0} is not allowed")]
pub struct BadLength(pub usize);

/// Splits a byte stream into packets. It never reserves memory because of a stated length.
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: BytesMut,
}

impl FrameReader {
    /// The buffer to append received bytes to, with room for at least `room` more.
    pub fn buffer(&mut self, room: usize) -> &mut BytesMut {
        self.buf.reserve(room);
        &mut self.buf
    }

    /// The next complete packet; `None` if more bytes are needed.
    pub fn next_packet(&mut self) -> Result<Option<Bytes>, BadLength> {
        let Some(prefix) = self.buf.first_chunk::<PREFIX>() else {
            return Ok(None);
        };
        let len = usize::from(u16::from_be_bytes(*prefix));
        if len == 0 || len > MAX_PACKET {
            return Err(BadLength(len));
        }
        if self.buf.len() < PREFIX + len {
            return Ok(None);
        }
        self.buf.advance(PREFIX);
        let packet = Bytes::copy_from_slice(&self.buf[..len]);
        self.buf.advance(len);
        Ok(Some(packet))
    }
}

/// Append `packet` to `out`, unless that would make `out` longer than `limit` or the packet has a
/// length the framing does not allow. Returns whether it was appended.
pub fn put_packet(out: &mut BytesMut, packet: &[u8], limit: usize) -> bool {
    let len = packet.len();
    if len == 0 || len > MAX_PACKET || out.len() + PREFIX + len > limit {
        return false;
    }
    out.put_u16(len as u16);
    out.extend_from_slice(packet);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn read_all(r: &mut FrameReader, bytes: &[u8]) -> Result<Vec<Bytes>, BadLength> {
        r.buffer(bytes.len()).extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(p) = r.next_packet()? {
            out.push(p);
        }
        Ok(out)
    }

    #[test]
    fn lengths_at_the_limits() {
        let mut out = BytesMut::new();
        assert!(!put_packet(&mut out, &[], usize::MAX));
        assert!(!put_packet(&mut out, &vec![7; MAX_PACKET + 1], usize::MAX));
        assert!(out.is_empty());
        assert!(put_packet(&mut out, &vec![7; MAX_PACKET], usize::MAX));
        let got = read_all(&mut FrameReader::default(), &out).unwrap();
        assert_eq!(got, [vec![7u8; MAX_PACKET]]);

        assert_eq!(
            read_all(&mut FrameReader::default(), &[0, 0]),
            Err(BadLength(0))
        );
        // Refused as soon as the length is known, without a byte of the packet.
        let over = (MAX_PACKET as u16 + 1).to_be_bytes();
        assert_eq!(
            read_all(&mut FrameReader::default(), &over),
            Err(BadLength(MAX_PACKET + 1))
        );
    }

    #[test]
    fn the_queue_limit_counts_the_prefix() {
        let mut out = BytesMut::new();
        assert!(!put_packet(&mut out, &[1; 9], 10));
        assert!(put_packet(&mut out, &[1; 8], 10));
        assert!(!put_packet(&mut out, &[1], 10));
        assert_eq!(out.len(), 10);
    }

    proptest! {
        /// However the stream is cut, the same packets come out.
        #[test]
        fn any_split_gives_the_same_packets(
            packets in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..300), 0..20),
            cuts in proptest::collection::vec(1usize..200, 1..50),
        ) {
            let mut wire = BytesMut::new();
            for p in &packets {
                prop_assert!(put_packet(&mut wire, p, usize::MAX));
            }
            let mut r = FrameReader::default();
            let mut got = Vec::new();
            let mut rest = &wire[..];
            let mut cuts = cuts.into_iter().cycle();
            while !rest.is_empty() {
                let (now, later) = rest.split_at(cuts.next().unwrap().min(rest.len()));
                got.extend(read_all(&mut r, now).unwrap());
                rest = later;
            }
            prop_assert_eq!(got, packets);
            prop_assert_eq!(r.next_packet(), Ok(None));
        }

        /// Any bytes: no panic, and never more kept than one incomplete packet.
        #[test]
        fn garbage_is_bounded(bytes in proptest::collection::vec(any::<u8>(), 0..70_000)) {
            let mut r = FrameReader::default();
            if read_all(&mut r, &bytes).is_ok() {
                prop_assert!(r.buf.len() < PREFIX + MAX_PACKET);
            }
        }
    }
}
