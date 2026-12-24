#!/bin/sh
# The codec trial (backlog, "CPU trial"): a minute of stereo to AAC and to
# FLAC, and a 12 MP photo to a 1200-wide JPEG; native, as a compiled cell,
# and compiled without yield checks. One CPU, one job at a time, in turns.
#   bench/codec/run.sh
set -e
cd "$(dirname "$0")/../.."
[ "${BUILD:-1}" = 1 ] && docker build -q -f bench/codec/Dockerfile -t bench-codec . >/dev/null
docker run --rm --cpuset-cpus=2 bench-codec sh -c '
KINDS="pcm aac flac photo resize"
serve() {
    COMBD_AOT_DIR=$1 COMBD_DATA=/tmp/d$2 COMBD_THREADS=1 COMBD_CPU_THREADS=1 combd serve-app both /app $2 >/tmp/$2.log 2>&1 &
    for i in $(seq 100); do curl -sf -H "host: codec.localhost" localhost:$2/pcm >/dev/null && return; sleep 0.2; done
    cat /tmp/$2.log; exit 1
}
serve /aot 8080; serve /aot-notick 8081
for round in 1 2; do
    codec $KINDS
    for p in 8080 8081; do for k in $KINDS; do for i in 1 2 3; do
        curl -s -H "host: codec.localhost" -w " %{http_code} %{time_total}\n" localhost:$p/$k | sed "s/^/$([ $p = 8080 ] && echo compiled || echo no-yield) $k: /"
    done; done; done
done'
