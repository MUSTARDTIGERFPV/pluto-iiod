#!/usr/bin/env python3
"""fwd.py LISTEN_PORT HOST PORT [SECS]: tiny TCP forwarder on 127.0.0.1 (for clients that cannot take a port)."""
import socket, sys, threading, time
lp, host, port = int(sys.argv[1]), sys.argv[2], int(sys.argv[3])
secs = float(sys.argv[4]) if len(sys.argv) > 4 else 120
ls = socket.socket(); ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
ls.bind(("127.0.0.1", lp)); ls.listen(16); ls.settimeout(1)
def pump(a, b):
    try:
        while True:
            d = a.recv(1 << 20)
            if not d: break
            b.sendall(d)
    except OSError: pass
    for s in (a, b):
        try: s.shutdown(socket.SHUT_RDWR)
        except OSError: pass
end = time.time() + secs
while time.time() < end:
    try: c, _ = ls.accept()
    except socket.timeout: continue
    u = socket.create_connection((host, port))
    for s in (c, u): s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    threading.Thread(target=pump, args=(c, u), daemon=True).start()
    threading.Thread(target=pump, args=(u, c), daemon=True).start()
