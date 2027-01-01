# Dev container for Nibble Link: Rust core + Linux desktop (GTK4) +
# Android (Kotlin, UniFFI, cargo-ndk). Debian 13 "trixie" is the oldest Linux
# target (GTK 4.18 / libadwaita 1.7), so building here proves the .deb baseline.
# Arch-only packaging (makepkg/namcap) runs in an archlinux container started
# through the docker-outside-of-docker feature (see devcontainer.json).
#
# Version pins live in the ARGs below; keep them in sync with
# rust-toolchain.toml, android/gradle/libs.versions.toml and CI.

# --- Stage 1: niri (not packaged in Debian), for headless clipboard tests ---
FROM mcr.microsoft.com/devcontainers/base:trixie AS niri-builder

ARG NIRI_VERSION=v26.04

RUN apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
        build-essential clang curl git pkg-config \
        libudev-dev libgbm-dev libxkbcommon-dev libegl1-mesa-dev libwayland-dev \
        libinput-dev libdbus-1-dev libsystemd-dev libseat-dev libpipewire-0.3-dev \
        libpango1.0-dev libdisplay-info-dev \
    && rm -rf /var/lib/apt/lists/*

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
ENV PATH="/root/.cargo/bin:${PATH}"

RUN git clone --depth 1 --branch "${NIRI_VERSION}" https://github.com/niri-wm/niri /tmp/niri \
    && cd /tmp/niri \
    && cargo build --release --locked \
    && strip target/release/niri

# --- Stage 2: dev image ---
FROM mcr.microsoft.com/devcontainers/base:trixie

# Group that owns the toolchains, so the remote user can add rustup
# toolchains/targets and SDK packages without sudo.
RUN groupadd --system devtools && usermod -aG devtools vscode

# --- System packages -------------------------------------------------------
RUN apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
        # Toolchain and native build deps (aws-lc-sys, bindgen, prost-build)
        build-essential pkg-config clang libclang-dev lld cmake ninja-build perl \
        protobuf-compiler libprotobuf-dev \
        # Linux desktop: GTK4/libadwaita UI, D-Bus, Wayland/X11 clipboard backends
        libgtk-4-dev libadwaita-1-dev blueprint-compiler \
        libdbus-1-dev libwayland-dev wayland-protocols libxkbcommon-dev \
        libxcb1-dev libx11-dev libssl-dev libsystemd-dev \
        # Headless compositors and clipboard tools
        sway kwin-wayland gnome-shell xwayland xvfb xauth \
        xdg-desktop-portal xdg-desktop-portal-gnome xdg-desktop-portal-wlr \
        wl-clipboard xclip xsel wtype foot wayland-utils \
        dbus-daemon dbus-x11 gnome-keyring libsecret-tools \
        libgl1-mesa-dri mesa-utils fonts-dejavu-core adwaita-icon-theme \
        python3-gi gir1.2-gtk-4.0 gir1.2-adw-1 \
        # niri runtime libraries
        libudev1 libgbm1 libegl1 libwayland-server0 libinput10 libseat1 \
        libpipewire-0.3-0 libpango-1.0-0 libpangocairo-1.0-0 libdisplay-info2 \
        # Networking / discovery tests (mDNS, netns, QUIC debugging)
        avahi-daemon avahi-utils iproute2 iputils-ping netcat-openbsd socat tcpdump \
        # Android: JDK for Gradle/AGP
        openjdk-21-jdk-headless \
        # Packaging and release checks
        dpkg-dev debhelper fakeroot lintian appstream desktop-file-utils \
        diffoscope-minimal zip unzip xz-utils zstd file \
        # General dev tools
        ca-certificates curl wget git git-lfs gh jq ripgrep fd-find shellcheck \
        python3 python3-pip python3-venv procps less gdb \
    && apt-get clean && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd \
    # kwin_wayland ships with cap_sys_nice=ep; the kernel refuses to exec it in an
    # unprivileged container ("Operation not permitted"). Realtime scheduling is
    # irrelevant for headless tests, so drop the capability.
    && setcap -r /usr/bin/kwin_wayland

# --- Rust ------------------------------------------------------------------
ARG RUST_VERSION=1.100.1
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:${PATH}

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "${RUST_VERSION}" \
            -c rustfmt,clippy,rust-src,rust-analyzer,llvm-tools \
            -t aarch64-linux-android,x86_64-linux-android,armv7-linux-androideabi \
    # nightly only for cargo-fuzz
    && rustup toolchain install nightly --profile minimal -c rust-src,llvm-tools \
    && rustup show

# Cargo subcommands, prebuilt where available (cargo-binstall falls back to source)
ARG CARGO_BINSTALL_VERSION=1.29.0
ARG CARGO_DENY_VERSION=0.22.3
ARG CARGO_NEXTEST_VERSION=0.9.152
ARG CARGO_NDK_VERSION=4.1.2
ARG CARGO_DEB_VERSION=3.8.0
ARG CARGO_FUZZ_VERSION=0.13.2
ARG CARGO_LLVM_COV_VERSION=0.9.4
ARG CARGO_MACHETE_VERSION=0.10.1
RUN curl -sSfL "https://github.com/cargo-bins/cargo-binstall/releases/download/v${CARGO_BINSTALL_VERSION}/cargo-binstall-$(uname -m)-unknown-linux-musl.tgz" \
        | tar -xz -C "${CARGO_HOME}/bin" cargo-binstall \
    && cargo binstall -y --locked --disable-telemetry \
        "cargo-deny@${CARGO_DENY_VERSION}" \
        "cargo-nextest@${CARGO_NEXTEST_VERSION}" \
        "cargo-ndk@${CARGO_NDK_VERSION}" \
        "cargo-deb@${CARGO_DEB_VERSION}" \
        "cargo-fuzz@${CARGO_FUZZ_VERSION}" \
        "cargo-llvm-cov@${CARGO_LLVM_COV_VERSION}" \
        "cargo-machete@${CARGO_MACHETE_VERSION}" \
    && rm -rf "${CARGO_HOME}/registry" "${CARGO_HOME}/git" \
    && chgrp -R devtools "${CARGO_HOME}" "${RUSTUP_HOME}" \
    && chmod -R g+rwX "${CARGO_HOME}" "${RUSTUP_HOME}" \
    && find "${CARGO_HOME}" "${RUSTUP_HOME}" -type d -exec chmod g+s {} +

# --- Android SDK / NDK -----------------------------------------------------
ARG ANDROID_CMDLINE_TOOLS_BUILD=17093898
ARG ANDROID_CMDLINE_TOOLS_SHA1=004febf4fc1c08a429c3a8bb9811ce5b48c69652
ARG ANDROID_PLATFORM=android-37.0
ARG ANDROID_BUILD_TOOLS=37.0.0
# NDK r27d (pinned for reproducible F-Droid builds, ADR 0007)
ARG ANDROID_NDK_VERSION=27.3.13750724
# Emulator (needs --device=/dev/kvm at run time, see devcontainer.json). The emulator
# package is not version-pinnable with sdkmanager; it is the current stable one.
# Only API 37 is baked in (a system image is ~2-3 GB unpacked); the other levels
# (30 33 35 36) are installed on demand by .devcontainer/android-emulator.sh into the
# nibble-emulator-sdk volume. Set ANDROID_EMULATOR=false to skip all of this.
ARG ANDROID_EMULATOR=true
ARG ANDROID_SYSTEM_IMAGE="system-images;android-37.0;google_apis;x86_64"

ENV ANDROID_HOME=/opt/android-sdk \
    ANDROID_SDK_ROOT=/opt/android-sdk \
    ANDROID_NDK_HOME=/opt/android-sdk/ndk/${ANDROID_NDK_VERSION} \
    ANDROID_NDK_ROOT=/opt/android-sdk/ndk/${ANDROID_NDK_VERSION} \
    JAVA_HOME=/usr/lib/jvm/java-21-openjdk-amd64
ENV PATH=${ANDROID_HOME}/cmdline-tools/latest/bin:${ANDROID_HOME}/platform-tools:${ANDROID_HOME}/emulator:${PATH}

RUN cd /tmp \
    && zip="commandlinetools-linux-${ANDROID_CMDLINE_TOOLS_BUILD}_latest.zip" \
    && curl -sSfLO "https://dl.google.com/android/repository/${zip}" \
    && echo "${ANDROID_CMDLINE_TOOLS_SHA1}  ${zip}" | sha1sum -c - \
    && mkdir -p "${ANDROID_HOME}/cmdline-tools" \
    && unzip -q "${zip}" -d "${ANDROID_HOME}/cmdline-tools" \
    && mv "${ANDROID_HOME}/cmdline-tools/cmdline-tools" "${ANDROID_HOME}/cmdline-tools/latest" \
    && rm "${zip}" \
    && yes | sdkmanager --licenses > /dev/null \
    && sdkmanager --install \
        "platform-tools" \
        "platforms;${ANDROID_PLATFORM}" \
        "build-tools;${ANDROID_BUILD_TOOLS}" \
        "ndk;${ANDROID_NDK_VERSION}" \
    && if [ "${ANDROID_EMULATOR}" = "true" ]; then \
           sdkmanager --install "emulator" "${ANDROID_SYSTEM_IMAGE}"; \
       fi \
    && chgrp -R devtools "${ANDROID_HOME}" \
    && chmod -R g+rwX "${ANDROID_HOME}" \
    && find "${ANDROID_HOME}" -type d -exec chmod g+s {} +

# --- niri and editor CLI wrapper -------------------------------------------
COPY --from=niri-builder /tmp/niri/target/release/niri /usr/local/bin/niri
COPY --from=niri-builder /tmp/niri/resources/default-config.kdl /etc/niri/config.kdl
COPY code-wrapper.sh /usr/local/bin/code

# Cache mount points (named volumes in devcontainer.json); create them owned
# by the remote user so fresh volumes inherit the right ownership.
RUN mkdir -p "${CARGO_HOME}/registry" "${CARGO_HOME}/git" /home/vscode/.gradle \
        /home/vscode/.config/gh /home/vscode/.android/avd "${ANDROID_HOME}-extra" \
    && chown vscode:devtools "${CARGO_HOME}/registry" "${CARGO_HOME}/git" "${ANDROID_HOME}-extra" \
    && chmod g+rwx "${ANDROID_HOME}-extra" \
    && chown vscode:vscode /home/vscode/.gradle /home/vscode/.config /home/vscode/.config/gh \
        /home/vscode/.android /home/vscode/.android/avd

# GitHub's SSH host keys, system-wide, so `git push` over SSH works after a rebuild.
# Taken from GitHub's API over TLS (the source GitHub documents), not from an unauthenticated ssh-keyscan.
RUN curl -sSf https://api.github.com/meta \
        | python3 -c 'import json,sys; print("\n".join("github.com " + k for k in json.load(sys.stdin)["ssh_keys"]))' \
        >> /etc/ssh/ssh_known_hosts \
    && grep -q '^github.com ssh-ed25519 ' /etc/ssh/ssh_known_hosts
