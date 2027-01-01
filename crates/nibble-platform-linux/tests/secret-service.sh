#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Runs the real Secret Service and notification tests in a private session bus with
# gnome-keyring-daemon (never touches your own keyring). Needs dbus-run-session and
# gnome-keyring-daemon.
set -eu
cd "$(dirname "$0")/.."
# shellcheck disable=SC2016
exec dbus-run-session -- sh -c '
  export XDG_DATA_HOME=$(mktemp -d) HOME=$(mktemp -d)
  echo nibble-test | gnome-keyring-daemon --unlock --components=secrets >/dev/null
  cargo test -p nibble-platform-linux -- --ignored real_secret_service
'
