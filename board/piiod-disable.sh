#!/bin/sh
# piiod-disable.sh - back to stock: stop piiod, restart iiod exactly as S23udc does (TCP 30431 + USB).
# The USB gadget binding is put back the way piiod-enable.sh found it.
# PIIOD_MTU=3900 (or whatever it was) restores eth0's MTU if piiod-enable.sh changed it.
GADGET=/sys/kernel/config/usb_gadget/composite_gadget
. /etc/device_config 2>/dev/null || true
IIOD_PORT=30431
IIOD_OPTS="-D -n ${ENDPOINTS:-3} -F /dev/iio_ffs"

for p in $(pidof piiod); do kill "$p"; done
rm -f /etc/avahi/services/piiod.service
avahi-daemon -r 2>/dev/null || killall -HUP avahi-daemon 2>/dev/null || true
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
start-stop-daemon -S -b -q -m -p /var/run/iiod.pid -x /usr/bin/chrt -- -r 99 /usr/bin/taskset -c 1 /usr/sbin/iiod $IIOD_OPTS
sleep 0.3
UDC_ORIG=$(cat /tmp/piiod/udc.saved 2>/dev/null)
[ -n "$UDC_ORIG" ] && echo "$UDC_ORIG" > $GADGET/UDC
rm -f /tmp/piiod/udc.saved
for i in $(seq 25); do ss -tln | grep -q ":$IIOD_PORT " && break; sleep 0.2; done
ss -tln | grep -q ":$IIOD_PORT " || echo "WARNING: stock iiod is not listening on $IIOD_PORT"
[ -n "$PIIOD_MTU" ] && { ip link set eth0 down; ip link set eth0 mtu "$PIIOD_MTU"; ip link set eth0 up; }
I=$(cat /var/run/iiod.pid)
echo "stock iiod: pid $I, args: $(tr '\0' ' ' < /proc/$I/cmdline)"
