#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Runs run-compositor-tests.sh in a throwaway container with the host Docker CLI.
# Usage: run-local.sh <debian|arch>
# The source is copied in with `docker cp` (bind mounts resolve on the docker host, which does
# not see the dev container's paths); the build uses a container-local target dir. Set
# KEEP=1 to keep the container (its name is printed) so a second run reuses downloads.
set -euo pipefail
distro="${1:?usage: $0 <debian|arch>}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
case "$distro" in
  debian) image=debian:trixie ;;
  arch) image=archlinux:latest ;;
  *) echo "unknown distro: $distro" >&2; exit 2 ;;
esac
c="${CONTAINER:-nibble-ci-$distro-$$}"
if ! docker inspect "$c" >/dev/null 2>&1; then
  docker create --name "$c" --label nibble-ci=compositor "$image" sleep infinity >/dev/null
  docker start "$c" >/dev/null
fi
[ -n "${KEEP:-}" ] || trap 'docker rm -f "$c" >/dev/null 2>&1' EXIT
docker exec "$c" rm -rf /src
docker exec "$c" mkdir /src
# Tracked and untracked files, without .git and build output.
(cd "$root" && git ls-files -co --exclude-standard -z | tar --null -T - -cf -) | docker cp - "$c:/src"
docker exec -e CARGO_TARGET_DIR=/var/tmp/nibble-target "$c" \
  bash "/src/crates/nibble-clipboard/ci/run-compositor-tests.sh" "$distro" "${@:2}"
