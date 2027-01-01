# 07. Limits and errors

## 7.1 Limits

Defaults. "Configurable" items are local settings; peers learn the relevant ones from
`Hello.limits` (04 §4.3).

| Item | Value | Where |
|---|---|---|
| Control frame (`Envelope`) | ≤ 64 KiB, checked before allocation | 03 §3.6 |
| Pairing frame (`PairEnvelope`) | ≤ 4 KiB | 03 §3.6 |
| `StreamHeader` frame | ≤ 64 bytes | 03 §3.6 |
| Inline clip data | 16 KiB (`max_inline_bytes`, 1–32 KiB) | 05 §5.6 |
| Max text clip | 1 MiB (`max_clip_bytes`, configurable; Android Binder limit) | 05 §5.5 |
| Max image clip | 20 MiB by default, sending and receiving; advertised as `clip.image` `max`, which the other side caps at 64 MiB | 05 §5.5, 08 §8.2 |
| Image pulls | 1 per peer, 2 in all | 05 §5.6 |
| Serving large data | per connection, one payload over 1 MiB is being sent at a time (a newer request resets the older with `CANCELLED`), and a write that makes no progress for 30 s ends the stream | 03 §3.7 |
| `ClipOffer` rate | burst 10, sustained 2/s per peer; excess gets `RATE_LIMITED` | 05 §5.5 |
| Outstanding `ClipRequest`s | 4 per peer; each `(id, mime)` served ≤ 3 times per session | 04 §4.4 |
| Files offered | 1–128 per offer, name ≤ 255 bytes, size ≤ 2^63 − 1; ≤ 4 open offers per peer and direction; per peer 1 file at a time in each direction | 11 §11.2 |
| `FileOffer` rate | burst 10, sustained 1 per 2 s per peer, only offers the receiver does not know yet; excess gets `RATE_LIMITED` | 11 §11.2 |
| `FileRequest` rate | the receiver starts at most 20 files per second (burst 20); each file is served ≤ 3 times per session and ≤ 100 times in all | 11 §11.4 |
| Asking the user about files | 1 question per peer at a time; an unanswered one ends after 5 min | 11 §11.2 |
| Free disk space | the file must fit and leave 1 GiB, checked before it and every 64 MiB | 11 §11.6 |
| Partial files | kept 24 h after the last byte; an offer that the sender does not repeat within 60 s of a session has ended | 11 §11.7 |
| Requests to a shared folder | per peer 3 at a time (the stream limit below), of these 1 file; 16 in all; burst 30, sustained 30/s per peer, kept across connections; excess gets `BUSY`, 5× the limit for 10 s closes `RATE_LIMITED` | 11 §11.9 |
| `FsRequest`, `FsReply` | ≤ 32 KiB, ≤ 64 KiB; path ≤ 64 names | 03 §3.6, 11 §11.9 |
| List of a folder | ≤ 10000 entries in all; the sharer stops after 30 s, the viewer gives up after 60 s | 11 §11.10 |
| Concurrent streams | handshake: bidi 1, uni 0; session: bidi 4, uni 16 per connection | 03 §3.2 |
| Flow control | stream 1 MiB; connection 128 KiB until the session is established, then 8 MiB | 03 §3.2 |
| Pre-auth | inbound only local-scope sources; ≤ 4 inbound handshakes in flight (≤ 2 on Android), ≤ 2 per source; per-source token bucket (burst 8, 1/s; source = IPv4 address or IPv6 `/64`); QUIC Retry once 2 handshakes are in flight; handshake deadline 10 s | 7.3 |
| TCP connections (03 §3.9) | not authenticated: the same places, rate and 10 s (from accept to a complete handshake) as "Pre-auth", of these at most half and one per source; all: ≤ 32; packet ≤ 16 KiB; send queue 256 KiB per connection, then packets are dropped | 7.3 |
| Connections | at most one session per peer (dial rule); at most 8 established connections; inbound handshakes count only against the pre-auth limits, never against session slots or outgoing dials; implementations support ≥ 4 peers | 03 §3.4, 7.3 |
| `hi` dial grace | 3 s + 0–1 s jitter | 03 §3.4 |
| Dial stagger | 250 ms between addresses | 03 §3.4 |
| TCP attempts | 2 s after the UDP attempts of the same dial, or 500 ms if TCP worked last | 03 §3.9 |
| Listening port | random per install in 49152–65535, persisted; ephemeral fallback | 03 §3.1 |
| Hello timeout | 5 s after handshake | 03 §3.5 |
| Stream header timeout | 5 s after stream open | 03 §3.7 |
| Payload stall | 30 s without progress | 03 §3.7 |
| Idle / keep-alive | `max_idle_timeout` 300 s; keep-alive 25 s screen on / PC, 240 s phone screen off | 03 §3.2 |
| HLC drift | offers > 60 s ahead rejected (diagnostic "peer clock is ahead") | 05 §5.3 |
| Seen-set | 256 `ClipItemId`s (LRU) | 05 §5.5 |
| Offline queue | latest own item per peer, ≤ 10 min old, not sensitive, in memory | 05 §5.7 |
| Pairing | secret 120 s, single use (consumed by the request that passes the MAC check; for `v = 1` failed requests consume nothing), not renewed on expiry; 1 window; ≤ 2 pairing connections, 1 `PairRequest` checked at a time; pairing connections per source (IPv4 address or IPv6 `/64`): 1 at a time, burst 6, then 1 per 10 s; 10 s per pairing step. 8-digit codes only (02 §2.7): a wrong `PairConfirm` consumes the code, ≤ 3 codes per window, the third failure closes it, lockout 30 s doubling to 15 min, in memory; ≤ 1 `PairConfirm` per typed code | 02 §2.2, 2.7 |
| Devices found that show a code | ≤ 32, ≤ 8 addresses each, name ≤ 64 bytes | 06 §6.7 |
| Pairing URI | ≤ 512 bytes, ≤ 8 addresses | 02 §2.1 |
| Names | ≤ 64 bytes UTF-8 | 04 §4.3 |
| Reconnect | backoff 1 s → 5 min, ±20 % jitter; reset on network change or new discovery | 03 §3.4 |
| `Ping`, `CapabilityUpdate` | ≤ 1/s processed | 04 §4.3 |
| `DeviceInfoUpdate` | ≤ 1 per 10 s processed | 04 §4.3 |
| `DiscoveryKeyUpdate` | ≤ 1/s processed; a repeat of the current key is a no-op | 04 §4.3 |
| `Error` | ≤ 10/s sent per connection; received ones logged ≤ 1/s per peer | 04 §4.1, 7.6 |
| All received envelopes | more than 5× the sum of the per-type limits in 10 s (805 with the defaults) closes `RATE_LIMITED` | 7.2 |

**Memory a paired but hostile peer can cause** (images; `L` = the local image limit, 20 MiB by
default, at most 64 MiB):
- *Receiving.* The announced size is checked against `L` before anything is reserved, the buffer
  grows only with data that arrives, and a byte beyond the announced size ends the stream. With one
  pull per peer and two in all, all peers together can hold at most `2 L` of unfinished images
  (40 MiB), plus the growth slack of the two buffers (under `L` each). A finished image is copied
  once into its shared form and then into the clipboard backend, so for a moment it exists twice.
  Each pull ends after 30 s without progress; one byte now and then keeps it alive, but holds only
  what was sent.
- *Sending.* All transfers of an item share its bytes. A peer that requests and does not read
  adds what QUIC buffers, at most the flow-control window (8 MiB per connection). Each connection
  has one large transfer, so a peer cannot pile up old items, and the 30 s stall timeout frees an
  item that has been replaced.
- *TCP* (03 §3.9). A peer that does not read costs its send queue twice (queued and being written, 512 KiB) and
  the system's send buffer, on top of what QUIC buffers. Its full queue drops packets, as a full UDP
  path does, and holds up no other peer.
- *Kept items.* The latest own item (dropped after 10 minutes) and the content last put on the
  clipboard (held until replaced) are one image each, whatever peers do.

**Memory and disk a paired but hostile peer can cause with files** (11):
- *Receiving.* A file is never held as a whole. One transfer per peer holds at most the stream window (1 MiB),
  what waits for the disk (1 MiB) and the block being written (1 MiB). Then the stream window stays closed and the
  sender waits; other streams of the connection have the rest of its 8 MiB. The lists of offers are bounded by the
  control frame: at most 4 × 64 KiB per peer.
- *Sending.* One transfer per peer holds two blocks of 256 KiB and what QUIC keeps until it is acknowledged, at most the
  stream window (1 MiB) more. A peer that does not read is cut off after 30 s.
- *Disk.* Where files are saved without asking, a peer can fill the disk up to the reserve of 1 GiB. Unfinished
  files: at most one per open offer, so 4 per peer, deleted after 24 h.
- *Work.* Resuming makes both sides read the first part of the file again. The limits on serving above bound it.
- *Looking (11 §11.8), at the sharer.* A list is read and sent in blocks of at most 64 KiB, at the pace of the viewer, and never
  held as a whole. A file costs what sending one does. A request keeps its place in the limits until the
  operating system has answered, so a disk that hangs costs at most 3 threads per peer and 16 in all.
- *Looking, at the viewer.* A list is bounded by 10000 entries, about 3 MB with the longest names.

## 7.2 Connection close codes (QUIC application error codes)

| Code | Name | Sent when |
|---|---|---|
| 0x0 | `NO_ERROR` | Normal end. |
| 0x1 | `PROTOCOL_VIOLATION` | Malformed frame or protobuf, non-minimal varint, wrong first message, second `Hello`, control stream ended mid-frame, invalid `Hello.caps`, stream misuse on the pairing ALPN. |
| 0x2 | `UNSUPPORTED_VERSION` | The peer's `proto_minor` is below our minimum. |
| 0x3 | `UNPAIRED` | After sending `Unpair` (and its QUIC acknowledgement, at most 1 s, 02 §2.5). |
| 0x4 | `DUPLICATE_CONNECTION` | Deduplication closes the losing connection (03 §3.4). |
| 0x5 | `HELLO_TIMEOUT` | No `Hello` within 5 s. |
| 0x6 | `RATE_LIMITED` | The peer keeps sending after `RATE_LIMITED` acks or ignored `Ping`s (sustained at more than 5× the limit for 10 s), or sends envelopes of any types at more than 5× the sum of the per-type limits (see below), or requests to a shared folder at more than 5× their limit (7.1). |
| 0x7 | `FRAME_TOO_LARGE` | A control frame over 64 KiB. |
| 0x8 | `SHUTTING_DOWN` | The process is stopping. |
| 0x10 | `PAIRED` | Pairing ALPN: pairing completed (sent by R). |
| 0x11 | `PAIRING_FAILED` | Pairing ALPN: any failure, timeout, oversize frame, or a `PairRequest` that arrives while another one is being checked or has been accepted (02 §2.2). With codes also: the code was replaced while the connection waited (02 §2.7). |

**Generic envelope flood.** On an established session, a receiver counts every received
`Envelope` (all body types, including empty ones). More than `5 × S` of them within any 10 s
closes the connection with `RATE_LIMITED`, where `S` is the sum over 10 s of the per-type limits
of 7.1, taken from the receiver's own advertised `Hello.limits` where they apply: the `ClipOffer`
limit (`max_offer_burst + 10 × max_offer_rate`), `Error` 10/s, `Ping`, `CapabilityUpdate` and
`DiscoveryKeyUpdate` 1/s each, and one `DeviceInfoUpdate`. With the defaults `S` = 30 + 131 = 161,
so the 806th envelope within 10 s closes. Answers to the receiver's own messages (`Pong`,
`ClipAck`, `ClipRequest`, the file messages) have no term of their own; the factor 5 covers them. A receiver may cap
`5 × S` at 65 536 (a memory bound for very large advertised offer limits).

Receivers of an unknown code treat it as `PROTOCOL_VIOLATION` for logging and back off as usual.
After `UNPAIRED` on an established session, the receiver removes the peer as if it had received
`Unpair` (02 §2.5), and does not reconnect. After
`DUPLICATE_CONNECTION` it keeps using the other connection and does not back off.

## 7.3 Pre-authentication behaviour

Before the TLS handshake completes, a device knows nothing about the other side except its
address. The rules there:
- Drop datagrams that would start a connection from a source that is not local scope (03 §3.1),
  without a response.
- Enforce the pre-auth limits of 7.1. Excess `Initial`s are dropped or answered with Retry; they do
  not allocate connection state. The per-source limits key IPv6 sources by their `/64`, because a
  host can use any number of addresses in its prefix.
- A handshake that has not completed **10 s** after the first `Initial` of the connection was
  accepted is abandoned (no close code), so a client that stalls cannot hold a slot for the
  300 s idle timeout. The same deadline applies to the dialer's attempts.
- Inbound handshakes have their own budget. They never use up the slots for established sessions
  or for this device's own dials, so a flood of unauthenticated handshakes cannot stop the device
  from dialing its peers (the dial rule lets either side dial).
- TCP connections (03 §3.9) take their places and tokens from the same budgets, so that an attacker does
  not get two. At most half of the places go to TCP, and one per source: silent connections then
  do not keep UDP out. They can keep the TCP connections of other devices out: that takes one source where
  one place goes to TCP (Android), two where two do, for 10 s each time and again after that. It matters only where
  UDP is blocked, and the device's own dials are not affected. Excess connections are closed at once. One rule goes the other
  way: if the source has no place left, its TCP connection takes the one of its own oldest UDP
  handshake. Where UDP gets in but not out, a peer's UDP attempts would otherwise hold its places until
  their deadline and keep its own TCP connection out.
- No application data exists before the handshake (0-RTT disabled).
- A failed verification (unknown key, wrong key, no ALPN) ends the handshake with a TLS alert. No
  application close code is used, and no stored trust changes.

## 7.4 Stream reset codes (`RESET_STREAM` / `STOP_SENDING`)

| Code | Name | Meaning |
|---|---|---|
| 0x100 | `CANCELLED` | The transfer is no longer wanted (unknown `transfer_id`, stall, superseded). |
| 0x101 | `TOO_LARGE` | Header or data larger than allowed or announced. |
| 0x102 | `HASH_MISMATCH` | Reserved for incremental verification of resumable transfers. v1.0 reports hash mismatches with `ClipAck{INVALID}`. |
| 0x103 | `NOT_AVAILABLE` | The sender no longer holds the data, or the file changed. `FS_RPC`: every refusal (11 §11.8). |
| 0x104 | `UNKNOWN_STREAM_KIND` | The stream kind is unknown or not negotiated. |
| 0x105 | `BUSY` | `FS_RPC`: too many requests now; says nothing about the request (11 §11.9). |

## 7.5 `Error` codes (non-fatal, in `Envelope`)

| Code | Name | Meaning |
|---|---|---|
| 1 | `UNSUPPORTED` | Unknown or empty `Envelope.body`. |
| 2 | `NOT_NEGOTIATED` | A feature message whose capability is not in the effective set. |
| 3 | `BAD_REQUEST` | Valid protobuf with invalid values, where the message has no own way to say so. |
| 4 | `NOT_AVAILABLE` | `ClipRequest` for an item or representation the origin no longer holds; `FileRequest` for a file that cannot be sent (11 §11.4). |

## 7.6 Logging

- Never log clipboard data, content hashes (05 §5.2), pairing URIs and codes, PAKE shares, secrets, `disc_key`s, MACs,
  exporter values, or `Error.detail`/close reasons received from peers beyond 64 bytes.
- Peer-supplied text (`Error.detail`, close reasons, names) is logged with every byte outside
  printable ASCII (`0x20`–`0x7e`) escaped, so a peer cannot forge log lines. Received `Error`s are
  logged at most once per second per peer.
- Never log file names, folders or hashes of files, nor what was asked for in a shared folder. An offer is logged by its number of files, sizes and codes.
- Log device IDs, `ClipItemId`s, sizes, codes and timings. If a log needs to show that two
  events concern the same content, it uses `HMAC-SHA256(log_key, content_hash)[0..8]`, where
  `log_key` is 32 random bytes generated per process start and never written anywhere; such
  values cannot be compared across devices or runs, by design.
- A TLS pin failure is logged with the device ID (or "unknown key") and the remote address only.
