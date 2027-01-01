#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Builds the rpm of this checkout into dist/, for the distribution it runs on. Meant for a
# throwaway fedora or opensuse/tumbleweed container, as root: it installs packages and Rust.
# The release workflow runs it; on your own computer, use packaging/release/docker.sh.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo"
version=$(packaging/release/version.sh)
maintainer='mrgryzon <36641064+mrgryzon@users.noreply.github.com>'

# shellcheck source=/dev/null
. /etc/os-release
packages=(git curl gcc make binutils pkgconf-pkg-config gtk4-devel libadwaita-devel rpm-build rpmlint)
case $ID in
    fedora) dnf install -y "${packages[@]}" ;;
    opensuse-tumbleweed) zypper --non-interactive install "${packages[@]}" ;;
    *) echo "error: no rpm for $ID" >&2; exit 1 ;;
esac

# The checkout may belong to another user than root.
git config --global --add safe.directory "$repo"
epoch=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH=$epoch

packaging/release/build.sh

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
define=(--define "_topdir $work" --define "nibble_repo $repo" --define "nibble_version $version")
cp packaging/rpm/nibble-link.spec "$work/"
evr=$(rpmspec -q "${define[@]}" --qf '%{version}-%{release}' "$work/nibble-link.spec")
printf '\n%%changelog\n* %s %s - %s\n- Release %s, see https://github.com/mrgryzon/nimble-link/releases\n' \
    "$(LC_ALL=C date -u -d "@$epoch" '+%a %b %d %Y')" "$maintainer" "$evr" "$version" >> "$work/nibble-link.spec"
umask 022
rpmbuild -bb "${define[@]}" "$work/nibble-link.spec"

mkdir -p dist
cp "$work"/RPMS/x86_64/*.rpm dist/
# Errors stop the build, warnings do not. The filter is for openSUSE only: Fedora's rpmlint
# counts a filter that matches nothing as an error.
filter=()
[[ $ID != opensuse-tumbleweed ]] || filter=(-r packaging/rpm/rpmlintrc)
rpmlint "${filter[@]}" dist/*.rpm
