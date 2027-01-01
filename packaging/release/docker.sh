#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds a release package on this computer as the release workflow does on GitHub: the
# same script, in a new container of the same image. It builds what is committed, not your
# edits, and puts the files into dist/<kind>/. Nothing of this computer is mounted.
#
# Usage: packaging/release/docker.sh deb|arch|fedora44|fedora45|tumbleweed
# CPUS limits the build (default 8). KEEP=1 leaves the container for debugging.
set -euo pipefail
kind=${1:-}
case $kind in
    deb) image=debian:trixie script=deb ;;
    arch) image=archlinux:base-devel script=arch ;;
    fedora44) image=fedora:44 script=rpm ;;
    fedora45) image=fedora:45 script=rpm ;;
    tumbleweed) image=opensuse/tumbleweed script=rpm ;;
    *) echo "usage: $0 deb|arch|fedora44|fedora45|tumbleweed" >&2; exit 2 ;;
esac
cpus=${CPUS:-8}
repo=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
name=nibble-release-$kind-$$

tmp=$(mktemp -d)
cleanup() {
    rm -rf "$tmp"
    [[ ${KEEP:-} == 1 ]] || docker rm -f "$name" > /dev/null 2>&1 || true
}
trap cleanup EXIT
git clone -q --no-checkout "$repo" "$tmp/src"
git -C "$tmp/src" checkout -q "$(git -C "$repo" rev-parse HEAD)"

docker run -d --rm --init --name "$name" --label nibble=release --cpus "$cpus" \
    -e CARGO_BUILD_JOBS="$cpus" "$image" sleep infinity > /dev/null
docker cp "$tmp/src" "$name:/src"
docker exec "$name" "/src/packaging/release/$script.sh"
rm -rf "$repo/dist/$kind"
mkdir -p "$repo/dist/$kind"
docker cp "$name:/src/dist/." "$repo/dist/$kind"
ls -l "$repo/dist/$kind"
