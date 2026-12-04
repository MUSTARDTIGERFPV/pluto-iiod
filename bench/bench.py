#!/usr/bin/env python3
"""bench.py - repeatable PlutoSky streaming benchmark.

Streams RX, TX or both through a server on the Pluto and, in the same window, has board/snap.sh snapshot the
kernel's counters. Reports achieved throughput against the sample rate, per-core CPU split (user/sys/irq/softirq),
interrupts/s per source, context switches/s, the daemon's own CPU, and the sticky ADC-overflow / DAC-underflow flags.

Servers (protocols spoken here, no libiio on the host):
  iiod   libiio 0.x text protocol (OPEN / READBUF / WRITEBUF). --depth N keeps N requests in flight
         (depth 1 = what a stock libiio client does: one round trip per buffer).
  fhd    plutosky-lte fhd: u32 block size, then a raw stream (RX port P+1, TX port P).
  fast   this project's streaming mode (see src/ for the protocol).

Every run appends one JSON line to results/runs.jsonl.
"""
import argparse, json, os, socket, struct, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
KEY = os.path.expanduser(os.environ.get("PLUTO_KEY", "~/.ssh/id_ed25519"))
RXDEV, TXDEV = "iio:device2", "iio:device3"
PHY = "/sys/bus/iio/devices/iio:device0"


def ssh(host, cmd, check=True, **kw):
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", "-i", KEY, f"root@{host}", cmd],
                       capture_output=True, text=True, **kw)
    if check and r.returncode:
        raise RuntimeError(f"ssh {cmd!r}: {r.stderr.strip()}")
    return r.stdout


class Conn:
    """Socket with a small line buffer for the iiod text protocol."""

    def __init__(self, host, port, bufsz=8 << 20):
        self.s = socket.create_connection((host, port), timeout=10)
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, bufsz)
        self.s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, bufsz)
        self.pend = b""

    def line(self):
        while b"\n" not in self.pend:
            d = self.s.recv(65536)
            if not d:
                raise EOFError("server closed")
            self.pend += d
        l, _, self.pend = self.pend.partition(b"\n")
        return l.decode()

    def exact(self, mv):
        n = len(mv)
        k = min(n, len(self.pend))
        if k:
            mv[:k] = self.pend[:k]
            self.pend = self.pend[k:]
        while k < n:
            r = self.s.recv_into(mv[k:], n - k)
            if not r:
                raise EOFError("server closed")
            k += r

    def int(self):
        return int(self.line())

    def cmd(self, c):
        self.s.sendall(c.encode())


class Stats:
    def __init__(self):
        self.rx = 0
        self.tx = 0
        self.err = None
        self.stop = False
        self.extra = {}


# ---------- iiod (libiio 0.x) ----------
def iiod_rx(a, st):
    c = Conn(a.host, a.port)
    nbytes = a.buf * a.ssz
    c.cmd(f"OPEN {RXDEV} {a.buf} {a.rxmask:08x}\r\n")
    r = c.int()
    if r < 0:
        raise RuntimeError(f"OPEN rx: {r}")
    data = memoryview(bytearray(nbytes))
    req = f"READBUF {RXDEV} {nbytes}\r\n".encode()
    outstanding = 0
    while not st.stop:
        while outstanding < a.depth:
            c.s.sendall(req)
            outstanding += 1
        got = 0
        first = True
        while got < nbytes:
            n = c.int()
            if n < 0:
                raise RuntimeError(f"READBUF: {n}")
            if n == 0:
                break
            if first:
                c.line()  # mask, once per READBUF
                first = False
            c.exact(data[:n])
            got += n
            st.rx += n
        outstanding -= 1
    c.s.close()


def iiod_tx(a, st):
    c = Conn(a.host, a.port)
    nbytes = a.buf * 4
    c.cmd(f"OPEN {TXDEV} {a.buf} {0x3:08x}\r\n")
    r = c.int()
    if r < 0:
        raise RuntimeError(f"OPEN tx: {r}")
    blk = bytes(nbytes)  # zeros: no RF content even if the LO were up
    hdr = f"WRITEBUF {TXDEV} {nbytes}\r\n".encode()
    if a.depth <= 1:  # what libiio does: command, wait for 0, data, wait for result
        while not st.stop:
            c.s.sendall(hdr)
            if c.int() < 0:
                raise RuntimeError("WRITEBUF refused")
            c.s.sendall(blk)
            r = c.int()
            if r < 0:
                raise RuntimeError(f"WRITEBUF: {r}")
            st.tx += nbytes
    else:  # pipelined: command+data back to back, reap two integers per buffer
        inflight = 0
        while not st.stop:
            while inflight < a.depth:
                c.s.sendall(hdr)
                c.s.sendall(blk)
                inflight += 1
            if c.int() < 0 or c.int() < 0:
                raise RuntimeError("WRITEBUF failed")
            inflight -= 1
            st.tx += nbytes
    c.s.close()


# ---------- fhd ----------
def fhd_rx(a, st):
    s = socket.create_connection((a.host, a.port + 1))
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    s.sendall(struct.pack("<I", a.buf * 4))
    mv = memoryview(bytearray(1 << 20))
    while not st.stop:
        n = s.recv_into(mv)
        if not n:
            raise EOFError("fhd rx closed")
        st.rx += n
    s.close()


def fhd_tx(a, st):
    s = socket.create_connection((a.host, a.port))
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8 << 20)
    s.sendall(struct.pack("<I", a.buf * 4))
    blk = bytes(a.buf * 4)
    while not st.stop:
        s.sendall(blk)
        st.tx += len(blk)
    s.close()


# ---------- fast (this project) ----------
def fast_rx(a, st):
    import fastproto
    fastproto.rx(a, st)


def fast_tx(a, st):
    import fastproto
    fastproto.tx(a, st)


IMPL = {"iiod": (iiod_rx, iiod_tx), "fhd": (fhd_rx, fhd_tx), "fast": (fast_rx, fast_tx)}


def runner(fn, a, st):
    try:
        fn(a, st)
    except Exception as e:  # noqa
        if not st.stop:
            st.err = f"{fn.__name__}: {e!r}"
            st.stop = True


# ---------- snapshot parsing ----------
def parse_snap(txt):
    sec, out = None, {}
    for l in txt.splitlines():
        if l.startswith("@") and l not in ("@end",):
            sec = l[1:].split()[0]
            out.setdefault(sec, [])
            continue
        if sec:
            out[sec].append(l)
    return out


def diff(before, after, dur, procs):
    b, a = parse_snap(before), parse_snap(after)
    res = {}
    # cpu
    cpu = {}
    for lb, la in zip(b["stat"], a["stat"]):
        fb, fa = lb.split(), la.split()
        if not fb[0].startswith("cpu") or fb[0] == "cpu":
            continue
        d = [int(y) - int(x) for x, y in zip(fb[1:9], fa[1:9])]
        tot = sum(d) or 1
        names = ["usr", "nice", "sys", "idle", "iow", "irq", "sirq", "steal"]
        cpu[fb[0]] = {n: round(100 * v / tot, 1) for n, v in zip(names, d) if n in ("usr", "sys", "irq", "sirq", "idle")}
    res["cpu"] = cpu
    for lb, la in zip(b["stat"], a["stat"]):
        if lb.startswith("ctxt"):
            res["ctxt_s"] = round((int(la.split()[1]) - int(lb.split()[1])) / dur)
    # interrupts per source, per cpu
    def irqs(lines):
        d = {}
        for l in lines[1:]:
            f = l.split()
            if len(f) < 3:
                continue
            try:
                c0, c1 = int(f[1]), int(f[2])
            except ValueError:
                continue
            name = f[-1] if f[0][:-1].isdigit() else f[0][:-1]
            d[name] = (c0, c1)
        return d
    ib, ia = irqs(b["irq"]), irqs(a["irq"])
    res["irq_s"] = {}
    for k in ia:
        if k in ib:
            d0, d1 = (ia[k][0] - ib[k][0]) / dur, (ia[k][1] - ib[k][1]) / dur
            if d0 + d1 >= 5:
                res["irq_s"][k] = [round(d0), round(d1)]
    # softirqs NET_RX/NET_TX/TIMER/SCHED
    def sirq(lines):
        d = {}
        for l in lines[1:]:
            f = l.split()
            if len(f) >= 3:
                d[f[0].rstrip(":")] = (int(f[1]), int(f[2]))
        return d
    sb, sa = sirq(b["softirqs"]), sirq(a["softirqs"])
    res["softirq_s"] = {k: [round((sa[k][0] - sb[k][0]) / dur), round((sa[k][1] - sb[k][1]) / dur)]
                        for k in sa if k in ("NET_RX", "NET_TX", "TASKLET", "SCHED", "HRTIMER", "TIMER")}
    # net
    def net(lines):
        f = lines[0].split(":")[1].split()
        return int(f[0]), int(f[1]), int(f[8]), int(f[9])
    nb, na = net(b["net"]), net(a["net"])
    w = lambda i: (na[i] - nb[i]) % (1 << 32)  # 32-bit counters on this kernel
    res["eth"] = {"rx_MBs": round(w(0) / dur / 1e6, 2), "rx_pps": round(w(1) / dur),
                  "tx_MBs": round(w(2) / dur / 1e6, 2), "tx_pps": round(w(3) / dur)}
    # tcp retransmits
    def tcp(lines):
        h, v = [l for l in lines if l.startswith("Tcp:")][:2]
        return dict(zip(h.split()[1:], map(int, v.split()[1:])))
    tb, ta = tcp(b["snmp"]), tcp(a["snmp"])
    res["tcp_retrans_s"] = round((ta["RetransSegs"] - tb["RetransSegs"]) / dur, 1)
    def udp(lines):
        h, v = [l for l in lines if l.startswith("Udp:")][:2]
        return dict(zip(h.split()[1:], map(int, v.split()[1:])))
    ub, ua = udp(b["snmp"]), udp(a["snmp"])
    res["udp_sndbuf_err"] = ua["SndbufErrors"] - ub["SndbufErrors"]
    res["udp_out_dgrams_s"] = round((ua["OutDatagrams"] - ub["OutDatagrams"]) / dur)
    # processes
    def pr(lines):
        d = {}
        for l in lines:
            f = l.split()
            if len(f) >= 4:
                d[f[0] + ":" + f[1]] = [int(x) for x in f[2:]]
        return d
    pb, pa = pr(b["proc"]), pr(a["proc"])
    res["proc"] = {}
    for k in pa:
        if k in pb:
            d = [y - x for x, y in zip(pb[k], pa[k])]
            res["proc"][k] = {"cpu%": round((d[0] + d[1]) / dur, 1), "usr%": round(d[0] / dur, 1),
                              "sys%": round(d[1] / dur, 1)}
            if len(d) >= 4:
                res["proc"][k]["vcsw_s"] = round(d[2] / dur)
                res["proc"][k]["ivcsw_s"] = round(d[3] / dur)
    return res


def setup_radio(a):
    for _ in range(10):  # a server may still be tearing down the previous run's buffer
        busy = ssh(a.host, f"cat /sys/bus/iio/devices/{RXDEV}/buffer/enable /sys/bus/iio/devices/{TXDEV}/buffer/enable").split()
        if busy == ["0", "0"] or a.force:
            break
        time.sleep(1)
    if busy != ["0", "0"] and not a.force:
        raise SystemExit(f"Pluto DMA busy (rx,tx enable = {busy}); someone else is streaming. --force to ignore.")
    cmds = [f"echo 1 > {PHY}/out_altvoltage1_TX_LO_powerdown",
            f"echo -89.75 > {PHY}/out_voltage0_hardwaregain",
            f"echo {a.loopback} > /sys/kernel/debug/iio/iio:device0/loopback"]
    if a.rate:
        cmds.append(f"echo {int(a.rate)} > {PHY}/in_voltage_sampling_frequency")
    cmds.append(f"cat {PHY}/in_voltage_sampling_frequency; iio_reg cf-ad9361-dds-core-lpc 0x800000BC")
    out = ssh(a.host, "; ".join(cmds)).split()
    rate, gpio = int(out[0]), int(out[1], 16)
    if gpio & 0x700:
        raise SystemExit(f"DAC GPIO 0xBC = {gpio:#x}: custom-bitstream mode bits set; RX DMA would time out")
    return rate


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default=os.environ.get("PLUTO", "pluto.local"))
    ap.add_argument("--server", choices=IMPL, default="iiod")
    ap.add_argument("--port", type=int, default=None)
    ap.add_argument("--mode", choices=["rx", "tx", "both", "idle"], default="rx")
    ap.add_argument("--rate", type=float, default=None, help="sample rate to set (default: leave)")
    ap.add_argument("--buf", type=int, default=65536, help="buffer size in samples")
    ap.add_argument("--depth", type=int, default=1, help="iiod requests in flight")
    ap.add_argument("--cs8", action="store_true", help="RX voltage0 only (tezuka packed int8, 2 B/sample)")
    ap.add_argument("--secs", type=float, default=5)
    ap.add_argument("--warm", type=float, default=2)
    ap.add_argument("--loopback", type=int, default=0)
    ap.add_argument("--procs", default="iiod fhd_base piiod")
    ap.add_argument("--tag", default="")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--fastopt", default="", help="extra options for the fast server (k=v,...)")
    a = ap.parse_args()
    if a.port is None:
        a.port = {"iiod": 30431, "fhd": 5711, "fast": 30432}[a.server]
    a.rxmask, a.ssz = (0x1, 2) if a.cs8 else (0x3, 4)
    rate = setup_radio(a)
    a.actual_rate = rate

    st = Stats()
    rxf, txf = IMPL[a.server]
    thr = []
    if a.mode in ("rx", "both"):
        thr.append(threading.Thread(target=runner, args=(rxf, a, st), daemon=True))
    if a.mode in ("tx", "both"):
        thr.append(threading.Thread(target=runner, args=(txf, a, st), daemon=True))
    snap = subprocess.Popen(["ssh", "-o", "BatchMode=yes", "-i", KEY, f"root@{a.host}",
                             f"sh /tmp/piiod/snap.sh {a.warm} {a.secs} {a.procs}"],
                            stdout=subprocess.PIPE, text=True)
    for t in thr:
        t.start()
    marks = []
    lines = []
    for l in snap.stdout:
        l = l.rstrip("\n")
        if l in ("MARK0", "MARK1"):
            marks.append((time.perf_counter(), st.rx, st.tx))
            continue
        lines.append(l)
    snap.wait()
    st.stop = True
    for t in thr:
        t.join(timeout=3)
    txt = "\n".join(lines)
    flags = [l for l in lines if l.startswith("@flags")][0].split()[1:]
    before = txt.split("@@BEFORE")[1].split("@@AFTER")[0]
    after = txt.split("@@AFTER")[1]
    (t0, r0, x0), (t1, r1, x1) = marks
    dur = t1 - t0
    res = diff(before, after, dur, a.procs.split())
    bps = a.ssz if a.mode != "tx" else 4
    want_rx = rate * a.ssz / 1e6
    want_tx = rate * 4 / 1e6
    out = {"date": time.strftime("%Y-%m-%d %H:%M:%S"), "tag": a.tag, "server": a.server, "mode": a.mode,
           "rate": rate, "buf": a.buf, "depth": a.depth, "cs8": a.cs8, "secs": round(dur, 2),
           "rx_MBs": round((r1 - r0) / dur / 1e6, 2), "tx_MBs": round((x1 - x0) / dur / 1e6, 2),
           "want_rx_MBs": round(want_rx, 2) if a.mode in ("rx", "both") else 0,
           "want_tx_MBs": round(want_tx, 2) if a.mode in ("tx", "both") else 0,
           # a direction with no DMA running always shows its flag set, so only report the ones being streamed
           "adc_ovf": (int(flags[0], 16) >> 2 & 1) if a.mode in ("rx", "both") else 0,
           "dac_unf": (int(flags[1], 16) & 1) if a.mode in ("tx", "both") else 0, "txlo_pd": int(flags[2]),
           "err": st.err, "fast": st.extra, "fastopt": a.fastopt, **res}
    os.makedirs(os.path.join(ROOT, "results"), exist_ok=True)
    with open(os.path.join(ROOT, "results", "runs.jsonl"), "a") as f:
        f.write(json.dumps(out) + "\n")
    summary(out)


def summary(o):
    c0, c1 = o["cpu"].get("cpu0", {}), o["cpu"].get("cpu1", {})
    busy = lambda c: round(100 - c.get("idle", 100), 1)
    irq = o["irq_s"]
    pick = lambda k: sum(irq.get(k, [0, 0]))
    procs = " ".join(f"{k.split(':')[0]}={v['cpu%']}%" for k, v in o["proc"].items() if v["cpu%"] > 0.5)
    fx = o.get("fast") or {}
    bad = o["adc_ovf"] or o["dac_unf"] or o["err"] or fx.get("lost") or fx.get("xrun") or fx.get("dma_timeout")
    ok = "OK " if not bad else "BAD"
    print(f"{ok} {o['tag']:<14} {o['server']:<4} {o['mode']:<4} {o['rate']/1e6:6.2f}Msps buf={o['buf']:<7} d={o['depth']} "
          f"rx {o['rx_MBs']:6.2f}/{o['want_rx_MBs']:<6} tx {o['tx_MBs']:6.2f}/{o['want_tx_MBs']:<6} MB/s | "
          f"cpu0 {busy(c0):5.1f}% (u{c0.get('usr')} s{c0.get('sys')} i{c0.get('irq')} si{c0.get('sirq')}) "
          f"cpu1 {busy(c1):5.1f}% (u{c1.get('usr')} s{c1.get('sys')} i{c1.get('irq')} si{c1.get('sirq')}) | "
          f"eth {pick('eth0')}/s dma {pick('7c400000.dma') + pick('7c420000.dma')}/s ctxt {o['ctxt_s']}/s "
          f"retx {o['tcp_retrans_s']}/s udp_sndbuf_err {o.get('udp_sndbuf_err', 0)} | {procs} | ovf={o['adc_ovf']} unf={o['dac_unf']} {fx if fx else ''} {o['err'] or ''}")


if __name__ == "__main__":
    sys.path.insert(0, HERE)
    main()
