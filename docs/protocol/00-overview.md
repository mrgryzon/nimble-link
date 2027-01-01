# 00. Overview

Status: protocol version 1, minor 0. It is implemented by this repository and was reviewed in
[docs/security](../security/README.md) (the spec itself in
[SR1](../security/sr1-spec-review.md)). It may still change before a first release.

This directory specifies the Nibble Link wire protocol: how two devices that have paired
with each other find each other on a local network, authenticate, sync clipboard text and images, and
send files.
It covers what both ends must agree on, not how one end is built.

## Documents

| File | Content |
|---|---|
| [00-overview.md](00-overview.md) | Scope, conventions, terminology, protocol layers |
| [01-identity-and-keys.md](01-identity-and-keys.md) | Identity keys, device ID, fingerprint, encodings, key storage requirements |
| [02-pairing.md](02-pairing.md) | Pairing URI, 8-digit codes, `nibble-pair/1`, MACs, pairing window, unpairing |
| [03-transport-and-streams.md](03-transport-and-streams.md) | QUIC/TLS profile, ALPNs, dial rule and dedup, session setup, framing, streams |
| [04-messages.md](04-messages.md) | Every message, its fields and validation rules |
| [05-clipboard-sync.md](05-clipboard-sync.md) | Item identity, HLC, LWW, loop prevention, pull, offline queue, sensitivity |
| [06-discovery.md](06-discovery.md) | mDNS/DNS-SD advertising and browsing, rotating instance names, address sources |
| [07-limits-and-errors.md](07-limits-and-errors.md) | Limits, close codes, stream reset codes, `Error` codes |
| [08-capabilities-and-extension-registry.md](08-capabilities-and-extension-registry.md) | Versioning, capabilities, all allocated numbers and strings |
| [09-security-considerations.md](09-security-considerations.md) | Threat model summary, properties, open items for review |
| [10-test-vectors.md](10-test-vectors.md) | Test vector file format |
| [11-files.md](11-files.md) | Sending files: offers, pulling from an offset, names, storing, resuming |

The schema is in [`proto/nibble/v1/`](../../proto/nibble/v1/). The spec, the `.proto` files and
[`testvectors/`](../../testvectors/) are **normative together**. If they disagree, that is a bug in
this specification: fix it before implementing either reading.

## Conventions

- **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT** and **MAY** are used as in RFC 2119 / RFC 8174,
  when written in bold capitals.
- `||` is byte concatenation. `x[a..b]` is the bytes of `x` from offset `a` (inclusive) to `b`
  (exclusive). `be64(n)` is `n` as 8 bytes, big-endian.
- Strings in byte formulas (`"nibble clip v1"`) are their ASCII bytes, with no terminator unless
  written.
- Sizes: KiB = 1024 bytes, MiB = 1024 KiB.
- **base32** is RFC 4648 §6 (alphabet `A–Z2–7`) **without padding**. The *machine form* is
  lowercase. The *display form* is uppercase. Decoders accept either case and reject padding
  characters, other characters and non-zero trailing bits.
- **b64url** is RFC 4648 §5 **without padding**. Decoders reject padding and non-zero trailing bits.
- **hex** in this spec and the vectors is lowercase.
- Byte-wise comparison of device IDs means comparing them as unsigned big-endian 128-bit integers
  (memcmp order).

## Terminology

| Term | Meaning |
|---|---|
| Device | One installation of Nibble Link on a phone or PC. It has exactly one identity key. |
| Peer | A device that this device has paired with (holds its pinned public key). |
| Device ID | `SHA-256(pk)[0..16]` of the device's Ed25519 public key (01). |
| Session | An authenticated `nibble/1` QUIC connection between two peers, after both `Hello`s. |
| Dialer / listener | QUIC client / server of a connection. Every device is both, on one endpoint. |
| `lo` / `hi` | For a pair of devices, the one with the smaller / larger device ID. |
| Responder (R) / initiator (I) | During pairing: the device that shows the QR code, link or 8-digit code / the one that scans, pastes or types it. |
| Origin | The device whose clipboard an item came from. |
| Item | One clipboard state, identified by a `ClipItemId`. |

## Layers

```
┌───────────────────────────────────────────────────────────────┐
│ Clipboard sync (05): offers, acks, pull, HLC, LWW | files (11) │
├───────────────────────────────────────────────────────────────┤
│ Messages (04): Envelope / PairEnvelope, protobuf, framed       │
├───────────────────────────────────────────────────────────────┤
│ Streams (03): control bidi stream, payload uni streams         │
├───────────────────────────────────────────────────────────────┤
│ QUIC v1 + TLS 1.3, mutual raw public keys (01, 03)             │
│   ALPN nibble/1 (paired peers)  |  nibble-pair/1 (pairing)     │
├───────────────────────────────────────────────────────────────┤
│ UDP over the local network, or the same packets inside TCP     │
│ where UDP is blocked (03 §3.9); addresses from mDNS (06),      │
│ cache, QR/link, manual entry                                   │
└───────────────────────────────────────────────────────────────┘
```

## Design rules that run through every part

1. **No application byte before authentication.** On `nibble/1`, both TLS keys are checked against
   the pin set during the handshake, and an unknown key fails it. On `nibble-pair/1`, the responder
   sends nothing but its TLS key (and with an 8-digit code its PAKE share, which says nothing) until the
   initiator has proven knowledge of the pairing secret.
2. **Identity comes from TLS only.** A device ID is always computed from the TLS-authenticated
   public key, never read from a message field.
3. **Direct only.** Every pair of devices connects directly or not at all. A device offers only
   items it originated, and a receiver rejects offers whose origin is not the sending peer.
   There is no forwarding, relaying or store-and-forward.
4. **Versions and features are negotiated inside the encrypted channel** (`Hello`). The only
   plaintext version signal is the ALPN.
5. **Never log clipboard data**, nor anything computed from it without a key (content hashes).
   Logs carry device IDs, item IDs, sizes and codes (07 §7.6).

## Out of scope for v1.0

Remote input, key rotation, internet paths. Their
numbers and names are reserved in 08 so they can be added as minor versions with capabilities.

Images were added after v1.0 as the optional capability `clip.image` (05, 08), without a new
message or minor version. The backup connection over TCP (03 §3.9) was added too; it changes only how
QUIC packets travel. A device without it does not answer on TCP, and nothing else changes for it.

Sending files was added as the optional capability `file.push` (11), with its own messages and stream kind.
A device without it is never sent any of them. Looking through shared folders was added in the same way as
`file.browse` (11 §11.8), with one bidirectional stream per request.

Pairing with an 8-digit code (02 §2.7) was added as pairing version 2. A device without it answers
`UNSUPPORTED_VERSION`, and QR codes and links work with it as before.
