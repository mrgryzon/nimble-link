#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Runs the real netlink test inside a throwaway container with NET_ADMIN and no network, so the
# host's network configuration is never touched. Needs docker and an image with iproute2: by
# default nibble-dev:latest, built from .devcontainer/ (`docker build -t nibble-dev .devcontainer`).
set -eu
cd "$(dirname "$0")/../../.."
IMAGE=${NIBBLE_TEST_IMAGE:-nibble-dev:latest}
BIN=$(cargo test -p nibble-platform-linux --lib --no-run --message-format=json \
  | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)
CID=$(docker create -u 0 --cap-add NET_ADMIN --network none "$IMAGE" \
  /t --ignored real_netlink_change --nocapture)
trap 'docker rm -f "$CID" >/dev/null' EXIT
docker cp "$BIN" "$CID:/t"
docker start -a "$CID"
