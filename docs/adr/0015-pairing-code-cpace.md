# 0015. Pairing with an 8-digit code: CPace

- Status: accepted
- Date: 2026-12-31
- Related: M8, 02 §2.7, 06 §6.7, 09 §9.3

## Context

Two PCs have no camera, and moving a pairing link between them is awkward. An 8-digit code is easy to type but has only
26.5 bits, so it needs a PAKE: the exchange must give an attacker nothing to test guesses against, and each online
guess must be visible. Pairing decides whom a device trusts, so this is the most sensitive code since M1.

## Options considered

Protocol. Both sides know the same code for two minutes and nobody stores it, so a balanced PAKE fits; augmented ones
(OPAQUE, SPAKE2+) protect a stored password that does not exist here.

| Option | Pros | Cons |
|---|---|---|
| **CPace** (draft-irtf-cfrg-cpace-21), ristretto255 + SHA-512 | Chosen by the CFRG as its balanced PAKE; security proof; takes a channel identifier and session ID as inputs, which is the binding we need; no fixed constants M, N; vectors in the draft, invalid points included | A draft, not an RFC (version 21 was valid until 25 October 2026) |
| SPAKE2 (RFC 9382) | An RFC | Trusted constants; the only maintained Rust crate does not implement the RFC |

Rust crates (state of December 2026):

| Crate | Result |
|---|---|
| `pakery-cpace` 0.7.0 (with `pakery-crypto`, `pakery-core`) | Draft 21. No `unsafe`, constant time through `curve25519-dalek`, wipes secrets, refuses invalid and identity shares, tests with the draft's vectors, MIT or Apache-2.0. But: first release March 2026, one author, before 1.0, no known audit; 0.7.0 was three days old when it was chosen (compared with 0.6.3: same calculation, more wiping) |
| `spake2` (RustCrypto) | Not RFC 9382; its README says it is unaudited and "probably" not constant time |
| `pake-cpace` 0.1.8 | Released December 2026, by an experienced author, but follows an early draft; no wiping of secrets, one test. `cpace`: not touched since 2020 |
| `phnx-im/cpace` | Draft 21, but only as a git dependency, which `deny.toml` does not allow |
| **Own code on `curve25519-dalek`** | About 100 lines, no new package. But cryptography of our own with nobody else looking at it |

## Decision

- **CPace, suite CPACE-RISTR255-SHA512, initiator-responder mode, in our own code** (`nibble-crypto/src/cpace.rs`): the
  hashing and encoding around the group, which stays `curve25519-dalek`'s. That crate was a dependency already.
- **Not `pakery-cpace`**, which the first version used. Its source was read and nothing was wrong with it, but it is young and has one
  author, and every update would have to be read again for as long as we use it. For 100 lines that is a poor trade.
- What stands against code of our own: it is checked against the draft's vectors, our own vectors and a separate Python
  implementation (`testvectors/tools/crosscheck_crypto.py`). Before the crate was removed, both gave the same shares and keys for 20,000 random
  inputs and refused the same damaged shares.
- **Binding.** The TLS exporter (own label) is CPace's session ID, both TLS keys are in its channel identifier, and
  confirmation MACs of our own cover the exporter, the keys and the shares. One of them would do; the
  MACs keep the binding visible outside the PAKE.
- **The initiator confirms first**, and names and discovery keys follow only after the other side's proof (02 §2.7).
- **A failed attempt is a wrong `PairConfirm`, nothing else**, counted before the answer goes out. Counting
  started exchanges too would let garbage close the window; there is no guess in them.
- **The lockout is kept in memory only.** An attacker on the network cannot restart the app. It outlives the window and the
  silence of 03 §3.4a.
- **Finding the device:** a second mDNS service with the display name, only while a code is shown (06 §6.7), and with a random
  instance name. The alternative, typing an address, stays possible.

## Fallback

The wire format is the draft's, so a library that others have audited can replace `cpace.rs` later without the other device
noticing, checked by the same vectors. If CPace itself changes before it becomes an RFC, or a flaw is found in it: a new `PairRequest.v`. Codes are used once and
nothing derived from them is stored, so paired devices are not affected.

## Consequences

- No new packages. SHA-512 and random numbers come from aws-lc-rs, like the rest.
- A stranger on the network can use up the three attempts and so block codes, but not QR codes and links (09 §9.3 item 11).
- An older device answers `UNSUPPORTED_VERSION`; the message tells the user to update it.

## Pending verification

- Two real machines on a LAN, with real mDNS.
- The window: tested on a headless compositor over loopback only, not with a screen reader or on a real desktop.
- Android: tried on the API 37 emulator (with a second node in the app process and the CLI) and on the test phone
  (API 30) with the address given. Not on API 31–36, and `NsdManager` has not met another machine's mDNS for
  `_nibble-pair._udp`.

## For the next security review

- `nibble-crypto/src/cpace.rs` against the draft: the most valuable thing for an outside expert to look at.
- `nibble-crypto/src/code.rs`: inputs of CPace and of the MACs, the order of the keys, the wiping of the code.
- The dial that accepts any server key (`Transport::dial_pairing_code`, `verify.rs`): reachable only from a typed code,
  and nothing keeps the key before `mac_R` is verified.
- `pairing/responder.rs`, `check_confirm` and `wrong_code`: counting before answering, and two connections at once
  that must not get two guesses against one code.
- `pairing/initiator.rs`: one `PairConfirm` per typed code, over all addresses and over UDP and TCP.
- The lockout's memory (`LockoutMemory`) across every way in which the transport restarts.
- Whether 3 guesses per window, without a limit on the windows a user opens, are few enough.
- `nibble-discovery/src/pairing.rs`: names from strangers that reach the UI, and that the service is withdrawn in every way a window ends.
- D-Bus: the code goes to the opener only (`PairingCode` is unicast), and a replaced window's owner gets nothing more.
