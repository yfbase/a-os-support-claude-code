//! Minimal spin lock that disables interrupts while held.
//! TinyOS is single-CPU and non-preemptive in kernel mode, so this both protects
//! data and prevents an IRQ handler from re-entering a critical section.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static NEXT_CHANNEL: AtomicU64 = AtomicU64::new(1);

/// Allocate a globally unique sleep/wakeup channel identifier.
pub fn alloc_channel() -> u64 {
    NEXT_CHANNEL.fetch_add(1, Ordering::Relaxed)
}

#[inline]
fn irq_disable_save() -> u64 {
    let flags: u64;
    unsafe {
        core::arch::asm!(
            "pushfq",
            "pop {0}",
            "cli",
            out(reg) flags,
            options(nomem, preserves_flags)
        );
    }
    flags
}

#[inline]
fn irq_restore(flags: u64) {
    unsafe {
        core::arch::asm!(
            "push {0}",
            "popfq",
            in(reg) flags,
            options(nomem)
        );
    }
}

pub struct SpinLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    flags: u64,
}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let flags = irq_disable_save();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        SpinLockGuard { lock: self, flags }
    }

    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let flags = irq_disable_save();
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(SpinLockGuard { lock: self, flags })
        } else {
            irq_restore(flags);
            None
        }
    }
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        irq_restore(self.flags);
    }
}
