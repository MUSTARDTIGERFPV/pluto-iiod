# pluto-iiod

Cutting the PlutoSky R2's CPU and interrupt load for IQ streaming. Contents:
- **piiod**: a Rust replacement for iiod 0.26's network side. It's a drop-in for libiio 0.x clients on port 30431,
  and adds a fast streaming mode on 30433.
- A repeatable benchmark.
- The hill-climbing log ([RESULTS.md](RESULTS.md)) and the report ([REPORT.md](REPORT.md)).

## piiod

- **Compat mode (:30431)** speaks the libiio 0.x iiod protocol. The XML and attribute answers come from the board's own
  `libiio.so.0` (loaded with dlopen), so they are what stock iiod gives. Buffers bypass libiio: piiod drives the
  IIO block ioctls itself, and each client's thread does its own I/O. Tested with libiio 0.18 (a ctypes bench script on PothosSDR's libiio)
  and 0.23 (`iio_info`, `iio_attr`, `iio_readdev`, `iio_writedev`, cyclic TX).
  Differences from iiod:
  - one client per device buffer (`-EBUSY` for a second one);
  - TIMEOUT is per client;
  - no USB (stock iiod keeps that, see below).
- **Fast mode (:30433)**: no request per buffer. Works on any IIO buffer device and channel mask, in either direction.
  - RX goes over UDP with GSO (`udp=PORT`, optional `workers=2` to use both cores) or over TCP.
  - TX is a plain TCP stream.
  - Every datagram or record carries its stream offset, so the client can detect loss and reorder.
  - ADC overflow and DAC underflow are read from the AXI core every 100 ms and reported in-band.
  - The protocol is described at the top of `piiod/src/fast.rs`. The client library is `host/piiod_fast.h`
    (C, Linux and Windows), and `bench/fastproto.py` is the Python client.
- **Scheduling**: piiod never runs its RX threads at real-time priority. RESULTS.md step 6 explains why: a CPU-bound
  RT thread on the DMA-IRQ core stalls the RX DMA. TX threads use SCHED_FIFO 20.

### Control socket

For swapping the PL bitstream, the PL-side drivers (AXI DMAs, `cf_axi_adc`, `cf_axi_dds`) get unbound and rebound.
That kills every open `/dev/iio:deviceN` fd and block mapping, and the device numbers can change. piiod listens on
a Unix socket (`-C PATH`, default `/run/piiod.ctl`, mode 0600, `-C none` to disable) so a manager can ask it to let go
first. One command per line, one reply line:

| command | reply |
|---|---|
| `quiesce` | `ok quiesced` once no buffer, fd, mapping or libiio context is held; `err <why>` after 3 s (it stays quiesced) |
| `resume` | `ok resumed <ndevices>` with a fresh context, or `err <why>` |
| `status` | `state=running\|quiesced clients=N buffers=N ctx_gen=N` |

- While quiesced, OPEN and STREAM answer `-EBUSY`, and everything else a compat client sends answers `-ENODEV`.
- Open buffers end: a streaming READBUF or WRITEBUF gets `-ENODEV`, fast streams are closed. Compat connections stay up,
  but a session that had a buffer open has lost it and gets `-EBADF` until it OPENs again after `resume`.
- Without a control client nothing changes on the data path (one relaxed atomic load per block).
- A client that stopped reading holds its buffer until its socket is shut down, 1 s into the quiesce.

    echo quiesce | socat - UNIX-CONNECT:/run/piiod.ctl

Build (WSL, `armv7-unknown-linux-gnueabihf`, links only the board's glibc):

    wsl -d Ubuntu-22.04 -- bash tools/build_rust.sh        # -> out/piiod (about 500 KB, stripped)

Try it next to stock iiod (test ports 30432/30433; nothing else changes):

    scp -O out/piiod board/piiod_restart.sh root@pluto:/tmp/piiod/
    ssh root@pluto sh /tmp/piiod/piiod_restart.sh taskset -c 1

Switch the board over until the next reboot. Nothing is written to flash.

    scp -O out/piiod board/piiod-enable.sh board/piiod-disable.sh root@pluto:/tmp/piiod/
    ssh root@pluto sh /tmp/piiod/piiod-enable.sh      # piiod on 30431 + 30433; stock iiod keeps USB on 30430
    ssh root@pluto sh /tmp/piiod/piiod-disable.sh     # back to stock

The enable script also handles discovery and USB:
- It advertises `_iio._tcp` on 30431, and starts the USB-only stock iiod without DNS-SD, so discovery leads to piiod.
- It leaves the USB gadget bound or unbound as it found it.
- `PIIOD_MTU=1500` also sets the Pluto's MTU to match a 1500-byte LAN (RESULTS.md step 1).

Capture with the C client:

    gcc -O2 host/piiod_cap.c -o piiod_cap -lws2_32
    piiod_cap pluto.local 5 262144 "udp workers=2" out.cs16

## Benchmark

`bench/bench.py` streams through a server and measures the board over the same window:
- per-core user/sys/irq/softirq, interrupts/s per source, softirqs, context switches;
- eth packets/s, TCP retransmits, UDP send-buffer errors;
- the daemon's own CPU;
- the sticky ADC-overflow / DAC-underflow flags.

Each run appends a JSON line to `results/runs.jsonl`. `bench/table.py` turns runs into tables.

| script | what it runs |
|---|---|
| `bench/sweep.sh` | the baseline matrix |
| `bench/sweep_piiod.sh` | the matrix against piiod |
| `bench/knob.sh`, `bench/knob2.sh` | A/B tests of runtime kernel knobs |
| `bench/contiguity.py` | lost-sample check: AD9361 BIST tone at rate/32, de-rotated |
| `bench/compat_check.py` | diffs control-protocol answers between two servers |
| `board/iiobench.c` | DMA cost with no network, uncached-copy speed, slow-consumer and RT-starvation experiments |
| `board/netbench.c` | transport cost with no IIO |

The board is shared and not idle (tezuka's scripts keep each core 25-35% busy), so compare runs taken close together,
and repeat any result that matters.

## License

GPL-2.0-only, see [LICENSE](LICENSE).
