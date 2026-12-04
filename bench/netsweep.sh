#!/bin/bash
# netsweep.sh: board/netbench transports at fixed rates. Board listens on 5799; host peer pulls/pushes.
P=${PLUTO:-pluto.local}; K=${PLUTO_KEY:-~/.ssh/id_ed25519}
cd "$(dirname "$0")"
run_send() { # kind mbps [chunk]
  ssh -i $K root@$P "/tmp/piiod/netbench send $1 5799 $2 5 $3" & sleep 0.5
  python netpeer.py pull $1 $P 5799 5 >/dev/null; wait
}
run_recv() { # kind mbps [dgram]
  ssh -i $K root@$P "/tmp/piiod/netbench recv $1 5799 5" & sleep 0.5
  python netpeer.py push $1 $P 5799 6 $2 ${3:-1472} >/dev/null; wait
}
for m in 30 60 0; do
  for k in tcp tcpzc udp udpgso; do run_send $k $m; done
done
for m in 30 60; do
  for k in tcp udp udpgro; do run_recv $k $m; done
done
