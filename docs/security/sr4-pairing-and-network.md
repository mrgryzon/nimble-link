# SR4: security review of code pairing, QUIC inside TCP and "where to sync"

| | |
|---|---|
| Checkpoint | SR4 |
| Date | 2027-01-01 |
| Reviewed | Pairing with an 8-digit code (M8, ADR 0015), QUIC inside TCP (M7, ADR 0014), "where to sync" (03 §3.4a), and the retry of offers in the sync engine |
| Fixes | None in the review itself |
| Reviewer | AI agent that did not write the code; not an external review |
| Verdict | **Pass.** No critical, high or medium findings. Nothing found lets a stranger pair without the code, get more guesses than the spec says, or get clipboard content. Three low findings: two are gaps in "only on chosen networks", one lets a device on the network block pairing while it stays there. |

## Scope and method

The code of the four areas was read with the spec sections and ADR entries it cites. `cpace.rs` and `code.rs` were
compared line by line with draft-irtf-cfrg-cpace-21. File sharing (M10) is not part of this review.

Adversaries: a device on the LAN; a formerly paired device; a paired device that was taken over; another app on the
phone; someone holding the locked phone. Another program of the same PC user is outside the threat model.

Findings marked "test" were reproduced with throwaway tests on loopback or in the simulation. They are not
committed; each fix should add its own. Severity as in SR1–SR3.

## Findings

| ID | Severity | Location | Finding | Recommendation | Status |
|---|---|---|---|---|---|
| SR4-01 | low | `crates/nibble-core/src/actor.rs:1492` | **Looking for devices opens the device on networks that were not chosen.** `apply` drops the restriction to the chosen interfaces while the user looks at the list of devices that show a code. If the core is open at that moment, it closes the transport and opens it again on all interfaces. Scenario: a PC is on a chosen network by cable and on a foreign Wi-Fi; the user opens "Enter code". The sessions end, and for as long as the list is shown (up to 5 minutes) the PC announces itself and accepts connections on the foreign Wi-Fi, where it can be probed for its key. 03 §3.4a says that it only sends mDNS queries then. Confirmed by test: with `wlan0` chosen of two interfaces, looking alone restarts the transport and announces again. | Let `listing` widen only the browsing, and leave the open transport and its announcement as they are. | fixed |
| SR4-02 | low | `crates/nibble-transport/src/manager.rs:958`, `crates/nibble-core/src/actor.rs:1541` | **The TCP port answers on networks that were not chosen.** With chosen interfaces the sockets are still bound to every address, and the filter runs after `accept`. UDP from elsewhere is dropped without an answer, but the kernel completes the TCP handshake before the connection is closed. Scenario: same PC as above; a port scan on the foreign Wi-Fi finds an open port that is the same on every visit, so the PC can be recognised. No key, name or byte is sent. A source outside the local scope sees the same where the PC has a public IPv6 address and no firewall. 03 §3.4a says that only the chosen networks take part; 09 §9.3 item 9 covers only networks where the device listens. Confirmed by code path; the existing test `non_local_sources_get_nothing` shows the same connect and close. Android binds to one address and is not affected. | Listen for TCP on the addresses of the chosen interfaces only. For sources outside the local scope a sentence in 09 §9.3 item 9 is enough. | fixed |
| SR4-03 | low | `crates/nibble-core/src/pairing/responder.rs:628` | **One device can hold both pairing places.** There are two places and each step may take 10 s. With a code, a connection that sends its first message late and no confirmation lasts about 20 s; the source gets a new token every 10 s, so it can hold both places without a break. Scenario: a device on the LAN does this while the user shows a code; the right device is always refused. Confirmed by test in the simulation: in a code window an honest source was refused for all 119 s tried, with 14 connections from one address; in a link window for 50 s. Nothing is learnt and no guess is gained. ADR 0010 #50 accepts it only for an attacker with many addresses, and 09 §9.3 item 11 says "some seconds" and that a QR code or link cannot be blocked. I do not agree with accepting it for one address. | One place per source (IPv4 address or IPv6 /64). Correct 09 §9.3 item 11: with several addresses it stays possible, for links too. | fixed |
| SR4-04 | info | `crates/nibble-sync/src/engine.rs:836` | **A retry that is refused is reported four times a second.** `try_offer` returns on a refusal without clearing `offer_pending`, so every tick tries again and reports `NotOffered`. Scenario: a paired device answers `UNAVAILABLE`, then "Send" is turned off or the device withdraws the capability. It lasts until the next copy, the end of the session or the expiry of the item (10 minutes). Nothing is sent. Confirmed by test: 400 events in 100 s. | Clear `offer_pending` before the check. | fixed |
| SR4-05 | info | `crates/nibble-transport/src/preauth.rs:229` | **Silent TCP connections can keep those of other devices out.** 07 §7.3 says that they cannot. Half of the handshake places go to TCP: one on Android, two on a PC. One silent source on Android, or two on a PC, hold them for 10 s and can come again. UDP and the device's own dials are not affected, so it matters only where UDP is blocked. Confirmed by code path. | Correct the sentence in 07 §7.3. | fixed |
| SR4-06 | info | `Cargo.lock` | **`cargo deny check` fails on new advisories:** RUSTSEC-2026-0751 (`zgvariant` 2.0.0, memory use and panics on hostile data; through `oo7`) and RUSTSEC-2026-0752 (`zbus` 6.11.1 and 5.19.2, a service can deadlock). Both need a program on the user's own session bus, which is outside the threat model. `nibbled` adds its object at the start and removes it at the end, not while a method runs, so I found no way into the deadlock in its own code; the tray library (`ksni`, zbus 5) adds its objects at the start too and only looks them up later, which does not block (checked after the review). | `cargo update` of `zgvariant` (2.1.0) and `zbus` (6.12.0, 5.19.3), after the usual look at the versions. | fixed 2027-01-02: `zgvariant` 2.1.0, `zbus` 6.12.0 and 5.19.3 |

## The points of ADR 0015

- **CPace:** generator string and padding, order of the fields, transcript, labels and the abort on the identity
  element agree with the draft. Its test values for Ristretto255 (Ya, Yb, ISK) and both invalid shares are in the code
  unchanged, and the tests pass. Both TLS keys and the TLS exporter go into the session ID, the channel
  identifier and the MACs, so an attacker in the middle with two connections cannot join them.
- **Guesses:** a wrong code is counted before the answer goes out, and the other open connections are closed with it,
  so two connections do not get two guesses at one code. UDP and TCP end in the same state machine. The one who types
  a code sends one confirmation per code, over all addresses.
- **Per window:** at most 3. **Per hour:** the lockout grows from 30 s to 15 minutes, so a user who reopened the
  window at once every time would allow about 24 guesses in the first hour. An attacker who stops after 2 wrong codes
  never causes a lockout; then at most 30 windows of 120 s fit into an hour, which makes 60 guesses. That is less than one in a
  million per hour of uninterrupted pairing. I agree that no further limit is needed.
- **Lockout memory:** kept in the actor, so it survives a restart of the transport, silence and a network change. It does not
  survive a restart of the app or daemon, nor "Sync" off and on in the Android app. A stranger can cause neither; I agree.
- **Accepting any server key:** reachable only from a typed code. Nothing is stored, and no name or discovery key is sent,
  before the MAC is verified. An impostor in the list gets one guess and sees this device's public key (09 §9.3
  item 11); I agree.
- **Strangers' names:** cleaned of control, bidi and invisible characters, cut to 64 bytes, shown without markup, at most 32 entries.
- **The announcement:** a new random name per window; withdrawn when it ends, with `mdns-sd`, Avahi and on Android.
- **Who sees the code:** over D-Bus only the caller who opened the window, also when the code is renewed. The CLI prints it
  only to a terminal or on request. The Android screens have `FLAG_SECURE`, end the window in the background and do not save the code.
  No log call with a code was found. In D-Bus, GTK and Kotlin strings the code is not wiped from memory; it is
  void after 120 s, so this is no finding.

## Checked and found right

- **TCP:** same TLS, pins, tokens and local scope as UDP. Lengths are checked before anything is stored, one QUIC
  connection per TCP connection, bounded queues, at most 32 links, 10 s for the handshake, and places are given back in every
  way out. Forcing the fallback (dropping UDP) gains an attacker nothing but the forged resets that 09 names. The
  port of an inbound TCP connection is not kept as an address of the peer.
- **Silent:** no socket, announcement or dial; sessions are closed. Only the mDNS queries that 03 §3.4a names go out.
  That a replayed announcement opens the device, and that Wi-Fi names can be copied, is accepted in 09 §9.3 item 10; I agree.
- **Network names and location:** kept in the app's private preferences (no backup) and in the daemon's settings file
  (0600), redacted in debug output and never sent. Without location access "chosen networks" stays silent.
- **Sync engine:** a retry passes the same checks as a first offer, so grants turned off in between hold. At most 2
  retries per item and session; fetches stay limited to 3. SR4-04 is the only endless work found.
- **Runs:** the tests of `nibble-crypto`, the TCP tests of `nibble-transport` and the three Python cross-checks pass. The fuzz
  targets `pairing_sm` (covers codes too) and `pair_reader` ran 90 s each without a finding.

## Not checked

- No phone, emulator or real network: the Android part is code reading. UDP was not blocked for real, and neither mDNS nor Avahi ran.
- CPace was compared with the draft and its test values, not analysed. An outside expert is still the best next reader.
- Wiping of key material inside aws-lc, and timing of the group operations (left to the library).
