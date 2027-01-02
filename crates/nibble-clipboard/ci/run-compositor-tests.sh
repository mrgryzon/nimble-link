#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Headless-compositor clipboard tests, run inside a `debian:trixie` or `archlinux`
# container as root. `run-local.sh` starts it in a throwaway container, also for the weekly workflow on GitHub.
#
#   run-compositor-tests.sh <debian|arch> [step...]
#
# Steps (default: all, in this order): deps, toolchain, niri, test.
#
# Environment:
#   NIRI_VERSION   niri tag built on Debian (not packaged in trixie); keep in sync with
#                  .devcontainer/Dockerfile. Arch installs the packaged niri.
#   NIRI_PREFIX    where the Debian niri binary goes (default /opt/niri)
#   CARGO_TARGET_DIR  set it to keep the build out of the source tree (local runs)
#
# `test` makes a skipped compositor a failure (NIBBLE_REQUIRE_COMPOSITORS) and pins the
# data-control globals each compositor must advertise (NIBBLE_EXPECT_PROTO_*), so a package
# update that changes the protocol is noticed. Override the pins from the environment.
set -euo pipefail

distro="${1:?usage: $0 <debian|arch> [deps|toolchain|niri|test ...]}"
shift || true
steps=("$@")
[ ${#steps[@]} -eq 0 ] && steps=(deps toolchain niri test)

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
NIRI_VERSION="${NIRI_VERSION:-v26.04}"
NIRI_PREFIX="${NIRI_PREFIX:-/opt/niri}"
export PATH="$HOME/.cargo/bin:$NIRI_PREFIX:$PATH"
export DEBIAN_FRONTEND=noninteractive

case "$distro" in
  debian | arch) ;;
  *) echo "unknown distro: $distro" >&2; exit 2 ;;
esac

# kwin_wayland, sway and niri ship with cap_sys_nice file capabilities that an unprivileged
# container cannot exec (ADR 0003). Realtime scheduling is irrelevant here: drop them.
strip_caps() {
  local b p
  for b in kwin_wayland sway niri; do
    if p=$(command -v "$b"); then setcap -r "$p" || true; fi
  done
}

step_deps() {
  if [ "$distro" = debian ]; then
    apt-get update
    # Compositors and tools; the rest builds the crates and (below) niri.
    apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential clang pkg-config libcap2-bin \
      sway kwin-wayland xwayland xvfb xauth wl-clipboard xclip \
      dbus-daemon dbus-x11 libgl1-mesa-dri procps \
      libxcursor1 libxi6 libxrandr2 libx11-6 libxcb1 libxkbcommon-x11-0 \
      libudev1 libgbm1 libegl1 libwayland-server0 libinput10 libseat1 \
      libpipewire-0.3-0 libpango-1.0-0 libpangocairo-1.0-0 libdisplay-info2 \
      libudev-dev libgbm-dev libxkbcommon-dev libegl1-mesa-dev libwayland-dev \
      libinput-dev libdbus-1-dev libsystemd-dev libseat-dev libpipewire-0.3-dev \
      libpango1.0-dev libdisplay-info-dev
  else
    # wl-clipboard 2.3.0 (needed for ext-only compositors) and Xvfb from Arch; the X libraries
    # are what a nested niri needs (ADR 0003).
    pacman -Syu --noconfirm --needed \
      base-devel git curl rustup libcap procps-ng dbus mesa \
      kwin sway niri wl-clipboard xclip xorg-xwayland xorg-server-xvfb \
      libx11 libxcb libxcursor libxi libxrandr libxkbcommon-x11
  fi
  strip_caps
  for p in sway kwin_wayland Xvfb xclip wl-copy; do command -v "$p" >/dev/null || { echo "missing: $p" >&2; exit 1; }; done
  sway --version
  wl-copy --version | head -1
  if [ "$distro" = debian ]; then dpkg-query -W -f='kwin-wayland ${Version}\n' kwin-wayland
  else pacman -Q kwin niri; fi
}

step_toolchain() {
  cd "$root"
  if [ "$distro" = debian ]; then
    command -v rustup >/dev/null \
      || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
  else
    rustup set profile minimal
  fi
  rustup toolchain install # pinned by rust-toolchain.toml
  cargo --version
}

step_niri() {
  # Arch packages niri. trixie does not: build the pinned tag once (cached by the workflow).
  if [ "$distro" = arch ]; then return 0; fi
  if [ -x "$NIRI_PREFIX/niri" ] && "$NIRI_PREFIX/niri" --version | grep -q "${NIRI_VERSION#v}"; then
    echo "niri ${NIRI_VERSION} already present"
  else
    local src tgt
    src=$(mktemp -d) tgt=$(mktemp -d)
    git clone --depth 1 --branch "$NIRI_VERSION" https://github.com/niri-wm/niri "$src"
    # The niri checkout has no rust-toolchain.toml: use the project's pinned toolchain.
    local tc
    tc=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$root/rust-toolchain.toml")
    (cd "$src" && RUSTUP_TOOLCHAIN="$tc" CARGO_TARGET_DIR="$tgt" cargo build --release --locked)
    mkdir -p "$NIRI_PREFIX"
    install -m 0755 "$tgt/release/niri" "$NIRI_PREFIX/niri"
    rm -rf "$src" "$tgt"
  fi
  strip_caps
  niri --version
}

step_test() {
  cd "$root"
  export NIBBLE_REQUIRE_COMPOSITORS="${NIBBLE_REQUIRE_COMPOSITORS:-sway,kwin,niri,xvfb}"
  if [ "$distro" = debian ]; then
    # Debian 13: sway 1.10 and Plasma 6.3 only have wlr; niri has both.
    export NIBBLE_EXPECT_PROTO_SWAY="${NIBBLE_EXPECT_PROTO_SWAY:-wlr}"
    export NIBBLE_EXPECT_PROTO_KWIN="${NIBBLE_EXPECT_PROTO_KWIN:-wlr}"
  else
    # Arch: sway >= 1.11 has both, Plasma >= 6.5 has ext only.
    export NIBBLE_EXPECT_PROTO_SWAY="${NIBBLE_EXPECT_PROTO_SWAY:-ext+wlr}"
    export NIBBLE_EXPECT_PROTO_KWIN="${NIBBLE_EXPECT_PROTO_KWIN:-ext}"
  fi
  export NIBBLE_EXPECT_PROTO_NIRI="${NIBBLE_EXPECT_PROTO_NIRI:-ext+wlr}"
  # A real (empty) runtime dir for the helper processes; the tests create their own per compositor.
  export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-$(mktemp -d)}"
  chmod 700 "$XDG_RUNTIME_DIR"
  cargo test -p nibble-clipboard --tests --locked -- --nocapture --test-threads=1 2>&1 \
    | tee /tmp/nibble-compositor-tests.log
  echo "== protocols seen =="
  grep -E '^(suite|globals) ' /tmp/nibble-compositor-tests.log || true
}

for s in "${steps[@]}"; do
  echo "::group::$s ($distro)"
  "step_$s"
  echo "::endgroup::"
done
