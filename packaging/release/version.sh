#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Prints the version of the packages. With a tag name, also checks that the tag is the one
# of this version.
#
# Usage: packaging/release/version.sh [tag]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)
app=$(sed -n 's/^ *versionName *= *"\(.*\)"/\1/p' android/app/build.gradle.kts)
fail() { echo "error: $*" >&2; exit 1; }

# A pre-release would need another spelling in each package: not supported.
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "version '$version' in Cargo.toml is not X.Y.Z"
[[ $app == "$version" ]] || fail "versionName '$app' of the Android app is not $version"
[[ -z ${1:-} || $1 == "v$version" ]] || fail "tag '$1' does not match the version $version"
echo "$version"
