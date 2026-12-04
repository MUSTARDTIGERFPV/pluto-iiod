#!/usr/bin/env python3
"""table.py TAG[,TAG...] [--server S] - markdown table of runs.jsonl rows (last run wins per configuration).

cpu0/cpu1 are total busy % (idle on this board is ~25-30% per core from tezuka's own scripts).
"""
import json, os, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
tags = sys.argv[1].split(",")
server = sys.argv[sys.argv.index("--server") + 1] if "--server" in sys.argv else None
rows = {}
for l in open(os.path.join(ROOT, "results", "runs.jsonl")):
    o = json.loads(l)
    if o["tag"] not in tags or (server and o["server"] != server):
        continue
    rows[(o["tag"], o["server"], o["mode"], o["buf"], o["rate"], o["cs8"], o["depth"])] = o
print("| tag | server | mode | buf | Msps | rx MB/s | tx MB/s | cpu0 % (si) | cpu1 % | daemon % | eth irq/s | dma irq/s | ok |")
print("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
for k in sorted(rows, key=lambda k: (k[0], k[1], k[3], ["rx", "tx", "both", "idle"].index(k[2]), k[4])):
    o = rows[k]
    c0, c1 = o["cpu"]["cpu0"], o["cpu"]["cpu1"]
    d = max([v["cpu%"] for v in o["proc"].values()] + [0])
    irq = o["irq_s"]
    s = lambda n: sum(irq.get(n, [0, 0]))
    ok = "ok" if not (o["adc_ovf"] or o["dac_unf"] or o["err"]) else ("ovf " * o["adc_ovf"] + "unf " * o["dac_unf"] + ("err" if o["err"] else "")).strip()
    rx = f"{o['rx_MBs']:.1f}/{o['want_rx_MBs']:.1f}" if o["want_rx_MBs"] else "-"
    tx = f"{o['tx_MBs']:.1f}/{o['want_tx_MBs']:.1f}" if o["want_tx_MBs"] else "-"
    print(f"| {o['tag']} | {o['server']}{'' if o['depth'] == 1 else ' d' + str(o['depth'])} | {o['mode']}{' cs8' if o['cs8'] else ''} "
          f"| {o['buf']} | {o['rate'] / 1e6:.2f} | {rx} | {tx} | {100 - c0['idle']:.0f} ({c0['sirq']:.0f}) "
          f"| {100 - c1['idle']:.0f} | {d:.0f} | {s('eth0')} | {s('7c400000.dma') + s('7c420000.dma')} | {ok} |")
