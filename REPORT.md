# PlutoSky R2 streaming: report (2026-12-04)

All numbers are from [RESULTS.md](RESULTS.md). Raw runs are in `results/runs.jsonl`.

## Best configuration
1. **The Pluto's eth0 MTU should match the frames the LAN actually carries** (1500 here). It is a runtime setting.
2. **piiod** in place of iiod on the network side. Stock iiod stays for USB (`board/piiod-enable.sh`).
3. For high rates, piiod's **fast mode**:
   - RX: UDP with GSO, 256k-sample blocks, `workers=2` for RX-only and 1 for full duplex.
   - TX: TCP stream, 64k-256k-sample blocks.
   - A native client (`host/piiod_fast.h`).
4. Leave tezuka's existing tuning in place. Its NAPI deferral (`napi_defer_hard_irqs=1`, 20 µs) is essential.
   The IRQ affinity and fq/bbr settings are neutral.

## Numbers vs stock (gigabit, cs16 = 4 B/sample)
| | stock iiod as found | piiod fast mode |
|---|---|---|
| RX ceiling | ~14 Msps (55-62 MB/s) | **28 Msps (110.9 MB/s), 0 loss**, ~95% of GbE payload |
| TX ceiling | ~53-55 MB/s | **23 Msps (92 MB/s)** clean, ~100 MB/s max |
| RX+TX at once | 3.84 Msps | **10.24 Msps (41+41 MB/s)** |
| RX 61 MB/s, cpu0 / cpu1 busy | fails | 68% / 59% (idle is 25-37% per core) |
| TX 61 MB/s: eth IRQs, ctxt switches | 2160/s, 6.7k/s (stock, MTU 1500) | 480/s, 3.9k/s |
| overload | fhd/iiod RX DMA can stall for good | degrades; overflow reported in-band |

libiio clients on piiod's compat port, compared with stock iiod (both at MTU 1500):
- TX daemon CPU is about half (19-20% vs 35%).
- RX+TX 7.68 Msps costs less (cpu0 83% vs 84-88%, daemon 49-52% vs 58%).
- RX is equal. The cost there is TCP plus the uncached read, not the daemon.

## What helped
- **MTU 1500 on the Pluto.** macb allocates, maps and invalidates an MTU-sized buffer for every received frame.
  At 3900 the Pluto paid for ~4 KB of cache maintenance and an 8 KB allocation per 1.5 KB frame. Receive softirq
  halved: TCP receive at 53 MB/s went from cpu0 92% to 68%. This alone lifted stock iiod's TX from 53 to 61 MB/s.
- **UDP with GSO for RX instead of TCP.** Core 0 softirq at 61 MB/s fell from ~60% to ~14%: no ACK processing, and
  one 64 KB send per 44 packets.
- **Spreading RX sends over both cores** (`workers=2`). 23-28 Msps became clean.
- **No round trip per buffer** (fast mode). TX at 92 MB/s, and eth IRQs at 61 MB/s cut from 2160/s to 480/s.
- **Bigger DMA blocks.** axi_dmac raises 2 IRQs per block: 1873/s at 16k samples, 118/s at 256k.
- **Not running the streaming threads at RT priority.** This is the fix for the RX DMA stall (below).

## What did not help (measured)
- CUBIC vs BBR, pfifo_fast vs fq.
- MSG_ZEROCOPY.
- Plain UDP datagrams (20-38k IRQ/s).
- UDP+GRO on receive (worse than TCP).
- RPS (small gain only at the TX edge).
- Deeper NAPI deferral.
- Busy polling.
- NEON/ldm copy variants for the uncached DMA mapping. All land at 150-330 MB/s, depending on DDR contention.

Not possible on this kernel:
- Zero-copy send from the DMA blocks: the legacy mmap is PFNMAP.
- DMABUF: no udmabuf, no dma-heaps.
- ethtool coalescing: not supported by macb on Zynq.

## The RX DMA stall (goal 4)
It is not "userspace too slow". A consumer that falls behind while sleeping just loses blocks, which is correct.

The stall happens when the consumer is **CPU-bound at real-time priority on core 1, which also takes the DMA
interrupt**, while RT throttling is off (`sched_rt_runtime_us = -1`, as tezuka ships). The chain:
1. Under softirq load, the axi_dmac completion tasklet is deferred to `ksoftirqd/1`.
2. The RT thread never lets `ksoftirqd/1` run.
3. Blocks are never marked done, so the DMA runs dry, and `refill` returns -110.

Reproduced with no network at all (`iiobench ... spin3000` under `chrt -r 99 taskset -c 1`):
- 16 blocks/s with timeouts;
- the same consumer at normal priority, or at RT on core 0, keeps up.

fhd (SCHED_FIFO 90 on core 1) and stock iiod (`chrt -r 99 taskset -c 1` in S23udc) are both exposed. piiod drops
any RT policy it inherits and gives RT only to TX threads, which always sleep while they wait.

## Firmware changes this points to (minimal; none were made)
1. **`/root/api_controller.sh`.** It calls `fw_printenv` (a QSPI flash read) many times per publish cycle. That costs
   **20-30% of each core around the clock** and is the source of all ~3200 QSPI IRQs/s (idle falls to 5-7% per
   core with it paused). Fix: cache the values, or publish less often. This is the biggest single item.
2. **S23udc / RT policy.** Stop starting iiod with `chrt -r 99` on the DMA-IRQ core, or set
   `sched_rt_runtime_us=950000`, or move the DMA IRQs to core 0 in S25irqaffinity. Any one of these removes the stall.
3. **eth0 MTU.** Whatever sets 3900 at runtime should set it to match the LAN. Better: the macb RX buffer size
   should not follow MTU when jumbo frames aren't in use.
4. Bigger, kernel/HDL-level changes, for later:
   - Cacheable, coherent IIO DMA buffers (ACP + `dma-coherent`), or an exportable DMABUF path (udmabuf or dma-heaps).
     Either removes the uncached-read tax: reading the RX mapping runs at 150-330 MB/s, about 25-40% of a core
     at 61 MB/s.
   - A kernel with NO_HZ_IDLE: the local timer alone is ~1500 IRQs/s per core.
5. Optional: start piiod at boot (`piiod-enable.sh` from an init hook).

## Open items
- **Jumbo frames are untested.** It needs the host NIC's MTU raised from 1500,
  plus a matching Pluto MTU. Expect fewer packets on both paths. The per-byte cache maintenance stays.
- **piiod has no USB/FunctionFS path.** Stock iiod keeps serving USB on the side. It was not testable here: no USB
  host connected, and the gadget was found unbound.
- Compat mode with depth-1 clients still sees rare overflow slips over multi-second captures. Stock iiod shows them
  equally. This is inherent to one request per buffer. Use larger buffers, or the fast mode.
