#!/bin/bash
# sweep.sh TAG SERVER [extra bench.py args] - the standard matrix. Results land in results/runs.jsonl.
cd "$(dirname "$0")"
T=$1; S=$2; shift 2
for buf in 16384 65536 262144; do
  for r in 3.84e6 7.68e6 15.36e6 23.04e6; do python bench.py --server $S --mode rx --rate $r --buf $buf --tag $T "$@"; done
  python bench.py --server $S --mode rx --rate 30.72e6 --cs8 --buf $buf --tag $T "$@"
  for r in 3.84e6 7.68e6 15.36e6 23.04e6; do python bench.py --server $S --mode tx --rate $r --buf $buf --tag $T "$@"; done
  for r in 3.84e6 7.68e6 15.36e6; do python bench.py --server $S --mode both --rate $r --buf $buf --tag $T "$@"; done
done
