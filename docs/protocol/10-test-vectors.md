# 10. Test vectors

Test vectors pin down the byte-level parts of this spec, so the Rust implementation, the Kotlin
tests (through the UniFFI binding) and any future implementation can check themselves against
the same data. They live in [`testvectors/`](../../testvectors/), one JSON file per **area**,
and are normative together with this spec (00).

## 10.1 File format

Every file validates against [`testvectors/schema/vectors.schema.json`](../../testvectors/schema/vectors.schema.json):

```json
{
  "format": 1,
  "area": "device-id",
  "spec": "docs/protocol/01-identity-and-keys.md#13-device-id",
  "description": "Device ID and fingerprint from an Ed25519 public key.",
  "vectors": [
    {
      "name": "rfc8032-test1",
      "description": "Public key of RFC 8032 §7.1 TEST 1.",
      "input":  { "pk": "d75a98…511a" },
      "output": { "device_id": "…", "device_id_b32": "…", "fingerprint_text": "…" }
    },
    {
      "name": "short-key",
      "input": { "pk": "d75a98" },
      "error": "invalid_length"
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `format` | Version of this file format: `1`. A consumer refuses other values. |
| `area` | Area name from 10.3; the file is `testvectors/<area>.json`. |
| `spec` | Repository-relative link to the normative section. |
| `description` | Optional free text. |
| `vectors[].name` | Unique within the file, `[a-z0-9-]+`. Test output refers to vectors by `area/name`. |
| `vectors[].description` | Optional free text. |
| `vectors[].input` | Object; its fields are defined per area (10.3). |
| `vectors[].output` | Expected result, for **positive** vectors. |
| `vectors[].error` | Expected error kind, for **negative** vectors: a `snake_case` string from the area's list. Exactly one of `output` and `error` is present. |

Value encoding inside `input` and `output`:
- **Bytes** are lowercase hex strings, with no prefix and no separators (`""` is empty).
- Fields holding text in another encoding carry a suffix: `_b32`, `_b64url`, `_text` (UTF-8 string).
- **Integers** up to 32 bits are JSON numbers. **64-bit** integers (HLC values, epochs, counters) are
  decimal strings, because JSON numbers lose precision above 2^53.
- Protobuf messages are given as their encoding (`_pb`, hex) and, for readability, as proto3
  JSON mapping (`_json`). The hex is normative.

Negative vectors only fix the error **kind**, not a message text. Implementations map their own
error types to the kinds.

## 10.2 Rules

- Every area in 10.3 that exists in the code has positive and negative vectors.
- Vectors are produced by `cargo xtask vectors` from the Rust implementation, except that the
  first vectors of an area **SHOULD** be checked against an independent computation (another
  library or a by-hand script) when they are introduced, and the PR says how.
  `cargo xtask vectors --check` regenerates all files and fails on any difference.
- A vector, once released, is never changed. A spec change that alters results adds new vectors
  under a new name and removes the old ones in the same change.
- `nibble-testkit` loads every file and runs every vector (`cargo test`).

## 10.3 Areas

| Area | Spec | `input` | `output` | Error kinds |
|---|---|---|---|---|
| `device-id` | 01 §1.2–1.4 | `pk` | `device_id`, `device_id_b32`, `fingerprint_text` | `invalid_length`, `invalid_key` (not a canonical encoding of a large-order point, 01 §1.2) |
| `framing` | 03 §3.6 | `cap` (number), `data` (the bytes received so far, fed to one decoder), `fin` (bool, optional, default false: the stream ends after `data`) | `frames` (array of bytes: the bodies of the complete frames), `rest` (the bytes of the incomplete frame after them; empty when `fin`) | `truncated` (only with `fin`), `non_minimal_varint`, `frame_too_large`. The result does not depend on how `data` is chunked. |
| `messages` | 04, `proto/` | `message` (full name, e.g. `nibble.v1.Envelope`), and either `value_json` (encode direction) or `encoding_pb` (decode direction) | encode: `encoding_pb`; decode: `value_json` | decode direction only: `decode_failed` (not a valid protobuf encoding, including invalid UTF-8 in a string), `invalid_caps` (`Hello.caps` / `CapabilityUpdate.caps` beyond the limits of 04 §4.3). `Envelope`, `PairEnvelope` and `StreamHeader` are decoded as the top-level message of their stream, the others plainly. |
| `disc-tag` | 06 §6.2 | `disc_key`, `epoch` (64-bit, decimal string) | `tag_text` | – |
| `pairing-mac` | 02 §2.4 | `s`, `exporter`, `pk_r`, `pk_i` | `mac_i`, `mac_r` | – |
| `pairing-code` | 02 §2.7 | `code_text` (as typed), `exporter` (`E2`), `pk_r`, `pk_i`, `scalar_i` and `scalar_r` (the CPace scalars, little-endian); negative vectors have `share_i` instead of the two scalars | `share_i`, `share_r`, `isk`, `mac_i`, `mac_r` | `invalid_share` (not a canonical ristretto255 encoding, or the identity) |
| `pairing-uri` | 02 §2.1 | `uri_text` | `v`, `pk`, `s`, `addrs` (array of `ip:port` text), `name_text` (optional), `canonical` (bool: encoding the output gives `uri_text` again) | `bad_scheme` (scheme, host, userinfo, port, path or fragment), `too_long`, `bad_escape`, `duplicate_param`, `missing_param`, `unsupported_version`, `bad_key`, `bad_secret`, `bad_address`, `bad_name`. The first failing check gives the kind, in this order: length; structure; then the query segments in order (escapes, duplicates); missing `v`, `pk`, `s`, `a`; then `v`, `pk`, `s`, `a`, `n`. The parser's own key is not an input. |
| `content-hash` | 05 §5.2 | `mime_text`, `data` | `hash` | `invalid_utf8`, `empty` |
| `hlc` | 05 §5.3 | `start` (u64), `steps`: array of `{op: "now" \| "observe", wall_ms, m?}` | `values`: HLC after each step | – |
| `lww` | 05 §5.4 | `a`, `b`: `{hlc, origin}` | `newer`: `"a"`, `"b"` or `"equal"` | – |
| `offer-decision` | 05 §5.5 | `receiver`, `sender` (the TLS-authenticated device ID), `now_ms` (receiver's wall clock), `current` (optional `{hlc, origin, hash}`), `seen` (array of `{origin, counter}`), `policy` (`rate_ok`: check 1 had a token, `recv_allowed`: check 6, `accept_sensitive`: check 7, the receiver's `max_clip_bytes`, `max_inline_bytes`; for image offers also `image_recv_allowed` and `max_image_bytes`, absent = false and 0), `offer_pb` (and `offer_json`), `pull` (only for offers without inline data: `{data}` or `{failed: true}`) | `ack` (`AckStatus` name), or `reply` (`ErrorCode` name) when the offer's id is invalid; `check`: the 05 §5.5 row that decided | – |
| `sensitivity` | 05 §5.8 | `platform`, platform signals (`mimes`, `extras`, `api_level`) | `sensitive` (bool) | – |

Areas are added by editing this table in the same change as their first file.
