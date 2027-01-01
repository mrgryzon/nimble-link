// SPDX-License-Identifier: GPL-3.0-or-later
//! Pairing with an 8-digit code: the code, the PAKE and its confirmation MACs (docs/protocol/02
//! §2.7, ADR 0015).
//!
//! ```text
//! E2    = TLS-Exporter("EXPORTER-nibble-pair-v2", context = "", 32)
//! CI    = lv("nibble-pair v2") || lv(pk_I) || lv(pk_R)          (lv: one length byte, then the bytes)
//! ISK   = CPace-Ristretto255-SHA512(PRS = code, CI, sid = E2, ADa = "I", ADb = "R")
//! mac_I = HMAC-SHA256(ISK, "nibble-pair v2 confirm I" || E2 || pk_R || pk_I || Y_I || Y_R)
//! mac_R = HMAC-SHA256(ISK, "nibble-pair v2 confirm R" || E2 || pk_R || pk_I || Y_I || Y_R)
//! ```
//!
//! CPace itself is in [`crate::cpace`].

use std::fmt;

use aws_lc_rs::hmac;
use curve25519_dalek::Scalar;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::cpace::{self, ISK_LEN, Inputs};
use crate::identity::PublicKey;
use crate::pairing::{ChannelBinding, PAIR_EXPORTER_LEN, PAIRING_MAC_LEN, PairingMac};
use crate::random::fill_random;

/// Digits of a pairing code.
pub const CODE_DIGITS: usize = 8;
/// Length of a PAKE share `Y_I` / `Y_R` (an encoded ristretto255 element).
pub const CODE_SHARE_LEN: usize = nibble_proto::limits::PAIRING_SHARE_BYTES;

const CI_LABEL: &[u8] = b"nibble-pair v2";
const AD_I: &[u8] = b"I";
const AD_R: &[u8] = b"R";
const CONFIRM_LABEL: &[u8; 23] = b"nibble-pair v2 confirm ";
/// Codes are drawn from the largest multiple of 10^8 below 2^32, so that all are equally likely.
const CODE_SPACE: u32 = 100_000_000;
const CODE_LIMIT: u32 = u32::MAX - u32::MAX % CODE_SPACE;

/// An 8-digit pairing code: a secret like the pairing URI. Zeroized on drop, never in `Debug`.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingCode([u8; CODE_DIGITS]);

impl PairingCode {
    /// A fresh, uniformly random code (02 §2.2: one per attempt).
    pub fn generate() -> Self {
        loop {
            let mut raw = Zeroizing::new([0u8; 4]);
            fill_random(&mut *raw);
            if let Some(c) = Self::from_random(u32::from_be_bytes(*raw)) {
                return c;
            }
        }
    }

    /// `None`: draw again (a plain modulo would favour the low codes).
    fn from_random(mut v: u32) -> Option<Self> {
        if v >= CODE_LIMIT {
            return None;
        }
        let mut c = Self([0; CODE_DIGITS]);
        for d in c.0.iter_mut().rev() {
            *d = b'0' + (v % 10) as u8;
            v /= 10;
        }
        Some(c)
    }

    /// What the user typed: exactly 8 ASCII digits; white space and dashes are ignored.
    pub fn parse(s: &str) -> Option<Self> {
        let mut c = Self([0; CODE_DIGITS]);
        let mut n = 0;
        for ch in s.chars() {
            if ch.is_whitespace() || ch == '-' {
                continue;
            }
            *c.0.get_mut(n)? = u8::try_from(ch).ok().filter(u8::is_ascii_digit)?;
            n += 1;
        }
        (n == CODE_DIGITS).then_some(c)
    }

    /// `1234 5678`, for the screen.
    pub fn to_display(&self) -> Zeroizing<String> {
        let mut s = Zeroizing::new(String::with_capacity(CODE_DIGITS + 1));
        for (i, d) in self.0.iter().enumerate() {
            if i == CODE_DIGITS / 2 {
                s.push(' ');
            }
            s.push(char::from(*d));
        }
        s
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(<redacted>)")
    }
}

/// The peer's share is not a valid group element, is the identity, or is our own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid PAKE share")]
pub struct ShareError;

/// What both sides know about the connection: `E2` and the keys **as authenticated by TLS**.
#[derive(Clone)]
struct Context {
    binding: ChannelBinding,
    pk_r: PublicKey,
    pk_i: PublicKey,
}

impl Context {
    fn new(binding: &ChannelBinding, pk_r: &PublicKey, pk_i: &PublicKey) -> Self {
        Self {
            binding: binding.clone(),
            pk_r: *pk_r,
            pk_i: *pk_i,
        }
    }

    fn ci(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(3 + CI_LABEL.len() + 64);
        for part in [CI_LABEL, self.pk_i.as_bytes(), self.pk_r.as_bytes()] {
            out.push(part.len() as u8);
            out.extend_from_slice(part);
        }
        out
    }

    fn inputs<'a>(&'a self, ci: &'a [u8]) -> Inputs<'a> {
        Inputs {
            ci,
            sid: self.binding.code_bytes(),
            ad_i: AD_I,
            ad_r: AD_R,
        }
    }
}

/// The initiator between its share and the responder's.
pub struct CodeInitiator {
    secret: Zeroizing<Scalar>,
    share: [u8; CODE_SHARE_LEN],
    ctx: Context,
}

impl CodeInitiator {
    /// Commit to one guess of the code on this connection.
    pub fn start(
        code: &PairingCode,
        binding: &ChannelBinding,
        pk_r: &PublicKey,
        pk_i: &PublicKey,
    ) -> Self {
        Self::start_with(code, binding, pk_r, pk_i, cpace::random_scalar())
    }

    fn start_with(
        code: &PairingCode,
        binding: &ChannelBinding,
        pk_r: &PublicKey,
        pk_i: &PublicKey,
        secret: Zeroizing<Scalar>,
    ) -> Self {
        let ctx = Context::new(binding, pk_r, pk_i);
        let share = cpace::share(&code.0, &ctx.inputs(&ctx.ci()), &secret);
        Self { secret, share, ctx }
    }

    /// `Y_I`, for `PairRequest.share`.
    pub fn share(&self) -> &[u8; CODE_SHARE_LEN] {
        &self.share
    }

    /// Process `Y_R`. A wrong code is not an error here: the keys differ and the MACs show it.
    pub fn finish(self, share_r: &[u8]) -> Result<CodeKeys, ShareError> {
        // Our own share back: whoever does that does not know the code.
        if share_r == self.share {
            return Err(ShareError);
        }
        CodeKeys::new(&self.ctx, &self.secret, share_r, &self.share, share_r)
    }
}

impl fmt::Debug for CodeInitiator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CodeInitiator(<redacted>)")
    }
}

/// The responder's side: returns `Y_R` and the keys. Whether the initiator knew the code shows
/// only in its MAC.
pub fn code_respond(
    code: &PairingCode,
    binding: &ChannelBinding,
    pk_r: &PublicKey,
    pk_i: &PublicKey,
    share_i: &[u8],
) -> Result<([u8; CODE_SHARE_LEN], CodeKeys), ShareError> {
    respond_with(code, binding, pk_r, pk_i, share_i, &cpace::random_scalar())
}

fn respond_with(
    code: &PairingCode,
    binding: &ChannelBinding,
    pk_r: &PublicKey,
    pk_i: &PublicKey,
    share_i: &[u8],
    secret: &Scalar,
) -> Result<([u8; CODE_SHARE_LEN], CodeKeys), ShareError> {
    let ctx = Context::new(binding, pk_r, pk_i);
    let share = cpace::share(&code.0, &ctx.inputs(&ctx.ci()), secret);
    let keys = CodeKeys::new(&ctx, secret, share_i, share_i, &share)?;
    Ok((share, keys))
}

/// The PAKE output of one connection and the transcript its MACs confirm.
pub struct CodeKeys {
    /// Boxed: moving this must not leave copies behind.
    isk: Box<Zeroizing<[u8; ISK_LEN]>>,
    /// `E2 || pk_R || pk_I || Y_I || Y_R`.
    transcript: Zeroizing<[u8; TRANSCRIPT_LEN]>,
}

const TRANSCRIPT_LEN: usize = PAIR_EXPORTER_LEN + 2 * 32 + 2 * CODE_SHARE_LEN;

impl CodeKeys {
    /// `peer` is the one of the two shares that is not ours.
    fn new(
        ctx: &Context,
        secret: &Scalar,
        peer: &[u8],
        share_i: &[u8],
        share_r: &[u8],
    ) -> Result<Self, ShareError> {
        let isk = cpace::isk(&ctx.inputs(&ctx.ci()), secret, peer, share_i, share_r)
            .map_err(|_| ShareError)?;
        let mut transcript = Zeroizing::new([0u8; TRANSCRIPT_LEN]);
        let parts = [
            &ctx.binding.code_bytes()[..],
            ctx.pk_r.as_bytes(),
            ctx.pk_i.as_bytes(),
            share_i,
            share_r,
        ];
        for (to, from) in transcript.as_chunks_mut::<32>().0.iter_mut().zip(parts) {
            to.copy_from_slice(from.get(..32).ok_or(ShareError)?);
        }
        Ok(Self {
            isk: Box::new(isk),
            transcript,
        })
    }

    fn key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.isk[..])
    }

    fn message(&self, role: u8) -> Zeroizing<Vec<u8>> {
        let mut m = Zeroizing::new(Vec::with_capacity(CONFIRM_LABEL.len() + 1 + TRANSCRIPT_LEN));
        m.extend_from_slice(CONFIRM_LABEL);
        m.push(role);
        m.extend_from_slice(&self.transcript[..]);
        m
    }

    fn mac(&self, role: u8) -> PairingMac {
        let mut out = [0u8; PAIRING_MAC_LEN];
        out.copy_from_slice(hmac::sign(&self.key(), &self.message(role)).as_ref());
        PairingMac::from_array(out)
    }

    fn verify(&self, role: u8, mac: &[u8]) -> bool {
        // Constant time in the MAC value (aws-lc-rs `hmac::verify`).
        hmac::verify(&self.key(), &self.message(role), mac).is_ok()
    }

    /// `mac_I`, for `PairConfirm`.
    pub fn mac_i(&self) -> PairingMac {
        self.mac(b'I')
    }

    /// `mac_R`, for `PairAccept`.
    pub fn mac_r(&self) -> PairingMac {
        self.mac(b'R')
    }

    /// R's check of `PairConfirm.mac`: did the initiator know the code?
    pub fn verify_mac_i(&self, mac: &[u8]) -> bool {
        self.verify(b'I', mac)
    }

    /// I's check of `PairAccept.mac`: did the responder know the code?
    pub fn verify_mac_r(&self, mac: &[u8]) -> bool {
        self.verify(b'R', mac)
    }
}

impl fmt::Debug for CodeKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CodeKeys(<redacted>)")
    }
}

/// A whole run with chosen scalars, for the test vectors. Never for pairing: a scalar must be
/// fresh and secret.
#[doc(hidden)]
#[derive(Debug)]
pub struct VectorRun {
    pub share_i: [u8; CODE_SHARE_LEN],
    pub share_r: [u8; CODE_SHARE_LEN],
    pub isk: Vec<u8>,
    pub mac_i: PairingMac,
    pub mac_r: PairingMac,
}

/// See [`VectorRun`]. The scalars are little-endian and below the group order.
#[doc(hidden)]
pub fn run_for_vectors(
    code: &PairingCode,
    binding: &ChannelBinding,
    pk_r: &PublicKey,
    pk_i: &PublicKey,
    scalar_i: [u8; 32],
    scalar_r: [u8; 32],
) -> VectorRun {
    let [scalar_i, scalar_r] =
        [scalar_i, scalar_r].map(|b| Zeroizing::new(Scalar::from_bytes_mod_order(b)));
    let i = CodeInitiator::start_with(code, binding, pk_r, pk_i, scalar_i);
    let share_i = *i.share();
    let (share_r, r) =
        respond_with(code, binding, pk_r, pk_i, &share_i, &scalar_r).expect("a valid share");
    let k = i.finish(&share_r).expect("a valid share");
    assert!(r.verify_mac_i(k.mac_i().as_bytes()) && k.verify_mac_r(r.mac_r().as_bytes()));
    VectorRun {
        share_i,
        share_r,
        isk: k.isk.to_vec(),
        mac_i: k.mac_i(),
        mac_r: k.mac_r(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    fn hex(s: &str) -> Vec<u8> {
        data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap()
    }

    /// draft-irtf-cfrg-cpace-21, B.3.11: these must abort the protocol.
    const BAD_SHARES: [&str; 2] = [
        "2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c",
        "0000000000000000000000000000000000000000000000000000000000000000",
    ];

    struct Setup {
        code: PairingCode,
        e: ChannelBinding,
        r: PublicKey,
        i: PublicKey,
    }

    fn setup() -> Setup {
        Setup {
            code: PairingCode::parse("1234 5678").unwrap(),
            e: ChannelBinding::from_bytes([7; 32]),
            r: Identity::from_secret_bytes(&[1; 32]).unwrap().public_key(),
            i: Identity::from_secret_bytes(&[2; 32]).unwrap().public_key(),
        }
    }

    #[test]
    fn both_sides_agree_and_the_macs_do_not_reflect() {
        let s = setup();
        let i = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
        let (yr, r) = code_respond(&s.code, &s.e, &s.r, &s.i, i.share()).unwrap();
        let k = i.finish(&yr).unwrap();
        assert!(r.verify_mac_i(k.mac_i().as_bytes()));
        assert!(k.verify_mac_r(r.mac_r().as_bytes()));
        assert!(!k.verify_mac_r(k.mac_i().as_bytes()), "no reflection");
        assert!(!r.verify_mac_i(&k.mac_i().as_bytes()[..31]));
        assert!(!r.verify_mac_i(&[]));
    }

    #[test]
    fn every_input_is_bound() {
        let s = setup();
        let other_code = PairingCode::parse("12345679").unwrap();
        let other_e = ChannelBinding::from_bytes([8; 32]);
        let x = Identity::from_secret_bytes(&[3; 32]).unwrap().public_key();
        let cases = [
            ("code", &other_code, &s.e, &s.r, &s.i),
            ("connection", &s.code, &other_e, &s.r, &s.i),
            ("responder key", &s.code, &s.e, &x, &s.i),
            ("initiator key", &s.code, &s.e, &s.r, &x),
            ("roles", &s.code, &s.e, &s.i, &s.r),
        ];
        for (what, code, e, r, i) in cases {
            let init = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
            let (yr, rk) = code_respond(code, e, r, i, init.share()).unwrap();
            let ik = init.finish(&yr).unwrap();
            assert!(!rk.verify_mac_i(ik.mac_i().as_bytes()), "{what}");
            assert!(!ik.verify_mac_r(rk.mac_r().as_bytes()), "{what}");
        }
    }

    #[test]
    fn bad_shares_are_refused() {
        let s = setup();
        let mut shares: Vec<Vec<u8>> = BAD_SHARES.iter().map(|h| hex(h)).collect();
        shares.extend([vec![], vec![0; 31], vec![0; 33], vec![0xff; 32]]);
        for bad in &shares {
            assert_eq!(
                code_respond(&s.code, &s.e, &s.r, &s.i, bad).err(),
                Some(ShareError)
            );
            let i = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
            assert_eq!(i.finish(bad).err(), Some(ShareError));
        }
        // Our own share back: whoever does that does not know the code.
        let i = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
        let own = *i.share();
        assert_eq!(i.finish(&own).err(), Some(ShareError));
    }

    #[test]
    fn shares_are_fresh() {
        let s = setup();
        let a = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
        let b = CodeInitiator::start(&s.code, &s.e, &s.r, &s.i);
        assert_ne!(a.share(), b.share());
        let r1 = code_respond(&s.code, &s.e, &s.r, &s.i, a.share())
            .unwrap()
            .0;
        let r2 = code_respond(&s.code, &s.e, &s.r, &s.i, a.share())
            .unwrap()
            .0;
        assert_ne!(r1, r2);
    }

    #[test]
    fn codes_parse_and_show() {
        for ok in [
            "12345678",
            "1234 5678",
            "1234-5678",
            " 1 2-3 4\u{a0}5678\n",
            "1234\u{202f}5678",
        ] {
            let c = PairingCode::parse(ok).unwrap_or_else(|| panic!("{ok:?}"));
            assert_eq!(*c.to_display(), "1234 5678");
        }
        for bad in [
            "",
            "1234567",
            "123456789",
            "1234567a",
            "1234_5678",
            "+1234567",
            "١٢٣٤٥٦٧٨",
            "12345678\0",
        ] {
            assert!(PairingCode::parse(bad).is_none(), "{bad:?}");
        }
        assert_eq!(
            *PairingCode::parse("00000001").unwrap().to_display(),
            "0000 0001"
        );
        assert!(!format!("{:?}", PairingCode::parse("12345678")).contains("1234"));
    }

    #[test]
    fn codes_are_uniform() {
        assert_eq!(CODE_LIMIT, 4_200_000_000);
        assert!(PairingCode::from_random(CODE_LIMIT).is_none());
        assert!(PairingCode::from_random(u32::MAX).is_none());
        let top = PairingCode::from_random(CODE_LIMIT - 1).unwrap();
        assert_eq!(*top.to_display(), "9999 9999");
        assert_eq!(
            *PairingCode::from_random(100_000_001).unwrap().to_display(),
            "0000 0001"
        );
        // Every digit value shows up in every place (fails by chance with p < 1e-40).
        let mut seen = [[false; 10]; CODE_DIGITS];
        for _ in 0..1_000 {
            for (place, d) in PairingCode::generate().0.iter().enumerate() {
                seen[place][usize::from(d - b'0')] = true;
            }
        }
        assert!(seen.iter().flatten().all(|s| *s));
    }
}
