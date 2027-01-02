#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Real-Avahi test of the Avahi D-Bus fallback (ADR 0005).
#
# Containers on a dedicated, labelled docker bridge network (never the host network):
#   av   avahi-daemon with `disallow-other-stacks=yes` + system D-Bus; runs `disc_peer --backend auto`
#        (mdns-sd must fail to bind 5353, the Avahi backend takes over)
#   sd   no Avahi; runs `disc_peer --backend mdns` (mdns-sd), the other half of the mixed pair
#   ref  avahi-daemon in the default configuration; `avahi-browse -r` shows what an Avahi
#        observer sees (SRV host name, port, TXT)
# Checks: mdns-sd alone fails on `av`; Avahi backend advertises and browses; `sd` finds `av`
# and `av` finds `sd` (mixed backends); the SRV host seen by `ref` is the rotating `<tag>.local`
# and not the system host name of `av`.
#
# Needs: docker CLI with a daemon, debian:trixie-slim (apt inside the image build needs internet),
# cargo. Containers and network are removed on exit (KEEP=1 keeps them). GitHub runs it weekly.
#
#   crates/nibble-discovery/docker/avahi-fallback.sh      (SKIP_BUILD=1 reuses the example binary)
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../../.." && pwd)
label="nibble-test=avahi-fallback"
run="avahi-$$"
net="nibble-$run"
image="nibble-avahi-fallback-test:1"
created=()
declare -A ips
net_created=0
workdir=$(mktemp -d)

log() { printf '== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
cname() { echo "nibble-$run-$1"; }
dx() { local n=$1; shift; docker exec "$(cname "$n")" "$@"; }

cleanup() {
    local rc=$?
    set +e
    if [ "${KEEP:-0}" = 1 ]; then
        log "KEEP=1: leaving ${created[*]:-nothing} and network $net up"
    else
        local c
        for c in "${created[@]}"; do docker rm -f "$c" >/dev/null 2>&1; done
        [ "$net_created" = 1 ] && docker network rm "$net" >/dev/null 2>&1
    fi
    rm -rf "$workdir"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if [ "${SKIP_BUILD:-0}" != 1 ]; then
    log "building the disc_peer example (release)"
    (cd "$root" && cargo build --release --locked -p nibble-discovery --features mdns,avahi --example disc_peer)
fi
bin="$root/target/release/examples/disc_peer"
[ -x "$bin" ] || fail "no binary at $bin"

if ! docker image inspect "$image" >/dev/null 2>&1; then
    log "building image $image (Debian trixie + avahi-daemon, avahi-utils, dbus)"
    docker build -q --label "$label" -t "$image" - >/dev/null <<'DOCKERFILE'
FROM debian:trixie-slim
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    avahi-daemon avahi-utils dbus iproute2 procps && rm -rf /var/lib/apt/lists/*
DOCKERFILE
fi

log "network $net and containers"
docker network create --label "$label" "$net" >/dev/null
net_created=1
for n in av sd ref; do
    c=$(cname "$n")
    docker run -d --init --name "$c" --hostname "host-$n" --label "$label" --network "$net" \
        "$image" sleep infinity >/dev/null
    created+=("$c")
    docker cp "$bin" "$c:/usr/local/bin/disc_peer"
    ip=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" "$c")
    echo "   $n: $c, $ip"
    ips[$n]=$ip
done

start_avahi() { # node [extra conf line under [server]]
    dx "$1" sh -c 'mkdir -p /run/dbus && rm -f /run/dbus/pid && dbus-daemon --system --fork'
    if [ -n "${2:-}" ]; then
        dx "$1" sed -i "s/^\[server\]/[server]\n$2/" /etc/avahi/avahi-daemon.conf
    fi
    dx "$1" avahi-daemon -D
    for _k in $(seq 1 40); do
        dx "$1" avahi-daemon --check >/dev/null 2>&1 && return 0
        sleep 0.25
    done
    fail "$1: avahi-daemon did not start"
}
log "avahi-daemon: av with disallow-other-stacks=yes, ref with the default configuration"
start_avahi av "disallow-other-stacks=yes"
start_avahi ref
dx av grep -n "disallow-other-stacks" /etc/avahi/avahi-daemon.conf | sed 's/^/   /'
dx av sh -c 'ss -ulnp 2>/dev/null | grep 5353 || true' | sed 's/^/   av 5353: /'

hex() { head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
ka=$(hex)
kb=$(hex)

log "1. mdns-sd alone on av (disallow-other-stacks=yes) must fail at start"
if out=$(dx av disc_peer --backend mdns --key "$ka" --peer-key "$kb" --secs 3 2>&1); then
    fail "mdns-sd started although Avahi owns 5353 exclusively: $out"
fi
echo "$out" | grep -q "Address already in use" || fail "unexpected mdns-sd failure: $out"
echo "   OK: $(echo "$out" | grep -o "socket bind[^']*" | head -n1)"

log "2. mixed pair: av (auto -> Avahi) and sd (mdns-sd) find each other"
secs=40
docker exec "$(cname av)" disc_peer --backend auto --key "$ka" --peer-key "$kb" --port 41111 --secs $secs --pair-name "PC-av" \
    >"$workdir/av.out" 2>&1 &
pid_av=$!
docker exec "$(cname sd)" disc_peer --backend mdns --key "$kb" --peer-key "$ka" --port 42222 --secs $secs --pair-name "PC-sd" \
    >"$workdir/sd.out" 2>&1 &
pid_sd=$!

# The observer on ref sees the Avahi registration of av (and sd's mdns-sd one).
seen=""
for _k in $(seq 1 30); do
    seen=$(dx ref avahi-browse -rpt -d local _nibble._udp 2>/dev/null | grep '^=' || true)
    [ "$(echo "$seen" | grep -c .)" -ge 2 ] && break
    sleep 1
done
# shellcheck disable=SC2001
sed 's/^/   ref sees: /' <<<"$seen"
av_line=$(echo "$seen" | grep ";41111;" || true)
[ -n "$av_line" ] || fail "ref does not see the Avahi-published service of av (port 41111)"
srv_host=$(echo "$av_line" | cut -d';' -f7)
srv_addr=$(echo "$av_line" | cut -d';' -f8)
txt=$(echo "$av_line" | cut -d';' -f10)
echo "   av service: SRV host $srv_host, address $srv_addr, TXT $txt"
echo "$srv_host" | grep -Eq '^[a-z2-7]{16}\.local$' || fail "SRV host of av is not <tag>.local: $srv_host"
[ "$srv_addr" = "${ips[av]}" ] || fail "address of av is $srv_addr, expected ${ips[av]}"
[ "$txt" = '"v=1"' ] || fail "TXT is $txt"
echo "$seen" | grep -q "host-av" && fail "the system host name of av appears in the browse result"
echo "   OK: SRV host is the rotating tag host, TXT is v=1, no system host name in the SRV/A of our service"

wait $pid_av || { cat "$workdir/av.out" >&2; fail "av did not resolve sd"; }
wait $pid_sd || { cat "$workdir/sd.out" >&2; fail "sd did not resolve av"; }
sed 's/^/   av: /' "$workdir/av.out"
sed 's/^/   sd: /' "$workdir/sd.out"
grep -q "^mdns-sd failed: .*Address already in use" "$workdir/av.out" || fail "av did not fall back from mdns-sd"
grep -q "^RESOLVED .*${ips[sd]}:42222" "$workdir/av.out" || fail "av resolved no address of sd (${ips[sd]}:42222)"
grep -q "^RESOLVED .*${ips[av]}:41111" "$workdir/sd.out" || fail "sd resolved no address of av (${ips[av]}:41111)"
grep -q "^PAIRING PC-sd laptop .*${ips[sd]}:42222" "$workdir/av.out" || fail "av does not list sd's window with a code"
grep -q "^PAIRING PC-av laptop .*${ips[av]}:41111" "$workdir/sd.out" || fail "sd does not list av's window with a code"
echo "   OK: both directions, mixed backends, both services"

log "3. avahi-daemon restart on av: the backend registers again"
docker exec "$(cname av)" disc_peer --backend avahi --key "$ka" --peer-key "$kb" --port 43333 --secs 45 \
    >"$workdir/av2.out" 2>&1 &
pid_av2=$!
sees_43333() { dx ref avahi-browse -rpt -d local _nibble._udp 2>/dev/null | grep -q ';43333;'; }
wait_until() { local secs=$1 what=$2 _k; shift 2; for _k in $(seq 1 "$secs"); do "$@" && return 0; sleep 1; done; fail "timed out after ${secs}s: $what"; }
wait_until 20 "ref sees av on port 43333" sees_43333
# shellcheck disable=SC2016  # expands inside the container
dx av sh -c 'kill "$(cat /run/avahi-daemon/pid)"'
for _k in $(seq 1 20); do dx av avahi-daemon --check >/dev/null 2>&1 || break; sleep 0.5; done
dx ref avahi-browse -rpt -d local _nibble._udp 2>/dev/null | grep -q ';43333;' \
    && echo "   (note: ref still caches the old record; waiting for the goodbye/new registration)"
dx av avahi-daemon -D
wait_until 30 "avahi-daemon is back on av" dx av avahi-daemon --check
sleep 6
# The old record may linger in ref's cache; the new registration refreshes it. Check on av itself.
wait_until 30 "av re-registered on the restarted avahi-daemon" \
    sh -c "docker exec $(cname av) avahi-browse -rpt -d local _nibble._udp 2>/dev/null | grep -q ';43333;'"
echo "   OK: service visible on the restarted avahi-daemon"
wait $pid_av2 || true
log "PASS"
