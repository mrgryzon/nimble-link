// SPDX-License-Identifier: GPL-3.0-or-later
//! HKDF-SHA256 (RFC 5869).
//!
//! Protocol v1.0 derives no key with HKDF: TLS does its own key schedule, and pairing and
//! discovery use HMAC directly (02 §2.4, 06 §6.2). This minimal helper exists for local key
//! derivation (e.g. wrapping keys for storage, 01 §1.6) so callers need not reach for another
//! crate. Use a distinct `info` per purpose.

use aws_lc_rs::hkdf;

/// Requested output longer than HKDF-SHA256 allows (255 × 32 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("HKDF output too long")]
pub struct HkdfError;

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// `HKDF-Expand(HKDF-Extract(salt, ikm), info, out.len())` into `out`.
pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) -> Result<(), HkdfError> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let info = [info];
    prk.expand(&info, Len(out.len()))
        .and_then(|okm| okm.fill(out))
        .map_err(|_| HkdfError)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5869 Appendix A.1.
    #[test]
    fn rfc5869_case_1() {
        let hex = |s: &str| data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap();
        let mut okm = [0u8; 42];
        hkdf_sha256(
            &hex("000102030405060708090a0b0c"),
            &[0x0b; 22],
            &hex("f0f1f2f3f4f5f6f7f8f9"),
            &mut okm,
        )
        .unwrap();
        assert_eq!(
            okm.to_vec(),
            hex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
            )
        );
        let mut too_long = vec![0u8; 255 * 32 + 1];
        assert_eq!(hkdf_sha256(b"", b"k", b"", &mut too_long), Err(HkdfError));
    }
}
