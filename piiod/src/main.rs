// SPDX-License-Identifier: GPL-2.0-only
//! piiod - a drop-in replacement for iiod 0.26's network side on the PlutoSky, plus a fast streaming mode.
//!
//!   piiod [-p PORT] [-f FAST_PORT] [-c CPU] [-C CTL_SOCKET|none]
//!
//! Port 30431 (default) speaks the libiio 0.x protocol (see compat.rs). USB (FunctionFS) stays with stock iiod,
//! which can keep running next to it on another port: `iiod -D -n 3 -F /dev/iio_ffs -p 30430`.
mod blockbuf;
mod compat;
mod ctl;
mod fast;
mod libiio;

use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_KBUFS: u32 = 4; // libiio's NB_BLOCKS
pub static FAST_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(30433);

/// Pin the calling thread (not the process) to one core.
pub fn pin_thread(cpu: i32) {
    pin(cpu)
}

fn pin(cpu: i32) {
    if cpu < 0 {
        return;
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu as usize, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

/// Never run the streaming threads at a real-time priority on this kernel: with RT throttling off
/// (sched_rt_runtime_us = -1, as tezuka ships) a CPU-bound RT thread on the core that takes the DMA IRQ starves
/// ksoftirqd there, the axi_dmac completion tasklet never runs, and the RX DMA stalls instead of overflowing
/// (refill -110). Stock iiod is started with `chrt -r 99`, so undo that if we inherited it; use nice -20 instead.
fn sane_sched() {
    unsafe {
        let p = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(0, libc::SCHED_OTHER, &p);
        libc::setpriority(libc::PRIO_PROCESS, 0, -20);
    }
}

/// For a thread that feeds a TX DMA: real-time, so a DAC block is refilled the moment one frees up. Safe here
/// (unlike for RX, see sane_sched): a TX thread sleeps whenever it waits for the client or for a free block, so it
/// cannot starve ksoftirqd. Thread-level only; RX threads keep SCHED_OTHER.
pub fn tx_thread_rt() {
    unsafe {
        let p = libc::sched_param { sched_priority: 20 };
        libc::sched_setscheduler(0, libc::SCHED_FIFO, &p);
    }
}

/// Kernel blocks when the client does not say: libiio's 4, more for small blocks (slack against preemption),
/// at most 16 MiB in all (the CMA pool is 64 MiB).
pub fn default_blocks(block_bytes: usize) -> u32 {
    ((16usize << 20) / block_bytes.max(1)).clamp(DEFAULT_KBUFS as usize, 16) as u32
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |k: &str, d: i64| -> i64 {
        args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(d)
    };
    let port = opt("-p", 30431) as u16;
    let cpu = opt("-c", -1) as i32;
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    sane_sched();
    pin(cpu);
    let ctl_path = args.iter().position(|a| a == "-C").and_then(|i| args.get(i + 1)).map_or("/run/piiod.ctl", |s| s.as_str());
    let iio = libiio::Iio::open().expect("libiio local context");
    eprintln!("piiod: libiio {} context, {} bytes of XML", iio.version.trim(), iio.xml.len());
    let hub: &'static ctl::Hub = Box::leak(Box::new(ctl::Hub::new(iio)));
    let fport = opt("-f", port as i64 + 2) as u16;
    let ls = TcpListener::bind(("0.0.0.0", port)).expect("bind");
    let fl = TcpListener::bind(("0.0.0.0", fport)).expect("bind fast port");
    FAST_PORT.store(fport, Ordering::Relaxed);
    eprintln!("piiod: iiod protocol on :{port}, fast streams on :{fport}");
    if ctl_path != "none" {
        match ctl::serve(hub, ctl_path) {
            Ok(()) => eprintln!("piiod: control socket {ctl_path}"),
            Err(e) => eprintln!("piiod: no control socket {ctl_path}: {e}"),
        }
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    std::thread::spawn(move || {
        for s in fl.incoming().flatten() {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let _c = hub.client();
                pin(cpu);
                fast::session(hub, id, s);
            });
        }
    });
    for s in ls.incoming().flatten() {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let _c = hub.client();
            pin(cpu);
            compat::Session::new(hub, id, s).run();
        });
    }
}
