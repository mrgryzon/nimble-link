#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds nibbled and nibble-gtk into target/release, with the Rust of rust-toolchain.toml from
# rustup. Part of deb.sh and rpm.sh: they install the compiler and the libraries first.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo"

cargo_home=${CARGO_HOME:-$HOME/.cargo}
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
export PATH="$cargo_home/bin:$PATH"
rustup toolchain install # the version in rust-toolchain.toml

# No folder of the build computer in the programs, in Rust and in the C code of crates.
export CARGO_TARGET_DIR=$repo/target
export RUSTFLAGS="--remap-path-prefix=$repo=/usr/src/nibble-link --remap-path-prefix=$cargo_home=/cargo"
export CFLAGS="-ffile-prefix-map=$repo=/usr/src/nibble-link -ffile-prefix-map=$cargo_home=/cargo"
cargo build --release --locked -p nibble-daemon -p nibble-gtk
# The licences of the libraries in the programs, here so that packaging needs no cargo.
cargo run --locked -p xtask -- notices target/release/THIRD-PARTY.txt
