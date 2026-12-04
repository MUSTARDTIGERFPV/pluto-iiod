#!/bin/bash
# sweep_piiod.sh TAG [BUF] : compat (30432) and fast (30433) matrix against piiod
cd "$(dirname "$0")"
T=$1; B=${2:-65536}
C="--server iiod --port 30432 --buf $B --tag $T"; F="--server fast --port 30433 --buf $B --tag $T"
for r in 7.68e6 15.36e6 23.04e6; do python bench.py $C --mode rx --rate $r; done
python bench.py $C --mode rx --rate 30.72e6 --cs8
for r in 7.68e6 15.36e6 23.04e6; do python bench.py $C --mode tx --rate $r; done
for r in 7.68e6 11.52e6; do python bench.py $C --mode both --rate $r; done
for r in 7.68e6 15.36e6 23.04e6; do python bench.py $F --mode rx --rate $r --fastopt udp=1; done
python bench.py $F --mode rx --rate 30.72e6 --cs8 --fastopt udp=1
python bench.py $F --mode rx --rate 15.36e6
for r in 15.36e6 23.04e6; do python bench.py $F --mode tx --rate $r; done
for r in 7.68e6 11.52e6 15.36e6; do python bench.py $F --mode both --rate $r --fastopt udp=1; done
