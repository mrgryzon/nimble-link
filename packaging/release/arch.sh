#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds the Arch package of this checkout into dist/, with packaging/arch/PKGBUILD: on a
# release tag its version is the one of the release. Meant for a throwaway
# archlinux:base-devel container, as root. The release workflow runs it; on your own
# computer, use packaging/release/docker.sh.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo"
packaging/release/version.sh > /dev/null

pacman -Syu --noconfirm --needed git curl
git config --global --add safe.directory '*'
work=$(mktemp -d)
git clone -q "$repo" "$work/repo"

# The libraries of the PKGBUILD; Rust comes from rustup instead of the "cargo" package.
# shellcheck source=/dev/null disable=SC2154
(source "$work/repo/packaging/arch/PKGBUILD" && pacman -S --noconfirm --needed "${depends[@]}")
# makepkg refuses to run as root.
id builder > /dev/null 2>&1 || useradd -m builder
chown -R builder "$work"
chmod 755 "$work"
run() {
    su builder -c "export PATH=\"\$HOME/.cargo/bin:\$PATH\" SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
        PKGDEST='$work/out' BUILDDIR='$work/build'; $1"
}
run "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none"
run "cd '$work/repo' && rustup toolchain install"
# -d: the dependencies are installed above, and "cargo" is rustup's.
run "cd '$work/repo/packaging/arch' && makepkg -d --noconfirm"

mkdir -p dist
cp "$work/out"/nibble-link-*.pkg.tar.zst dist/
rm -rf "$work"
