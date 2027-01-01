# 0014. QUIC inside TCP where UDP is blocked

- Status: accepted
- Date: 2026-12-31
- Related: M7, 03 §3.9, ADR 0002; replaces the earlier idea of "TCP + TLS with a small multiplexer"

## Context

Some office, school and guest networks drop UDP between devices. QUIC then never connects. The idea so far was a
second transport for them: TLS over TCP with a multiplexer of our own.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| The QUIC connection, packet for packet, inside TCP | One TLS setup, one verifier, one set of streams, limits and close codes; about 500 lines below quinn | Two layers retransmit and control congestion; more CPU than plain TLS |
| TLS over TCP with an own multiplexer | No double retransmission | A second TLS setup and verifier, own flow control, stream resets, limits and close codes: new security-critical code, used rarely and so tested little |
| WebSocket or HTTPS on 443 | Gets through more firewalls | Needs a privileged port or a server; both devices are in the same network anyway |

## Decision

- QUIC inside TCP: `u16` length and packet, on the same port number as UDP. A second quinn endpoint gets a
  "UDP socket" that is a set of TCP connections. The UDP endpoint and its code are untouched.
- UDP first in every dial, TCP after 2 s (500 ms if it worked last). No setting.
- **Packets of 4096 bytes, no MTU discovery.** Measured on loopback, release build, 20 MiB:

  | Packet | TCP, median |
  |---|---|
  | 1200 | 37–46 ms |
  | 4096 | 32–36 ms |
  | 8192 | 20–33 ms |
  | 12288 | no session: quinn starts with a congestion window of 12000 bytes, and the packet never fits |

  UDP took 30–45 ms in the same runs. 4096 has most of the gain (0.8 % overhead instead of 2.7 %), and two
  packets fit into the first window, so the first acknowledgement is not delayed.
- **A full queue drops.** quinn asks a socket "writable?" once per connection without naming the peer, and
  its own flow control is no help against a peer that stops reading. Dropping keeps one stalled peer from
  holding up others and gives quinn's congestion control the signal it knows. The queue is 256 KiB, and the
  system's send buffer is limited (128 KiB), or text would wait behind megabytes of an image. Measured
  through a relay at 4 MiB/s: a ping during a transfer takes 0.23 s.

## Fallback

If loss on real networks makes it too slow, quinn's congestion control can be exchanged for this endpoint
alone. The wire format does not change.

## Consequences

- An open TCP port on every device (09 §9.3), and a second firewall rule for it.
- **Retransmission in two layers.** When TCP loses a segment, everything behind it waits, all streams included,
  and QUIC may send again what TCP is about to deliver. On a lossy Wi-Fi it is slower than UDP. It
  is a backup, so that is accepted.
- A peer that comes back 1–2 s after a dial to it began gets a TCP session although UDP works, until that session
  ends. If this turns out to matter, a fresh UDP attempt just before TCP starts makes the gap small.
- It does not help where traffic is inspected and unknown protocols are blocked, or where devices are kept
  apart altogether (client isolation).
- When UDP is blocked in the middle of a session, that is noticed at the idle timeout (300 s) at the latest.

## Pending verification

- A network that really blocks UDP, and packet loss (neither can be simulated without network rights).

## For the next security review

- `tcp/frame.rs`: the only new parser that unauthenticated bytes reach. It has property tests and no fuzz target
  (one length field).
- `preauth.rs`, `admit_tcp`: budgets shared with UDP, one place per source, and the rule that lets a TCP connection
  take the place of a UDP handshake of the same source. An attacker who forges UDP packets and one who
  opens TCP connections must not be able to keep a third device out.
- `tcp/mod.rs`: the link's key (address plus serial number) is all that keeps packets of one TCP
  connection away from QUIC connections on another; `claim` allows one QUIC connection per link.
- `manager.rs`: the deadline of an accepted connection, and that the place is given back in every way it can end.
- An address seen on an inbound TCP connection must never reach the address cache (`SessionInfo::dialable`, pairing).
