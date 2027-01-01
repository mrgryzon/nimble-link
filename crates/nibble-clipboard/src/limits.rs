// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded reading helpers for backend implementers.

use std::io::Read;

use crate::ClipboardError;

/// Reads at most `max_bytes` from `r`. If the source has more, returns
/// [`ClipboardError::TooLarge`] after reading `max_bytes + 1` bytes (never buffers more than that).
/// Blocking: call it on a blocking thread, never on the event thread.
pub fn read_capped<R: Read>(r: R, max_bytes: usize) -> Result<Vec<u8>, ClipboardError> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    r.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| ClipboardError::Io(e.to_string()))?;
    if buf.len() > max_bytes {
        return Err(ClipboardError::TooLarge { max_bytes });
    }
    Ok(buf)
}

/// Validates UTF-8 and rejects empty text (docs/protocol/05 §5.2: empty is never synced).
pub fn decode_text(bytes: Vec<u8>) -> Result<String, ClipboardError> {
    if bytes.is_empty() {
        return Err(ClipboardError::Empty);
    }
    String::from_utf8(bytes).map_err(|_| ClipboardError::InvalidUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_boundary() {
        assert_eq!(read_capped(&b"abcd"[..], 4).unwrap(), b"abcd");
        assert_eq!(
            read_capped(&b"abcde"[..], 4),
            Err(ClipboardError::TooLarge { max_bytes: 4 })
        );
        assert_eq!(read_capped(&b""[..], 0).unwrap(), b"");
    }

    #[test]
    fn cap_does_not_read_unbounded() {
        let r = std::io::repeat(b'x');
        assert_eq!(
            read_capped(r, 1024),
            Err(ClipboardError::TooLarge { max_bytes: 1024 })
        );
    }

    #[test]
    fn decode() {
        assert_eq!(decode_text("hé".as_bytes().to_vec()).unwrap(), "hé");
        assert_eq!(
            decode_text(vec![0xff, 0xfe]),
            Err(ClipboardError::InvalidUtf8)
        );
        assert_eq!(decode_text(vec![]), Err(ClipboardError::Empty));
    }
}
