# 08. Capabilities and extension registry

## 8.1 Versioning

- **Major version = ALPN.** `nibble/1` and `nibble-pair/1`. A breaking change defines
  `nibble/2`; during a migration, clients offer **all** session ALPNs they support in one
  `ClientHello`, newest first, and the server selects the newest one both support (03 §3.2). The
  offer and the selection are covered by the TLS transcript, so an active attacker cannot force
  an older version. Clients **MUST NOT** retry with a smaller ALPN list after a failure: the alert
  that reports it (`no_application_protocol`) is not authenticated, so a fallback would be a
  downgrade.
- **Minor version** (`Hello.proto_minor`, inside the encrypted channel): a minor version may add
  messages, fields, enum values, stream kinds and capabilities, all ignored by older peers.
  It may not change the meaning of existing ones.
- **Features** are capabilities (8.2), negotiated per session. A new feature normally needs a new
  capability, not a minor bump; the minor version marks spec revisions that change baseline
  behaviour.
- No plaintext version fields, and no cipher negotiation beyond the TLS profile in 03 §3.2.

## 8.2 Capabilities

`Capability{name, version, params}`. Each side advertises, **for this particular peer**, the
capabilities it supports **after applying its local grants for that peer**. Names are
`area.feature`, ASCII lowercase, ≤ 64 bytes.

### Defined in v1.0

| Name | Version | Params | Meaning |
|---|---|---|---|
| `clip.text` | 1 | `dir` = `send`, `recv` or `both` (default `both`); `sensitive` = `1` or `0` (default `0`) | Text clipboard sync (05). `send`: the advertiser will offer items; `recv`: it accepts offers. `sensitive` = `1`: the advertiser's user opted in to receiving sensitive items from this peer (05 §5.8); without it, the other side does not offer them. It does not take part in deciding whether `clip.text` is effective. |
| `clip.pull` | 1 | – | The advertiser serves and sends `ClipRequest` / `CLIP_PAYLOAD` streams. Without it on both sides, items larger than the receiver's `max_inline_bytes` are not offered. All v1.0 implementations advertise it. |
| `clip.image` | 1 | `dir` and `sensitive` as for `clip.text`; `max` = the largest image in bytes the advertiser accepts (decimal) | Image clipboard sync (05). Optional: an implementation or user without it is never offered an image. `max` missing or not a decimal number above 0: the capability counts as absent. A receiver of the advertisement caps `max` at 64 MiB. Needs `clip.pull`, as images are never inline. Advertised for a peer under the same grants as `clip.text`, and only while images are turned on locally. |

Added later: `file.push`, version 1, param `dir` = `send`, `recv` or `both` (default `both`). Sending files
([11](11-files.md)). `send`: the advertiser may offer files to this peer; `recv`: it accepts offers from it. A device
that does not accept files from this peer leaves `recv` out.

Added later: `file.browse`, version 1, param `share` = `1` or `0` (default `0`; every other value counts as `0`). Looking
through shared folders ([11](11-files.md) §11.8). `1`: the advertiser's user lets this peer look through the shared folders. Every
device that knows the feature advertises it to every peer. With `0` it **MUST NOT** depend on whether there are shared folders.

### Reserved names

`clip.resume`, `input.pointer`, `input.keyboard`,
`remote.media`, `key.rotate`.

## 8.3 Effective set

For a session, the effective set is computed by each side from what both advertised:
- A capability is effective if **both** sides advertised the same `name`. Its effective `version`
  is the smaller of the two. Unknown names are ignored.
- Params are combined per capability definition. For `clip.text`: A may offer items to B if
  A's `dir` ∈ {`send`, `both`} and B's `dir` ∈ {`recv`, `both`}, and vice versa. If neither direction
  is possible, `clip.text` is not effective. Unknown params are ignored.
- `clip.image` combines `dir` like `clip.text`, and is effective only if `clip.pull` is too. A may
  offer images to B up to B's `max`. It does not depend on `clip.text`.
- `file.push` combines `dir` like `clip.text` and depends on no other capability.
- `file.browse` is effective if at least one side advertises `share` = `1`. A may send `FS_RPC` requests to B only if B does.
- Because grants are applied before advertising, both sides compute the same effective set. A
  side **MUST** still enforce its own grants on receipt (05 §5.5 check 6).
- The set is recomputed on every `CapabilityUpdate` (from either side). A side whose grants for the
  peer change sends a `CapabilityUpdate`.

## 8.4 Registry

Every number and string below is allocated by editing this table in the same change that uses it.
Numbers are never reused; removed fields become `reserved` in the `.proto`.

### ALPN, labels and domain strings

| Value | Use |
|---|---|
| `nibble/1` | Session ALPN (03) |
| `nibble-pair/1` | Pairing ALPN (02) |
| `EXPORTER-nibble-pair-v1` | TLS exporter label for the pairing channel binding (02 §2.3) |
| `EXPORTER-nibble-pair-v2` | TLS exporter label for pairing with a code (02 §2.7) |
| `"I"`, `"R"` | Pairing MAC role labels (02 §2.4); CPace associated data (02 §2.7) |
| `nibble-pair v2` | CPace channel identifier (02 §2.7) |
| `nibble-pair v2 confirm I`, `nibble-pair v2 confirm R` | Confirmation MACs with a code (02 §2.7) |
| `nibble clip v1` | Content hash prefix (05 §5.2) |
| `nibble disc v1` | Discovery tag prefix (06 §6.2) |
| `_nibble._udp` | DNS-SD service type (06 §6.1) |
| TXT `v=1` | DNS-SD TXT (06 §6.1) |
| `_nibble-pair._udp` | DNS-SD service type while a code is shown; TXT `v=2`, `n`, `k` (06 §6.7) |
| `PairRequest.v` | 1 QR code or link (02 §2.4), 2 8-digit code (02 §2.7) |
| `nibble://pair` | Pairing URI; params `v`, `pk`, `s`, `a`, `n` (02 §2.1) |
| `application/x-nibble-origin` | Linux marker MIME type (05 §5.9) |

### `Envelope.body` field numbers

| Range | Area | Allocated |
|---|---|---|
| 1–9 | Envelope header | 1 `msg_id` |
| 10–19 | Session | 10 `hello`, 11 `cap_update`, 12 `ping`, 13 `pong`, 14 `error` |
| 20–29 | Clipboard | 20 `clip_offer`, 21 `clip_request`, 22 `clip_ack` |
| 30–39 | Peer management | 30 `unpair`, 31 `disc_key`, 32 `device_info` |
| 40–49 | File transfer and browsing | 40 `file_offer`, 41 `file_answer`, 42 `file_request`, 43 `file_done`, 44 `file_cancel` (45–49 reserved; browsing uses streams) |
| 50–59 | Input | reserved |
| 60–69 | Remote control (media) | reserved |
| 70–79 | Key rotation | reserved |
| 80–999 | Future areas | unallocated |
| 1000–1999 | Experiments | never in a release; receivers treat them as unknown |

### `PairEnvelope.body` field numbers

1 `req`, 2 `acc`, 3 `done`, 4 `rej`, 5 `share`, 6 `confirm`. 7–15 reserved for pairing.

### Enums

| Enum | Values |
|---|---|
| `StreamKind` | 1 `CLIP_PAYLOAD`, 2 `FILE`, 3 `FS_RPC`, 4 `INPUT_RELIABLE`† |
| `ErrorCode` | 1 `UNSUPPORTED`, 2 `NOT_NEGOTIATED`, 3 `BAD_REQUEST`, 4 `NOT_AVAILABLE` |
| `AckStatus` | 1 `APPLIED`, 2 `DUPLICATE`, 3 `STALE`, 4 `REJECTED_POLICY`, 5 `TOO_LARGE`, 6 `UNAVAILABLE`, 7 `INVALID`, 8 `RATE_LIMITED` |
| `Sensitivity` | 0 `NORMAL`, 1 `SENSITIVE`, 2 `USER_MARKED` |
| `ClipSource` | 1 `AUTO`, 2 `MANUAL` |
| `FileAnswerStatus` | 1 `ACCEPTED`, 2 `WAITING`, 3 `DECLINED`, 4 `NO_ANSWER`, 5 `BUSY`, 6 `INVALID`, 7 `RATE_LIMITED` |
| `FsEntryKind` | 1 `FILE`, 2 `FOLDER` |
| `FileDoneStatus` | 1 `SAVED`, 2 `UNAVAILABLE`, 3 `CORRUPT`, 4 `NO_SPACE`, 5 `STORAGE` |
| `DeviceKind` | 1 `PHONE`, 2 `TABLET`, 3 `DESKTOP`, 4 `LAPTOP` |
| `PairRejectReason` | 1 `AUTH_FAILED`, 2 `UNSUPPORTED_VERSION`, 3 `BAD_REQUEST`, 4 `CANCELLED` |

† reserved, not used in v1.0. Value 0 is `UNSPECIFIED` everywhere except `Sensitivity`.

### QUIC application error codes

| Range | Use | Allocated |
|---|---|---|
| 0x0–0xF | Connection close, session | 07 §7.2 |
| 0x10–0x1F | Connection close, pairing | 0x10 `PAIRED`, 0x11 `PAIRING_FAILED` |
| 0x100–0x1FF | Stream reset / stop sending | 07 §7.4 |

### DATAGRAM channels

`varint channel_id || payload`. No channels are allocated in v1.0; 1–15 are reserved for input.
