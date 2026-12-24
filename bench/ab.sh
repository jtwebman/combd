#!/bin/bash
# Two versions of combd in turns (a b b a), on bench/line (the arena, and
# million) and bench/x (the X clone on Postgres). Each is a checkout:
#   git worktree add --detach ../v0.1.0 v0.1.0
#   A=../v0.1.0 bench/ab.sh        # B is this one; REQ_SECS=10 SECS=30 for a short one
# On a quiet machine: each turn prints the load it began at.
set -u
cd "$(dirname "$0")/.."
B=${B:-$PWD}
A=$(cd "${A:?a checkout of the version to compare with}" && pwd)
O=${OUT:-/tmp/combd-ab-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$O"
line() { # name tree
    echo "== line $1, load $(uptime | sed 's/.*averages*: //')"
    (cd "$2" && SECS=${SECS:-60} PIN=1 OUT=$O/line-$1.txt bench/line/run.sh)
}
x() {
    echo "== x $1, load $(uptime | sed 's/.*averages*: //')"
    (cd "$2" && for t in combd wrk pg; do docker build -q -f bench/x/Dockerfile --target $t -t bench-x-$t . >/dev/null || exit 1; done
        BUILD=0 SERVERS=combd POOLS=32 OUT=$O/x-$1 bench/x/run.sh)
}
line a1 "$A"; line b1 "$B"; line b2 "$B"; line a2 "$A"
x a1 "$A"; x b1 "$B"; x b2 "$B"; x a2 "$A"
echo "results: $O"
