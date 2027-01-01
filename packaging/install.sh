#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Puts the built programs and the desktop files into a package root. Every Linux package uses
# this, so that they all hold the same files. Run it from the root of the repository.
#
# Usage: packaging/install.sh <folder of the built programs> <package root>
# It writes THIRD-PARTY.txt into that folder with cargo, if the package build has not.
set -eu
bin=$1
root=$2
id=io.github.mrgryzon.Nibble

install -Dm755 -t "$root/usr/bin" "$bin/nibbled" "$bin/nibble-gtk"
install -Dm644 -t "$root/usr/lib/systemd/user" packaging/systemd/nibbled.service
install -Dm644 -t "$root/usr/share/dbus-1/services" "packaging/dbus/$id.Daemon1.service" \
    "packaging/dbus/$id.service"
install -Dm644 -t "$root/usr/share/applications" "packaging/desktop/$id.desktop"
install -Dm644 -t "$root/usr/share/icons/hicolor/scalable/apps" "packaging/icons/$id.svg" \
    "packaging/icons/$id-waiting.svg" "packaging/icons/$id-paused.svg" "packaging/icons/$id-attention.svg"
ln -s "$id.svg" "$root/usr/share/icons/hicolor/scalable/apps/$id-linked.svg"
install -Dm644 -t "$root/usr/share/icons/hicolor/symbolic/apps" "packaging/icons/$id-symbolic.svg"
# The licences and copyrights of the libraries inside the programs.
[ -f "$bin/THIRD-PARTY.txt" ] ||
    cargo run --locked -p xtask -- notices "$bin/THIRD-PARTY.txt"
install -Dm644 -t "$root/usr/share/doc/nibble-link" "$bin/THIRD-PARTY.txt"
# The autostart entry is left out: with it, "Start with your session" in the window is hidden.
