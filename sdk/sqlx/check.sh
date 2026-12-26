#!/bin/sh
# sqlx in a cell acts as sqlx does: the suite on real sqlx and a real
# connection, then in combd on a pool, on the same Postgres. The two may
# differ only where differences.txt says. `./check.sh write` writes that file.
#
# Needs COMBD_PG_TEST, a Postgres this may make tables and a database in, and
# combd (COMBD, or ../../combd/target/release/combd).
set -e
cd "$(dirname "$0")"
here=$PWD
combd=${COMBD:-$PWD/../../combd/target/release/combd}
[ -n "$COMBD_PG_TEST" ] || { echo "sqlx: skipped: set COMBD_PG_TEST"; exit 0; }
[ -d "$(rustc --print target-libdir --target wasm32-wasip1 2>/dev/null)" ] || { echo "sqlx: skipped: rustup target add wasm32-wasip1"; exit 0; }
out=$(mktemp -d)
# One at a time on this machine: they'd have each other's rows.
lock=${TMPDIR:-/tmp}/combd-sqlx-suite
until (set -C; echo $$ >"$lock") 2>/dev/null; do
    kill -0 "$(cat "$lock" 2>/dev/null)" 2>/dev/null || rm -f "$lock"
    sleep 1
done
trap 's=$?; [ -z "$node" ] || kill "$node" 2>/dev/null || true; rm -rf "$out" "$lock" "$here/suite/combd.dev.toml"; [ $s = 0 ] || echo "sqlx: stopped (exit $s)"' EXIT
(cd async-io && cargo test -q >/dev/null) || { echo "sqlx: async-io's tests failed"; exit 1; }
(cd ../../examples/bookings && cargo build -q --release --target wasm32-wasip1) || { echo "sqlx: examples/bookings doesn't build"; exit 1; }
cd suite
# The macros look at the database too, as they compile.
export DATABASE_URL="$COMBD_PG_TEST" COMBD_PG_FAR="${COMBD_PG_TEST%/*}/sqlx_far"
cargo build -q
native=target/debug/sqlx-suite
$native --setup
$native >"$out/native"
$native --setup
(umask 077 && printf '[secrets]\npg-url = "%s"\nfar-url = "%s"\n' "$COMBD_PG_TEST" "$COMBD_PG_FAR" >combd.dev.toml)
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
diff ../differences.txt "$out/differences" || { echo "sqlx: a cell's results differ in a new way (above)"; exit 1; }
# One pool, many requests at once: each does its own, all or nothing.
many() { for i in $(seq "$2"); do get "$1" >>"$out/$1" 2>&1 & jobs="$jobs $!"; done; wait $jobs; jobs=; }
mkdir "$out/shared"
many shared/add 100
many shared/drop 50
many shared/crash 3
get shared/slow >/dev/null 2>&1 & hangs=$!
sleep 0.5; kill $hangs
[ "$(sort -u "$out/shared/add")" = ok ] || { sort "$out/shared/add" | uniq -c; echo "sqlx: some requests failed"; exit 1; }
[ "$(get shared/count)" = 100 ] || { echo "sqlx: want 100 rows, got $(get shared/count)"; exit 1; }
sleep 4
[ "$($native --open)" = 0 ] || { echo "sqlx: a transaction was left open"; exit 1; }
echo "sqlx: ok"
