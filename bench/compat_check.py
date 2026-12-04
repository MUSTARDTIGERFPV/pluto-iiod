#!/usr/bin/env python3
"""compat_check.py HOST PORT_A PORT_B - send the same control commands to two iiod-protocol servers, diff replies."""
import socket, sys
host, pa, pb = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
CMDS = [b"VERSION\r\n", b"PRINT\r\n", b"ZPRINT\r\n", b"TIMEOUT 5000\r\n",
        b"READ iio:device0 in_voltage_sampling_frequency_available\r\n", b"READ ad9361-phy ensm_mode\r\n",
        b"READ ad9361-phy INPUT voltage0 hardwaregain\r\n", b"READ ad9361-phy OUTPUT altvoltage1 frequency\r\n",
        b"READ ad9361-phy OUTPUT altvoltage1 powerdown\r\n",
        b"READ ad9361-phy DEBUG loopback\r\n", b"READ cf-ad9361-lpc BUFFER length_align_bytes\r\n",
        b"READ cf-ad9361-lpc BUFFER\r\n", b"READ ad9361-phy INPUT voltage0\r\n", b"READ xadc INPUT temp0 raw\r\n",
        b"READ nosuchdev foo\r\n", b"READ ad9361-phy INPUT nosuch hardwaregain\r\n", b"READ ad9361-phy nosuchattr\r\n",
        b"GETTRIG cf-ad9361-lpc\r\n", b"GETTRIG ad9361-phy\r\n", b"BOGUS\r\n", b"OPEN cf-ad9361-lpc 1024 1\r\n",
        b"CLOSE cf-ad9361-lpc\r\n", b"READBUF cf-ad9361-lpc 4096\r\n", b"SET cf-ad9361-lpc BUFFERS_COUNT 4\r\n",
        b"WRITE ad9361-phy OUTPUT altvoltage1 powerdown 1\r\n1",
        b"WRITE ad9361-phy DEBUG loopback 1\r\n0"]
VOLATILE = (b"temp0", b"READ ad9361-phy INPUT voltage0\r")  # live values (temperature, RSSI)

def talk(port):
    s = socket.create_connection((host, port), timeout=5)
    out = []
    for c in CMDS:
        s.sendall(c)
        s.settimeout(0.6)
        buf = b""
        try:
            while True:
                d = s.recv(1 << 20)
                if not d:
                    break
                buf += d
        except socket.timeout:
            pass
        out.append(buf)
    return out

a, b = talk(pa), talk(pb)
bad = 0
for c, x, y in zip(CMDS, a, b):
    same = x == y
    tag = "same" if same else ("live" if any(v in c for v in VOLATILE) else "DIFF")
    bad += tag == "DIFF"
    name = c.split(b"\r")[0].decode()[:60]
    print(f"{tag:4} {name:<60} {len(x):6} {len(y):6}" + ("" if same else f"  {x[:70]!r} | {y[:70]!r}"))
print("all identical" if not bad else f"{bad} differences")
