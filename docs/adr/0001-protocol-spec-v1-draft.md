# 0001. Protocol spec v1 draft: details beyond the first outline

- Status: accepted
- Date: 2026-12-10
- Related: M0.2, M0.9 (SR1); docs/protocol/

## Context

M0.2 turns the protocol outline into the normative spec in `docs/protocol/`, `proto/nibble/v1/` and the
test-vector format. The outline fixes the architecture: QUIC + TLS 1.3 with pinned raw keys, QR
pairing with exporter-bound MACs, rotating mDNS names, LWW by HLC, direct-only sync. But
several byte-level and behavioural details were left open or slightly inconsistent. This ADR
records how the spec settles them, so SR1 can review the choices rather than reconstruct them.

## Options considered

| Topic | Chosen | Alternative(s) | Why |
|---|---|---|---|
| Pairing secret vs "3 failures" | Any `PairRequest` consumes `s`; the UI shows a fresh QR/link; 3 failures close the window; lockout 30 s doubling to 15 min (02 §2.2) | Keep `s` valid for 3 tries | The outline says both "consume `s` also on failure" and "closes after 3 failures". A fresh secret per attempt satisfies both and keeps every secret single use. |
| When each side stores the other | I stores R after verifying `mac_R` (marked *unconfirmed* until the first session); R stores I only on `PairComplete` (02 §2.4) | Both store on accept | R never trusts a key whose owner hasn't proven `mac_R` verification. A lost `PairComplete` leaves only a harmless stale entry on I. |
| TLS resumption, SNI | Both disabled; no `server_name` sent (03 §3.2) | Allow tickets | A resumed handshake skips the client certificate, so a ticket could outlive a revoked pin. Full handshakes are cheap on a LAN. |
| Encodings | base32 = RFC 4648 without padding (machine lowercase, display uppercase); b64url without padding; fingerprint = first 32 base32 chars of SHA-256 in 8 groups of 4 (01) | Crockford base32, hex fingerprints | One alphabet for device IDs, fingerprints and mDNS tags. Standard libraries everywhere. |
| Discovery tag | `base32(HMAC(...)[0..10])`, 16 chars, 80 bits; SRV host `<tag>.local.` where controllable (06 §6.2) | Truncate after base32; system hostname | Matches both figures asked for, "16 chars" and "10 bytes". System hostnames often contain the user's name. |
| Key rotation timing | New `disc_key` used from epoch + 1; `DiscoveryKeyUpdate` sent at every session start; receivers keep the old key until `epoch_start + 1` (06 §6.5) | Ack-based delivery | No new message, and offline peers catch up on their next session. |
| Content hash input | Exact bytes, no CRLF/BOM/Unicode normalisation; canonical MIME `text/plain;charset=utf-8` (05 §5.2) | Normalise line endings | The receiver writes the bytes unchanged, so both sides hash the same input. Normalising would change user data. |
| HLC abuse | Offers more than 10 min ahead of the receiver's clock get `INVALID` (05 §5.3) | No bound; clamp | Without a bound, one bad clock makes every other item `STALE`. |
| Enum zero values | `*_UNSPECIFIED = 0`, except `Sensitivity.NORMAL = 0`; unknown `Sensitivity` values count as `SENSITIVE` (04 §4.1) | `UNSPECIFIED` everywhere | An absent field naturally means "normal", and unknown values fail safe. |
| Additions to the outline's enums | `AckStatus.INVALID`, `AckStatus.RATE_LIMITED`, `ErrorCode.NOT_AVAILABLE`, `Limits.max_offer_burst`, stream reset codes at 0x100+ (07) | Overload existing codes | The outline needs them (hash mismatch, per-offer rate limit, pull of a gone item) but named no code for them. |
| Dedup tie-break | Keep the connection dialed by `lo`; between two from the same dialer, the one that became *ready* later, where ready means the dialer sent / the listener received the dialer's `Hello`, and the dialer sends `Hello` on only one of its parallel attempts (03 §3.4; changed in SR1, finding SR1-24) | Oldest; newest by handshake completion (the M0.2 draft) | A newer connection from the same dialer usually means the old path died. Ordering by handshake completion let the two sides pick different winners among parallel attempts and close both; readiness via `Hello` lets the dialer decide. |
| Transport limits before authentication (added in SR1) | Small handshake values (bidi 1, uni 0, connection 128 KiB), raised to the session values after both `Hello`s; never raised on `nibble-pair/1`; 10 s handshake deadline; inbound only from local-scope addresses (03 §3.1–3.2, 07 §7.3) | Session values from the start | Transport parameters are fixed before the peer is known, and the pair ALPN accepts any key. The threat model already asked for small windows until authentication. |
| Dial socket | Dial from the listening socket (03 §3.1) | Separate client socket | The source address of any connection is then a valid dial address (used for pairing and the address cache). |
| Proto layout | Five files: `common`, `control`, `clip`, `stream`, `pair` | One file | Splits by area; the files map to the spec documents. |
| Test vectors | One JSON file per area; bytes as hex, u64 as decimal strings, `output` xor `error`; JSON Schema in `testvectors/schema/` (10) | CBOR/binary vectors, one file per vector | Readable in review, easy to load from Rust and Kotlin, and no precision loss. |

## Evidence

- `protoc` 3.21.12 compiles `proto/nibble/v1/*.proto`.
- `testvectors/device-id.json` was computed with Python `hashlib`/`base64` and cross-checked with
  `sha256sum`/`base32` from coreutils.

## Decision

Adopt the spec in `docs/protocol/` (v1, minor 0) with the choices above, as the draft for SR1.

## Fallback

SR1 findings change the spec directly. Until the first release there are no deployed peers, so
any change is a spec edit plus new vectors, not a version bump. After release, changes follow
08 §8.1 (capabilities or `nibble/2`).

## Consequences

- M1.1–M1.6 implement against `docs/protocol/` and add the vector areas of 10 §10.3.
- `nibble-crypto` must disable TLS session tickets and resumption, send no SNI, and expose the
  exporter with an empty context. Its verifiers must also reject non-canonical and small-order
  Ed25519 keys and verify signatures strictly (01 §1.2, SR1-01).
- `nibble-transport` must start every connection with the small handshake limits and raise them
  after `Hello` (quinn: `set_max_concurrent_bi_streams`, `set_max_concurrent_uni_streams`,
  `set_receive_window`), enforce the 10 s handshake deadline, and filter non-local sources before
  accepting a connection.
- SR1 (docs/security/sr1-spec-review.md) left some findings open for the user's decision; ADR 0010
  records those decisions.
- `nibble-discovery` (mdns-sd) must publish with host name `<tag>.local.`; the Avahi fallback can't,
  which 09 §9.3 records.
