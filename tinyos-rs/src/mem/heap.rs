//! Kernel slab/heap allocator.
//! Objects up to 2048 bytes are served from slab pages; larger allocations get
//! contiguous page runs from the PMM. All heap memory lives in the physmap, so
//! a pointer can be mapped back to its page metadata.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use crate::arch::PAGE_SIZE;
use crate::mem::{align_up, phys_to_virt, virt_to_phys, pmm};
use crate::sync::SpinLock;

const SLAB_MAGIC: u32 = 0x51AB_51AB;
const LARGE_MAGIC: u32 = 0x4C41_5247;
const CLASS_SIZE: [usize; 9] = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096];
const NCLASSES: usize = 8; // up to 2048
const SLAB_HDR_SIZE: usize = 64;

#[repr(C)]
struct Slab {
    magic: u32,
    class: u32,
    inuse: u32,
    total: u32,
    next: *mut Slab,
    prev: *mut Slab,
    freelist: *mut u8,
    pad: [u64; 6],
}

#[repr(C)]
struct LargeHeader {
    magic: u32,
    npages: u32,
    base_pa: u64,
    user_ptr: u64,
    pad: u64,
}

struct HeapState {
    classes: [*mut Slab; NCLASSES],
}

unsafe impl Send for HeapState {}

impl HeapState {
    const fn new() -> Self {
        Self { classes: [ptr::null_mut(); NCLASSES] }
    }

    fn class_for(size: usize, align: usize) -> Option<usize> {
        let need = size.max(align).max(16);
        let mut i = 0;
        while i < NCLASSES {
            if need <= CLASS_SIZE[i] {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    unsafe fn alloc_small(&mut self, ci: usize) -> *mut u8 {
        let mut s = self.classes[ci];
        while !s.is_null() && unsafe { (*s).freelist.is_null() } {
            s = unsafe { (*s).next };
        }
        if s.is_null() {
            let pa = pmm::alloc_page();
            if pa == 0 {
                return ptr::null_mut();
            }
            s = phys_to_virt(pa) as *mut Slab;
            let csize = CLASS_SIZE[ci];
            let start = if csize >= SLAB_HDR_SIZE { csize } else { SLAB_HDR_SIZE };
            let total = ((PAGE_SIZE as usize) - start) / csize;
            unsafe {
                (*s) = Slab {
                    magic: SLAB_MAGIC,
                    class: ci as u32,
                    inuse: 0,
                    total: total as u32,
                    next: self.classes[ci],
                    prev: ptr::null_mut(),
                    freelist: ptr::null_mut(),
                    pad: [0; 6],
                };
                if !self.classes[ci].is_null() {
                    (*self.classes[ci]).prev = s;
                }
                let base = (s as *mut u8).add(start);
                let mut i = 0;
                while i < total {
                    let obj = base.add(i * csize);
                    (*(obj as *mut *mut u8)) = (*s).freelist;
                    (*s).freelist = obj;
                    i += 1;
                }
            }
            self.classes[ci] = s;
        }
        unsafe {
            let obj = (*s).freelist;
            (*s).freelist = *(obj as *mut *mut u8);
            (*s).inuse += 1;
            obj
        }
    }

    unsafe fn alloc_large(&mut self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(1);
        let align = layout.align();
        if align <= 16 {
            let total = size + core::mem::size_of::<LargeHeader>();
            let npages = (total + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
            let pa = pmm::alloc_pages(npages);
            if pa == 0 {
                return ptr::null_mut();
            }
            let base = phys_to_virt(pa) as *mut u8;
            let hdr = base as *mut LargeHeader;
            unsafe {
                (*hdr) = LargeHeader {
                    magic: LARGE_MAGIC,
                    npages: npages as u32,
                    base_pa: pa,
                    user_ptr: 0,
                    pad: 0,
                };
            }
            return unsafe { base.add(core::mem::size_of::<LargeHeader>()) };
        }
        // Aligned large allocation: reserve room for alignment and a footer.
        let hdr_sz = core::mem::size_of::<LargeHeader>();
        let total = size + align + hdr_sz * 2;
        let npages = (total + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
        let pa = pmm::alloc_pages(npages);
        if pa == 0 {
            return ptr::null_mut();
        }
        let base = phys_to_virt(pa) as *mut u8;
        let raw = base as usize + hdr_sz;
        let aligned = align_up(raw as u64, align as u64) as usize;
        let footer = (aligned - hdr_sz) as *mut LargeHeader;
        unsafe {
            (*footer) = LargeHeader {
                magic: LARGE_MAGIC,
                npages: npages as u32,
                base_pa: pa,
                user_ptr: aligned as u64,
                pad: 1,
            };
        }
        aligned as *mut u8
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        let page = (ptr as usize & !(PAGE_SIZE as usize - 1)) as *mut Slab;
        let slab_magic = unsafe { (*page).magic };
        if slab_magic == SLAB_MAGIC {
            let ci = unsafe { (*page).class as usize };
            if ci < NCLASSES && CLASS_SIZE[ci] >= layout.size().max(layout.align()).max(16) {
                unsafe {
                    (*(ptr as *mut *mut u8)) = (*page).freelist;
                    (*page).freelist = ptr;
                    (*page).inuse = (*page).inuse.saturating_sub(1);
                    if (*page).inuse == 0 {
                        let prev = (*page).prev;
                        let next = (*page).next;
                        if !prev.is_null() {
                            (*prev).next = next;
                        } else {
                            self.classes[ci] = next;
                        }
                        if !next.is_null() {
                            (*next).prev = prev;
                        }
                        pmm::free_page(virt_to_phys(page as u64));
                    }
                }
                return;
            }
        }
        if layout.align() > 16 {
            let footer = unsafe { ptr.sub(core::mem::size_of::<LargeHeader>()) } as *mut LargeHeader;
            if unsafe { (*footer).magic } == LARGE_MAGIC && unsafe { (*footer).user_ptr } == ptr as u64 {
                let pa = unsafe { (*footer).base_pa };
                let npages = unsafe { (*footer).npages } as usize;
                pmm::free_pages(pa, npages);
                return;
            }
        }
        let hdr = page as *mut LargeHeader;
        if unsafe { (*hdr).magic } == LARGE_MAGIC {
            let pa = unsafe { (*hdr).base_pa };
            let npages = unsafe { (*hdr).npages } as usize;
            pmm::free_pages(pa, npages);
            return;
        }
        // Aligned allocation whose pointer page base isn't a slab or large header.
        let footer = unsafe { ptr.sub(core::mem::size_of::<LargeHeader>()) } as *mut LargeHeader;
        if unsafe { (*footer).magic } == LARGE_MAGIC {
            let pa = unsafe { (*footer).base_pa };
            let npages = unsafe { (*footer).npages } as usize;
            pmm::free_pages(pa, npages);
        }
    }
}

struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(1);
        let align = layout.align().max(1);
        let mut st = HEAP.lock();
        if let Some(ci) = HeapState::class_for(size, align) {
            return unsafe { st.alloc_small(ci) };
        }
        unsafe { st.alloc_large(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let mut st = HEAP.lock();
        unsafe { st.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_layout = match Layout::from_size_align(new_size, layout.align()) {
            Ok(l) => l,
            Err(_) => return ptr::null_mut(),
        };
        if layout.align() <= 16 && layout.size().max(layout.align()).max(16) <= CLASS_SIZE[NCLASSES - 1]
            && new_size.max(layout.align()).max(16) <= CLASS_SIZE[NCLASSES - 1]
        {
            // Same slab class: reuse in place.
            let old_ci = HeapState::class_for(layout.size().max(1), layout.align().max(1));
            let new_ci = HeapState::class_for(new_size.max(1), layout.align().max(1));
            if old_ci.is_some() && old_ci == new_ci {
                return ptr;
            }
        }
        let newp = unsafe { self.alloc(new_layout) };
        if newp.is_null() {
            return ptr::null_mut();
        }
        let copy_len = layout.size().min(new_size);
        unsafe {
            ptr::copy_nonoverlapping(ptr, newp, copy_len);
            self.dealloc(ptr, layout);
        }
        newp
    }
}

static HEAP: SpinLock<HeapState> = SpinLock::new(HeapState::new());
#[global_allocator]
static GLOBAL_ALLOC: KernelHeap = KernelHeap;

pub fn init() {}
