// SPDX-License-Identifier: GPL-3.0-or-later
//! Ed25519 identity, validated public keys, RFC 7250 SPKI, device ID, fingerprint and the
//! discovery key (docs/protocol/01).

use std::fmt;
use std::str::FromStr;

use aws_lc_rs::digest;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use curve25519_dalek::edwards::CompressedEdwardsY;
use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::random::fill_random;

/// Length of an Ed25519 public key (`pk`).
pub const PUBLIC_KEY_LEN: usize = 32;
/// Length of the identity secret: the RFC 8032 32-byte seed.
pub const SECRET_KEY_LEN: usize = 32;
/// DER prefix of an Ed25519 `SubjectPublicKeyInfo` (RFC 8410); the 32-byte key follows (01 §1.2).
pub const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
/// Length of the whole SPKI: prefix + key.
pub const ED25519_SPKI_LEN: usize = 44;
/// Length of a device ID (01 §1.3).
pub const DEVICE_ID_LEN: usize = nibble_proto::limits::DEVICE_ID_BYTES;
/// Length of a discovery key (01 §1.5).
pub const DISC_KEY_LEN: usize = nibble_proto::limits::DISC_KEY_BYTES;

/// Why a public key was refused. Kinds match the `device-id` vectors (10 §10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// Not exactly 32 bytes (or, for an SPKI, not exactly 44 bytes with the Ed25519 prefix).
    #[error("public key has the wrong length or encoding")]
    InvalidLength,
    /// Not the canonical encoding of a point on the curve, or a point of small order (01 §1.2).
    #[error("public key is not a canonical encoding of a large-order point")]
    InvalidKey,
}

impl KeyError {
    /// The vector error kind (10 §10.3 `device-id`).
    pub fn kind(&self) -> &'static str {
        match self {
            KeyError::InvalidLength => "invalid_length",
            KeyError::InvalidKey => "invalid_key",
        }
    }
}

/// A 32-byte Ed25519 public key that passed the key validation of 01 §1.2: the canonical
/// encoding (RFC 8032 §5.1.3: `y < p`, not `x = 0` with the sign bit set) of a curve point that
/// is not of small order. There is no other way to build one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicKey([u8; PUBLIC_KEY_LEN]);

impl PublicKey {
    /// Validate a raw 32-byte key (01 §1.2).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let raw: [u8; PUBLIC_KEY_LEN] = bytes.try_into().map_err(|_| KeyError::InvalidLength)?;
        // `decompress_rfc8032` rejects y >= p, x = 0 with the sign bit, and non-points.
        let point = CompressedEdwardsY(raw)
            .decompress_rfc8032()
            .ok_or(KeyError::InvalidKey)?;
        // [8]A == identity.
        if point.is_small_order() {
            return Err(KeyError::InvalidKey);
        }
        Ok(Self(raw))
    }

    /// The 32-byte encoding.
    pub fn as_bytes(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.0
    }

    /// The RFC 7250 certificate entry for this key (01 §1.2).
    pub fn to_spki(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(ED25519_SPKI_LEN);
        v.extend_from_slice(&ED25519_SPKI_PREFIX);
        v.extend_from_slice(&self.0);
        v
    }

    /// Strict parse of a certificate entry: exactly the 12-byte prefix plus a valid key (01 §1.2).
    pub fn from_spki(der: &[u8]) -> Result<Self, KeyError> {
        if der.len() != ED25519_SPKI_LEN || der[..ED25519_SPKI_PREFIX.len()] != ED25519_SPKI_PREFIX
        {
            return Err(KeyError::InvalidLength);
        }
        Self::from_bytes(&der[ED25519_SPKI_PREFIX.len()..])
    }

    /// `SHA-256(pk)[0..16]` (01 §1.3).
    pub fn device_id(&self) -> DeviceId {
        let h = digest::digest(&digest::SHA256, &self.0);
        let mut id = [0u8; DEVICE_ID_LEN];
        id.copy_from_slice(&h.as_ref()[..DEVICE_ID_LEN]);
        DeviceId(id)
    }

    /// The human-comparable fingerprint (01 §1.4).
    pub fn fingerprint(&self) -> Fingerprint {
        let h = digest::digest(&digest::SHA256, &self.0);
        let b32 = BASE32_NOPAD.encode(h.as_ref());
        let mut fp = [0u8; 32];
        fp.copy_from_slice(&b32.as_bytes()[..32]);
        Fingerprint(fp)
    }

    /// b64url without padding (43 characters), as in the pairing URI (02 §2.1).
    pub fn to_b64url(&self) -> String {
        BASE64URL_NOPAD.encode(&self.0)
    }

    /// Strict b64url (no padding, canonical trailing bits), then key validation.
    pub fn from_b64url(s: &str) -> Result<Self, KeyError> {
        let v = BASE64URL_NOPAD
            .decode(s.as_bytes())
            .map_err(|_| KeyError::InvalidLength)?;
        Self::from_bytes(&v)
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.device_id())
    }
}

/// `SHA-256(pk)[0..16]` of a validated key (01 §1.3). Ordered byte-wise (dial rule, 03 §3.4).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId([u8; DEVICE_ID_LEN]);

/// A device ID string that is not 26 base32 characters of 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a device ID (26 base32 characters)")]
pub struct DeviceIdParseError;

impl DeviceId {
    /// Wrap 16 bytes, e.g. a `ClipItemId.origin` that is then compared with the TLS-derived ID.
    /// A device ID is always derived from an authenticated key (01 §1.3); this does not identify
    /// anyone by itself.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    /// The 16 bytes.
    pub fn as_bytes(&self) -> &[u8; DEVICE_ID_LEN] {
        &self.0
    }

    /// Machine form: base32 lowercase, 26 characters (also the `Display` form).
    pub fn to_machine(&self) -> String {
        BASE32_NOPAD.encode(&self.0).to_ascii_lowercase()
    }

    /// Display form: base32 uppercase, 26 characters.
    pub fn to_display(&self) -> String {
        BASE32_NOPAD.encode(&self.0)
    }

    /// Parse the machine or display form (either case, no padding, canonical trailing bits).
    pub fn parse(s: &str) -> Result<Self, DeviceIdParseError> {
        if s.len() != 26 {
            return Err(DeviceIdParseError);
        }
        let v = BASE32_NOPAD
            .decode(s.to_ascii_uppercase().as_bytes())
            .map_err(|_| DeviceIdParseError)?;
        Self::from_bytes(&v).ok_or(DeviceIdParseError)
    }
}

impl FromStr for DeviceId {
    type Err = DeviceIdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_machine())
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({self})")
    }
}

/// `base32_upper(SHA-256(pk))[0..32]` (01 §1.4).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    fn groups(&self, n: usize) -> String {
        self.0[..n * 4]
            .chunks(4)
            .map(|c| std::str::from_utf8(c).expect("base32 is ASCII"))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// Full form: 8 groups of 4 characters joined by `-`. A comparison always uses this.
    pub fn full(&self) -> String {
        self.groups(8)
    }

    /// Short form: the first 2 groups (`ABCD-EFGH`), for "key ABCD-EFGH…" labels.
    pub fn short(&self) -> String {
        self.groups(2)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// The identity secret had the wrong length or failed to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid identity secret")]
pub struct IdentityError;

/// The device identity: the Ed25519 seed and its public key (01 §1.1).
///
/// The seed is zeroized on drop and never appears in `Debug`. Storage is the caller's job
/// (`SecretStore`, 01 §1.6): [`Identity::secret_bytes`] and [`Identity::from_secret_bytes`]
/// convert to and from the 32-byte RFC 8032 seed, the only serialized form.
pub struct Identity {
    seed: Zeroizing<[u8; SECRET_KEY_LEN]>,
    pk: PublicKey,
}

impl Identity {
    /// A new identity from the system CSPRNG.
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; SECRET_KEY_LEN]);
        fill_random(seed.as_mut_slice());
        // A seed gives a valid key with overwhelming probability; retrying keeps this total.
        loop {
            if let Ok(id) = Self::from_secret_bytes(seed.as_slice()) {
                return id;
            }
            fill_random(seed.as_mut_slice());
        }
    }

    /// Load from the 32-byte seed (as stored by the caller).
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self, IdentityError> {
        let mut seed = Zeroizing::new([0u8; SECRET_KEY_LEN]);
        if bytes.len() != SECRET_KEY_LEN {
            return Err(IdentityError);
        }
        seed.copy_from_slice(bytes);
        let kp = Ed25519KeyPair::from_seed_unchecked(seed.as_slice()).map_err(|_| IdentityError)?;
        let pk = PublicKey::from_bytes(kp.public_key().as_ref()).map_err(|_| IdentityError)?;
        Ok(Self { seed, pk })
    }

    /// The 32-byte seed, for storage. The copy is zeroized when dropped.
    pub fn secret_bytes(&self) -> Zeroizing<[u8; SECRET_KEY_LEN]> {
        Zeroizing::new(*self.seed)
    }

    /// The public key.
    pub fn public_key(&self) -> PublicKey {
        self.pk
    }

    /// This device's ID.
    pub fn device_id(&self) -> DeviceId {
        self.pk.device_id()
    }

    /// The aws-lc-rs key pair, for the TLS signer.
    pub(crate) fn key_pair(&self) -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(self.seed.as_slice())
            .expect("seed was accepted at construction")
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("pk", &self.pk)
            .finish_non_exhaustive()
    }
}

/// A 32-byte discovery key (01 §1.5): secret, zeroized on drop, redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct DiscKey([u8; DISC_KEY_LEN]);

impl DiscKey {
    /// A new random key (first start, and after every revocation).
    pub fn generate() -> Self {
        let mut k = [0u8; DISC_KEY_LEN];
        fill_random(&mut k);
        let key = Self(k);
        k.zeroize();
        key
    }

    /// From 32 bytes (`PairRequest.disc_key`, `DiscoveryKeyUpdate.disc_key`, storage).
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let k: [u8; DISC_KEY_LEN] = bytes.try_into().ok()?;
        Some(Self(k))
    }

    /// The key bytes, for the wire and for storage.
    pub fn as_bytes(&self) -> &[u8; DISC_KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for DiscKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DiscKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap()
    }

    #[test]
    fn rfc8032_seed_gives_rfc8032_public_key() {
        let seed = hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let id = Identity::from_secret_bytes(&seed).unwrap();
        assert_eq!(
            id.public_key().as_bytes().to_vec(),
            hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
        );
        assert_eq!(id.secret_bytes().to_vec(), seed);
        assert!(Identity::from_secret_bytes(&seed[..31]).is_err());
    }

    #[test]
    fn generate_round_trips_and_differs() {
        let a = Identity::generate();
        let b = Identity::generate();
        assert_ne!(a.public_key(), b.public_key());
        let a2 = Identity::from_secret_bytes(a.secret_bytes().as_slice()).unwrap();
        assert_eq!(a.public_key(), a2.public_key());
    }

    #[test]
    fn debug_never_shows_secrets() {
        let id = Identity::generate();
        let seed_hex = data_encoding::HEXLOWER.encode(id.secret_bytes().as_slice());
        let dbg = format!("{id:?}");
        assert!(!dbg.contains(&seed_hex));
        assert!(dbg.contains(&id.device_id().to_string()));
        let dk = DiscKey::from_bytes(&[0xab; 32]).unwrap();
        assert_eq!(format!("{dk:?}"), "DiscKey(<redacted>)");
        assert_ne!(DiscKey::generate(), DiscKey::generate());
    }

    #[test]
    fn spki_round_trip_and_strict_parse() {
        let pk = Identity::generate().public_key();
        let spki = pk.to_spki();
        assert_eq!(spki.len(), ED25519_SPKI_LEN);
        assert_eq!(PublicKey::from_spki(&spki).unwrap(), pk);
        let mut longer = spki.clone();
        longer.push(0);
        assert_eq!(PublicKey::from_spki(&longer), Err(KeyError::InvalidLength));
        assert_eq!(
            PublicKey::from_spki(&spki[..43]),
            Err(KeyError::InvalidLength)
        );
        let mut ed448 = spki.clone();
        ed448[8] = 0x71;
        assert_eq!(PublicKey::from_spki(&ed448), Err(KeyError::InvalidLength));
        let mut small = ED25519_SPKI_PREFIX.to_vec();
        small.extend_from_slice(&hex(
            "0100000000000000000000000000000000000000000000000000000000000000",
        ));
        assert_eq!(PublicKey::from_spki(&small), Err(KeyError::InvalidKey));
    }

    #[test]
    fn all_small_order_points_are_rejected() {
        // The 8 torsion points: [k]T for a generator T of the 8-torsion subgroup.
        let t = curve25519_dalek::constants::EIGHT_TORSION;
        for p in t {
            let enc = p.compress().to_bytes();
            assert_eq!(PublicKey::from_bytes(&enc), Err(KeyError::InvalidKey));
        }
    }

    #[test]
    fn device_id_forms() {
        let pk = PublicKey::from_bytes(&hex(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        ))
        .unwrap();
        let id = pk.device_id();
        assert_eq!(id.to_machine(), "eh7ddx5bksrgcytl7bkai36se4");
        assert_eq!(id.to_display(), "EH7DDX5BKSRGCYTL7BKAI36SE4");
        assert_eq!(DeviceId::parse("eh7ddx5bksrgcytl7bkai36se4"), Ok(id));
        assert_eq!(DeviceId::parse("EH7DDX5BKSRGCYTL7BKAI36SE4"), Ok(id));
        assert_eq!("eh7ddx5bksrgcytl7bkai36se4".parse::<DeviceId>(), Ok(id));
        assert!(DeviceId::parse("eh7ddx5bksrgcytl7bkai36se").is_err());
        assert!(DeviceId::parse("eh7ddx5bksrgcytl7bkai36se4=").is_err());
        // Non-zero trailing bits (last char encodes 3 bits of padding).
        assert!(DeviceId::parse("eh7ddx5bksrgcytl7bkai36se5").is_err());
        assert!(DeviceId::parse("eh7ddx5bksrgcytl7bkai36se1").is_err());
        let fp = pk.fingerprint();
        assert_eq!(fp.full(), "EH7D-DX5B-KSRG-CYTL-7BKA-I36S-E4NX-X3KL");
        assert_eq!(fp.short(), "EH7D-DX5B");
    }

    #[test]
    fn b64url_strict() {
        let pk = Identity::generate().public_key();
        let s = pk.to_b64url();
        assert_eq!(s.len(), 43);
        assert_eq!(PublicKey::from_b64url(&s), Ok(pk));
        assert!(PublicKey::from_b64url(&format!("{s}=")).is_err());
        assert!(PublicKey::from_b64url(&s[..42]).is_err());
    }
}
