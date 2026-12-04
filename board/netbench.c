// SPDX-License-Identifier: GPL-2.0-only
/* netbench - CPU cost of moving bytes through the PlutoSky's network stack, without IIO.
 *
 *   netbench send tcp|udp|udpgso|tcpzc PORT MBPS SECS [chunk_bytes] [cpu]
 *     (listens: TCP waits for the host to connect, UDP for a hello datagram whose source it then sends to)
 *   netbench recv tcp|udp|udpgro PORT SECS [cpu]
 *
 * send: paced at MBPS (0 = as fast as possible) from a cached buffer, chunk_bytes per syscall (UDP: datagram
 * payload; udpgso: one 64 KiB send split into 1472-byte segments by UDP_SEGMENT). tcpzc = TCP + MSG_ZEROCOPY.
 * recv: counts what arrives. Both print MB/s, this thread's CPU, per-core busy/softirq and eth0 IRQs/s.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <linux/errqueue.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <netinet/udp.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#ifndef UDP_SEGMENT
#define UDP_SEGMENT 103
#endif
#ifndef UDP_GRO
#define UDP_GRO 104
#endif
#ifndef SO_ZEROCOPY
#define SO_ZEROCOPY 60
#endif
#ifndef MSG_ZEROCOPY
#define MSG_ZEROCOPY 0x4000000
#endif

static double now(clockid_t c)
{
  struct timespec t;
  clock_gettime(c, &t);
  return t.tv_sec + t.tv_nsec * 1e-9;
}
struct snap {
  unsigned long long cpu[2][8];
  unsigned long long eth;
};
static void take(struct snap* s)
{
  FILE* f = fopen("/proc/stat", "r");
  char l[256];
  while (fgets(l, sizeof l, f)) {
    int c;
    unsigned long long v[8];
    if (sscanf(l, "cpu%d %llu %llu %llu %llu %llu %llu %llu %llu", &c, v, v + 1, v + 2, v + 3, v + 4, v + 5, v + 6,
               v + 7) == 9 &&
        c >= 0 && c < 2)
      memcpy(s->cpu[c], v, sizeof v);
  }
  fclose(f);
  f = fopen("/proc/interrupts", "r");
  s->eth = 0;
  while (fgets(l, sizeof l, f))
    if (strstr(l, "eth0")) {
      unsigned long long a, b;
      sscanf(strchr(l, ':') + 1, "%llu %llu", &a, &b);
      s->eth = a + b;
    }
  fclose(f);
}
static void report(const char* what, struct snap* a, struct snap* b, double el, double cpu, double bytes)
{
  printf("%-8s %7.2f MB/s  thread %5.1f%%", what, bytes / el / 1e6, 100 * cpu / el);
  for (int c = 0; c < 2; c++) {
    unsigned long long d[8], t = 0;
    for (int i = 0; i < 8; i++)
      t += d[i] = b->cpu[c][i] - a->cpu[c][i];
    printf("  cpu%d busy %5.1f%% (u%4.1f s%4.1f si%4.1f)", c, 100.0 * (t - d[3]) / t, 100.0 * d[0] / t,
           100.0 * d[2] / t, 100.0 * d[6] / t);
  }
  printf("  eth %.0f irq/s\n", (b->eth - a->eth) / el);
}
static void pin(int cpu)
{
  if (cpu < 0)
    return;
  cpu_set_t s;
  CPU_ZERO(&s);
  CPU_SET(cpu, &s);
  sched_setaffinity(0, sizeof s, &s);
}
static void reap_zc(int fd)
{
  char ctl[128];
  struct msghdr m = {.msg_control = ctl, .msg_controllen = sizeof ctl};
  while (recvmsg(fd, &m, MSG_ERRQUEUE | MSG_DONTWAIT) >= 0)
    m.msg_controllen = sizeof ctl;
}

int main(int argc, char** argv)
{
  if (argc < 5)
    return fprintf(stderr, "see source\n"), 2;
  int send_ = !strcmp(argv[1], "send");
  const char* kind = argv[2];
  int tcp = !strncmp(kind, "tcp", 3);
  int sock = socket(AF_INET, tcp ? SOCK_STREAM : SOCK_DGRAM, 0), one = 1, big = 8 << 20;
  setsockopt(sock, SOL_SOCKET, SO_SNDBUF, &big, sizeof big);
  setsockopt(sock, SOL_SOCKET, SO_RCVBUF, &big, sizeof big);
  static char buf[1 << 20] __attribute__((aligned(4096)));
  memset(buf, 0x5a, sizeof buf);
  struct snap s0, s1;
  if (send_) {
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(atoi(argv[3]))};
    double mbps = atof(argv[4]), secs = atof(argv[5]);
    size_t chunk = argc > 6 ? strtoul(argv[6], 0, 0) : (tcp ? 65536 : 1472);
    pin(argc > 7 ? atoi(argv[7]) : -1);
    setsockopt(sock, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(sock, (void*)&a, sizeof a))
      return perror("bind"), 1;
    if (tcp) {
      listen(sock, 1);
      int c = accept(sock, 0, 0);
      close(sock);
      sock = c;
      setsockopt(sock, SOL_SOCKET, SO_SNDBUF, &big, sizeof big);
    } else {
      struct sockaddr_in peer;
      socklen_t pl = sizeof peer;
      recvfrom(sock, buf, sizeof buf, 0, (void*)&peer, &pl);
      connect(sock, (void*)&peer, pl);
    }
    int flags = MSG_NOSIGNAL;
    if (!strcmp(kind, "tcpzc")) {
      if (setsockopt(sock, SOL_SOCKET, SO_ZEROCOPY, &one, sizeof one))
        perror("SO_ZEROCOPY");
      flags |= MSG_ZEROCOPY;
    }
    if (!strcmp(kind, "udpgso")) {
      int seg = 1472;
      if (setsockopt(sock, IPPROTO_UDP, UDP_SEGMENT, &seg, sizeof seg))
        perror("UDP_SEGMENT");
      if (chunk < 2000)
        chunk = 64 * 1472 > 65000 ? 44 * 1472 : 64 * 1472;
    }
    take(&s0);
    double t0 = now(CLOCK_MONOTONIC), c0 = now(CLOCK_THREAD_CPUTIME_ID), sent = 0;
    unsigned long errs = 0;
    size_t off = 0;
    while (now(CLOCK_MONOTONIC) - t0 < secs) {
      if (mbps > 0) {
        double due = t0 + sent / (mbps * 1e6);
        double w = due - now(CLOCK_MONOTONIC);
        if (w > 0.0002) {
          struct timespec ts = {0, (long)(w * 1e9)};
          nanosleep(&ts, 0);
        }
      }
      ssize_t r = send(sock, buf + off, chunk, flags);
      if (r < 0) {
        if (errno == ENOBUFS || errno == EAGAIN || errno == ECONNREFUSED) {
          errs++;
          continue;
        }
        perror("send");
        break;
      }
      sent += r;
      off = (off + chunk) % (sizeof buf - chunk);
      if (flags & MSG_ZEROCOPY)
        reap_zc(sock);
    }
    double el = now(CLOCK_MONOTONIC) - t0, cpu = now(CLOCK_THREAD_CPUTIME_ID) - c0;
    take(&s1);
    char w[32];
    snprintf(w, sizeof w, "%s/%zu", kind, chunk);
    report(w, &s0, &s1, el, cpu, sent);
    if (errs)
      printf("  (%lu send errors)\n", errs);
  } else {
    double secs = atof(argv[4]);
    pin(argc > 5 ? atoi(argv[5]) : -1);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(atoi(argv[3]))};
    setsockopt(sock, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(sock, (void*)&a, sizeof a))
      return perror("bind"), 1;
    if (!strcmp(kind, "udpgro") && setsockopt(sock, IPPROTO_UDP, UDP_GRO, &one, sizeof one))
      perror("UDP_GRO");
    int fd = sock;
    if (tcp) {
      listen(sock, 1);
      fd = accept(sock, 0, 0);
      setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &big, sizeof big);
    }
    double got = 0;
    struct timeval tv = {1, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    ssize_t r = recv(fd, buf, sizeof buf, 0); /* wait for the first data, then time from there */
    take(&s0);
    double t0 = now(CLOCK_MONOTONIC), c0 = now(CLOCK_THREAD_CPUTIME_ID);
    unsigned long pkts = 0;
    while (now(CLOCK_MONOTONIC) - t0 < secs) {
      r = recv(fd, buf, sizeof buf, 0);
      if (r <= 0) {
        if (r < 0 && errno == EAGAIN)
          continue;
        break;
      }
      got += r;
      pkts++;
    }
    double el = now(CLOCK_MONOTONIC) - t0, cpu = now(CLOCK_THREAD_CPUTIME_ID) - c0;
    take(&s1);
    report(kind, &s0, &s1, el, cpu, got);
    printf("  %lu recv calls, %.0f bytes/call\n", pkts, got / (pkts ? pkts : 1));
  }
  return 0;
}
