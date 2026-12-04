// SPDX-License-Identifier: GPL-2.0-only
//! The libiio 0.x network protocol (what iiod 0.26 speaks on port 30431), one thread per client.
//!
//! Semantics follow iiod's parser.y / ops.c, including the response framing every libiio 0.x client relies on:
//!   OPEN dev samples mask [CYCLIC]  -> "<ret>\n"
//!   READBUF dev n   -> per block: "<len>\n" [mask line, first block only] <len bytes>; a trailing "0\n" if fewer
//!                      than n bytes were sent; "<-errno>\n" on error
//!   WRITEBUF dev n  -> "0\n" (go ahead), client sends n bytes, then "<bytes written>\n"
//!   READ/WRITE attributes, PRINT, ZPRINT (answered -EINVAL: clients fall back to PRINT), TIMEOUT, GETTRIG,
//!   SETTRIG, SET dev BUFFERS_COUNT n, VERSION, HELP, EXIT
//! Differences from iiod, all deliberate:
//!   * a device's buffer belongs to one client at a time (iiod can fan one RX buffer out to several clients);
//!     a second OPEN gets -EBUSY.
//!   * the client's thread does the I/O itself (iiod hands every buffer to a separate R/W thread and back), and the
//!     reply header + mask + data go out in one writev.
//!   * TIMEOUT is per client (in iiod it changes the shared context for everyone).
use crate::blockbuf::{BlockBuf, EPOCH, STOP_FD};
use crate::ctl::{Hub, Lease};
use crate::libiio::{ChanInfo, Dev, Iio, sample_size, test_bit};
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::io::{self, Read};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Device state shared by all clients: who holds the buffer, and the SET BUFFERS_COUNT value.
#[derive(Default)]
pub struct Shared {
    pub busy: Mutex<HashMap<String, u64>>, // devid -> session id
    pub kbufs: Mutex<HashMap<String, u32>>,
}

struct Opened {
    mask: Vec<u32>,
    sample_size: usize,
    output: bool,
    cyclic: bool,
    cyclic_pushed: bool,
    buf: BlockBuf,
    _lease: Lease, // after `buf`: dropped once the fd is closed
}

pub struct Session {
    hub: &'static Hub,
    epoch: u64, // EPOCH this session last saw; a change means quiesce closed its buffers
    id: u64,
    sock: TcpStream,
    inbuf: Vec<u8>,
    inpos: usize,
    out: Vec<u8>,
    timeout_ms: i32,
    opened: HashMap<String, Opened>,
}

const EINVAL: i64 = libc::EINVAL as i64;

fn neg(e: &io::Error) -> i64 {
    -(e.raw_os_error().unwrap_or(libc::EIO) as i64)
}

impl Session {
    pub fn new(hub: &'static Hub, id: u64, sock: TcpStream) -> Self {
        Session {
            hub, epoch: EPOCH.load(Ordering::Relaxed), id, sock, inbuf: Vec::with_capacity(4096), inpos: 0, out: Vec::with_capacity(4096),
            timeout_ms: 1000, opened: HashMap::new(),
        }
    }

    // ---------- input ----------
    /// quiesce ended this session's buffers: drop them (the client finds out on its next buffer command)
    fn sync(&mut self) {
        let e = EPOCH.load(Ordering::Relaxed);
        if e != self.epoch {
            self.close_all();
            self.epoch = e;
        }
    }
    /// While buffers are open the session may sit idle in the socket read; also wake for quiesce so it lets go of them.
    fn wait_input(&mut self) {
        while !self.opened.is_empty() {
            let mut p = [
                libc::pollfd { fd: self.sock.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: STOP_FD.load(Ordering::Relaxed), events: libc::POLLIN, revents: 0 },
            ];
            if unsafe { libc::poll(p.as_mut_ptr(), 2, -1) } > 0 && p[0].revents != 0 {
                return;
            }
            self.sync();
        }
    }
    fn fill(&mut self) -> io::Result<usize> {
        self.wait_input();
        if self.inpos > 0 && self.inpos == self.inbuf.len() {
            self.inbuf.clear();
            self.inpos = 0;
        }
        let old = self.inbuf.len();
        self.inbuf.resize(old + 4096, 0);
        let n = self.sock.read(&mut self.inbuf[old..]);
        self.inbuf.truncate(old + *n.as_ref().unwrap_or(&0));
        n
    }
    fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(p) = self.inbuf[self.inpos..].iter().position(|&c| c == b'\n') {
                let l = String::from_utf8_lossy(&self.inbuf[self.inpos..self.inpos + p]).into_owned();
                self.inpos += p + 1;
                return Ok(Some(l));
            }
            if self.inbuf.len() - self.inpos > 65536 {
                return Err(io::Error::other("line too long"));
            }
            if self.fill()? == 0 {
                return Ok(None);
            }
        }
    }
    /// Exactly `dst.len()` bytes: what is already buffered first, then straight from the socket.
    fn read_exact(&mut self, dst: &mut [u8]) -> io::Result<()> {
        let have = (self.inbuf.len() - self.inpos).min(dst.len());
        dst[..have].copy_from_slice(&self.inbuf[self.inpos..self.inpos + have]);
        self.inpos += have;
        let mut got = have;
        while got < dst.len() {
            let n = unsafe {
                libc::recv(self.sock.as_raw_fd(), dst[got..].as_mut_ptr() as *mut c_void, dst.len() - got, libc::MSG_WAITALL)
            };
            if n <= 0 {
                return Err(if n == 0 { io::ErrorKind::UnexpectedEof.into() } else { io::Error::last_os_error() });
            }
            got += n as usize;
        }
        Ok(())
    }

    // ---------- output ----------
    fn val(&mut self, v: i64) {
        self.out.extend_from_slice(format!("{v}\n").as_bytes());
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            let r = write_all_v(self.sock.as_raw_fd(), &[&self.out]);
            self.out.clear();
            r?;
        }
        Ok(())
    }

    pub fn run(&mut self) {
        let _ = self.sock.set_nodelay(true);
        let fd = self.sock.as_raw_fd();
        unsafe {
            let one: libc::c_int = 1;
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, &one as *const _ as *const c_void, 4);
        }
        loop {
            let line = match self.read_line() {
                Ok(Some(l)) => l,
                _ => break,
            };
            match self.command(&line) {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => break,
            }
            if self.flush().is_err() {
                break;
            }
        }
        self.close_all();
    }

    fn close_all(&mut self) {
        let ids: Vec<String> = self.opened.keys().cloned().collect();
        for d in ids {
            self.close(&d);
        }
    }
    fn close(&mut self, devid: &str) -> bool {
        if self.opened.remove(devid).is_some() {
            let mut b = self.hub.shared.busy.lock().unwrap();
            if b.get(devid) == Some(&self.id) {
                b.remove(devid);
            }
            true
        } else {
            false
        }
    }

    /// One command line. Ok(false) = end of session.
    fn command(&mut self, line: &str) -> io::Result<bool> {
        let t: Vec<&str> = line.split([' ', '\t']).filter(|s| !s.is_empty()).map(|s| s.trim_end_matches('\r')).filter(|s| !s.is_empty()).collect();
        if t.is_empty() {
            return Ok(true);
        }
        let kw = |s: &str, k: &str| s == k || s == k.to_ascii_lowercase();
        let c = t[0];
        self.sync();
        let Some(arc) = self.hub.iio() else { return self.no_context(&t) };
        let iio: &Iio = &arc;
        match () {
            _ if kw(c, "EXIT") && t.len() == 1 => return Ok(false),
            _ if kw(c, "VERSION") && t.len() == 1 => {
                self.out.extend_from_slice(iio.version.as_bytes());
            }
            _ if kw(c, "HELP") && t.len() == 1 => self.out.extend_from_slice(b"piiod: see the libiio 0.x iiod HELP\n"),
            _ if kw(c, "PRINT") && t.len() == 1 => {
                let x = iio.xml.as_bytes();
                self.val(x.len() as i64);
                self.out.extend_from_slice(x);
                self.out.push(b'\n');
            }
            _ if kw(c, "ZPRINT") && t.len() == 1 => self.val(-EINVAL),
            _ if kw(c, "TIMEOUT") && t.len() == 2 => {
                self.timeout_ms = match t[1].parse::<u32>() {
                    Ok(0) => -1,
                    Ok(v) => v.min(i32::MAX as u32) as i32,
                    Err(_) => 0,
                };
                self.val(0);
            }
            _ if kw(c, "OPEN") && (t.len() == 4 || (t.len() == 5 && kw(t[4], "CYCLIC"))) => {
                let r = self.open(iio, t[1], t[2].parse().unwrap_or(0), t[3], t.len() == 5);
                self.val(r);
            }
            _ if kw(c, "CLOSE") && t.len() == 2 => {
                let d = iio.find_dev(t[1]);
                let r = if d.is_null() { -(libc::ENODEV as i64) } else if self.close(&iio.dev_id(d)) { 0 } else { -(libc::ENXIO as i64) };
                self.val(r);
            }
            // the buffer loops outlast a command; don't pin the context for them
            _ if kw(c, "READBUF") && t.len() == 3 => {
                let n = t[2].parse().unwrap_or(0);
                let tg = self.rw_target(iio, t[1], n, false);
                drop(arc);
                return self.readbuf(tg, n).map(|_| true);
            }
            _ if kw(c, "WRITEBUF") && t.len() == 3 => {
                let n = t[2].parse().unwrap_or(0);
                let tg = self.rw_target(iio, t[1], n, true);
                drop(arc);
                return self.writebuf(tg, n).map(|_| true);
            }
            _ if kw(c, "READ") && t.len() >= 2 => self.read_attr(iio, &t[1..])?,
            _ if kw(c, "WRITE") && t.len() >= 3 => self.write_attr(iio, &t[1..])?,
            _ if kw(c, "GETTRIG") && t.len() == 2 => {
                let d = iio.find_dev(t[1]);
                if d.is_null() {
                    self.val(-(libc::ENODEV as i64));
                } else {
                    let mut trig: *const Dev = std::ptr::null();
                    let r = unsafe { (iio.api.iio_device_get_trigger)(d, &mut trig) };
                    if r == 0 && !trig.is_null() {
                        let n = iio.dev_name(trig);
                        self.val(n.len() as i64);
                        self.out.extend_from_slice(n.as_bytes());
                        self.out.push(b'\n');
                    } else {
                        self.val(r as i64);
                    }
                }
            }
            _ if kw(c, "SETTRIG") && (t.len() == 2 || t.len() == 3) => {
                let d = iio.find_dev(t[1]);
                let r = if d.is_null() {
                    -(libc::ENODEV as i64)
                } else if t.len() == 3 {
                    let tr = iio.find_dev(t[2]);
                    if tr.is_null() { -(libc::ENOENT as i64) } else { unsafe { (iio.api.iio_device_set_trigger)(d, tr) as i64 } }
                } else {
                    unsafe { (iio.api.iio_device_set_trigger)(d, std::ptr::null()) as i64 }
                };
                self.val(r);
            }
            _ if kw(c, "SET") && t.len() == 4 && kw(t[2], "BUFFERS_COUNT") => {
                let d = iio.find_dev(t[1]);
                let r = match (d.is_null(), t[3].parse::<i64>()) {
                    (true, _) => -(libc::ENODEV as i64),
                    (false, Ok(n)) if n >= 1 => {
                        let id = iio.dev_id(d);
                        let mut r = -(libc::EBUSY as i64);
                        for _ in 0..500 {
                            if !self.hub.shared.busy.lock().unwrap().contains_key(&id) {
                                self.hub.shared.kbufs.lock().unwrap().insert(id.clone(), n as u32);
                                r = 0;
                                break;
                            }
                            std::thread::sleep(Duration::from_micros(100));
                        }
                        r
                    }
                    _ => -EINVAL,
                };
                self.val(r);
            }
            _ => self.val(-EINVAL), // iiod: "error END" -> yyerror -> -EINVAL
        }
        Ok(true)
    }

    /// Quiesced: there is no context to answer from. OPEN is busy rather than gone, and a WRITE's payload is still
    /// consumed so the stream stays in step.
    fn no_context(&mut self, t: &[&str]) -> io::Result<bool> {
        let kw = |s: &str, k: &str| s == k || s == k.to_ascii_lowercase();
        if kw(t[0], "EXIT") {
            return Ok(false);
        }
        if kw(t[0], "WRITE") && t.len() >= 3 {
            let mut left: usize = t[t.len() - 1].parse().unwrap_or(0);
            let mut sink = [0u8; 4096];
            while left > 0 {
                let k = left.min(sink.len());
                self.read_exact(&mut sink[..k])?;
                left -= k;
            }
        }
        self.val(-(if kw(t[0], "OPEN") { libc::EBUSY } else { libc::ENODEV } as i64));
        Ok(true)
    }

    fn open(&mut self, iio: &Iio, word: &str, samples: usize, mask: &str, cyclic: bool) -> i64 {
        let d = iio.find_dev(word);
        if d.is_null() {
            return -(libc::ENODEV as i64);
        }
        let chans: Vec<ChanInfo> = iio.channels(d);
        let words = chans.len().div_ceil(32);
        if mask.len() != words * 8 {
            return -EINVAL;
        }
        // most significant word first
        let mut m = vec![0u32; words];
        for i in 0..words {
            match u32::from_str_radix(&mask[i * 8..i * 8 + 8], 16) {
                Ok(v) => m[words - 1 - i] = v,
                Err(_) => return -EINVAL,
            }
        }
        let devid = iio.dev_id(d);
        if self.opened.contains_key(&devid) {
            return -(libc::EBUSY as i64);
        }
        let ss = sample_size(&chans, &m);
        let scan: Vec<&ChanInfo> = chans.iter().filter(|c| c.index >= 0).collect();
        if ss == 0 || samples == 0 || scan.is_empty() {
            return -EINVAL;
        }
        let output = scan.iter().any(|c| c.output && test_bit(&m, c.number));
        let lease = match self.hub.lease(self.sock.as_raw_fd()) {
            Ok(l) => l,
            Err(e) => return neg(&e),
        };
        {
            let mut b = self.hub.shared.busy.lock().unwrap();
            if b.contains_key(&devid) {
                return -(libc::EBUSY as i64);
            }
            b.insert(devid.clone(), self.id);
        }
        let en: Vec<(String, bool)> = scan
            .iter()
            .map(|c| (format!("{}_{}_en", if c.output { "out" } else { "in" }, c.id), test_bit(&m, c.number)))
            .collect();
        // TX keeps libiio's 4: they start out queued as zeros, so each one adds a block of TX latency
        let dflt = if output { crate::DEFAULT_KBUFS } else { crate::default_blocks(samples * ss) };
        let kb = self.hub.shared.kbufs.lock().unwrap().get(&devid).copied().unwrap_or(dflt);
        match BlockBuf::open(&devid, &en, samples, ss, kb, output, cyclic) {
            Ok(mut buf) => {
                buf.epoch = lease.epoch;
                if output {
                    crate::tx_thread_rt();
                }
                self.opened.insert(devid, Opened { mask: m, sample_size: ss, output, cyclic, cyclic_pushed: false, buf, _lease: lease });
                0
            }
            Err(e) => {
                self.hub.shared.busy.lock().unwrap().remove(&devid);
                neg(&e)
            }
        }
    }

    fn mask_line(o: &Opened) -> Vec<u8> {
        let mut s = String::new();
        for w in o.mask.iter().rev() {
            s.push_str(&format!("{w:08x}"));
        }
        s.push('\n');
        s.into_bytes()
    }

    /// Look up an opened device for READBUF/WRITEBUF: Err(reply) if it cannot be used.
    fn rw_target(&self, iio: &Iio, word: &str, nb: usize, want_output: bool) -> Result<(String, usize), i64> {
        let d = iio.find_dev(word);
        if d.is_null() {
            return Err(-(libc::ENODEV as i64));
        }
        let devid = iio.dev_id(d);
        match self.opened.get(&devid) {
            None => Err(-(libc::EBADF as i64)),
            Some(o) if o.output != want_output => Err(-(libc::EBADF as i64)),
            Some(o) if nb < o.sample_size => Err(0),
            Some(o) => Ok((devid, o.sample_size)),
        }
    }

    fn readbuf(&mut self, target: Result<(String, usize), i64>, nb: usize) -> io::Result<()> {
        let (devid, ss) = match target {
            Ok(v) => v,
            Err(r) => {
                self.val(r);
                return Ok(());
            }
        };
        self.flush()?;
        let fd = self.sock.as_raw_fd();
        let timeout = self.timeout_ms;
        let o = self.opened.get_mut(&devid).unwrap();
        let mut left = nb;
        let mut first = true;
        let mut err = 0i64;
        while left >= ss {
            let b = match o.buf.dequeue(timeout, Some(fd)) {
                Ok(b) => b,
                Err(e) => {
                    err = neg(&e);
                    break;
                }
            };
            let len = (b.bytes_used as usize).min(left);
            let hdr = format!("{len}
").into_bytes();
            let mask = if first { Self::mask_line(o) } else { vec![] };
            let r = write_all_v(fd, &[&hdr, &mask, o.buf.slice(b.id, len)]);
            o.buf.enqueue(b.id, 0, false)?;
            r?;
            first = false;
            left -= len;
        }
        if err < 0 {
            self.val(err);
        } else if left > 0 {
            self.val(0);
        }
        Ok(())
    }

    fn writebuf(&mut self, target: Result<(String, usize), i64>, nb: usize) -> io::Result<()> {
        let (devid, ss) = match target {
            Ok(v) => v,
            Err(r) => {
                self.val(r);
                return Ok(());
            }
        };
        self.val(0);
        self.flush()?;
        let fd = self.sock.as_raw_fd();
        let timeout = self.timeout_ms;
        let mut left = nb;
        let mut err = 0i64;
        while left >= ss {
            let o = self.opened.get_mut(&devid).unwrap();
            let (id, ptr, cap) = if o.cyclic {
                (0u32, o.buf.ptr(0), o.buf.block_bytes)
            } else {
                match o.buf.dequeue(timeout, Some(fd)) {
                    Ok(b) => (b.id, o.buf.ptr(b.id), o.buf.block_bytes),
                    Err(e) => {
                        // the client's bytes still have to be consumed to stay in sync
                        err = neg(&e);
                        let mut sink = vec![0u8; left.min(1 << 20)];
                        while left > 0 {
                            let k = left.min(sink.len());
                            self.read_exact(&mut sink[..k])?;
                            left -= k;
                        }
                        break;
                    }
                }
            };
            let len = (cap.min(left) / ss) * ss;
            // the block is mmapped device memory owned by `o.buf`, not part of `self`
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
            self.read_exact(dst)?;
            let o = self.opened.get_mut(&devid).unwrap();
            if o.cyclic {
                if o.cyclic_pushed {
                    err = -(libc::EBUSY as i64); // libiio pushes a cyclic buffer once (the data did land in it)
                } else {
                    o.buf.enqueue(0, len, true)?;
                    o.cyclic_pushed = true;
                }
            } else {
                o.buf.enqueue(id, len, false)?;
            }
            left -= len;
        }
        self.val(if err < 0 { err } else { (nb - left) as i64 });
        Ok(())
    }

    // READ dev [attr] | dev DEBUG [attr] | dev BUFFER [attr] | dev INPUT|OUTPUT chn [attr]
    fn read_attr(&mut self, iio: &Iio, a: &[&str]) -> io::Result<()> {
        let d = iio.find_dev(a[0]);
        let kw = |s: &str, k: &str| s == k || s == k.to_ascii_lowercase();
        let cs = |s: Option<&&str>| s.map(|s| CString::new(*s).unwrap_or_default());
        let mut buf = vec![0u8; 0x10000];
        let p = buf.as_mut_ptr() as *mut c_char;
        let n = buf.len() - 1;
        let r: isize = if a.len() >= 2 && (kw(a[1], "INPUT") || kw(a[1], "OUTPUT")) {
            if a.len() < 3 || a.len() > 4 {
                -EINVAL as isize
            } else {
                let out = a[1].starts_with(['o', 'O']);
                let c = if d.is_null() { std::ptr::null_mut() } else { iio.find_chn(d, a[2], out) };
                let attr = cs(a.get(3));
                let ap = attr.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
                if !c.is_null() {
                    unsafe { (iio.api.iio_channel_attr_read)(c, ap, p, 1023) }
                } else if !d.is_null() {
                    -(libc::ENXIO as isize)
                } else {
                    -(libc::ENODEV as isize)
                }
            }
        } else if d.is_null() {
            -(libc::ENODEV as isize)
        } else if a.len() >= 2 && kw(a[1], "DEBUG") && a.len() <= 3 {
            let attr = cs(a.get(2));
            unsafe { (iio.api.iio_device_debug_attr_read)(d, attr.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()), p, n) }
        } else if a.len() >= 2 && kw(a[1], "BUFFER") && a.len() <= 3 {
            let attr = cs(a.get(2));
            unsafe { (iio.api.iio_device_buffer_attr_read)(d, attr.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()), p, n) }
        } else if a.len() <= 2 {
            let attr = cs(a.get(1));
            unsafe { (iio.api.iio_device_attr_read)(d, attr.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()), p, n) }
        } else {
            -EINVAL as isize
        };
        self.val(r as i64);
        if r >= 0 {
            self.out.extend_from_slice(&buf[..r as usize]);
            self.out.push(b'\n');
        }
        Ok(())
    }

    // WRITE dev [attr] len | dev DEBUG [attr] len | dev BUFFER [attr] len | dev INPUT|OUTPUT chn [attr] len
    fn write_attr(&mut self, iio: &Iio, a: &[&str]) -> io::Result<()> {
        let d = iio.find_dev(a[0]);
        let kw = |s: &str, k: &str| s == k || s == k.to_ascii_lowercase();
        let len: usize = a[a.len() - 1].parse().unwrap_or(0);
        let mid = &a[1..a.len() - 1];
        enum K { Dev, Dbg, Buf, Chn(bool, String) }
        let (kind, attr) = match mid {
            [x, rest @ ..] if kw(x, "DEBUG") && rest.len() <= 1 => (Some(K::Dbg), rest.first()),
            [x, rest @ ..] if kw(x, "BUFFER") && rest.len() <= 1 => (Some(K::Buf), rest.first()),
            [x, c, rest @ ..] if (kw(x, "INPUT") || kw(x, "OUTPUT")) && rest.len() <= 1 => {
                (Some(K::Chn(x.starts_with(['o', 'O']), c.to_string())), rest.first())
            }
            [] | [_] => (Some(K::Dev), mid.first()),
            _ => (None, None),
        };
        let Some(kind) = kind else {
            self.val(-EINVAL);
            return Ok(());
        };
        let mut data = vec![0u8; len];
        self.read_exact(&mut data)?;
        let attr = attr.map(|s| CString::new(*s).unwrap_or_default());
        let ap = attr.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let src = data.as_ptr() as *const c_void;
        let r = unsafe {
            match kind {
                _ if d.is_null() => -(libc::ENODEV as isize),
                K::Dev => (iio.api.iio_device_attr_write_raw)(d, ap, src, len),
                K::Dbg => (iio.api.iio_device_debug_attr_write_raw)(d, ap, src, len),
                K::Buf => (iio.api.iio_device_buffer_attr_write_raw)(d, ap, src, len),
                K::Chn(out, id) => {
                    let c = iio.find_chn(d, &id, out);
                    if c.is_null() { -(libc::ENXIO as isize) } else { (iio.api.iio_channel_attr_write_raw)(c, ap, src, len) }
                }
            }
        };
        self.val(r as i64);
        Ok(())
    }
}

/// writev until everything in `parts` is sent.
pub fn write_all_v(fd: i32, parts: &[&[u8]]) -> io::Result<()> {
    let mut iov: Vec<libc::iovec> = parts
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| libc::iovec { iov_base: p.as_ptr() as *mut c_void, iov_len: p.len() })
        .collect();
    let mut i = 0;
    while i < iov.len() {
        let mh = libc::msghdr {
            msg_name: std::ptr::null_mut(), msg_namelen: 0, msg_iov: iov[i..].as_mut_ptr(),
            msg_iovlen: (iov.len() - i) as _, msg_control: std::ptr::null_mut(), msg_controllen: 0, msg_flags: 0,
        };
        let n = unsafe { libc::sendmsg(fd, &mh, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let mut n = n as usize;
        while i < iov.len() && n >= iov[i].iov_len {
            n -= iov[i].iov_len;
            i += 1;
        }
        if n > 0 {
            iov[i].iov_base = unsafe { (iov[i].iov_base as *mut u8).add(n) } as *mut c_void;
            iov[i].iov_len -= n;
        }
    }
    Ok(())
}
