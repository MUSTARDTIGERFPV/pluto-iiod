"""Host side of piiod's fast streaming mode (see piiod/src/fast.rs), for bench.py.

--fastopt takes comma-separated k=v: udp=1 (RX over UDP), blocks=N (kernel blocks), status_ms=MS.
Counts in st.extra: lost bytes (UDP gaps), xrun status records (ADC overflow / DAC underflow), DMA timeouts.
"""
import socket, struct, threading

MAGIC = struct.unpack("<I", b"PIQ1")[0]
XRUN, STATUS, DMATO = 1, 2, 4
RXDEV, TXDEV = "iio:device2", "iio:device3"


def opts(a):
    return dict(kv.split("=") for kv in a.fastopt.split(",") if kv)


def start(a, dev, mask, extra=""):
    c = socket.create_connection((a.host, a.port), timeout=10)
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    c.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8 << 20)
    o = opts(a)
    kv = " ".join(f"{k}={v}" for k, v in o.items() if k != "udp")
    c.sendall(f"STREAM {dev} {mask:08x} {a.buf} {kv} {extra}\n".encode())
    line = b""
    while not line.endswith(b"\n"):
        d = c.recv(1)
        if not d:
            raise EOFError("closed")
        line += d
    ss = int(line)
    if ss < 0:
        raise RuntimeError(f"STREAM: {ss}")
    c.settimeout(None)
    return c, ss


def note(st, flags):
    st.extra.setdefault("xrun", 0)
    st.extra.setdefault("dma_timeout", 0)
    if flags & XRUN:
        st.extra["xrun"] += 1
    if flags & DMATO:
        st.extra["dma_timeout"] += 1


def status_reader(c, st):
    try:
        while not st.stop:
            h = c.recv(16, socket.MSG_WAITALL)
            if len(h) < 16:
                return
            m, f, off = struct.unpack("<IIQ", h)
            if m == MAGIC:
                note(st, f)
    except OSError:
        pass


def rx(a, st):
    st.extra.update(lost=0, xrun=0, dma_timeout=0)
    o = opts(a)
    if o.get("udp"):
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 20)
        u.bind(("0.0.0.0", 0))
        port = u.getsockname()[1]
        u.sendto(b"punch", (a.host, a.port))  # opens the host firewall for datagrams from the fast port
        c, ss = start(a, RXDEV, a.rxmask, f"udp={port}")
        threading.Thread(target=status_reader, args=(c, st), daemon=True).start()
        u.settimeout(2)
        buf = bytearray(2048)
        mv = memoryview(buf)
        first = end = None
        got = 0
        while not st.stop:
            try:
                n = u.recv_into(buf)
            except ConnectionResetError:  # Windows: the ICMP port-unreachable our punch drew
                continue
            m, f, off = struct.unpack_from("<IIQ", buf)
            if m != MAGIC:
                continue
            # loss = span covered - bytes received (exact whatever the order)
            if first is None:
                first = off
            end = max(end or 0, off + n - 16)
            got += n - 16
            st.extra["lost"] = end - first - got
            st.rx += n - 16
        c.close()
        u.close()
    else:
        c, ss = start(a, RXDEV, a.rxmask)
        h = bytearray(16)
        data = memoryview(bytearray(a.buf * ss))
        prev = None
        while not st.stop:
            # records: header, then data up to the next header; the server sends whole blocks
            got = c.recv_into(h, 16, socket.MSG_WAITALL)
            if got < 16:
                raise EOFError("closed")
            m, f, off = struct.unpack("<IIQ", h)
            if m != MAGIC:
                raise RuntimeError("lost framing")
            if f:
                note(st, f)
            if f & STATUS:
                continue
            n = a.buf * ss
            k = 0
            while k < n:
                r = c.recv_into(data[k:], n - k)
                if not r:
                    raise EOFError("closed")
                k += r
            st.rx += n
        c.close()


def tx(a, st):
    st.extra.setdefault("xrun", 0)
    st.extra.setdefault("dma_timeout", 0)
    c, ss = start(a, TXDEV, 0x3)
    threading.Thread(target=status_reader, args=(c, st), daemon=True).start()
    blk = bytes(a.buf * ss)
    while not st.stop:
        c.sendall(blk)
        st.tx += len(blk)
    c.close()
