# SR2: security review of the M1 code

| | |
|---|---|
| Checkpoint | SR2, task M1.10 |
| Date | 2026-12-11 |
| Reviewed | `crates/nibble-{proto,crypto,sync,transport,discovery,core,cli,testkit}` and `fuzz/` as of the end of M1.9b, against `docs/protocol/00`–`10`, `proto/`, `testvectors/` and ADR 0010 |
| Fixes | "transport: close RATE_LIMITED on a sustained ClipOffer flood", "core: enforce the pairing secret lifetime on every responder input", "transport: test the dial-side handshake deadline" (test only) |
| Reviewer | AI agent (adversarial code review); not an external review |
| Verdict | **Pass: M1 can close.** No critical, high or medium findings. Two low findings were fixed with regression tests. Four low findings stay open with recommendations; three of them need a design or spec decision. The rest are info. The verifiers never change trust, authorization runs on every accepted connection before any stream, and pre-auth budgets, deadlines and caps are enforced and tested on both the inbound and the dialing side. |

## Scope

The SR2 items, each with its own section below:

1. Verifiers: no trust mutation on mismatch, strictness, alert codes (§1)
2. ALPN authorization ordering and the window config (§2)
3. Pre-auth limits: budgets, deadlines (inbound and dial side), local scope, bind (§3)
4. Post-auth limits: frame caps, flood control, pull bounds (§4)
5. Pairing state machine (§5)
6. Sync origin checks, dedup and unpairing (§6)
7. Discovery spoofing (§7)
8. Storage and local files (§8)
9. Logging and `Debug` output (§9)
10. Panics reachable from the network, unbounded collections (§10)
11. Fuzz coverage (§11)

Also covered, as the task asked: the later additions to SR2 that apply to M1 (§1, §3), the
follow-through of every SR1 finding marked resolved (§12), the ADR 0010 entries flagged for SR2
(#27, #43, #50, #59, #61, #62, #65; §13), and the M1.9b gap "a flood of received `Error`s is only
log-limited" (§4).

Out of scope: the READ_LOGS watcher (ADR 0006, M3) and the portal restore token in `SecretStore`
(ADR 0004, M2). Neither exists in code yet; both are left to the review after the milestone that
adds them. The Android listener (SR1-23 on Android) is M3.5.
Out of scope as well: Android key storage and IPC (SR3), `nibble-gtk` (no core link, no network
code), spike code, and the project's fixed decisions and ADR 0010.

## Method

- Read every source file of the network-facing crates and the core actor, pairing driver, store
  and runtime in full, with the spec sections each one cites.
- For each area the reviewer took the adversaries of 09 §9.1 (passive and active LAN attacker,
  someone who saw a QR code or link, an unpaired prober, a revoked peer, a compromised paired
  peer, and a local unprivileged user for files) and asked: what can they send before and after
  authentication, what state does it create, what bounds it, and which timer frees it?
- Traced every path that adds or removes a pin (`SharedPins`) and every caller of the verifiers.
- Grepped all crates for `tracing::`/`println!`/`eprintln!`/`format!` with content, hashes,
  secrets or URIs, and for `Debug` derives on types that hold them.
- Grepped non-test code for `unwrap`/`expect`/`unreachable!`/indexing and checked each guard.
- Wrote regression tests for each fix and checked that they fail without it (`git stash` of the
  source file only).
- Fuzz coverage: `cargo +nightly fuzz coverage --target x86_64-unknown-linux-gnu <t>` for all 11
  targets, reported with the nightly toolchain's `llvm-cov`. Corpora: the 1 h campaign corpora
  (a read-only copy) for `cache_snapshot` (3619 inputs), `control_reader` (1185),
  `disc_instance` (1550), `frame_decoder` (162), `messages_roundtrip` (1888) and `pair_reader`
  (562). The other five targets did not have a finished campaign corpus yet, so each ran 180 s
  (4 in parallel) to build one: `pairing_sm` (1083), `pairing_uri` (737),
  `stream_header_reader` (355), `stream_rx` (393), `sync_offer` (1927). All runs ended without a
  crash.

Severity as in SR1: **critical**: breaks authentication or confidentiality for a remote
attacker; **high**: does so under realistic conditions, or exposes clipboard data to a party that
is not a peer; **medium**: DoS of a core flow, privacy leak, or a convergence bug; **low**:
hardening, a resource bound that the spec asks for but the code lacks, a narrow race; **info**:
a note for later.

## Findings

| ID | Severity | Location | Finding | Recommendation | Status |
|---|---|---|---|---|---|
| SR2-01 | low | `crates/nibble-transport/src/session.rs:608` | A paired peer that kept sending `ClipOffer`s above the rate got a `RATE_LIMITED` ack for each one, but nothing ever closed the connection. 07 §7.2 (code `0x6`) and ADR 0010 #46 say: close with `RATE_LIMITED` when the peer keeps sending at more than 5× the limit for 10 s. Pings and capability updates had this detector; offers did not. A compromised peer could keep the receiver busy decoding, checking and acking offers indefinitely (1:1 amplification of acks). | Count offers in a 10 s window and close with `RATE_LIMITED` above 5 × (burst + 10 s × rate) of the limits we advertised (150 with the defaults), capped at 65 536. | **fixed**: `offer_flood_detector`; tests `session::tests::offer_flood_threshold`, `tests/session.rs` `offer_flood_closes_rate_limited` and `offers_within_the_limit_keep_the_session` |
| SR2-02 | low | `crates/nibble-core/src/pairing/responder.rs:814` | The 120 s lifetime of the pairing secret `s` (02 §2.2) was enforced only in `tick()`. A `nibble-pair/1` connection or a `PairRequest` handled before the next tick (a late timer, a busy driver, Android Doze) was still checked against an expired `s`, so the window could outlive 120 s. | Expire the window on every input: connection, frame and tick. | **fixed**: `Responder::expire`; test `pairing::tests::expiry_is_enforced_without_a_tick` |
| SR2-03 | low | `crates/nibble-transport/src/manager.rs:1334` | Time-of-check gap after unpair. `authorize` runs in the accept task right after the handshake, but the manager handles `Internal::Inbound` later and calls `ensure_peer` without checking the pin again. If the user removes the peer between the two, the manager recreates its `PeerState` and starts a session; the revoked peer receives our `Hello` (name, kind, caps) before the core's `on_session_up` sees the peer is gone and closes. The stale `PeerState` stays in the manager (it dials nothing, because it has no addresses). Needs a handshake in flight at the moment of removal. | In `Internal::Inbound`, call `ServerAuth::authorize(ALPN_SESSION, &peer)` again (or check the pin set) and close `NoError` before `ensure_peer`. A test needs a hook to pause between handshake and handoff, so this is left for the M1 follow-up rather than done here. | fixed (M2.0): `Internal::Inbound` re-runs `ServerAuth::authorize` and closes `NO_ERROR` before `ensure_peer`; test `manager::tests::peer_removed_before_handoff_gets_no_session` (cfg(test) pause hook) |
| SR2-04 | low | `crates/nibble-transport/src/manager.rs:1279` | Dial suppression by spoofed handshakes. The higher device ID defers its dial while an inbound pre-auth handshake from any of the lower ID's candidate IPs is in flight (the grace rule of 03 §3.4). A LAN attacker can spoof one QUIC Initial per few seconds from the lower ID's address (the per-source bucket allows 1/s; no Retry below 2 in flight), so the flag never clears and the higher ID never dials. The lower ID still dials normally, so this matters only when the path works in one direction only (a firewall on the higher ID's side). | Cap the deferral: after the grace period plus one handshake deadline (≈ 13 s), dial regardless of the flag. Or count only handshakes that passed address validation. Spec latitude: 03 §3.4 does not say what "a handshake in progress" means; a sentence there would help. | fixed (M2.0): a pre-auth inbound handshake defers `hi` for at most one handshake deadline after the grace timer fired (03 §3.4); test `dial::tests::hi_deferral_for_preauth_handshakes_is_capped` |
| SR2-05 | low | `crates/nibble-transport/src/session.rs:645` | The M1.9b gap: received `Error`, `Pong` and `ClipAck` floods are only log-limited (≤ 1 line/s) and never close the connection. 07 §7.2 names flood closes for offers and pings only, so the code follows the spec. Cost is CPU per decoded envelope, within the QUIC flow-control window; no state grows. | Add a generic per-session envelope rate (for example 5× the sum of all per-type limits over 10 s → `RATE_LIMITED`) to 07 §7.1–7.2. That is a spec change, so it is a design decision (see questions). | fixed (M2.0): generic flood rule in 07 §7.2 (> 5 × (offer limit + 131) envelopes in 10 s, 805 with defaults, cap 65 536) closes `RATE_LIMITED`; tests `envelope_floods_close_rate_limited`, `traffic_at_the_per_type_limits_keeps_the_session`, `session::tests::envelope_flood_threshold` |
| SR2-06 | low | `crates/nibble-core/src/actor.rs:1221` | If persisting a removal fails (`PeerTable::remove` returns problems), the pin is gone from memory, but `peers.json` still lists the peer, so it comes back after a restart. The problem is reported as a storage diagnostic, not as "unpair did not stick". | Keep the pin removed and retry the write on the next save; after a failed retry, show an error that names the peer. Or write the removal first and remove the pin only after it succeeded (still pin-first in memory). | fixed (M2.0): the pin stays removed, the write is retried (1 s, then every 30 s, and on stop); a failed retry emits `DiagnosticEvent::UnpairNotPersisted` naming the peer; test `core_e2e::failed_unpair_write_is_retried_and_reported` |
| SR2-07 | info | `crates/nibble-core/src/actor.rs:1221`, `:170` | Unpair racing a concurrent re-pairing of the same device: the pairing driver's `Sink::store` writes the table and then the pin, while the actor's `remove_peer` removes the pin and then the table entry. An interleaving leaves a pin with no table entry until restart. Harmless: `on_session_up` closes such sessions (no table entry), and pins are rebuilt from the table at start. | None needed now. If the pin set and table are merged behind one lock later, update both together. | open (no action) |
| SR2-08 | info | `crates/nibble-crypto/src/scope.rs:42` | `IpPrefix::new` accepts prefix length 0. An on-link or user-added extra prefix of `/0` would make every address local scope. On-link prefixes come from interface netmasks; extra prefixes do not exist yet (SR1-21 is open). | When SR1-21 adds user prefixes, reject `/0` (and very short prefixes such as below /8 or /16) at configuration time. | fixed (M2.0): `/0`, IPv4 < /8 and IPv6 < /16 extra prefixes are refused by `Core::set_settings` (`InvalidSetting`) and dropped with a storage diagnostic on load (03 §3.1); tests `extra_prefix_minimum_lengths`, `too_broad_extra_prefixes_are_dropped_on_load`, `start_stop_are_idempotent_and_restartable` |
| SR2-09 | info | `crates/nibble-core/src/fsutil.rs:77` | `read_private` checks with `symlink_metadata` and then opens by path (no `O_NOFOLLOW`, no `fstat` of the opened file). Only a process that can write to the 0700 data directory (the same user) could swap in a symlink in between, and that user can already read the files. | When a `libc`/`rustix` dependency is acceptable, open with `O_NOFOLLOW` and check the opened file's metadata. | open (no action) |
| SR2-10 | info | `crates/nibble-core/src/store.rs:391` | A corrupt `state.json` is set aside and the item counter block restarts from 0. New items then reuse IDs `(origin, counter)` that peers have in their seen sets, so they are dropped as already seen until the counter passes the old value. Availability only. | On a reset, start the counter block at a value derived from the wall clock (for example ms since the epoch), which is always above earlier values. | fixed (M2.0): an unusable `state.json` restarts the counter block at ms since the epoch; test `store::tests::corrupt_state_restarts_counters_from_the_clock` |
| SR2-11 | info | `crates/nibble-core/src/actor.rs:538`, `crates/nibble-transport/src/session.rs:230` | Unbounded collections fed only by local actions: the per-peer outbound queue (`mpsc::unbounded_channel`) and `serve_counts` (one entry per own item served on a session). Neither grows from network input alone. | None needed. Bound the queue if a later platform can produce local items faster than the network drains them. | open (no action) |
| SR2-12 | info | `crates/nibble-core/src/actor.rs:258` | `listening_addrs` (pairing links, advertised addresses) calls `is_local_scope` with no on-link prefixes, so a global IPv6 address that is on-link (03 §3.1 counts it as local scope) is never offered. On IPv6-only networks without ULA, only link-local addresses would work, and they are excluded too. Functionality, not security. | Pass the interface's on-link prefix, as the receive filter does. | fixed (M2.0): `listening_addrs` judges addresses with the interfaces' on-link prefixes (host prefixes excluded); test `actor::tests::listening_addrs_offer_on_link_global_ipv6` |

No finding needs a spec change to fix. SR2-04 and SR2-05 would add text to 03 §3.4 and 07 §7.2 if the
recommendations are taken.

## 1. Verifiers

- **No trust mutation.** The client and server verifiers in `crates/nibble-crypto/src/verify.rs`
  hold the pin set read-only (`SharedPins` behind `Arc`, `read` only). No verifier, error path or
  event handler adds a pin. Pins are added only by `Sink::store` after a completed pairing
  (`actor.rs:178`, 02 §2.6), removed only by `remove_peer` (pin first, `actor.rs:1226`), and built
  at start from the loaded peer table (`runtime.rs`). A key mismatch produces a `PinFailure`
  diagnostic (`manager.rs:727`, `:1404`, `:1477`) and nothing else (tested in
  `core_e2e.rs` `revoked_peer_is_rejected_at_the_tls_handshake` and ADR 0010 #62).
- **Strictness.** `parse_entry` accepts exactly one end-entity certificate, refuses intermediates,
  and requires the exact 44-byte Ed25519 SPKI; signatures use `verify_strict`;
  `PublicKey::from_bytes` decompresses per RFC 8032 and rejects small-order points
  (`identity.rs` test `all_small_order_points_are_rejected`, `device-id` vectors). Our own key is
  refused as a peer on both sides.
- **TLS profile** (`tls.rs`): TLS 1.3 only, three suites, X25519MLKEM768 then X25519, no tickets,
  no resumption, no early data, `send_half_rtt_data = false`, no SNI (test
  `no_resumption_and_no_early_data`).
- **Alert code (a later addition, ADR 0002).** `pin_failure()` returns
  `CertificateError::NotValidForName`, which rustls 0.23.48 maps to `bad_certificate` (QUIC code
  0x12a); `ApplicationVerificationFailure` would map to `access_denied`. `bad_certificate` is what
  the spec says, and the dialer treats 0x12a right after connect as "rejected by peer"
  (`manager.rs:629`, `session.rs:355`). Confirmed: keep `bad_certificate`. Tested in
  `tests/auth.rs` (`is_bad_certificate`).

## 2. ALPN authorization ordering (ADR 0010 #27, #43)

The accept loop (`manager.rs` around `:690`–`:766`) does, in order: pre-auth admission, the
handshake under the deadline, release of the pre-auth slot, then `ServerAuth::authorize(alpn, pk)`.
Only after that is the connection handed to the manager (session) or the pairing driver; a
failure closes with `PROTOCOL_VIOLATION` before any stream is accepted. `authorize` refuses our
own key, any ALPN other than the two v1 ones, and an unpinned key on `nibble/1`. It runs on every
accepted connection, not only while a window is open (#43). Tests:
`unpinned_session_client_during_window_is_closed_before_any_stream`,
`pinned_session_client_works_during_window`, `window_config_needs_authorize`,
`sessions_keep_working_while_a_window_is_open`. Without a window, an unpinned key fails inside the
handshake (`unpaired_prober_is_refused_in_the_handshake`, `unpaired_prober_gets_no_application_bytes`).
The only gap is the later handoff (SR2-03).

## 3. Pre-auth limits, deadlines, scope and bind

- **Admission** (`preauth.rs`): non-local sources dropped first; per-source bucket burst 8 then
  1/s; ≤ 2 in flight per source; ≤ 4 in total; Retry once ≥ 2 are in flight. Unit tests
  `non_local_dropped_first`, `source_bucket_burst_8_then_1_per_s`, `per_source_inflight_and_retry`;
  integration `per_source_in_flight_limit`.
- **Inbound deadline:** 10 s (`stalled_handshake_is_abandoned_at_the_deadline`).
- **Dial-side deadline (a later addition, S3):** `dial()` and `dial_pairing()` wrap the
  handshake in `timeout(cfg.timeouts.handshake)`. There was no test that a dial to a black hole
  ends at the deadline rather than at the idle timeout; this review added
  `dial_side_handshake_deadline` (a silent UDP socket; the dial fails after ≥ 400 ms and within
  3 s with a 400 ms deadline).
- **Credit before authentication:** handshake transport parameters allow 1 bidi stream, 0 uni and a
  128 KiB window, raised only after both `Hello`s; pairing connections keep the small limits
  (`pre_auth_stream_limits_until_both_hellos`, `pairing_connection_limits_stay_small`).
- **Local scope (SR1-19) and the inbound filter (SR1-23 addition):** `FilteredSocket` drops
  datagrams from non-local sources before quinn sees them
  (`non_local_sources_are_dropped_silently`), and non-local addresses are never dialed
  (`non_local_addresses_are_never_dialed`). The filter checks the source only, not `dst_ip`; that
  is enough on Linux. The Android-specific part of SR1-23 (bind to the Wi-Fi address) is M3.5;
  the code already supports a specific-address bind and rebinding to it (`specific_address_rebind`).
- The dial-suppression issue SR2-04 is the one pre-auth weakness found.

## 4. Post-auth limits

- **Frames:** the decoder rejects a length above the cap before allocating
  (`oversize_rejected_early_without_allocation`); the session closes `FRAME_TOO_LARGE`
  (`oversized_frame_closes_with_frame_too_large`). A stream FIN mid-frame is `Truncated`.
- **Floods:** pings and capability updates close `RATE_LIMITED` above the 07 §7.2 threshold
  (`ping_flood_closes_rate_limited`, testkit `attacks.rs`); offers now do too (SR2-01). Sent
  `Error`s are capped at 10/s (`sent_errors_are_rate_limited`). `DeviceInfo` is applied at most
  every 10 s and `DiscoveryKeyUpdate` at most 1/s per peer (§13).
- **M1.9b gap (received `Error`s):** confirmed as described. The log line is limited to 1/s with
  escaped, truncated detail; the envelope then goes to the core, which ignores it. No state grows;
  the cost is decoding within flow control. Low, open as SR2-05, because closing needs a spec rule.
  The log limiter is per connection; reconnecting to reset it costs a full handshake under the
  pre-auth limits, so it is not worth a finding.
- **Pull bounds** (SR1-20): `ClipRequest` IDs must increase, `offset` must be 0, ≤ 4 served at
  once, each item served at most 3 times per session; the requester checks size, extra bytes and
  hash, with header and stall timeouts. Tests in `tests/pull.rs`: `requester_limits`,
  `each_item_is_served_at_most_three_times`, `origin_rejects_bad_request_order`,
  `size_mismatch_and_extra_bytes`, `corrupted_payload_is_invalid`, `header_timeout_and_payload_stall`,
  `unknown_kind_and_unknown_transfer`. Extra bidi streams are reset (`extra_bidi_stream_is_reset`);
  datagrams are dropped.

## 5. Pairing state machine

- Responder (`responder.rs`): nothing identifying is sent before the MAC passes
  (`nothing_identifying_is_sent_before_the_mac_check`); check order version → structure → MAC
  (`check_order_version_then_structure_then_mac`); the MAC is verified in constant time over the
  exporter `E` and both keys (`crypto/src/pairing.rs`, aws-lc `hmac::verify`); `s` is single use and
  consumed only by a request that passes (ADR 0010 #4 for 128-bit secrets); ≤ 2 connections, one
  request at a time (`Busy`), own key refused, 10 s request deadline, `PairComplete` deadline,
  store before `PairComplete`. The secret lifetime is now enforced on every input (SR2-02).
- Per-source limit (ADR 0010 #50): burst 6, then 1 per 10 s per IPv4 address or IPv6 /64, ≤ 256
  sources, kept across windows (`per_source_rate_limit`, `per_source_rate_limit_keys_ipv6_by_slash_64`,
  `source_table_is_bounded`). As #50 says, an attacker with many addresses can still keep both
  slots busy for 10 s at a time; that DoS is accepted.
- Initiator: refuses invalid and own links, checks the responder key again after the transport's
  pin (`initiator_dial_failures_and_wrong_key`), stores before `PairComplete`, and starts only from
  a user action (SR1-04; the CLI prints a link only on a TTY or with `--print-link`).
- The simulator tests (`sim_spliced_and_attacker_connections_never_pair`,
  `random_sequences_keep_the_invariants`) and the `pairing_sm` fuzz target exercise splicing and
  random interleavings; no invariant broke.

## 6. Sync origin checks, dedup and unpairing

- Receive checks 1–14 of 05 §5.5 are implemented in order (`nibble-sync/src/receive.rs`), with
  check 3 rejecting a foreign origin and handling reflected offers
  (`check_3_foreign_origin_and_reflection`). Received items are never offered
  (`received_items_are_never_offered`), and the 3-node test shows no forwarding
  (`three_core_mesh_without_forwarding`).
- The `nibble://pair` marker is never synced (`engine.rs:580`, `pairing_uri_detection`).
  Sensitive items need both opt-ins and the peer's `sensitive=1` (SR1-28; `engine.rs:673`,
  `sensitive_items_need_both_opt_ins_and_are_never_queued`); the receiver clamps the TTL.
- Dedup (SR1-24): `dedup_same_dialer_keeps_later_ready`, `dedup_different_dialers_keeps_lo_dialed`,
  `dedup_loser_is_the_new_one_when_hi_dialed`.
- A remote unpair needs an established session (ADR 0010 #62, §13). Local unpair removes the pin
  first, sends `Unpair`, then closes `UNPAIRED` (`unpair_sends_unpair_then_closes`,
  `unpair_removes_both_sides`), and rotates the discovery key.
- `on_message` accepts messages only for a peer that is in the table and has a live session;
  `on_session_up` closes a session for a removed peer.

## 7. Discovery spoofing

The address cache (`nibble-discovery/src/cache.rs`) is add-only for discovered addresses, keeps
only local-scope addresses, bounds each list, and never lets a spoofed flood evict manual or
proven entries (`spoofed_flood_cannot_evict_manual_or_proven`, `local_scope_only_and_bound`). The
backoff reset that discovery can trigger is limited to once a minute per peer (SR1-13;
`backoff_reset_signal_is_rate_limited_per_peer`, `discovery_address_resets_backoff_once_per_minute`).
A repeated `DiscoveryKeyUpdate` after the overlap does not bring back the previous key (SR1-14;
`repeat_after_overlap_does_not_resurrect_previous`). A spoofed address only costs a failed dial,
because the dialer pins the peer's key.

## 8. Storage

Identity, own and peer discovery keys go through `SecretStore`; JSON holds pins, names, grants and
times only (ADR 0010 #59). Files are 0600 and the directory 0700 (forced); writes are atomic;
`read_private` refuses symlinks, wide modes and files over 4 MiB; an exclusive `flock` guards the
data directory; unparseable files are moved to `.corrupt`; ≤ 64 peers. An identity that fails to
load is an error, never silently regenerated (a discovery key that fails to parse is regenerated,
which is safe: it only rotates the tag). Tests: `insecure_or_corrupt_state` (core_e2e),
`corrupt_peer_entries_are_dropped` and the store unit tests. Findings: SR2-06, SR2-09, SR2-10.

## 9. Logging and `Debug` output

Grepped every `tracing::`, `println!`, `eprintln!` and `format!` in the reviewed crates. None logs
clipboard content, content hashes, pairing secrets or full pairing URIs (00 rule 5, 07 §7.6).
Remote strings (error detail, close reasons, peer names) go through `logsafe::Escaped` with
truncation (`escapes_and_truncates`, CLI `one_line_escapes_breaks`). Types that hold content or
secrets have redacted `Debug`: `ContentHash`, `ClipData`, `ClipOffer` and other generated messages
(`redact.rs`, `debug_hides_payload_hashes_and_keys`), `PairingUri`/`SecretUri` and the pairing
state (`debug_output_redacts_secrets_and_names`), the sync engine
(`debug_output_never_shows_content_or_hashes`), and `PayloadRx`/`IncomingStream` (sizes only). The
CLI prints content only for the explicit `get`-style commands the user runs. No finding.

## 10. Panics reachable from the network, unbounded collections

Every non-test `unwrap`/`expect`/`unreachable!`/index in the network path is guarded by an earlier
check: `receive.rs:256`/`:258`/`:298` by check 2 (structure); `validate.rs:157` (`reps[0]`) by the
non-empty check above it; `responder.rs:669` and `initiator.rs:340` (`DiscKey::from_bytes`) by the
structural length check; `frame.rs:140` by the loop condition; the `expect("listed"/"checked")`
sites in `engine.rs`, `dial.rs`, `manager.rs` and `session.rs` by the lookup just before. The 11 fuzz
targets reach most of these sites and found no panic. `uri.rs:432` is in the link generator (local
input only). Collections that network input can grow are all bounded (pre-auth tables, pairing
sources ≤ 256, cache lists, `serving` ≤ 4, pulls); the unbounded ones are fed by local actions only
(SR2-11).

## 11. Fuzz coverage

Region and line coverage of each target's key files, over the corpus described under Method
(`llvm-cov report`, nightly toolchain, `-ignore-filename-regex` for std, the registry and `fuzz/`).
Files a target does not reach by design are left out.

| Target | Corpus | Key file: regions / lines covered | Uncovered security-relevant branches |
|---|---|---|---|
| `frame_decoder` | 162 (1 h) | `proto/src/frame.rs` 86.1 % / 85.2 % | the sticky `Failed` state on a second call after an error; `finish` at a frame boundary (both unit-tested) |
| `messages_roundtrip` | 1888 (1 h) | `proto/src/message.rs` 60.5 % / 62.0 % | encode-side helpers only; decode paths are covered |
| `control_reader` | 1185 (1 h) | `frame.rs` 86.1 % / 88.4 %; `message.rs` 63.0 % / 62.0 %; `validate.rs` 74.7 % / 74.7 %; `redact.rs` 65.9 % / 63.0 % | offer `ZeroHlc` and `DuplicateMime`, request `NonZeroOffset` (unit-tested in `nibble-sync/tests/receive.rs` and `tests/pull.rs`) |
| `pair_reader` | 562 (1 h) | `frame.rs` 86.1 % / 88.4 %; `validate.rs` pair checks reached except one branch | `PairCheckError::NameTooLong` (needs valid MAC and key lengths plus a > 64-byte name; unit-tested) |
| `stream_header_reader` | 355 (180 s) | `frame.rs` 82.1 % / 83.2 %; `message.rs` 41.2 % / 39.8 % | none beyond the framing branches above |
| `stream_rx` | 393 (180 s) | `transport/src/stream_rx.rs` 84.4 % / 83.7 %; `frame.rs` 59.0 % / 58.7 % | a malformed (frame-level) stream header → `Cancelled` (`stream_rx.rs:61`, `:283`); `PullFailure::TooLong` (`:202`) |
| `sync_offer` | 1927 (180 s) | `sync/src/receive.rs` 84.1 % / 85.5 %; `engine.rs` 77.3 % / 79.2 %; `validate.rs` 65.4 % / 63.7 % | `InlineTooLarge`, `NoTextRep`, `TooLarge`, `ContentHashMismatch`, and the post-pull checks 12–14 (`SameContent`, stale after data, applied after data): the target feeds offers only, never pulled data. All are unit-tested (`check_8_too_large`, `checks_12_to_14`) |
| `pairing_sm` | 1083 (180 s) | `core/src/pairing/responder.rs` 84.8 % / 88.6 %; `initiator.rs` 74.6 % / 79.8 %; `sim.rs` 96.0 % / 95.6 % | source-table eviction at 256 sources (`responder.rs:501`–`507`); `Busy`/`NoWindow` refusals inside `check_request` (`:638`–`648`); the initiator's second-line `WrongDevice` check (`initiator.rs:256`). All unit-tested |
| `pairing_uri` | 737 (180 s) | `crypto/src/uri.rs` 94.0 % / 93.6 % | `TooLong` (> 512 bytes, `uri.rs:303`): the short run never grew inputs that long. Covered by the `pairing-uri` vectors |
| `disc_instance` | 1550 (1 h) | `discovery/src/resolver.rs` 93.3 % / 94.8 %; `matcher.rs` 81.8 % / 83.3 %; `crypto/src/disc.rs` 81.7 % / 81.5 % | matcher `upsert`/`remove` (table invalidation) are not driven by the target |
| `cache_snapshot` | 3619 (1 h) | `discovery/src/cache.rs` 84.8 % / 85.5 %; `crypto/src/scope.rs` 73.7 % / 74.7 % | the reject path for a non-local address in `add_discovered`/`add_pairing` (`cache.rs:252`, `:282`): the harness generates only accepted addresses. Unit-tested (`local_scope_only_and_bound`); worth adding to the harness |

Summary: every target builds and runs, no crash or timeout. The parsers (framing, envelopes,
pairing messages, URI, mDNS instance) are at 82–94 % of their regions; the uncovered branches are
error returns that unit tests or vectors cover. The two harness gaps worth closing in a later fuzz
task: `cache_snapshot` should also generate non-local and unspecified addresses, and `sync_offer`
should feed pulled data so checks 12–14 run. The five 180 s corpora should be replaced by the
campaign's 1 h corpora when they are ready.

## 12. SR1 follow-through

Every SR1 finding marked resolved, with where the code implements it and a test.

| SR1 | Implemented in | Test |
|---|---|---|
| 01 strict keys | `crypto/src/identity.rs` (`from_bytes`, small order), `verify_strict` | `all_small_order_points_are_rejected`, `device-id` vectors |
| 02 no 0.5-RTT | `crypto/src/tls.rs` (`send_half_rtt_data = false`, no early data) | `no_resumption_and_no_early_data` |
| 04 user-started pairing, local `a` | `core/src/pairing/initiator.rs`, CLI `pair`; `PairDialError::NoLocalAddress` | `initiator_refuses_invalid_and_own_links`, `initiator_dial_failures_and_wrong_key` |
| 05 parallel dial, ≤ 2 pairing conns | `transport/src/manager.rs` `dial_pairing` (`JoinSet`), responder `max_connections` | `at_most_two_pairing_connections`, `responder_and_initiator_pair_in_memory` |
| 06 no renewal, 120 s | `responder.rs` (`expire`, SR2-02) | `expiry_after_120_s_without_renewal`, `expiry_is_enforced_without_a_tick`, `expired_window` |
| 07 never sync `nibble://pair` | `sync/src/policy.rs` `contains_pairing_uri`, `engine.rs:580` | `pairing_uri_detection`, `local_exclusions` |
| 08 URI address rules, 512 bytes | `crypto/src/uri.rs` parse and generator | `addresses`, `generator_shortens`, `pairing-uri` vectors |
| 09 transcript | `crypto/src/pairing.rs` | `wrong_mac_variants_are_auth_failed`, pairing vectors |
| 11 tag linkability | `discovery` (per-install port, `<tag>.local.` host) | documented only (09 §9.3) |
| 13 spoofed answers, backoff | `discovery/src/cache.rs`, `transport/src/dial.rs` | `spoofed_flood_cannot_evict_manual_or_proven`, `discovery_address_resets_backoff_once_per_minute` |
| 14 DKU repeat and rate | `discovery/src/matcher.rs`, `actor.rs` (≤ 1/s, clamp) | `repeat_after_overlap_does_not_resurrect_previous` |
| 16 no ALPN fallback | only `nibble/1`; no retry on `no_application_protocol` | `authorize` rejects unknown ALPNs (`window_config_needs_authorize`) |
| 17 handshake deadline | `transport/src/manager.rs`, `preauth.rs` | `stalled_handshake_is_abandoned_at_the_deadline`, `dial_side_handshake_deadline` |
| 18 credit before auth | `transport/src/config.rs`, raised in `session.rs` after `Hello` | `pre_auth_stream_limits_until_both_hellos`, `pairing_connection_limits_stay_small` |
| 19 local scope | `crypto/src/scope.rs`, `transport/src/socket.rs`, `cache.rs` | `non_local_sources_are_dropped_silently`, `non_local_addresses_are_never_dialed`, `local_scope_only_and_bound` |
| 20 `transfer_id` order, serve cap | `session.rs` (`serve`, `serve_counts`) | `origin_rejects_bad_request_order`, `each_item_is_served_at_most_three_times` |
| 22 Error rate, escaping | `session.rs` (`err_log`, 10/s send cap), `logsafe.rs` | `sent_errors_are_rate_limited`, `escapes_and_truncates`, `error_flood_is_absorbed` |
| 23 inbound filter (Linux part) | `socket.rs`, specific-address bind | `non_local_sources_are_dropped_silently`, `specific_address_rebind` (Android: M3.5) |
| 24 dedup | `transport/src/dial.rs` | the three `dedup_*` tests |
| 25 `UNPAIRED` close counts | `actor.rs:1576` (`had && PeerClosed(Unpaired)`) | `unpair_removes_both_sides`, `unpair_sends_unpair_then_closes` |
| 27 no hashes in logs | `proto/src/redact.rs`, all log sites (§9) | `debug_hides_payload_hashes_and_keys`, `debug_output_never_shows_content_or_hashes` |
| 28 `sensitive=1` | `sync/src/policy.rs:160`, `engine.rs:673` | `sensitive_items_need_both_opt_ins_and_are_never_queued`, `check_7_sensitive` |
| 31 text rep for checks | `sync/src/receive.rs` (`selected_rep`) | `check_2_structural`, `check_8_too_large` |

All resolved SR1 findings are implemented. The open SR1 findings (03 as decided by ADR 0010 #4,
10, 12, 15, 21, 23 Android, 26, 29, 30, 32, 33) are unchanged by M1 and not re-reviewed here,
except that the code follows ADR 0010 #4 for SR1-03 (`v1_failures_neither_consume_the_secret_nor_lock_out`).

## 13. ADR 0010 entries flagged for SR2

| # | Verdict |
|---|---|
| 27 window config + `authorize` | Sound. The ordering in §2 holds; `authorize` sits before any stream accept, and the tests close an unpinned session client during a window before any stream. Residual: SR2-03 (later handoff). |
| 43 authorize on every accept | Implemented as written. The third pairing connection is closed `PAIRING_FAILED` right after the handshake (`at_most_two_pairing_connections`). |
| 50 per-source pairing limit | Implemented as written (§5); the accepted DoS is as described. |
| 59 secrets and files | Implemented as written (§8). Residuals SR2-06, SR2-09, SR2-10 are low/info. |
| 61 `DiscoveryKeyUpdate` | ≤ 1/s per peer, deferred with the latest kept, `epoch_start` clamped to [e−1, e+2], malformed key → `Error{BAD_REQUEST}`. Sound: a peer cannot widen the overlap beyond the clamp. |
| 62 remote unpair trigger | Only an `Unpair` message or a `PeerClosed(UNPAIRED)` on a session that was established (`had`). TLS failures, discovery and network events never remove a peer. Sound. |
| 65 `loopback_dev` | Off by default (`api.rs:99`), set only by the CLI's developer flag and the testkit; it only adds loopback addresses to the cache and to links. Loopback is local scope anyway, so it opens nothing to the network. Sound; keep it out of release UIs. |

## Open questions for the user

1. **SR2-05: close on a generic envelope flood?** Recommended: yes. Add to 07 §7.2 that more than
   5× the sum of the per-type limits over 10 s of any envelopes closes `RATE_LIMITED`, and implement
   it next to the offer detector. Cost: one counter per session.
2. **SR2-04: cap the higher ID's dial deferral?** Recommended: yes, dial after grace + one handshake
   deadline even if an inbound handshake from the peer's IP is still in flight; add one sentence to
   03 §3.4.
3. **SR2-03 and SR2-06** need no decision, only work; recommended for the first M2 maintenance task.

## Follow-ups

- The READ_LOGS watcher (ADR 0006) and the portal restore token (ADR 0004) are not in code yet:
  review them after M3 and M2 respectively, or in SR3. The SR1-23 inbound filter is checked for
  Linux; the Android bind moves to M3.5.
- Fuzz: extend `cache_snapshot` with rejected addresses and `sync_offer` with pulled data;
  re-run coverage on the 1 h corpora of the second-batch targets.
