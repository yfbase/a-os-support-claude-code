use alloc::string::String;
use alloc::sync::Arc;
use crate::errno::*;
use crate::fs::{ramfs_create, ramfs_mkdir, ramfs_mknod, ramfs_set_file_data, ramfs_symlink, ramfs_unlink, root_inode, Inode};
use crate::mem::{align_up, phys_to_virt};
use crate::sysdefs::*;

fn hexval(bytes: &[u8]) -> u32 {
    let mut v = 0u32;
    for &c in bytes.iter().take(8) {
        v <<= 4;
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'a'..=b'f' => (c - b'a' + 10) as u32,
            b'A'..=b'F' => (c - b'A' + 10) as u32,
            _ => 0,
        };
        v |= d;
    }
    v
}

fn ensure_parent(root: &Arc<Inode>, path: &str) -> Option<(Arc<Inode>, String)> {
    let comps: alloc::vec::Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    if comps.is_empty() {
        return None;
    }
    let mut cur = root.clone();
    for comp in &comps[..comps.len() - 1] {
        if *comp == "." {
            continue;
        }
        let child = match cur.lookup_child(comp) {
            Some(c) => c,
            None => match ramfs_mkdir(&cur, comp, 0o755) {
                Ok(c) => c,
                Err(_) => return None,
            },
        };
        if !child.is_dir() {
            return None;
        }
        cur = child;
    }
    Some((cur, String::from(comps[comps.len() - 1])))
}

fn add_entry(root: &Arc<Inode>, name: &str, mode: u32, rdev: u32, data: &[u8]) {
    let mut clean = name.trim_start_matches('/');
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    clean = clean.trim_start_matches('/');
    if clean.is_empty() || clean == "." {
        return;
    }
    let clean = clean.trim_end_matches('/');
    if clean.is_empty() {
        return;
    }
    let (parent, base) = match ensure_parent(root, clean) {
        Some(v) => v,
        None => {
            crate::kprintln!("initramfs: cannot create parent for {}", name);
            return;
        }
    };
    if let Some(ex) = parent.lookup_child(&base) {
        let both_dir = ex.is_dir() && is_dir(mode);
        if both_dir || is_dir(mode) {
            return;
        }
        let _ = ramfs_unlink(&parent, &base);
    }
    let typ = mode & S_IFMT;
    let r = if typ == S_IFDIR {
        ramfs_mkdir(&parent, &base, mode & 0o7777).map(|_| ())
    } else if typ == S_IFREG {
        match ramfs_create(&parent, &base, mode & 0o7777) {
            Ok(ino) => {
                if !data.is_empty() {
                    ramfs_set_file_data(&ino, data);
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    } else if typ == S_IFLNK {
        let target = String::from_utf8_lossy(data);
        ramfs_symlink(&parent, &base, &target).map(|_| ())
    } else if typ == S_IFCHR || typ == S_IFIFO || typ == S_IFBLK {
        ramfs_mknod(&parent, &base, mode & (S_IFMT | 0o7777), rdev).map(|_| ())
    } else {
        Err(EINVAL)
    };
    if let Err(e) = r {
        crate::kprintln!("initramfs: failed to add {} ({})", name, e);
    }
}

pub fn initramfs_load(pa: u64, size: u64) {
    if pa == 0 || size == 0 {
        crate::kprintln!("initramfs: empty cpio");
        return;
    }
    let base = phys_to_virt(pa) as *const u8;
    let data: &[u8] = unsafe { core::slice::from_raw_parts(base, size as usize) };
    let root = root_inode();
    let mut off = 0usize;
    let mut count = 0usize;
    while off + 110 <= data.len() {
        let hdr = &data[off..off + 110];
        if &hdr[0..6] != b"070701" && &hdr[0..6] != b"070702" {
            crate::kprintln!("initramfs: bad cpio magic at offset {}", off);
            break;
        }
        let mode = hexval(&hdr[14..22]);
        let filesize = hexval(&hdr[54..62]) as usize;
        let rdevmajor = hexval(&hdr[78..86]);
        let rdevminor = hexval(&hdr[86..94]);
        let namesize = hexval(&hdr[94..102]) as usize;
        if namesize == 0 || off + 110 + namesize > data.len() {
            break;
        }
        let name_bytes = &data[off + 110..off + 110 + namesize];
        let nlen = name_bytes.iter().position(|&b| b == 0).unwrap_or(namesize);
        let name = String::from_utf8_lossy(&name_bytes[..nlen]);
        let name_end = align_up((off + 110 + namesize) as u64, 4) as usize;
        let data_end = align_up((name_end + filesize) as u64, 4) as usize;
        if name_end + filesize > data.len() {
            break;
        }
        if name == "TRAILER!!!" {
            break;
        }
        let file_data = &data[name_end..name_end + filesize];
        add_entry(&root, &name, mode, mkdev(rdevmajor, rdevminor), file_data);
        count += 1;
        off = data_end;
    }
    crate::kprintln!("[initramfs] loaded {} entries from cpio", count);
}
