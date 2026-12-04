# pluto-iiod results log

Hill-climbing log for cutting the PlutoSky R2's CPU/IRQ load while streaming IQ. Every number comes from
`bench/bench.py` (raw rows in `results/runs.jsonl`) or the board microbenchmarks in `board/`.

**How to read the numbers.** cpu0/cpu1 are total busy % over a 5 s window (2 s warm-up). The board is **not idle at
idle**: tezuka's shell-script watchers keep each core ~22-35% busy (user ~9%, sys ~20%) and hit the QSPI flash
~3000 IRQs/s, so subtract ~25-30% per core for "our" cost. The ETH IRQ is on core 0, the DMA IRQs and iiod on core 1
(tezuka's S25irqaffinity + S23udc). `si` = softirq share. `ok` means no sticky ADC overflow (RX) / DAC underflow (TX)
in the window and full throughput. Other users share the board: before each run the bench checks that no DMA buffer
is enabled.

## Setup
- PlutoSky R2, tezuka (Linux 6.12.77, PREEMPT, HZ=1000), libiio/iiod 0.26, gigabit to a Windows host (IP MTU 1500).
- Pluto eth0 MTU was 3900 (set at runtime by someone; not in any config file).
- RX = cf-ad9361-lpc voltage0+1 (4 B/sample) unless `cs8` (voltage0 only, tezuka's packed int8, 2 B/sample).
  TX = cf-ad9361-dds-core-lpc voltage0+1, zeros, TX LO powered down, -89.75 dB.

## 2026-12-04 Baseline: where the CPU goes

### Microbenchmarks (board/iiobench, board/netbench)
| what | result |
|---|---|
| DMA refill/push alone, 31 MB/s | 0.7% CPU (the kernel DMA path is cheap) |
| read from the RX DMA mmap (dma_mmap_coherent: non-cacheable) | 146-215 MB/s (glibc memcpy / NEON 64 B bursts) -> ~14% of a core at 31 MB/s |
| write into the TX DMA mmap (write-combining) | ~1.3 GB/s, ~5% of a core at 31 MB/s |
| cached memcpy | 360-760 MB/s |
| axi_dmac IRQs | 2 per block (SOT + EOT) |

Board **send** path, 64 KiB per syscall, cached source (netbench send):
| transport | 30 MB/s: cpu0 / cpu1 busy | 55-60 MB/s: cpu0 / cpu1 | max |
|---|---|---|---|
| TCP | 59 / 48 | 99 / 62 (55 MB/s) | 58 MB/s, cpu0 pegged |
| TCP + MSG_ZEROCOPY | 69 / 57 | 94 / 75 | 55 MB/s (completion handling eats the gain) |
| UDP 1472 B datagrams | 60 / 47, 20k IRQ/s | 91 / 68 | 56 MB/s |
| **UDP GSO** (UDP_SEGMENT 1472, 64 KB sends) | **48 / 46** | **54 / 55 (60 MB/s)** | **102 MB/s** |

Board **receive** path (PC pushes, netbench recv), MTU 3900:
| transport | 30 MB/s cpu0 (si) / cpu1 | max |
|---|---|---|
| TCP | 70 (45) / 46 | 53 MB/s at cpu0 92 (si 77) |
| UDP | 84 (62) / 63 | ~40 MB/s, drops |
| UDP + UDP_GRO | 81 (57) / 45 | ~36 MB/s, drops |

### Stock iiod and fhd, full matrix
fhd is a minimal TCP <-> DMA streamer from another project (one stream per port, no per-buffer requests); its source is not included here.
Stock iiod = depth 1 (one READBUF/WRITEBUF round trip per buffer, what every libiio client does).
Summary of the ceilings (details below):
- RX: 55-62 MB/s (61.4 MB/s cs8 at 30.72 Msps works only with 256k-sample buffers). Core 0 softirq ~90%, core 1 ~95%.
- TX: 53-55 MB/s; core 0 softirq 92-97%.
- RX+TX together: 3.84 Msps (15+15 MB/s) works; 7.68 Msps (31+31) fails at every buffer size.
- fhd is within a few % of iiod everywhere: with TCP on core 0 as the wall, the daemon design hardly matters.
- fhd RX with 16k-sample buffers *stalls* after an overload (refill -110 after ~66 blocks on the next client) - see the stall section.

#### stock iiod
| tag | server | mode | buf | Msps | rx MB/s | tx MB/s | cpu0 % (si) | cpu1 % | daemon % | eth irq/s | dma irq/s | ok |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| base | iiod | rx | 16384 | 3.84 | 15.4/15.4 | - | 57 (22) | 50 | 28 | 1480 | 471 | ok |
| base | iiod | rx | 16384 | 7.68 | 30.7/30.7 | - | 75 (43) | 72 | 55 | 2939 | 934 | ovf |
| base | iiod | rx | 16384 | 15.36 | 43.3/61.4 | - | 92 (61) | 92 | 75 | 4190 | 1306 | ovf |
| base | iiod | rx | 16384 | 23.04 | 42.0/92.2 | - | 97 (62) | 94 | 80 | 4336 | 1303 | ovf |
| base | iiod | rx cs8 | 16384 | 30.72 | 33.6/61.4 | - | 89 (64) | 88 | 72 | 6364 | 2039 | ovf |
| base | iiod | tx | 16384 | 3.84 | - | 15.4/15.4 | 61 (27) | 43 | 15 | 1278 | 470 | ok |
| base | iiod | tx | 16384 | 7.68 | - | 30.6/30.7 | 76 (52) | 56 | 30 | 2543 | 943 | unf |
| base | iiod | tx | 16384 | 15.36 | - | 42.8/61.4 | 95 (77) | 70 | 39 | 3432 | 1303 | unf |
| base | iiod | tx | 16384 | 23.04 | - | 43.5/92.2 | 94 (78) | 66 | 39 | 3473 | 1329 | unf |
| base | iiod | both | 16384 | 3.84 | 15.4/15.4 | 15.4/15.4 | 79 (50) | 64 | 44 | 2518 | 938 | ok |
| base | iiod | both | 16384 | 7.68 | 30.7/30.7 | 16.6/30.7 | 98 (82) | 91 | 78 | 3294 | 1482 | ovf unf |
| base | iiod | both | 16384 | 15.36 | 31.7/61.4 | 16.2/61.4 | 99 (84) | 94 | 77 | 3321 | 1493 | ovf unf |
| base | iiod | rx | 65536 | 3.84 | 15.4/15.4 | - | 54 (22) | 43 | 20 | 871 | 117 | ok |
| base | iiod | rx | 65536 | 7.68 | 30.7/30.7 | - | 70 (44) | 61 | 39 | 1615 | 234 | ok |
| base | iiod | rx | 65536 | 15.36 | 55.8/61.4 | - | 98 (81) | 96 | 70 | 3049 | 425 | ovf |
| base | iiod | rx | 65536 | 23.04 | 54.7/92.2 | - | 98 (83) | 95 | 72 | 2919 | 420 | ovf |
| base | iiod | rx cs8 | 65536 | 30.72 | 55.3/61.4 | - | 100 (79) | 96 | 84 | 3156 | 844 | ovf |
| base | iiod | tx | 65536 | 3.84 | - | 15.4/15.4 | 46 (25) | 40 | 9 | 569 | 117 | ok |
| base | iiod | tx | 65536 | 7.68 | - | 30.7/30.7 | 70 (50) | 46 | 19 | 1131 | 234 | ok |
| base | iiod | tx | 65536 | 15.36 | - | 52.8/61.4 | 96 (92) | 77 | 33 | 1871 | 404 | unf |
| base | iiod | tx | 65536 | 23.04 | - | 53.9/92.2 | 97 (93) | 78 | 34 | 1957 | 425 | unf |
| base | iiod | both | 65536 | 3.84 | 15.3/15.4 | 15.3/15.4 | 74 (48) | 61 | 31 | 1282 | 234 | ok |
| base | iiod | both | 65536 | 7.68 | 30.7/30.7 | 23.1/30.7 | 99 (90) | 92 | 58 | 2366 | 433 | unf |
| base | iiod | both | 65536 | 15.36 | 45.6/61.4 | 12.8/61.4 | 100 (96) | 98 | 74 | 2536 | 479 | ovf unf |
| base | iiod | rx | 262144 | 3.84 | 15.2/15.4 | - | 45 (22) | 38 | 16 | 444 | 29 | ok |
| base | iiod | rx | 262144 | 7.68 | 30.7/30.7 | - | 71 (40) | 62 | 39 | 1073 | 59 | ok |
| base | iiod | rx | 262144 | 15.36 | 59.2/61.4 | - | 98 (89) | 94 | 61 | 1544 | 105 | ovf |
| base | iiod | rx | 262144 | 23.04 | 61.9/92.2 | - | 99 (90) | 94 | 66 | 1736 | 117 | ovf |
| base | iiod | rx cs8 | 262144 | 30.72 | 61.4/61.4 | - | 99 (92) | 98 | 80 | 2190 | 244 | ok |
| base | iiod | tx | 262144 | 3.84 | - | 15.2/15.4 | 44 (24) | 39 | 8 | 378 | 29 | ok |
| base | iiod | tx | 262144 | 7.68 | - | 30.7/30.7 | 66 (48) | 44 | 16 | 744 | 59 | ok |
| base | iiod | tx | 262144 | 15.36 | - | 54.5/61.4 | 97 (94) | 80 | 29 | 1333 | 104 | unf |
| base | iiod | tx | 262144 | 23.04 | - | 55.4/92.2 | 99 (96) | 83 | 30 | 1344 | 105 | unf |
| base | iiod | both | 262144 | 3.84 | 15.3/15.4 | 15.3/15.4 | 69 (42) | 51 | 25 | 986 | 60 | ok |
| base | iiod | both | 262144 | 7.68 | 30.7/30.7 | 23.9/30.7 | 95 (83) | 78 | 34 | 1826 | 102 | unf |
| base | iiod | both | 262144 | 15.36 | 49.1/61.4 | 6.4/61.4 | 97 (88) | 88 | 53 | 1469 | 106 | ovf unf |

#### fhd (copy on ports 5711/5712)
| tag | server | mode | buf | Msps | rx MB/s | tx MB/s | cpu0 % (si) | cpu1 % | daemon % | eth irq/s | dma irq/s | ok |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| base | fhd | rx | 16384 | 3.84 | 15.3/15.4 | - | 53 (19) | 43 | 20 | 796 | 467 | ok |
| base | fhd | rx | 16384 | 7.68 | 30.7/30.7 | - | 68 (38) | 60 | 39 | 1545 | 934 | ok |
| base | fhd | rx | 16384 | 15.36 | 53.4/61.4 | - | 100 (95) | 93 | 30 | 2574 | 1442 | ovf |
| base | fhd | rx | 16384 | 23.04 | 0.0/92.2 | - | 38 (0) | 36 | 0 | 9 | 0 | ovf err |
| base | fhd | rx cs8 | 16384 | 30.72 | 0.0/61.4 | - | 23 (0) | 22 | 0 | 9 | 0 | ovf err |
| base | fhd | tx | 16384 | 3.84 | - | 15.4/15.4 | 54 (22) | 47 | 6 | 375 | 467 | ok |
| base | fhd | tx | 16384 | 15.36 | - | 55.1/61.4 | 97 (95) | 82 | 38 | 1521 | 1912 | unf |
| base | fhd | tx | 16384 | 23.04 | - | 55.2/92.2 | 100 (98) | 87 | 33 | 1525 | 1685 | unf |
| base | fhd | both | 16384 | 3.84 | 15.4/15.4 | 15.4/15.4 | 69 (42) | 53 | 29 | 1046 | 938 | ok |
| base | fhd | both | 16384 | 15.36 | 45.0/61.4 | 5.4/61.4 | 100 (99) | 90 | 41 | 2038 | 1528 | ovf unf |
| base | fhd | rx | 65536 | 3.84 | 15.3/15.4 | - | 58 (20) | 46 | 19 | 536 | 118 | ok |
| base | fhd | rx | 65536 | 7.68 | 30.7/30.7 | - | 70 (38) | 61 | 37 | 1033 | 234 | ok |
| base | fhd | rx | 65536 | 15.36 | 52.8/61.4 | - | 100 (99) | 85 | 42 | 2560 | 411 | ovf |
| base | fhd | rx | 65536 | 23.04 | 60.3/92.2 | - | 100 (96) | 95 | 59 | 1620 | 452 | ovf |
| base | fhd | rx cs8 | 65536 | 30.72 | 0.0/61.4 | - | 38 (0) | 37 | 0 | 12 | 0 | ovf err |
| base | fhd | tx | 65536 | 3.84 | - | 15.3/15.4 | 40 (20) | 28 | 4 | 125 | 117 | ok |
| base | fhd | tx | 65536 | 15.36 | - | 55.3/61.4 | 94 (92) | 78 | 23 | 984 | 419 | unf |
| base | fhd | tx | 65536 | 23.04 | - | 55.8/92.2 | 100 (99) | 88 | 29 | 1239 | 423 | unf |
| base | fhd | both | 65536 | 3.84 | 15.4/15.4 | 15.4/15.4 | 68 (44) | 51 | 24 | 895 | 236 | ok |
| base | fhd | both | 65536 | 7.68 | 30.7/30.7 | 27.8/30.7 | 96 (90) | 84 | 54 | 2046 | 492 | unf |
| base | fhd | both | 65536 | 15.36 | 48.8/61.4 | 4.5/61.4 | 100 (98) | 87 | 40 | 1907 | 403 | ovf unf |
| base | fhd | rx | 262144 | 3.84 | 15.4/15.4 | - | 56 (23) | 48 | 13 | 352 | 29 | ok |
| base | fhd | rx | 262144 | 7.68 | 30.7/30.7 | - | 72 (42) | 57 | 26 | 681 | 59 | ok |
| base | fhd | rx | 262144 | 15.36 | 53.9/61.4 | - | 96 (90) | 79 | 39 | 1725 | 103 | ovf |
| base | fhd | rx | 262144 | 23.04 | 53.8/92.2 | - | 97 (90) | 79 | 42 | 1772 | 105 | ovf |
| base | fhd | rx cs8 | 262144 | 30.72 | 52.6/61.4 | - | 97 (90) | 82 | 38 | 1851 | 99 | ovf |
| base | fhd | tx | 262144 | 3.84 | - | 15.4/15.4 | 44 (20) | 40 | 3 | 67 | 29 | ok |
| base | fhd | tx | 262144 | 7.68 | - | 30.8/30.7 | 66 (47) | 57 | 10 | 278 | 59 | ok |
| base | fhd | tx | 262144 | 15.36 | - | 56.5/61.4 | 93 (91) | 74 | 27 | 966 | 110 | unf |
| base | fhd | tx | 262144 | 23.04 | - | 60.9/92.2 | 100 (99) | 78 | 34 | 1226 | 114 | unf |
| base | fhd | both | 262144 | 3.84 | 15.4/15.4 | 15.4/15.4 | 70 (42) | 50 | 19 | 903 | 59 | ok |
| base | fhd | both | 262144 | 7.68 | 30.7/30.7 | 25.2/30.7 | 94 (85) | 71 | 36 | 1739 | 107 | unf |
| base | fhd | both | 262144 | 15.36 | 44.6/61.4 | 6.2/61.4 | 100 (98) | 82 | 34 | 1732 | 97 | ovf unf |

## Hill-climb steps

| # | date | change | before | after | verdict |
|---|---|---|---|---|---|
| 1 | 2026-12-04 | Pluto eth0 MTU 3900 -> 1500 (runtime; PC is at 1500 so frames are 1500 either way). macb allocates, maps and invalidates a full MTU-sized skb per received frame, so at 3900 every 1.5 KB frame paid for ~4 KB of cache maintenance and an 8 KB kmalloc. | TCP recv 53 MB/s: cpu0 92% (si 77). iiod TX 15.36 Msps: 52.8/61.4 MB/s, cpu0 si 92%. iiod TX 7.68: cpu0 si 49.5%. iiod RX 7.68: cpu0 si 44% | TCP recv 53 MB/s: cpu0 68% (si 40). iiod TX 15.36: 61.3/61.4 MB/s, si 57%. iiod TX 7.68: si 28%. iiod RX 7.68: si 31% | **kept** (runtime setting; see firmware list) |
| 2 | 2026-12-04 | **piiod** (Rust) compat mode on :30432: libiio 0.x protocol, data path on the block ioctls, one thread per client (no R/W hand-off thread), header+mask+data in one writev. Control answers diffed against stock iiod (`bench/compat_check.py`): identical except padding bytes in the read-all-attributes blob. | stock (MTU 1500): TX 7.68 iiod 17%, ctxt 5.2k/s; both 7.68 iiod 58% | TX 7.68 piiod 9.4%, ctxt 3.8k/s; both 7.68 49%; RX equal (39 vs 40%) | **kept** |
| 3 | 2026-12-04 | TCP knobs: CUBIC instead of BBR, pfifo_fast instead of fq (S02sysctl sets bbr+fq) | piiod RX 15.36: cpu0 86-91%, TX 15.36 cpu0 72-74% | all four combinations within the run-to-run noise (+-4%) | reverted |
| 4 | 2026-12-04 | **fast mode, RX over UDP with GSO** (:30433, `STREAM ... udp=PORT`): 44 x 1472-byte segments per sendmsg, a 16-byte header (offset, flags) per datagram, iovec straight from the DMA block | TCP (compat) RX 15.36 Msps: cpu0 85-90% (si 56-62) | UDP RX 15.36: cpu0 60-62% (**si 14-16**), cpu1 78%; 23.04 Msps 86-90 MB/s with overflow flagged | **kept** |
| 5 | 2026-12-04 | fast mode TX: raw TCP stream into DMA blocks, no zero blocks pre-queued, no per-buffer reply | compat TX ceiling ~82-86 MB/s with underflows | 92.2 MB/s (23.04 Msps) clean, eth 520 IRQ/s, daemon 32-35% | **kept** |
| 6 | 2026-12-04 | **RX DMA stall root cause** (goal 4). iiobench, no network, 23.04 Msps, consumer burning 3 ms/block: SCHED_OTHER on core 1 -> 85 MB/s, 0 errors (drops, as it should); SCHED_RR 99 on core 1 -> 16 blocks/s, refill -110; SCHED_RR 99 on core 0 -> fine. `sched_rt_runtime_us = -1` (RT throttling off), so a CPU-bound RT thread on the DMA-IRQ core starves ksoftirqd/1, where the axi_dmac completion tasklet lands under load; blocks are never marked done and the DMA runs dry. fhd (SCHED_FIFO 90, core 1) and iiod (S23udc: chrt -r 99, core 1) are both exposed. Fix in piiod: drop any inherited RT policy, run SCHED_OTHER nice -20. | piiod at RR99, fast RX 23.04: 0 MB/s, DMA dead | 80-87 MB/s, overflow flagged, keeps running; compat 68-70 MB/s | **kept** |
| 7 | 2026-12-04 | default RX kernel blocks = 16 MiB / block size, clamped 4..16 (compat TX stays 4: libiio queues them as zeros, each adds TX latency) | nice -20 + 4 blocks: overflows at 15.36 in 2/2 | 16 blocks: clean (one run had host-side UDP loss) | **kept** |
| 8 | 2026-12-04 | SCHED_FIFO 20 for TX threads only (they always sleep waiting for client data or a free block, so they cannot starve ksoftirqd) | compat TX 15.36 at nice -20: DAC underflow in 2/3 runs (stock iiod 0/3) | 3/3 clean, daemon 19% vs stock 35%; TX/both overload still degrades without stalling | **kept** |
| 9 | 2026-12-04 | NAPI: napi_defer_hard_irqs 1 -> 4, gro_flush_timeout 20 -> 100 us; also 0/0 (off) | defer 1 / 20 us (tezuka): eth 2.5k IRQ/s on UDP RX 15.36 | 4/100us: eth -30%, cpu0 si -5, but RX+TX delivery worse 2/2. Off: **35k IRQ/s** (one TX completion IRQ per packet) | reverted (tezuka's 1/20us stays: essential) |
| 10 | 2026-12-04 | RPS: eth0 rx-0 protocol work to core 1 | - | no gain on TX, RX or both | reverted |

### Background load (not streaming, but it is the biggest CPU and IRQ consumer)
tezuka's MQTT state publisher `/root/api_controller.sh` shells out to `fw_printenv` (reads the U-Boot environment
from QSPI) many times per cycle. Paused for one 5 s window (SIGSTOP/SIGCONT):

| | cpu0 | cpu1 | QSPI IRQ/s | ctxt/s |
|---|---|---|---|---|
| idle, as shipped | 24-36% | 25-37% | 3208 | 3641 |
| idle, api_controller paused | **4.6%** | **6.6%** | **0** | 2703 |

That is 40-60% of one core, more than piiod spends streaming 30 MB/s. (firmware list)
| 11 | 2026-12-04 | DMA block size in fast mode (axi_dmac raises SOT + EOT = 2 IRQs per block) | 16k samples: 1873 DMA IRQ/s, RX cpu1 85%, TX piiod 27% | 64k: 469/s; 256k: 118/s, RX cpu1 79%, TX 17%; 1M: 29/s, RX 77% | **kept** as advice: RX 256k-sample blocks, TX 64k-256k |
| 12 | 2026-12-04 | fast RX over UDP with `workers=2`: the dispatcher thread dequeues, sender threads pinned one per core do the uncached read + UDP/IP stack; blocks may leave out of order (every datagram carries its offset) | workers=1, 23.04 Msps: cpu1 98%, overflow | 23.04 Msps clean (cpu0 87%, cpu1 82%); 2-worker capture of 69 M samples with BIST tone: contiguous | **kept** |
| 13 | 2026-12-04 | native C receiver (`host/piiod_fast.h`, `host/piiod_cap.c`) instead of the Python bench client | Python client loses 0.4-1.4 MB of datagrams at 25-27 Msps; board UDP SndbufErrors 0 | C client: 23.04 / 25 / 27 / **28 Msps cs16 (91.9 / 99.6 / 107.4 / 110.9 MB/s): 0 bytes lost, 0 overflows**; 29 Msps falls over. 27 Msps BIST capture (53.5 M samples) contiguous. At 27 Msps: cpu0 79%, cpu1 77% (incl. ~25%/core tezuka background), eth 3.7k IRQ/s, DMA 136 IRQ/s | **kept** (the losses were the host) |
| 14 | 2026-12-04 | fast TX ceiling; RPS (rx-0 -> core 1) at the edge | 25 Msps: 98.5 MB/s, cpu0 si 95% | RPS: 99.8 MB/s, cpu0 si 85%; 27 Msps 105.4 vs 103.9 MB/s; still underflows | not kept (marginal; optional for TX-heavy use). TX clean ceiling ~23-24 Msps (92 MB/s) |

### Sample contiguity (BIST tone at rate/32, de-rotated; any slip not a multiple of 32 samples shows as a phase step)
| path | 7.68 Msps, 3 s | 15.36 Msps, 3 s | 23.04 Msps | 27 Msps |
|---|---|---|---|---|
| piiod fast TCP | contiguous | contiguous | - | - |
| piiod fast UDP (1 worker) | contiguous, 92.0/92.0 MB received | contiguous | - | - |
| piiod fast UDP (2 workers, 256k blocks) | - | - | contiguous (69 M samples) | contiguous (53.5 M samples, C client) |
| stock iiod / piiod compat, depth-1 Python READBUF client | 2 s: contiguous both; 4 s: one overflow slip per capture for **both** servers (client-side stalls of a one-request-per-buffer client) | | | |

### Clients tested against piiod (port 30432)
- libiio **0.23** (Ubuntu): `iio_info` output identical to stock (197 lines, live values filtered), `iio_attr` read/write,
  `iio_readdev` / `iio_writedev` 16 MB each, cyclic `iio_writedev -c`.
- libiio **0.18** (PothosSDR, ctypes): a ctypes bench script's `selftest`, all 10 checks pass (BIST tone image 200 dB down).
- 0.18 and 0.23 cannot put a port in the URI; both were run through a local forwarder (`bench/fwd.py`, socat).

### More steps
| # | date | change | before | after | verdict |
|---|---|---|---|---|---|
| 15 | 2026-12-04 | `net.core.busy_read/busy_poll = 50` (pull NAPI RX into piiod's thread on core 1) at the fast-TX edge | 25 Msps: cpu0 si 92% | si 94%, no change | reverted |
| 16 | 2026-12-04 | full duplex, fast mode: 1 vs 2 RX workers | stock iiod (MTU 1500) 9.6 Msps: TX underflows, cpu0 92.5% (si 71) | 1 worker: **10.24 Msps (41+41 MB/s) clean**, cpu0 78%; 2 workers worse (core 0 is shared with TX's receive softirq) | **kept**: workers=1 for duplex, 2 for RX-only |
| 17 | 2026-12-04 | `piiod-enable.sh` / `piiod-disable.sh`: piiod on 30431 + 30433, stock iiod USB-only on 30430 with DNS-SD suppressed, static avahi service for piiod on 30431, gadget binding preserved | - | round trip tested: discovery -> piiod, pluto-sdr `selftest` passes on the default port, disable restores iiod with identical args / SCHED_RR 99 / core-1 affinity | **kept** (not enabled at boot) |

Not tried, with reasons: **io_uring** (the fast paths already make one syscall per 64 KB; syscalls are not where the
time goes), **MSG_ZEROCOPY/sendfile/splice/vmsplice from the DMA blocks** (the legacy block mmap is VM_PFNMAP, so
pinning user pages fails; MSG_ZEROCOPY from cached memory measured no better than plain TCP), **IIO DMABUF**
(kernel has no udmabuf and no dma-heaps to export buffers from), **ethtool -C coalescing** (macb on Zynq does not
support it; tezuka's napi_defer_hard_irqs=1 + gro_flush_timeout=20us is the software equivalent and it matters: 35k
-> 2.5k IRQ/s), **jumbo frames** (needs the host NIC's MTU raised from 1500).

## Summary: best configuration vs stock

Best configuration: Pluto eth0 MTU matching the LAN (1500 here), piiod (SCHED_OTHER nice -20, TX threads FIFO 20),
fast mode with 256k-sample RX blocks / 64k-256k TX blocks, `workers=2` for RX-only and 1 for full duplex. Native C
client (`host/piiod_fast.h`). tezuka's NAPI deferral, IRQ affinity, fq/bbr left as they were.

| direction | stock iiod as found (MTU 3900) | stock iiod, MTU 1500 | piiod compat (libiio clients), MTU 1500 | piiod fast mode, MTU 1500 |
|---|---|---|---|---|
| RX ceiling, cs16 | ~14 Msps (55-62 MB/s), cpu0 si ~90% | 15.36 Msps (61 MB/s); 23.04 fails at 66 MB/s | 15.36 Msps; overload degrades (70 MB/s at 23.04) | **28 Msps (110.9 MB/s), 0 loss** |
| RX 61 MB/s (15.36 Msps) cpu0 / cpu1 busy | fails (53-56 MB/s) | 89% / 89% (iiod 82%) | 87% / 87% (piiod 76%) | **68% / 59%** (UDP, 2 workers); TCP 87/86 |
| RX 30.7 MB/s (7.68 Msps) cpu0 / cpu1 | 71% / 61% | 60% / 56% | 58% / 59% | **48% / 55%** (UDP, 1 worker) |
| TX ceiling | ~53-55 MB/s | 15.36 Msps clean, 82 MB/s with underflow at 23.04 | 15.36 Msps clean (RT TX thread) | **23.04 Msps (92 MB/s) clean**, ~100 MB/s max |
| TX 61 MB/s cpu0 (si) / daemon / ctxt | fails | 80% (58) / 35% / 6.7k/s | 73% (46) / 20% / 4.3k/s | 69-73% (44-45) / 17% / 3.9k/s, eth 480 IRQ/s vs 2160 |
| RX+TX together | 3.84 Msps | 7.68 Msps (cpu0 84%); 9.6 fails | 7.68 Msps (cpu0 83%) | **10.24 Msps (41+41 MB/s), cpu0 78%** |
| RX DMA under overload | fhd: stalls (refill -110); iiod exposed (RT 99 on the DMA core) | same | degrades: overflow reported, keeps streaming | degrades: overflow reported in-band, keeps streaming |

Idle board: 25-37% per core, of which ~20-30% per core and all 3200 QSPI IRQ/s are tezuka's api_controller.sh.
