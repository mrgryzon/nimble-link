# Contributing to Nibble Link

One person maintains Nibble Link in their spare time. Bug reports and small fixes are
welcome. Answers can take a while, and some ideas will be declined to keep the project
manageable.

- **Bugs and ideas:** open an issue, after a look at the existing ones. Never paste
  clipboard content, pairing links or codes. Security problems go through
  [SECURITY.md](SECURITY.md).
- **Larger changes:** open an issue first, so that we agree on the approach before you spend
  time on it.

## How the code is laid out

| Folder | What |
|---|---|
| `crates/nibble-proto`, `-crypto`, `-sync`, `-transport`, `-discovery`, `-core` | The shared core in Rust: messages, keys and pairing, sync rules, QUIC, mDNS, and the API that ties them together |
| `crates/nibble-clipboard`, `-platform-linux`, `-daemon` | Linux: clipboard backends (Wayland, X11, GNOME portal), keyring and notifications, the daemon `nibbled` |
| `crates/nibble-gtk` | The window. It talks to the daemon over D-Bus and does not link the core |
| `crates/nibble-ffi`, `android/` | The core for Kotlin (UniFFI), and the Android app |
| `crates/nibble-cli`, `-testkit` | A command-line peer for development, and the test tools |
| `proto/`, `testvectors/`, `docs/protocol/` | The protocol: schema, test vectors and text belong together |
| `fuzz/`, `xtask/`, `packaging/`, `.devcontainer/` | Fuzzing, code generators, packages, the development container |

## Building

The dev container in [.devcontainer/](.devcontainer/README.md) has everything: Rust, the
Android SDK, GTK and headless desktops for the tests. Without it you need the Rust version in
`rust-toolchain.toml`, `protoc`, GTK 4.18 and libadwaita 1.7, and for the app JDK 21 and the
Android SDK and NDK versions in `android/gradle/libs.versions.toml`.

```sh
cargo build --workspace
cargo run -p nibble-daemon      # then, in another terminal:
cargo run -p nibble-gtk
cd android && ./gradlew assembleDebug
```

Turn on the commit hook once: `git config core.hooksPath .githooks`.

## Checks

These run on every pull request and push to `master`; run them before you open one:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --locked
cargo test --workspace --doc --locked
cargo deny check
cargo xtask spdx                # the licence line in every source file
cargo xtask proto --check       # generated code and vectors are up to date
cargo xtask vectors --check
cargo xtask bindings --check
cd android && ./gradlew lint testDebugUnitTest assembleDebug
```

Without `--check` the three `xtask` generators write the files. The test vectors also have
independent checks in Python: `testvectors/tools/crosscheck*.py`.

## Tests that need more

Run these when you change the area. They start their own headless desktops or containers
and do not touch your session.

| Area | Command |
|---|---|
| Clipboard backends | `cargo test -p nibble-clipboard --test wayland`, `--test x11`; `crates/nibble-clipboard/ci/run-local.sh debian` or `arch` |
| GNOME portal | `crates/nibble-clipboard/tests/portal-headless/run.sh` |
| The window | `cargo test -p nibble-gtk`; pictures of every page land in `target/ui/` |
| Keyring, network changes | `crates/nibble-platform-linux/tests/secret-service.sh`, `netlink-docker.sh` |
| mDNS and pairing between machines | `crates/nibble-testkit/docker/run-netns.sh`, `crates/nibble-discovery/docker/avahi-fallback.sh` |
| Sync rules, 10,000 random copies | `cargo test --release -p nibble-testkit --test mesh -- --ignored random_copies_10k` |
| Parsers and protocol state | `fuzz/run-all.sh` ([fuzz/README.md](fuzz/README.md)) |
| D-Bus API | `NIBBLE_WRITE_DBUS_XML=1 cargo test -p nibble-daemon --test dbus single_instance` writes the XML again |

GitHub runs the short checks above on every change, and the clipboard, fuzzing and network tests once a
week (`.github/workflows/weekly.yml`).

## Android devices

The instrumented tests (`./gradlew :app:connectedDebugAndroidTest`) belong on an
**emulator**: they switch Wi-Fi off and on, change settings and damage the app's data on
purpose. Name the target with `ANDROID_SERIAL` when more than one device is attached.
`.devcontainer/android-emulator.sh start 37` starts one without a window.

## Rules for the code

- Everything that reads network data, does cryptography or keeps protocol state is in Rust.
  `#![forbid(unsafe_code)]` stays in `nibble-proto`, `-crypto`, `-sync` and `-core`.
- Every pair of devices connects directly. Nothing is relayed, and a device offers only what
  was copied on it.
- Clipboard content, file names, pairing codes and network names never go into a log.
- Changes to keys, pairing, limits or permissions need tests for the case that must fail.
- A change to the protocol changes the text in `docs/protocol/`, the schema and the vectors
  with it.
- New behaviour and fixed bugs have tests. Comments say why, briefly.
- New source files start with `SPDX-License-Identifier: GPL-3.0-or-later`.

## Dependencies

As few as possible. A new one needs a reason, a licence that fits the GPL-3.0
(`cargo deny check`), and an upstream that is maintained and not brand new.

## Pull requests

Branch from `master` and keep a pull request to one topic. Commit messages start with the
area and say what changes, in at most 72 characters: `gtk: keep the chosen page after a
restart`. The body says why. Say what you tested, and what you could not.

Using AI for a contribution is fine. Say so, and send only what you understand and have
tested yourself.

By contributing you agree that your contribution is licensed under GPL-3.0-or-later, like the
rest of the project.
