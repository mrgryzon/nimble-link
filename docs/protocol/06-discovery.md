# 06. Discovery

Discovery only answers "where might peer X be right now?". A result never changes state; it
only gives the dial logic (03 §3.4) an address to try. The connection itself proves who is there.

## 6.1 Service

- DNS-SD service type: `_nibble._udp.local.` (RFC 6762 / 6763).
- **Every device advertises and browses**, phones included, while its endpoint is listening. A silent device
  (03 §3.4a) advertises nothing; with "where a paired device is found" it still browses.
- SRV: the endpoint's current port (03 §3.1), which is the UDP and the TCP port (03 §3.9); there is no
  separate `_tcp` service. TXT: exactly one string, `v=1`. Nothing else is
  published: no name, model, device ID or key.
- SRV target host: implementations that control it (Linux `mdns-sd`, and the Avahi D-Bus backend
  through `AddService` with a host plus `AddAddress`) **MUST** use `<tag>.local.` (6.2), with
  A/AAAA records for the listening addresses, and not the system host name. Where the platform
  picks the host name (Android `NsdManager`), it is used as is; 09 §9.3 lists the consequence.
- A second service type exists only while an 8-digit pairing code is shown: 6.7.

## 6.2 Rotating instance names

```
epoch = floor(unix_seconds / 900)                         (15-minute epochs)
tag   = base32_lower( HMAC-SHA256(disc_key, "nibble disc v1" || be64(epoch))[0..10] )
```

- `disc_key` is the advertiser's own 32-byte discovery key (01 §1.5). `tag` is 16 characters
  (80 bits). The DNS-SD instance name is `tag`.
- The advertiser re-registers with the new tag at each epoch boundary. It **MAY** delay the
  change by up to 30 s at random. Android also re-registers on every Wi-Fi network change.
- The tags alone do not let an observer who does not know `disc_key` link two of them to the
  same device; peers can. The rest of the announcement does: the source IP and MAC address, the
  SRV port (persisted per install, 03 §3.1, so it is the same on every network) and the timing of
  the re-registration at the epoch boundary. So in practice an observer on the same network links
  consecutive tags, and the port helps to link the device across networks. Rotation still keeps
  the instance name from being a long-term identifier on its own, and keeps names and keys out of
  the announcement (09 §9.3).

## 6.3 Browsing and matching

- For each peer and each `disc_key` it holds for that peer (6.5), the browser computes the tags for
  epochs `e − 1`, `e` and `e + 1` (`e` = its current epoch) and keeps them in a lookup table,
  refreshed at each epoch boundary.
- Instance names are matched on their first 16 characters, case-insensitively, so names
  renamed by mDNS conflict resolution (`<tag> (2)`) still match. Names that match no peer are
  ignored.
- On a match, the browser resolves SRV and A/AAAA and passes the addresses to the dial logic for
  that peer. `v` values other than `1` in TXT are ignored (not an error).
- Anyone on the LAN can announce a peer's current tag (it is visible), so discovery results are
  untrusted hints: addresses that are not local scope (03 §3.1) are dropped; discovery adds
  candidates and never removes or replaces cached ones; at most 8 discovered addresses are kept per
  peer (newest first); and if a tag resolves to several instances, the addresses of all of them are
  candidates. A wrong address only costs a failed handshake (03 §3.3).
- Browsing policy (local): PCs browse continuously. Phones browse only while some peer has no session,
  and then only while the screen is on or for 2 minutes after a network change or the end of a session
  (a phone that sleeps is found by the PCs). `NsdManager` on Android 14+ uses
  `registerServiceInfoCallback`, older versions resolve one service at a time with retries and hold a
  `MulticastLock` only while browsing.

## 6.4 Address sources

Tried in parallel by the dial logic, most recently successful first:

| Source | Notes |
|---|---|
| mDNS (6.3) | Current. |
| Address cache | Up to 8 addresses per peer (all sources together, 6.3) with last-success timestamps, persisted. A full cache never drops a successful address for a discovered one. Updated after every session: the dialer stores the address it dialed, the listener the connection's remote address (valid, because devices dial from their listening socket). |
| Pairing URI | The `a` addresses, stored at pairing (initiator) or the pairing connection's source address (responder). |
| Manual | `host:port` entered by the user for a peer. Host names are resolved locally. |

A cached or manual address that answers with another key just fails the handshake (03 §3.3).

## 6.5 Key changes

- A device rotates its `disc_key` when it removes a peer (02 §2.5). It then advertises with the new
  key from epoch `epoch_start` = current epoch + 1, so connected peers learn the key before it is used.
- It sends `DiscoveryKeyUpdate{disc_key, epoch_start}` to every peer it has a session with, and to
  every peer at the start of each later session (04 §4.3), so peers that were offline catch up.
- A receiver keeps the peer's previous key next to the new one and matches tags of both until
  epoch `epoch_start + 1` has passed; then it drops the previous key. An update that repeats the
  current key (the one sent at every session start) changes nothing (04 §4.3).
- A peer that missed an update cannot recognise the advertiser via mDNS until the next session.
  The address cache bridges the gap.

## 6.6 Platform notes (informative)

- **Linux:** `mdns-sd` by default; an Avahi D-Bus backend behind the same trait when `mdns-sd`
  cannot bind 5353 (Avahi with `disallow-other-stacks=yes`, ADR 0005, ADR 0011 #58–60).
- **Android:** `NsdManager` (`registerService`), run by the foreground service; the system mDNS responder answers for it. Re-register on Wi-Fi
  network or address changes and at each epoch; treat `onRegistrationFailed` as retryable with
  backoff. Whether the responder keeps answering in deep Doze is unverified (ADR 0008); peers also use
  cached addresses.

## 6.7 Finding a device that shows a code

A device that shows an 8-digit code (02 §2.7) also announces `_nibble-pair._udp.local.`, so that the user of
the other one can pick it from a list instead of typing an address.

| Part | Content |
|---|---|
| Instance name | 16 characters like a tag (6.2), but **random and new for each window**. The rotating tag **MUST NOT** be used: next to a name it would tell a stranger whose `_nibble._udp` announcement that is |
| TXT `v` | `2`, the `PairRequest.v` to use. Entries with another value are ignored |
| TXT `n` | The display name, at most 64 bytes of UTF-8 |
| TXT `k` | The device kind: `phone`, `tablet`, `desktop` or `laptop` |
| SRV, A/AAAA | The endpoint's port; host `<instance>.local.`, as in 6.1 |

- **Announced only while a code window is open**, and withdrawn when it closes, whatever the reason. A window with
  a QR code or link is not announced.
- **Browsed only while the user looks at the list** or waits for it (`nibbled` stops by itself after 5 minutes).
- A silent device (03 §3.4a) may do both while its user is pairing. Browsing alone opens no port.
- **What is found is untrusted.** Names can be copied and entries invented. Receivers cut names to 64 bytes and remove
  control, bidi and invisible characters, ignore a `k` that is not 1–16 lower-case letters, drop addresses that are not local scope
  (03 §3.1), and keep at most 8 addresses per entry and 32 entries. An entry never changes state and never starts a
  connection: the user picks one and types the code, and the code decides who is there.
- `mdns-sd` and Avahi do this on Linux. On Android it is the app's part, like 6.1.
