#!/usr/bin/env python3
"""Host side of board/netbench: pull (TCP connect / UDP hello, then count) or push (paced) bytes."""
import socket, sys, time
mode, kind, host, port, secs = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), float(sys.argv[5])
mbps = float(sys.argv[6]) if len(sys.argv) > 6 else 0
dg = int(sys.argv[7]) if len(sys.argv) > 7 else 1472
tcp = kind.startswith("tcp")
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM if tcp else socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 20)
s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 16 << 20)
time.sleep(0.3)
s.connect((host, port))
got, t0 = 0, time.perf_counter()
if mode == "pull":
    if not tcp:
        s.send(b"hello")
    s.settimeout(2)
    mv = memoryview(bytearray(1 << 20))
    try:
        while time.perf_counter() - t0 < secs + 1.5:
            n = s.recv_into(mv)
            if not n:
                break
            got += n
    except socket.timeout:
        pass
else:
    blk = bytes(65536 if tcp else dg)
    sent = 0
    while time.perf_counter() - t0 < secs + 1:
        if mbps:
            due = t0 + sent / (mbps * 1e6)
            while time.perf_counter() < due:
                pass
        try:
            sent += s.send(blk)
        except OSError:
            pass
    got = sent
print(f"host {mode} {kind}: {got / 1e6:.1f} MB in {time.perf_counter() - t0:.1f}s")
