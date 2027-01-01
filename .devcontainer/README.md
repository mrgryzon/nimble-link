# Dev container

Debian 13 (trixie) image with everything needed to build, test and package all
parts of the project: Rust core and desktop, the Android app, and `.deb`/AUR packages.

## Use with VSCodium

1. Install the **Dev Containers OSS** extension (`s-h-a-d-o-w.dev-containers-oss`).
   From VSCodium v140, run *Configure Runtime Arguments* and add
   `"enable-proposed-api": ["s-h-a-d-o-w.dev-containers-oss"]`, then restart.
2. Open the repo and choose *Reopen in Container*.

The first build takes a while: niri is compiled from source and the Android SDK/NDK is
downloaded. Later rebuilds use the layer cache.

CLI without the editor:

```sh
npx @devcontainers/cli up --workspace-folder .
npx @devcontainers/cli exec --workspace-folder . bash
```

## What's inside

| Area | Tools |
|---|---|
| Rust | rustup, stable 1.100.1 (rustfmt, clippy, rust-analyzer, llvm-tools), nightly (fuzzing), Android targets; cargo-ndk, cargo-deny, cargo-nextest, cargo-deb, cargo-fuzz, cargo-llvm-cov, cargo-machete; protoc |
| Desktop | GTK 4.18 / libadwaita 1.7 dev libs (the Debian 13 floor), blueprint-compiler, D-Bus, Wayland/X11 libs |
| Clipboard test env | sway, kwin_wayland (6.3, wlr-data-control), gnome-shell/mutter + xdg-desktop-portal-gnome, niri (built from source), Xvfb, XWayland, wl-clipboard, xclip, wtype, gnome-keyring |
| Android | OpenJDK 21, SDK cmdline-tools, platform android-37.0, build-tools 37.0.0, NDK r27d (27.3.13750724), platform-tools (adb), emulator + x86_64 `google_apis` image for API 37 (others on demand, see [Android emulator](#android-emulator)) |
| Network | avahi-utils, iproute2 (netns), tcpdump, socat |
| Packaging | dpkg-dev, debhelper, lintian, appstream, desktop-file-utils, diffoscope-minimal; host Docker CLI for `archlinux` containers (makepkg/namcap) |
| Other | Node, git, gh, ripgrep, fd, jq, shellcheck, python3 |

Version pins are the `ARG`s at the top of each section in the [Dockerfile](Dockerfile).

## Mounts and volumes

| Mount | Purpose |
|---|---|
| `cargo-cache`, `cargo-git-cache` volumes | Cargo registry/git cache, kept across rebuilds |
| `gradle-cache` volume → `~/.gradle` | Gradle caches and wrapper distributions |
| `nibble-avd` volume → `~/.android/avd` | Android Virtual Devices, kept across rebuilds |
| `nibble-emulator-sdk` volume → `/opt/android-sdk-extra` | System images installed on demand (API 30/33/35/36), kept across rebuilds |
| `gh-config` volume → `~/.config/gh` | GitHub CLI login (`gh auth login` once; the token is stored in plain text in this volume) |
| `../worktrees` (host) → `/workspaces/nimble-link/worktrees` | Git worktrees. The repository itself is `/workspaces/nimble-link/repo`, so relative paths are the same as on the host. Nothing else from the project folder is mounted. A worktree works only where it was created (Git stores absolute paths): create it in the container if you build it there |
| host Docker socket | `docker` inside the container talks to the host daemon |

## Networking and devices

- The container runs with `--network=host`. A phone on the same Wi-Fi can reach a daemon or
  CLI peer running in the container, and mDNS works. Listening ports are open on the host's interfaces.
- **adb to a phone:** wireless debugging works as is (`adb pair` / `adb connect`). For USB,
  add `--device=/dev/bus/usb` to `runArgs`. Only connect emulators or dedicated test
  phones: the tests change settings and delete app data (CONTRIBUTING.md, "Android devices").
- **Android emulator:** enabled by default, see [below](#android-emulator).
- The headless compositors (`sway`, `kwin_wayland --virtual`, `niri`, `Xvfb`) need no host
  display; tests start them inside the container.

## Android emulator

Enabled by default: `runArgs` has `--device=/dev/kvm`, build arg `ANDROID_EMULATOR` is `"true"`, and the
image contains the `emulator` package and the x86_64 `google_apis` system image for **API 37**
(no Play Store images). The other levels (30, 33, 35, 36) are downloaded on first use into
the `nibble-emulator-sdk` volume. All levels are available as `google_apis` x86_64 (30, 33, 35, 36 and 37.0).
Changing these settings needs *Rebuild Container*.

Requirements and opt-out:

- The host needs `/dev/kvm`. If it has none, Docker refuses to start the container. Remove
  `--device=/dev/kvm` from `runArgs` and set `ANDROID_EMULATOR` to `"false"` (also saves ~5 GB).
- If the host's `/dev/kvm` is not world-writable (typically `root:kvm 0660`), `post-create.sh` and
  `postStartCommand` run `sudo chmod 666 /dev/kvm`. Inside the container that node is a private copy,
  so the host is unaffected.
- Disk: the emulator is ~0.9 GB and the API 37 image ~2 GB downloaded (several GB unpacked) in the
  image. Each on-demand level adds roughly the same to the volume. AVDs grow with use (`~/.android/avd`).

```sh
.devcontainer/android-emulator.sh start 37    # create the AVD if needed, boot headless, print the serial (emulator-5554)
.devcontainer/android-emulator.sh wait 37     # until sys.boot_completed=1
adb -s emulator-5554 shell getprop ro.build.version.sdk
.devcontainer/android-emulator.sh stop 37
.devcontainer/android-emulator.sh install 33  # fetch another API level (30 33 35 36 37)
```

Serials are fixed per API level: 37 `emulator-5554`, 36 `-5556`, 35 `-5558`, 33 `-5560`, 30 `-5562`.
Boots are cold (`-no-snapshot`, clean state for tests); set `NIBBLE_EMU_SNAPSHOT=1` for quickboot.
Defaults: 2 cores, 2048 MB (`NIBBLE_EMU_CORES`, `NIBBLE_EMU_MEMORY`). The emulator is headless
(`-no-window -no-audio -gpu swiftshader_indirect`). The script only addresses `emulator-*` serials and runs
`guard` (serial pattern and `ro.kernel.qemu=1`) first; always pass `adb -s <serial>` yourself.
