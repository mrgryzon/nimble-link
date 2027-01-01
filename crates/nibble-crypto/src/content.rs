// SPDX-License-Identifier: GPL-3.0-or-later
//! The clipboard content hash (docs/protocol/05 §5.2) and the per-process log tag of 07 §7.6.
//!
//! ```text
//! hash(mime, data) = BLAKE3-256("nibble clip v1" || mime || 0x00 || data)
//! ```
//! Content hashes are **never logged** (05 §5.2); `Debug` shows nothing of them. If a log line
//! must show that two events concern the same content, use [`LogKey::tag`].

use std::fmt;

use aws_lc_rs::hmac;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::random::fill_random;

/// Domain-separation prefix of the content hash.
pub const CONTENT_HASH_LABEL: &[u8] = b"nibble clip v1";
/// Length of a content hash.
pub const CONTENT_HASH_LEN: usize = nibble_proto::limits::CONTENT_HASH_BYTES;
/// The one MIME type of v1.0, in canonical form (05 §5.2).
pub const MIME_TEXT_PLAIN_UTF8: &str = "text/plain;charset=utf-8";

/// A content hash. Never logged: `Debug` is redacted.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentHash([u8; CONTENT_HASH_LEN]);

impl ContentHash {
    /// Wrap 32 bytes from the wire (`ClipRep.hash`), for comparison.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.try_into().ok()?))
    }

    /// The 32 bytes.
    pub fn as_bytes(&self) -> &[u8; CONTENT_HASH_LEN] {
        &self.0
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContentHash(<redacted>)")
    }
}

/// Data that is not valid for its MIME type (05 §5.2). Kinds match the `content-hash` vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ContentError {
    /// `text/plain;charset=utf-8` data that is not valid UTF-8.
    #[error("text is not valid UTF-8")]
    InvalidUtf8,
    /// `text/plain;charset=utf-8` data that is empty.
    #[error("text is empty")]
    Empty,
}

impl ContentError {
    /// The vector error kind (10 §10.3 `content-hash`).
    pub fn kind(&self) -> &'static str {
        match self {
            ContentError::InvalidUtf8 => "invalid_utf8",
            ContentError::Empty => "empty",
        }
    }
}

/// The hash of `data` under the canonical MIME type `mime`. For `text/plain;charset=utf-8` the
/// data must be non-empty UTF-8; other types are hashed as given. The bytes are used exactly,
/// with no normalisation of any kind.
pub fn content_hash(mime: &str, data: &[u8]) -> Result<ContentHash, ContentError> {
    if mime == MIME_TEXT_PLAIN_UTF8 {
        if data.is_empty() {
            return Err(ContentError::Empty);
        }
        if std::str::from_utf8(data).is_err() {
            return Err(ContentError::InvalidUtf8);
        }
    }
    let mut h = blake3::Hasher::new();
    h.update(CONTENT_HASH_LABEL);
    h.update(mime.as_bytes());
    h.update(&[0]);
    h.update(data);
    Ok(ContentHash(*h.finalize().as_bytes()))
}

/// The per-process log key of 07 §7.6: 32 random bytes, generated at process start and never
/// written anywhere.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct LogKey([u8; 32]);

impl LogKey {
    /// A new random key.
    pub fn generate() -> Self {
        let mut k = Self([0u8; 32]);
        fill_random(&mut k.0);
        k
    }

    /// `HMAC-SHA256(log_key, content_hash)[0..8]` as 16 hex characters: correlates log lines
    /// within this process only.
    pub fn tag(&self, hash: &ContentHash) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.0);
        let mac = hmac::sign(&key, hash.as_bytes());
        data_encoding::HEXLOWER.encode(&mac.as_ref()[..8])
    }
}

impl fmt::Debug for LogKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LogKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_rules() {
        assert_eq!(
            content_hash(MIME_TEXT_PLAIN_UTF8, b""),
            Err(ContentError::Empty)
        );
        assert_eq!(
            content_hash(MIME_TEXT_PLAIN_UTF8, b"\xff"),
            Err(ContentError::InvalidUtf8)
        );
        let a = content_hash(MIME_TEXT_PLAIN_UTF8, b"a\r\n").unwrap();
        let b = content_hash(MIME_TEXT_PLAIN_UTF8, b"a\n").unwrap();
        assert_ne!(a, b, "no normalisation");
        assert_eq!(format!("{a:?}"), "ContentHash(<redacted>)");
        // The 0x00 separator keeps mime and data apart.
        assert_ne!(
            content_hash("a", b"bc").unwrap(),
            content_hash("ab", b"c").unwrap()
        );
    }

    #[test]
    fn log_tags_are_per_key() {
        let h = content_hash(MIME_TEXT_PLAIN_UTF8, b"123456").unwrap();
        let k1 = LogKey::generate();
        let k2 = LogKey::generate();
        assert_eq!(k1.tag(&h), k1.tag(&h));
        assert_ne!(k1.tag(&h), k2.tag(&h));
        assert_eq!(k1.tag(&h).len(), 16);
    }
}
