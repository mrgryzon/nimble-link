# 0008. S7: Android as a listener (foreground service, NsdManager, Doze, LNP)

- Status: accepted
- Date: 2026-12-10
- Related: M0.10, R11; docs/protocol/03 §3.1, 06;
  SR1-12, SR1-15, SR1-23; ADR 0002 (S3). Follow-ups: M3 (Android service), M0.8 (S5, unaffected)

## Context

Phone↔phone sync is direct (no relaying, fixed decision), so a phone must accept inbound QUIC and
advertise `_nibble._udp` like a PC. R11 asks whether that works under Doze, across Wi-Fi changes
and epoch renames, and at what cost. The S3 app already had one node that dials and accepts and a
bind hook for the Wi-Fi network; S7 moves it into a foreground service (FGS) and adds `NsdManager`
advertising. Pass criteria: inbound accepted within 10 s in Doze with the battery
exemption; discoverable within 10 s after a Wi-Fi reconnect; extra drain ≤ 1 %/h screen off.
Fallback: the phone dials out on wake/network events; phone↔phone "while at least one phone is
awake"; AP isolation is only diagnosed.

Everything below ran on **emulators** (x86_64, `ro.kernel.qemu=1`): API 37 (`emulator-5554`, sidecar
`nibble-emulator-37`) and API 30 (`emulator-5562`, sidecar `nibble-emulator-30`, started and removed
for this task). Emulator Doze is `dumpsys deviceidle force-idle`, which is not a real Doze measure
(no radio, no real idle maintenance windows, no OEM layer), and the emulator has no battery.
**Battery drain, overnight behaviour, OEM firewalls and real mDNS on a LAN are not measured.**

## Options considered

| Option | Pros | Cons |
|---|---|---|
| **FGS (`connectedDevice`) owns node + NSD registration** (chosen) | Process stays unfrozen and keeps its network in Doze (measured); one lifecycle; fits the R5 design (ADR 0002) | Persistent notification; needs `FOREGROUND_SERVICE_CONNECTED_DEVICE` plus a prerequisite permission; battery cost unmeasured |
| Activity-owned node (the S3 app) | Nothing extra | Process is cached then **frozen** when backgrounded: inbound dead even after Doze ends (measured) |
| Dial-only phone (listen only while the app is open) | No pre-auth surface or drain from listening | Phone↔phone only while one phone is in the foreground; PC→phone needs the phone to dial; this is the R11 fallback |
| Listener on the wildcard address, bound to the Wi-Fi *network* (S3 design) | Dual-stack, one socket, simple | Still accepts packets arriving on other interfaces (SR1-23, measured below) |
| Listener on the Wi-Fi interface *address* | Drops other interfaces (measured) | One address family per socket, rebind on every address change; v6 needs a design |
| Custom `AsyncUdpSocket` that drops datagrams whose destination address is not a Wi-Fi address | Dual-stack, one socket; enforcement in Rust | Not built here; needs quinn-udp's `dst_ip`; M1/M3 work |

## Evidence

Spike code: the S3 app, extended. Service `SpikeService` (type `connectedDevice`;
permissions `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_CONNECTED_DEVICE`,
`CHANGE_WIFI_MULTICAST_STATE`, `POST_NOTIFICATIONS`, `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`),
`SpikeController` reused unchanged, node bound to the Wi-Fi `Network` by the S3 hook,
`NsdAdvertiser` (`registerService` `_nibble._udp`, TXT `v=1`, instance name = `DiscoveryTag`, 06 §6.2,
re-registered on network change and at each epoch with random delay, new name first and old one
unregistered 2 s later), `NsdProbe` (self-browse), `START_STICKY` with persisted config. Tag
function checked against independently computed vectors (`DiscoveryTagTest`). Linux peer: `s3-echo`.
Emulator networking: a host port is forwarded with the console `redir`, run **inside the sidecar**
(the auth token is in its home), and a small UDP relay (`tools/udp-relay.py`) sits in front,
because the emulator answers from an unrelated host port, which quinn discards ("unrecognized
peer"). The relay is a test harness only.

### R11 pass criteria

| Criterion | Result on emulators | Verdict |
|---|---|---|
| Inbound accepted in Doze with exemption (≤ 10 s) | FGS, forced deep idle, screen off: 5/5 accepted at once (handshake 20 ms, wall 114–142 ms including process start); again after 3 min idle: handshake 88 ms. With `deviceidle whitelist +pkg`: 3/3. API 30 forced idle: 2/2. **The FGS alone is enough**: `dumpsys connectivity` shows the app's uid in the dozable firewall allow list while the FGS runs, and out of it for the Activity-only control. | pass on emulator; **real Doze pending** |
| Discoverable ≤ 10 s after Wi-Fi reconnect | Wi-Fi off: node stopped and registration removed within ~10 ms of `onLost`. Wi-Fi on: network available (the emulator needs 5–7 s), listener re-bound 5 ms later, inbound works then, `registerService` completes after **0.76–1.0 s** (API 37; 0.62–0.77 s API 30), self-browse sees the new record 10 ms later. Airplane mode off: registered 1.0 s after the network. Epoch rotation (30 s epochs): new name registered in 0.76–0.91 s, old unregistered 2 s later, the service is never absent. | pass on emulator; real-LAN discovery pending |
| Extra drain ≤ 1 %/h screen off | not measurable | pending (real phone) |

Measured details:

- Service start to listening: 5–34 ms after `onStartCommand` (library already loaded by the first
  UniFFI call). Inbound handshake from the host through the relay: 19–21 ms (88 ms first after a long
  idle); emulator→emulator through the relay: first 1003 ms (one lost first flight, a relay artefact),
  then 2.5–3.1 ms, echo ≤ 2 ms. Linux→API 30 emulator: 2/2. A dials B, B dials A, Linux dials A and B: all accepted.
- **Without FGS (Activity-owned node, backgrounded, screen off)**: inbound fails in forced idle
  (2/2), and **keeps failing after `unforce` and wake**: the cached process is frozen
  (`isFrozen=true`, `curProcState=15`), the socket's drop counter grows, until the Activity is
  brought back. So the FGS is required independently of Doze.
- Kill resilience: `pm revoke` of a runtime permission kills the process; the system restarted the
  service (`START_STICKY`, null intent) and it came back with the persisted config.
- Foreground-service type: `connectedDevice` started on API 30 and 37 with
  `CHANGE_WIFI_MULTICAST_STATE` as the prerequisite permission. No FGS timeout applies to this
  type. Not run: `POST_NOTIFICATIONS` denied on API 33+ (documented: the service runs, the
  notification is hidden).
- Battery-optimization exemption request: the intent opens
  `com.android.settings…RequestIgnoreBatteryOptimizations` on API 37 (dialog not accepted
  automatically). It made no difference to inbound on top of the FGS in this emulator.

### LNP, API 37, inbound (R11)

| `ACCESS_LOCAL_NETWORK` | Result |
|---|---|
| granted | listener up, `registerService` ok, inbound accepted |
| revoked | **`NsdManager.registerService` throws `SecurityException: Missing local network permission`** (nothing advertised); the QUIC listener still binds, but inbound datagrams are **dropped before the socket reads them** (the per-socket drop counter in `/proc/net/udp6` grows by one per retransmitted Initial; the peer times out) |

With the permission missing the phone is neither discoverable nor reachable, so a "no permission"
mode cannot listen or advertise (consistent with the fixed decision). The S3 finding stays: outbound
to an on-link address fails with `EPERM`.

### SR1-23: what a Wi-Fi-bound listener accepts

The emulator has two interfaces: `wlan0` (Wi-Fi, 10.0.2.16) and `eth0` (the emulated mobile
network, 10.0.2.15). The only way in from the host is the console `redir`, which delivers to `eth0`.

| Listener | Datagram arriving on `eth0` (mobile) |
|---|---|
| `[::]:port`, socket bound with `android_setsocknetwork(Wi-Fi)` (the S3 design) | **accepted**, handshake completes (interface counters: `eth0` rx up, replies leave on `wlan0`) |
| `10.0.2.16:port` (the Wi-Fi address; extra `bind_addr=wifi`) | **not delivered** (one dial and one probe datagram got no answer; `eth0` tx rose by 9 packets, presumably ICMP errors) |

Answer: binding to the Wi-Fi **network** only steers outgoing routing; it does **not** stop the
socket from receiving on other interfaces. Not testable here: the Wi-Fi interface as an inbound
path (the host cannot reach `wlan0`), a global IPv6 address on a real cellular link, and a VPN
interface. The local-scope filter (03 §3.1, SR1-19) is the only other line of defence.

### SR1-15: what NsdManager registers

- API 37 (Java `MdnsAdvertiser`, `dumpsys servicediscovery`): `hostname: null` is passed, the
  system picks one: **`Android_1T6BWRN6.local`** (`Android_` + 8 base32 characters, no user name,
  no model). It stayed the same across all rotations, Wi-Fi and airplane toggles, service and app
  process restarts in this boot. Whether it changes per boot or per install could not be tested (no
  emulator reboot). So within a boot an observer links consecutive tags by host name, as by IP
  and MAC. Addresses published: IPv4 plus link-local and a `fec0::` ULA-like address.
- With `setNetwork` the record is advertised on that network's interface only
  (`MdnsAdvertiser.wlan0`). **`NsdServiceInfo.setNetwork`/`getNetwork` need API 34 or T extension 3**,
  `registerServiceInfoCallback` T ext 7, `getHostname` T ext 17 (lint-enforced). **On API 30–32
  (minSdk is 30) registration is on all networks**, so it cannot be restricted to the Wi-Fi
  network (hotspot or Wi-Fi Direct interfaces too).
- API 30: the host name cannot be read; the old `resolveService` returned only `10.0.2.16`,
  failing twice with error 3 (`FAILURE_ALREADY_ACTIVE`) before succeeding. TXT `v=1` came through.
- `NsdService` holds the system multicast lock only while a discovery is active; advertising
  needs none. Whether Wi-Fi multicast filtering hides the phone in screen-off/Doze on a real
  access point is a real-device question (extra `multicast_lock` exists for it).
- `onServiceRegistered` does not report the network; track it yourself. A conflict rename would
  show as a different `serviceName` there (not provoked).

## Decision

**Provisional go: the phone listens and advertises from a `connectedDevice` foreground service.**

1. The node, its Wi-Fi binding and the `NsdManager` registration live in the FGS, never in an
   Activity (an Activity-owned listener is frozen in the background regardless of Doze).
2. Rebind the node and re-register on every Wi-Fi network change; compare network handles; stop
   listening and advertising when there is no Wi-Fi; re-register at each epoch (new name first).
3. Do not treat the Wi-Fi network binding as an ingress filter (SR1-23). Before M3 closes, drop
   datagrams whose destination address is not one of the Wi-Fi network's addresses, preferably in
   Rust by a custom `AsyncUdpSocket` over quinn-udp's `dst_ip` (dual-stack, one socket), otherwise
   bind the Wi-Fi addresses and rebind on address change. 03 §3.1's "bound to the Wi-Fi network"
   should say this explicitly.
4. Treat `SecurityException` from `registerService` as "local network permission missing" and
   surface it (the S3 `EPERM` probe covers outbound).
5. On API 30–32 advertising is on all interfaces; decide with SR1-12 (advertise only on known
   networks) whether to accept that or not advertise there.
6. Request the battery exemption optionally (settings screen), not as a requirement; the FGS
   already keeps the network in emulator Doze. Whether it matters on real OEM builds is open.

R11's fallback is **not triggered by the emulator evidence**, but the evidence is weak on exactly
the points R11 is about (real Doze, real radio, OEM). The decision stays provisional.

**Note (M3.5, 2026-12-30):** decisions 2–5 are in the app. The node listens on the Wi-Fi network's address
only (the address bind, not a destination filter; one address family) and its socket is also bound to the
network; on a change of network or address the core is stopped and started again, and without Wi-Fi it is
stopped, so a phone that is itself the hotspot only waits. Names are registered new first, old after. A
missing permission is not retried until it is granted, and the app does not browse without it: Android 17
treats such a browse as a request for its service picker. API 30–32 advertise on all networks.

**Measured with the app (M3.11, 2026-12-31),** on the API 37 and API 30 emulators: sync on, screen off,
`dumpsys battery unplug`, `dumpsys deviceidle force-idle` (`get deep` = IDLE), with a `nibble --kind phone` peer
standing in for the PC, so that the PC side dials (the phone logs "accepted"). Times run from the action to the
phone's `APPLIED` ack; the clip was also read back from the clipboard.

| Forced Doze | Not on the battery whitelist | On it |
|---|---|---|
| Connected peer sends, at once and after 10 min | 2–43 ms | 2–5 ms |
| Peer restarted, dials in and sends, at once and after 10 min (≤ 10 s) | 3.2–4.1 s | 3.4–4.0 s |

The restart times include the dial rule's grace period and the start of the peer. To get inbound through the
emulator's NAT: `adb root`; in the emulator, `iptables -t nat -A PREROUTING -i eth0 -p udp --dport <port> -j DNAT
--to-destination 10.0.2.16:<port>` (the Wi-Fi address); `adb emu redir add udp:<host port>:<port>`; and
the spike's `udp-relay.py` in front of the host port. The peer dials the relay with `--manual`. Undo with
`iptables -D`, `redir del`, `deviceidle unforce` and `battery reset`. This says nothing about real Doze, radios or OEMs.

## Fallback

If real phones fail the criteria (inbound not accepted ≤ 10 s in Doze with exemption, or not
discoverable ≤ 10 s after reconnect, or drain > 1 %/h): the phone becomes **dial-out** on wake,
network-change and user events, using the dial rule's grace period so the higher ID dials too;
it keeps the listener only while the screen is on or the app is open. Phone↔phone is then
documented as "while at least one phone is awake". AP/client isolation stays without a fallback
(no relay): detect it (dials time out on-link with no `EPERM`, peers visible via mDNS but
unreachable) and explain it in diagnostics.

## Consequences

- M3: Android service per the decision list above; the `SpikeService` structure (mutex-serialised
  restarts, advertiser with `update(port, network)`, sticky restart from persisted config) can be
  carried over. The emulator part of R11 is done.
- Spec: 03 §3.1 (ingress filtering on Android, SR1-23); 06 §6.6 (NSD requirements: T ext 3 for
  per-network registration, `SecurityException` without LNP, Doze unverified becomes "FGS keeps it
  working on emulators"); 09 §9.3 item 2 (Android host name `Android_<8 chars>`, stable within a
  boot, advertised on Wi-Fi only from API 34 / T ext 3).
- NSD picker (ADR 0002): **no closer to decided.** What S7 adds: without the permission the
  phone cannot register or receive, so a "PC-only" mode must not listen or advertise (as planned);
  the picker's outbound coverage still needs the real-phone (or bridged networking) test in ADR 0002.
- ADR 0002 stays valid. Its check of inbound connections to the phone is done here; the
  "redir refused" problem is solved by running the console command inside the sidecar plus a relay.
- The spike's `device_id_vectors` test failed on this branch after the SR1 change added
  `invalid_key` vectors (the spike has no point validation); it now skips those. Key validation is
  `nibble-crypto`'s job (M1, SR1-01).

## Pending verification

The rules in CONTRIBUTING.md, "Android devices", apply; use a designated test phone and, for the
OEM check, one with One UI or HyperOS. Service: `am start ... --es fgs start` as in the README.

1. **Real Doze and overnight** (≥ 8 h, screen off, charger and battery): a PC dials every 5 min;
   success rate per hour, wake-to-first-echo latency (pass ≤ 10 s, 10 repeats after `deviceidle
   force-idle`/`unforce`), FGS only vs FGS + exemption, and **battery drain vs a dial-only build**
   (pass: extra ≤ 1 %/h). Also with the listener plus 4 sessions.
2. **OEM firewall/"network protection"** on the One UI or HyperOS phone: inbound UDP with the screen
   off, after Wi-Fi roaming, after the OEM's "put unused apps to sleep".
3. **Guest network with client isolation**: PC and phone on it; check what the diagnostic can tell
   (mDNS result without a reachable peer; on-link timeouts without `EPERM`).
4. **Real-LAN discoverability**: `avahi-browse -rt _nibble._udp` from a PC while the phone is awake,
   screen off, and in Doze (with and without `multicast_lock`); the host name over several reboots
   (SR1-15) and its format on One UI; registration across API 31–36 (only 30 and 37 were run).
5. **SR1-23 on real hardware**: a global IPv6 address on cellular, a VPN interface, a hotspot
   or Wi-Fi Direct interface up at the same time (what the listener and the registration expose);
   confirm the chosen ingress filter.
6. `POST_NOTIFICATIONS` denied (API 33+) with the service started from the foreground; accepting the
   battery-exemption dialog; multicast lock effect; service start from the background (an FGS
   start from the background is restricted on API 31+, so the real trigger path needs checking).
7. Wi-Fi interface as an inbound path (the emulator could only be reached over its mobile interface).
