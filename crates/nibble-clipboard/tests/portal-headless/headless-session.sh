#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Start a headless GNOME Shell (Wayland) on a private D-Bus session and run a command inside it.
# Usage: headless-session.sh COMMAND [ARGS...]
# Everything lives under $NIBBLE_PORTAL_DIR (default /tmp/nibble-portal-headless-$UID); nothing outside it is touched.
set -euo pipefail

NIBBLE_PORTAL_DIR=${NIBBLE_PORTAL_DIR:-/tmp/nibble-portal-headless-$(id -u)}
mkdir -p "$NIBBLE_PORTAL_DIR/run" "$NIBBLE_PORTAL_DIR/home"
chmod 700 "$NIBBLE_PORTAL_DIR/run"

export XDG_RUNTIME_DIR="$NIBBLE_PORTAL_DIR/run"
export HOME="$NIBBLE_PORTAL_DIR/home"
export XDG_CONFIG_HOME="$HOME/.config" XDG_DATA_HOME="$HOME/.local/share" XDG_STATE_HOME="$HOME/.local/state"
export XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_DATA_DIRS=/usr/local/share:/usr/share
# CARGO_HOME/RUSTUP_HOME keep working after HOME was redirected
export CARGO_HOME=${CARGO_HOME:-/usr/local/cargo}

inner() {
    # runs inside dbus-run-session. A second private bus plays the "system bus" and hosts a fake
    # system bus (GNOME Shell aborts at startup without any).
    sysbus_pid=
    sys_addr="unix:path=$NIBBLE_PORTAL_DIR/system-bus.sock"
    rm -f "$NIBBLE_PORTAL_DIR/system-bus.sock"
    dbus-daemon --session --nofork --address="$sys_addr" --print-pid=3 3>"$NIBBLE_PORTAL_DIR/sysbus.pid" &
    sysbus_pid=$!
    sleep 0.5
    export DBUS_SYSTEM_BUS_ADDRESS="$sys_addr"
    extra_pids=
    if [ -n "${NIBBLE_ATSPI_ROOT:-}" ]; then
        # Optional AT-SPI so a script can click the consent dialog. NIBBLE_ATSPI_ROOT is a directory
        # with at-spi2-core extracted into it (`apt-get download at-spi2-core; dpkg -x`).
        a11y_addr="unix:path=$NIBBLE_PORTAL_DIR/a11y-bus.sock"
        rm -f "$NIBBLE_PORTAL_DIR/a11y-bus.sock"
        dbus-daemon --nofork --address="$a11y_addr" \
            --config-file="$NIBBLE_ATSPI_ROOT/usr/share/defaults/at-spi2/accessibility.conf" &
        extra_pids="$!"
        sleep 0.5
        python3 "$(dirname "$0")/a11y-bus.py" "$a11y_addr" &
        extra_pids="$extra_pids $!"
        AT_SPI_BUS_ADDRESS="$a11y_addr" "$NIBBLE_ATSPI_ROOT/usr/libexec/at-spi2-registryd" &
        extra_pids="$extra_pids $!"
        export GTK_A11Y=atspi
    fi
    shell_args=(--headless --wayland --virtual-monitor 1280x720)
    # XWayland is on by default; NIBBLE_NO_XWAYLAND=1 turns it off
    [ -n "${NIBBLE_NO_XWAYLAND:-}" ] && shell_args+=(--no-x11)
    gnome-shell "${shell_args[@]}" \
        >"$NIBBLE_PORTAL_DIR/gnome-shell.log" 2>&1 &
    shell_pid=$!
    trap 'kill $shell_pid $sysbus_pid $extra_pids 2>/dev/null || true; wait 2>/dev/null || true' EXIT
    # wait for the shell to own its bus name
    for _ in $(seq 1 60); do
        if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
            --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
            break
        fi
        sleep 0.5
    done
    "$@"
}

if [ "${1:-}" = "--inner" ]; then
    shift
    inner "$@"
else
    exec dbus-run-session -- "$0" --inner "$@"
fi
