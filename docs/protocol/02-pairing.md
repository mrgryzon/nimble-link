# 02. Pairing

Pairing makes two devices peers: each stores the other's public key (the **pin**), name, kind,
discovery key and addresses. There are two methods: a one-time **pairing URI**, shown as a QR
code or copied as a link (`v = 1`, 2.1–2.4), and an **8-digit code** (`v = 2`, 2.7). Any device kind can take
either role.

- **Responder R**: shows the QR code, link or 8-digit code and opens a pairing window.
- **Initiator I**: scans, pastes or types it and dials R.

## 2.1 Pairing URI

```
nibble://pair?v=1&pk=<b64url pk_R>&s=<b64url s>&a=<addr>,<addr>,...&n=<name>
```

| Param | Required | Content |
|---|---|---|
| `v` | yes | Pairing URI version, the string `1`. |
| `pk` | yes | R's 32-byte Ed25519 public key, b64url (43 characters). |
| `s` | yes | The 16-byte pairing secret, b64url (22 characters). |
| `a` | yes | 1–8 comma-separated addresses of R's endpoint: `1.2.3.4:port` or `[2001:db8::1]:port`. Port 1–65535. |
| `n` | no | R's display name, UTF-8, at most 64 bytes after percent-decoding. |

Encoding (generator):
- Scheme `nibble`, host `pair`, empty path, then the query. Parameters in the order above.
- Each value is percent-encoded: every byte outside RFC 3986 *unreserved* (`A–Z a–z 0–9 - . _ ~`)
  and outside `:` and `,` is written `%XX` (uppercase hex). `[` and `]` therefore appear as
  `%5B` / `%5D`.
- Addresses: the local-scope addresses (03 §3.1) of the interfaces R listens on, global IPv6
  addresses inside an on-link prefix included, most likely first. IPv6 link-local addresses
  **SHOULD NOT** be included (their zone ID is meaningless to I). Zone IDs **MUST NOT** appear.
- Length: if the URI would exceed 512 bytes, the generator drops addresses from the end of the
  list (keeping at least one), then shortens `n` at a character boundary or omits it.

Decoding (parser). The parser is network-facing in effect (a QR code is attacker-controllable),
so it is strict:
- The whole URI is at most **512 bytes**. The scheme and host match case-insensitively; anything
  else (userinfo, port, path other than empty or `/`, fragment) is an error.
- Parameters are split on `&`, then on the first `=`. Values are percent-decoded (`%XX`, either
  case); a malformed escape is an error. `+` is a literal `+`. A raw character that RFC 3986
  does not allow in a query (space, `[`, `]`, non-ASCII, controls, ...) is also an escape error.
  Parameter names are matched exactly (case-sensitive, not decoded). Empty segments are
  skipped, a segment without `=` has an empty value, and an empty `n` counts as absent.
- A **duplicated** known parameter is an error. **Unknown** parameters are ignored.
- `v` other than `1`: error "unsupported pairing link version" (the user needs a newer app).
- `pk`, `s`: unpadded b64url with canonical trailing bits; must decode to exactly 32 / 16 bytes. `pk` must pass the key validation of
  01 §1.2 (canonical encoding, not of small order) and must differ from the parser's own `pk`.
- `a`: 1–8 entries, each a literal IP address and port (no host names; IPv4 in dotted-decimal
  without leading zeros, IPv6 in brackets; port in decimal without leading zeros); otherwise an error.
  The unspecified addresses (`0.0.0.0`, `::`), multicast addresses and `255.255.255.255` are an
  error (`bad_address`). At dial time I skips entries that are not local scope for it (03 §3.1);
  if none is left, pairing fails with "the other device is not on this network".
- `n`: valid UTF-8, ≤ 64 bytes. It is a hint only: the name R sends in `PairAccept` replaces it.

The URI is a **secret** until it expires or is used. Apps **MUST NOT** log it, put it in
notifications, or keep it in history. A copied link **MUST** be marked sensitive with the
platform's hint (05 §5.9: `x-kde-passwordManagerHint` = `secret` on Linux, `EXTRA_IS_SENSITIVE` on
Android) so clipboard managers and other sync tools skip it, and **SHOULD** be removed from the
clipboard when the window closes (if the clipboard still holds it). The Android "Show pairing
code" screen sets `FLAG_SECURE` (no screenshots, screen recording or recents thumbnail).
Nibble Link **MUST NOT** sync a clipboard item that contains the string `nibble://pair`
(ASCII case-insensitive) anywhere, whether or not it parses.

**Starting pairing (initiator).** I starts pairing only from an explicit user action in Nibble
Link's own pairing UI (scanning a code, or pasting into "Pair with link"). A pairing URI that
arrives any other way (an OS URL or intent handler, a share, `PROCESS_TEXT`, a clipboard
watcher) **MUST NOT** start a handshake by itself: at most it opens the pairing screen with the
link filled in, and the user confirms there.

## 2.2 Pairing window (responder)

| Rule | Value |
|---|---|
| Opened by | An explicit user action ("Add device", "Show my code", "Copy pairing link", "Show 8-digit code"). It has one method. |
| Secret | `s` = 16 bytes from a CSPRNG, new for each QR/link; or an 8-digit code (2.7). |
| Lifetime of one `s` | 120 s from its creation, or until one `PairRequest` has passed the MAC check against it (single use). An expired `s` is not renewed. For `v = 1` a request that fails a check (wrong version, bad structure, wrong MAC) does **not** consume `s`. |
| Windows | At most one per device. Opening a new one invalidates the previous `s`. |
| Attempts | For `v = 1` (128-bit `s`) failed attempts are not counted: online guessing is hopeless, and counting them would let anyone on the LAN close the window. Pairing connections are rate-limited per source instead (07 §7.1). Low-entropy methods (codes, 2.7) count them: after a failed attempt the UI shows a new code, valid for another 120 s, and after **3 failed attempts** the window closes. 2.7 says what a failed attempt is. |
| Lockout | Low-entropy methods only: each window closed by failures doubles the minimum wait before the next code can be shown: 30 s, 60 s, 120 s … capped at 15 min; reset by a successful pairing (by either method). |
| Closes | On success, on expiry of `s`, when a request passed the MAC check but pairing did not complete (`s` is used up), or when the pairing UI is hidden (CANCELLED); for low-entropy methods also on 3 failures. Android phones close it when the "Show my code" screen leaves the foreground. A `v = 1` window therefore lasts at most 120 s; reopening it takes a new user action. |

While a window is open, the endpoint accepts the ALPN `nibble-pair/1` in addition to `nibble/1`.
While no window is open, it **MUST NOT** offer `nibble-pair/1`, so pairing handshakes fail
during TLS (`no_application_protocol`).

Concurrency: R accepts at most **two** `nibble-pair/1` connections at a time (more are closed with
`PAIRING_FAILED` right after the handshake, before any stream is accepted), so the losing
parallel attempt of an honest I (2.3) does not block the winning one. At most **one** of them is from the
same source (IPv4 address or IPv6 `/64`, as for the rate limit in 07 §7.1); a second one is closed the same way.
I sends nothing on a losing attempt, which normally arrives after the winning one. An I that lost its
connection without a close is refused until the step timeout of the old one (10 s) has passed. R checks at most **one** `PairRequest` at a time: a `PairRequest` that arrives while
another is being checked or after `PairAccept` was sent is answered by closing that connection
with `PAIRING_FAILED`; it does not consume `s` and does not count as a failure. These
connections also count against the pre-auth limits (07 §7.3).

## 2.3 Handshake

On `nibble-pair/1`:
- **I** (QUIC client) **MUST** pin R's raw public key to `pk_R` from the URI. Any other key
  is a hard failure. I presents its own raw public key.
- **R** (QUIC server) accepts **any** valid Ed25519 client raw public key on this ALPN, except its
  own `pk`. It still verifies `CertificateVerify`, so I proves possession of `pk_I`.
- I tries the URI addresses in parallel (staggered by 250 ms in the listed order) and keeps the first
  handshake that completes. It closes the other attempts at once (`NO_ERROR`) and opens the pairing
  stream only on the kept connection. To an address that has not answered over UDP after 2 s, I also
  tries TCP (03 §3.9), with the same rules.

Both sides then compute the channel binding:

```
E = TLS-Exporter(label = "EXPORTER-nibble-pair-v1", context = "" (empty), length = 32)
```

In TLS 1.3 an empty context and an absent context give the same value (RFC 8446 §7.5);
implementations pass an explicit empty context. `E` is unique to this connection: it depends on
both TLS randoms, the (EC)DHE secret and the handshake transcript, which includes the ALPN and
both certificates. E is computed only after the handshake completed, i.e. after R verified I's
`CertificateVerify`.

## 2.4 Messages and MACs

I opens the first bidirectional stream. Each side sends `PairEnvelope` frames on it (framing: 03 §3.6).
No other stream is opened on a pairing connection; a peer that opens one is in violation
(`PROTOCOL_VIOLATION`).

```
mac_I = HMAC-SHA256(key = s, "I" || E || pk_R || pk_I)     (97-byte message)
mac_R = HMAC-SHA256(key = s, "R" || E || pk_R || pk_I)
```

`pk_R` and `pk_I` are the 32-byte keys **as authenticated by TLS** on this connection (for I,
`pk_R` equals the pinned URI key).

```mermaid
sequenceDiagram
  participant I as Initiator (client)
  participant R as Responder (server, window open)
  I->>R: QUIC/TLS, ALPN nibble-pair/1 (I pins pk_R; R accepts any pk_I)
  Note over I,R: both compute E
  I->>R: PairRequest{v=1, mac_I, name_I, kind_I, disc_key_I}
  R->>R: verify mac_I in constant time; on success consume s
  alt mac_I valid
    R->>I: PairAccept{mac_R, name_R, kind_R, disc_key_R}
    I->>I: verify mac_R; store peer R (pk_R, name, kind, disc_key_R, URI addresses)
    I->>R: PairComplete{}
    R->>R: store peer I (pk_I, name, kind, disc_key_I, observed address); close window
    R--)I: CONNECTION_CLOSE(PAIRED 0x10)
  else invalid or malformed
    R->>I: PairReject{AUTH_FAILED | BAD_REQUEST | UNSUPPORTED_VERSION}
    R--)I: CONNECTION_CLOSE(PAIRING_FAILED 0x11)
  end
```

Rules for R:
- `PairRequest` **MUST** arrive within **10 s** of handshake completion; otherwise close with
  `PAIRING_FAILED`. Anything other than a `PairRequest` as the first frame: `PairReject{BAD_REQUEST}`.
- A `PairRequest` that passes check 3 consumes `s`. For `v = 1` a request that fails any check
  neither consumes `s` nor counts as a failed attempt (2.2). Codes differ (2.7).
- Checks, in this order, all failing with `PairReject` and the reason given:
  1. `v == 1` (`UNSUPPORTED_VERSION`);
  2. `mac` 32 bytes, `disc_key` 32 bytes, `name` valid UTF-8 ≤ 64 bytes (`BAD_REQUEST`);
  3. `mac == mac_I`, compared in constant time (`AUTH_FAILED`).
- Before step 3 succeeds, R sends **nothing** that identifies it or its user: no name, kind,
  `disc_key`, or reason more specific than the table above.
- After sending `PairAccept`, R waits up to **10 s** for `PairComplete`. Only then does it store I.
  If it does not arrive, R stores nothing and closes with `PAIRING_FAILED`.
- The address R stores for I is the source address and port of the pairing connection
  (devices dial from their listening socket, 03 §3.1). If the connection was over TCP, R stores none:
  nobody listens on that port (03 §3.9). I has R's addresses and dials.

Rules for I:
- Checks on `PairAccept`: `mac` 32 bytes, `disc_key` 32 bytes, name valid (`BAD_REQUEST`), then
  `mac == mac_R` in constant time (`AUTH_FAILED`). On failure: `PairReject`, close with
  `PAIRING_FAILED`, store nothing, and tell the user pairing failed.
- I stores R **before** sending `PairComplete`, and marks it *unconfirmed* until the first
  successful `nibble/1` session. The UI shows unconfirmed peers as "waiting for the other
  device" and lets the user remove them. (If `PairComplete` is lost, R never stored I and I's
  dials fail at TLS; the user removes the stale entry or pairs again.)
- A `PairReject` from R ends the attempt. I shows a generic failure; for `AUTH_FAILED` it suggests
  scanning a fresh code.

Both:
- If the other key is already a peer, pairing again **replaces** its stored name, kind and
  `disc_key`, and keeps nothing else of the earlier pairing (cached addresses are replaced by
  the new ones). Local settings the user made for that peer (grants, 05 §5.5) stay.
- Received names are untrusted. UIs strip control and bidi-override characters before showing them.
- On success, both UIs show the other device's name and fingerprint short form (01 §1.4).
- After `PAIRED`, the devices connect on `nibble/1` following the dial rule (03 §3.3).
  Implementations **SHOULD** let the new peer skip the `hi` grace period once, so the first
  session comes up immediately.

## 2.5 Unpairing and revocation

Removing a peer P (from either side):
1. Delete P's pin, `disc_key`, cached addresses and any queued item for P. From now on P fails
   the TLS handshake.
2. If a session with P is up, send `Unpair{}` on it, wait until it is acknowledged at the QUIC
   level (at most 1 s), then close with `UNPAIRED` (0x3). Any other connection or handshake
   authenticated as P is closed too. Unpairing never waits longer for P; if P is offline it
   simply fails to connect later.
3. Rotate the local `disc_key` (new 32 random bytes) and send `DiscoveryKeyUpdate` to the remaining
   peers (06 §6.5), so P can no longer recognise this device's announcements.

On receiving `Unpair` from P, **or** a `CONNECTION_CLOSE` with `UNPAIRED` on an established
session with P (it is authenticated, and the `Unpair` may have been lost when the connection
closed): do steps 1 and 3 for P, then tell the user "P removed this device".

## 2.6 Trust is changed only by the user

- Only completed pairing (2.4) adds or replaces a pin. Only removal (2.5) or a received
  authenticated `Unpair` deletes one.
- A TLS failure, a key mismatch, a failed pairing attempt or a discovery result **never** changes
  stored trust and never prompts the user. Key mismatches are logged with the device ID only.
- Key rotation (`KeyRotate`, envelope range 70–79) is reserved and not part of v1.0.

## 2.7 Pairing with an 8-digit code

For two devices where scanning or copying a link is awkward (PC↔PC). R shows a code, I picks R from a
list (06 §6.7) or enters its `ip:port`, and the user types the code there. It is `PairRequest.v = 2`
on the same ALPN. Everything of 2.2–2.6 that this section does not change applies.

**The code** is 8 decimal digits, uniformly random from a CSPRNG (no modulo bias), shown as `1234 5678`.
Input ignores white space and dashes. It is as secret as the pairing URI (2.1): never logged, wiped after
use, shown only while the window is open, on Android with `FLAG_SECURE`.

A code has only 26.5 bits, so nothing on the wire may let anyone test guesses afterwards. That is what the
PAKE is for: **CPace** (draft-irtf-cfrg-cpace-21) with the suite CPACE-RISTR255-SHA512, initiator-responder
mode (ADR 0015).

### Values

```
E2    = TLS-Exporter(label = "EXPORTER-nibble-pair-v2", context = "" (empty), length = 32)
PRS   = the 8 digits as ASCII, without the space
CI    = lv("nibble-pair v2") || lv(pk_I) || lv(pk_R)        lv(x) = one byte len(x), then x
sid   = E2
ADa   = "I"       ADb = "R"
Y_I, Y_R = the CPace shares Ya, Yb (32-byte ristretto255 encodings)
ISK   = the CPace output (64 bytes)
mac_I = HMAC-SHA256(key = ISK, "nibble-pair v2 confirm I" || E2 || pk_R || pk_I || Y_I || Y_R)
mac_R = HMAC-SHA256(key = ISK, "nibble-pair v2 confirm R" || E2 || pk_R || pk_I || Y_I || Y_R)
```

(184-byte messages.) `pk_R` and `pk_I` are the keys **as authenticated by TLS** on this connection. `E2` and
both keys decide the PAKE's generator, so shares are worth nothing on another connection, and someone in the
middle has two connections with different values. The MACs confirm the same values once more, together with the shares.

### Handshake

- I does not know `pk_R` beforehand: on this path, and on no other, it accepts **any** valid Ed25519 server
  key except its own. Both sides still verify `CertificateVerify`. I **MUST NOT** store or trust that key before
  `mac_R` is verified.
- I dials the addresses as in 2.3, with TCP after 2 s, and goes on with **one** connection only.

### Messages

```mermaid
sequenceDiagram
  participant I as Initiator (client)
  participant R as Responder (server, code window open)
  I->>R: QUIC/TLS, ALPN nibble-pair/1 (each accepts any key but its own)
  Note over I,R: both compute E2
  I->>R: PairRequest{v=2, share = Y_I}
  R->>R: check version, structure, group element
  R->>I: PairShare{share = Y_R}
  I->>I: check the share
  I->>R: PairConfirm{mac = mac_I}
  R->>R: verify mac_I in constant time
  alt mac_I valid
    R->>R: consume the code
    R->>I: PairAccept{mac_R, name_R, kind_R, disc_key_R}
    I->>I: verify mac_R, store peer R (unconfirmed)
    I->>R: PairComplete{name_I, kind_I, disc_key_I}
    R->>R: store peer I, close window
    R--)I: CONNECTION_CLOSE(PAIRED 0x10)
  else wrong
    R->>R: count a failed attempt, consume the code
    R->>I: PairReject{AUTH_FAILED}
    R--)I: CONNECTION_CLOSE(PAIRING_FAILED 0x11)
  end
```

- **I confirms first.** Its MAC is a guess that R can count. If R confirmed first, anyone could connect,
  test one code against R's MAC and leave, and R could not tell that from a lost connection.
- **Names, kinds and discovery keys travel only after the other side has proved the code:** R's in `PairAccept`, I's in
  `PairComplete`. No MAC covers them, as in 2.4: they are inside the TLS channel that the MACs bind. I's request
  tells an impostor nothing but I's public key, which TLS has already shown.

Rules for R:
- The steps are `PairRequest`, `PairConfirm`, `PairComplete`, each within **10 s** of the one before. Any other message at
  a step: `PairReject{BAD_REQUEST}`; after `PairAccept`: close with `PAIRING_FAILED`.
- Checks on `PairRequest`: `v == 2` (`UNSUPPORTED_VERSION`), `share` 32 bytes, and a canonical ristretto255
  encoding that is not the identity (`BAD_REQUEST`). I leaves the other fields empty; R ignores them.
- Checks on `PairConfirm`: `mac` 32 bytes (`BAD_REQUEST`), then `mac == mac_I` in constant time (`AUTH_FAILED`).
- Up to two connections may be between `PairRequest` and `PairConfirm`. The first with a correct MAC wins;
  the others are closed with `PAIRING_FAILED`.
- `PairComplete` needs a `disc_key` of 32 bytes and a valid `name`; otherwise R stores nothing. With `v = 1` its fields are
  empty and ignored.

Rules for I:
- **One typed code is one guess.** I sends at most one `PairConfirm` for it, whatever the number of addresses
  and also after a lost connection, and never starts again by itself. The user types the (new) code again.
- Checks on `PairShare` as for R's on `share`; a share equal to I's own is refused too (`BAD_REQUEST`).
- Checks on `PairAccept` and storing as in 2.4, with `mac_R` from above. I stores the address that answered.
- I takes a `PairReject{UNSUPPORTED_VERSION}` as "the other device is too old, or shows a QR code or link and not
  a code": a device that knows only `v = 1` answers that way too.

### What counts as a failed attempt

**A `PairConfirm` with 32 bytes that are not `mac_I`, and nothing else.**

- Before it, R has sent only `Y_R`, from which nothing about the code can be computed. So leaving earlier, bad shares and lost
  connections are not guesses, and counting them would let anyone close the window with garbage.
- R counts and consumes the code in the same step as the check, **before** it answers. A peer that disconnects
  without waiting has still used up the attempt.
- After a failed attempt R closes every other waiting connection (it was for the old code) and shows a new code
  with a new 120 s. The third failed attempt closes the window and starts the lockout.
- So a stranger gets 3 guesses in 10^8 per window that the user opens, and then has to wait like everyone else.
- The lockout (2.2) is for codes only: a QR code or link can be shown meanwhile. It is kept in memory, across
  windows and while the device is silent, but not over a restart of the app: whoever can restart the app or open windows is
  already the user, and a stored lockout would outlive its cause.

### Methods and versions

A window has one method. R answers a `PairRequest` of another version with `UNSUPPORTED_VERSION`, which consumes
and counts nothing. Any later pairing version gets its own exporter label and its own MAC labels, and one with a secret
that can be guessed needs the limits of 2.2.
