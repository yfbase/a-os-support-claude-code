use core::sync::atomic::{AtomicU64, Ordering};
use crate::arch::HZ;
use crate::proc::jiffies;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

static BOOT_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn set_boot_epoch(v: u64) {
    BOOT_EPOCH.store(v, Ordering::Relaxed);
}

pub fn boot_epoch() -> u64 {
    BOOT_EPOCH.load(Ordering::Relaxed)
}

pub fn time_ns_since_boot() -> u64 {
    jiffies() * (1_000_000_000 / HZ)
}

pub fn clock_monotonic() -> Timespec {
    let ns = time_ns_since_boot();
    Timespec { tv_sec: (ns / 1_000_000_000) as i64, tv_nsec: (ns % 1_000_000_000) as i64 }
}

pub fn clock_realtime() -> Timespec {
    let ns = time_ns_since_boot();
    Timespec {
        tv_sec: (boot_epoch() + ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i64,
    }
}
