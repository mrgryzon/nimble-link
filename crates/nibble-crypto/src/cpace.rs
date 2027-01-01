// SPDX-License-Identifier: GPL-3.0-or-later
//! CPace (draft-irtf-cfrg-cpace-21), the suite CPACE-RISTR255-SHA512 in initiator-responder mode,
//! as far as pairing with a code needs it (docs/protocol/02 §2.7, ADR 0015).
//!
//! ```text
//! g   = map(SHA-512(lv(DSI) || lv(PRS) || lv(zero padding) || lv(CI) || lv(sid)))
//! Y   = y * g                                        (each side its own secret y)
//! K   = y * Y_peer                                   (an invalid Y_peer or K = 1: abort)
//! ISK = SHA-512(lv(DSI || "_ISK") || lv(sid) || lv(K) || lv(Y_I) || lv(ADa) || lv(Y_R) || lv(ADb))
//! ```
//!
//! The group is `curve25519-dalek`'s, whose operations on secrets take constant time. Nothing here
//! branches on a secret or uses one as an index.

use aws_lc_rs::digest;
use curve25519_dalek::{
    RistrettoPoint, Scalar, ristretto::CompressedRistretto, traits::IsIdentity,
};
use zeroize::Zeroizing;

use crate::random::fill_random;

/// An encoded group element.
pub(crate) const ELEMENT_LEN: usize = 32;
/// The output `ISK`.
pub(crate) const ISK_LEN: usize = 64;

const DSI: &[u8] = b"CPaceRistretto255";
const DSI_ISK: &[u8] = b"CPaceRistretto255_ISK";
/// SHA-512's input block.
const HASH_BLOCK: usize = 128;
/// Up to here, a length is one byte in the draft's encoding (LEB128).
const MAX_FIELD: usize = 127;

/// The peer's share is not a valid group element, or is the identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvalidShare;

/// The public inputs of a run, equal on both sides.
#[derive(Clone, Copy)]
pub(crate) struct Inputs<'a> {
    /// `CI`, the channel identifier.
    pub ci: &'a [u8],
    /// `sid`, the session ID.
    pub sid: &'a [u8],
    /// `ADa`, the initiator's associated data.
    pub ad_i: &'a [u8],
    /// `ADb`, the responder's.
    pub ad_r: &'a [u8],
}

/// SHA-512 over the fields, each with its length in front.
fn hash(fields: &[&[u8]]) -> Zeroizing<[u8; ISK_LEN]> {
    let mut h = digest::Context::new(&digest::SHA512);
    for field in fields {
        // Our fields are all of a fixed, short length.
        assert!(field.len() <= MAX_FIELD, "a CPace field is too long");
        h.update(&[field.len() as u8]);
        h.update(field);
    }
    let mut out = Zeroizing::new([0; ISK_LEN]);
    out.copy_from_slice(h.finish().as_ref());
    out
}

/// A secret scalar: 64 random bytes modulo the group order, so without a bias.
pub(crate) fn random_scalar() -> Zeroizing<Scalar> {
    let mut wide = Zeroizing::new([0; 64]);
    fill_random(&mut *wide);
    Zeroizing::new(Scalar::from_bytes_mod_order_wide(&wide))
}

/// The generator, which depends on the password `prs`: as secret as that.
fn generator(prs: &[u8], inputs: &Inputs<'_>) -> Zeroizing<RistrettoPoint> {
    // The padding makes `DSI` and `PRS` fill the first block of the hash.
    let used = 1 + DSI.len() + 1 + prs.len() + 1;
    let padding = &[0; HASH_BLOCK][..HASH_BLOCK.saturating_sub(used)];
    let uniform = hash(&[DSI, prs, padding, inputs.ci, inputs.sid]);
    Zeroizing::new(RistrettoPoint::from_uniform_bytes(&uniform))
}

/// Our share `Y`, for the secret `y`.
pub(crate) fn share(prs: &[u8], inputs: &Inputs<'_>, y: &Scalar) -> [u8; ELEMENT_LEN] {
    let point = Zeroizing::new(*generator(prs, inputs) * y);
    point.compress().to_bytes()
}

/// `ISK` from our secret `y`, the peer's share and both shares in their places.
pub(crate) fn isk(
    inputs: &Inputs<'_>,
    y: &Scalar,
    peer: &[u8],
    share_i: &[u8],
    share_r: &[u8],
) -> Result<Zeroizing<[u8; ISK_LEN]>, InvalidShare> {
    // `decompress` takes canonical encodings only.
    let point = CompressedRistretto::from_slice(peer)
        .ok()
        .and_then(|c| c.decompress())
        .ok_or(InvalidShare)?;
    let k = Zeroizing::new(point * y);
    // The group's order is prime: `K` is the identity only if the share is (or `y` is zero).
    if k.is_identity() {
        return Err(InvalidShare);
    }
    let k = Zeroizing::new(k.compress().to_bytes());
    Ok(hash(&[
        DSI_ISK,
        inputs.sid,
        &*k,
        share_i,
        inputs.ad_i,
        share_r,
        inputs.ad_r,
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap()
    }

    fn scalar(s: &str) -> Scalar {
        Scalar::from_canonical_bytes(hex(s).try_into().unwrap()).unwrap()
    }

    // draft-irtf-cfrg-cpace-21, B.3 (ristretto255 with SHA-512).
    const PRS: &[u8] = b"Password";
    const SCALAR_A: &str = "da3d23700a9e5699258aef94dc060dfda5ebb61f02a5ea77fad53f4ff0976d08";
    const SHARE_A: &str = "d6bac480f2c386c394efc7c47adb9925dcd2630b64f240c50f8d0eec482b9157";
    const SCALAR_B: &str = "d2316b454718c35362d83d69df6320f38578ed5984651435e2949762d900b80d";
    const SHARE_B: &str = "3ea7e0b19560d7c0b0f5734f63b955286dfa8232b5ebe63324e2d9e7433f7258";
    const ISK_IR: &str = "b69effbf61b51d56401c0f65601abe428de8206feaaf0e32198896dcae7b35cd\
                          2b38950a39dfd5d4a79164614c2984f7daa460b588c1e80c3fa2068af7900447";
    /// B.3.11: these must abort the protocol.
    const BAD_SHARES: [&str; 2] = [
        "2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c",
        "0000000000000000000000000000000000000000000000000000000000000000",
    ];

    #[test]
    fn draft_21_vectors() {
        let sid = hex("7e4b4791d6a8ef019b936c79fb7f2c57");
        let inputs = Inputs {
            ci: b"\x0bA_initiator\x0bB_responder",
            sid: &sid,
            ad_i: b"ADa",
            ad_r: b"ADb",
        };
        let (a, b) = (scalar(SCALAR_A), scalar(SCALAR_B));
        let (ya, yb) = (share(PRS, &inputs, &a), share(PRS, &inputs, &b));
        assert_eq!(ya.as_slice(), hex(SHARE_A), "B.3.2");
        assert_eq!(yb.as_slice(), hex(SHARE_B), "B.3.3");
        let i = isk(&inputs, &a, &yb, &ya, &yb).unwrap();
        let r = isk(&inputs, &b, &ya, &ya, &yb).unwrap();
        assert_eq!(i.as_slice(), hex(ISK_IR), "B.3.5, initiator");
        assert_eq!(r.as_slice(), hex(ISK_IR), "B.3.5, responder");
        for bad in BAD_SHARES {
            assert!(isk(&inputs, &a, &hex(bad), &ya, &yb).is_err(), "B.3.11");
        }
        assert!(isk(&inputs, &Scalar::ZERO, &yb, &ya, &yb).is_err());
    }

    #[test]
    #[should_panic(expected = "too long")]
    fn long_fields_are_not_encoded_wrongly() {
        hash(&[&[0; MAX_FIELD + 1]]);
    }
}
