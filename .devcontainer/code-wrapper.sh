#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Installed as /usr/local/bin/code by postCreateCommand. VSCodium's server only
# provides `codium` (Code - OSS: `code-oss`), which is not on PATH while the
# container is created, so resolve the CLI each time this runs instead of
# symlinking it once.
for name in codium code-oss code-insiders; do
    if command -v "$name" >/dev/null 2>&1; then
        exec "$name" "$@"
    fi
done
# Remote CLI shipped with the editor's server in the home directory.
for dir in .vscodium-server .vscode-oss-server .vscode-server-oss .vscode-server-insiders; do
    for name in codium code-oss code-insiders; do
        # Newest server first (ls -t); paths contain no spaces.
        # shellcheck disable=SC2045,SC2093
        for c in $(ls -td "$HOME/$dir"/bin/*/bin/remote-cli/"$name" 2>/dev/null); do
            exec "$c" "$@"
        done
    done
done
echo "codium, code-oss or code-insiders is not installed" >&2
exit 127
