use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use crate::arch::{USER_MIN_ADDR, USER_TOP};
use crate::errno::*;
use crate::fs::{inode_read_at, root_inode, vfs_lookup, Inode};
use crate::mem::mm::Mm;
use crate::mem::vmm::{PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::mem::{align_down, align_up, phys_to_virt};

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const MAX_PHDRS: usize = 128;
const PAGE_SIZE_U: u64 = 4096;

#[derive(Clone, Copy, Default)]
pub struct ElfInfo {
    pub entry: u64,
    pub phdr: u64,
    pub phent: u64,
    pub phnum: u64,
    pub brk_start: u64,
    pub load_bias: u64,
    pub interp_base: u64,
    pub start: u64,
}

fn rd16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn rd64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn inode_read_all(inode: &Arc<Inode>, off: u64, buf: &mut [u8]) -> Result<(), i32> {
    if off.checked_add(buf.len() as u64).map_or(true, |e| e > inode.size()) {
        return Err(ENOEXEC);
    }
    let r = inode_read_at(inode, off, buf)?;
    if r != buf.len() {
        return Err(EIO);
    }
    Ok(())
}

struct Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
}

fn parse_phdr(b: &[u8]) -> Phdr {
    Phdr {
        p_type: rd32(b, 0),
        p_flags: rd32(b, 4),
        p_offset: rd64(b, 8),
        p_vaddr: rd64(b, 16),
        p_filesz: rd64(b, 32),
        p_memsz: rd64(b, 40),
    }
}

fn map_elf(
    mm: &Arc<Mm>,
    inode: &Arc<Inode>,
    choose_bias: bool,
    want_interp: bool,
) -> Result<(ElfInfo, Option<String>), i32> {
    let mut eh = [0u8; 64];
    inode_read_all(inode, 0, &mut eh)?;
    if &eh[0..4] != b"\x7fELF" {
        return Err(ENOEXEC);
    }
    if eh[4] != 2 || eh[5] != 1 {
        return Err(ENOEXEC);
    }
    let e_type = rd16(&eh, 16);
    let e_machine = rd16(&eh, 18);
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(ENOEXEC);
    }
    if e_machine != EM_X86_64 {
        return Err(ENOEXEC);
    }
    let e_entry = rd64(&eh, 24);
    let e_phoff = rd64(&eh, 32);
    let e_phentsize = rd16(&eh, 54);
    let e_phnum = rd16(&eh, 56);
    if (e_phentsize as usize) < 56 || e_phnum == 0 || e_phnum as usize > MAX_PHDRS {
        return Err(ENOEXEC);
    }
    let ph_bytes = (e_phnum as u64).checked_mul(e_phentsize as u64).ok_or(ENOEXEC)?;
    if e_phoff.checked_add(ph_bytes).map_or(true, |e| e > inode.size()) {
        return Err(ENOEXEC);
    }
    let mut raw = vec![0u8; ph_bytes as usize];
    inode_read_all(inode, e_phoff, &mut raw).map_err(|_| ENOEXEC)?;
    let mut phs: alloc::vec::Vec<Phdr> = alloc::vec::Vec::with_capacity(e_phnum as usize);
    for i in 0..e_phnum as usize {
        let off = i * e_phentsize as usize;
        phs.push(parse_phdr(&raw[off..off + 56]));
    }

    let mut min_start = u64::MAX;
    let mut max_end = 0u64;
    let mut interp_found: Option<String> = None;
    let mut first_load_idx: Option<usize> = None;
    for (i, ph) in phs.iter().enumerate() {
        if ph.p_type == PT_INTERP && want_interp && interp_found.is_none() {
            let n = ph.p_filesz.min(255);
            if n > 0 && ph.p_offset.checked_add(n).map_or(false, |e| e <= inode.size()) {
                let mut buf = vec![0u8; n as usize];
                if inode_read_at(inode, ph.p_offset, &mut buf).is_ok() {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    interp_found = Some(String::from_utf8_lossy(&buf[..end]).into_owned());
                }
            }
        }
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        if ph.p_filesz > ph.p_memsz {
            return Err(ENOEXEC);
        }
        if first_load_idx.is_none() {
            first_load_idx = Some(i);
        }
        let s = align_down(ph.p_vaddr, PAGE_SIZE_U);
        let e = align_up(ph.p_vaddr.checked_add(ph.p_memsz).ok_or(ENOEXEC)?, PAGE_SIZE_U);
        if e <= s || e < ph.p_vaddr {
            return Err(ENOEXEC);
        }
        if s < min_start {
            min_start = s;
        }
        if e > max_end {
            max_end = e;
        }
    }
    if max_end == 0 || min_start == u64::MAX {
        return Err(ENOEXEC);
    }

    let bias = if e_type == ET_DYN {
        if choose_bias {
            let span = max_end - min_start;
            let where_ = mm.find_free_area(span).ok_or(ENOMEM)?;
            where_.checked_sub(min_start).ok_or(ENOMEM)?
        } else {
            let b = 0x4000_0000u64;
            if b.checked_add(min_start).map_or(true, |v| v < USER_MIN_ADDR) {
                return Err(ENOEXEC);
            }
            b
        }
    } else {
        if min_start < USER_MIN_ADDR {
            return Err(ENOEXEC);
        }
        0
    };

    let mut phdr_vaddr = 0u64;
    let mut have_phdr = false;
    for ph in phs.iter() {
        if ph.p_type == PT_PHDR {
            phdr_vaddr = bias.wrapping_add(ph.p_vaddr);
            have_phdr = true;
            break;
        }
    }
    if !have_phdr {
        if let Some(idx) = first_load_idx {
            let ph = &phs[idx];
            if ph.p_offset <= e_phoff
                && e_phoff + ph_bytes <= ph.p_offset + ph.p_filesz
            {
                phdr_vaddr = bias + ph.p_vaddr + (e_phoff - ph.p_offset);
                have_phdr = true;
            }
        }
    }
    let _ = have_phdr;

    for ph in phs.iter() {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let vaddr = bias.checked_add(ph.p_vaddr).ok_or(ENOEXEC)?;
        if vaddr < ph.p_vaddr {
            return Err(ENOEXEC);
        }
        let seg_start = align_down(vaddr, PAGE_SIZE_U);
        let seg_end = align_up(vaddr.checked_add(ph.p_memsz).ok_or(ENOEXEC)?, PAGE_SIZE_U);
        if seg_end <= seg_start || seg_end > USER_TOP || seg_start < USER_MIN_ADDR {
            return Err(ENOEXEC);
        }
        let mut prot = 0u32;
        if ph.p_flags & PF_R != 0 {
            prot |= PROT_READ;
        }
        if ph.p_flags & PF_W != 0 {
            prot |= PROT_WRITE;
        }
        if ph.p_flags & PF_X != 0 {
            prot |= PROT_EXEC;
        }
        let file_end = vaddr.checked_add(ph.p_filesz).ok_or(ENOEXEC)?;
        let mut page = seg_start;
        while page < seg_end {
            let frame = mm.ensure_phys_page(page, prot)?;
            let kp = phys_to_virt(frame) as *mut u8;
            let cs = page.max(vaddr);
            let ce = (page + PAGE_SIZE_U).min(file_end);
            if ce > cs {
                let foff = ph.p_offset + (cs - vaddr);
                let len = (ce - cs) as usize;
                let dst = unsafe { core::slice::from_raw_parts_mut(kp.add((cs - page) as usize), len) };
                if inode_read_at(inode, foff, dst)? != len {
                    return Err(EIO);
                }
            }
            let zs = page.max(file_end);
            let ze = (page + PAGE_SIZE_U).min(vaddr + ph.p_memsz);
            if ze > zs {
                unsafe {
                    core::ptr::write_bytes(kp.add((zs - page) as usize), 0, (ze - zs) as usize);
                }
            }
            page += PAGE_SIZE_U;
        }
        mm.vma_replace(seg_start, seg_end, prot)?;
    }

    let info = ElfInfo {
        entry: bias + e_entry,
        phdr: phdr_vaddr,
        phent: e_phentsize as u64,
        phnum: e_phnum as u64,
        brk_start: align_up(max_end + bias, PAGE_SIZE_U),
        load_bias: bias,
        interp_base: 0,
        start: bias + e_entry,
    };
    Ok((info, interp_found))
}

pub fn elf_load(mm: &Arc<Mm>, inode: &Arc<Inode>) -> Result<ElfInfo, i32> {
    let (mut info, interp) = map_elf(mm, inode, true, true)?;
    {
        let mut st = mm.state.lock();
        st.brk_start = info.brk_start;
        st.brk_end = info.brk_start;
    }
    if let Some(path) = interp {
        if !path.is_empty() {
            let root = root_inode();
            let ii = match vfs_lookup(&root, &path, true) {
                Ok(i) => i,
                Err(e) => {
                    crate::kprintln!("[elf] cannot find interpreter '{}' ({})", path, e);
                    return Err(e);
                }
            };
            let (iinfo, _) = match map_elf(mm, &ii, false, false) {
                Ok(v) => v,
                Err(e) => {
                    crate::kprintln!("[elf] failed to load interpreter '{}': {}", path, e);
                    return Err(e);
                }
            };
            info.interp_base = iinfo.load_bias;
            info.start = iinfo.entry;
        }
    }
    Ok(info)
}
