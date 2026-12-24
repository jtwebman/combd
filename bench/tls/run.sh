#!/bin/bash
# What TLS costs a node: CPU for a full handshake, memory for an idle
# connection, and the binary's size. Each image is bench/click's `combd`
# target, built from the commit to measure:
#   docker build -f bench/click/Dockerfile --target combd -t combd-a .
#   IMAGES="combd-a combd-b" bench/tls/run.sh
#
# Handshakes come from `openssl s_time -new` (no resumption) in two images:
# OpenSSL 3.0 (Debian 12) offers X25519 alone, 3.5 (Debian 13) offers
# X25519MLKEM768 first, as Chrome and Firefox do. The server has one CPU of
# its own and the clients others; its CPU is its cgroup's.
set -u
cd "$(dirname "$0")"
IMAGES=${IMAGES:-bench-click-combd}
ROUNDS=${ROUNDS:-2} SECS=${SECS:-10} CONNS=${CONNS:-20000}
NET=combd-tls H=million.localhost
W=$(mktemp -d) && trap 'docker rm -f tls-srv tls-cli >/dev/null 2>&1; rm -rf "$W"' EXIT
docker network create $NET >/dev/null 2>&1
for v in 12 13; do printf 'FROM debian:%s-slim\nRUN apt-get update && apt-get install -y --no-install-recommends openssl\n' $v | docker build -q -t bench-tls-ssl$v - >/dev/null || exit 1; done
docker run --rm -v "$W":/c -w /c bench-tls-ssl12 sh -c "
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj /CN=ca -keyout ca.key -out ca.pem
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=$H -keyout key.pem -out req.csr
    printf 'subjectAltName=DNS:$H\nbasicConstraints=CA:FALSE\n' > ext
    openssl x509 -req -in req.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -extfile ext -out cert.pem; chmod 644 *" 2>/dev/null

start() {
    docker rm -f tls-srv tls-cli >/dev/null 2>&1
    docker run -d --name tls-srv --network $NET --cpuset-cpus=0 --memory 1g --memory-swap 1g --ulimit nofile=1048576:1048576 \
        -v "$W":/certs:ro -e COMBD_TLS_CERT=/certs/cert.pem -e COMBD_TLS_KEY=/certs/key.pem "$1" combd serve-app both /app 443 >/dev/null
    for _ in $(seq 100); do docker run --rm --network $NET bench-tls-ssl12 sh -c "echo | openssl s_client -connect tls-srv:443 -servername $H" >/dev/null 2>&1 && return; sleep 0.2; done
    docker logs tls-srv; exit 1
}
cg() { docker exec tls-srv cat /sys/fs/cgroup/"$1"; }
cpu() { cg cpu.stat | awk '$1 == "usage_usec" { print $2 }'; }

for i in $IMAGES; do echo "$i: combd is $(docker run --rm "$i" stat -c %s /usr/local/bin/combd) bytes"; done
for r in $(seq "$ROUNDS"); do
    for i in $IMAGES; do
        for v in 12 13; do
            start "$i"
            group=$(docker run --rm --network $NET bench-tls-ssl$v sh -c "echo | openssl s_client -connect tls-srv:443 -servername $H 2>&1" | grep -iE "Negotiated TLS1.3 group|Server Temp Key|Peer Temp Key" | head -1)
            a=$(cpu)
            n=$(docker run --rm --network $NET --cpuset-cpus=2-5 bench-tls-ssl$v sh -c "for k in 1 2 3 4; do openssl s_time -connect tls-srv:443 -new -time $SECS & done; wait" 2>/dev/null | awk '/connections in .* real seconds/ { n += $1 } END { print n + 0 }')
            b=$(cpu)
            echo "$i round $r openssl-$v: $n handshakes in ${SECS}s, $(awk -v d=$((b - a)) -v n="$n" 'BEGIN { printf "%.0f", n ? d / n : 0 }') us of CPU each  [$group]"
        done
        start "$i"
        base=$(cg memory.current)
        docker run -d --name tls-cli --network $NET --cpuset-cpus=2-5 --ulimit nofile=1048576:1048576 --sysctl net.ipv4.ip_local_port_range="1024 65535" -v "$W":/certs:ro \
            "$i" combd ws-load tls-srv:443 $H /ws "$CONNS" '{"t":"range","from":0,"to":500}' /certs/ca.pem >/dev/null
        for _ in $(seq 300); do docker logs tls-cli 2>&1 | grep -qE "holding|refused|panicked" && break; sleep 1; done
        sleep 10
        m=$(cg memory.current)
        echo "$i round $r idle: $(docker logs tls-cli 2>&1 | grep -E "holding|refused|panicked" | head -1), $(((m - base) / CONNS)) bytes a connection ($(cg memory.stat | grep -E '^(anon|sock|kernel) ' | tr '\n' ' '))"
    done
done
