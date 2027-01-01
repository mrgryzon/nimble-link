# Architecture decision records

One file per decision: `NNNN-kebab-title.md`, from [0000-template.md](0000-template.md).

"Accepted" means that the code follows the decision, not that somebody from outside has reviewed it. ADRs 0005 and
0007 are still "proposed" because the code does not follow all of them yet.

Numbers such as `M2.4` are steps of the project: milestone M2, step 4. The decision logs (0010, 0011) and the reviews in
[docs/security](../security/README.md) are sorted by them. `R1`, `R2` and so on are risks that were named at the start,
`S1`, `S2` and so on the spikes (throwaway experiments) that examined them. The spike code is not part of this
repository. The decision logs describe the state at their time; some CI workflows they name have since been removed.

| # | Title | Status | Related |
|---|---|---|---|
| [0001](0001-protocol-spec-v1-draft.md) | Protocol spec v1 draft: details beyond the first outline | accepted | M0.2, M0.9 |
| [0002](0002-s3-quic-rpk-android.md) | S3: quinn + rustls (aws-lc-rs) raw public keys on Android, UniFFI lifecycle | accepted | M0.5, R3, R5 |
| [0003](0003-s4-data-control-x11.md) | S4: Linux clipboard backends (ext/wlr data-control, X11) and the ClipboardBackend abstraction | accepted | M0.6, R4 |
| [0004](0004-s1-gnome-portal-clipboard.md) | S1: GNOME clipboard through the RemoteDesktop + Clipboard portal | accepted | M0.3, R1 |
| [0005](0005-s6-mdns.md) | S6: mDNS with mdns-sd next to Avahi, rotating instance names | proposed | M0.7, R7 |
| [0006](0006-s2-read-logs.md) | S2: READ_LOGS auto mode stays experimental per device | accepted | M0.4, R2 |
| [0007](0007-s5-reproducible-apk.md) | S5: reproducible unsigned APK with Rust (F-Droid) | proposed | M0.8, R6 |
| [0008](0008-s7-android-listener.md) | S7: Android as a listener | accepted | M0.10, R11 |
| [0009](0009-android-emulator-in-dev-container.md) | Android emulator in the dev container (KVM), on by default | accepted | dev container |
| [0010](0010-m1-decision-log.md) | M1 decision log: core protocol and CLI peers | accepted | M1, Q1–5 |
| [0011](0011-m2-decision-log.md) | M2 decision log: Linux daemon and clipboard backends | accepted | M2, Q6–9 |
| [0013](0013-clipboard-images.md) | Images on the clipboard: `clip.image`, formats, text wins, no conversion | accepted | M6 |
| [0014](0014-quic-inside-tcp.md) | QUIC inside TCP where UDP is blocked | accepted | M7 |
| [0015](0015-pairing-code-cpace.md) | Pairing with an 8-digit code: CPace in our own code, counting of attempts | accepted | M8 |
| [0016](0016-files.md) | Sending and browsing files: `file.push`, `file.browse`, pull from an offset | accepted | M10 |
