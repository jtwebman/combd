#!/bin/sh
# axum in a cell acts as axum does: one router under `axum::serve`, then in
# combd, asked the same things by one client. The answers may differ only
# where differences.txt says. `./check.sh write` writes that file.
#
# Needs combd (COMBD, or ../../combd/target/release/combd).
set -e
cd "$(dirname "$0")/suite"
combd=${COMBD:-$PWD/../../../combd/target/release/combd}
[ -d "$(rustc --print target-libdir --target wasm32-wasip1 2>/dev/null)" ] || { echo "axum: skipped: rustup target add wasm32-wasip1"; exit 0; }
out=$(mktemp -d)
trap 's=$?; kill $native $node 2>/dev/null || true; rm -rf "$out"; [ $s = 0 ] || echo "axum: stopped (exit $s)"' EXIT
(cd ../../../examples/parcels && cargo test -q >/dev/null && cargo build -q --release --lib --target wasm32-wasip1) || { echo "axum: examples/parcels failed"; exit 1; }
cargo build -q
suite=target/debug/axum-suite
# (Below what combd's tests take, and what the system gives to clients.)
port=$((10000 + $$ % 9000))
$suite serve $port >"$out/native.log" 2>&1 &
native=$!
# One loop, so one instance: some cases look at what others left.
COMBD_THREADS=1 COMBD_DATA="$out/data" "$combd" dev . $((port + 1)) >"$out/cell.log" 2>&1 &
node=$!
crashes() { grep -a "trapped\|crashed" "$out/cell.log" | cut -c1-1000; }
ready() { # its process, its log
    until grep -q "listening on" "$2" 2>/dev/null; do
        kill -0 $1 2>/dev/null || { cat "$2"; exit 1; }
        sleep 0.2
    done
}
ready $native "$out/native.log"
ready $node "$out/cell.log"
$suite ask $port >"$out/native"
$suite ask $((port + 1)) >"$out/cell"
diff "$out/native" "$out/cell" | grep '^[<>]' >"$out/differences" || true
[ "$1" != write ] || cp "$out/differences" ../differences.txt
diff ../differences.txt "$out/differences" || { echo "axum: a cell's answers differ in a new way (above)"; crashes; exit 1; }
# Once for each process, and again after its panic, though two requests came
# first at the same time.
[ "$(grep -ac 'the router is made' "$out/cell.log")" = 4 ] || { echo "axum: the router wasn't made once for each instance"; crashes; exit 1; }
echo "axum: ok"
