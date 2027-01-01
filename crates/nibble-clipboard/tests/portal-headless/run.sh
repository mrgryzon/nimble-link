#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Headless GNOME run of the portal backend tests (tests/portal.rs, #[ignore]) and of the daemon
# test with `--backend portal` (nibble-daemon/tests/portal.rs, #[ignore]).
#   tests/portal-headless/run.sh
# Needs gnome-shell 48, xdg-desktop-portal(-gnome), python3-gi, xclip, and at-spi2-core unpacked:
#   mkdir -p /tmp/nibble-atspi && cd /tmp/nibble-atspi && apt-get download at-spi2-core && dpkg -x at-spi2-core_*.deb root
# PORTAL_TESTS="daemon", "backend", "clear", "password" or "image" runs just one of them (each in its own session).
# Starts a private headless gnome-shell (headless-session.sh; own HOME and buses under
# $NIBBLE_PORTAL_DIR; nothing outside is touched), clicks the consent dialog through AT-SPI, and runs the test.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../../.." && pwd)
export NIBBLE_ATSPI_ROOT=${NIBBLE_ATSPI_ROOT:-/tmp/nibble-atspi/root}
export NIBBLE_PORTAL_DIR=${NIBBLE_PORTAL_DIR:-/tmp/nibble-portal-headless-$(id -u)}
export RUSTUP_HOME=${RUSTUP_HOME:-$(rustup show home 2>/dev/null || echo /usr/local/rustup)}
export NIBBLE_PORTAL_SCRIPTS=$here NIBBLE_PORTAL_READER=$here/gtk-read.py NIBBLE_PORTAL_OFFER=$here/gtk-offer.py

inner() {
    # the XWayland of THIS shell, for the xclip client
    local p x argv i auth
    for p in $(pgrep -x gnome-shell); do
        if tr '\0' '\n' </proc/"$p"/environ 2>/dev/null | grep -qx "XDG_RUNTIME_DIR=$NIBBLE_PORTAL_DIR/run"; then
            x=$(pgrep -P "$p" -x Xwayland | head -1)
            [ -n "$x" ] || continue
            mapfile -d '' -t argv </proc/"$x"/cmdline
            auth=
            for i in "${!argv[@]}"; do [ "${argv[$i]}" = "-auth" ] && auth=${argv[$((i + 1))]}; done
            export NIBBLE_PORTAL_X_DISPLAY=${argv[1]} NIBBLE_PORTAL_X_AUTH=$auth
        fi
    done
    export NIBBLE_PORTAL_TOKEN_FILE=$NIBBLE_PORTAL_DIR/token
    cd "$repo"
    case "${1:-backend}" in
        daemon) cargo test -p nibble-daemon --test portal -- --ignored --nocapture ;;
        password) cargo test -p nibble-clipboard --test portal -- --ignored --nocapture portal_password ;;
        image) cargo test -p nibble-clipboard --test portal -- --ignored --nocapture portal_image ;;
        clear) cargo test -p nibble-clipboard --test portal -- --ignored --nocapture portal_clear ;;
        *) cargo test -p nibble-clipboard --test portal -- --ignored --nocapture portal_roundtrip ;;
    esac
}

if [ "${1:-}" = "--inner" ]; then
    shift
    inner "$@"
else
    # build first, outside the session (HOME is redirected inside it)
    (cd "$repo" && cargo test -p nibble-clipboard --test portal --no-run && cargo test -p nibble-daemon --test portal --no-run)
    # one fresh session (and fresh grant) per test: a failed test leaves GTK sources and portal
    # sessions behind that disturb the next one
    rc=0
    for t in ${PORTAL_TESTS:-backend clear password image daemon}; do
        rm -rf "${NIBBLE_PORTAL_DIR:?}/home" "${NIBBLE_PORTAL_DIR:?}/token"
        "$here/headless-session.sh" "$0" --inner "$t" || rc=1
    done
    exit $rc
fi
