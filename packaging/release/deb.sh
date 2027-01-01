#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds dist/nibble-link_<version>-1_amd64.deb from this checkout. Meant for a throwaway
# debian:trixie container, as root: it installs packages and Rust. The release workflow runs
# it; on your own computer, use packaging/release/docker.sh.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo"
version=$(packaging/release/version.sh)
debversion=$version-1
maintainer='mrgryzon <36641064+mrgryzon@users.noreply.github.com>'

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends \
    ca-certificates curl git build-essential pkg-config libgtk-4-dev libadwaita-1-dev dpkg-dev lintian

# The checkout may belong to another user than root.
git config --global --add safe.directory "$repo"
epoch=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH=$epoch

packaging/release/build.sh

umask 022
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root
doc=$root/usr/share/doc/nibble-link
packaging/install.sh target/release "$root"
strip --strip-unneeded "$root/usr/bin/nibbled" "$root/usr/bin/nibble-gtk"

# Nothing is opened by installing these: firewalld only offers the service, and the ufw
# profile is an example to copy (in /etc it would stay behind after "apt remove").
install -Dm644 -t "$root/usr/lib/firewalld/services" packaging/firewalld/nibble.xml
install -Dm644 packaging/ufw/nibble "$doc/ufw-profile"
install -Dm644 packaging/deb/copyright "$doc/copyright"
install -Dm644 packaging/deb/README.Debian "$doc/README.Debian"
install -Dm644 packaging/deb/lintian-overrides "$root/usr/share/lintian/overrides/nibble-link"
printf 'nibble-link (%s) unstable; urgency=medium\n\n  * Release %s, see %s\n\n -- %s  %s\n' \
    "$debversion" "$version" https://github.com/mrgryzon/nimble-link/releases \
    "$maintainer" "$(date -R -u -d "@$epoch")" | gzip -9n > "$doc/changelog.Debian.gz"

# The libraries the programs link to; dpkg-shlibdeps wants a debian/control beside it.
mkdir -p "$work/shlibs/debian"
printf 'Source: nibble-link\n\nPackage: nibble-link\nArchitecture: any\n' > "$work/shlibs/debian/control"
depends=$(cd "$work/shlibs" &&
    dpkg-shlibdeps -O -e"$root/usr/bin/nibbled" -e"$root/usr/bin/nibble-gtk" |
    sed -n 's/^shlibs:Depends=//p')
[[ -n $depends ]] || { echo 'error: dpkg-shlibdeps found no dependencies' >&2; exit 1; }

mkdir "$root/DEBIAN"
(cd "$root" && find usr -type f -print0 | sort -z | xargs -0 md5sum) > "$root/DEBIAN/md5sums"
cat > "$root/DEBIAN/control" <<CONTROL
Package: nibble-link
Version: $debversion
Architecture: amd64
Maintainer: $maintainer
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Depends: $depends, default-dbus-session-bus | dbus-session-bus, hicolor-icon-theme
Suggests: gnome-keyring, xdg-desktop-portal-gnome
Section: net
Priority: optional
Homepage: https://github.com/mrgryzon/nimble-link
Description: clipboard sync between Android phones and Linux PCs
 Nibble Link shares the clipboard and files between Android phones and Linux
 PCs on the local network. The devices connect to each other directly and
 encrypted, without an account or a server.
 .
 This package has the daemon and its window.
CONTROL
find "$root" -exec touch -h -d "@$epoch" {} +

mkdir -p dist
deb=dist/nibble-link_${debversion}_amd64.deb
dpkg-deb --root-owner-group --build "$root" "$deb"
lintian --fail-on error,warning "$deb"
