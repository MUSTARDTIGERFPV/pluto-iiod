#!/bin/sh
# piiod_restart.sh [PREFIX...]: (re)start /tmp/piiod/piiod on 30432/30433 (test ports, next to stock iiod)
# e.g. piiod_restart.sh taskset -c 1      or      piiod_restart.sh chrt -r 99 taskset -c 1
for p in $(pidof piiod); do kill $p; done
sleep 0.3
cd /tmp/piiod && setsid "$@" ./piiod -p ${PIIOD_PORT:-30432} -f ${PIIOD_FAST:-30433} > piiod.log 2>&1 < /dev/null &
sleep 0.5; cat /tmp/piiod/piiod.log; pidof piiod
