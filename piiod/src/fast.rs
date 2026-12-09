// SPDX-License-Identifier: GPL-2.0-only
//! Fast streaming mode (TCP port 30433 by default): no request per buffer, any IIO buffer device, either direction.
//!
//! The client opens a TCP connection and sends one line:
//!     STREAM <dev> <mask> <samples> [blocks=N] [udp=PORT] [status_ms=MS]\n
//! <dev>/<mask>/<samples> mean what they mean in OPEN (mask: libiio channel numbers, hex, most significant word
//! first). The reply is "<sample_size>\n" (or "-errno\n"), then:
//!
//! RX device, TCP (default): the connection carries back-to-back records, each a 16-byte header then the block:
//!     u32 magic 'PIQ1' | u32 flags | u64 offset      (little endian; offset in bytes since start; flags see below)
//!     the next header's offset tells the length; a header with FLAG_STATUS carries no data (len 0).
//! RX device, UDP (udp=PORT): datagrams to the client's address, port PORT, sent with UDP GSO. Each datagram is the
//!     same 16-byte header followed by up to 1456 bytes; offset = byte offset of its payload in the stream, so the
//!     client can detect loss and reorder. The TCP connection carries only status records and keeps the stream up.
//! TX device: the client writes raw samples on the connection; they are put into DMA blocks in order (back-pressure
//!     is TCP's). Every status_ms (default 100) the server writes a status record (header with FLAG_STATUS,
//!     offset = bytes handed to the DMA so far).
//!
//! flags: bit0 FLAG_OVERFLOW / FLAG_UNDERFLOW: the ADC overflowed / DAC underflowed (the AXI core's sticky status
//! bit, read and cleared every status period; also reported in the next data header) - samples were lost or
//! zeros were played. bit1 FLAG_STATUS. bit2 FLAG_DMA_TIMEOUT: no block completed for a whole second.
//! Closing the TCP connection stops the stream.
use crate::blockbuf::BlockBuf;
use crate::compat::write_all_v;
use crate::ctl::Hub;
use crate::libiio::{ChanInfo, Iio, sample_size, test_bit};
use std::ffi::c_void;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAGIC: u32 = u32::from_le_bytes(*b"PIQ1");
pub const FLAG_XRUN: u32 = 1;
pub const FLAG_STATUS: u32 = 2;
pub const FLAG_DMA_TIMEOUT: u32 = 4;
const UDP_PAYLOAD: usize = 1472; // 1500 - IP - UDP
const HDR: usize = 16;
const UDP_DATA: usize = UDP_PAYLOAD - HDR; // 1456, a multiple of 8
const GSO_SEGS: usize = 44; // 44 * 1472 = 64768 <= 65507

fn hdr(flags: u32, off: u64) -> [u8; HDR] {
    let mut h = [0u8; HDR];
    h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&flags.to_le_bytes());
    h[8..16].copy_from_slice(&off.to_le_bytes());
    h
}

/// The ADI AXI ADC/DAC cores' sticky status register: 0x88, ADC bit 2 = overflow, DAC bit 0 = underflow,
/// write 1 to clear. Read through the device's debugfs direct_reg_access (no-op for other devices).
struct Xrun {
    path: Option<String>,
    bit: u32,
}
impl Xrun {
    fn new(devid: &str, name: &str, output: bool) -> Xrun {
        let p = format!("/sys/kernel/debug/iio/{devid}/direct_reg_access");
        let adi = name.starts_with("cf-") || name.starts_with("axi-");
        Xrun { path: (adi && std::path::Path::new(&p).exists()).then_some(p), bit: if output { 1 } else { 4 } }
    }
    /// read-and-clear; true if the flag was set
    fn take(&self) -> bool {
        let Some(p) = &self.path else { return false };
        if std::fs::write(p, "0x80000088").is_err() {
            return false;
        }
        let v = std::fs::read_to_string(p).ok().and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok());
        match v {
            Some(v) if v & self.bit != 0 => {
                let _ = std::fs::write(p, format!("0x80000088 0x{:x}", self.bit));
                true
            }
            _ => false,
        }
    }
}

pub fn session(hub: &'static Hub, id: u64, mut sock: TcpStream) {
    let _ = sock.set_nodelay(true);
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while sock.read(&mut b).map(|n| n == 1).unwrap_or(false) {
        if b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() > 512 {
            return;
        }
    }
    let line = String::from_utf8_lossy(&line).trim().to_string();
    let r = match hub.iio() {
        Some(iio) => start(hub, iio, id, &mut sock, &line),
        None => Err(io::Error::from_raw_os_error(libc::EBUSY)), // quiesced
    };
    if let Err(e) = r {
        let v = -(e.raw_os_error().unwrap_or(libc::EIO) as i64);
        let _ = write_all_v(sock.as_raw_fd(), &[format!("{v}\n").as_bytes()]);
    }
}

fn start(hub: &'static Hub, iio: Arc<Iio>, id: u64, sock: &mut TcpStream, line: &str) -> io::Result<()> {
    let einval = || io::Error::from_raw_os_error(libc::EINVAL);
    let t: Vec<&str> = line.split_whitespace().collect();
    if t.len() < 4 || t[0] != "STREAM" {
        return Err(einval());
    }
    let d = iio.find_dev(t[1]);
    if d.is_null() {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    let samples: usize = t[3].parse().map_err(|_| einval())?;
    let mut blocks = 0u32;
    let mut udp: Option<u16> = None;
    let mut status_ms = 100u64;
    let mut workers = 1usize;
    for kv in &t[4..] {
        match kv.split_once('=') {
            Some(("blocks", v)) => blocks = v.parse().map_err(|_| einval())?,
            Some(("udp", v)) => udp = Some(v.parse().map_err(|_| einval())?),
            Some(("status_ms", v)) => status_ms = v.parse().map_err(|_| einval())?,
            Some(("workers", v)) => workers = v.parse::<usize>().map_err(|_| einval())?.clamp(1, 4),
            _ => return Err(einval()),
        }
    }
    let chans: Vec<ChanInfo> = iio.channels(d);
    let words = chans.len().div_ceil(32);
    let mask_s = t[2];
    if mask_s.len() != words * 8 {
        return Err(einval());
    }
    let mut m = vec![0u32; words];
    for i in 0..words {
        m[words - 1 - i] = u32::from_str_radix(&mask_s[i * 8..i * 8 + 8], 16).map_err(|_| einval())?;
    }
    let ss = sample_size(&chans, &m);
    let scan: Vec<&ChanInfo> = chans.iter().filter(|c| c.index >= 0).collect();
    if ss == 0 || samples == 0 {
        return Err(einval());
    }
    let output = scan.iter().any(|c| c.output && test_bit(&m, c.number));
    if blocks == 0 {
        blocks = crate::default_blocks(samples * ss);
    }
    let devid = iio.dev_id(d);
    let lease = hub.lease(sock.as_raw_fd())?;
    {
        let mut busy = hub.shared.busy.lock().unwrap();
        if busy.contains_key(&devid) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        busy.insert(devid.clone(), id);
    }
    struct Release<'a>(&'a crate::compat::Shared, String);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.busy.lock().unwrap().remove(&self.1);
        }
    }
    let _rel = Release(&hub.shared, devid.clone());
    let en: Vec<(String, bool)> = scan
        .iter()
        .map(|c| (format!("{}_{}_en", if c.output { "out" } else { "in" }, c.id), test_bit(&m, c.number)))
        .collect();
    let xrun = Xrun::new(&devid, &iio.dev_name(d), output);
    drop(iio); // the stream below may run for hours; quiesce must be able to destroy the context
    let status = Duration::from_millis(status_ms.max(10));
    if output {
        // TX: don't pre-queue zero blocks; the DMA starts with the client's first block
        let mut buf = BlockBuf::open_tx_empty(&devid, &en, samples, ss, blocks)?;
        buf.epoch = lease.epoch;
        crate::tx_thread_rt();
        write_all_v(sock.as_raw_fd(), &[format!("{ss}\n").as_bytes()])?;
        tx_loop(&mut buf, sock, &xrun, status, ss)
    } else {
        let mut buf = BlockBuf::open(&devid, &en, samples, ss, blocks, false, false)?;
        buf.epoch = lease.epoch;
        let _ = xrun.take(); // stale flag from before the stream
        write_all_v(sock.as_raw_fd(), &[format!("{ss}\n").as_bytes()])?;
        match udp {
            None => rx_tcp(&buf, sock, &xrun, status),
            Some(p) => {
                let peer = sock.peer_addr()?;
                rx_udp(&buf, sock, SocketAddr::new(peer.ip(), p), &xrun, status, workers)
            }
        }
    }
}

fn rx_tcp(buf: &BlockBuf, sock: &mut TcpStream, xrun: &Xrun, status: Duration) -> io::Result<()> {
    let fd = sock.as_raw_fd();
    let mut off = 0u64;
    let mut next_status = Instant::now() + status;
    let mut flags = 0u32;
    loop {
        let b = match buf.dequeue(1000, Some(fd)) {
            Ok(b) => b,
            Err(e) if e.raw_os_error() == Some(libc::ETIMEDOUT) => {
                write_all_v(fd, &[&hdr(FLAG_STATUS | FLAG_DMA_TIMEOUT, off)])?;
                continue;
            }
            Err(e) => return Err(e),
        };
        if Instant::now() >= next_status {
            next_status += status;
            if xrun.take() {
                flags |= FLAG_XRUN;
            }
        }
        let len = b.bytes_used as usize;
        let r = write_all_v(fd, &[&hdr(flags, off), buf.slice(b.id, len)]);
        buf.enqueue(b.id, 0, false)?;
        r?;
        flags = 0;
        off += len as u64;
    }
}

/// One block out as UDP GSO sends: up to GSO_SEGS segments of [16-byte header | 1456 bytes] per sendmsg.
fn send_block_udp(ufd: i32, data: &[u8], off: u64, flags: u32) -> io::Result<()> {
    let mut hdrs = [[0u8; HDR]; GSO_SEGS];
    let mut iov = [libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }; 2 * GSO_SEGS];
    let len = data.len();
    let mut pos = 0;
    while pos < len {
        let mut n = 0;
        let mut iov_n = 0;
        while n < GSO_SEGS && pos < len {
            let k = UDP_DATA.min(len - pos);
            hdrs[n] = hdr(flags, off + pos as u64);
            iov[iov_n] = libc::iovec { iov_base: hdrs[n].as_ptr() as *mut c_void, iov_len: HDR };
            iov[iov_n + 1] = libc::iovec { iov_base: data[pos..].as_ptr() as *mut c_void, iov_len: k };
            iov_n += 2;
            pos += k;
            n += 1;
            if k < UDP_DATA {
                break; // a short segment may only be the last one of a GSO send
            }
        }
        let mh = libc::msghdr {
            msg_name: std::ptr::null_mut(), msg_namelen: 0, msg_iov: iov.as_mut_ptr(), msg_iovlen: iov_n as _,
            msg_control: std::ptr::null_mut(), msg_controllen: 0, msg_flags: 0,
        };
        loop {
            if unsafe { libc::sendmsg(ufd, &mh, 0) } >= 0 {
                break;
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                // receiver port not open (yet) / device queue full: dropped, like any lost datagram
                Some(libc::ECONNREFUSED) | Some(libc::ENOBUFS) => break,
                _ => return Err(e),
            }
        }
    }
    Ok(())
}

fn udp_sender(to: SocketAddr) -> io::Result<std::net::UdpSocket> {
    // Send from the fast port itself (shared by all UDP streams, each socket connected to its own client): a client
    // behind a stateful firewall first sends one datagram to that port, which lets these through.
    let u = udp_from(crate::FAST_PORT.load(std::sync::atomic::Ordering::Relaxed), to)?;
    let ufd = u.as_raw_fd();
    unsafe {
        let seg: libc::c_int = UDP_PAYLOAD as libc::c_int;
        libc::setsockopt(ufd, libc::SOL_UDP, 103 /* UDP_SEGMENT */, &seg as *const _ as *const c_void, 4);
        let sz: libc::c_int = 4 << 20;
        libc::setsockopt(ufd, libc::SOL_SOCKET, libc::SO_SNDBUF, &sz as *const _ as *const c_void, 4);
    }
    Ok(u)
}

/// Shared work queue for multi-worker UDP RX: whichever core finishes a block first grabs the next one,
/// naturally load-balancing around uneven IRQ/softirq load on cpu0 and bounding out-of-order skew to ~1 block.
struct WorkQueue<T> {
    state: std::sync::Mutex<(std::collections::VecDeque<T>, bool)>,
    cv: std::sync::Condvar,
}
impl<T> WorkQueue<T> {
    fn new() -> Self {
        Self { state: std::sync::Mutex::new((std::collections::VecDeque::new(), false)), cv: std::sync::Condvar::new() }
    }
    fn push(&self, item: T) {
        let mut g = self.state.lock().unwrap();
        g.0.push_back(item);
        self.cv.notify_one();
    }
    fn pop(&self) -> Option<T> {
        let mut g = self.state.lock().unwrap();
        loop {
            if let Some(v) = g.0.pop_front() {
                return Some(v);
            }
            if g.1 {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }
    fn close(&self) {
        let mut g = self.state.lock().unwrap();
        g.1 = true;
        self.cv.notify_all();
    }
}

/// RX over UDP. With workers > 1 the sends (the expensive part: reading the uncached DMA block and the UDP/IP
/// stack) are spread over sender threads pinned one per core pulling from a shared queue; this thread only
/// dequeues and hands out blocks. Blocks can leave out of order: every datagram carries its stream offset.
fn rx_udp(
    buf: &BlockBuf, sock: &mut TcpStream, to: SocketAddr, xrun: &Xrun, status: Duration, workers: usize,
) -> io::Result<()> {
    let fd = sock.as_raw_fd();
    let failed = std::sync::atomic::AtomicBool::new(false);
    let stopping = std::sync::atomic::AtomicBool::new(false);
    let queue = WorkQueue::<(u32, usize, u64, u32)>::new();
    std::thread::scope(|s| -> io::Result<()> {
        let mut direct = None;
        if workers <= 1 {
            direct = Some(udp_sender(to)?);
        } else {
            for w in 0..workers {
                let u = udp_sender(to)?;
                let failed = &failed;
                let stopping = &stopping;
                let queue = &queue;
                s.spawn(move || {
                    // Put worker 0 on cpu 1 (typically less IRQ load) and worker 1 on cpu 0.
                    crate::pin_thread((1 - (w % 2)) as i32);
                    while let Some((id, len, off, flags)) = queue.pop() {
                        if !stopping.load(std::sync::atomic::Ordering::Relaxed)
                            && send_block_udp(u.as_raw_fd(), buf.slice(id, len), off, flags).is_err()
                        {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        let _ = buf.enqueue(id, 0, false);
                    }
                });
            }
        }
        let mut off = 0u64;
        let mut next_status = Instant::now() + status;
        let mut flags = 0u32;
        let r = loop {
            if failed.load(std::sync::atomic::Ordering::Relaxed) {
                break Err(io::Error::other("UDP send failed"));
            }
            let b = match buf.dequeue(1000, Some(fd)) {
                Ok(b) => b,
                Err(e) if e.raw_os_error() == Some(libc::ETIMEDOUT) => {
                    if let Err(e) = write_all_v(fd, &[&hdr(FLAG_STATUS | FLAG_DMA_TIMEOUT, off)]) {
                        break Err(e);
                    }
                    continue;
                }
                Err(e) => break Err(e),
            };
            let now = Instant::now();
            if now >= next_status {
                next_status = now + status;
                if xrun.take() {
                    flags |= FLAG_XRUN;
                }
                if let Err(e) = write_all_v(fd, &[&hdr(FLAG_STATUS | flags, off)]) {
                    break Err(e);
                }
            }
            let len = b.bytes_used as usize;
            if let Some(u) = &direct {
                let r = send_block_udp(u.as_raw_fd(), buf.slice(b.id, len), off, flags);
                let _ = buf.enqueue(b.id, 0, false);
                if let Err(e) = r {
                    break Err(e);
                }
            } else {
                queue.push((b.id, len, off, flags));
            }
            flags = 0;
            off += len as u64;
            // stop when the client hangs up the control connection
            let mut p = libc::pollfd { fd, events: libc::POLLRDHUP | libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, 0) } > 0
                && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
            {
                break Ok(());
            }
        };
        stopping.store(true, std::sync::atomic::Ordering::Relaxed);
        queue.close(); // workers re-enqueue any remaining blocks and exit immediately
        r
    })
}

fn udp_from(port: u16, to: SocketAddr) -> io::Result<std::net::UdpSocket> {
    use std::os::fd::FromRawFd;
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let u = std::net::UdpSocket::from_raw_fd(fd);
        let one: libc::c_int = 1;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one as *const _ as *const c_void, 4);
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &one as *const _ as *const c_void, 4);
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as _;
        a.sin_port = port.to_be();
        if libc::bind(fd, &a as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as _) < 0 {
            return Err(io::Error::last_os_error());
        }
        u.connect(to)?;
        Ok(u)
    }
}

fn tx_loop(buf: &mut BlockBuf, sock: &mut TcpStream, xrun: &Xrun, status: Duration, ss: usize) -> io::Result<()> {
    let fd = sock.as_raw_fd();
    let bb = buf.block_bytes;
    let nblocks = buf.blocks.len() as u32;
    let mut free: Vec<u32> = (0..nblocks).rev().collect(); // never queued yet
    let mut off = 0u64;
    let mut next_status = Instant::now() + status;
    loop {
        let id = match free.pop() {
            Some(id) => id,
            None => buf.dequeue(-1, Some(fd))?.id,
        };
        // fill the whole block from the socket
        let dst = buf.ptr(id);
        let mut got = 0;
        while got < bb {
            let n = unsafe { libc::recv(fd, dst.add(got) as *mut c_void, bb - got, libc::MSG_WAITALL) };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // client done: play what arrived (whole samples), then stop
                if got > 0 {
                    let _ = buf.enqueue(id, got - got % ss, false);
                }
                return Ok(());
            }
            got += n as usize;
        }
        buf.enqueue(id, bb, false)?;
        if off == 0 {
            let _ = xrun.take(); // the DAC underflowed while waiting for the first block: not a stream error
        }
        off += bb as u64;
        let now = Instant::now();
        if now >= next_status {
            next_status = now + status;
            let f = FLAG_STATUS | if xrun.take() { FLAG_XRUN } else { 0 };
            write_all_v(fd, &[&hdr(f, off)])?;
        }
    }
}
