# SR1: security review of the protocol spec v1 draft

| | |
|---|---|
| Checkpoint | SR1, task M0.9 |
| Date | 2026-12-10 |
| Reviewed | `docs/protocol/00`–`10`, `proto/nibble/v1/*.proto`, `testvectors/` + schema, ADR 0001, as of M0.2 |
| Fixes | "docs: resolve SR1 findings in the protocol spec" |
| Reviewer | AI agent (adversarial protocol/crypto review); not an external review |
| Verdict | **Sound core, ready for M1 once the open decisions below are taken.** No critical findings. One high and five medium findings were fixed in the spec; two medium findings need the user's decision. |

## Scope

The SR1 items, each with its own subsection below:

1. Identity binding (§1)
2. Pairing transcript and exporter, including the pairing secret's lifecycle (§2)
3. Discovery privacy (§3)
4. Downgrade (§4)
5. Limits, pre-authentication surface and amplification (§5)
6. Dial rule and deduplication (§6)
7. Android listener and pair-ALPN exposure (§7)

Also covered, as asked for in the task: revocation and unpairing (§8), key changes (§9),
clipboard content leaking into logs, mDNS, errors and the UI (§10), replay of clipboard items
(§11), HLC and clock manipulation by a paired peer (§12), and consistency between prose, `.proto`
and test vectors (§13).

Out of scope: code (SR2), Android key storage in practice and IPC exposure (SR3), and the fixed
decisions of the project. Traffic analysis and compromised operating systems stay out of scope,
as in 09 §9.1.

## Method

- Read every document in full, with the project's notes on the architecture and the risks (R8, R11), the
  threat model (pairing, crypto, sync, hardening) and Android's `NsdManager` and local network protection.
- For each scope item, the reviewer took the adversaries of 09 §9.1 (passive and active LAN
  attacker, someone who glimpsed a QR code or link, a revoked peer, a compromised paired peer) and
  asked: what can they send before and after authentication, what do they learn, and what state
  can they change? Pairing was checked for reflection, replay, unknown-key-share, splicing/MITM,
  online guessing and DoS. Dedup was checked by walking through the parallel-dial races step by step.
- Cross-checked every limit, code and field between the prose, the `.proto` files, the registry
  (08) and the vector format (10).
- Tools: `protoc` 3.21.12 on the schema; Python `jsonschema` 4.26 (Draft 2020-12) on
  `testvectors/device-id.json`; a pure-Python RFC 8032 point decoder with an `[8]A` order test
  for the new `invalid_key` vectors.

Severity: **critical**: breaks authentication or confidentiality for a remote attacker;
**high**: does so under realistic conditions, or exposes clipboard data to a party that is not a peer;
**medium**: DoS of a core flow, privacy leak, or a convergence bug; **low**: hardening, ambiguity
with a plausible insecure reading; **info**: clarification or a note for later.

## Findings

| ID | Severity | Location | Finding | Recommendation | Resolution |
|---|---|---|---|---|---|
| SR1-01 | low | 01 §1.2–1.3, 02 §2.1 | Ed25519 keys were checked only as "valid point encoding". Small-order keys (for which forged signatures can verify under non-strict rules) and non-canonical encodings (two device IDs for one point) were not excluded. The number of certificate entries was not fixed. | Require canonical, large-order keys everywhere a `pk` is accepted, strict signature verification, and exactly one certificate entry. Add negative vectors. | resolved: 01 §1.2–1.3, 02 §2.1; `device-id` vectors `small-order-identity`, `small-order-2`, `non-canonical-y`, `x-zero-sign-bit`, `not-on-curve` (`invalid_key`), 10 §10.3 |
| SR1-02 | low | 03 §3.2 | 0-RTT was disabled, but nothing stopped a server from sending 0.5-RTT data before it had verified the client's certificate. | Forbid server application data before handshake completion. | resolved: 03 §3.2 (row "0-RTT, 0.5-RTT") |
| SR1-03 | medium | 02 §2.2, 07 §7.1, ADR 0001 | **Pairing DoS.** Anyone on the LAN who knows R's address can send garbage `PairRequest`s while a window is open. Each one consumes `s`, rotates the QR/link, and counts as a failure; three close the window and start a lockout that doubles up to 15 min. So a LAN attacker can block pairing and lock the real user out. The attempt limits add no security for a 128-bit `s` (online guessing succeeds with probability about 2⁻¹²⁸ per try); they only matter for the future short-code PAKE. | For `v = 1`: a failed MAC neither consumes `s` nor counts towards lockout; the window ends on expiry, success or cancel; pairing connections are rate-limited per source. Keep the 3-failure limit and lockout for low-entropy methods (M8). Alternatively, keep consuming `s` but drop the lockout escalation. | **open**: needs the user's decision, because the protocol outline says "consume `s` also on failure" and "3 failures, then exponential lockout". Ticket: "Decide pairing failure policy for 128-bit QR/link secrets (SR1-03): (A) failures don't consume `s` or escalate lockout; (B) consume but no lockout; (C) keep as is and accept the LAN DoS. Update 02 §2.2, 07 §7.1, ADR 0001." |
| SR1-04 | high | 02 §2.1, 03 §3.1 | **Pairing could be started from outside.** The spec did not say who may start pairing on the initiator. A `nibble://` handler (likely, given the scheme) or a share/`PROCESS_TEXT` path could start a handshake from a link on a web page or in a message. The URI's addresses were not limited, so such a link could point at an attacker's host on the internet. Pairing with it makes the attacker a peer that receives the clipboard (`clip.text` defaults to `both`). | Pairing starts only from an explicit action in Nibble Link's own UI (scan or paste). URIs from OS handlers at most pre-fill the screen and need confirmation. Dial only local-scope addresses. | resolved: 02 §2.1 ("Starting pairing (initiator)", `a` dial rule), 03 §3.1 (local scope), 09 §9.2 (new row). Whether to register an OS `nibble://` handler at all is an M4 UX choice and no longer a security question. |
| SR1-05 | low | 02 §2.2–2.3 | I dials all URI addresses in parallel, but R accepted only one pair connection and rejected the second. If R and I saw different attempts first, I kept the one R had refused and pairing failed. This happens often with dual-stack addresses. | R accepts 2 pairing connections and checks 1 `PairRequest` at a time; I closes losers immediately and sends `PairRequest` only on the winner. A rejected concurrent request does not consume `s`. | resolved: 02 §2.2 (Concurrency), 02 §2.3, 07 §7.1–7.2 |
| SR1-06 | low | 02 §2.2 | "Closes on expiry of `s` without a new one" let the UI renew `s` forever, so the pair ALPN stayed exposed for as long as a dialog was left open. The outline says the window lasts 120 s. | `s` is not renewed on expiry; a window has at most 3 secrets (each 120 s, new only after a failure); reopening takes a user action. | resolved: 02 §2.2, 07 §7.1 |
| SR1-07 | low | 02 §2.1, 05 §5.7 | A copied pairing link sits in the clipboard, where clipboard managers, history and other sync tools (KDE Connect, cloud clipboards) can store or forward it. The never-sync rule matched only text that *parses* as a URI, so a link inside a sentence would be synced. A phone showing the QR could be screenshotted or recorded. | Mark copied links with the platform's sensitive hint, `FLAG_SECURE` on the Android QR screen, and never sync text that contains `nibble://pair`. | resolved: 02 §2.1, 05 §5.7 |
| SR1-08 | low | 02 §2.1 | The parser accepted unspecified, multicast and broadcast addresses (an attacker-made QR could make I send to them), and the generator had no rule for staying within 512 bytes (8 IPv6 addresses plus a non-ASCII name can exceed it). | Reject such addresses (`bad_address`), skip non-local ones at dial time, and say how the generator shortens. | resolved: 02 §2.1 |
| SR1-09 | info | 02 §2.3–2.4, §2.7 | The transcript is sound. `mac_I`/`mac_R` cover distinct role labels (no reflection), the exporter `E` (unique per connection: both randoms, the (EC)DHE secret, the transcript with ALPN and both certificates, so no splicing or replay), and both TLS-authenticated keys (no unknown-key-share). `s` is the HMAC key and never appears on the wire. Two things were unstated: an empty exporter context equals an absent one in TLS 1.3, and future pairing versions (PAKE) on the same ALPN must not reuse the v1 labels. | State both, and bind a window to one pairing method. | resolved: 02 §2.3 (exporter note), 02 §2.7 (rules for later versions) |
| SR1-10 | low | 02 §2.4, 09 §9.3 | A hijack by someone who saw the QR, or substitution of a link in transit (I pins whatever key the link names), is noticed only if the user compares screens. R shows I's name (chosen by I) and fingerprint, but I does not show *its own* fingerprint for comparison, and nothing tells the user that R must also report success. | I shows its own short fingerprint next to R's. R asks "Is this the device you just used?" with I's fingerprint. I tells the user to check that the other screen says "paired". | **open**: UX trade-off (an extra confirmation step), M4. Ticket: "Pairing confirmation UX (SR1-10): both screens show both short fingerprints; decide whether R needs a confirm click before storing I." Documented in 09 §9.3 item 3. |
| SR1-11 | low | 06 §6.2, 09 §9.2 | The spec claimed that an observer "cannot link two tags of the same device". Source IP/MAC, the SRV port (persisted per install) and the re-registration timing link them on one network, and the port helps to link a device across networks. | Correct the claim and document the limitation. | resolved: 06 §6.2, 09 §9.2, 09 §9.3 item 2 |
| SR1-12 | medium | 09 §9.3, 03 §3.1, 06 §6.1 | **Phones can be tracked across networks.** Every device listens and advertises on every Wi-Fi network it joins. On a café or office network, anyone can find the port via mDNS, start a handshake and receive the device's `pk`, which is a global, permanent identifier. The persisted port makes finding the device easier. A revoked peer can still detect the device's presence this way after the `disc_key` rotation. R11 makes this worse for phones. | Choose one: (A) a keyed SNI "knock" in v1.0 (the server presents its key only for a token derived from `disc_key`, or from `s` on the pair ALPN; a passive observer on the same LAN can replay a seen token within the epoch, so it stops casual probers, not on-path ones); (B) listen and advertise only on networks where a peer has been seen, or that the user marked as trusted; (C) accept and document (status quo). Optionally rotate the port per network. | **open**: needs the user's decision (product behaviour and protocol scope). Ticket: "Decide probe/tracking mitigation (SR1-12): SNI knock in v1.0, per-network listening, or accept; plus port rotation per network yes/no." Documented in 09 §9.3 items 1–2. |
| SR1-13 | low | 06 §6.3–6.4, 03 §3.4 | Anyone can announce a peer's current tag. The spec did not say that spoofed answers must not replace good addresses, did not bound the address list, and reset the reconnect backoff on every "newly discovered" event, so spoofing could turn backoff off. | Discovery only adds candidates (≤ 8, local scope only, all instances of a tag), and resets backoff at most once per 60 s, only for a new address. | resolved: 06 §6.3, 03 §3.4 rule 6 |
| SR1-14 | info | 04 §4.3, 06 §6.5 | `DiscoveryKeyUpdate` is resent at every session start. Read literally, each resend would overwrite the stored "previous key" with the current one and cut the overlap short during a real rotation. There was no rate limit (storage writes). | A repeat of the current key is a no-op; ≤ 1/s processed. | resolved: 04 §4.3, 06 §6.5, 07 §7.1 |
| SR1-15 | info | 06 §6.1, 09 §9.3 | Where the platform picks the mDNS host name (Android `NsdManager`, Avahi), it may carry the user's name or a stable ID that links tags. How Android does this is unverified. | Record the host names `NsdManager` uses (per boot, per registration, or stable) in S7, and Avahi's in S6. | **open (partly answered)**: S6/S7 measured it (ADR 0005, 0008; 09 §9.3 item 2 updated): `NsdManager` on API 37 uses a stable `Android_XXXXXXXX.local` host that links tags; Avahi announces the system host name; `mdns-sd` with a `<tag>.local.` host does not link. Still open: API 30–36 and real phones (host name stability across reboots), feeds into SR1-12. |
| SR1-16 | low | 08 §8.1, 03 §3.2 | **Downgrade.** "Offer the newest ALPN, fall back after `no_application_protocol`" uses an unauthenticated alert as the fallback trigger, so an active attacker could force `nibble/2` peers onto `nibble/1`. (The protocol outline actually says both are offered during a migration.) | Offer all session ALPNs in one ClientHello, let the server pick the newest, never fall back; never mix session and pairing ALPNs. | resolved: 03 §3.2 (ALPN row), 08 §8.1, 09 §9.2 |
| SR1-17 | medium | 07 §7.1, §7.3 | **Pre-auth slot exhaustion.** There was no handshake deadline, so a client that passes Retry and then stalls holds a slot until the 300 s idle timeout. With ≤ 2 slots on Android, two stalled handshakes block all inbound connections. The per-IP bucket is useless against IPv6 (a host can use its whole /64). "≤ 8 connections including handshakes" let a flood block the device's own dials. | 10 s handshake deadline; ≤ 2 in flight per source; key IPv6 by /64; separate budgets for inbound handshakes, sessions and outgoing dials. | resolved: 07 §7.1 (Pre-auth, Connections), 07 §7.3, 03 §3.2 |
| SR1-18 | medium | 03 §3.2, 07 §7.1 | **Credit before authentication.** The transport parameters (4 bidi, 16 uni, 8 MiB connection window) are fixed before the peer is known, and the pair ALPN accepts any key, so an unpaired client got up to 8 MiB of buffering and 16 uni streams on a phone. The threat model asks for small windows until authentication. | Handshake values bidi 1 / uni 0 / connection 128 KiB, raised with `MAX_STREAMS`/`MAX_DATA` after both `Hello`s, never on `nibble-pair/1`. | resolved: 03 §3.2, 03 §3.5, 07 §7.1, ADR 0001 |
| SR1-19 | medium | 03 §3.1, 07 §7.3 | **Internet exposure.** "Local network only" was not enforced. The endpoint listens on `[::]` and dials whatever address it is given. Many Linux desktops (Debian has no default firewall) have global IPv6, and phones may have global addresses on cellular, so the pre-auth surface and the `pk` were reachable from the internet. Pairing URIs and spoofed mDNS could also make devices dial internet hosts. | Define *local scope* (private and link-local ranges, ULA, on-link prefixes, loopback); silently drop inbound connections from other sources; never dial outside it. | resolved: 03 §3.1, 07 §7.3, 06 §6.3, 02 §2.1 |
| SR1-20 | low | 04 §4.4, `clip.proto` | "`transfer_id` not used before on this connection" needs unbounded state at the origin. Nothing stopped a peer from pulling the same 1 MiB item over and over (bandwidth and battery on a phone). | `transfer_id` strictly increasing; each `(id, mime)` served ≤ 3 times per session. | resolved: 04 §4.4, 07 §7.1, `clip.proto` comment (no wire change) |
| SR1-21 | info | 03 §3.1 | The local-scope rule (SR1-19) blocks sync over VPN or overlay networks (WireGuard, Tailscale `100.64/10`), which some PC↔PC users may want. Internet paths are out of scope for v1.0 (00), so the default is right. | Decide whether users may add trusted prefixes in settings (PC only; Android binds to Wi-Fi anyway). | **open**: user decision. Ticket: "Allow user-configured extra local-scope prefixes for VPN/overlay networks? (SR1-21)" |
| SR1-22 | low | 04 §4.1, §4.3, 07 §7.6 | Unknown messages are answered with `Error` with no rate limit, and received `Error.detail`/close reasons were logged without sanitising, so a peer could flood logs or inject fake log lines. | ≤ 10 `Error`s/s sent; received ones logged ≤ 1/s per peer, with non-printable bytes escaped. | resolved: 04 §4.1, 04 §4.3, 07 §7.1, 07 §7.6 |
| SR1-23 | info | 03 §3.1, R11 | "Bound to the current Wi-Fi network" on Android sets routing for outgoing traffic. Whether a wildcard-bound socket also receives inbound packets on cellular or VPN interfaces is unverified. The local-scope filter (SR1-19) limits the damage either way. | Check in S7 (inbound on cellular with a global IPv6, with a VPN up); bind to the Wi-Fi addresses if needed. | **open (answered, fix needed)**: S7 (ADR 0008) showed that a wildcard socket bound with `android_setsocknetwork(Wi-Fi)` still accepts datagrams that arrive on another interface (network binding only steers outgoing traffic); binding the Wi-Fi address rejects them. Ticket for M1/M3.5: the Android endpoint must bind the Wi-Fi address (rebinding on change) or drop datagrams whose destination is not a Wi-Fi address (quinn-udp `dst_ip`); add that rule to 03 §3.1. |
| SR1-24 | medium | 03 §3.4, ADR 0001 | **Dedup could close both connections.** For two connections from the same dialer, "keep the newer" was judged by each side's own handshake completion order. With parallel dial attempts (rule 3), the dialer keeps the attempt that finished first on its side, while the listener can see a different one finish last and close the dialer's chosen one. Then both are closed and reconnecting can repeat the race. | Make the dialer decide: it sends `Hello` on exactly one attempt and closes the rest. A connection is *ready* once the dialer's `Hello` is sent or received, and dedup compares ready connections (lo-dialed wins; same dialer: later-ready wins). | resolved: 03 §3.4 rules 4–5, 03 §3.5, ADR 0001 (Dedup row) |
| SR1-25 | low | 02 §2.5, 07 §7.2 | Sending `Unpair` and closing with `UNPAIRED` right away can drop the unacknowledged `Unpair` (QUIC discards unsent stream data on close). The receiver did not treat the `UNPAIRED` close itself as an unpair, so P kept a stale pin and kept retrying. Other connections or handshakes with P in flight were not mentioned. | Wait for the QUIC ack (≤ 1 s) before closing; treat an authenticated `UNPAIRED` close on an established session as `Unpair`; close everything authenticated as P. | resolved: 02 §2.5, 07 §7.2 |
| SR1-26 | info | 01 §1.1, 02 §2.6 | Key changes are handled safely: no TOFU, a mismatch never changes trust, and rotation is reserved. But a reinstall (or a lost Android Keystore wrapping key) leaves stale pins on every peer, with no hint in the UI, and the user may not notice the old entry. | When a new pairing's name and kind match an existing peer that has not connected recently, the UI offers to remove the old entry. Never merge them automatically. | **open**: UX ticket, M4/M3. "Offer removal of stale entries after re-pairing a reinstalled device (SR1-26)." |
| SR1-27 | medium | 00 rule 5, 05 §5.2, 07 §7.6 | **Logs could reveal short secrets.** Logs were to carry content hashes truncated to 8 bytes. The hash is unkeyed BLAKE3 with a public prefix, so anyone holding a log (bug reports, `logcat` with READ_LOGS on another app) can recover short or guessable clips such as OTPs, PINs and common passwords by trying candidates; 64 bits is plenty to confirm a guess. | Never log content hashes; identify items by `ClipItemId`. If content correlation is needed, use an HMAC with a per-process random key. | resolved: 00 rule 5, 05 §5.2, 07 §7.6. |
| SR1-28 | low | 05 §5.8, 08 §8.2 | An origin whose user opted in to *sending* sensitive items offered them (often with inline data) to peers whose users had not opted in to *receiving* them, so the password reached a process that would then discard it. `ttl_seconds = 0` on a sensitive item meant it was never cleared. | Receivers advertise `clip.text` param `sensitive=1` when they accept sensitive items from that peer, and origins offer them only then. Receivers cap a sensitive item's TTL at their own (default 30 s). | resolved: 05 §5.5 check 7, 05 §5.8, 08 §8.2 (wire-compatible: a new capability param, ignored by older peers) |
| SR1-29 | low | 05, 09 §9.3 | The spec says nothing about notifications or toasts that show received or sent clipboard content. On Android these can appear on the lock screen. | By default, notifications never show content (Android `VISIBILITY_PRIVATE` with a public version that has no content); showing content is an opt-in. | **open**: UX/product decision, M3/M4. Ticket: "Notification content policy for synced items (SR1-29)." |
| SR1-30 | info | 05 §5.9 | The Linux marker `application/x-nibble-origin` = `<origin>.<counter>` shows the origin's device ID to every local app that reads the clipboard. Such apps are already out of scope (09 §9.1), and the value helps diagnostics. | Consider a constant marker value, and carrying the ID only in logs. | **open**: low-priority M2 ticket. "Decide marker MIME content (SR1-30)." |
| SR1-31 | low | 04 §4.4, 05 §5.5 | Checks 8, 11 and 12 used `reps[0]`, while v1.0 receivers use only the `text/plain;charset=utf-8` rep. A multi-rep offer would check the size of a rep that is never used. The 04 table also listed `TOO_LARGE` under structural validation, while 05 decides it at check 8. | Define the *selected rep*; v1.0 senders send exactly one rep; size is not a structural error. | resolved: 04 §4.4, 05 §5.5 |
| SR1-32 | info | protocol outline | The outline of the protocol that was written before the spec no longer matched it in places: the logging rule (SR1-27), the pre-auth and pairing rows (SR1-05/06/17/18), `Limits` without `max_offer_burst`, and the shorter `AckStatus` list. The spec is normative (00). | Let the outline point to 07 instead of repeating values. | no change to the spec; the outline is not part of this repository |
| SR1-33 | low | 05 §5.3–5.5, 09 §9.3 | **Clock skew can block items.** One peer with a fast clock (or a compromised one) can push `hlc` up to 10 min ahead. Peers connected to it observe that value and stay consistent, but with direct-only sync a device that is *not* connected to it never observes it. That device's items are then `STALE` at the receiver for up to 10 min, including explicit manual pushes, and they fail silently. | Choose one: (A) shrink the drift bound (e.g. 60 s; NTP keeps honest clocks within seconds); (B) when `hlc.ms` is ahead of the receiver's wall clock, order by `min(hlc.ms, receive time)`; (C) `ClipSource.MANUAL` items skip the `STALE` check; (D) keep as is and show "peer clock is ahead" prominently. | **open**: trade-off affecting sync behaviour. Ticket: "Decide HLC skew handling (SR1-33)." Documented in 09 §9.3 item 5. |

## 1. Identity binding

- Device ID = `SHA-256(pk)[0..16]` over the raw 32-byte key, always derived from the TLS-authenticated
  key; trust decisions use the full pinned `pk`. 128 bits is enough: an attacker needs a second
  preimage for one specific peer.
- Every place an ID is compared was checked: the `nibble/1` server verifier (pin set, ≠ own key),
  the client verifier (exactly the intended peer, so a cached address answering with another
  peer's key fails), `ClipItemId.origin` against the sender (05 §5.5 check 3, which also rejects
  the receiver's own items reflected back), the dial-rule order and dedup (TLS IDs only), and the
  pairing MAC inputs (TLS keys, not URI or message fields; I's `pk_R` equals the pinned URI key).
  No message field is ever used to find out who the peer is.
- Self-connections: pairing rejects its own `pk` (URI parser and R's verifier), and `nibble/1`
  rejects its own key, so dialing one's own address fails.
- Findings: SR1-01 (key validation), SR1-02 (0.5-RTT).

## 2. Pairing transcript, exporter and secret

**What is MACed.** `HMAC-SHA256(s, role || E || pk_R || pk_I)` with distinct one-byte roles. `E`
is a 32-byte exporter with a pairing-specific label, computed after the full mutual-RPK handshake.
- *Both identities:* yes, as authenticated by TLS. *Roles:* yes, so `mac_R` can never pass as
  `mac_I` (no reflection). *ALPN, nonces, key exchange:* indirectly, through `E` (it depends on the
  handshake transcript and both randoms), so a MAC from one connection is useless on any other.
  That rules out replay and splicing two sessions. *Exporter label/context:* label
  `EXPORTER-nibble-pair-v1`, empty context, now stated to equal "no context" in TLS 1.3 (SR1-09).
- *Unknown-key-share / MITM:* I pins `pk_R` from the out-of-band channel, so a MITM cannot be
  the server to I. R learns `pk_I` from TLS with proof of possession, and `mac_I` binds it to
  someone who knows `s`. A relay that knows neither secret key cannot produce a consistent pair of
  MACs. Fields not covered by the MAC (`name`, `kind`, `disc_key`) travel inside the TLS channel
  between the two authenticated endpoints, which is sufficient.
- *Information before `mac_I`:* R sends only its certificate (already in the URI) and
  coarse `PairReject` reasons. The order of checks (version, lengths, constant-time MAC) is fine.
- *Offline guessing:* not possible; `s` never leaves the HMAC key slot, and the transcript is
  encrypted.

**Secret lifecycle.** `s` is 128-bit, single use, valid for 120 s, with one window per device. Online
guessing is pointless at this entropy, which is why the attempt limits are a DoS lever rather than
a protection (SR1-03, open). Window renewal (SR1-06) and the parallel-attempt race (SR1-05) were
fixed. How pairing may be started, and where I may dial, was the most serious gap (SR1-04, high,
fixed). Link and QR hygiene: SR1-07, SR1-08. Exposure of the QR or link to someone faster
remains a documented limitation (09 §9.3 item 3); better confirmation UX is open (SR1-10).

**`nibble://pair` links (PC↔PC).** Same protocol and the same properties as the QR, plus the risk
that the link is replaced in transit (documented, SR1-10) and clipboard exposure (SR1-07).

## 3. Discovery privacy

- Tags are 80-bit truncated HMACs over `"nibble disc v1" || be64(epoch)`, domain-separated and
  keyed per device. Collisions and forgeries are negligible at ≤ 5 peers. The ±1-epoch window
  (45 min) is reasonable. The rotation transition (new key from `epoch + 1`, overlap until
  `epoch_start + 1`) works; the resend semantics were clarified (SR1-14).
- A passive observer learns: the app is installed (`_nibble._udp`), IP/MAC, the persisted port,
  when devices come and go, and which pairs talk to each other (traffic). The claim that tags
  are unlinkable was overstated (SR1-11, fixed in the text). An active prober learns the `pk` and
  can track the device across networks (SR1-12, open, medium).
- TXT holds only `v=1`. The SRV host is `<tag>.local.` where we control it; platform-chosen
  host names are unverified (SR1-15).
- Spoofed announcements are harmless for trust (the pin decides) but needed rules on how their
  addresses are used (SR1-13).

## 4. Downgrade

- TLS: one fixed profile (TLS 1.3 only, Ed25519 only, two groups), and HelloRetryRequest and the
  group choice are covered by the transcript signature, so there is no downgrade. No finding.
- QUIC: version 1 only, so unauthenticated Version Negotiation packets do nothing. No finding.
- ALPN / major version: the fallback-after-alert rule was a downgrade path (SR1-16, fixed).
- Minor version and capabilities: negotiated inside the channel, and the effective minor is the
  smaller of the two. Only a peer itself can lower them, which is its right. No finding.
- Pairing version `v`: inside the channel; windows are now bound to one method, and later versions
  get their own labels (SR1-09).

## 5. Limits, pre-auth surface and amplification

- Frame caps are checked on the varint before allocation (64 KiB control, 4 KiB pairing,
  64 B stream header), with minimal varints required. Field bounds in 04 are complete for every
  message. The URI parser is strict and length-capped. No finding there.
- Pre-auth: Retry under load, per-source buckets and in-flight caps were present. Fixed: handshake
  deadline and slot budgets (SR1-17), credit before authentication (SR1-18), internet exposure
  (SR1-19).
- Amplification: QUIC's 3× anti-amplification limit and Retry protect third parties. Pairing URIs
  and mDNS can make a device send Initials to up to 8 addresses, now local-scope only
  (SR1-08, SR1-13, SR1-19). No reflection exists at the application level: nothing is sent before
  authentication, and `Error` is never answered with `Error` (rate-capped, SR1-22).
- Post-auth (compromised peer): offer token bucket, ping/cap/name rate limits, 4 outstanding pulls,
  stream caps. Added: repeated-pull and `transfer_id` state bounds (SR1-20), `DiscoveryKeyUpdate`
  rate (SR1-14).
- R8 (quinn-proto DoS advisories) remains a process measure (cargo-deny in CI, prompt updates).
  The smaller pre-auth credit (SR1-18) reduces what an unauthenticated peer can reach.

## 6. Dial rule and deduplication

- Both sides dialing: lo dials at once, hi only after the grace period, and dedup keeps the
  lo-dialed connection. This is deterministic, because each side knows its role per connection.
- Same-dialer races could close both connections (SR1-24, fixed by tying readiness to the dialer's
  single `Hello`).
- ID-based manipulation: IDs come from keys. A peer that grinds a low ID only gets to be the dialer.
  A third party cannot complete a `nibble/1` handshake, so it can neither create a competing
  connection nor make a peer drop a good one. Spoofed discovery could reset backoff (SR1-13, fixed).
- Duplicate-connection DoS by a paired peer is bounded by one session per peer, the 10 s handshake
  deadline and the `Hello` timeout. A paired peer can always waste some of its peer's resources; that is
  accepted under the compromised-peer limitation (09 §9.3 item 5).

## 7. Android listener and pair-ALPN exposure

- The pair ALPN is offered only while the "Show pairing code" screen is in the foreground, and a
  window can no longer be kept open indefinitely (SR1-06). Concurrency is bounded (SR1-05).
- Pre-auth limits on phones (≤ 2 in flight) needed the handshake deadline to mean anything
  (SR1-17); credit before authentication was reduced (SR1-18); non-local sources are dropped (SR1-19).
- Wi-Fi-only binding for inbound packets is unverified (SR1-23, S7).
- Tracking via active probing on foreign Wi-Fi networks is the main remaining exposure (SR1-12, open).
- `ACCESS_LOCAL_NETWORK` is required (fixed decision); nothing in the review conflicts with it.

## 8. Revocation and unpairing

- Removal deletes the pin first, so the next handshake fails. No resumption means no ticket outlives
  a pin. The remover rotates `disc_key`. Only an authenticated `Unpair` or a user action changes trust;
  TLS failures and discovery never do (this is the KDE Connect CVE-2025-32899 class).
- The `Unpair` message could be lost on close (SR1-25, fixed).
- A peer removed while offline learns nothing and keeps retrying with backoff (documented, 09 §9.3
  item 6). A revoked peer can still detect presence by probing (SR1-12).

## 9. Key-change handling

- v1.0 has no key rotation. A changed key at a known address simply fails verification, with no
  prompt and no trust-on-first-use. This is correct.
- Reinstalls leave stale pins (SR1-26, open UX).

## 10. Clipboard content in logs, mDNS, errors and UI

- mDNS carries no content. `Error.detail` and close reasons are ASCII and never carry content
  (sender rule). Pairing URIs are never logged, synced or put in notifications.
- Content hashes in logs were a real leak for short secrets (SR1-27, fixed). Peer text in logs is
  now sanitised and rate-limited (SR1-22).
- Sensitive items no longer reach peers that would reject them (SR1-28).
- Open: notification content (SR1-29), the Linux marker MIME (SR1-30).

## 11. Replay of clip items

No finding. Inside a connection, QUIC/TLS stops replay. 0-RTT and resumption are disabled. Across
sessions, only the origin can offer an item (check 3). Its re-offers are caught by the seen-set
(`DUPLICATE`), and beyond the 256-entry LRU by LWW (`STALE`). Re-offering the latest item on
reconnect is intended (offline queue, ≤ 10 min, never sensitive). A peer that floods the seen-set
can only make its *own* old items look new, which LWW still rejects.

## 12. HLC and clock manipulation

- The 10-minute drift bound caps how far ahead a peer can push the clock. `L` cannot run away, since
  each receiver checks against its own wall clock. The logical-counter overflow rule is safe.
- Direct-only sync turns a fast clock into silent `STALE` rejections for devices that never
  observed it (SR1-33, open).

## 13. Consistency of prose, `.proto` and vectors

- `.proto` matches 04 and 08: field numbers, oneof ranges, enum values and reserved `hops`.
  `protoc` passes. The only proto edit is a comment (`transfer_id`), so the wire is unchanged and
  nothing was renumbered.
- Registry (08) vs. uses: all ALPNs, labels, close codes and reset codes match 02/03/07. The new
  `clip.text` param `sensitive` is defined in 08 §8.2.
- Vectors: `device-id.json` validates against the schema (Draft 2020-12). The new negative vectors use
  the new `invalid_key` kind, now listed in 10 §10.3. The other areas arrive in M1; the
  `pairing-mac` input list (`s`, `exporter`, `pk_r`, `pk_i`) still matches 02 §2.4, which is unchanged.
- Fixed inconsistencies: SR1-31 (selected rep, `TOO_LARGE` placement), 07 vs 02 on pairing
  concurrency (SR1-05). Outline drift: SR1-32.

## Open questions for the user

1. **SR1-03 pairing failure policy:** for 128-bit QR/link secrets, should a failed MAC still consume `s`
   and count towards the 3-failure lockout (as the protocol outline says), even though this hands a LAN attacker a
   pairing DoS? Recommended: no (option A), and keep the limits for the M8 short-code PAKE.
2. **SR1-12 tracking by active probing:** adopt the SNI knock in v1.0, restrict listening and
   advertising to known networks, or accept and document? Also, rotate the port per network?
3. **SR1-33 HLC skew:** smaller drift bound, receive-time ordering for items ahead of the local clock,
   a manual-push bypass, or keep as is?
4. **SR1-10 pairing confirmation:** add a confirm step on R and show both fingerprints on both screens?
5. **SR1-21 VPN/overlay prefixes:** allow user-configured extra local-scope prefixes on PCs?
6. **SR1-29 notification content:** hide clipboard content in notifications by default?

## For the next review

- For SR2 (code review, end of M1): verify the verifiers' key validation (SR1-01), 0.5-RTT
  suppression (SR1-02), handshake limits and raising (SR1-18), the handshake deadline (SR1-17),
  source filtering (SR1-19), dedup readiness (SR1-24) and the logging rules (SR1-22, SR1-27), and add
  fuzz targets for the URI parser covering the new address and substring rules.
