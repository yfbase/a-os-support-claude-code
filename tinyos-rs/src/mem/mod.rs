pub mod pmm;
pub mod vmm;
pub mod heap;
pub mod mm;

use crate::arch::{KERNEL_PHYS_BASE, KERNEL_VIRT_BASE, PAGE_SHIFT, PAGE_SIZE, PHYS_MAP_BASE, PHYS_MAP_MAX};

pub const fn align_up(x: u64, a: u64) -> u64 {
    (x + a - 1) & !(a - 1)
}

pub const fn align_down(x: u64, a: u64) -> u64 {
    x & !(a - 1)
}

#[allow(dead_code)]
pub const fn align_up_usize(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

#[inline]
pub fn phys_to_virt(pa: u64) -> u64 {
    PHYS_MAP_BASE + pa
}

#[inline]
pub fn phys_ptr<T>(pa: u64) -> *mut T {
    phys_to_virt(pa) as *mut T
}

#[inline]
pub fn virt_to_phys(va: u64) -> u64 {
    if va >= KERNEL_VIRT_BASE {
        va - KERNEL_VIRT_BASE + KERNEL_PHYS_BASE
    } else if va >= PHYS_MAP_BASE && va < PHYS_MAP_BASE + PHYS_MAP_MAX {
        va - PHYS_MAP_BASE
    } else {
        va
    }
}

#[inline]
#[allow(dead_code)]
pub fn page_align_up(x: u64) -> u64 {
    align_up(x, PAGE_SIZE)
}

#[inline]
pub fn page_align_down(x: u64) -> u64 {
    align_down(x, PAGE_SIZE)
}

pub fn page_index(va: u64) -> u64 {
    va >> PAGE_SHIFT
}
