// SPDX-License-Identifier: GPL-2.0-only
/* piiod_cap - capture from piiod's fast mode with the C client: rate, loss and overflow report, optional raw file.
 *   piiod_cap HOST SECS SAMPLES "OPTS" [out.bin]       e.g.  piiod_cap pluto.local 5 262144 "udp workers=2"
 * Build (Windows): gcc -O2 piiod_cap.c -o piiod_cap.exe -lws2_32     (Linux: gcc -O2 piiod_cap.c -o piiod_cap)
 */
#define PIIOD_FAST_IMPL
#include "piiod_fast.h"
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
static double now(void) { struct timespec t; timespec_get(&t, TIME_UTC); return t.tv_sec + t.tv_nsec * 1e-9; }
int main(int argc, char** argv)
{
  if (argc < 5) { fprintf(stderr, "usage: piiod_cap HOST SECS SAMPLES OPTS [out.bin]\n"); return 2; }
  piiod_stream s;
  int r = piiod_open(&s, argv[1], 30433, "iio:device2", "00000003", (unsigned)atoi(argv[3]), argv[4]);
  if (r) { fprintf(stderr, "open: %d\n", r); return 1; }
  FILE* f = argc > 5 ? fopen(argv[5], "wb") : NULL;
  static uint8_t buf[1 << 20];
  double t0 = now(), secs = atof(argv[2]);
  while (now() - t0 < secs) {
    piiod_ssize n = piiod_read(&s, buf, sizeof buf);
    if (n < 0) { fprintf(stderr, "read failed\n"); break; }
    if (f) fwrite(buf, 1, (size_t)n, f);
  }
  double el = now() - t0;
  printf("%.1f MB in %.2f s = %.2f MB/s, lost %llu B, late datagrams %llu, xrun records %llu, dma timeouts %llu\n",
         s.bytes / 1e6, el, s.bytes / el / 1e6, (unsigned long long)s.lost_bytes, (unsigned long long)s.late_datagrams,
         (unsigned long long)s.xruns, (unsigned long long)s.dma_timeouts);
  if (f) fclose(f);
  piiod_close(&s);
  return 0;
}
