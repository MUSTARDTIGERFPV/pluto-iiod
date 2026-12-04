#!/bin/sh
# snap.sh WARM DUR [PROC...]
# Waits WARM s, clears the sticky ADC overflow / DAC underflow flags, snapshots the kernel counters, waits DUR s,
# snapshots again and reads the flags. Prints "MARK0"/"MARK1" the instant each snapshot is taken (the host
# samples its own byte counters on those lines), then the raw before/after blocks for the host to diff.
# Busybox sh only. Kept cheap: during the window it only sleeps.
W=$1; D=$2; shift 2
RX=cf-ad9361-lpc; TX=cf-ad9361-dds-core-lpc
snap() {
  echo "@stat"; grep '^cpu' /proc/stat; grep -E '^(ctxt|intr|softirq)' /proc/stat | cut -c1-40
  echo "@irq"; cat /proc/interrupts
  echo "@softirqs"; cat /proc/softirqs
  echo "@net"; grep eth0 /proc/net/dev
  echo "@snmp"; grep -E '^(Tcp|Udp):' /proc/net/snmp
  echo "@proc"
  for n in "$@"; do
    for p in $(pidof "$n"); do echo "$n $p $(cut -d' ' -f14-15 /proc/$p/stat) $(grep -E 'voluntary' /proc/$p/status | tr -s ' \t' ' ' | cut -d' ' -f2 | tr '\n' ' ')"; done
  done
  echo "@end"
}
sleep "$W"
iio_reg $RX 0x80000088 4 >/dev/null 2>&1; iio_reg $TX 0x80000088 1 >/dev/null 2>&1
echo MARK0
snap "$@" > /tmp/snap0
sleep "$D"
echo MARK1
snap "$@" > /tmp/snap1
echo "@flags $(iio_reg $RX 0x80000088) $(iio_reg $TX 0x80000088) $(cat /sys/bus/iio/devices/iio:device0/out_altvoltage1_TX_LO_powerdown)"
echo "@@BEFORE"; cat /tmp/snap0; echo "@@AFTER"; cat /tmp/snap1
