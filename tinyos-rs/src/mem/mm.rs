use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::arch::{invlpg, read_cr3, write_cr3, PAGE_SIZE, USER_MIN_ADDR, USER_MMAP_TOP, USER_TOP};
use crate::errno::*;
use crate::fs::{inode_read_at, Inode};
use crate::mem::vmm::{
    self, pt_free_user_tables, pt_lookup, pt_map_page, pt_protect_range, pt_unmap_range, PTE_ADDR_MASK,
    PTE_NX, PTE_P, PTE_PS, PTE_U, PTE_W, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use crate::mem::{align_down, align_up, pmm, phys_to_virt};
use crate::sync::SpinLock;

pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub prot: u32,
    pub is_anon: bool,
    pub inode: Option<Arc<Inode>>,
    pub pgoff: u64,
}

impl Vma {
    fn clone_with(&self) -> Vma {
        Vma {
            start: self.start,
            end: self.end,
            prot: self.prot,
            is_anon: self.is_anon,
            inode: self.inode.clone(),
            pgoff: self.pgoff,
        }
    }
}

pub struct MmState {
    pub vmas: Vec<Vma>,
    pub brk_start: u64,
    pub brk_end: u64,
    pub mmap_top: u64,
}

pub struct Mm {
    pub pml4_phys: u64,
    pub state: SpinLock<MmState>,
}

impl Mm {
    pub fn create() -> Option<Arc<Mm>> {
        let pml4_pa = pmm::alloc_page();
        if pml4_pa == 0 {
            return None;
        }
        let pdpt_pa = pmm::alloc_page();
        let pd_pa = if pdpt_pa != 0 { pmm::alloc_page() } else { 0 };
        if pdpt_pa == 0 || pd_pa == 0 {
            if pdpt_pa != 0 {
                pmm::free_page(pdpt_pa);
            }
            if pd_pa != 0 {
                pmm::free_page(pd_pa);
            }
            pmm::free_page(pml4_pa);
            return None;
        }
        let pml4 = crate::mem::phys_ptr::<u64>(pml4_pa);
        for i in 0..256usize {
            unsafe {
                *pml4.add(i) = 0;
            }
        }
        for i in 256..512usize {
            unsafe {
                *pml4.add(i) = vmm::kernel_pml4_entry(i);
            }
        }
        unsafe {
            *pml4.add(0) = pdpt_pa | PTE_P | PTE_W | PTE_U;
            let pdpt = crate::mem::phys_ptr::<u64>(pdpt_pa);
            *pdpt.add(0) = pd_pa | PTE_P | PTE_W | PTE_U;
            let pd = crate::mem::phys_ptr::<u64>(pd_pa);
            *pd.add(0) = vmm::kernel_pd0();
        }
        Some(Arc::new(Mm {
            pml4_phys: pml4_pa,
            state: SpinLock::new(MmState {
                vmas: Vec::new(),
                brk_start: 0,
                brk_end: 0,
                mmap_top: USER_MMAP_TOP,
            }),
        }))
    }

    fn flush_tlb_if_current(&self) {
        if (read_cr3() & PTE_ADDR_MASK) == self.pml4_phys {
            write_cr3(self.pml4_phys);
        }
    }

    pub fn add_vma(
        &self,
        start: u64,
        end: u64,
        prot: u32,
        is_anon: bool,
        inode: Option<Arc<Inode>>,
        pgoff: u64,
    ) -> Result<(), i32> {
        if start >= end {
            return Err(EINVAL);
        }
        let mut st = self.state.lock();
        let pos = st.vmas.iter().position(|v| v.start >= start).unwrap_or(st.vmas.len());
        st.vmas.insert(
            pos,
            Vma { start, end, prot, is_anon, inode, pgoff },
        );
        Ok(())
    }

    pub fn find_vma_bounds(&self, addr: u64) -> Option<(u64, u64, u32, bool, Option<Arc<Inode>>, u64)> {
        let st = self.state.lock();
        st.vmas.iter().find(|v| addr >= v.start && addr < v.end).map(|v| {
            (v.start, v.end, v.prot, v.is_anon, v.inode.clone(), v.pgoff)
        })
    }

    pub fn unmap_range(&self, start: u64, end: u64) -> Result<(), i32> {
        let start = align_down(start, PAGE_SIZE);
        let end = align_up(end, PAGE_SIZE);
        {
            let mut st = self.state.lock();
            if start < end {
                for v in st.vmas.iter() {
                    let os = v.start.max(start);
                    let oe = v.end.min(end);
                    if os < oe {
                        pt_unmap_range(self.pml4_phys, os, oe);
                    }
                }
                let old = core::mem::replace(&mut st.vmas, Vec::new());
                let mut newv = Vec::with_capacity(old.len() + 1);
                for v in old {
                    if v.end <= start || v.start >= end {
                        newv.push(v);
                        continue;
                    }
                    let os = v.start.max(start);
                    let oe = v.end.min(end);
                    if os > v.start && oe < v.end {
                        let mut right = v.clone_with();
                        right.start = oe;
                        if !v.is_anon {
                            right.pgoff += (oe - v.start) / PAGE_SIZE;
                        }
                        let mut left = v;
                        left.end = os;
                        newv.push(left);
                        newv.push(right);
                    } else if os > v.start {
                        let mut left = v;
                        left.end = os;
                        newv.push(left);
                    } else if oe < v.end {
                        let old_start = v.start;
                        let mut right = v;
                        right.start = oe;
                        if !right.is_anon {
                            right.pgoff += (oe - old_start) / PAGE_SIZE;
                        }
                        newv.push(right);
                    }
                }
                st.vmas = newv;
            }
        }
        if start < end {
            self.flush_tlb_if_current();
        }
        Ok(())
    }

    pub fn mprotect(&self, start: u64, size: u64, prot: u32) -> Result<(), i32> {
        if size == 0 {
            return Ok(());
        }
        if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
            return Err(EINVAL);
        }
        let a0 = align_down(start, PAGE_SIZE);
        let a1 = align_up(start.checked_add(size).ok_or(ENOMEM)?, PAGE_SIZE);
        if a1 < a0 || a1 > USER_TOP {
            return Err(ENOMEM);
        }
        {
            let mut st = self.state.lock();
            let mut cursor = a0;
            for v in st.vmas.iter() {
                if cursor >= a1 {
                    break;
                }
                if v.end <= cursor {
                    continue;
                }
                if v.start > cursor {
                    return Err(ENOMEM);
                }
                if v.end > cursor {
                    cursor = v.end;
                }
            }
            if cursor < a1 {
                return Err(ENOMEM);
            }
            split_vmas_at(&mut st.vmas, a0);
            split_vmas_at(&mut st.vmas, a1);
            for v in st.vmas.iter_mut() {
                if v.start >= a0 && v.end <= a1 {
                    v.prot = prot;
                    pt_protect_range(self.pml4_phys, v.start, v.end, prot);
                }
            }
        }
        self.flush_tlb_if_current();
        Ok(())
    }

    pub fn find_free_area(&self, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let len = align_up(len, PAGE_SIZE);
        if len > USER_TOP - USER_MIN_ADDR {
            return None;
        }
        let st = self.state.lock();
        let mut top = st.mmap_top.min(USER_TOP);
        loop {
            if top < USER_MIN_ADDR + len {
                return None;
            }
            let cand = align_down(top - len, PAGE_SIZE);
            let mut moved = false;
            for v in st.vmas.iter() {
                if cand < v.end && cand + len > v.start {
                    if v.start < USER_MIN_ADDR + len {
                        return None;
                    }
                    top = v.start;
                    moved = true;
                    break;
                }
            }
            if !moved {
                return Some(cand);
            }
        }
    }

    pub fn find_free_with_state(st: &MmState, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let len = align_up(len, PAGE_SIZE);
        if len > USER_TOP - USER_MIN_ADDR {
            return None;
        }
        let mut top = st.mmap_top.min(USER_TOP);
        loop {
            if top < USER_MIN_ADDR + len {
                return None;
            }
            let cand = align_down(top - len, PAGE_SIZE);
            let mut moved = false;
            for v in st.vmas.iter() {
                if cand < v.end && cand + len > v.start {
                    if v.start < USER_MIN_ADDR + len {
                        return None;
                    }
                    top = v.start;
                    moved = true;
                    break;
                }
            }
            if !moved {
                return Some(cand);
            }
        }
    }

    pub fn ensure_page(&self, addr: u64, write: bool) -> Result<(), i32> {
        let va = align_down(addr, PAGE_SIZE);
        if va >= USER_TOP {
            return Err(EFAULT);
        }
        let mut flags = 0u64;
        let pa = pt_lookup(self.pml4_phys, va, Some(&mut flags));
        if pa != 0 {
            if flags & PTE_PS != 0 {
                return Err(EFAULT);
            }
            if write && flags & PTE_W == 0 {
                return Err(EFAULT);
            }
            return Ok(());
        }
        let st = self.state.lock();
        let v = match st.vmas.iter().find(|v| addr >= v.start && addr < v.end) {
            Some(v) => v,
            None => return Err(EFAULT),
        };
        if v.prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0 {
            return Err(EFAULT);
        }
        if write && v.prot & PROT_WRITE == 0 {
            return Err(EFAULT);
        }
        let frame = pmm::alloc_page();
        if frame == 0 {
            return Err(ENOMEM);
        }
        if !v.is_anon {
            if let Some(ino) = &v.inode {
                let pgoff = v.pgoff + (va - v.start) / PAGE_SIZE;
                let file_off = pgoff * PAGE_SIZE;
                let sz = ino.size();
                if sz > file_off {
                    let want = (sz - file_off).min(PAGE_SIZE) as usize;
                    let dst = unsafe {
                        core::slice::from_raw_parts_mut(phys_to_virt(frame) as *mut u8, want)
                    };
                    let _ = inode_read_at(ino, file_off, dst);
                }
            }
        }
        let mut pflags = PTE_P | PTE_U;
        if v.prot & PROT_WRITE != 0 {
            pflags |= PTE_W;
        }
        if v.prot & PROT_EXEC == 0 {
            pflags |= PTE_NX;
        }
        if pt_map_page(self.pml4_phys, va, frame, pflags) < 0 {
            pmm::free_page(frame);
            return Err(ENOMEM);
        }
        invlpg(va);
        Ok(())
    }

    pub fn handle_fault(&self, addr: u64, error_code: u64) -> Result<(), i32> {
        if addr >= USER_TOP {
            return Err(EFAULT);
        }
        if error_code & 1 != 0 {
            return Err(EFAULT);
        }
        let write = error_code & 2 != 0;
        let fetch = error_code & 0x10 != 0;
        let info = match self.find_vma_bounds(addr) {
            Some(v) => v,
            None => return Err(EFAULT),
        };
        let prot = info.2;
        if prot & (PROT_READ | PROT_WRITE | PROT_EXEC) == 0 {
            return Err(EFAULT);
        }
        if write && prot & PROT_WRITE == 0 {
            return Err(EFAULT);
        }
        if fetch && prot & PROT_EXEC == 0 && prot & PROT_READ == 0 {
            return Err(EFAULT);
        }
        self.ensure_page(addr, write)?;
        crate::proc::inc_min_flt();
        Ok(())
    }

    pub fn translate(&self, va: u64) -> u64 {
        pt_lookup(self.pml4_phys, va, None)
    }

    pub fn write_mm(&self, va: u64, src: &[u8]) -> Result<(), i32> {
        let mut d = va;
        let mut off = 0usize;
        while off < src.len() {
            if d >= USER_TOP {
                return Err(EFAULT);
            }
            self.ensure_page(d, true).map_err(|_| EFAULT)?;
            let pa = self.translate(d);
            if pa == 0 {
                return Err(EFAULT);
            }
            let chunk = (src.len() - off).min((PAGE_SIZE - (d & (PAGE_SIZE - 1))) as usize);
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr().add(off),
                    phys_to_virt(pa) as *mut u8,
                    chunk,
                );
            }
            d += chunk as u64;
            off += chunk;
        }
        Ok(())
    }

    pub fn ensure_phys_page(&self, va_page: u64, prot: u32) -> Result<u64, i32> {
        let mut flags = 0u64;
        let pa = pt_lookup(self.pml4_phys, va_page, Some(&mut flags));
        if pa != 0 {
            if flags & PTE_PS != 0 {
                return Err(ENOMEM);
            }
            return Ok(pa & PTE_ADDR_MASK);
        }
        let frame = pmm::alloc_page();
        if frame == 0 {
            return Err(ENOMEM);
        }
        let mut pflags = PTE_P | PTE_U;
        if prot & PROT_WRITE != 0 {
            pflags |= PTE_W;
        }
        if prot & PROT_EXEC == 0 {
            pflags |= PTE_NX;
        }
        if pt_map_page(self.pml4_phys, va_page, frame, pflags) < 0 {
            pmm::free_page(frame);
            return Err(ENOMEM);
        }
        Ok(frame)
    }

    pub fn vma_replace(&self, start: u64, end: u64, prot: u32) -> Result<(), i32> {
        let start = align_down(start, PAGE_SIZE);
        let end = align_up(end, PAGE_SIZE);
        {
            let mut st = self.state.lock();
            split_vmas_at(&mut st.vmas, start);
            split_vmas_at(&mut st.vmas, end);
            st.vmas.retain(|v| v.end <= start || v.start >= end);
            let pos = st.vmas.iter().position(|v| v.start >= start).unwrap_or(st.vmas.len());
            st.vmas.insert(
                pos,
                Vma { start, end, prot, is_anon: true, inode: None, pgoff: 0 },
            );
            pt_protect_range(self.pml4_phys, start, end, prot);
        }
        Ok(())
    }

    pub fn unmap_write_zero(&self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        let end = addr.saturating_add(len);
        pt_unmap_range(self.pml4_phys, addr, end);
        self.flush_tlb_if_current();
    }

    pub fn range_mapped(&self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        if addr & (PAGE_SIZE - 1) != 0 {
            return false;
        }
        let end = match addr.checked_add(len) {
            Some(e) if e <= USER_TOP => e,
            _ => return false,
        };
        let st = self.state.lock();
        let mut cur = addr;
        while cur < end {
            match st.vmas.iter().find(|v| cur >= v.start && cur < v.end) {
                Some(v) => cur = v.end,
                None => return false,
            }
        }
        true
    }

    pub fn fork(old: &Mm) -> Option<Arc<Mm>> {
        let nm = Self::create()?;
        {
            let old_st = old.state.lock();
            let mut new_st = nm.state.lock();
            new_st.brk_start = old_st.brk_start;
            new_st.brk_end = old_st.brk_end;
            new_st.mmap_top = old_st.mmap_top;
            for v in old_st.vmas.iter() {
                new_st.vmas.push(v.clone_with());
            }
        }
        // Copy resident user pages.
        let old_st = old.state.lock();
        for v in old_st.vmas.iter() {
            let a0 = align_up(v.start, PAGE_SIZE);
            let mut a = a0;
            while a < v.end {
                let mut flags = 0u64;
                let pa = pt_lookup(old.pml4_phys, a, Some(&mut flags));
                if pa != 0 && flags & PTE_P != 0 && flags & PTE_U != 0 && flags & PTE_PS == 0 {
                    let nf = pmm::alloc_page();
                    if nf == 0 {
                        drop(old_st);
                        return None;
                    }
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            phys_to_virt(pa & PTE_ADDR_MASK) as *const u8,
                            phys_to_virt(nf) as *mut u8,
                            PAGE_SIZE as usize,
                        );
                    }
                    let nflags = flags & (PTE_P | PTE_W | PTE_U | PTE_NX);
                    if pt_map_page(nm.pml4_phys, a, nf, nflags) < 0 {
                        pmm::free_page(nf);
                        drop(old_st);
                        return None;
                    }
                }
                a += PAGE_SIZE;
            }
        }
        Some(nm)
    }

    pub fn vsize(&self) -> u64 {
        let st = self.state.lock();
        st.vmas.iter().map(|v| v.end - v.start).sum()
    }

    pub fn vmas_info(&self) -> Vec<(u64, u64, u32)> {
        let st = self.state.lock();
        st.vmas.iter().map(|v| (v.start, v.end, v.prot)).collect()
    }
}

impl Drop for Mm {
    fn drop(&mut self) {
        if self.pml4_phys != 0 {
            pt_free_user_tables(self.pml4_phys);
            pmm::free_page(self.pml4_phys);
        }
    }
}

fn split_vmas_at(vmas: &mut Vec<Vma>, addr: u64) {
    let mut i = 0;
    while i < vmas.len() {
        if vmas[i].start < addr && vmas[i].end > addr {
            let mut right = vmas[i].clone_with();
            right.start = addr;
            if !right.is_anon {
                right.pgoff += (addr - vmas[i].start) / PAGE_SIZE;
            }
            vmas[i].end = addr;
            vmas.insert(i + 1, right);
            return;
        }
        if vmas[i].start >= addr {
            return;
        }
        i += 1;
    }
}

// ======================= user memory access =======================

pub fn copy_to_user(addr: u64, data: &[u8]) -> Result<(), i32> {
    let mm = crate::proc::current_mm().ok_or(EFAULT)?;
    let mut d = addr;
    let mut off = 0usize;
    while off < data.len() {
        if d >= USER_TOP {
            return Err(EFAULT);
        }
        mm.ensure_page(d, true).map_err(|_| EFAULT)?;
        let pa = mm.translate(d);
        if pa == 0 {
            return Err(EFAULT);
        }
        let chunk = (data.len() - off).min((PAGE_SIZE - (d & (PAGE_SIZE - 1))) as usize);
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr().add(off),
                phys_to_virt(pa) as *mut u8,
                chunk,
            );
        }
        d += chunk as u64;
        off += chunk;
    }
    Ok(())
}

pub fn copy_from_user(addr: u64, out: &mut [u8]) -> Result<(), i32> {
    let mm = crate::proc::current_mm().ok_or(EFAULT)?;
    let mut s = addr;
    let mut off = 0usize;
    while off < out.len() {
        if s >= USER_TOP {
            return Err(EFAULT);
        }
        mm.ensure_page(s, false).map_err(|_| EFAULT)?;
        let pa = mm.translate(s);
        if pa == 0 {
            return Err(EFAULT);
        }
        let chunk = (out.len() - off).min((PAGE_SIZE - (s & (PAGE_SIZE - 1))) as usize);
        unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(pa) as *const u8,
                out.as_mut_ptr().add(off),
                chunk,
            );
        }
        s += chunk as u64;
        off += chunk;
    }
    Ok(())
}

pub fn copy_str_from_user(addr: u64, max: usize) -> Result<String, i32> {
    if max == 0 || addr == 0 {
        return Err(EINVAL);
    }
    let mut bytes: Vec<u8> = Vec::new();
    for i in 0..max {
        let mut b = [0u8; 1];
        copy_from_user(addr + i as u64, &mut b)?;
        if b[0] == 0 {
            let s = String::from_utf8_lossy(&bytes).into_owned();
            return Ok(s);
        }
        if i + 1 >= max {
            return Err(ENAMETOOLONG);
        }
        bytes.push(b[0]);
    }
    Err(ENAMETOOLONG)
}

pub fn copy_to_user_value<T: Copy>(addr: u64, val: &T) -> Result<(), i32> {
    let bytes = unsafe {
        core::slice::from_raw_parts(val as *const T as *const u8, core::mem::size_of::<T>())
    };
    copy_to_user(addr, bytes)
}

pub fn copy_from_user_value<T: Copy>(addr: u64, val: &mut T) -> Result<(), i32> {
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(val as *mut T as *mut u8, core::mem::size_of::<T>())
    };
    copy_from_user(addr, bytes)
}

pub fn fill_user_zero(addr: u64, len: usize) -> Result<(), i32> {
    let buf = [0u8; 512];
    let mut off = 0usize;
    while off < len {
        let n = (len - off).min(buf.len());
        copy_to_user(addr + off as u64, &buf[..n])?;
        off += n;
    }
    Ok(())
}
