# 03. Transport and streams

## 3.1 Endpoint

- Every device (phone or PC) runs **one** QUIC endpoint on **one** UDP socket that both
  accepts and dials. Outgoing connections **MUST** use that same socket. As a result, the source
  address of any connection from a device is also a valid address to dial it on. The one exception
  is a connection inside TCP (3.9).
- The socket **SHOULD** be dual-stack (`[::]:port`, `IPV6_V6ONLY` off) where the platform allows.
  On Android it is instead bound to the current Wi-Fi network only (not cellular or VPN): the
  socket is bound to that network and to its address (a specific-address bind, not the
  wildcard), and is rebound, keeping the port where possible, whenever that network or address
  changes (SR1-23). Existing connections on the old socket end; peers redial.
- **Port:** at install, pick a random port in 49152–65535 and persist it. If it is busy at
  start, bind an ephemeral port for this run and advertise that one instead (mDNS SRV, next QR
  or link). Retry the persisted port on the next start.
- **Local scope.** Nibble Link runs on the local network only (00, "Out of scope"). An address
  is *local scope* for a device if it is
  - IPv4 private (`10/8`, `172.16/12`, `192.168/16`) or link-local (`169.254/16`);
  - IPv6 link-local (`fe80::/10`) or unique local (`fc00::/7`);
  - inside an on-link prefix of one of the device's own listening interfaces (this covers global
    IPv6 `/64`s and public IPv4 LANs); or
  - loopback (tests and local tools).

  The endpoint **MUST** drop, without any response (no Retry, no Version Negotiation), every
  datagram that would start a new connection from a source address that is not local scope. It
  **MUST NOT** dial addresses that are not local scope, whatever their source (mDNS, cache,
  pairing URI, manual entry). A firewall is not assumed: many Linux desktops have a global IPv6
  address and no inbound filter, and phones may have global addresses on cellular.
- **Extra local prefixes** (setting `extra_local_prefixes`, SR1-21). A list of CIDR prefixes
  (e.g. `100.64.0.0/10` for an overlay network, a WireGuard subnet), **empty by default**, that the
  user adds explicitly. An address inside one of them is local scope too, for both the inbound
  filter and dialing. It never makes the unspecified, multicast or broadcast addresses local, and
  it is a local setting that nothing on the wire or from a peer can change. Intended for PCs; the
  Android app does not expose it. Implementations **MUST** reject, when the setting is changed
  or loaded, an extra prefix of length `/0`, an IPv4 prefix shorter than `/8` and an IPv6 prefix
  shorter than `/16` (an entry loaded from storage that breaks this is dropped and reported);
  on-link prefixes from interface netmasks are not subject to this rule. IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`, as seen on a
  dual-stack socket) are judged as their IPv4 address, for every rule above.

## 3.2 QUIC and TLS profile

| Item | Requirement |
|---|---|
| QUIC | Version 1 (RFC 9000) only. |
| TLS | 1.3 only (RFC 8446). |
| Cipher suites | `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384`, `TLS_CHACHA20_POLY1305_SHA256` (library preference order). |
| Key exchange | `X25519MLKEM768`, `X25519`. Nothing else. |
| Signatures | `ed25519` only. |
| Certificates | RFC 7250 raw public keys in **both** directions (`server_certificate_type` and `client_certificate_type` = `RawPublicKey`). The server always sends `CertificateRequest`; a client without a certificate fails. Format: 01 §1.2. |
| ALPN | Mandatory. A client offers **either** the session ALPNs it supports, newest first (v1.0: only `nibble/1`), **or** only `nibble-pair/1`; it never mixes the two kinds. The server selects the newest session ALPN both support. No match: `no_application_protocol`. Because the offered list and the selection are in the authenticated handshake transcript, an attacker cannot force an older one (08 §8.1). |
| SNI | The client sends no `server_name` extension. (A keyed SNI "knock", 09 §9.3, is reserved.) |
| 0-RTT, 0.5-RTT | Disabled on both sides: no `early_data`, servers reject it. A server **MUST NOT** send application data (stream or datagram frames) before the handshake is complete, i.e. before it has verified the client's certificate. |
| Resumption | Disabled: servers issue no session tickets, clients offer no PSK. Every connection does a full handshake, so every connection checks the current pin set. |
| Datagrams | `max_datagram_frame_size` = 1200 (RFC 9221). Received datagrams are dropped unless an `input.*` capability is negotiated (none in v1.0). |

Transport parameters (each side's receive limits; 07 has the full table). The handshake
values are deliberately small, because they are fixed before the peer is authenticated and,
with some QUIC stacks, before the ALPN is known. Once a `nibble/1` session is established (3.5),
each side raises its limits to the session values with `MAX_STREAMS` and `MAX_DATA`. On
`nibble-pair/1` they are never raised.

| Parameter | Handshake value | Session value (`nibble/1`, after both `Hello`s) |
|---|---|---|
| `max_idle_timeout` | 300 s | (unchanged) |
| `initial_max_streams_bidi` | 1 | 4 |
| `initial_max_streams_uni` | 0 | 16 |
| `initial_max_stream_data_*` | 1 MiB | (unchanged) |
| `initial_max_data` | 128 KiB | 8 MiB |

128 KiB holds any valid `Hello` and a full 64 KiB control frame, so session setup never waits
for credit. The handshake itself **MUST** complete within **10 s** (07 §7.3), independently of
`max_idle_timeout`.

Connection migration is allowed, but never between UDP and TCP (3.9). Keep-alives are local policy: 25 s while the screen is on or on
a PC, 240 s while a phone screen is off (to be tuned). They may be QUIC PING frames or the
application `Ping` (04), sent when nothing else was sent for the interval; the receiver's
one-per-second `Ping` limit is far above either rate.

## 3.3 Certificate verification

Verification happens inside the TLS handshake, before any application data.

**`nibble/1`**
- Server: the client's key **MUST** be in the pin set (the `pk` of a stored peer) and differ from
  its own key. Otherwise the handshake fails (alert `bad_certificate`).
- Client: the server's key **MUST** be the pinned key of the peer it intends to reach. Otherwise
  the handshake fails. (Dialing an address that answers with another peer's key also fails.)
  Address sources only say where to try, not who is there.
- After the handshake, `peer_device_id = SHA-256(pk)[0..16]` of the authenticated key. Every
  later decision on this connection uses that ID.

**`nibble-pair/1`**: 02 §2.3.

**Both ALPNs at once.** While a pairing window is open the server offers both ALPNs, and a TLS
stack may not let the certificate verifier see the negotiated ALPN. Such a server **MAY** accept any
valid key except its own during the handshake; it **MUST** then check the rule of the negotiated
ALPN (above for `nibble/1`, 02 §2.3 for `nibble-pair/1`) as soon as the handshake completes, and
close a connection that fails it at once (`PROTOCOL_VIOLATION`), before accepting any stream. A
server that offers only `nibble/1` (no window open) always fails the handshake as above.

A pin failure is logged with the device ID only. It never changes stored trust and never
prompts the user (02 §2.6).

## 3.4 Dial rule and deduplication

At most one session exists per pair of peers. For two peers with device IDs `lo < hi`
(byte-wise, 00):

1. **`lo` dials** as soon as it has at least one address for `hi` and has no session with
   `hi` and no dial to it in progress.
2. **`hi` waits.** When `hi` learns an address for `lo` (discovery, cache at start, URI,
   manual entry), it starts a timer of **3 s + uniform random 0–1 s**. When the timer fires, it
   dials only if it has no session with `lo` and no handshake from `lo` is in progress.
   A handshake from `lo` that is not yet authenticated (any inbound handshake from one of `lo`'s
   addresses) defers the dial for at most one handshake deadline (10 s, 07 §7.3) after the
   timer first fired, so `hi` dials at the latest 3–4 s + 10 s after it armed the timer even if
   such handshakes keep arriving; only an authenticated connection from `lo` that is waiting for
   `lo`'s `Hello` defers it longer (until it is ready or ends by `HELLO_TIMEOUT`).
3. **Dialing** tries all known addresses of the peer, in order of preference (most recently
   successful first), starting a new attempt every 250 ms while none has completed. The first
   handshake to complete wins and the others are abandoned. If UDP does not get through, the same
   dial goes on over TCP (3.9).
4. **One `Hello` per dial.** When one of a dialer's parallel attempts (rule 3) completes, the
   dialer closes the others at once with `DUPLICATE_CONNECTION` and opens the control stream and
   sends `Hello` only on the winner. A connection is **ready** for the dialer when it has sent
   `Hello` on it, and for the listener when it has received the dialer's `Hello` on it. A
   listener never closes a connection that is not ready because of deduplication; one that never
   becomes ready ends by `HELLO_TIMEOUT`.
5. **Deduplication.** When a connection with a peer becomes ready while another connection with
   the same peer is ready or established, both sides decide locally, from the TLS-authenticated
   device IDs and their own role on each connection only:
   - if the two have different dialers, keep the one whose **dialer is `lo`**, and close the other
     with `DUPLICATE_CONNECTION` (0x4);
   - if they have the same dialer, keep the one that became ready **later** and close the older one.
     (The dialer dials again only when it has no session, so for it the older one is dead; the
     listener may not have noticed yet.)

   Both sides reach the same result without extra messages: the dialer decides between its own
   attempts, and between dialers the rule is symmetric. Because readiness requires a `Hello`,
   an abandoned parallel attempt can never displace the connection the dialer actually uses.

   **Dead session (local policy).** `hi` only dials when it has no session, so when `lo` keeps an
   established connection and closes a newer one dialed by `hi`, the kept one may be dead (`hi`
   was killed and restarted). `lo` **SHOULD** then probe it, unless an envelope arrived on it in
   the last 2 s: send `Ping`, again every 2 s, and if it receives no envelope at all on it within
   6 s, close it (`NO_ERROR`) and dial again without backoff. One probe runs at a time; a further
   duplicate does not restart it.
6. **Reconnect.** After a session ends (other than by `UNPAIRED` or `DUPLICATE_CONNECTION`), the
   rule above applies again, with exponential backoff per peer: 1 s doubling to 5 min, ±20 %
   jitter. Backoff resets on a local network change, and when discovery yields an address for the
   peer that is not already a candidate, at most once per 60 s per peer (spoofed announcements
   must not turn backoff off).

Third parties cannot influence any of this: they cannot complete a `nibble/1` handshake with a
peer's key, so they can neither create a competing connection nor make a peer close a good one.
Device IDs come from keys, so a peer could grind its key to always be `lo`; that only makes it
the dialer and gives it nothing else.

Messages sent on a connection that is closed by deduplication may be lost. That is safe: the
clipboard messages are idempotent, and the origin re-offers its latest item on the kept
session (05 §5.7).

## 3.4a Where to sync

A device that listens and announces on every network can be recognised there by strangers (09 §9.3
items 1-2). The user **MAY** be given the choice where it takes part. Nothing of this is visible on the wire.

| Choice | Behaviour |
|---|---|
| Every network (default) | As in the rest of this document. |
| Where a paired device is found | Silent, but browsing (06 §6.3), until discovery recognises the announcement of a paired device. Then as above until the network changes. |
| Chosen networks | As above on the networks in the user's list, silent elsewhere. |

- **Silent** means: no announcement, no UDP or TCP port open for peers, and no dialing, also not of cached,
  URI or manual addresses. Sessions that are up when it starts are closed (`SHUTTING_DOWN`). Copies made
  while silent are handled as when every peer is offline (05 §5.7): the latest goes out on the next
  session.
- **Browsing while silent.** With "where a paired device is found" the mDNS queries for the service type
  still go out. They show that the app is there, but not who it is. On a network that is not chosen the
  device does not browse either.
- **A network change** is a changed set of (interface, on-link prefix), or the platform saying that it is on
  another network (for example another Wi-Fi with the same prefix). A renewed lease is not one. If in
  doubt the device becomes silent; a paired device is recognised again within seconds.
- **Switched off.** A user's "sync off" **SHOULD** make the device silent in the same way, whatever the choice.
- **Pairing.** While the pairing window is open or a pairing attempt runs, the device is not silent,
  whatever the choice and the network, and afterwards it is again. While its user looks for devices that show a
  code (06 §6.7) it only sends mDNS queries for them, on every network. That changes nothing else: a silent device stays
  silent, and on chosen networks sessions, open ports and announcements stay as they are.
- **Two silent devices never find each other.** At least one of two peers has to sync on every network or
  have this network in its list.
- **Which network this is** is the platform's matter. It **SHOULD** be a Wi-Fi network's name, or for a
  wired one the hardware address of the default gateway. A network that cannot be identified, and virtual
  interfaces (containers, bridges, VPNs), count as not chosen. With several networks at once only the
  chosen ones take part.

## 3.5 Session establishment

```mermaid
sequenceDiagram
  participant A as Dialer
  participant B as Listener
  A->>B: QUIC + TLS 1.3, ALPN nibble/1, mutual pinned RPK
  A->>B: opens bidi stream 0 (control), Hello
  B->>A: Hello (on stream 0)
  Note over A,B: session established: effective minor + capabilities fixed
  A->>B: DiscoveryKeyUpdate, then queued ClipOffer (if any)
  B->>A: DiscoveryKeyUpdate, then queued ClipOffer (if any)
```

- The **dialer** opens the control stream (the client-initiated bidirectional stream with ID 0)
  right after the handshake and sends `Hello` as its first frame.
- The **listener** sends its `Hello` as its first frame on the control stream as soon as it
  has accepted the stream, without waiting for the dialer's `Hello`.
- The first `Envelope` each side receives **MUST** be a `Hello`; anything else, or a second `Hello`
  later, is a `PROTOCOL_VIOLATION`. Neither side sends anything other than `Hello` before it has
  received the peer's `Hello`.
- Each side **MUST** have received the peer's `Hello` within **5 s** of handshake completion,
  otherwise it closes with `HELLO_TIMEOUT` (0x5).
- **Version.** Each implementation has a minimum `proto_minor` it accepts (v1.0: 0). If the peer's
  `proto_minor` is below it, close with `UNSUPPORTED_VERSION` (0x2). Otherwise the
  **effective minor** is the smaller of the two, and both behave as that minor.
- **Capabilities.** The effective set is computed as in 08 §8.3. It is recomputed whenever
  either side sends `CapabilityUpdate` or the local grants for the peer change.
- The session is established when a side has both sent and received `Hello`. At that point it
  raises its transport limits to the session values (3.2). (Deduplication already happened when
  the connection became ready, 3.4.)

## 3.6 Framing

Every frame on every stream is:

```
frame = varint(len) || body          body = len bytes, one protobuf message
```

- `varint` is the protobuf base-128 varint (LEB128, least significant group first).
  It **MUST** be minimally encoded (no trailing `0x80`-continued zero groups), else
  `PROTOCOL_VIOLATION`.
- `len` is checked **before** reading or allocating the body. Caps per stream type:

  | Stream | Message | Max `len` | Over the cap |
  |---|---|---|---|
  | control (`nibble/1`) | `Envelope` | 65536 (64 KiB) | close `FRAME_TOO_LARGE` (0x7) |
  | pairing (`nibble-pair/1`) | `PairEnvelope` | 4096 | close `PAIRING_FAILED` (0x11) |
  | any other stream | `StreamHeader` (first frame only) | 64 | reset the stream `TOO_LARGE` |
  | `FS_RPC`, after the header | `FsRequest` | 32768 | reset the stream `TOO_LARGE` |
  | `FS_RPC`, the answer | `FsReply` | 65536 | `STOP_SENDING(TOO_LARGE)` |

- A varint that would exceed the cap is rejected as soon as enough of it is read; at most 3 bytes
  of length prefix are ever needed.
- `len` = 0 is valid (an all-default message).
- A body that fails protobuf decoding is a `PROTOCOL_VIOLATION`. (Unknown fields are not a
  decode failure; they are ignored.)
- A stream that ends (FIN or reset) in the middle of a frame is a `PROTOCOL_VIOLATION` on the
  control and pairing streams, and a failed transfer on all others.

## 3.7 Streams

| Stream | Opened by | Content |
|---|---|---|
| Control: client-initiated bidi stream 0 | dialer | `Envelope` frames in both directions for the session lifetime |
| Uni, kind `CLIP_PAYLOAD` (1) | the side holding the data, in answer to `ClipRequest` | `StreamHeader` + raw bytes |
| Uni, kind `FILE` (2) | the side that offered the file, in answer to `FileRequest` | `StreamHeader` + raw bytes + 32-byte hash (11 §11.5) |
| Bidi, kind `FS_RPC` (3) | the side that looks through shared folders | `StreamHeader` + `FsRequest`; the answer in the other direction (11 §11.9) |
| Kind `INPUT_RELIABLE` (4) | reserved | – |
| DATAGRAM | reserved | `varint channel_id || payload`; dropped unless negotiated |

- Every stream other than the control stream starts with exactly **one** `StreamHeader` frame,
  which **MUST** arrive within 5 s of the stream opening (else reset `CANCELLED`).
- A kind that is unknown or not negotiated: `STOP_SENDING(UNKNOWN_STREAM_KIND)` (and, for bidi
  streams, `RESET_STREAM(UNKNOWN_STREAM_KIND)`). The connection stays up.
- Closing the control stream (FIN or reset) by either side ends the session: the other side
  closes the connection with `NO_ERROR`, or `PROTOCOL_VIOLATION` if it ended mid-frame.
- Priority (when sending): control > input > clip payload > list of a shared folder > file. A file **MUST NOT** hold up the control stream
  or a clip payload: it is only sent with what these leave unused.

### `CLIP_PAYLOAD` streams

```
StreamHeader{kind = CLIP_PAYLOAD, transfer_id, size} || size raw bytes || FIN
```

- `transfer_id` is the `ClipRequest.transfer_id` it answers, and `size` the requested
  representation's `ClipRep.size`.
- Receiver checks: the `transfer_id` is one of its outstanding requests (else
  `STOP_SENDING(CANCELLED)`); `size` equals the offered size (else `STOP_SENDING(TOO_LARGE)` if bigger,
  `CANCELLED` otherwise); no more than `size` bytes follow (else `STOP_SENDING(TOO_LARGE)`).
- After FIN, the receiver computes the content hash (05 §5.2) and compares it with `ClipRep.hash`.
  A short stream, a reset, or a hash mismatch fails the transfer (`ClipAck` status:
  `UNAVAILABLE` for an incomplete stream, `INVALID` for a hash mismatch).
- A transfer that makes no progress for 30 s is cancelled by the receiver
  (`STOP_SENDING(CANCELLED)`, `ClipAck{UNAVAILABLE}`).
- The sender resets with `NOT_AVAILABLE` if the item stops being available during the transfer.

## 3.8 Closing

| Situation | Action |
|---|---|
| Normal end (user disabled sync, peer sleeping by policy) | `CONNECTION_CLOSE` `NO_ERROR` (0x0) |
| Process shutting down | `SHUTTING_DOWN` (0x8) |
| Protocol errors | the codes in 07 §7.2 |

A `CONNECTION_CLOSE` is one datagram that QUIC does not repeat. If it is lost, the other side keeps the session until
the idle timeout (300 s). A device that stops its endpoint **SHOULD** therefore send it again a few times within half a
second; a receiver that already has it ignores the copies (RFC 9000 §10.2.2).

The close reason phrase is ASCII, at most 64 bytes, and never contains clipboard data. It is
for logs only; behaviour depends only on the code.

## 3.9 QUIC inside TCP

Some networks block UDP between devices. For them the same QUIC connection is carried, packet for
packet, inside a TCP connection. Everything above UDP stays as it is: TLS, keys, ALPNs, pairing,
streams, limits, `Hello`, deduplication and close codes.

**On the wire.** Each QUIC packet (what would be one UDP datagram) is

```
packet = u16 big endian length || length bytes
```

- `length` is 1–16384. A receiver closes the TCP connection as soon as it reads 0 or a larger value,
  and never reserves memory because of a stated length beyond that maximum.
- Nothing else is sent: no greeting, version or name.
- 16384 bounds what an unauthenticated device can make a listener hold for an incomplete packet, and is
  four times what is sent today (4096), so senders can change that without a new version.
- One TCP connection carries **one** QUIC connection, started by the side that dialed the TCP connection. A
  listener that sees the start of a second one, and a dialer that sees the start of any, closes the
  TCP connection. When the QUIC connection ends, the TCP connection is closed, after a moment for the
  last packets; when the TCP connection ends, so does the QUIC connection.
- A QUIC connection stays on the path it was made on. Path MTU discovery and Retry are not used here.

**Listening.** On the same address and port number as UDP, so nothing changes in discovery (06), pairing
URIs or stored addresses. It is bound, tied to a network and rebound together with the UDP socket (3.1);
a rebind ends the TCP connections of the old one. If only the TCP port is taken, the device runs without a TCP
listener and says so in its log and diagnostics. While the device syncs on chosen networks only (3.4a), TCP
listens on the addresses of these networks' interfaces only, and follows them when they change: a system completes a
TCP handshake before the program sees it, so elsewhere the port would be visible. A TCP connection from an address that is not local
scope (3.1) is closed without a byte. Outgoing TCP connections follow the same scope and network rules.

**Addresses.** An outgoing TCP connection comes from a random port. The listener **MUST NOT** store the
address it sees as one to dial.

**When it is used.** UDP first, always:
- A dial (3.4 rule 3) starts with UDP to all addresses, 250 ms apart. If none of these attempts has
  completed after **2 s**, TCP attempts to the same addresses start, 250 ms apart too, while the UDP
  attempts go on. If this peer's last session was on TCP, the delay is **500 ms**; that is remembered in
  memory only and forgotten on a local network change.
- An address where UDP got an answer (the handshake failed, e.g. another device's key) is not tried
  over TCP.
- The first handshake to complete wins, whatever carries it (3.4 rules 3–5).
- A device that starts listening while it is being dialed may get a TCP session although UDP works: a
  lost first UDP packet is repeated after 1 s and then 3 s (RFC 9002), and TCP starts in between.
- A session on TCP stays there until it ends. There is no probing for UDP; the next dial starts with it.

**How long a dial takes.** Each attempt has its own 10 s (for TCP: connecting and handshake together).

| | UDP only | with TCP |
|---|---|---|
| Last attempt starts, 1 address | 0 s | 2 s |
| Last attempt starts, 8 addresses | 1.75 s | 3.75 s |
| Dial given up at the latest | 11.75 s | 13.75 s |

- `hi`'s grace (3–4 s, 3.4 rule 2) stays longer than the time after which `lo` turns to TCP, so `lo` still
  dials alone in most cases. An accepted TCP connection from one of `lo`'s addresses counts as a
  handshake in progress and defers `hi`'s dial like one over UDP.
- Backoff (3.4 rule 6) starts when the whole dial has failed, as before. An unreachable peer costs a few
  TCP connection attempts more per dial.

**UDP blocked during a session.** Nothing reports that, so the session ends at the idle timeout
(300 s, 3.2) or when a device's network changes. Then the next dial finds TCP.
Measured with the default timings: 303 s from the first dropped datagram to a session over TCP (300 s idle,
1 s backoff, 2 s for UDP).
