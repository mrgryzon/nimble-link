# Security reviews

AI agents that did not write the code made these reviews. There has been no external review so far.
The decisions they refer to are in [docs/adr](../adr/README.md), which also explains step numbers such as `M2.4`.

| Review | Date | Scope | Result |
|---|---|---|---|
| [SR1](sr1-spec-review.md) | 2026-12-10 | The protocol spec v1 draft | No critical findings; one high and five medium ones fixed in the spec. Some findings were left open then, among them two medium ones for the maintainer to decide (ADR 0010) |
| [SR2](sr2-code-review.md) | 2026-12-11 | The core protocol code and CLI (M1) | Pass; no critical, high or medium findings. The low ones are fixed, three notes need no action |
| [SR3](sr3-app-review.md) | 2026-12-31 | Daemon, window, clipboard backends and Android app (M2–M4) | Pass; no critical or high findings. All ten findings are fixed |
| [SR4](sr4-pairing-and-network.md) | 2027-01-01 | Pairing with a code, QUIC inside TCP, "where to sync" | Pass; no critical, high or medium findings. Fixed except SR4-06 (library updates), which is open |
| [SR5](sr5-files-and-images.md) | 2027-01-01 | Files, shared folders, pictures, automatic sending | Pass; no critical, high or medium findings. All findings are fixed |
| [SR6](sr6-clipboard-by-hand.md) | 2027-01-01 | Clipboard by hand: sending on purpose, asking before a copy is taken | Pass; no critical or high findings. The medium one (a waiting item could be swapped) is fixed, two notes are accepted |

The tables in each review keep the status of every finding.
