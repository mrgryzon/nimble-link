# 04. Messages

The schema is in [`proto/nibble/v1/`](../../proto/nibble/v1/) (proto3, package `nibble.v1`):

| File | Messages |
|---|---|
| [common.proto](../../proto/nibble/v1/common.proto) | `DeviceKind`, `ClipItemId` |
| [control.proto](../../proto/nibble/v1/control.proto) | `Envelope`, `Hello`, `Capability`, `CapabilityUpdate`, `Limits`, `Ping`, `Pong`, `Error`, `Unpair`, `DiscoveryKeyUpdate`, `DeviceInfoUpdate` |
| [clip.proto](../../proto/nibble/v1/clip.proto) | `ClipOffer`, `ClipRep`, `ClipRequest`, `ClipAck` and their enums |
| [file.proto](../../proto/nibble/v1/file.proto) | `FileOffer`, `FileEntry`, `FileAnswer`, `FileRequest`, `FileDone`, `FileCancel`, `FsRequest`, `FsReply`, `FsEntry` and their enums |
| [stream.proto](../../proto/nibble/v1/stream.proto) | `StreamHeader`, `StreamKind` |
| [pair.proto](../../proto/nibble/v1/pair.proto) | `PairEnvelope`, `PairRequest`, `PairShare`, `PairConfirm`, `PairAccept`, `PairComplete`, `PairReject` |

This document adds what protobuf cannot express: which messages are allowed when, and how
fields are validated. The pairing messages are specified in 02 §2.4 and §2.7.

## 4.1 General rules

- **Encoding:** standard proto3 binary encoding. Senders **SHOULD** omit default-valued fields
  (as prost and protobuf-lite do), but receivers **MUST NOT** depend on it. The encoding is never
  hashed or signed; only explicitly built byte strings are (05 §5.2, 02 §2.4).
- **Unknown fields** are ignored.
- **Unknown or empty `Envelope.body`** (a newer peer's message, or no body): reply
  `Error{UNSUPPORTED, ref_msg_id}` and continue.
- **Unknown enum values** are kept as their number and handled as the field's rules say (usually:
  treated as invalid, except `Sensitivity`, which is treated as `SENSITIVE`).
- **Strings** must be valid UTF-8 (protobuf rule); invalid UTF-8 is a decode failure.
- **Feature gate:** a message that belongs to a capability may only be sent when that capability
  is in the effective set (08 §8.3). A receiver that gets one anyway replies
  `Error{NOT_NEGOTIATED}` and ignores it.
- **Value errors** in an otherwise valid message are non-fatal: the reply is given per message
  below (`ClipAck` or `FileAnswer` status, or `Error{BAD_REQUEST}`), and the connection stays up. Only the cases
  named in 07 §7.2 close the connection.
- **No error loops:** an `Error` is never answered with an `Error`.
- **Error rate:** a side sends at most 10 `Error`s per second per connection and drops the rest
  (they are only diagnostics).

## 4.2 `Envelope`

- `msg_id`: each side numbers the Envelopes it sends on a connection 1, 2, 3, …. It is only used to
  reference a message in `Error.ref_msg_id`. Receivers **MUST NOT** enforce ordering or close on gaps.

## 4.3 Session messages (always allowed after `Hello`)

### `Hello`
Only as the first Envelope on the control stream, exactly once per side (03 §3.5).

| Field | Rule |
|---|---|
| `proto_minor` | 0 in v1.0. |
| `app_version` | Informational, for diagnostics. Receivers truncate beyond 64 bytes. |
| `display_name` | Receivers truncate beyond 64 bytes (at a character boundary) and sanitise before display (02 §2.4). It **SHOULD** match the name stored at pairing; a different one updates the stored name. |
| `kind` | Unknown values are shown as "device". |
| `caps` | At most 32 entries; each `name` ≤ 64 bytes, `version` ≥ 1, at most 8 `params`, each key and value ≤ 64 bytes. Duplicated names: only the first counts. Violations: close `PROTOCOL_VIOLATION`. |
| `limits` | See below. Absent message or zero fields mean the defaults of 07 §7.1. |

### `Limits`
The sender's **receive** limits. The other side **MUST NOT** exceed them.

| Field | Meaning | Default | Valid range |
|---|---|---|---|
| `max_clip_bytes` | Largest `ClipRep.size` it accepts | 1 MiB | ≥ 1 KiB |
| `max_inline_bytes` | Largest `inline_data` it accepts | 16 KiB | 1 KiB – 32 KiB |
| `max_offer_rate` | Sustained `ClipOffer`s per second | 2 | ≥ 1 |
| `max_offer_burst` | `ClipOffer` burst | 10 | ≥ 1 |

Values outside the valid range are clamped into it.

### `CapabilityUpdate`
Replaces the sender's advertised capability set, with the same limits as `Hello.caps`. The
effective set is recomputed (08 §8.3). Rate: receivers process at most one per second. The
newest of those that come sooner waits until the second is over; the others are ignored.

### `Ping` / `Pong`
Application-level liveness and RTT check; may also serve as the keep-alive (03 §3.2). The
receiver of `Ping` answers `Pong` with the same `nonce`. Receivers answer at most one `Ping` per
second and ignore the rest.

### `Error`
Non-fatal report (07 §7.5). `detail` is ASCII, at most 256 bytes, and never contains clipboard
data. Receivers log it (truncated and sanitised, 07 §7.6, at most one per second per peer) and do
not otherwise act on `detail`.

### `Unpair`
The sender removed the receiver (02 §2.5). The sender closes the connection with `UNPAIRED`
right after it. The receiver removes the sender and does not reconnect.

### `DiscoveryKeyUpdate`
`disc_key` **MUST** be 32 bytes (else `Error{BAD_REQUEST}`). If it equals the key already
stored as the sender's current key, nothing changes (in particular, the previous key is not
replaced). Otherwise the receiver stores it for the sender, together with the previous key, as
described in 06 §6.5. Sent once per session after `Hello`, and again whenever the sender rotates
its key. Rate: at most one per second is processed.

### `DeviceInfoUpdate`
New display name of the sender (same rules as `Hello.display_name`). Rate: at most one per 10 s
is processed.

## 4.4 Clipboard messages (capabilities `clip.text` and `clip.image`)

The semantics (ordering, loop prevention, policy) are in 05. Structural validation:

### `ClipOffer` (sent by the origin only)

| Field | Rule (on failure: `ClipAck{INVALID}` if `id` is valid, else `Error{BAD_REQUEST}`) |
|---|---|
| `id.origin` | 16 bytes. (Not equal to the sender's device ID: `REJECTED_POLICY`, 05 §5.5.) |
| `id.counter` | ≥ 1. |
| `hlc` | Non-zero. |
| `content_hash` | 32 bytes and equal to `reps[0].hash`. |
| `reps` | 1–4 entries, distinct `mime`s. Senders send exactly one: `text/plain;charset=utf-8`, or one image type (05 §5.2). Receivers use one rep (the **selected rep**) and ignore others: the text rep if there is one, else the first image rep; if there is neither, `REJECTED_POLICY`. |
| `reps[].mime` | Canonical form (05 §5.2), ≤ 128 bytes. |
| `reps[].size` | ≥ 1. (A size above the receiver's limit, `max_clip_bytes` or for an image the `max` of `clip.image`, is not a structural error; it is `TOO_LARGE` at 05 §5.5 check 8.) |
| `reps[].hash` | 32 bytes. |
| `reps[].inline_data` | If present: length equals `size` and is ≤ the receiver's `max_inline_bytes`, and the hash matches. If absent, the data is pulled (05 §5.6). Never present for an image. |
| `sensitivity` | Unknown values are treated as `SENSITIVE`. |
| `ttl_seconds` | 0 = no expiry. Values above 86400 are clamped to 86400. |
| `source` | Informational; unknown values are treated as `UNSPECIFIED`. |

### `ClipRequest` (sent by a receiver of an offer, to the origin)

- `id` is an item the origin offered to this peer on this session, still holds and may still send
  to it (05 §5.6), and `mime` is one of its reps; else `Error{NOT_AVAILABLE}`.
- `transfer_id` is greater than every `transfer_id` this requester used before on this
  connection (so the origin keeps only the last one), and `offset` is 0; else
  `Error{BAD_REQUEST}`.
- At most **4** requests per peer may be outstanding; more: `Error{BAD_REQUEST}`.
- The origin serves each `(id, mime)` at most **3** times per session (a first try and two
  retries); more: `Error{NOT_AVAILABLE}`.
- On success, the origin opens a `CLIP_PAYLOAD` stream (03 §3.7).

### `ClipAck` (sent by a receiver of an offer, to the origin)

- Exactly one per offer, and final. For pulled items it is sent after the pull ends.
- `status` `UNSPECIFIED` or unknown, or an `id` that this side did not offer on this session:
  ignored (logged).

### File messages (capability `file.push`)

`FileOffer`, `FileAnswer`, `FileRequest`, `FileDone` and `FileCancel` are specified in
[11](11-files.md), with their validation (11 §11.2–11.4).

`FsRequest` and `FsReply` (capability `file.browse`) are not `Envelope` messages: they travel on `FS_RPC` streams (11 §11.9).

## 4.5 Summary: what each side may send when

| Phase | Dialer | Listener |
|---|---|---|
| Before own `Hello` | nothing | nothing |
| After own `Hello`, before peer's | nothing | nothing |
| Session | all session messages; feature messages per effective set | same |
| Pairing ALPN | `PairRequest`, `PairConfirm` (`v = 2`), `PairComplete`, `PairReject` (initiator) | `PairShare` (`v = 2`), `PairAccept`, `PairReject` (responder) |
