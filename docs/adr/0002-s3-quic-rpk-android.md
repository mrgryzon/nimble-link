# 0002. S3: quinn + rustls (aws-lc-rs) raw public keys on Android, UniFFI lifecycle

- Status: accepted
- Date: 2026-12-10
- Related: M0.5, R3, R5; docs/protocol/01, 03;
  ADR 0001. Follow-ups: M0.8 (S5), M0.10 (S7)

## Context

The transport is fixed: QUIC + TLS 1.3 with quinn and rustls (aws-lc-rs provider), mutually
pinned Ed25519 raw public keys (RFC 7250), shared Rust core reached from Kotlin through UniFFI
0.32. Two risks had to be retired before M1 and M3 build on that:

- **R3:** does mutual RPK actually work through quinn, does the stack cross-compile for
  arm64-v8a and x86_64 with the pinned NDK r27d, how big is it in the APK (< 8 MB per ABI), can
  the socket be bound to the Wi-Fi `Network` handed over from Kotlin, and how does it behave
  under Doze and Local Network Protection (LNP, API 37)?
- **R5:** UniFFI async and cancellation, callbacks from Rust threads, JNA overhead, and
  lifecycle (start/stop, process death, FGS restart) without ANRs, deadlocks or leaks.

The dev container has no KVM. During the spike an API 37 x86_64 emulator (`sdk_gphone64_x86_64`,
`ro.kernel.qemu=1`, serial `emulator-5554`, run in a sidecar container by another task) became
available; the API 37 checks below were run on it. Everything else that needs Android at run
time is specified as a procedure under "Pending verification".

## Options considered

| Option | Pros | Cons |
|---|---|---|
| **quinn 0.11 + rustls 0.23 (aws-lc-rs) + RFC 7250 raw keys both ways** (fixed decision, tested here) | Spec as written (01 §1.2, 03 §3.2): no X.509 parsing; post-quantum hybrid key exchange (X25519MLKEM768); rustls has first-class RPK support (`AlwaysResolves*RawPublicKeys`, `requires_raw_public_keys`) | aws-lc-sys is a large C build (cmake, NDK clang) and most of the binary size; one more native dependency for reproducible builds (S5) |
| quinn + rustls with the `ring` provider + RPK | Smaller, simpler C/asm build; long reproducibility track record | No ML-KEM in the ring provider, so the key exchange falls back to X25519 only (allowed by 03 §3.2, but no PQ); rustls is deprecating `ring` as default |
| quinn + rustls + minimal self-signed X.509 pinned by SPKI | Works with any TLS stack, no RFC 7250 needed | Contradicts 01 §1.2 ("X.509 certificates are never sent or parsed"), adds an X.509 parser to the pre-auth surface |
| R5: UniFFI 0.32 proc-macros, one callback interface, owned runtime | Generated bindings, Kotlin `suspend` for short calls, no hand-written JNI | JNA call overhead (irrelevant at clipboard rates), no built-in cancellation, JNA attach/detach behaviour to manage |
| R5: hand-written jni-rs bridge for the hot calls | ~25× cheaper calls, no JNA runtime | Boilerplate and `unsafe` in our code; only worth it if JNA shows up in measurements |

## Evidence

**Setup.** Dev container (Debian 13), rustc 1.100.1, cargo-ndk 4.1.2, NDK r27d
(Pkg.Revision 27.3.13750724), JDK 21, Gradle 9.9.4, AGP 9.5.3 (built-in Kotlin), compileSdk and
targetSdk 37, minSdk 30. Crates: quinn 0.11.12, quinn-proto 0.11.19, quinn-udp 0.5.16, rustls
0.23.48, aws-lc-rs 1.19.0, aws-lc-sys 0.47.0, tokio 1.54.1, socket2 0.6.5, uniffi 0.32.2.
Android libraries: JNA 5.17.0 (aar), kotlinx-coroutines 1.10.2.

### Raw public keys through quinn (R3): works, no fallback needed

rustls 0.23 RPK works through quinn unchanged. Both verifiers return
`requires_raw_public_keys() = true`, both sides present their key with
`AlwaysResolves{Client,Server}RawPublicKeys`, and quinn hands the peer's 44-byte SPKI back
through `Connection::peer_identity()` (a `Vec<CertificateDer>` with one entry). The X.509
fallback is **not** used.

Profile as configured: TLS 1.3 only; suites AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305; key
exchange X25519MLKEM768 then X25519 only; Ed25519 signatures only (verifier table restricted
to `ED25519`); ALPN `nibble/1`; `enable_sni = false`; no early data; `Resumption::disabled()` on
the client, `send_tls13_tickets = 0` and `NoServerSessionStorage` on the server; transport
parameters from 03 §3.2 (idle 300 s, 4 bidi, 16 uni, 1 MiB stream / 8 MiB connection windows,
keep-alive 25 s, `max_datagram_frame_size` 1200). quinn does not expose which key-exchange
group was negotiated, so "X25519MLKEM768 in use" is configured but not observed.

Linux↔Linux tests (`quic/tests/handshake.rs`, loopback, all pass; QUIC code = 0x100 + TLS alert):

| Case | Result |
|---|---|
| Mutual pinned keys, echo 40 kB and 0 B; peer key from TLS; no SNI sent | connects, echo OK |
| Dial and accept share one socket (03 §3.1): server sees the client's listening port; reverse dial works | OK |
| Server answers with an unpinned key (twice) | client aborts, `bad_certificate` (0x12a); then the right server still works |
| Client key not in the server's pin set (twice) | `bad_certificate` (0x12a) on the client's first stream; server reports 2 rejections, 0 accepts; pinned client still works |
| Client presents the server's own key (even if pinned) | `bad_certificate` (0x12a) |
| Client offers `nibble/2`, `nibble-pair/1`, `h3` | `no_application_protocol` (0x178) |
| Client sends no ALPN extension | `no_application_protocol` (0x178): rustls enforces ALPN in QUIC mode |
| Client without a key (`with_no_client_auth`) | `handshake_failure` (0x128) at certificate-type negotiation |
| 0-RTT | `into_0rtt()` always fails (no ticket ever issued); two full handshakes in a row |

Plus unit tests: strict SPKI parsing (wrong length, Ed448 OID, empty), verifiers never mutate
pins, the failure-to-alert mapping, the RFC 8032 seed → public key, and all vectors in
`testvectors/device-id.json` (including the three `invalid_length` cases).

With TLS 1.3 the client finishes its side before the server has checked the client key, so a
client-key rejection surfaces on the client as a closed connection on its first stream, not
as a failed `connect`. M1 code must treat "closed with 0x12a right after connect" as a pin
failure.

CLI peer timings (release build, loopback, 24-core host; not representative of a phone):
first handshake 35 ms (cold: provider init, ML-KEM key generation), then 0.7–1.0 ms per full
handshake; 1 KiB echo 0.2–1.1 ms.

### Cross-compilation and size (R3): passes

`cargo ndk -t arm64-v8a -t x86_64 --platform 30 build --release --locked` builds aws-lc-sys
with cmake and the NDK clang out of the box (no Go, no NASM, no bindgen); about 40 s cold for
both ABIs on 24 cores. Gradle drives it (`cargoNdk` and `uniffiBindgen` tasks in the app). AGP
strips the libraries when packaging with the NDK from `ndkVersion`; cargo-ndk 4.1.2 does not
strip, and uniffi-bindgen reads the unstripped host library.

Release profile: `opt-level = 3`, fat LTO, `codegen-units = 1`, `panic = "unwind"`.
Sizes in bytes (MB = 10^6 bytes; the pass criterion is 8 MB):

| | arm64-v8a | x86_64 |
|---|---|---|
| `libs3_ffi.so` unstripped (has aws-lc debug info) | 9,493,320 | 10,208,168 |
| `libs3_ffi.so` stripped, as packaged in the APK | 4,190,280 | 5,286,880 |
| ... gzip -9 (rough download size) | 1,983,017 | 2,089,969 |
| `libjnidispatch.so` (JNA) | 165,992 | 116,904 |
| APK `rust` flavor, release (no R8) | 7,890,956 | 8,938,398 |
| APK `baseline` flavor, release (no R8) | 2,099,586 | 2,099,586 |
| **Delta, release (no R8)** | **5,791,370 (5.8 MB)** | **6,838,812 (6.8 MB)** |
| APK `rust`, minified (R8, JNA and bindings kept) | 4,777,725 | 5,825,167 |
| APK `baseline`, minified | 17,838 | 17,838 |
| **Delta, minified** | **4,759,887 (4.8 MB)** | **5,807,329 (5.8 MB)** |

The libraries are stored uncompressed and page-aligned (minSdk ≥ 23 default), so they count
in full in the APK. Without R8 the delta also contains about 1.4 MB of dex (coroutines, JNA,
the generated bindings); the baseline's 2 MB dex is the Kotlin stdlib. Bit-for-bit
reproducibility is S5's question (M0.8) and was not measured here.

Optimising the Rust code for size instead (`opt-level` applies to the cc-built aws-lc too),
stripped library: `s`: 3,018,440 / 3,480,008; `z`: 2,970,696 / 3,505,040 (arm64 / x86_64).
That saves 1.2–1.8 MB per ABI at an unmeasured speed cost; not adopted here.

(Sizes are from the final spike code, which includes the `udp_send_probe` diagnostic; the
first build without it was 2–7 kB smaller per ABI.)

Rough symbol breakdown of the arm64 library: about 1.4 MB C (aws-lc), 320 KB rustls, 250 KB
quinn-proto, 120 KB tokio, 60 KB UniFFI + wrapper; the rest is std/core and read-only data.

### Network binding (R3): implemented, run on API 37

`s3_quic::socket::bind_udp(addr, hook)` creates the UDP socket with socket2, runs the hook on
the unbound socket, binds (dual-stack for `[::]`), and the quinn `Endpoint` is built from that
`std::net::UdpSocket` (`Endpoint::new`). On Android the hook calls
`android_setsocknetwork(net_handle, fd)` (libandroid, API 23+, linked directly since minSdk is
30) with `Network.getNetworkHandle()` from Kotlin (`NodeConfig.networkHandle`, a `ULong`). A
failing hook fails `start`; there is no silent fallback to an unbound socket. The app tracks the
Wi-Fi network with a `NetworkCallback` and rebinds (stop + start) on change. This FFI block is
the only hand-written `unsafe` in the spike (two calls, commented).

`android_getnetworkblockedreason` is **not** in the NDK r27d headers. The spike only checks at
run time whether libandroid exports it (`dlsym`: present on API 37); calling it needs its exact
signature from an NDK with API 37 headers. For diagnostics, `udp_send_probe` (one `send_to`
from a socket bound like the endpoint's) reports the OS error instead.

Linux tests: the hook runs exactly once, on the unbound socket, with the fd that ends up in
the endpoint; a failing hook aborts; passing a network handle off Android fails `start`
cleanly (no `Started` event, not running).

### UniFFI lifecycle (R5): design holds on Linux

Design: the node owns a 2-worker tokio runtime; exports are either synchronous and
non-blocking (`dial` returns an operation ID, `cancel`, `isRunning`, `info`) or short `async`
calls with an internal timeout (`start`, `stop`, `dialAndEcho`; at most 30 s). Async exports
wait only on `tokio::sync::oneshot`, so they work on Kotlin's executor. All events go through
one callback interface, delivered in order from one dedicated `s3-events` thread, never from a
tokio worker and never while a lock is held. `dialAndEcho` aborts its Rust task when its future
is dropped (which is what UniFFI does on coroutine cancellation: the generated
`uniffiRustCallAsync` frees the Rust future in `finally`). `start`/`stop` complete even if the
caller gives up, so the state stays consistent. `Drop` never blocks (`shutdown_background`) and
does not join the event thread, so the last reference can go away anywhere.

Rust tests (`ffi/tests/lifecycle.rs`, async calls driven by `futures::executor::block_on`,
each under a 30 s deadlock watchdog; 15 of 15 consecutive nextest runs of the spike tests
passed; with the later leak test there are 35): start/stop ×50 with idempotent start and stop; 8 threads × 20 random start/stop
(events still strictly alternate); `cancel` while connecting (endpoint reference released);
dropping the `dialAndEcho` future while connecting aborts the task; internal timeout returns
within 3 s; `stop` cancels pending dials and reports them; dropping the node while connecting
returns in < 500 ms and the event thread then releases the listener; dropping inside a tokio
runtime does not panic; a listener that calls `stop()`/`start()` synchronously from the
callback does not deadlock; dropping the last reference from inside a callback works; a
panicking callback loses only that event; bad arguments are errors, not panics.
`ffi/tests/leak.rs` (counting allocator): live heap bytes flat over 3,000 start/stop cycles.

JVM tests through the **generated Kotlin bindings and JNA** (`testRustDebugUnitTest`, host
library): 25 start/stop cycles plus echo; a wrong key surfaces as
`SpikeException.Dial(quicCode = 0x12a)`; cancelling the coroutine of a dial to a black hole
completes in < 1 s and the node stops cleanly afterwards; `runBlocking { stop() }` inside the
Kotlin callback completes; 8 nodes start/stop concurrently. All 5 pass.

JNA findings for M3:
- By default JNA attaches and detaches a native thread around **every** callback (a new
  `java.lang.Thread` per event). The listener calls `Native.detach(false)` so the long-lived
  event thread stays attached; JNA detaches it when the thread exits.
- Without that, a nested callback (UniFFI's future continuation, run synchronously when a
  listener calls a `suspend` export via `runBlocking`) makes JNA print "could not detach
  thread". With `detach(false)` the message is gone.
- On the JVM the Rust thread shows up as `Thread-N`, not `s3-events`.
- The listener must not hold a strong reference to the node (a Kotlin↔Rust cycle that no
  garbage collector can see); the app uses a weak reference to the Activity and calls
  `close()` in `onDestroy`.

### Emulator run, API 37 x86_64 (R3, R5)

Setup: debug `rust` APK (x86_64) on `emulator-5554` (Android 17, API 37, targetSdk 37), the
`s3-echo serve` peer in the dev container (host networking). From the emulator, the peer is
reachable as `10.0.2.2` (on-link in the emulator's 10.0.2.0/24 user-mode network) and as the
host's LAN address (shown here as `192.0.2.77`; routed through the emulator's gateway). The app was
uninstalled afterwards; the emulator was not restarted or reconfigured.

| Check | Result |
|---|---|
| `libs3_ffi.so` loads via JNA; UniFFI calls work | yes |
| Socket bound to the Wi-Fi network (`android_setsocknetwork` with `getNetworkHandle()`) | `started on [::]:<port> bound=true (handle=432902426637)`; dials work through it |
| Mutual RPK dial + echo to `10.0.2.2:47000`, permission granted, 20 cold launches | 20/20; handshake 21.8 / 37.5 / 50.6 ms (min / median / max), echo 1–6 ms |
| Same to `192.0.2.77:47000` | works (handshake 39–141 ms) |
| Peer pinned with a wrong key | `Dial(quicCode = 298)` = 0x12a `bad_certificate`, `NotValidForName` |
| `android_getnetworkblockedreason` exported by libandroid on API 37 | yes (`dlsym`; not called, see below) |
| **LNP, `ACCESS_LOCAL_NETWORK` revoked** (`pm revoke`), dial `10.0.2.2` | blocked: our UDP probe's `send_to` fails with **`EPERM` (os error 1)**; the QUIC dial ends as `Timeout` after the 10 s dial timeout (quinn does not surface the `EPERM`); no crash |
| LNP revoked, dial `192.0.2.77` (not on-link) | **not blocked**: probe `ok`, handshake succeeds |
| LNP granted (`pm grant` or the in-app request) | `10.0.2.2` works again: probe `ok`, echo ok |
| Permission state | `ACCESS_LOCAL_NETWORK` declared, `granted=false` at install, runtime grant works |
| 500 / 4,000 / 8,000 stop+start cycles in one process (events not logged) | 1.1 / 3.6 / 5.6 s total (~0.7 ms per cycle); native heap 11.7 / 12.4 / 12.3 MB, Java heap ~10–12 MB, 28–30 threads, 157–158 fds: **flat, no leak** |
| Same with every event appended to the on-screen log | native heap grows ~15 kB per cycle: the growing `TextView`, not the node (confirmed by the quiet run and by a Linux counting-allocator test, `ffi/tests/leak.rs`) |
| `kill -9` during a pending dial, relaunch, dial | 5/5 clean starts and echoes |
| `am force-stop` during a tight start/stop loop, relaunch, dial | 5/5 clean |
| ANRs (`dumpsys activity`, logcat), crash buffer | none |
| StrictMode (debug build, `detectAll`) on the main thread | 10 disk-read violations per launch, all at startup: the spike's identity file read and the **first UniFFI call** (JNA library and class loading, ~100 ms). None from `isRunning`, `dial`, `cancel`, `info`, or the async calls |

Two app bugs found on the emulator and fixed: the initial `NetworkCallback.onAvailable`
right after registration was treated as a network change and restarted the node under a
pending dial; and the bound handle was recorded only after `start` resumed, so the same race
hit when Rust had already started. Lesson for M3: compare network handles, not events, and
record state before awaiting.

Interpretation of the LNP result: on this image LNP blocks the on-link destination and lets the
routed one through, so "local network" means the network's own subnets (as the Android docs
describe it), not "any private address". On a real Wi-Fi LAN the PC is on-link, so the
permission is required, as planned. Detection works without `android_getnetworkblockedreason`:
an `EPERM` from a plain `send_to` on a socket bound to the same network is unambiguous.

### Licences

`cargo deny check licenses bans` on the spike with the repository's `deny.toml`:
**licenses ok, bans ok** (one warning: two `syn` versions). aws-lc-sys 0.47.0 declares
`ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)`,
no `OpenSSL`; aws-lc-rs 1.19.0 `ISC AND (Apache-2.0 OR ISC)`; quinn, quinn-proto, quinn-udp
`MIT OR Apache-2.0`; rustls `Apache-2.0 OR ISC OR MIT`; uniffi `MPL-2.0`. All are on the allow
list. `check advisories sources` also passes, against the advisory database of 2026-12-10:
the 2026 quinn-proto advisories (RUSTSEC-2026-0338/0339/0341/0343/0523/0524) are patched in
0.11.19, and quinn-udp RUSTSEC-2026-0538 in 0.5.16. The unconfirmed 2026-12-02 report of
RangeSet memory growth through 0.11.19 is not in the database yet (R8).

## Decision

**Provisional go** for quinn 0.11 + rustls 0.23 with the aws-lc-rs provider and RFC 7250 raw
public keys in both directions, the pin-verifier design above, a socket we bind ourselves (with
a bind hook for `android_setsocknetwork`), and the UniFFI 0.32 design above (owned
runtime, one callback interface on one dispatcher thread, non-blocking or short-async
exports, abort-on-drop for cancellation).

Measured here: RPK through quinn (pass), cross-compilation for both ABIs with NDK r27d (pass),
APK delta per ABI 5.8 / 6.8 MB without R8 and 4.8 / 5.8 MB with R8 (pass, < 8 MB), Linux
lifecycle behaviour (pass), licences (pass), and on the API 37 emulator: outbound "connects"
through the Wi-Fi-bound socket (pass), LNP blocks without `ACCESS_LOCAL_NETWORK` and works with
it, detectable as `EPERM` (pass), R5 no ANR / clean restart after process death / no leaks over
8,000 cycles (pass). Still unmeasured: API 30/33/35/36, inbound to the phone, "reconnects after
Doze within 10 s of wake" (needs M0.10's FGS and the test phone), and the NSD picker question
(Pending verification). Those
decide final acceptance.

## Fallback

- **`ring` provider** if aws-lc-sys breaks the Android or F-Droid build, makes S5
  non-reproducible for reasons we cannot fix, or regresses its licence (cargo-deny fails on
  `OpenSSL`). Consequence: key exchange X25519 only (no ML-KEM), which 03 §3.2 allows.
- **Self-signed X.509 pinned by SPKI** only if a future quinn/rustls release breaks RFC 7250.
  Not needed now; it would need a spec change (01 §1.2).
- **R5:** if device runs show ANRs, deadlocks or leaks traceable to UniFFI/JNA, first reduce the
  async exports to sync-enqueue + events (the `dial`/`cancel` pattern already works), then a
  hand-written jni-rs bridge for the few hot calls.

## Consequences

- `nibble-crypto` takes over the verifier design: exact 44-byte SPKI parse, Ed25519 only,
  read-only `PinLookup`, own-key rejection, failures mapped to `bad_certificate` via
  `CertificateError::NotValidForName` (rustls maps `BadEncoding` and `NotValidForName` to
  `bad_certificate`; `ApplicationVerificationFailure` would give `access_denied`), logs with
  device IDs only.
- `nibble-transport` builds its endpoint from a socket it binds itself, with the hook; dials
  need their own handshake timeout (quinn's is the 300 s idle timeout; the spike uses 10 s).
  It must also treat a 0x12a close right after connect as a client-key pin failure.
- `nibble-ffi` follows the R5 design. The Kotlin facade calls `Native.detach(false)` in the
  listener, never lets the listener reference the core, and closes the core explicitly.
- LNP diagnostics need their own detection: quinn does not surface `EPERM` from `sendmsg`, so
  a blocked dial looks like a handshake timeout. On a dial timeout, `nibble-transport` (or the
  Android diagnostics) sends one probe datagram from a socket bound to the same network and
  reports "local network permission missing" on `EPERM`; `android_getnetworkblockedreason`
  can replace it once the NDK pin has API 37 headers.
- Android: make the first UniFFI call (JNA library load, ~100 ms of disk reads) off the main
  thread, e.g. when the service starts. Decide on rebinding by comparing network handles, and
  record state before awaiting an async export.
- The release profile (`codegen-units = 1`, LTO, unwind) and the Gradle tasks are inputs for
  S5. Whether to use `opt-level = "s"` and R8 in the real app is decided in M3/M5.

## Pending verification

The rules in CONTRIBUTING.md, "Android devices", apply to every step: `adb devices -l`, check the
serial and `ro.kernel.qemu` (or that it is a designated test device), always `adb -s <serial>`.
Use the `rust` debug APK for the right ABI. "Peer" is `s3-echo` on
the host. Done on the API 37 emulator and recorded above: outbound dial and echo,
wrong key, Wi-Fi binding, LNP outbound with and without the permission, start/stop stress and
leaks, process kill, ANR and StrictMode checks.

1. **Emulator matrix: API 30, 33, 35, 36 (x86_64).** Repeat the API 37 run for each image:
   1. `s3-echo serve pc.key '[::]:47000' <app-pk>` (the app logs its key under tag `S3`), then
      `am start -S ... --es peer_addr 10.0.2.2:47000 --es peer_pk <pc-pk> --ez autodial true`,
      20 times. Expect `bound=true` and `echo ok`. API 30 images may lack a Wi-Fi network: then
      record `handle=null` and repeat with the bind checkbox off.
   2. Wrong key: expect `quicCode=298`.
   3. `--ei restarts 4000 --ez quiet true`, then `dumpsys meminfo <pid>`: native heap flat.
   4. On API ≤ 36 the permission is implicit: `udp probe … ok` without any grant.
2. **`android_getnetworkblockedreason`.** With an NDK whose headers declare it, add the call to
   `socket::android` and record the reason with and without the permission. Moving past NDK
   r27d affects the S5 pin, so that is the user's call; the `EPERM` probe covers detection
   until then.
3. **Doze and overnight (a Samsung phone with One UI).** Needs the foreground service
   from M0.10 (the S3 app is Activity-only); run it there, in two configurations: FGS only, and
   FGS + battery-optimisation exemption (`adb -s <serial> shell dumpsys deviceidle whitelist
   +io.github.mrgryzon.nibble.s3`).
   1. Short: connect, screen off, `dumpsys deviceidle force-idle`, wait 5 min, `dumpsys
      deviceidle unforce` + `input keyevent KEYCODE_WAKEUP`; measure the time from wake to the
      first successful echo (app log timestamps). **Pass: ≤ 10 s.** Repeat 10×.
   2. Overnight (≥ 8 h, screen off, on the charger and once on battery): the PC dials every 5 min;
      record the success rate per hour, reconnect latency after wake, and battery drain.
4. **R5 leftovers.** Rotate the screen 20× on an emulator you may reconfigure (the sidecar one
   was not ours to rotate) and check, with `am dumpheap <pid> /data/local/tmp/s3.hprof`, that
   exactly one `SpikeNode` and one listener stay alive; repeat process-kill and restart checks
   on that phone.
5. **Does the NSD picker grant (`DiscoveryRequest.FLAG_SHOW_PICKER`) cover
   outbound QUIC to the picked PC? Undecided.** The test: on API 37 with `ACCESS_LOCAL_NETWORK`
   denied, the PC advertises `_nibble._udp` (S6's mdns-sd advertiser or `avahi-publish`); the
   app browses with `FLAG_SHOW_PICKER`, the user picks the PC, and the app dials QUIC (UDP) to a
   host address of the picked service on `NsdServiceInfo.getNetwork()`, with the socket bound
   to that network. Check that it handshakes; that `udp_send_probe` to an *unpicked* on-link
   address still gets `EPERM`; that inbound from that PC is still blocked; and that the grant
   survives a reboot. Outbound QUIC works → the post-MVP "PC-only" mode is viable; otherwise
   drop it and keep the permission required. The app needs a picker browse added (natural next
   to M0.10's NSD work). The PC must be on-link for the test to mean anything (a routed address
   is not blocked at all, see above), and host mDNS does not reach an emulator through its
   user-mode network, so this runs on a real phone with Android 17 or an emulator with
   bridged networking.
