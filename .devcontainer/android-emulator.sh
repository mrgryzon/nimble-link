#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Headless Android emulator helper for the dev container. x86_64 images only, KVM required.
#
# Usage: android-emulator.sh <command> [args]
#   install <api>        install system image (and the emulator, if not baked in)
#   create <api>         create the AVD nibble-api<api> (installs the image first)
#   start <api> [--foreground]
#                        boot the AVD headless, print its serial (emulator-<port>)
#   wait <api>           block until sys.boot_completed=1, print the serial
#   stop <api>           kill the emulator (adb emu kill)
#   serial <api>         print the serial for the API level
#   guard <serial>       exit 0 only for an emulator (emulator-* and ro.kernel.qemu=1)
#   list                 installed images, AVDs, running devices
#
# API levels: 30 33 35 36 37. Image flavour: google_apis
# (no Play Store images), override with NIBBLE_EMU_FLAVOR=default.
#
# Device guard: this script only ever talks to
# `emulator-*` serials and runs `guard` before every adb command it issues.
# Callers must also always pass `adb -s <serial>` (or ANDROID_SERIAL).
#
# Environment: NIBBLE_EMU_MEMORY (MB, default 2048), NIBBLE_EMU_CORES (default 2),
# NIBBLE_EMU_SNAPSHOT=1 (use quickboot snapshots; default is a clean cold boot
# without saving, so every test run starts from the same state).
set -euo pipefail

ANDROID_HOME="${ANDROID_HOME:-/opt/android-sdk}"
# Extra SDK packages that live in a (volume-backed) directory instead of the image:
# the emulator itself when it is not baked in, and non-default system images.
EXTRA_SDK="${NIBBLE_EMU_EXTRA_SDK:-/opt/android-sdk-extra}"
export ANDROID_AVD_HOME="${ANDROID_AVD_HOME:-$HOME/.android/avd}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export ANDROID_HOME
FLAVOR="${NIBBLE_EMU_FLAVOR:-google_apis}"

die() { echo "android-emulator: $*" >&2; exit 1; }
api_arg() { case "${1:-}" in 30 | 33 | 35 | 36 | 37) ;; *) die "API must be one of 30 33 35 36 37, got '${1:-}'" ;; esac; }
# API 37 images are published as android-37.0
api_dir() { if [ "$1" = 37 ]; then echo "android-37.0"; else echo "android-$1"; fi; }
pkg() { echo "system-images;$(api_dir "$1");$FLAVOR;x86_64"; }
sysdir() { echo "system-images/$(api_dir "$1")/$FLAVOR/x86_64"; }
avd_name() { echo "nibble-api$1"; }
# One fixed console port per API level, so serials are predictable (37 -> emulator-5554).
port() { case "$1" in 37) echo 5554 ;; 36) echo 5556 ;; 35) echo 5558 ;; 33) echo 5560 ;; 30) echo 5562 ;; esac; }
serial() { echo "emulator-$(port "$1")"; }

# Make packages from $EXTRA_SDK visible inside $ANDROID_HOME (symlinks).
link_extra() {
    [ -d "$EXTRA_SDK" ] || return 0
    local d name
    if [ -d "$EXTRA_SDK/emulator" ] && [ ! -e "$ANDROID_HOME/emulator" ]; then
        ln -s "$EXTRA_SDK/emulator" "$ANDROID_HOME/emulator" || true
    fi
    if [ -d "$EXTRA_SDK/system-images" ]; then
        mkdir -p "$ANDROID_HOME/system-images" 2>/dev/null || true
        for d in "$EXTRA_SDK"/system-images/*; do
            [ -d "$d" ] || continue
            name=$(basename "$d")
            [ -e "$ANDROID_HOME/system-images/$name" ] || ln -s "$d" "$ANDROID_HOME/system-images/$name" || true
        done
    fi
    [ -e "$ANDROID_HOME/.knownPackages" ] || true
}

image_installed() { [ -f "$ANDROID_HOME/$(sysdir "$1")/system.img" ]; }
emulator_bin() { [ -x "$ANDROID_HOME/emulator/emulator" ]; }

have_kvm() { [ -c /dev/kvm ] && [ -r /dev/kvm ] && [ -w /dev/kvm ]; }
need_kvm() {
    [ -c /dev/kvm ] || die "/dev/kvm is missing. Rebuild the dev container (runArgs has --device=/dev/kvm)."
    have_kvm || die "/dev/kvm is not accessible for $(id -un); run: sudo chmod 666 /dev/kvm (container-local) and retry."
}

cmd_install() {
    api_arg "${1:-}"
    link_extra
    local want=()
    emulator_bin || want+=("emulator" "platform-tools")
    image_installed "$1" || want+=("$(pkg "$1")")
    if [ "${#want[@]}" -eq 0 ]; then echo "already installed: emulator, $(pkg "$1")"; return 0; fi
    mkdir -p "$EXTRA_SDK"
    # Licences were accepted for the main SDK in the image; mirror them for the extra root.
    mkdir -p "$EXTRA_SDK/licenses"
    cp -n "$ANDROID_HOME"/licenses/* "$EXTRA_SDK/licenses/" 2>/dev/null || true
    echo "installing into $EXTRA_SDK: ${want[*]}"
    sdkmanager --sdk_root="$EXTRA_SDK" --install "${want[@]}"
    link_extra
    emulator_bin || die "emulator missing after install"
    image_installed "$1" || die "$(pkg "$1") missing after install"
}

cmd_create() {
    api_arg "${1:-}"
    cmd_install "$1"
    local name; name=$(avd_name "$1")
    mkdir -p "$ANDROID_AVD_HOME"
    if [ -d "$ANDROID_AVD_HOME/$name.avd" ]; then echo "AVD $name exists"; return 0; fi
    echo no | avdmanager create avd --force -n "$name" -k "$(pkg "$1")" -d pixel_6
    local cfg="$ANDROID_AVD_HOME/$name.avd/config.ini"
    # Headless test device: smaller RAM, no sensors/camera we do not need.
    sed -i -e '/^hw.ramSize=/d' -e '/^hw.keyboard=/d' -e '/^hw.camera.back=/d' -e '/^hw.camera.front=/d' "$cfg"
    {
        echo "hw.ramSize=${NIBBLE_EMU_MEMORY:-2048}"
        echo "hw.keyboard=yes"
        echo "hw.camera.back=none"
        echo "hw.camera.front=none"
    } >>"$cfg"
}

# Refuse anything that is not provably an emulator.
cmd_guard() {
    local s="${1:-}"
    case "$s" in emulator-[0-9]*) ;; *) die "guard: '$s' is not an emulator-* serial; refusing" ;; esac
    local devices; devices=$(adb devices | awk -v s="$s" '$1 == s && $2 == "device" { print "yes" }')
    [ "$devices" = yes ] || die "guard: $s is not online in 'adb devices'"
    local q; q=$(adb -s "$s" shell getprop ro.kernel.qemu | tr -d '\r')
    [ "$q" = 1 ] || die "guard: $s has ro.kernel.qemu='$q', not an emulator; refusing"
}

emulator_args() {
    local api=$1
    local args=(-avd "$(avd_name "$api")" -port "$(port "$api")"
        -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect
        -accel on -cores "${NIBBLE_EMU_CORES:-2}" -memory "${NIBBLE_EMU_MEMORY:-2048}"
        -no-metrics -netfast)
    if [ "${NIBBLE_EMU_SNAPSHOT:-0}" != 1 ]; then args+=(-no-snapshot); fi
    printf '%s\n' "${args[@]}"
}

cmd_start() {
    api_arg "${1:-}"
    local api=$1 fg=${2:-}
    need_kvm
    cmd_create "$api"
    local s; s=$(serial "$api")
    if adb devices | awk '{print $1}' | grep -qx "$s"; then echo "$s already running"; return 0; fi
    # Nothing runs on this port, so any lock left in the AVD is stale (crash, docker kill).
    rm -rf "$ANDROID_AVD_HOME/$(avd_name "$api").avd"/*.lock
    local args; mapfile -t args < <(emulator_args "$api")
    if [ "$fg" = --foreground ]; then
        echo "starting $s in foreground" >&2
        exec "$ANDROID_HOME/emulator/emulator" "${args[@]}"
    fi
    local log="${TMPDIR:-/tmp}/nibble-emulator-$api.log"
    nohup setsid "$ANDROID_HOME/emulator/emulator" "${args[@]}" >"$log" 2>&1 &
    echo "emulator pid $! log $log" >&2
    echo "$s"
}

cmd_wait() {
    api_arg "${1:-}"
    local s timeout=${NIBBLE_EMU_BOOT_TIMEOUT:-600} t0=$SECONDS
    s=$(serial "$1")
    # Never `adb wait-for-device` without -s: only look at our serial.
    until adb devices | awk -v s="$s" '$1 == s && $2 == "device" { f = 1 } END { exit !f }'; do
        [ $((SECONDS - t0)) -lt "$timeout" ] || die "timeout waiting for $s to appear"
        sleep 2
    done
    cmd_guard "$s"
    until [ "$(adb -s "$s" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do
        [ $((SECONDS - t0)) -lt "$timeout" ] || die "timeout waiting for sys.boot_completed on $s"
        sleep 2
    done
    echo "$s booted in $((SECONDS - t0))s (ro.build.version.sdk=$(adb -s "$s" shell getprop ro.build.version.sdk | tr -d '\r'))" >&2
    echo "$s"
}

cmd_stop() {
    api_arg "${1:-}"
    local s; s=$(serial "$1")
    cmd_guard "$s"
    adb -s "$s" emu kill >/dev/null || true
    echo "stopped $s"
}

cmd_list() {
    echo "== installed system images"; ls -d "$ANDROID_HOME"/system-images/*/*/* 2>/dev/null || true
    echo "== AVDs"; basename -a "$ANDROID_AVD_HOME"/*.avd 2>/dev/null || true
    echo "== adb devices"; adb devices -l
}

main() {
    local c=${1:-}
    shift || true
    case "$c" in
    install) cmd_install "$@" ;;
    create) cmd_create "$@" ;;
    start) cmd_start "$@" ;;
    wait) cmd_wait "$@" ;;
    stop) cmd_stop "$@" ;;
    serial) api_arg "${1:-}"; serial "$1" ;;
    guard) cmd_guard "$@" ;;
    list) cmd_list ;;
    *) sed -n '4,26p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 2 ;;
    esac
}
main "$@"
