//! Kernel and user page tables.

use crate::arch::{
    write_cr3, KERNEL_MAP_SIZE, KERNEL_PHYS_BASE, PAGE_SIZE, PHYS_MAP_MAX, USER_TOP,
};
use crate::mem::{align_down, align_up, phys_ptr, virt_to_phys, pmm};

pub const PTE_P: u64 = 0x001;
pub const PTE_W: u64 = 0x002;
pub const PTE_U: u64 = 0x004;
pub const PTE_PWT: u64 = 0x008;
pub const PTE_PCD: u64 = 0x010;
pub const PTE_A: u64 = 0x020;
pub const PTE_D: u64 = 0x040;
pub const PTE_PS: u64 = 0x080;
pub const PTE_G: u64 = 0x100;
pub const PTE_NX: u64 = 1u64 << 63;
pub const PTE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;

#[repr(C, align(4096))]
pub struct PageTable(pub [u64; 512]);

impl PageTable {
    const fn zero() -> Self {
        Self([0; 512])
    }
}

static mut KERNEL_PML4: PageTable = PageTable::zero();
static mut KERNEL_PDPT: PageTable = PageTable::zero();
static mut KERNEL_PD: PageTable = PageTable::zero();
static mut KERNEL_PDPT_HIGH: PageTable = PageTable::zero();
static mut KERNEL_PD_HIGH: PageTable = PageTable::zero();
static mut PHYSMAP_PDPT: PageTable = PageTable::zero();
static mut PHYSMAP_PD: [PageTable; 4] = [PageTable::zero(), PageTable::zero(), PageTable::zero(), PageTable::zero()];
static mut KERNEL_PML4_PHYS: u64 = 0;

pub fn init(max_phys: u64) {
    let max_phys = max_phys.min(PHYS_MAP_MAX);
    unsafe {
        (*core::ptr::addr_of_mut!(KERNEL_PML4)).0 = [0; 512];
        (*core::ptr::addr_of_mut!(KERNEL_PDPT)).0 = [0; 512];
        (*core::ptr::addr_of_mut!(KERNEL_PD)).0 = [0; 512];
        (*core::ptr::addr_of_mut!(KERNEL_PDPT_HIGH)).0 = [0; 512];
        (*core::ptr::addr_of_mut!(KERNEL_PD_HIGH)).0 = [0; 512];
        (*core::ptr::addr_of_mut!(PHYSMAP_PDPT)).0 = [0; 512];

        (*core::ptr::addr_of_mut!(KERNEL_PD)).0[0] = PTE_P | PTE_W | PTE_PS;
        let kpd_pa = virt_to_phys(core::ptr::addr_of!(KERNEL_PD) as u64);
        let kpdpt_pa = virt_to_phys(core::ptr::addr_of!(KERNEL_PDPT) as u64);
        (*core::ptr::addr_of_mut!(KERNEL_PDPT)).0[0] = kpd_pa | PTE_P | PTE_W;
        (*core::ptr::addr_of_mut!(KERNEL_PML4)).0[0] = kpdpt_pa | PTE_P | PTE_W;

        let kpd_high = core::ptr::addr_of_mut!(KERNEL_PD_HIGH);
        let count = KERNEL_MAP_SIZE / 0x20_0000;
        for i in 0..count as usize {
            (*kpd_high).0[i] = (KERNEL_PHYS_BASE + (i as u64) * 0x20_0000) | PTE_P | PTE_W | PTE_PS;
        }
        let kpd_high_pa = virt_to_phys(kpd_high as u64);
        let kpdpt_high = core::ptr::addr_of_mut!(KERNEL_PDPT_HIGH);
        (*kpdpt_high).0[510] = kpd_high_pa | PTE_P | PTE_W;
        let kpdpt_high_pa = virt_to_phys(kpdpt_high as u64);
        (*core::ptr::addr_of_mut!(KERNEL_PML4)).0[511] = kpdpt_high_pa | PTE_P | PTE_W;

        // Physical memory map: cover the entire 4 GiB window with 2 MiB pages.
        let pdpt = core::ptr::addr_of_mut!(PHYSMAP_PDPT);
        let pds = core::ptr::addr_of_mut!(PHYSMAP_PD);
        for p in 0..4usize {
            let pd = &mut (*pds)[p];
            pd.0 = [0; 512];
            for j in 0..512usize {
                let pa = ((p as u64) << 30) + ((j as u64) << 21);
                let mut flags = PTE_P | PTE_W | PTE_PS;
                if pa >= 0xC000_0000 {
                    flags |= PTE_PCD | PTE_PWT;
                }
                pd.0[j] = pa | flags;
            }
            let pd_pa = virt_to_phys(pd as *const PageTable as u64);
            (*pdpt).0[p] = pd_pa | PTE_P | PTE_W;
        }
        let pdpt_pa = virt_to_phys(pdpt as u64);
        (*core::ptr::addr_of_mut!(KERNEL_PML4)).0[256] = pdpt_pa | PTE_P | PTE_W;
        let pml4_pa = virt_to_phys(core::ptr::addr_of!(KERNEL_PML4) as u64);
        KERNEL_PML4_PHYS = pml4_pa;
        write_cr3(pml4_pa);
    }
    let _ = max_phys;
}

pub fn load_kernel() {
    unsafe {
        write_cr3(KERNEL_PML4_PHYS);
    }
}

pub fn kernel_pml4_phys() -> u64 {
    unsafe { KERNEL_PML4_PHYS }
}

pub fn kernel_pml4_entry(i: usize) -> u64 {
    unsafe { (*core::ptr::addr_of!(KERNEL_PML4)).0[i] }
}

pub fn kernel_pd0() -> u64 {
    unsafe { (*core::ptr::addr_of!(KERNEL_PD)).0[0] }
}

struct Walk {
    pte: *mut u64,
    large: bool,
}

unsafe fn pt_walk_ex(pml4_phys: u64, va: u64, create: bool) -> Option<Walk> {
    let pml4 = phys_ptr::<u64>(pml4_phys & PTE_ADDR_MASK);
    let i4 = ((va >> 39) & 0x1FF) as usize;
    let e4 = unsafe { *pml4.add(i4) };
    let next4;
    if e4 & PTE_P == 0 {
        if !create {
            return None;
        }
        let pa = pmm::alloc_page();
        if pa == 0 {
            return None;
        }
        unsafe {
            *pml4.add(i4) = pa | PTE_P | PTE_W | PTE_U;
        }
        next4 = pa;
    } else {
        next4 = e4 & PTE_ADDR_MASK;
    }
    if e4 & PTE_PS != 0 {
        return Some(Walk { pte: unsafe { pml4.add(i4) }, large: true });
    }
    let pdpt = phys_ptr::<u64>(next4);
    let i3 = ((va >> 30) & 0x1FF) as usize;
    let mut e3 = unsafe { *pdpt.add(i3) };
    if e3 & PTE_P == 0 {
        if !create {
            return None;
        }
        let pa = pmm::alloc_page();
        if pa == 0 {
            return None;
        }
        unsafe {
            *pdpt.add(i3) = pa | PTE_P | PTE_W | PTE_U;
        }
        e3 = pa;
    }
    if e3 & PTE_PS != 0 {
        return Some(Walk { pte: unsafe { pdpt.add(i3) }, large: true });
    }
    let pd = phys_ptr::<u64>(e3 & PTE_ADDR_MASK);
    let i2 = ((va >> 21) & 0x1FF) as usize;
    let mut e2 = unsafe { *pd.add(i2) };
    if e2 & PTE_P == 0 {
        if !create {
            return None;
        }
        let pa = pmm::alloc_page();
        if pa == 0 {
            return None;
        }
        unsafe {
            *pd.add(i2) = pa | PTE_P | PTE_W | PTE_U;
        }
        e2 = pa;
    }
    if e2 & PTE_PS != 0 {
        return Some(Walk { pte: unsafe { pd.add(i2) }, large: true });
    }
    let pt = phys_ptr::<u64>(e2 & PTE_ADDR_MASK);
    let i1 = ((va >> 12) & 0x1FF) as usize;
    Some(Walk { pte: unsafe { pt.add(i1) }, large: false })
}

pub fn pt_walk(pml4_phys: u64, va: u64, create: bool) -> *mut u64 {
    unsafe { pt_walk_ex(pml4_phys, va, create).map(|w| w.pte).unwrap_or(core::ptr::null_mut()) }
}

pub fn pt_lookup(pml4_phys: u64, va: u64, out_flags: Option<&mut u64>) -> u64 {
    let walk = match unsafe { pt_walk_ex(pml4_phys, va, false) } {
        Some(w) => w,
        None => return 0,
    };
    let pte = unsafe { *walk.pte };
    if pte & PTE_P == 0 {
        return 0;
    }
    if let Some(f) = out_flags {
        *f = pte & !PTE_ADDR_MASK;
    }
    if walk.large {
        (pte & 0x000F_FFFF_FFE0_0000) | (va & 0x1F_FFFF)
    } else {
        (pte & PTE_ADDR_MASK) | (va & 0xFFF)
    }
}

pub fn pt_map_page(pml4_phys: u64, va: u64, pa: u64, flags: u64) -> i32 {
    let pte = pt_walk(pml4_phys, va, true);
    if pte.is_null() {
        return -1;
    }
    unsafe {
        *pte = (pa & PTE_ADDR_MASK) | flags | PTE_P;
    }
    0
}

pub fn pt_unmap_page(pml4_phys: u64, va: u64, free_frame: bool) {
    let walk = match unsafe { pt_walk_ex(pml4_phys, va, false) } {
        Some(w) if !w.large => w,
        _ => return,
    };
    let pte = unsafe { *walk.pte };
    if pte & PTE_P == 0 {
        return;
    }
    if free_frame {
        pmm::free_page(pte & PTE_ADDR_MASK);
    }
    unsafe {
        *walk.pte = 0;
    }
}

pub fn pt_free_user_tables(pml4_phys: u64) {
    let pml4_phys = pml4_phys & PTE_ADDR_MASK;
    let pml4 = phys_ptr::<u64>(pml4_phys);
    for i4 in 0..256usize {
        let e4 = unsafe { *pml4.add(i4) };
        if e4 & PTE_P == 0 {
            continue;
        }
        let pdpt = phys_ptr::<u64>(e4 & PTE_ADDR_MASK);
        for i3 in 0..512usize {
            let e3 = unsafe { *pdpt.add(i3) };
            if e3 & PTE_P == 0 {
                continue;
            }
            let pd = phys_ptr::<u64>(e3 & PTE_ADDR_MASK);
            for i2 in 0..512usize {
                let e2 = unsafe { *pd.add(i2) };
                if e2 & PTE_P == 0 || e2 & PTE_PS != 0 {
                    continue;
                }
                let pt = phys_ptr::<u64>(e2 & PTE_ADDR_MASK);
                for i1 in 0..512usize {
                    let e1 = unsafe { *pt.add(i1) };
                    if e1 & PTE_ADDR_MASK != 0 {
                        pmm::free_page(e1 & PTE_ADDR_MASK);
                    }
                }
                pmm::free_page(e2 & PTE_ADDR_MASK);
            }
            pmm::free_page(e3 & PTE_ADDR_MASK);
        }
        pmm::free_page(e4 & PTE_ADDR_MASK);
    }
    unsafe {
        *pml4 = 0;
    }
}

pub fn pt_unmap_range(pml4_phys: u64, start: u64, end: u64) {
    let mut start = align_down(start, PAGE_SIZE);
    let end = align_up(end, PAGE_SIZE);
    if end <= start || end > USER_TOP {
        return;
    }
    if start < PAGE_SIZE {
        start = PAGE_SIZE;
    }
    if start >= end {
        return;
    }
    let pml4 = phys_ptr::<u64>(pml4_phys & PTE_ADDR_MASK);
    let i4s = ((start >> 39) & 0x1FF) as usize;
    let i4e = (((end - 1) >> 39) & 0x1FF) as usize;
    for i4 in i4s..=i4e {
        let e4 = unsafe { *pml4.add(i4) };
        if e4 & PTE_P == 0 || e4 & PTE_PS != 0 {
            continue;
        }
        let pdpt = phys_ptr::<u64>(e4 & PTE_ADDR_MASK);
        let i3s = if i4 == i4s { ((start >> 30) & 0x1FF) as usize } else { 0 };
        let i3e = if i4 == i4e { (((end - 1) >> 30) & 0x1FF) as usize } else { 511 };
        for i3 in i3s..=i3e {
            let e3 = unsafe { *pdpt.add(i3) };
            if e3 & PTE_P == 0 || e3 & PTE_PS != 0 {
                continue;
            }
            let pd = phys_ptr::<u64>(e3 & PTE_ADDR_MASK);
            let i2s = if i3 == i3s { ((start >> 21) & 0x1FF) as usize } else { 0 };
            let i2e = if i3 == i3e { (((end - 1) >> 21) & 0x1FF) as usize } else { 511 };
            for i2 in i2s..=i2e {
                let e2 = unsafe { *pd.add(i2) };
                if e2 & PTE_P == 0 || e2 & PTE_PS != 0 {
                    continue;
                }
                let pt = phys_ptr::<u64>(e2 & PTE_ADDR_MASK);
                let i1s = if i2 == i2s { ((start >> 12) & 0x1FF) as usize } else { 0 };
                let i1e = if i2 == i2e { (((end - 1) >> 12) & 0x1FF) as usize } else { 511 };
                for i1 in i1s..=i1e {
                    let e1 = unsafe { *pt.add(i1) };
                    let pa = e1 & PTE_ADDR_MASK;
                    if pa != 0 {
                        pmm::free_page(pa);
                        unsafe {
                            *pt.add(i1) = 0;
                        }
                    }
                }
            }
        }
    }
}

pub fn pt_protect_range(pml4_phys: u64, start: u64, end: u64, prot: u32) {
    let start = align_down(start, PAGE_SIZE);
    let end = align_up(end, PAGE_SIZE);
    if end <= start || end > USER_TOP {
        return;
    }
    let mut base_flags = PTE_U;
    if prot & PROT_WRITE != 0 {
        base_flags |= PTE_W;
    }
    if prot & PROT_EXEC == 0 {
        base_flags |= PTE_NX;
    }
    let pml4 = phys_ptr::<u64>(pml4_phys & PTE_ADDR_MASK);
    let i4s = ((start >> 39) & 0x1FF) as usize;
    let i4e = (((end - 1) >> 39) & 0x1FF) as usize;
    for i4 in i4s..=i4e {
        let e4 = unsafe { *pml4.add(i4) };
        if e4 & PTE_P == 0 || e4 & PTE_PS != 0 {
            continue;
        }
        let pdpt = phys_ptr::<u64>(e4 & PTE_ADDR_MASK);
        let i3s = if i4 == i4s { ((start >> 30) & 0x1FF) as usize } else { 0 };
        let i3e = if i4 == i4e { (((end - 1) >> 30) & 0x1FF) as usize } else { 511 };
        for i3 in i3s..=i3e {
            let e3 = unsafe { *pdpt.add(i3) };
            if e3 & PTE_P == 0 || e3 & PTE_PS != 0 {
                continue;
            }
            let pd = phys_ptr::<u64>(e3 & PTE_ADDR_MASK);
            let i2s = if i3 == i3s { ((start >> 21) & 0x1FF) as usize } else { 0 };
            let i2e = if i3 == i3e { (((end - 1) >> 21) & 0x1FF) as usize } else { 511 };
            for i2 in i2s..=i2e {
                let e2 = unsafe { *pd.add(i2) };
                if e2 & PTE_P == 0 || e2 & PTE_PS != 0 {
                    continue;
                }
                let pt = phys_ptr::<u64>(e2 & PTE_ADDR_MASK);
                let i1s = if i2 == i2s { ((start >> 12) & 0x1FF) as usize } else { 0 };
                let i1e = if i2 == i2e { (((end - 1) >> 12) & 0x1FF) as usize } else { 511 };
                for i1 in i1s..=i1e {
                    let e1 = unsafe { *pt.add(i1) };
                    let pa = e1 & PTE_ADDR_MASK;
                    if pa == 0 {
                        continue;
                    }
                    let mut pfl = PTE_P | base_flags;
                    if prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0 {
                        pfl &= !PTE_P;
                    }
                    unsafe {
                        *pt.add(i1) = pa | pfl;
                    }
                }
            }
        }
    }
}
