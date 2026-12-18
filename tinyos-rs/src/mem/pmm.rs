//! Physical page frame allocator backed by a bitmap covering up to 4 GiB.

use crate::arch::{PHYS_MAP_MAX, PAGE_SHIFT, PAGE_SIZE};
use crate::mem::{align_down, align_up, phys_to_virt};
use crate::sync::SpinLock;

const MAX_PAGES: usize = (PHYS_MAP_MAX / PAGE_SIZE) as usize;
const BITMAP_WORDS: usize = MAX_PAGES / 64;

#[derive(Clone, Copy)]
pub struct PhysRegion {
    pub start: u64,
    pub end: u64,
    pub usable: bool,
}

struct PmmState {
    bitmap: [u64; BITMAP_WORDS],
    total_pages: u64,
    free_pages: u64,
    alloc_hint: u64,
}

impl PmmState {
    const fn new() -> Self {
        Self {
            bitmap: [u64::MAX; BITMAP_WORDS],
            total_pages: 0,
            free_pages: 0,
            alloc_hint: 0,
        }
    }

    #[inline]
    fn bit_test(&self, idx: u64) -> bool {
        let idx = idx as usize;
        (self.bitmap[idx / 64] >> (idx % 64)) & 1 != 0
    }

    #[inline]
    fn bit_set(&mut self, idx: u64) {
        let idx = idx as usize;
        self.bitmap[idx / 64] |= 1u64 << (idx % 64);
    }

    #[inline]
    fn bit_clear(&mut self, idx: u64) {
        let idx = idx as usize;
        self.bitmap[idx / 64] &= !(1u64 << (idx % 64));
    }

    fn free_range(&mut self, start: u64, end: u64) {
        let start = align_up(start, PAGE_SIZE);
        let end = align_down(end.min(PHYS_MAP_MAX), PAGE_SIZE);
        let mut a = start;
        while a < end {
            let idx = a >> PAGE_SHIFT;
            if self.bit_test(idx) {
                self.bit_clear(idx);
                self.free_pages += 1;
            }
            a += PAGE_SIZE;
        }
    }

    fn reserve_range(&mut self, start: u64, end: u64) {
        let start = align_down(start, PAGE_SIZE);
        let end = align_up(end.min(PHYS_MAP_MAX), PAGE_SIZE);
        let mut a = start;
        while a < end {
            let idx = a >> PAGE_SHIFT;
            if !self.bit_test(idx) {
                self.bit_set(idx);
                self.free_pages = self.free_pages.saturating_sub(1);
            }
            a += PAGE_SIZE;
        }
    }

    fn find_free_run(&self, start: u64, n: u64) -> Option<u64> {
        if n == 0 || n > self.total_pages {
            return None;
        }
        let mut i = start;
        while i + n <= self.total_pages {
            if self.bit_test(i) {
                i += 1;
                continue;
            }
            let mut j = 1u64;
            while j < n && !self.bit_test(i + j) {
                j += 1;
            }
            if j == n {
                return Some(i);
            }
            i += j;
        }
        None
    }
}

static PMM: SpinLock<PmmState> = SpinLock::new(PmmState::new());

pub fn init(
    regions: &[PhysRegion],
    max_phys: u64,
    initrd_start: u64,
    initrd_end: u64,
    mb_start: u64,
    mb_end: u64,
    boot_end: u64,
    kernel_phys_end: u64,
) {
    let max_phys = max_phys.min(PHYS_MAP_MAX);
    let mut st = PMM.lock();
    st.bitmap = [u64::MAX; BITMAP_WORDS];
    st.total_pages = max_phys / PAGE_SIZE;
    st.free_pages = 0;
    for r in regions {
        if r.usable {
            st.free_range(r.start.max(0x10_0000), r.end);
        }
    }
    st.reserve_range(0, boot_end);
    st.reserve_range(crate::arch::KERNEL_PHYS_BASE, kernel_phys_end);
    if initrd_end > initrd_start {
        st.reserve_range(initrd_start, initrd_end);
    }
    if mb_end > mb_start {
        st.reserve_range(mb_start, mb_end);
    }
    st.alloc_hint = align_up(kernel_phys_end, PAGE_SIZE) >> PAGE_SHIFT;
    if st.alloc_hint >= st.total_pages {
        st.alloc_hint = 0;
    }
}

pub fn alloc_pages(n: usize) -> u64 {
    if n == 0 {
        return 0;
    }
    let pa;
    {
        let mut st = PMM.lock();
        if (n as u64) > st.free_pages {
            return 0;
        }
        let hint = st.alloc_hint;
        let idx = match st.find_free_run(hint, n as u64) {
            Some(i) => i,
            None => match st.find_free_run(0, n as u64) {
                Some(i) => i,
                None => return 0,
            },
        };
        for i in 0..n as u64 {
            st.bit_set(idx + i);
        }
        st.free_pages -= n as u64;
        st.alloc_hint = idx + n as u64;
        if st.alloc_hint >= st.total_pages {
            st.alloc_hint = 0;
        }
        pa = idx << PAGE_SHIFT;
    }
    unsafe {
        core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, n * PAGE_SIZE as usize);
    }
    pa
}

#[inline]
pub fn alloc_page() -> u64 {
    alloc_pages(1)
}

pub fn free_pages(pa: u64, n: usize) {
    if pa == 0 || pa >= PHYS_MAP_MAX {
        return;
    }
    let mut st = PMM.lock();
    let idx = pa >> PAGE_SHIFT;
    for i in 0..n as u64 {
        if idx + i < st.total_pages && st.bit_test(idx + i) {
            st.bit_clear(idx + i);
            st.free_pages += 1;
        }
    }
    if idx < st.alloc_hint {
        st.alloc_hint = idx;
    }
}

#[inline]
pub fn free_page(pa: u64) {
    free_pages(pa, 1);
}

pub fn total_pages() -> u64 {
    PMM.lock().total_pages
}

pub fn free_count() -> u64 {
    PMM.lock().free_pages
}
