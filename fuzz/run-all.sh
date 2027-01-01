#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds all fuzz targets and runs them one after another. Usage: fuzz/run-all.sh [seconds per target]
#   60 (default)  smoke run after changes to parsers, protocol state or the fuzz crate
#   600           run before 0.1.0
# FUZZ_TOOLCHAIN selects the nightly (default: `nightly`, the one in the dev container).
# Stops at the first crash; the input is in artifacts/<target>/.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

seconds=${1:-60}
toolchain=${FUZZ_TOOLCHAIN:-nightly}
triple=x86_64-unknown-linux-gnu # cargo-fuzz defaults to the target it was built for (maybe musl)

cargo "+$toolchain" fuzz build --target "$triple"
for file in fuzz_targets/*.rs; do
    target=$(basename "$file" .rs)
    echo "== $target (${seconds}s)"
    mkdir -p "corpus/$target" "artifacts/$target"
    dirs=("corpus/$target")
    if [ -d "seeds/$target" ]; then dirs+=("seeds/$target"); fi
    cargo "+$toolchain" fuzz run --target "$triple" "$target" "${dirs[@]}" -- \
        -max_total_time="$seconds" -rss_limit_mb=2048 -timeout=30 \
        -artifact_prefix="artifacts/$target/"
done
