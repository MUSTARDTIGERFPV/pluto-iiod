#!/bin/bash
# knob2.sh TAG "SET" "REVERT": fast TX 23.04, fast RX(udp) 15.36, fast both 11.52, each twice
P=${PLUTO:-pluto.local}; K=${PLUTO_KEY:-~/.ssh/id_ed25519}
cd "$(dirname "$0")"
T=$1; F="--server fast --port 30433 --buf 65536 --tag $T"
[ -n "$2" ] && ssh -i $K root@$P "$2"
for rep in 1 2; do
  python bench.py $F --mode tx --rate 23.04e6
  python bench.py $F --mode rx --rate 15.36e6 --fastopt udp=1
  python bench.py $F --mode both --rate 11.52e6 --fastopt udp=1
done
[ -n "$3" ] && ssh -i $K root@$P "$3"
