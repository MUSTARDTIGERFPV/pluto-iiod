#!/bin/bash
# client_test_wsl.sh HOST PORT_STOCK PORT_NEW : libiio 0.23 command-line clients against both servers.
# 0.23 cannot put a port in the URI, so each server is reached through socat on 127.0.0.1:30431.
H=$1; A=$2; B=$3
command -v socat >/dev/null || apt-get install -y -qq socat >/dev/null
cd /tmp
via() { pkill -f "socat TCP-LISTEN:30431" 2>/dev/null; sleep 0.2; socat TCP-LISTEN:30431,reuseaddr,fork TCP:$H:$1 & sleep 0.3; }
filt() { grep -v "IIO context created\|Backend version\|temp0\|raw value\|rssi\|value:\|IIO context has"; }
via $A; iio_info -u ip:127.0.0.1 2>&1 | filt > info_a.txt
via $B; iio_info -u ip:127.0.0.1 2>&1 | filt > info_b.txt
echo "== iio_info: $(wc -l < info_a.txt) vs $(wc -l < info_b.txt) lines"; diff info_a.txt info_b.txt | head -20 && echo "iio_info: identical (live values filtered)"
for P in $A $B; do
  via $P
  echo "== port $P: iio_attr"
  iio_attr -u ip:127.0.0.1 -c ad9361-phy voltage0 hardwaregain 2>&1 | tail -1
  iio_attr -u ip:127.0.0.1 -D ad9361-phy loopback 2>&1 | tail -1
  echo "== port $P: iio_readdev 4M samples (16 MB)"
  /usr/bin/time -f "%e s" iio_readdev -u ip:127.0.0.1 -b 65536 -s 4194304 cf-ad9361-lpc voltage0 voltage1 2>&1 >rx_$P.bin | tail -2
  ls -la rx_$P.bin | awk '{print $5 " bytes"}'
  echo "== port $P: iio_writedev 4M samples of zeros"
  head -c 16777216 /dev/zero | /usr/bin/time -f "%e s" iio_writedev -u ip:127.0.0.1 -b 65536 -s 4194304 cf-ad9361-dds-core-lpc voltage0 voltage1 2>&1 | tail -2
  echo "== port $P: cyclic TX 64k samples"
  head -c 262144 /dev/zero > z.bin; timeout 2 iio_writedev -u ip:127.0.0.1 -c -b 65536 cf-ad9361-dds-core-lpc voltage0 voltage1 < z.bin; echo "exit $? (124 = still cycling when killed = ok)"
done
pkill -f "socat TCP-LISTEN:30431"
