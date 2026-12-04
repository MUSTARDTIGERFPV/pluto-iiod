// SPDX-License-Identifier: GPL-2.0-only
//! The libiio context and the control socket that lets another daemon (plmgrd) take piiod's hands off the IIO
//! devices while their drivers are unbound and rebound (an FPGA bitstream swap). Without it, piiod can only be
//! killed and restarted: an open /dev/iio:deviceN fd and its mmapped blocks die with the driver, and the device
//! numbers can change when it comes back.
//!
//! The socket (default /run/piiod.ctl, mode 0600) takes one command per line and answers with one line:
//!   quiesce  -> "ok quiesced" once no buffer, fd, mapping or libiio context is held, else "err <why>" (and piiod
//!               stays quiesced; send quiesce again to keep waiting)
//!   resume   -> "ok resumed <ndevices>" with a fresh context, or "err <why>"
//!   status   -> "state=running|quiesced clients=N buffers=N ctx_gen=N"
//!
//! How it works without taxing the data path:
//!   * The context is an `Arc<Iio>` that a session fetches once per command, so quiesce can drop the hub's reference
//!     and the context is destroyed when the last in-flight command lets go. Nothing caches a device pointer across
//!     commands (they all start from find_dev), so a resumed context is picked up by the next command.
//!   * Quiesce bumps `blockbuf::EPOCH` and raises an eventfd. Every streaming loop already calls `BlockBuf::dequeue`
//!     per block, which now fails with ENODEV on a stale epoch (one relaxed load) or when its poll sees the eventfd.
//!     The owning thread then drops its BlockBuf (munmap, close). No lock is taken per block.
//!   * A `Lease` per open buffer is the registry quiesce waits on. It is taken before the device is opened and
//!     dropped after the BlockBuf, so "no leases" means "no fd".
//!   * Compat sessions stay connected. A session that held buffers at quiesce closes them (it also notices while idle,
//!     see compat.rs `wait_input`), so after resume its next buffer command gets -EBADF as if it had never opened.
//!     This is simpler than re-resolving: the old devids may name different devices now.
use crate::blockbuf::{EPOCH, STOP_FD};
use crate::compat::Shared;
use crate::libiio::Iio;
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

const QUIESCE_TIMEOUT: Duration = Duration::from_secs(3);
/// A client that stopped reading (or writing) keeps its thread out of `dequeue`; after this long its socket is shut
/// down to get the thread out.
const QUIESCE_GRACE: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Reg {
    quiesced: bool,
    next: u64,
    socks: HashMap<u64, RawFd>, // lease id -> the client socket of the thread holding the buffer
}

pub struct Hub {
    pub shared: Shared,
    ctx: RwLock<Option<Arc<Iio>>>,
    old: Mutex<Weak<Iio>>, // the context a quiesce has to see destroyed
    reg: Mutex<Reg>,
    op: Mutex<()>, // one quiesce/resume at a time
    ctx_gen: AtomicU64,
    clients: AtomicUsize,
    stop: RawFd,
}

/// An open buffer. Declare it after the BlockBuf it covers so the fd is closed before the lease goes.
pub struct Lease {
    hub: &'static Hub,
    id: u64,
    pub epoch: u64,
}

/// A connected client, for `status`.
pub struct Client(&'static Hub);

impl Drop for Lease {
    fn drop(&mut self) {
        self.hub.reg.lock().unwrap().socks.remove(&self.id);
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Hub {
    pub fn new(iio: Iio) -> Hub {
        let stop = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(stop >= 0, "eventfd");
        STOP_FD.store(stop, Ordering::Relaxed);
        let a = Arc::new(iio);
        Hub {
            shared: Shared::default(), old: Mutex::new(Arc::downgrade(&a)), ctx: RwLock::new(Some(a)),
            reg: Mutex::default(), op: Mutex::new(()), ctx_gen: AtomicU64::new(1), clients: AtomicUsize::new(0),
            stop,
        }
    }

    /// The current context, None while quiesced. Keep the Arc only as long as the command needs it.
    pub fn iio(&self) -> Option<Arc<Iio>> {
        self.ctx.read().unwrap().clone()
    }

    pub fn client(&'static self) -> Client {
        self.clients.fetch_add(1, Ordering::Relaxed);
        Client(self)
    }

    /// Register a buffer about to be opened by the thread serving `sock`. -EBUSY while quiesced.
    pub fn lease(&'static self, sock: RawFd) -> io::Result<Lease> {
        let mut r = self.reg.lock().unwrap();
        if r.quiesced {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        r.next += 1;
        let id = r.next;
        r.socks.insert(id, sock);
        Ok(Lease { hub: self, id, epoch: EPOCH.load(Ordering::Relaxed) })
    }

    fn quiesce(&self) -> Result<(), String> {
        let _op = self.op.lock().unwrap();
        {
            let mut r = self.reg.lock().unwrap();
            if !r.quiesced {
                r.quiesced = true;
                EPOCH.fetch_add(1, Ordering::SeqCst);
                let one = 1u64;
                unsafe { libc::write(self.stop, &one as *const u64 as *const _, 8) };
            }
        }
        *self.ctx.write().unwrap() = None;
        let t0 = Instant::now();
        let mut shut = false;
        loop {
            let held = self.reg.lock().unwrap().socks.len();
            let refs = self.old.lock().unwrap().strong_count();
            if held == 0 && refs == 0 {
                return Ok(());
            }
            if t0.elapsed() >= QUIESCE_TIMEOUT {
                return Err(format!("timeout, {held} buffers and {refs} context references still held"));
            }
            if !shut && t0.elapsed() >= QUIESCE_GRACE {
                shut = true;
                for fd in self.reg.lock().unwrap().socks.values() {
                    unsafe { libc::shutdown(*fd, libc::SHUT_RDWR) };
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn resume(&self) -> Result<u32, String> {
        let _op = self.op.lock().unwrap();
        {
            let r = self.reg.lock().unwrap();
            if !r.quiesced {
                return Err("not quiesced".into());
            }
            if !r.socks.is_empty() {
                return Err(format!("{} buffers still open", r.socks.len()));
            }
        }
        let iio = Iio::open().map_err(|e| format!("libiio context: {e}"))?;
        let n = iio.ndevices();
        let a = Arc::new(iio);
        *self.old.lock().unwrap() = Arc::downgrade(&a);
        // SET BUFFERS_COUNT is keyed by devid, which may name another device now
        self.shared.kbufs.lock().unwrap().clear();
        *self.ctx.write().unwrap() = Some(a);
        self.ctx_gen.fetch_add(1, Ordering::Relaxed);
        let mut v = 0u64;
        unsafe { libc::read(self.stop, &mut v as *mut u64 as *mut _, 8) };
        self.reg.lock().unwrap().quiesced = false;
        Ok(n)
    }

    fn status(&self) -> String {
        let r = self.reg.lock().unwrap();
        format!(
            "state={} clients={} buffers={} ctx_gen={}",
            if r.quiesced { "quiesced" } else { "running" },
            self.clients.load(Ordering::Relaxed),
            r.socks.len(),
            self.ctx_gen.load(Ordering::Relaxed)
        )
    }
}

fn client(hub: &Hub, s: UnixStream) {
    let Ok(mut w) = s.try_clone() else { return };
    for line in io::BufReader::new(s).lines().map_while(Result::ok) {
        let reply = match line.trim() {
            "quiesce" => hub.quiesce().map_or_else(|e| format!("err {e}"), |_| "ok quiesced".into()),
            "resume" => hub.resume().map_or_else(|e| format!("err {e}"), |n| format!("ok resumed {n}")),
            "status" => hub.status(),
            _ => "err unknown".into(),
        };
        if writeln!(w, "{reply}").is_err() {
            break;
        }
    }
}

/// Listen on `path`, mode 0600 (umask-restricted before bind so it is never wider). A stale socket file is replaced.
pub fn serve(hub: &'static Hub, path: &str) -> io::Result<()> {
    let _ = std::fs::remove_file(path);
    let old = unsafe { libc::umask(0o177) };
    let l = UnixListener::bind(path);
    unsafe { libc::umask(old) };
    let l = l?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            std::thread::spawn(move || client(hub, s));
        }
    });
    Ok(())
}
