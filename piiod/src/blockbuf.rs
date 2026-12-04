// SPDX-License-Identifier: GPL-2.0-only
//! IIO DMA buffers through the legacy block API (CONFIG_IIO_DMA_BUF_MMAP_LEGACY), the interface libiio's local
//! backend uses: BLOCK_ALLOC / QUERY / ENQUEUE / DEQUEUE ioctls on /dev/iio:deviceN, each block mmapped, readiness
//! by poll(). Plain read()/write() on the device does not work on this kernel. Driving the ioctls directly (instead
//! of through iio_buffer_refill/push) lets the caller keep every block queued, pick the block count and size, and
//! hold several dequeued blocks at once (needed to send one block while the next is already filling).
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

/// Bumped by `quiesce` (ctl.rs). A BlockBuf opened under an older value must not be used again: `dequeue` fails
/// with ENODEV, which is how every streaming loop learns it has to let go. One relaxed load per block.
pub static EPOCH: AtomicU64 = AtomicU64::new(0);
/// An eventfd that is readable for as long as piiod is quiesced, so a thread blocked in `dequeue` wakes at once.
pub static STOP_FD: AtomicI32 = AtomicI32::new(-1);

const fn iowr(nr: u32, size: u32) -> libc::c_ulong {
    ((3u32 << 30) | (size << 16) | ((b'i' as u32) << 8) | nr) as libc::c_ulong
}
const BLOCK_ALLOC: libc::c_ulong = iowr(0xa0, 16);
const BLOCK_FREE: libc::c_ulong = ((b'i' as u32) << 8 | 0xa1) as libc::c_ulong;
const BLOCK_QUERY: libc::c_ulong = iowr(0xa2, 32);
const BLOCK_ENQUEUE: libc::c_ulong = iowr(0xa3, 32);
const BLOCK_DEQUEUE: libc::c_ulong = iowr(0xa4, 32);
pub const BLOCK_FLAG_CYCLIC: u32 = 1 << 1;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct Block {
    pub id: u32,
    pub size: u32,
    pub bytes_used: u32,
    pub typ: u32,
    pub flags: u32,
    pub offset: u32,
    pub timestamp: u64,
}
#[repr(C)]
struct AllocReq {
    typ: u32,
    size: u32,
    count: u32,
    id: u32,
}

fn sysfs_write(path: &str, val: &str) -> io::Result<()> {
    fs::write(path, val).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))
}

fn ioctl(fd: RawFd, req: libc::c_ulong, arg: *mut libc::c_void) -> io::Result<()> {
    loop {
        let r = unsafe { libc::ioctl(fd, req as _, arg) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub struct BlockBuf {
    pub fd: RawFd,
    pub dir: String, // /sys/bus/iio/devices/iio:deviceN
    pub blocks: Vec<Block>,
    pub addrs: Vec<*mut u8>,
    pub block_bytes: usize,
    pub epoch: u64, // EPOCH when the caller's lease was taken (ctl::Lease::epoch); set by the caller after open
}
unsafe impl Send for BlockBuf {}
// dequeue/enqueue are ioctls the kernel serializes; the block table is not modified after open
unsafe impl Sync for BlockBuf {}

impl BlockBuf {
    /// Open `devid` (e.g. "iio:device2") with the given scan channels enabled (`en_files`: the full list of the
    /// device's scan-element ids with their wanted state), `samples` per block of `sample_size` bytes, `nblocks`
    /// blocks. RX blocks are all queued before the buffer is enabled, as libiio does; so are TX blocks (they go out
    /// as zeros first, exactly like a libiio TX buffer) unless `cyclic`.
    pub fn open(
        devid: &str, en_files: &[(String, bool)], samples: usize, sample_size: usize, nblocks: u32, output: bool,
        cyclic: bool,
    ) -> io::Result<BlockBuf> {
        Self::open_ex(devid, en_files, samples, sample_size, nblocks, output, cyclic, !cyclic)
    }

    /// TX without the libiio-style queue of zero blocks up front: the DMA starts with the first real block.
    pub fn open_tx_empty(
        devid: &str, en_files: &[(String, bool)], samples: usize, sample_size: usize, nblocks: u32,
    ) -> io::Result<BlockBuf> {
        Self::open_ex(devid, en_files, samples, sample_size, nblocks, true, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_ex(
        devid: &str, en_files: &[(String, bool)], samples: usize, sample_size: usize, nblocks: u32, _output: bool,
        cyclic: bool, prequeue: bool,
    ) -> io::Result<BlockBuf> {
        let dir = format!("/sys/bus/iio/devices/{devid}");
        sysfs_write(&format!("{dir}/buffer/enable"), "0")?;
        sysfs_write(&format!("{dir}/buffer/length"), &samples.to_string())?;
        let _ = fs::write(format!("{dir}/buffer/watermark"), samples.to_string());
        let path = std::ffi::CString::new(format!("/dev/{devid}")).unwrap();
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut bb = BlockBuf {
            fd, dir, blocks: vec![], addrs: vec![], block_bytes: samples * sample_size,
            epoch: EPOCH.load(Ordering::Relaxed),
        };
        // disable first, then enable, like libiio
        for (f, on) in en_files.iter().filter(|(_, on)| !on).chain(en_files.iter().filter(|(_, on)| *on)) {
            sysfs_write(&format!("{}/scan_elements/{f}", bb.dir), if *on { "1" } else { "0" })?;
        }
        ioctl(fd, BLOCK_FREE, std::ptr::null_mut())
            .map_err(|_| io::Error::other("device has no legacy block (mmap) interface"))?;
        let mut req = AllocReq { typ: 0, size: bb.block_bytes as u32, count: if cyclic { 1 } else { nblocks }, id: 0 };
        ioctl(fd, BLOCK_ALLOC, &mut req as *mut _ as *mut _)?;
        if req.count == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        for i in 0..req.count {
            let mut b = Block { id: i, ..Default::default() };
            ioctl(fd, BLOCK_QUERY, &mut b as *mut _ as *mut _)?;
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(), b.size as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd,
                    b.offset as libc::off_t,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            if prequeue {
                ioctl(fd, BLOCK_ENQUEUE, &mut b as *mut _ as *mut _)?;
            }
            bb.blocks.push(b);
            bb.addrs.push(p as *mut u8);
        }
        sysfs_write(&format!("{}/buffer/enable", bb.dir), "1")?;
        Ok(bb)
    }

    /// Wait up to `timeout_ms` (<0: forever) for a completed block (RX: filled; TX: played out) and take it.
    /// `cancel` is an extra fd that aborts the wait when readable (the client socket hanging up).
    pub fn dequeue(&self, timeout_ms: i32, cancel: Option<RawFd>) -> io::Result<Block> {
        loop {
            if EPOCH.load(Ordering::Relaxed) != self.epoch {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            let mut b = Block::default();
            match ioctl(self.fd, BLOCK_DEQUEUE, &mut b as *mut _ as *mut _) {
                Ok(()) => return Ok(b),
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {}
                Err(e) => return Err(e),
            }
            let mut p = [
                libc::pollfd { fd: self.fd, events: libc::POLLIN | libc::POLLOUT, revents: 0 },
                libc::pollfd { fd: cancel.unwrap_or(-1), events: libc::POLLRDHUP, revents: 0 },
                libc::pollfd { fd: STOP_FD.load(Ordering::Relaxed), events: libc::POLLIN, revents: 0 },
            ];
            let r = unsafe { libc::poll(p.as_mut_ptr(), 3, timeout_ms) };
            if r == 0 {
                return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
            }
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if p[2].revents != 0 {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            if p[1].revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0 {
                return Err(io::Error::from_raw_os_error(libc::ECONNRESET));
            }
        }
    }

    /// Hand a block back to the DMA: RX to be filled again, TX to be played (`bytes_used` of it).
    pub fn enqueue(&self, id: u32, bytes_used: usize, cyclic: bool) -> io::Result<()> {
        let mut b = self.blocks[id as usize];
        b.bytes_used = bytes_used as u32;
        b.flags = if cyclic { BLOCK_FLAG_CYCLIC } else { 0 };
        ioctl(self.fd, BLOCK_ENQUEUE, &mut b as *mut _ as *mut _)
    }

    pub fn ptr(&self, id: u32) -> *mut u8 {
        self.addrs[id as usize]
    }
    pub fn slice(&self, id: u32, len: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.addrs[id as usize], len) }
    }
}

impl Drop for BlockBuf {
    fn drop(&mut self) {
        for (b, p) in self.blocks.iter().zip(&self.addrs) {
            unsafe { libc::munmap(*p as *mut _, b.size as usize) };
        }
        let _ = ioctl(self.fd, BLOCK_FREE, std::ptr::null_mut());
        unsafe { libc::close(self.fd) };
        let _ = fs::write(format!("{}/buffer/enable", self.dir), "0");
        // like libiio's local_close: leave every scan element disabled
        if let Ok(rd) = fs::read_dir(format!("{}/scan_elements", self.dir)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.ends_with("_en") {
                    let _ = fs::write(e.path(), "0");
                }
            }
        }
    }
}
