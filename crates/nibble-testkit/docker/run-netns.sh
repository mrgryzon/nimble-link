#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Three `nibble` peers in three containers on a dedicated docker network: pair over the
# container network, sync text with mDNS discovery only, measure latency, restart one peer and
# check rediscovery by mDNS. Stands in for machines on a LAN: they pair via the CLI link and sync text
# both ways with p95 under 200 ms (the CLI is the same binary on every side).
#
# Needs: docker CLI with a daemon, the debian:trixie-slim image (pulled on first use), cargo.
# Never uses the host network: every container and the network are created here, labelled
# `nibble-test=netns`, and removed on exit (also on failure or Ctrl-C).
#
#   crates/nibble-testkit/docker/run-netns.sh
#
# Environment:
#   COPIES=100            copies in the latency phase (spread over the three nodes)
#   P95_LIMIT_MS=200      fail if the p95 latency is above this
#   SKIP_BUILD=1          use the existing target/release/nibble
#   KEEP=1                leave containers and network up (remove them with: docker rm -f
#                         $(docker ps -aq --filter label=nibble-test=netns); docker network
#                         rm <name>)
#
# GitHub runs it weekly.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../../.." && pwd)
label="nibble-test=netns"
run="m19b-$$"
net="nibble-$run"
image="debian:trixie-slim"
copies=${COPIES:-100}
p95_limit=${P95_LIMIT_MS:-200}
nodes=(n1 n2 n3)
kinds=(pc phone pc)
created=()
net_created=0
workdir=$(mktemp -d)

elapsed() { awk -v a="$1" -v b="$(date +%s.%N)" 'BEGIN { printf "%.1f", b - a }'; }
log() { printf '== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; dump_logs; exit 1; }

cname() { echo "nibble-$run-$1"; }
# dx <node> <command...>: run a command in the node's container.
dx() { local n=$1; shift; docker exec "$(cname "$n")" "$@"; }
kind_of() { local i; for i in "${!nodes[@]}"; do [ "${nodes[$i]}" = "$1" ] && echo "${kinds[$i]}"; done; }
# nb <node>: the nibble command line prefix inside the container.
nb() { echo "nibble --data-dir /data --name $1 --kind $(kind_of "$1")"; }

dump_logs() {
    local n
    for n in "${nodes[@]}"; do
        if docker inspect "$(cname "$n")" >/dev/null 2>&1; then
            printf '%s\n' "---- $n stderr (last 25 lines)" >&2
            dx "$n" tail -n 25 /tmp/err 2>/dev/null >&2 || true
        fi
    done
}

cleanup() {
    local rc=$?
    set +e
    if [ "${KEEP:-0}" = 1 ]; then
        log "KEEP=1: leaving ${created[*]:-nothing} and network $net up"
    else
        local c
        for c in "${created[@]}"; do docker rm -f "$c" >/dev/null 2>&1; done
        [ "$net_created" = 1 ] && docker network rm "$net" >/dev/null 2>&1
        local left
        left=$(docker ps -aq --filter "label=$label" --filter "name=nibble-$run-" | wc -l)
        log "teardown: containers and network removed ($left of this run left)"
    fi
    rm -rf "$workdir"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------------------------------------------------------------- build
if [ "${SKIP_BUILD:-0}" != 1 ]; then
    log "building nibble (release)"
    (cd "$root" && cargo build --release --locked -p nibble-cli)
fi
bin="$root/target/release/nibble"
[ -x "$bin" ] || fail "no binary at $bin"

# ---------------------------------------------------------------- network and containers
log "network $net and containers (image $image)"
docker network create --label "$label" "$net" >/dev/null
net_created=1
for n in "${nodes[@]}"; do
    c=$(cname "$n")
    docker run -d --init --name "$c" --hostname "$n" --label "$label" --network "$net" \
        "$image" sleep infinity >/dev/null
    created+=("$c")
    docker cp "$bin" "$c:/usr/local/bin/nibble"
    dx "$n" sh -c 'mkdir -p /data && mkfifo /tmp/in /tmp/out && : > /tmp/err && : > /tmp/recv && : > /tmp/sent'
    # Time-stamps every line the peer prints (bash's $EPOCHREALTIME: no fork per line). It
    # holds the FIFO open read-write, so it survives a restart of the peer.
    docker exec -d "$c" bash -c 'export LC_ALL=C; exec 3<>/tmp/out
        while IFS= read -r l <&3; do printf "%s %s\n" "$EPOCHREALTIME" "$l" >> /tmp/recv; done'
    ip=$(docker inspect -f "{{(index .NetworkSettings.Networks \"$net\").IPAddress}}" "$c")
    echo "   $n: container $c, $ip, kind $(kind_of "$n")"
done

# ---------------------------------------------------------------- optional: the ignored mDNS test
log "nibble-discovery mdns_roundtrip (ignored test) inside n1"
if (cd "$root" && cargo test --release --locked -p nibble-discovery --features mdns --no-run \
        --message-format=json >"$workdir/nd-build.json" 2>"$workdir/nd-build.log"); then
    nd=$(grep '"executable":"' "$workdir/nd-build.json" | grep '"profile":{[^}]*"test":true' \
        | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n1)
    [ -n "$nd" ] || fail "no test executable in the cargo output"
    case $nd in /*) ;; *) nd="$root/$nd" ;; esac
    docker cp "$nd" "$(cname n1):/tmp/nibble-discovery-tests"
    dx n1 /tmp/nibble-discovery-tests --ignored mdns_roundtrip --nocapture 2>&1 | sed 's/^/   /' \
        || fail "mdns_roundtrip failed in the container"
else
    tail -n 20 "$workdir/nd-build.log" >&2
    fail "could not build the nibble-discovery tests"
fi

# ---------------------------------------------------------------- pairing over the container network
# pair_over_network <responder> <initiator> [code]: the responder opens a window and prints the link
# to a file in its container; the link is piped to the initiator's `pair -` (never echoed). With
# `code` it is an 8-digit code, and the initiator finds the responder by its name over mDNS.
pair_over_network() {
    local r=$1 i=$2 show="--no-qr" enter="-"
    [ "${3:-}" = code ] && show="--code" enter="enter $r -"
    dx "$r" rm -f /tmp/link /tmp/pair.rc
    docker exec -d "$(cname "$r")" sh -c "$(nb "$r") pair show --print-link $show >/tmp/link 2>/tmp/pair.err; echo \$? >/tmp/pair.rc"
    for _k in $(seq 1 60); do
        dx "$r" test -s /tmp/link && break
        sleep 0.5
    done
    dx "$r" test -s /tmp/link || fail "$r: no pairing link or code"
    dx "$r" cat /tmp/link | docker exec -i "$(cname "$i")" sh -c "$(nb "$i") pair $enter" >"$workdir/pair-$r-$i.out" 2>&1 \
        || { sed 's/nibble:\/\/[^ ]*/<link>/' "$workdir/pair-$r-$i.out" >&2; fail "$i: pair $enter failed"; }
    for _k in $(seq 1 60); do
        dx "$r" test -s /tmp/pair.rc && break
        sleep 0.5
    done
    [ "$(dx "$r" cat /tmp/pair.rc)" = 0 ] || fail "$r: pair show did not finish with success"
    echo "   paired $r (responder) <- $i (initiator${3:+, $3}): $(grep -c paired "$workdir/pair-$r-$i.out") confirmation line(s)"
}

log "pairing (links and the code go over the container network, mDNS on)"
pair_over_network n1 n2
pair_over_network n1 n3
pair_over_network n2 n3 code
for n in "${nodes[@]}"; do
    [ "$(dx "$n" sh -c "$(nb "$n") peers --json" | grep -o '"name"' | wc -l)" = 2 ] \
        || fail "$n does not have two peers"
    # No cached address from pairing: from here on peers can only find each other by mDNS.
    dx "$n" rm -f /data/addrs.json
done

# ---------------------------------------------------------------- run, with mDNS only
# start_peer <node> [extra run args]: runs in the background; its pid is in /tmp/pid.
start_peer() {
    local n=$1; shift
    docker exec -d "$(cname "$n")" sh -c "echo \$\$ >/tmp/pid; exec $(nb "$n") $* run --stdin <>/tmp/in >/tmp/out 2>>/tmp/err"
}
# shellcheck disable=SC2016  # $(cat ...) must expand inside the container
stop_peer() { dx "$1" sh -c 'kill "$(cat /tmp/pid)"'; }
# wait_until <seconds> <description> <command...>
wait_until() {
    local secs=$1 what=$2 _k; shift 2
    for _k in $(seq 1 $((secs * 4))); do
        "$@" >/dev/null 2>&1 && return 0
        sleep 0.25
    done
    fail "timed out after ${secs}s: $what"
}
connected_to() { dx "$1" grep -q "^peer: $2 .* connected" /tmp/err; }

log "starting the three peers (no --manual, no --no-mdns)"
for n in "${nodes[@]}"; do start_peer "$n"; done
t0=$(date +%s.%N)
for a in "${nodes[@]}"; do
    for b in "${nodes[@]}"; do
        [ "$a" = "$b" ] || wait_until 60 "$a connected to $b through mDNS" connected_to "$a" "$b"
    done
done
echo "   full mesh up through mDNS after $(elapsed "$t0") s"

# ---------------------------------------------------------------- sync both ways, every node
log "one copy on every node reaches the other two"
for s in "${nodes[@]}"; do
    dx "$s" bash -c "echo \"hello from $s\" > /tmp/in"
    for r in "${nodes[@]}"; do
        [ "$r" = "$s" ] && continue
        wait_until 20 "$r receives from $s" dx "$r" grep -q "hello from $s\$" /tmp/recv
    done
    sleep 0.6
done
echo "   all 6 directed transfers arrived"

# ---------------------------------------------------------------- latency
log "latency: $copies copies, round robin over the three nodes"
for n in "${nodes[@]}"; do dx "$n" sh -c ': > /tmp/recv; : > /tmp/sent'; done
for i in $(seq 1 "$copies"); do
    s=${nodes[$((i % 3))]}
    # The timestamp is taken immediately before the line enters the peer's stdin.
    dx "$s" bash -c "export LC_ALL=C; printf '%s c$i-$s\n' \"\$EPOCHREALTIME\" >> /tmp/sent; echo c$i-$s > /tmp/in"
    sleep 0.12
done
sleep 3
for n in "${nodes[@]}"; do
    dx "$n" cat /tmp/sent > "$workdir/sent-$n"
    dx "$n" cat /tmp/recv > "$workdir/recv-$n"
done
cat "$workdir"/sent-* > "$workdir/sent-all"
: > "$workdir/lat"
for n in "${nodes[@]}"; do
    awk -v me="$n" 'NR==FNR { sent[$2] = $1; next }
        { id = $2; if (id in sent) {
            if (id ~ ("-" me "$")) { print "ECHO " id; next }
            seen[id]++; printf "%.3f\n", ($1 - sent[id]) * 1000 } }' \
        "$workdir/sent-all" "$workdir/recv-$n" >> "$workdir/lat"
done
grep -q '^ECHO' "$workdir/lat" && fail "a node received its own copy back"
n_lat=$(wc -l < "$workdir/lat")
# Every copy reaches both other nodes, exactly once each (the offer rate limit coalesces
# nothing here: at most one copy per 0.12 s over three senders).
expected=$((copies * 2))
[ "$n_lat" -eq "$expected" ] || fail "$n_lat of $expected deliveries arrived"
for n in "${nodes[@]}"; do
    dups=$(awk '{print $2}' "$workdir/recv-$n" | sort | uniq -d | wc -l)
    [ "$dups" = 0 ] || fail "$n received $dups copies twice"
done
sort -n "$workdir/lat" > "$workdir/lat.sorted"
pct() { awk -v p="$1" '{ a[NR] = $1 } END { i = int(p / 100 * NR + 0.999999); if (i < 1) i = 1; print a[i] }' "$workdir/lat.sorted"; }
p50=$(pct 50); p95=$(pct 95); pmax=$(pct 100)
echo "   deliveries $n_lat/$expected, p50 ${p50} ms, p95 ${p95} ms, max ${pmax} ms"
awk -v p="$p95" -v l="$p95_limit" 'BEGIN { exit !(p < l) }' || fail "p95 ${p95} ms is not below ${p95_limit} ms"

# ---------------------------------------------------------------- restart and rediscovery
log "restart n2's process on a new port and with no cached addresses: rediscovery by mDNS"
before1=$(dx n1 grep -c '^peer: n2 .* connected' /tmp/err || true)
before3=$(dx n3 grep -c '^peer: n2 .* connected' /tmp/err || true)
stop_peer n2
wait_until 20 "n2 stopped" sh -c "! docker exec $(cname n2) sh -c 'kill -0 \$(cat /tmp/pid)'"
dx n2 rm -f /data/addrs.json
# A new port: the addresses the others hold for n2 are stale, only mDNS can tell them.
t0=$(date +%s.%N)
start_peer n2 --port 0
wait_until 60 "n1 sees n2 connect again" sh -c \
    "[ \$(docker exec $(cname n1) grep -c '^peer: n2 .* connected' /tmp/err) -gt $before1 ]"
wait_until 60 "n3 sees n2 connect again" sh -c \
    "[ \$(docker exec $(cname n3) grep -c '^peer: n2 .* connected' /tmp/err) -gt $before3 ]"
echo "   n2 reconnected to n1 and n3 after $(elapsed "$t0") s"
for s in n1 n2 n3; do
    dx "$s" bash -c "echo \"after restart from $s\" > /tmp/in"
    for r in "${nodes[@]}"; do
        [ "$r" = "$s" ] && continue
        wait_until 20 "$r receives 'after restart' from $s" dx "$r" grep -q "after restart from $s\$" /tmp/recv
    done
    sleep 0.6
done
echo "   sync works in all directions after the restart"

for n in "${nodes[@]}"; do
    dx "$n" grep -q 'pin failure' /tmp/err && fail "$n logged a pin failure"
done
log "PASS"
