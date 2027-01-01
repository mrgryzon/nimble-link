# 01. Identity and keys

## 1.1 Identity key

- Each device **MUST** generate one Ed25519 key pair (RFC 8032) on first start, from a CSPRNG.
  `pk` below is the 32-byte encoded public key.
- The key is the device's only long-term identity. It **MUST NOT** be shared, synced, exported
  to backups or reused across installations. A reinstall creates a new identity, and peers must
  pair again.
- The same key authenticates TLS (as a raw public key, 03) and nothing else in v1.0. Anything
  signed by it in the future (e.g. `KeyRotate`) signs an explicit, domain-separated byte string,
  never a protobuf encoding.

## 1.2 Raw public key in TLS

TLS uses RFC 7250 raw public keys. The certificate entry is the DER `SubjectPublicKeyInfo` for
Ed25519 (RFC 8410), which is always 44 bytes:

```
30 2a 30 05 06 03 2b 65 70 03 21 00 || pk
```

- A receiver **MUST** reject a `Certificate` message that does not hold exactly one entry, and
  any entry that is not exactly this 12-byte prefix followed by 32 bytes. It **MUST** verify the
  `CertificateVerify` signature with that key.
- **Key validation.** Wherever a `pk` is accepted (TLS certificate entry, pairing URI), the
  receiver **MUST** reject it unless it is the canonical encoding (RFC 8032 §5.1.3: `y < p`, and
  not `x = 0` with the sign bit set) of a point on the curve that is **not of small order**
  (`[8]A` is not the identity). Signatures are verified with strict RFC 8032 rules (canonical
  `S < L`, no small-order `A` or `R`), e.g. `ed25519-dalek` `verify_strict`. Without these checks a
  small-order key could accept forged signatures, and two encodings of one point would give two
  device IDs. Keys from a CSPRNG never fail them. Vectors: `device-id` error `invalid_key` (10).
- X.509 certificates are never sent or parsed.

## 1.3 Device ID

```
device_id = SHA-256(pk)[0..16]          (16 bytes)
```

- Computed over the 32-byte `pk`, not over the SPKI, and only for a `pk` that passed the key
  validation of 1.2.
- Machine form: base32 lowercase, 26 characters. Display form: base32 uppercase.
- A device ID is **always** derived from the key authenticated by TLS on the current connection.
  Fields that carry device IDs (`ClipItemId.origin`) are checked against it, and never used to
  find out who the peer is.
- 128 bits are enough: an attacker would need a second preimage for a specific peer's ID,
  and a collision between two honest devices among ≤ 5 is negligible. Trust decisions use the
  pinned **full** `pk`, not the device ID.

## 1.4 Fingerprint

For humans comparing keys (pairing confirmation, device details):

```
fp = base32_upper(SHA-256(pk))[0..32]   (the first 32 characters = 160 bits)
display: 8 groups of 4 characters joined by "-"
         e.g. "ABCD-EFGH-IJKL-MNOP-QRST-UVWX-YZ23-4567"
```

UIs **MAY** show only the first 2 groups as a short form ("key ABCD-EFGH…"), but a full
comparison always uses all 8.

## 1.5 Discovery key

- Each device generates a 32-byte random `disc_key` at first start, and a new one on every
  revocation (02 §2.5).
- It is given to every peer at pairing (`PairRequest`/`PairAccept.disc_key`) and in
  `DiscoveryKeyUpdate` (04).
- It only keys the discovery instance names (06). It is not used for anything else.

## 1.6 Key storage requirements

| Platform | Requirement |
|---|---|
| Android | Generate in Rust. Store wrapped with a non-exportable AES-256-GCM Android Keystore key (StrongBox if available, TEE otherwise). Exclude the wrapped key and the peer store from cloud and device-transfer backup (`dataExtractionRules`). Zeroize the plaintext key when the foreground service stops. `setUnlockedDeviceRequired` is a user option, off by default. |
| Linux | Secret Service (oo7). Fallback: a file with mode 0600 in the user's data directory; refuse to load it if its mode is wider. |
| All | The peer store (pinned `pk`, peer `disc_key`, cached addresses, names) needs integrity protection at least as strong as the key's. Peer `disc_key`s are secrets. |

None of this is visible on the wire. It is here because SR1 reviews it with the rest.
