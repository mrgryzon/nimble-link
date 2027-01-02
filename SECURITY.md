# Security policy

Only the newest release gets fixes. They go to the `master` branch first, so please check
that a problem still exists there before you report it.

## Reporting a vulnerability

Please do not report security problems in public issues. Open the repository's
**Security** tab, choose "Report a vulnerability" and describe the problem there; only the
maintainer sees it. Include the version or commit, the system, and the steps to reproduce it.

This is a spare-time project with one maintainer: expect an answer within a few days, not
hours. We will agree with you on when to publish it, and credit you unless you prefer
otherwise.

## What matters most

- Pairing, and the check that only paired keys connect (`nibble-crypto`, `nibble-core`).
- Everything that reads data from the network: messages, limits, file names, mDNS.
- Shared folders: nothing outside them may be listed or read, and nothing may be changed.
- Received files: no name may lead outside the chosen folder or replace a file.
- Passwords: a copy marked as sensitive must not be sent without permission, or reach logs.
- On the PC the D-Bus API, on the phone what other apps can send to the app.

[Security considerations](docs/protocol/09-security-considerations.md) lists what the
protocol does not protect against, and [docs/security/](docs/security/README.md) the reviews
so far. An attacker who already controls your account or an unlocked device is out of scope.
