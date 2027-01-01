# 09. Security considerations

This section states what the protocol is meant to guarantee, how, and what it does not
guarantee. It is the input for review SR1.

## 9.1 Assets and adversaries

Assets: clipboard contents (passwords, OTPs, personal data), identity keys, the peer list and
discovery keys, and metadata (which devices belong together, when the user is home).

Adversaries considered: a passive LAN observer; an active attacker on the LAN (MITM, prober,
flooder); an attacker who briefly sees a pairing QR code or link; a formerly paired (revoked)
device; a paired but compromised device.

Out of scope: a compromised OS or an app with root or accessibility access on a device,
physical attacks on hardware keystores, traffic analysis (sizes and timing).

## 9.2 Intended properties and how they are met

| Property | Mechanism |
|---|---|
| Confidentiality and integrity of all application data | QUIC v1 / TLS 1.3 AEAD with (EC)DHE, hybrid PQ key exchange preferred (03 §3.2). |
| Mutual authentication of paired peers | Both raw public keys are pinned and checked inside the handshake (03 §3.3). No CA, no TOFU. |
| Identity cannot be claimed | Device IDs come only from the TLS key (01 §1.3); `ClipItemId.origin` must equal the sender's ID (05 §5.5). Prevents the KDE Connect CVE-2025-66270 class. |
| Unpaired devices get no application bytes | Unknown keys fail the handshake on `nibble/1`. On `nibble-pair/1`, which exists only while a window is open, the responder sends nothing before `mac_I` verifies (02 §2.4), with an 8-digit code only its PAKE share (02 §2.7). |
| Pairing resists MITM | `pk_R` comes out of band (QR/link) and is pinned by I; both MACs need `s` and are bound to the TLS exporter and both keys, so a relay cannot splice two sessions. |
| Pairing with a code resists MITM and offline guessing | A PAKE (CPace) with the TLS exporter and both TLS keys in its generator, then confirmation MACs over all of it. Someone in the middle has to guess the code, one guess per connection. The initiator confirms first, so every guess against the responder is seen and counted: 3 per window, then a growing lockout. Recorded traffic gives nothing to test guesses against (02 §2.7, ADR 0015). |
| Pairing secret is hard to abuse | 128-bit, single use (consumed by the request that passes the MAC check), 120 s, one window, pairing connections rate-limited per source; failures do not close the window, so a LAN attacker cannot block pairing with garbage requests (02 §2.2, SR1-03). Low-entropy methods add the three-failure limit and the lockout. |
| No replay | No 0-RTT, no resumption; clipboard messages are idempotent by `ClipItemId` (seen-set). |
| No downgrade | One ALPN per major version, all supported ones offered in one `ClientHello` and no fallback after an (unauthenticated) alert (08 §8.1); versions and features negotiated inside the channel; fixed TLS profile; TLS 1.3 transcript signatures protect the key exchange and ALPN choice. |
| Revocation is immediate | A removed key fails the next handshake; existing sessions are closed; the remover rotates its `disc_key` (02 §2.5). Resumption is disabled so no ticket outlives a pin. |
| Discovery names do not identify devices | Rotating keyed instance names, `v=1`-only TXT, tag-based SRV host where possible (06). Addresses and the port still link announcements (9.3 item 2). |
| No forwarding | Origin-only offers and foreign-origin rejection (05 §5.7); an item reaches only peers connected directly to its origin. |
| Sensitive items stay local by default | Platform hints (05 §5.8); opt-in on both sides; TTL clear; never queued. |
| Bounded resources | Frame caps before allocation, small stream/flow credit until a session is established, local-scope sources only, pre-auth limits with Retry and a 10 s handshake deadline, per-peer rate limits (03 §3.1–3.2, 07). |
| Pairing starts only on purpose | Responder: an explicit user action opens the window. Initiator: only scan or paste in Nibble Link's own UI; URIs from OS handlers need confirmation; only local-scope addresses are dialed (02 §2.1). |

## 9.3 Known limitations

1. **Active probers see the public key.** A TLS 1.3 server sends its certificate before it can
   check the client's. An unpaired client that completes the server's part of the handshake
   learns the device's `pk`, a stable identifier across networks. Because phones by default listen and
   advertise on every Wi-Fi network they join (cafés, offices, hotels), anyone there can find the
   port via mDNS and collect the phone's `pk`, and recognise it on other networks later. A revoked
   peer, which knows the `pk`, can still detect the device's presence this way after the
   `disc_key` rotation. A client, in contrast, does not reveal its key to a server that fails
   verification (TLS 1.3 sends the client `Certificate` only after checking the server's).
   Mitigation idea (reserved, not in v1.0): a keyed SNI token so the server reveals its key only
   to clients that know `disc_key`; it is not adopted. Instead the user can limit
   where a device takes part (03 §3.4a, ADR 0010 #5); the default is every network.
2. **Metadata on the LAN.** IP and MAC addresses, the service type `_nibble._udp` (reveals that
   the app is installed) and traffic patterns are visible. The SRV port is persisted per install,
   so together with the addresses and the timing of epoch re-registrations it links consecutive
   tags on one network and helps to link a device across networks (06 §6.2). Where the platform
   chooses the mDNS host name, it links tags: as measured for ADR 0005 and 0008,
   Android `NsdManager` (API 37 emulator) uses a stable `Android_XXXXXXXX.local` host (no user or
   model name, stable across rotations, network changes and app restarts), and Avahi announces
   the system host name, which can contain the user's name. `mdns-sd` with a per-tag SRV host
   (`<tag>.local.`) does not; the Avahi D-Bus backend also puts `<tag>.local.` in our SRV and
   A/AAAA records, but the Avahi daemon still announces the system host name with the same
   addresses, so an observer can link the tag to it by address. On API 30–32 `NsdManager` cannot restrict a registration to the
   Wi-Fi network (that needs API 34 or T extension 3), so it is advertised on all interfaces. Whether a device is in the middle of a pairing is visible too (the pair ALPN is accepted
   only while a window is open).
3. **Pairing link exposure.** Anyone who reads a valid QR code or link within 120 s can pair
   instead of the intended device, if they are faster. Single use limits it to one device, and
   both UIs show the paired device's name and fingerprint so the user notices. PC↔PC links must be
   moved over a trusted channel (02 §2.1): someone who can replace the link in transit can make I
   pair with them instead (I pins whatever key the link names), and the only sign is that R never
   reports success. Better confirmation UX is open (SR1-10).
4. **Lost `PairComplete`.** I may store R while R never stores I. Effect: I's dials fail at TLS;
   no trust is granted to anyone the user did not pair with (02 §2.4).
5. **Compromised peer.** A paired device can send any clipboard text the receiver's policy
   accepts (up to the limits), can learn when the user copies, and can hold a far-future HLC up to
   the 60 s drift bound. With direct-only sync, that also makes items from peers that are not
   connected to it (and so never observed its HLC) `STALE` at the receiver for up to 60 seconds;
   an honest peer with a fast clock has the same effect. Offers beyond the bound are reported as
   "peer clock is ahead" (05 §5.3; SR1-33, ADR 0010). Per-peer direction grants limit it. What it
   can do with files is item 12; input (later) is off by default.
6. **Offline revocation.** A device removed while offline learns nothing; it keeps failing to
   connect (with backoff) until its user removes the stale peer.
7. **Clipboard contents on the device.** After a sync, the data sits in the receiver's clipboard
   and is exposed to whatever that platform lets apps read. The receiver flags of 05 §5.9 reduce
   (but do not remove) exposure to clipboard managers and other sync tools.

8. **Images are passed on as they are.** Only the first bytes are compared with the announced type
   (05 §5.2). Nibble Link decodes and converts nothing, so a malformed or hostile image from a
   paired device reaches the image decoders of whatever app pastes or previews it, just as an
   image from a web page would. File metadata (such as the location a photo was taken) travels
   with it.
9. **The TCP port.** Every device also listens on TCP (03 §3.9), on every network where it takes part. It
   exposes nothing new to a prober (item 1 applies unchanged: the key is sent in the QUIC handshake), but
   port scans find an open TCP port much more easily than a UDP port that does not answer. The traffic is easy to recognise: QUIC
   packets with a length in front. It is a way around networks that drop UDP, not around ones that
   inspect traffic, and it does not try to look like anything else. Someone on the path can end a TCP
   connection with a forged reset, which QUIC over UDP resists; the devices then connect again.
   A source outside the local scope that can reach such an address (a public IPv6 one without a firewall, for
   example) sees the TCP connection open and close without a byte. So it can tell that something listens on that
   port, and recognise the port later, but not what it is or whose.

10. **What "where to sync" (03 §3.4a) does not do.**
    - "Where a paired device is found" trusts an announcement. A stranger who records one and plays it back
      opens the device for as long as the tag is valid (06 §6.3, up to about 45 minutes), and can then probe it
      as in item 1. mDNS queries go out while silent and show that the app is there.
    - "Chosen networks" goes by a Wi-Fi name or a gateway's hardware address, and anyone can copy either.
      The choice is about privacy, not protection: what protects the content is pairing (02, 03 §3.3).
    - In both cases an attacker gains no more than what "every network" gives them.
    - Network changes are noticed after they happen, so an mDNS responder may still announce once on a new
      network before the device goes silent. On Linux with the Avahi fallback, the Avahi daemon keeps its
      own host announcements.

11. **What an 8-digit code (02 §2.7) does not do.**
    - **Guessing.** Every window gives a stranger on the network 3 guesses in 10^8, and every code typed at
      an impostor gives that impostor one. Nothing else limits how often the user does either.
    - **Someone can use up the attempts.** Three complete handshakes with wrong codes close the window and
      start the lockout; the rate limit per source (07 §7.1) slows it but does not prevent it. The user can still pair
      with a QR code or link, which nobody can block like this.
    - **Someone can occupy the two pairing connections,** with a code as with a QR code or link. One source gets
      only one of them (07 §7.1), so it takes two addresses, for example an IPv4 and an IPv6 address of the same device.
      Connections that say nothing are closed after 10 s, but others can follow at once: with enough addresses a stranger
      blocks pairing while they stay on the network. Devices in one IPv6 `/64` are one source, so there a
      stranger with one address can keep the others out over IPv6, not over IPv4. Nothing is learnt by this.
    - **The announcement names the device.** While a code is shown, everyone on the network sees the
      device's name and kind (06 §6.7), and can link them by address to its other announcement and, by
      probing, to its public key (item 1). The name is the user's choice; with a QR code or link nothing is announced.
    - **The list can lie.** A stranger can announce the same name. Typing the code there fails, gives the stranger one
      guess, and shows them this device's public key: unlike in item 1, the client cannot check the server's key
      first.
    - **Looking for devices is visible** as mDNS queries for `_nibble-pair._udp`, also while the device is silent (03 §3.4a).
    - Whoever reads the code off the screen within its 120 s can pair instead of the user, as with a link (item 3).

12. **Files (11).** A paired device may send files that are saved without a question, unless the user changed the
    setting for it (*ask each time*, *do not accept*). If it turns hostile:
    - It can fill the disk up to the reserve of 1 GiB and put any number of files into the folder for received
      files. It cannot choose another folder, replace a file, make one executable or start anything.
    - It chooses the names and the contents. A name can still mislead (`invoice.pdf.desktop`, letters that look
      alike), and a file is as dangerous to open as one from an e-mail. Nibble Link never opens one by itself.
    - The hash at the end finds accidents (a disk error, a file that changed while it was read), not a lie: the sender
      computes it.
    - The sender learns when a file was saved and roughly why it was not (declined, disk full).

13. **Shared folders (11 §11.8).** Off for every device until the user picks a folder and turns looking on for that device. A
    device it is on for that turns hostile:
    - It can read everything in the picked folders and below, also what the user forgot was there, and what is put there
      later. It cannot change anything, and never leaves them.
    - It sees names, sizes and times of change, and that some files were left out for their names. It does not
      learn that hidden files, links, mounts or other folders exist: all refusals are the same answer. The time an answer takes
      may differ with what is on the disk; that is accepted.
    - It can keep the disk busy within the limits of 07 §7.1. The user sees the number of its requests in the diagnostics, and
      ends them by turning it off.
    - A hard link is a regular file: one that the user, or a program of the user, made inside the folder is shown,
      wherever else the same file is.
    - A hostile *sharer* can answer with any names and contents. The viewer checks names and sizes, stores a copy like a
      file that was sent to it (item 12), and never replaces or opens one.
14. **Items that wait for the user (05 §5.5).** A paired device that the user set to *ask* cannot write to the clipboard.
    It can fill one place, with up to 1 MiB of text or 20 MiB of an image by default, and replace its own item as often as the
    offer rate allows: the user may then see another item than the one they were about to take, so an app **MUST** take
    an item by its ID and never "the latest", and an ID never stands for two contents (05 §5.5). An `APPLIED` tells it that the item arrived, not whether the user took it. A
    password in it is not shown and goes after its TTL; anything else stays in memory until the user decides, pauses sync or ends the program.

## 9.4 Items for SR1

Reviewed in SR1, see [docs/security/sr1-spec-review.md](../security/sr1-spec-review.md).
Each item below has a subsection there. Reviewers should in particular check:
- [x] The pairing transcript: MAC inputs, exporter label, role labels, the order of checks, and
      that R reveals nothing before `mac_I` verifies (02 §2.3–2.4).
- [x] Single-use secret consumption and window/attempt/lockout rules vs. DoS by a LAN attacker who
      only knows R's address (02 §2.2).
- [x] Identity binding: device ID derivation over the raw key, SPKI checks (01 §1.2–1.3), and
      every place an ID is compared.
- [x] TLS profile: disabled resumption and 0-RTT, no SNI, Ed25519-only, RPK in both directions (03 §3.2).
- [x] Dial rule and deduplication: both sides converge; no way for a third party to make a peer drop
      a good connection (03 §3.4).
- [x] Discovery privacy: tag length (80 bits), epoch window, key rotation transition, SRV host
      name (06).
- [x] Android listener exposure: pre-auth limits on phones, pair ALPN only while the QR screen is in
      the foreground, Wi-Fi-only binding (03 §3.1, 02 §2.2, 07 §7.3).
- [x] Limits and parser strictness: framing, URI parser, field bounds (03 §3.6, 02 §2.1, 04).
- [x] HLC drift bound and its interaction with LWW (05 §5.3).
- [x] Logging rules (07 §7.6).
