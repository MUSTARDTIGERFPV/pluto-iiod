#!/bin/bash
# knob.sh TAG "SET CMD" "REVERT CMD" [server port] : the 3-run probe with a runtime knob applied, then reverted.
P=${PLUTO:-pluto.local}; K=${PLUTO_KEY:-~/.ssh/id_ed25519}
cd "$(dirname "$0")"
T=$1; SET=$2; REV=$3; S=${4:-iiod}; PORT=${5:-30432}
[ -n "$SET" ] && ssh -i $K root@$P "$SET"
for rep in 1 2; do
  python bench.py --server $S --port $PORT --mode rx --rate 15.36e6 --buf 65536 --tag "$T"
  python bench.py --server $S --port $PORT --mode tx --rate 15.36e6 --buf 65536 --tag "$T"
  python bench.py --server $S --port $PORT --mode both --rate 7.68e6 --buf 65536 --tag "$T"
done
[ -n "$REV" ] && ssh -i $K root@$P "$REV"
