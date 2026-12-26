#!/bin/sh
# reqwest in a cell acts as reqwest does: the suite on the real one, then in
# combd, on the same server. The two may differ only where differences.txt
# says. `./check.sh write` writes that file.
#
# Needs combd (COMBD, or ../../combd/target/release/combd), openssl, and ports
# 19471 to 19475.
set -e
cd "$(dirname "$0")"
here=$PWD
combd=${COMBD:-$PWD/../../combd/target/release/combd}
[ -d "$(rustc --print target-libdir --target wasm32-wasip1 2>/dev/null)" ] || { echo "reqwest: skipped: rustup target add wasm32-wasip1"; exit 0; }
out=$(mktemp -d)
trap 's=$?; for p in $pids; do kill "$p" 2>/dev/null || true; done; rm -rf "$out" "$here/suite/combd.dev.toml"; [ $s = 0 ] || echo "reqwest: stopped (exit $s)"' EXIT
# Each of its features alone, as an app may have it.
for f in "" json stream multipart cookies gzip deflate brotli charset; do
    cargo check -q --target wasm32-wasip1 --no-default-features --features "$f" || { echo "reqwest: it doesn't build with only: $f"; exit 1; }
done
(cd ../../examples/links && cargo build -q --release --target wasm32-wasip1) || { echo "reqwest: examples/links doesn't build"; exit 1; }
cd suite
cargo build -q
native=$PWD/target/debug/reqwest-suite
$native --serve >"$out/server" 2>&1 & pids=$!
# A server whose certificate is from a CA of its own.
mkdir "$out/tls" && cd "$out/tls"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca.key -out ca.pem -days 2 -subj "/CN=suite CA" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout key.pem -out req.pem -subj "/CN=localhost" 2>/dev/null
printf 'subjectAltName=DNS:localhost,DNS:tls.localhost\n' >ext
openssl x509 -req -in req.pem -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile ext -out cert.pem 2>/dev/null
printf 'HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi' >hello
printf 'HTTP/1.1 302 X\r\nlocation: http://127.0.0.1:19471/echo\r\ncontent-length: 0\r\n\r\n' >down
openssl s_server -accept 19474 -cert cert.pem -key key.pem -HTTP -quiet >"$out/openssl" 2>&1 </dev/null & pids="$pids $!"
cd "$here/suite"
for _ in 1 2 3 4 5 6 7 8 9 10; do grep -q serving "$out/server" && break; sleep 0.5; done
grep -q serving "$out/server" || { cat "$out/server"; echo "reqwest: the suite's server didn't start"; exit 1; }
$native >"$out/native"
(umask 077 && printf '[secrets]\nca = """\n%s\n"""\n' "$(cat "$out/tls/ca.pem")" >combd.dev.toml)
# (Below what combd's tests take, and what the system gives to clients.)
port=$((10000 + $$ % 9000))
COMBD_FETCH_ALLOW=127.0.0.0/8,::1/128 COMBD_DATA="$out/data" "$combd" dev . $port >"$out/log" 2>&1 & node=$!
pids="$pids $node"
until grep -q "listening on" "$out/log"; do
    kill -0 $node 2>/dev/null || { cat "$out/log"; exit 1; }
    sleep 0.2
done
get() { curl -sS -m 60 -H 'host: suite.localhost' "http://127.0.0.1:$port/$1"; }
for name in $($native --names); do get "$name"; done >"$out/cell"
diff "$out/native" "$out/cell" | grep '^[<>]' >"$out/differences" || true
[ "$1" != write ] || cp "$out/differences" ../differences.txt
diff ../differences.txt "$out/differences" || { echo "reqwest: a cell's results differ in a new way (above)"; exit 1; }
# What only a cell has: the `fetch` list, its CAs, and objects.
for name in tls tls-unknown tls-down tls-only denied denied-hop denied-port; do echo "$name: $(get own/$name)"; done >"$out/own"
get object/1/x >>"$out/own"
[ "$1" != write ] || cp "$out/own" ../own.txt
diff ../own.txt "$out/own" || { echo "reqwest: what's a cell's own changed (above)"; exit 1; }
echo "reqwest: ok"
