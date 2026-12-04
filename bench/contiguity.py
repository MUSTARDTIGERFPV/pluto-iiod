#!/usr/bin/env python3
"""contiguity.py [--host H] [--rate R] [--secs S]: prove a stream has no lost/duplicated/reordered samples.

The AD9361 BIST tone at exactly rate/32 is locked to the sample clock, so x[n] * exp(-j 2 pi n / 32) is constant
for a contiguous stream; any slip makes a phase step (a slip of k samples steps by 2 pi k / 32, so every slip that
is not a multiple of 32 samples shows). Captures through: compat READBUF (port 30432, stock-style depth 1), fast
TCP and fast UDP (port 30433), and stock iiod (30431) as the reference. Leaves bist_tone off.
"""
import argparse, socket, struct, subprocess, sys, time, os
import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("--host", default=os.environ.get("PLUTO", "pluto.local"))
ap.add_argument("--rate", type=float, default=7.68e6)
ap.add_argument("--secs", type=float, default=3)
ap.add_argument("--buf", type=int, default=65536)
ap.add_argument("--fastopts", default="", help="extra STREAM options, e.g. 'workers=2'")
ap.add_argument("--only", default="", help="comma list: stock,compat,tcp,udp")
a = ap.parse_args()
nbytes = int(a.rate * a.secs) * 4 // (a.buf * 4) * (a.buf * 4)


def bist(on):
    v = f"2 {int(a.rate / 32)} 0 0" if on else "0 0 0 0"
    bench.ssh(a.host, f"echo {a.rate:.0f} > /sys/bus/iio/devices/iio:device0/in_voltage_sampling_frequency; "
                      f"echo '{v}' > /sys/kernel/debug/iio/iio:device0/bist_tone")


def iiod_capture(port):
    c = bench.Conn(a.host, port)
    c.cmd(f"OPEN iio:device2 {a.buf} 00000003\r\n")
    assert c.int() == 0
    out = bytearray(nbytes)
    mv = memoryview(out)
    pos = 0
    while pos < nbytes:
        c.cmd(f"READBUF iio:device2 {a.buf * 4}\r\n")
        n = c.int()
        assert n > 0, n
        c.line()
        c.exact(mv[pos:pos + n])
        pos += n
    c.s.close()
    return bytes(out)


def fast_capture(udp):
    c = socket.create_connection((a.host, 30433))
    c.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    out = bytearray(nbytes)
    if udp:
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 64 << 20)
        u.bind(("0.0.0.0", 0))
        u.sendto(b"punch", (a.host, 30433))
        c.sendall(f"STREAM iio:device2 00000003 {a.buf} udp={u.getsockname()[1]}\n".encode())
    else:
        c.sendall(f"STREAM iio:device2 00000003 {a.buf}\n".encode())
    line = b""
    while not line.endswith(b"\n"):
        line += c.recv(1)
    assert int(line) > 0, line
    got = 0
    flags_seen = 0
    if udp:
        b = bytearray(2048)
        base = None
        u.settimeout(3)
        while got < nbytes:
            try:
                n = u.recv_into(b)
            except ConnectionResetError:
                continue
            m, f, off = struct.unpack_from("<IIQ", b)
            flags_seen |= f
            if base is None:
                base = off
            off -= base
            if off + n - 16 <= nbytes:
                out[off:off + n - 16] = b[16:n]
                got += n - 16
            elif off >= nbytes:
                break
        u.close()
    else:
        h = bytearray(16)
        while got < nbytes:
            c.recv_into(h, 16, socket.MSG_WAITALL)
            m, f, off = struct.unpack("<IIQ", h)
            flags_seen |= f
            if f & 2:
                continue
            k = 0
            blk = bytearray(a.buf * 4)
            while k < len(blk):
                k += c.recv_into(memoryview(blk)[k:], len(blk) - k)
            take = min(len(blk), nbytes - got)
            out[got:got + take] = blk[:take]
            got += take
    c.close()
    return bytes(out), got, flags_seen


def check(name, raw, note=""):
    x = np.frombuffer(raw, dtype="<i2").astype(np.float32)
    z = x[0::2] + 1j * x[1::2]
    n = np.arange(len(z))
    d = z * np.exp(-2j * np.pi * n / 32)
    # average over 32-sample frames, then look for phase steps between frames
    fr = d[: len(d) // 32 * 32].reshape(-1, 32).mean(axis=1)
    ph = np.unwrap(np.angle(fr))
    steps = np.abs(np.diff(ph))
    bad = int(np.sum(steps > 0.05))
    amp = np.abs(fr)
    print(f"{name:<16} {len(z) / 1e6:6.2f} Msamples  |amp| {np.median(amp):7.1f}  phase span {np.ptp(ph):.4f} rad  "
          f"steps>0.05rad: {bad}  {'CONTIGUOUS' if bad == 0 and np.ptp(ph) < 0.1 else 'BROKEN'} {note}")


only = set(a.only.split(",")) if a.only else {"stock", "compat", "tcp", "udp"}
bist(True)
try:
    if "stock" in only:
        check("stock iiod 30431", iiod_capture(30431))
    if "compat" in only:
        check("piiod compat", iiod_capture(30432))
    if "tcp" in only:
        raw, got, f = fast_capture(False)
        check("piiod fast tcp", raw, f"flags={f:#x}")
    if "udp" in only:
        raw, got, f = fast_capture(True)
        check("piiod fast udp", raw, f"received {got}/{nbytes} B flags={f:#x} {a.fastopts}")
finally:
    bist(False)
