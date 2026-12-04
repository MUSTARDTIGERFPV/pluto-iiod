// SPDX-License-Identifier: GPL-2.0-only
/* iiobench - no-network cost of the IIO DMA path on the PlutoSky.
 *
 *   iiobench rx|tx SAMPLES SECS [copy] [kbufs]
 *
 * Streams RX (refill) or TX (push) through the board's libiio local backend (dlopen, as iiod does) and reports
 * blocks/s, MB/s and this thread's CPU. copy = none | memcpy | neon | touch: what is done with each block
 * (RX: read out of the uncached DMA mapping into a cached buffer; TX: write into it). Also prints raw copy
 * bandwidth uncached->cached and cached->cached for reference.
 */
#define _GNU_SOURCE
#include <arm_neon.h>
#include <dlfcn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef struct ctx_ iioctx_t;
typedef struct dev_ iiodev_t;
typedef struct chn_ iiochn_t;
typedef struct buf_ iiobuf_t;
static iioctx_t* (*p_local_ctx)(void);
static iiodev_t* (*p_find_dev)(const iioctx_t*, const char*);
static unsigned int (*p_chn_count)(const iiodev_t*);
static iiochn_t* (*p_get_chn)(const iiodev_t*, unsigned int);
static bool (*p_chn_is_output)(const iiochn_t*);
static const char* (*p_chn_id)(const iiochn_t*);
static void (*p_chn_enable)(iiochn_t*);
static void (*p_chn_disable)(iiochn_t*);
static int (*p_kbufs)(const iiodev_t*, unsigned int);
static iiobuf_t* (*p_create_buf)(const iiodev_t*, size_t, bool);
static void (*p_destroy_buf)(iiobuf_t*);
static void* (*p_buf_start)(const iiobuf_t*);
static ssize_t (*p_push)(iiobuf_t*);
static ssize_t (*p_refill)(iiobuf_t*);

static double now(clockid_t c)
{
  struct timespec t;
  clock_gettime(c, &t);
  return t.tv_sec + t.tv_nsec * 1e-9;
}
static void neon_copy(void* d, const void* s, size_t n)
{
  /* 64-byte bursts: vld1 of d0-d7 is one AXI burst on the A9 even from a non-cacheable mapping */
  const uint8_t* ss = s;
  uint8_t*       dd = d;
  for (size_t i = 0; i + 64 <= n; i += 64, ss += 32, dd += 32)
    __asm__ volatile("vld1.8 {d0-d3}, [%0]!\n\tvld1.8 {d4-d7}, [%0]\n\t"
                     "vst1.8 {d0-d3}, [%1]!\n\tvst1.8 {d4-d7}, [%1]\n\t"
                     : "+r"(ss), "+r"(dd)
                     :
                     : "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "memory");
}
static void neon128_copy(void* d, const void* s, size_t n)
{
  /* 128 bytes of loads in flight before the stores: more outstanding reads on the non-cacheable side */
  const uint8_t* ss = s;
  uint8_t*       dd = d;
  for (size_t i = 0; i + 128 <= n; i += 128)
    __asm__ volatile("vld1.64 {d0-d3}, [%0:128]!\n\tvld1.64 {d4-d7}, [%0:128]!\n\t"
                     "vld1.64 {d16-d19}, [%0:128]!\n\tvld1.64 {d20-d23}, [%0:128]!\n\t"
                     "vst1.64 {d0-d3}, [%1:128]!\n\tvst1.64 {d4-d7}, [%1:128]!\n\t"
                     "vst1.64 {d16-d19}, [%1:128]!\n\tvst1.64 {d20-d23}, [%1:128]!\n\t"
                     : "+r"(ss), "+r"(dd)
                     :
                     : "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d16", "d17", "d18", "d19", "d20", "d21",
                       "d22", "d23", "memory");
}
static void ldm_copy(void* d, const void* s, size_t n)
{
  /* what the kernel's copy_from_user does: 32-byte ldm/stm */
  const uint32_t* ss = s;
  uint32_t*       dd = d;
  for (size_t i = 0; i + 32 <= n; i += 32, ss += 8, dd += 8)
    __asm__ volatile("ldm %0, {r4-r11}\n\tstm %1, {r4-r11}\n\t" : : "r"(ss), "r"(dd)
                     : "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11", "memory");
}
static uint32_t touch(const void* s, size_t n)
{
  const uint32_t* p = s;
  uint32_t a = 0;
  for (size_t i = 0; i < n / 4; i += 8)
    a += p[i];
  return a;
}
static void do_copy(const char* how, void* dst, void* src, size_t n, bool rx)
{
  if (!strcmp(how, "memcpy"))
    rx ? memcpy(dst, src, n) : memcpy(src, dst, n);
  else if (!strcmp(how, "neon"))
    rx ? neon_copy(dst, src, n) : neon_copy(src, dst, n);
  else if (!strcmp(how, "neon128"))
    rx ? neon128_copy(dst, src, n) : neon128_copy(src, dst, n);
  else if (!strcmp(how, "ldm"))
    rx ? ldm_copy(dst, src, n) : ldm_copy(src, dst, n);
  else if (!strcmp(how, "touch"))
    (void)touch(src, n);
  else if (!strncmp(how, "slow", 4))
    usleep(atoi(how + 4));
  else if (!strncmp(how, "spin", 4)) { /* burn CPU instead of sleeping, like a daemon that cannot keep up */
    double end = now(CLOCK_MONOTONIC) + atoi(how + 4) * 1e-6;
    while (now(CLOCK_MONOTONIC) < end)
      ;
  }
}

int main(int argc, char** argv)
{
  if (argc < 4) {
    fprintf(stderr, "usage: iiobench rx|tx SAMPLES SECS [none|memcpy|neon|touch] [kbufs]\n");
    return 2;
  }
  bool rx = !strcmp(argv[1], "rx");
  size_t ns = strtoul(argv[2], 0, 0);
  double secs = atof(argv[3]);
  const char* how = argc > 4 ? argv[4] : "none";
  int kb = argc > 5 ? atoi(argv[5]) : 4;
  void* h = dlopen("libiio.so.0", RTLD_NOW);
#define SYM(p, n) *(void**)&p = dlsym(h, n)
  SYM(p_local_ctx, "iio_create_local_context");
  SYM(p_find_dev, "iio_context_find_device");
  SYM(p_chn_count, "iio_device_get_channels_count");
  SYM(p_get_chn, "iio_device_get_channel");
  SYM(p_chn_is_output, "iio_channel_is_output");
  SYM(p_chn_id, "iio_channel_get_id");
  SYM(p_chn_enable, "iio_channel_enable");
  SYM(p_chn_disable, "iio_channel_disable");
  SYM(p_kbufs, "iio_device_set_kernel_buffers_count");
  SYM(p_create_buf, "iio_device_create_buffer");
  SYM(p_destroy_buf, "iio_buffer_destroy");
  SYM(p_buf_start, "iio_buffer_start");
  SYM(p_push, "iio_buffer_push");
  SYM(p_refill, "iio_buffer_refill");
  iioctx_t* ctx = p_local_ctx();
  iiodev_t* d = p_find_dev(ctx, rx ? "cf-ad9361-lpc" : "cf-ad9361-dds-core-lpc");
  for (unsigned i = 0; i < p_chn_count(d); i++) {
    iiochn_t* c = p_get_chn(d, i);
    const char* id = p_chn_id(c);
    if (p_chn_is_output(c) == !rx && (!strcmp(id, "voltage0") || !strcmp(id, "voltage1")))
      p_chn_enable(c);
    else
      p_chn_disable(c);
  }
  p_kbufs(d, kb);
  iiobuf_t* b = p_create_buf(d, ns, false);
  if (!b) {
    perror("create_buffer");
    return 1;
  }
  size_t n = ns * 4;
  uint8_t* cbuf = aligned_alloc(64, n);
  uint8_t* cbuf2 = aligned_alloc(64, n);
  memset(cbuf, 0, n);
  memset(cbuf2, 1, n);

  /* raw copy bandwidth */
  if (rx)
    p_refill(b); /* the local backend's buffer start is only valid after the first refill */
  void* dma = p_buf_start(b);
  const char* meth[] = {"memcpy", "neon", "neon128", "ldm"};
  for (int m = 0; m < 4; m++) {
    double t0 = now(CLOCK_MONOTONIC);
    int reps = 0;
    while (now(CLOCK_MONOTONIC) - t0 < 0.3) {
      do_copy(meth[m], cbuf, dma, n, true);
      reps++;
    }
    double t1 = now(CLOCK_MONOTONIC);
    double rd = reps * n / (t1 - t0) / 1e6;
    t0 = now(CLOCK_MONOTONIC);
    reps = 0;
    while (!rx && now(CLOCK_MONOTONIC) - t0 < 0.3) { /* RX blocks are mapped read-only */
      do_copy(meth[m], cbuf, dma, n, false);
      reps++;
    }
    t1 = now(CLOCK_MONOTONIC);
    double wr = reps * n / (t1 - t0 + 1e-9) / 1e6;
    t0 = now(CLOCK_MONOTONIC);
    reps = 0;
    while (now(CLOCK_MONOTONIC) - t0 < 0.3) {
      do_copy(meth[m], cbuf2, cbuf, n, true);
      reps++;
    }
    t1 = now(CLOCK_MONOTONIC);
    printf("%-6s dma->cached %7.1f MB/s  cached->dma %7.1f MB/s  cached->cached %7.1f MB/s\n", meth[m], rd, wr,
           reps * n / (t1 - t0) / 1e6);
  }
  if (!rx)
    memset(dma, 0, n);

  /* streaming */
  double t0 = now(CLOCK_MONOTONIC), c0 = now(CLOCK_THREAD_CPUTIME_ID), tw = 0;
  unsigned long blocks = 0, errs = 0;
  while (now(CLOCK_MONOTONIC) - t0 < secs) {
    double w = now(CLOCK_MONOTONIC);
    ssize_t r = rx ? p_refill(b) : p_push(b);
    tw += now(CLOCK_MONOTONIC) - w;
    if (r < 0) {
      errs++;
      if (errs < 3)
        fprintf(stderr, "%s: %zd\n", rx ? "refill" : "push", r);
      continue;
    }
    do_copy(how, cbuf, p_buf_start(b), n, rx);
    blocks++;
  }
  double el = now(CLOCK_MONOTONIC) - t0, cpu = now(CLOCK_THREAD_CPUTIME_ID) - c0;
  printf("%s %zu samples x%d kbufs, copy=%s: %.1f blocks/s %.2f MB/s, thread cpu %.1f%%, in refill/push %.1f%% wall, "
         "%lu errors\n",
         rx ? "RX" : "TX", ns, kb, how, blocks / el, blocks * n / el / 1e6, 100 * cpu / el, 100 * tw / el, errs);
  p_destroy_buf(b);
  return 0;
}
