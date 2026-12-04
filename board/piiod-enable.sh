#!/bin/sh
# piiod-enable.sh - run piiod on the standard iiod port, keep stock iiod for USB (FunctionFS) only.
#
#   scp -O piiod piiod-enable.sh piiod-disable.sh root@pluto:/tmp/piiod/ ; ssh root@pluto sh /tmp/piiod/piiod-enable.sh
#
# Nothing is written to flash: a reboot (or piiod-disable.sh) restores stock. What it does:
#   1. unbinds the USB gadget (S23udc binds it only after iiod has written its FunctionFS descriptors),
#   2. restarts stock iiod exactly as S23udc does but with -p 30430, so it keeps serving USB (it also answers on
#      TCP 30430). It is started with an unreachable D-Bus address so it does not advertise 30430 over DNS-SD
#      (iiod then retries avahi for 3.5 min and gives up; clients that discover by DNS-SD use the advertised
#      port, and libiio 0.18-0.23 cannot open a URI with a port),
#   3. rebinds the gadget if it was bound (the state found is saved for piiod-disable.sh),
#   4. advertises _iio._tcp on 30431 as "iiod on <host>" with a static avahi service file, and
#   5. starts piiod on 30431 (libiio 0.x protocol) and 30433 (fast streams), pinned to core 1. piiod drops the RT
#      policy itself: see RESULTS.md step 6 for why a CPU-bound RT thread must not share the DMA IRQ's core.
# Optional, runtime only: PIIOD_MTU=1500 sets eth0's MTU to match 1500-byte LAN frames (RESULTS.md step 1).
set -e
D=$(dirname "$0")
GADGET=/sys/kernel/config/usb_gadget/composite_gadget
. /etc/device_config 2>/dev/null || true
IIOD_PORT=30430
IIOD_OPTS="-D -n ${ENDPOINTS:-3} -F /dev/iio_ffs -p $IIOD_PORT"

[ -x "$D/piiod" ] || { echo "no $D/piiod"; exit 1; }
for b in /sys/bus/iio/devices/iio:device*/buffer/enable; do
  [ "$(cat "$b" 2>/dev/null)" = 1 ] && { echo "a DMA buffer is in use ($b); not switching under a running stream"; exit 1; }
done

# keep the gadget's binding state as found (it is sometimes left unbound after a PL reload)
UDC_WAS=$(cat $GADGET/UDC 2>/dev/null)
[ -f /tmp/piiod/udc.saved ] || echo "$UDC_WAS" > /tmp/piiod/udc.saved
[ -n "$UDC_WAS" ] && echo "" > $GADGET/UDC
# iiod can take a long time to exit (a USB-only one sleeps in its avahi retry loop): wait, then SIGKILL, because
# a second iiod cannot take FunctionFS while the first still holds ep0
start-stop-daemon -K -q -p /var/run/iiod.pid 2>/dev/null || true
for i in $(seq 50); do pidof iiod >/dev/null || break; sleep 0.2; done
for p in $(pidof iiod); do kill -9 "$p"; done
sleep 0.3
# shellcheck disable=SC2086
DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent   start-stop-daemon -S -b -q -m -p /var/run/iiod.pid -x /usr/bin/chrt -- -r 99 /usr/bin/taskset -c 1 /usr/sbin/iiod $IIOD_OPTS
sleep 0.3
[ -n "$UDC_WAS" ] && echo "$UDC_WAS" > $GADGET/UDC
for i in $(seq 25); do ss -tln | grep -q ":$IIOD_PORT " && break; sleep 0.2; done
ss -tln | grep -q ":$IIOD_PORT " || echo "WARNING: stock iiod is not listening on $IIOD_PORT"

mkdir -p /etc/avahi/services
cat > /etc/avahi/services/piiod.service <<'X'
<?xml version="1.0" standalone='no'?>
<!DOCTYPE service-group SYSTEM "avahi-service.dtd">
<service-group>
  <name replace-wildcards="yes">iiod on %h</name>
  <service><type>_iio._tcp</type><port>30431</port></service>
</service-group>
X
chmod 644 /etc/avahi/services/piiod.service 2>/dev/null
avahi-daemon -r 2>/dev/null || killall -HUP avahi-daemon 2>/dev/null || true

for p in $(pidof piiod); do kill "$p"; done
sleep 0.2
cd "$D" && setsid taskset -c 1 ./piiod -p 30431 -f 30433 > /tmp/piiod/piiod.log 2>&1 < /dev/null &
sleep 0.5
[ -n "$PIIOD_MTU" ] && { ip link set eth0 down; ip link set eth0 mtu "$PIIOD_MTU"; ip link set eth0 up; }
echo "stock iiod: pid $(cat /var/run/iiod.pid) (USB + TCP 30430); piiod: pid $(pidof piiod) (30431, fast 30433)"
cat /tmp/piiod/piiod.log
