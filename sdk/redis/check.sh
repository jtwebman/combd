#!/bin/sh
# redis in a cell acts as redis does: the suite on the real one and a real
# connection, then in combd on a pool, on the same Redis. The two may differ
# only where differences.txt says. `./check.sh write` writes that file.
#
# Needs COMBD_REDIS_TEST, a Redis this may keep keys in that begin with
# `combd-suite:`, and combd (COMBD, or ../../combd/target/release/combd).
set -e
cd "$(dirname "$0")"
here=$PWD
combd=${COMBD:-$PWD/../../combd/target/release/combd}
[ -n "$COMBD_REDIS_TEST" ] || { echo "redis: skipped: set COMBD_REDIS_TEST"; exit 0; }
[ -d "$(rustc --print target-libdir --target wasm32-wasip1 2>/dev/null)" ] || { echo "redis: skipped: rustup target add wasm32-wasip1"; exit 0; }
out=$(mktemp -d)
# One at a time on this machine: they'd have each other's rows.
lock=${TMPDIR:-/tmp}/combd-redis-suite
until (set -C; echo $$ >"$lock") 2>/dev/null; do
    kill -0 "$(cat "$lock" 2>/dev/null)" 2>/dev/null || rm -f "$lock"
    sleep 1
done
trap 's=$?; [ -z "$node" ] || kill "$node" 2>/dev/null || true; rm -rf "$out" "$lock" "$here/suite/combd.dev.toml"; [ $s = 0 ] || echo "redis: stopped (exit $s)"' EXIT
# Each of its features alone, as an app may have it.
for f in "" acl streams geospatial script num-bigint json bloom vector-sets search_unfinished connection-manager tokio-rustls-comp uuid rust_decimal bigdecimal bytes ahash hashbrown; do
    cargo check -q --target wasm32-wasip1 --no-default-features --features "$f" || { echo "redis: it doesn't build with only: $f"; exit 1; }
done
(cd ../../examples/scores && cargo build -q --release --target wasm32-wasip1) || { echo "redis: examples/scores doesn't build"; exit 1; }
cd suite
cargo build -q
native=target/debug/redis-suite
$native >"$out/native"
(umask 077 && printf '[secrets]\nredis-url = "%s"\n' "$COMBD_REDIS_TEST" >combd.dev.toml)
# (Below what combd's tests take, and what the system gives to clients.)
port=$((10000 + $$ % 9000))
COMBD_DATA="$out/data" "$combd" dev . $port >"$out/log" 2>&1 &
node=$!
until grep -q "listening on" "$out/log"; do
    kill -0 $node 2>/dev/null || { cat "$out/log"; exit 1; }
    sleep 0.2
done
get() { curl -sS -m 60 -H 'host: suite.localhost' "http://127.0.0.1:$port/$1"; }
for name in $($native --names); do get "$name"; done >"$out/cell"
diff "$out/native" "$out/cell" | grep '^[<>]' >"$out/differences" || true
[ "$1" != write ] || cp "$out/differences" ../differences.txt
diff ../differences.txt "$out/differences" || { echo "redis: a cell's results differ in a new way (above)"; exit 1; }
# In an object, which has the pool too.
get object/1/x >"$out/object"
grep '^transactions ' "$out/native" | diff - "$out/object" || { echo "redis: an object's results differ (above)"; exit 1; }
# One connection for every request: each one's WATCH is its own, and one that
# stops halfway leaves nothing behind.
many() { for i in $(seq "$2"); do get "$1" >>"$out/$1" 2>&1 & jobs="$jobs $!"; done; wait $jobs; jobs=; }
mkdir "$out/shared"
get shared/clean >/dev/null
many shared/leave 40
many shared/crash 3
many shared/incr 100
many shared/add 30
[ "$(sort -u "$out/shared/add" "$out/shared/incr" "$out/shared/leave")" = 0 ] || { sort "$out"/shared/* | uniq -c; echo "redis: some requests failed"; exit 1; }
[ "$(get shared/count) $(get shared/count-incr)" = "30 100" ] || { echo "redis: want 30 and 100, got $(get shared/count) and $(get shared/count-incr)"; exit 1; }
# What a request held goes when it's over (more requests than instances), and
# a connection that's lost as it watches isn't the request's for good.
for i in $(seq 60); do get shared/leases; done >"$out/leases"
[ "$(sort -u "$out/leases")" = 1 ] || { sort "$out/leases" | uniq -c; echo "redis: leases of requests that are over were kept"; exit 1; }
[ "$(get shared/lost)" = 1 ] || { echo "redis: a WATCH on a lost connection: $(get shared/lost)"; exit 1; }
get shared/clean >/dev/null
echo "redis: ok"
