// SPDX-License-Identifier: GPL-2.0-only OR AGPL-3.0-or-later
/* piiod_fast.h - single-header client for piiod's fast streaming mode (see piiod/src/fast.rs for the protocol).
 *
 *   #define PIIOD_FAST_IMPL in one .c file before including it.  Linux, macOS and Windows (link ws2_32).
 *
 *   piiod_stream s;
 *   piiod_open(&s, "pluto.local", 30433, "iio:device2", "00000003", 262144, "udp workers=2");  // RX over UDP
 *   for (;;) { piiod_ssize n = piiod_read(&s, buf, len); ... s.lost_bytes, s.xruns ... }
 *   piiod_open(&s, host, 30433, "iio:device3", "00000003", 65536, "");   // TX: then piiod_write(&s, buf, len)
 *   piiod_close(&s);
 *
 * RX over UDP: datagrams are placed by their stream offset, so a reordered datagram lands where it belongs and a
 * lost one leaves zeros (counted in lost_bytes): the returned stream always keeps sample timing. A hole is given up
 * on once newer data is a whole reassembly window (PIIOD_REORDER) ahead. RX over TCP and TX are plain streams.
 * xruns counts status records flagged with ADC overflow / DAC underflow (samples lost or zeros played on the board).
 */
#ifndef PIIOD_FAST_H
#define PIIOD_FAST_H
#include <stddef.h>
#include <stdint.h>
#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
typedef SOCKET    piiod_sock;
typedef long long piiod_ssize;
#else
#include <sys/types.h>
typedef int     piiod_sock;
typedef ssize_t piiod_ssize;
#endif

#define PIIOD_MAGIC 0x31514950u /* "PIQ1" little endian */
#define PIIOD_FLAG_XRUN 1u
#define PIIOD_FLAG_STATUS 2u
#define PIIOD_FLAG_DMA_TIMEOUT 4u
#ifndef PIIOD_REORDER
#define PIIOD_REORDER (8u << 20) /* UDP reassembly window, bytes */
#endif

typedef struct {
  piiod_sock ctl, udp;
  int        is_udp;
  size_t     sample_size, block_bytes;
  /* UDP reassembly */
  uint8_t *ring, *have; /* data, and one fill flag per byte */
  uint64_t base;        /* stream offset of ring[rpos], the next byte to hand out; UINT64_MAX before the first datagram */
  uint64_t high;        /* end of the newest datagram seen */
  size_t   rpos;
  uint64_t datagrams;
  /* TCP RX: data bytes left in the current record */
  uint64_t tcp_left;
  /* counters */
  uint64_t bytes, lost_bytes, late_datagrams, xruns, dma_timeouts;
} piiod_stream;

int         piiod_open(piiod_stream* s, const char* host, int port, const char* dev, const char* mask_hex,
                       unsigned samples, const char* opts /* "udp", "workers=2", "blocks=8", "status_ms=100" */);
piiod_ssize piiod_read(piiod_stream* s, void* buf, size_t len);
piiod_ssize piiod_write(piiod_stream* s, const void* buf, size_t len);
void        piiod_close(piiod_stream* s);

#ifdef PIIOD_FAST_IMPL
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#define PIIOD_CLOSE closesocket
#ifndef SIO_UDP_CONNRESET
#define SIO_UDP_CONNRESET _WSAIOW(IOC_VENDOR, 12)
#endif
#else
#include <arpa/inet.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>
#define PIIOD_CLOSE close
#endif

#define PIIOD_HDR 16u

static int piiod_recv_all(piiod_sock fd, void* b, size_t n)
{
  size_t got = 0;
  while (got < n) {
    int r = recv(fd, (char*)b + got, (int)(n - got), 0);
    if (r <= 0)
      return -1;
    got += (size_t)r;
  }
  return 0;
}
static uint32_t piiod_le32(const uint8_t* p) { return p[0] | p[1] << 8 | p[2] << 16 | (uint32_t)p[3] << 24; }
static uint64_t piiod_le64(const uint8_t* p) { return piiod_le32(p) | (uint64_t)piiod_le32(p + 4) << 32; }

static void piiod_count(piiod_stream* s, uint32_t f)
{
  if (f & PIIOD_FLAG_XRUN)
    s->xruns++;
  if (f & PIIOD_FLAG_DMA_TIMEOUT)
    s->dma_timeouts++;
}

/* status records on the control connection (UDP RX and TX), without blocking. Returns -1 on EOF/error. */
static int piiod_poll_status(piiod_stream* s)
{
  for (;;) {
#ifdef _WIN32
    u_long avail = 0;
    ioctlsocket(s->ctl, FIONREAD, &avail);
    if (avail < 16)
      return 0;
#else
    struct pollfd p = {s->ctl, POLLIN, 0};
    int           r = poll(&p, 1, 0);
    if (r <= 0)
      return 0;
    if ((p.revents & (POLLHUP | POLLERR)) && !(p.revents & POLLIN))
      return -1;
    if (!(p.revents & POLLIN))
      return 0;
#endif
    uint8_t h[16];
    if (piiod_recv_all(s->ctl, h, 16))
      return -1;
    piiod_count(s, piiod_le32(h + 4));
  }
}

int piiod_open(piiod_stream* s, const char* host, int port, const char* dev, const char* mask_hex, unsigned samples,
               const char* opts)
{
  memset(s, 0, sizeof *s);
  s->ctl = s->udp = (piiod_sock)-1;
#ifdef _WIN32
  WSADATA w;
  WSAStartup(MAKEWORD(2, 2), &w);
#endif
  struct addrinfo hints = {0}, *ai;
  char            pstr[16];
  hints.ai_family   = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  snprintf(pstr, sizeof pstr, "%d", port);
  if (getaddrinfo(host, pstr, &hints, &ai))
    return -1;
  s->ctl  = socket(AF_INET, SOCK_STREAM, 0);
  int one = 1, big = 8 << 20;
  setsockopt(s->ctl, IPPROTO_TCP, TCP_NODELAY, (const char*)&one, sizeof one);
  setsockopt(s->ctl, SOL_SOCKET, SO_RCVBUF, (const char*)&big, sizeof big);
  setsockopt(s->ctl, SOL_SOCKET, SO_SNDBUF, (const char*)&big, sizeof big);
  if (connect(s->ctl, ai->ai_addr, (int)ai->ai_addrlen)) {
    freeaddrinfo(ai);
    return -1;
  }
  const char* o = opts ? opts : "";
  char        line[512], extra[64] = "", rest[256] = "";
  /* options other than "udp" are passed through */
  for (const char* p = o; *p;) {
    while (*p == ' ')
      p++;
    const char* e = p;
    while (*e && *e != ' ')
      e++;
    if (e - p == 3 && !strncmp(p, "udp", 3))
      s->is_udp = 1;
    else if (e > p && strlen(rest) + (size_t)(e - p) + 2 < sizeof rest) {
      strncat(rest, p, (size_t)(e - p));
      strcat(rest, " ");
    }
    p = e;
  }
  if (s->is_udp) {
    /* our UDP port; punch one datagram to the server's fast port so a stateful firewall lets the stream in */
    s->udp = socket(AF_INET, SOCK_DGRAM, 0);
    int rb = 64 << 20;
    setsockopt(s->udp, SOL_SOCKET, SO_RCVBUF, (const char*)&rb, sizeof rb);
#ifdef _WIN32
    BOOL  off = FALSE;
    DWORD ret;
    WSAIoctl(s->udp, SIO_UDP_CONNRESET, &off, sizeof off, NULL, 0, &ret, NULL, NULL); /* ignore ICMP unreachable */
#endif
    struct sockaddr_in me = {0};
    me.sin_family         = AF_INET;
    bind(s->udp, (struct sockaddr*)&me, sizeof me);
    socklen_t ml = sizeof me;
    getsockname(s->udp, (struct sockaddr*)&me, &ml);
    sendto(s->udp, "punch", 5, 0, ai->ai_addr, (int)ai->ai_addrlen);
    snprintf(extra, sizeof extra, "udp=%u", ntohs(me.sin_port));
  }
  freeaddrinfo(ai);
  int n = snprintf(line, sizeof line, "STREAM %s %s %u %s %s\n", dev, mask_hex, samples, extra, rest);
  if (send(s->ctl, line, n, 0) != n)
    return -1;
  char   r[32];
  size_t k = 0;
  while (k < sizeof r - 1 && recv(s->ctl, r + k, 1, 0) == 1 && r[k] != '\n')
    k++;
  r[k]    = 0;
  long ss = strtol(r, NULL, 10);
  if (ss <= 0)
    return (int)(ss ? ss : -1);
  s->sample_size = (size_t)ss;
  s->block_bytes = (size_t)ss * samples;
  if (s->is_udp) {
    s->ring = calloc(1, PIIOD_REORDER);
    s->have = calloc(1, PIIOD_REORDER);
    s->base = UINT64_MAX;
    if (!s->ring || !s->have)
      return -1;
  }
  return 0;
}

/* RX over UDP: contiguous filled bytes at the front are handed out; a hole is given up on (zeros, counted in
 * lost_bytes) once newer data is a whole window ahead. */
static piiod_ssize piiod_read_udp(piiod_stream* s, uint8_t* out, size_t len)
{
  uint8_t      d[2048];
  const size_t R = PIIOD_REORDER, slack = 256u << 10;
  for (;;) {
    if (s->base != UINT64_MAX) {
      size_t ready = 0;
      while (ready < len) {
        size_t i = (s->rpos + ready) % R, n = len - ready;
        if (n > R - i)
          n = R - i;
        if (!s->have[i]) {
          if (s->high + slack <= s->base + ready + R)
            break; /* still waiting for this byte */
          const uint8_t* f    = memchr(s->have + i, 1, n);
          size_t         hole = f ? (size_t)(f - (s->have + i)) : n;
          memset(out + ready, 0, hole);
          s->lost_bytes += hole;
          ready += hole;
          continue;
        }
        const uint8_t* z   = memchr(s->have + i, 0, n);
        size_t         run = z ? (size_t)(z - (s->have + i)) : n;
        memcpy(out + ready, s->ring + i, run);
        memset(s->have + i, 0, run);
        ready += run;
      }
      if (ready) {
        s->rpos = (s->rpos + ready) % R;
        s->base += ready;
        s->bytes += ready;
        return (piiod_ssize)ready;
      }
    }
#ifndef _WIN32
    struct pollfd pf[2] = {{s->udp, POLLIN, 0}, {s->ctl, POLLIN, 0}};
    int           pr    = poll(pf, 2, 1000);
    if (pr < 0)
      return -1;
    if (pr == 0)
      continue;
    if (pf[1].revents & (POLLIN | POLLHUP | POLLERR)) {
      if (piiod_poll_status(s) < 0)
        return -1;
    }
    if (!(pf[0].revents & POLLIN))
      continue;
#endif
    int n = recv(s->udp, (char*)d, sizeof d, 0);
    if (n < (int)PIIOD_HDR) {
#ifdef _WIN32
      if (n < 0 && WSAGetLastError() == WSAECONNRESET)
        continue;
#endif
      if (n < 0)
        return -1;
      continue;
    }
    if (piiod_le32(d) != PIIOD_MAGIC)
      continue;
    uint64_t off = piiod_le64(d + 8);
    size_t   dl  = (size_t)n - PIIOD_HDR;
    if (s->base == UINT64_MAX) { /* the stream starts with the first datagram seen */
      s->base = off;
      s->rpos = 0;
    }
    if (off < s->base) {
      s->late_datagrams++;
      continue;
    }
    if (off + dl > s->high)
      s->high = off + dl;
    if (off + dl > s->base + R) /* beyond the window: lost; the window gets forced forward */
      continue;
    size_t pos = (s->rpos + (size_t)(off - s->base)) % R, first = dl;
    if (first > R - pos)
      first = R - pos;
    memcpy(s->ring + pos, d + PIIOD_HDR, first);
    memset(s->have + pos, 1, first);
    if (first < dl) {
      memcpy(s->ring, d + PIIOD_HDR + first, dl - first);
      memset(s->have, 1, dl - first);
    }
    if ((++s->datagrams & 1023) == 0)
      piiod_poll_status(s);
  }
}

piiod_ssize piiod_read(piiod_stream* s, void* buf, size_t len)
{
  if (s->is_udp)
    return piiod_read_udp(s, buf, len);
  /* TCP: records of [16-byte header][one whole block]; status records carry no data */
  while (s->tcp_left == 0) {
    uint8_t h[16];
    if (piiod_recv_all(s->ctl, h, 16))
      return -1;
    uint32_t f = piiod_le32(h + 4);
    piiod_count(s, f);
    if (!(f & PIIOD_FLAG_STATUS))
      s->tcp_left = s->block_bytes;
  }
  if (len > s->tcp_left)
    len = (size_t)s->tcp_left;
  int r = recv(s->ctl, buf, (int)(len > (1u << 30) ? (1u << 30) : len), 0);
  if (r <= 0)
    return -1;
  s->tcp_left -= (uint64_t)r;
  s->bytes += (uint64_t)r;
  return r;
}

piiod_ssize piiod_write(piiod_stream* s, const void* buf, size_t len)
{
  piiod_poll_status(s);
  size_t put = 0;
  while (put < len) {
    int r = send(s->ctl, (const char*)buf + put, (int)(len - put), 0);
    if (r <= 0)
      return -1;
    put += (size_t)r;
  }
  s->bytes += len;
  return (piiod_ssize)len;
}

void piiod_close(piiod_stream* s)
{
  if (s->udp != (piiod_sock)-1)
    PIIOD_CLOSE(s->udp);
  if (s->ctl != (piiod_sock)-1)
    PIIOD_CLOSE(s->ctl);
  free(s->ring);
  free(s->have);
  s->ring = s->have = NULL;
}
#endif /* PIIOD_FAST_IMPL */
#endif /* PIIOD_FAST_H */
