pub mod pipe;
pub mod epoll;
pub mod procfs;
pub mod cpio;

use alloc::sync::{Arc, Weak};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use crate::arch::rdtsc;
use crate::errno::*;
use crate::fs::epoll::{eventfd_poll, eventfd_read, eventfd_write, Epoll, EventFd};
use crate::fs::pipe::{fifo_close, fifo_open, pipe_poll, pipe_read, pipe_readable_count, pipe_write, Pipe};
use crate::proc::{current, jiffies};
use crate::sync::SpinLock;
use crate::sysdefs::*;
use crate::time::{clock_realtime, Timespec};
use crate::drivers::tty::{console_tty, tty_ioctl_arg, tty_open_current, tty_poll, tty_read, tty_write};

static NEXT_INO: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
pub struct InodeMeta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
}

pub struct DirEntry {
    pub name: String,
    pub inode: Arc<Inode>,
}

pub struct DirData {
    pub entries: Vec<DirEntry>,
}

pub enum CharData {
    Plain,
    EventFd(Arc<EventFd>),
    Epoll(Arc<Epoll>),
}

pub enum InodeKind {
    Dir(SpinLock<DirData>),
    ProcDir(procfs::ProcDirKind),
    ProcFile(procfs::ProcFileKind),
    Reg(SpinLock<Vec<u8>>),
    Symlink(String),
    Char(CharData),
    Fifo(Arc<Pipe>),
    Socket(Arc<crate::net::Socket>),
}

pub struct Inode {
    pub ino: u64,
    pub rdev: u32,
    pub kind: InodeKind,
    pub meta: SpinLock<InodeMeta>,
    pub parent: SpinLock<Option<Weak<Inode>>>,
    pub name: SpinLock<String>,
    pub mounted: SpinLock<Option<Weak<Mount>>>,
    pub mnt: SpinLock<Option<Weak<Mount>>>,
    pub poll_seq: AtomicU64,
}

pub struct Mount {
    pub root: Arc<Inode>,
    pub mp: Arc<Inode>,
    pub path: String,
    pub fstype: String,
}

pub struct File {
    pub inode: Arc<Inode>,
    pub flags: AtomicI32,
    pub offset: AtomicU64,
}

impl File {
    pub fn new(inode: Arc<Inode>, flags: i32) -> Arc<Self> {
        Arc::new(Self {
            inode,
            flags: AtomicI32::new(flags),
            offset: AtomicU64::new(0),
        })
    }
    pub fn get_flags(&self) -> i32 {
        self.flags.load(Ordering::Relaxed)
    }
    pub fn set_flags(&self, flags: i32) {
        self.flags.store(flags, Ordering::Relaxed);
    }
    pub fn offset(&self) -> u64 {
        self.offset.load(Ordering::Relaxed)
    }
    pub fn set_offset(&self, off: u64) {
        self.offset.store(off, Ordering::Relaxed);
    }
    pub fn add_offset(&self, delta: u64) {
        self.offset.fetch_add(delta, Ordering::Relaxed);
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if let InodeKind::Fifo(pipe) = &self.inode.kind {
            fifo_close(pipe, &self.inode, self.flags.load(Ordering::Relaxed));
        }
    }
}

pub struct FdTable {
    pub files: [Option<Arc<File>>; NR_FD],
    pub fd_flags: [u8; NR_FD],
}

impl FdTable {
    pub fn new() -> Self {
        Self {
            files: [const { None }; NR_FD],
            fd_flags: [0; NR_FD],
        }
    }
}

impl Inode {
    pub fn new(mode: u32, kind: InodeKind, rdev: u32) -> Arc<Self> {
        let ts = clock_realtime();
        let nlink = if is_dir(mode) { 2 } else { 1 };
        Arc::new(Self {
            ino: NEXT_INO.fetch_add(1, Ordering::Relaxed),
            rdev,
            kind,
            meta: SpinLock::new(InodeMeta {
                mode,
                uid: 0,
                gid: 0,
                nlink,
                size: 0,
                atime: ts,
                mtime: ts,
                ctime: ts,
            }),
            parent: SpinLock::new(None),
            name: SpinLock::new(String::new()),
            mounted: SpinLock::new(None),
            mnt: SpinLock::new(None),
            poll_seq: AtomicU64::new(0),
        })
    }

    pub fn mode(&self) -> u32 {
        self.meta.lock().mode
    }
    pub fn set_mode(&self, mode: u32) {
        self.meta.lock().mode = mode;
    }
    pub fn size(&self) -> u64 {
        if let InodeKind::Reg(data) = &self.kind {
            return data.lock().len() as u64;
        }
        self.meta.lock().size
    }
    pub fn set_size(&self, sz: u64) {
        self.meta.lock().size = sz;
    }
    pub fn bump_poll_seq(&self) {
        self.poll_seq.fetch_add(1, Ordering::Relaxed);
    }
    pub fn poll_seq(&self) -> u64 {
        self.poll_seq.load(Ordering::Relaxed)
    }
    pub fn is_dir(&self) -> bool {
        is_dir(self.mode())
    }
    pub fn dtype(&self) -> u8 {
        match self.mode() & S_IFMT {
            S_IFREG => DT_REG,
            S_IFDIR => DT_DIR,
            S_IFCHR => DT_CHR,
            S_IFIFO => DT_FIFO,
            S_IFLNK => DT_LNK,
            S_IFSOCK => DT_SOCK,
            S_IFBLK => DT_BLK,
            _ => DT_UNKNOWN,
        }
    }
    pub fn set_parent(&self, parent: &Arc<Inode>, name: &str) {
        *self.parent.lock() = Some(Arc::downgrade(parent));
        *self.name.lock() = name.to_string();
    }
    pub fn parent_inode(&self) -> Option<Arc<Inode>> {
        self.parent.lock().as_ref().and_then(|w| w.upgrade())
    }
    pub fn lookup_child(self: &Arc<Self>, name: &str) -> Option<Arc<Inode>> {
        match &self.kind {
            InodeKind::Dir(d) => {
                let d = d.lock();
                d.entries.iter().find(|e| e.name == name).map(|e| e.inode.clone())
            }
            InodeKind::ProcDir(kind) => procfs::lookup_proc_dir(self, *kind, name),
            _ => None,
        }
    }
    pub fn readdir_at(&self, index: u64) -> Option<(String, u64, u8)> {
        match &self.kind {
            InodeKind::Dir(d) => {
                let d = d.lock();
                d.entries.get(index as usize).map(|e| (e.name.clone(), e.inode.ino, e.inode.dtype()))
            }
            InodeKind::ProcDir(kind) => procfs::readdir_proc_dir(*kind, index),
            _ => None,
        }
    }
}

// ======================= ramfs operations =======================

pub fn create_ramfs_root() -> Arc<Inode> {
    let root = Inode::new(
        S_IFDIR | 0o755,
        InodeKind::Dir(SpinLock::new(DirData { entries: Vec::new() })),
        0,
    );
    root.meta.lock().nlink = 2;
    root
}

fn make_kind_for_mode(mode: u32) -> Result<InodeKind, i32> {
    match mode & S_IFMT {
        S_IFDIR => Ok(InodeKind::Dir(SpinLock::new(DirData { entries: Vec::new() }))),
        S_IFREG => Ok(InodeKind::Reg(SpinLock::new(Vec::new()))),
        S_IFCHR | S_IFBLK => Ok(InodeKind::Char(CharData::Plain)),
        S_IFIFO => Ok(InodeKind::Fifo(Pipe::new())),
        _ => Err(EINVAL),
    }
}

fn ramfs_add_child(dir: &Arc<Inode>, name: &str, mode: u32, rdev: u32) -> Result<Arc<Inode>, i32> {
    if !is_dir(dir.mode()) {
        return Err(ENOTDIR);
    }
    let kind = make_kind_for_mode(mode)?;
    let ino = Inode::new(mode, kind, rdev);
    ino.set_parent(dir, name);
    if is_dir(mode) {
        ino.meta.lock().nlink = 2;
    }
    match &dir.kind {
        InodeKind::Dir(d) => {
            let mut d = d.lock();
            if d.entries.iter().any(|e| e.name == name) {
                return Err(EEXIST);
            }
            d.entries.push(DirEntry { name: name.to_string(), inode: ino.clone() });
            Ok(ino)
        }
        _ => Err(EROFS),
    }
}

pub fn ramfs_create(parent: &Arc<Inode>, name: &str, mode: u32) -> Result<Arc<Inode>, i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    ramfs_add_child(parent, name, S_IFREG | (mode & 0o7777), 0)
}

pub fn ramfs_mkdir(parent: &Arc<Inode>, name: &str, mode: u32) -> Result<Arc<Inode>, i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    ramfs_add_child(parent, name, S_IFDIR | (mode & 0o7777), 0)
}

pub fn ramfs_symlink(parent: &Arc<Inode>, name: &str, target: &str) -> Result<Arc<Inode>, i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    if !is_dir(parent.mode()) {
        return Err(ENOTDIR);
    }
    let ino = Inode::new(S_IFLNK | 0o777, InodeKind::Symlink(target.to_string()), 0);
    ino.meta.lock().size = target.len() as u64;
    ino.set_parent(parent, name);
    match &parent.kind {
        InodeKind::Dir(d) => {
            let mut d = d.lock();
            if d.entries.iter().any(|e| e.name == name) {
                return Err(EEXIST);
            }
            d.entries.push(DirEntry { name: name.to_string(), inode: ino.clone() });
            Ok(ino)
        }
        _ => Err(EROFS),
    }
}

pub fn ramfs_mknod(parent: &Arc<Inode>, name: &str, mode: u32, rdev: u32) -> Result<Arc<Inode>, i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    let mut typ = mode & S_IFMT;
    if typ == 0 {
        typ = S_IFREG;
    }
    if typ != S_IFCHR && typ != S_IFIFO && typ != S_IFREG && typ != S_IFBLK {
        return Err(EINVAL);
    }
    ramfs_add_child(parent, name, typ | (mode & 0o7777), rdev)
}

pub fn ramfs_unlink(parent: &Arc<Inode>, name: &str) -> i32 {
    match &parent.kind {
        InodeKind::Dir(d) => {
            let mut d = d.lock();
            let pos = match d.entries.iter().position(|e| e.name == name) {
                Some(p) => p,
                None => return -ENOENT,
            };
            if is_dir(d.entries[pos].inode.mode()) {
                return -EISDIR;
            }
            let entry = d.entries.remove(pos);
            drop(d);
            let mut m = entry.inode.meta.lock();
            if m.nlink > 0 {
                m.nlink -= 1;
            }
            0
        }
        _ => -EROFS,
    }
}

pub fn ramfs_rmdir(parent: &Arc<Inode>, name: &str) -> i32 {
    match &parent.kind {
        InodeKind::Dir(d) => {
            let mut d = d.lock();
            let pos = match d.entries.iter().position(|e| e.name == name) {
                Some(p) => p,
                None => return -ENOENT,
            };
            let child = &d.entries[pos].inode;
            if !is_dir(child.mode()) {
                return -ENOTDIR;
            }
            if let InodeKind::Dir(cd) = &child.kind {
                if !cd.lock().entries.is_empty() {
                    return -ENOTEMPTY;
                }
            }
            let entry = d.entries.remove(pos);
            drop(d);
            entry.inode.meta.lock().nlink = 0;
            0
        }
        _ => -EROFS,
    }
}

pub fn ramfs_rename(olddir: &Arc<Inode>, oldname: &str, newdir: &Arc<Inode>, newname: &str) -> i32 {
    if !matches!(olddir.kind, InodeKind::Dir(_)) || !matches!(newdir.kind, InodeKind::Dir(_)) {
        return -EXDEV;
    }
    if newname.len() > NAME_MAX {
        return -ENAMETOOLONG;
    }
    if Arc::ptr_eq(olddir, newdir) && oldname == newname {
        return 0;
    }
    // Locate old entry.
    let old_ino = {
        let od = match &olddir.kind {
            InodeKind::Dir(d) => d.lock(),
            _ => return -EXDEV,
        };
        match od.entries.iter().find(|e| e.name == oldname) {
            Some(e) => e.inode.clone(),
            None => return -ENOENT,
        }
    };
    // Handle existing target.
    let target_existing = {
        let nd = match &newdir.kind {
            InodeKind::Dir(d) => d.lock(),
            _ => return -EXDEV,
        };
        nd.entries.iter().find(|e| e.name == newname).map(|e| e.inode.clone())
    };
    if let Some(t) = target_existing {
        if Arc::ptr_eq(&t, &old_ino) {
            return 0;
        }
        let ino_is_dir = is_dir(old_ino.mode());
        let t_is_dir = is_dir(t.mode());
        if ino_is_dir && !t_is_dir {
            return -ENOTDIR;
        }
        if !ino_is_dir && t_is_dir {
            return -EISDIR;
        }
        if t_is_dir {
            if let InodeKind::Dir(td) = &t.kind {
                if !td.lock().entries.is_empty() {
                    return -ENOTEMPTY;
                }
            }
        }
        // Remove target entry.
        if let InodeKind::Dir(d) = &newdir.kind {
            let mut d = d.lock();
            if let Some(pos) = d.entries.iter().position(|e| e.name == newname) {
                let e = d.entries.remove(pos);
                drop(d);
                let mut m = e.inode.meta.lock();
                if m.nlink > 0 {
                    m.nlink -= 1;
                }
            }
        }
    }
    // Detach old entry.
    {
        let od = match &olddir.kind {
            InodeKind::Dir(d) => d.lock(),
            _ => return -EXDEV,
        };
        // Re-lock mutably below; scope above ended? We need mutable. Use separate lock.
        drop(od);
    }
    if let InodeKind::Dir(d) = &olddir.kind {
        let mut d = d.lock();
        if let Some(pos) = d.entries.iter().position(|e| e.name == oldname) {
            d.entries.remove(pos);
        }
    }
    let entry = DirEntry { name: newname.to_string(), inode: old_ino.clone() };
    if let InodeKind::Dir(d) = &newdir.kind {
        let mut d = d.lock();
        d.entries.push(entry);
    }
    old_ino.set_parent(newdir, newname);
    0
}

pub fn ramfs_link(parent: &Arc<Inode>, name: &str, target: &Arc<Inode>) -> i32 {
    if is_dir(target.mode()) {
        return -EPERM;
    }
    if name.len() > NAME_MAX {
        return -ENAMETOOLONG;
    }
    match &parent.kind {
        InodeKind::Dir(d) => {
            let mut d = d.lock();
            if d.entries.iter().any(|e| e.name == name) {
                return -EEXIST;
            }
            d.entries.push(DirEntry { name: name.to_string(), inode: target.clone() });
            drop(d);
            let mut m = target.meta.lock();
            m.nlink += 1;
            0
        }
        _ => -EROFS,
    }
}

pub fn ramfs_set_file_data(inode: &Arc<Inode>, data: &[u8]) {
    if let InodeKind::Reg(reg) = &inode.kind {
        let mut v = Vec::with_capacity(data.len());
        v.extend_from_slice(data);
        *reg.lock() = v;
        inode.set_size(data.len() as u64);
    }
}

// ======================= low-level inode I/O =======================

pub fn inode_read_at(inode: &Arc<Inode>, off: u64, out: &mut [u8]) -> Result<usize, i32> {
    match &inode.kind {
        InodeKind::Reg(reg) => {
            let data = reg.lock();
            if off >= data.len() as u64 {
                return Ok(0);
            }
            let start = off as usize;
            let n = out.len().min(data.len() - start);
            out[..n].copy_from_slice(&data[start..start + n]);
            Ok(n)
        }
        InodeKind::Symlink(target) => {
            let bytes = target.as_bytes();
            if off >= bytes.len() as u64 {
                return Ok(0);
            }
            let start = off as usize;
            let n = out.len().min(bytes.len() - start);
            out[..n].copy_from_slice(&bytes[start..start + n]);
            Ok(n)
        }
        InodeKind::ProcFile(kind) => {
            let content = procfs::generate_proc_file(*kind).unwrap_or_default();
            if off >= content.len() as u64 {
                return Ok(0);
            }
            let start = off as usize;
            let n = out.len().min(content.len() - start);
            out[..n].copy_from_slice(&content[start..start + n]);
            Ok(n)
        }
        _ => Err(EISDIR),
    }
}

pub fn inode_write_at(inode: &Arc<Inode>, off: u64, data: &[u8]) -> Result<usize, i32> {
    match &inode.kind {
        InodeKind::Reg(reg) => {
            let mut v = reg.lock();
            let end = (off as usize).checked_add(data.len()).ok_or(EFBIG)?;
            if end > v.len() {
                if off as usize > v.len() {
                    v.resize(off as usize, 0);
                }
                v.resize(end, 0);
            }
            v[off as usize..end].copy_from_slice(data);
            drop(v);
            inode.set_size(end as u64);
            Ok(data.len())
        }
        _ => Err(EINVAL),
    }
}

pub fn inode_truncate(inode: &Arc<Inode>, size: u64) -> Result<(), i32> {
    match &inode.kind {
        InodeKind::Reg(reg) => {
            let mut v = reg.lock();
            v.resize(size as usize, 0);
            drop(v);
            inode.set_size(size);
            Ok(())
        }
        _ => Err(EINVAL),
    }
}

fn fill_random(buf: &mut [u8]) {
    let mut i = 0;
    while i < buf.len() {
        let v = crate::fs::random_u64().to_ne_bytes();
        let n = (buf.len() - i).min(8);
        buf[i..i + n].copy_from_slice(&v[..n]);
        i += n;
    }
}

static RANDOM_STATE: SpinLock<u64> = SpinLock::new(0);

pub fn random_u64() -> u64 {
    let mut state = RANDOM_STATE.lock();
    if *state == 0 {
        *state = rdtsc() ^ (jiffies() << 32) ^ 0x9E37_79B9_7F4A_7C15;
    }
    let mut s = *state;
    s ^= s << 13;
    s ^= s >> 7;
    s ^= s << 17;
    *state = s;
    s.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn char_tty_for(inode: &Inode) -> Option<Arc<crate::drivers::tty::Tty>> {
    match inode.rdev {
        DEVT_TTY => current().get_tty(),
        DEVT_CONSOLE | DEVT_TTYS0 => Some(console_tty()),
        _ => None,
    }
}

fn char_read(inode: &Arc<Inode>, out: &mut [u8], nonblock: bool) -> Result<usize, i32> {
    if let Some(t) = char_tty_for(inode) {
        return tty_read(&t, out, nonblock);
    }
    match inode.rdev {
        DEVT_NULL => Ok(0),
        DEVT_ZERO | DEVT_FULL => {
            out.fill(0);
            Ok(out.len())
        }
        DEVT_RANDOM | DEVT_URANDOM => {
            fill_random(out);
            Ok(out.len())
        }
        DEVT_EVENTFD => {
            if let InodeKind::Char(CharData::EventFd(ef)) = &inode.kind {
                eventfd_read(ef, inode, out, nonblock)
            } else {
                Err(EINVAL)
            }
        }
        _ => Err(ENXIO),
    }
}

fn char_write(inode: &Arc<Inode>, data: &[u8], nonblock: bool) -> Result<usize, i32> {
    if let Some(t) = char_tty_for(inode) {
        return tty_write(&t, data);
    }
    match inode.rdev {
        DEVT_NULL | DEVT_ZERO | DEVT_RANDOM | DEVT_URANDOM => Ok(data.len()),
        DEVT_FULL => Err(ENOSPC),
        DEVT_EVENTFD => {
            if let InodeKind::Char(CharData::EventFd(ef)) = &inode.kind {
                eventfd_write(ef, inode, data, nonblock)
            } else {
                Err(EINVAL)
            }
        }
        _ => Err(ENXIO),
    }
}

pub fn file_read(file: &File, out: &mut [u8]) -> Result<usize, i32> {
    let acc = file.get_flags() & O_ACCMODE;
    if acc == O_WRONLY {
        return Err(EBADF);
    }
    let nonblock = file.get_flags() & O_NONBLOCK != 0;
    let ino = &file.inode;
    match &ino.kind {
        InodeKind::Fifo(pipe) => pipe_read(pipe, ino, out, nonblock),
        InodeKind::Char(_) => char_read(ino, out, nonblock),
        InodeKind::Socket(sock) => crate::net::socket_read(sock, out, nonblock),
        InodeKind::Dir(_) | InodeKind::ProcDir(_) => Err(EISDIR),
        InodeKind::Reg(_) | InodeKind::Symlink(_) | InodeKind::ProcFile(_) => {
            if out.is_empty() {
                return Ok(0);
            }
            let off = file.offset();
            if !matches!(ino.kind, InodeKind::ProcFile(_)) {
                let sz = ino.size();
                if off >= sz {
                    return Ok(0);
                }
                if out.len() as u64 > sz - off {
                    let n = (sz - off) as usize;
                    let r = inode_read_at(ino, off, &mut out[..n])?;
                    file.add_offset(r as u64);
                    return Ok(r);
                }
            }
            let r = inode_read_at(ino, off, out)?;
            file.add_offset(r as u64);
            Ok(r)
        }
    }
}

pub fn file_write(file: &File, data: &[u8]) -> Result<usize, i32> {
    let flags = file.get_flags();
    if flags & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    let nonblock = flags & O_NONBLOCK != 0;
    let ino = &file.inode;
    match &ino.kind {
        InodeKind::Fifo(pipe) => pipe_write(pipe, ino, data, nonblock),
        InodeKind::Char(_) => char_write(ino, data, nonblock),
        InodeKind::Socket(sock) => crate::net::socket_write(sock, data, nonblock),
        InodeKind::Dir(_) | InodeKind::ProcDir(_) => Err(EISDIR),
        InodeKind::Reg(_) => {
            if flags & O_APPEND != 0 {
                file.set_offset(ino.size());
            }
            let off = file.offset();
            let r = inode_write_at(ino, off, data)?;
            file.add_offset(r as u64);
            Ok(r)
        }
        _ => Err(EINVAL),
    }
}

pub fn file_pread(file: &File, out: &mut [u8], off: u64) -> Result<usize, i32> {
    if file.get_flags() & O_ACCMODE == O_WRONLY {
        return Err(EBADF);
    }
    let ino = &file.inode;
    if !matches!(ino.kind, InodeKind::Reg(_) | InodeKind::Symlink(_) | InodeKind::ProcFile(_)) {
        return Err(ESPIPE);
    }
    if !matches!(ino.kind, InodeKind::ProcFile(_)) {
        let sz = ino.size();
        if off >= sz {
            return Ok(0);
        }
        if out.len() as u64 > sz - off {
            return inode_read_at(ino, off, &mut out[..(sz - off) as usize]);
        }
    }
    inode_read_at(ino, off, out)
}

pub fn file_pwrite(file: &File, data: &[u8], off: u64) -> Result<usize, i32> {
    if file.get_flags() & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    if !is_reg(file.inode.mode()) {
        return Err(ESPIPE);
    }
    inode_write_at(&file.inode, off, data)
}

pub fn file_lseek(file: &File, off: i64, whence: i32) -> Result<i64, i32> {
    let ino = &file.inode;
    let mode = ino.mode();
    if is_chr(mode) || is_fifo(mode) {
        return Err(ESPIPE);
    }
    let base = match whence {
        SEEK_SET => 0i64,
        SEEK_CUR => file.offset() as i64,
        SEEK_END => ino.size() as i64,
        _ => return Err(EINVAL),
    };
    let noff = base.checked_add(off).ok_or(EINVAL)?;
    if noff < 0 {
        return Err(EINVAL);
    }
    file.set_offset(noff as u64);
    Ok(noff)
}

pub fn file_getdents64(file: &File, out: &mut [u8]) -> Result<usize, i32> {
    let dir = &file.inode;
    if !dir.is_dir() {
        return Err(ENOTDIR);
    }
    let count = out.len();
    if count == 0 {
        return Err(EINVAL);
    }
    let mut filled = 0usize;
    let mut idx = file.offset();
    loop {
        let (name, ino, dtype) = match idx {
            0 => (".".to_string(), dir.ino, DT_DIR),
            1 => {
                let p = dir.parent_inode().unwrap_or_else(|| dir.clone());
                ("..".to_string(), p.ino, DT_DIR)
            }
            _ => match dir.readdir_at(idx - 2) {
                Some(v) => v,
                None => break,
            },
        };
        let nlen = name.len();
        let reclen = (19 + nlen + 1 + 7) & !7;
        if filled + reclen > count {
            if filled == 0 {
                return Err(EINVAL);
            }
            break;
        }
        out[filled..filled + 8].copy_from_slice(&ino.to_ne_bytes());
        out[filled + 8..filled + 16].copy_from_slice(&((idx + 1) as i64).to_ne_bytes());
        out[filled + 16..filled + 18].copy_from_slice(&(reclen as u16).to_ne_bytes());
        out[filled + 18] = dtype;
        out[filled + 19..filled + 19 + nlen].copy_from_slice(name.as_bytes());
        for b in &mut out[filled + 19 + nlen..filled + reclen] {
            *b = 0;
        }
        filled += reclen;
        idx += 1;
    }
    file.set_offset(idx);
    Ok(filled)
}

pub fn vfs_ioctl(file: &File, cmd: u32, arg: u64) -> Result<(), i32> {
    let ino = &file.inode;
    if is_chr(ino.mode()) {
        if let Some(t) = char_tty_for(ino) {
            return tty_ioctl_arg(&t, cmd, arg);
        }
        return Err(ENOTTY);
    }
    if is_fifo(ino.mode()) {
        if cmd == FIONREAD {
            if let InodeKind::Fifo(pipe) = &ino.kind {
                let n = pipe_readable_count(pipe) as i32;
                return crate::mem::mm::copy_to_user(arg, &n.to_ne_bytes());
            }
            return Err(EBADF);
        }
        return Err(ENOTTY);
    }
    Err(ENOTTY)
}

pub fn file_poll_events(f: &File, events: i16) -> i16 {
    let ino = &f.inode;
    let mode = ino.mode();
    let mut ev: i16 = 0;
    if is_fifo(mode) {
        if let InodeKind::Fifo(pipe) = &ino.kind {
            let acc = f.get_flags() & O_ACCMODE;
            if acc == O_WRONLY {
                ev = pipe_poll(pipe, true);
            } else if acc == O_RDONLY {
                ev = pipe_poll(pipe, false);
            } else {
                ev = pipe_poll(pipe, false) | pipe_poll(pipe, true);
            }
        } else {
            return POLLERR;
        }
    } else if is_chr(mode) {
        if let Some(t) = char_tty_for(ino) {
            ev = tty_poll(&t);
        } else if ino.rdev == DEVT_EVENTFD {
            if let InodeKind::Char(CharData::EventFd(ef)) = &ino.kind {
                ev = eventfd_poll(ef);
            }
        } else if ino.rdev == DEVT_EPOLL {
            ev = 0;
        } else {
            ev = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;
        }
    } else if is_sock(mode) {
        if let InodeKind::Socket(sock) = &ino.kind {
            ev = crate::net::socket_poll(sock);
        }
    } else {
        ev = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;
    }
    ev & (events | POLLERR | POLLHUP | POLLNVAL)
}

// ======================= paths and mounts =======================

static MOUNTS: SpinLock<Vec<Arc<Mount>>> = SpinLock::new(Vec::new());
static ROOT_MOUNT: SpinLock<Option<Arc<Mount>>> = SpinLock::new(None);

pub fn vfs_init() {
    let root = create_ramfs_root();
    let mount = Arc::new(Mount {
        root: root.clone(),
        mp: root.clone(),
        path: "/".to_string(),
        fstype: "rootfs".to_string(),
    });
    *root.mnt.lock() = Some(Arc::downgrade(&mount));
    *ROOT_MOUNT.lock() = Some(mount.clone());
    MOUNTS.lock().push(mount);
    NEXT_INO.store(1, Ordering::Relaxed);
}

pub fn root_inode() -> Arc<Inode> {
    let rm = ROOT_MOUNT.lock();
    rm.as_ref().unwrap().root.clone()
}

fn root_mount_arc() -> Arc<Mount> {
    ROOT_MOUNT.lock().as_ref().unwrap().clone()
}

#[allow(dead_code)]
pub fn vfs_root_inode() -> Arc<Inode> {
    root_inode()
}

fn walk(start: &Arc<Inode>, path: &str, follow_last: bool, depth: usize) -> Result<Arc<Inode>, i32> {
    if depth > 16 {
        return Err(ELOOP);
    }
    if path.len() >= PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    let mut cur = if path.starts_with('/') {
        root_inode()
    } else {
        start.clone()
    };
    let bytes = path.as_bytes();
    let mut pos = 0usize;
    loop {
        while pos < bytes.len() && bytes[pos] == b'/' {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let comp_start = pos;
        while pos < bytes.len() && bytes[pos] != b'/' {
            pos += 1;
        }
        let comp = &path[comp_start..pos];
        let mut rest_start = pos;
        while rest_start < bytes.len() && bytes[rest_start] == b'/' {
            rest_start += 1;
        }
        let is_last = rest_start >= bytes.len();
        let rest = &path[rest_start..];

        if comp == "." {
            // no-op
        } else if comp == ".." {
            let mut up: Option<Arc<Inode>> = None;
            if let Some(m) = cur.mnt.lock().as_ref().and_then(|w| w.upgrade()) {
                let rm = root_mount_arc();
                if !Arc::ptr_eq(&m, &rm) {
                    let mp = m.mp.clone();
                    up = mp.parent_inode().or(Some(mp));
                }
            }
            if up.is_none() {
                up = Some(cur.parent_inode().unwrap_or_else(|| cur.clone()));
            }
            cur = up.unwrap();
        } else {
            if !cur.is_dir() {
                return Err(ENOTDIR);
            }
            let child = match cur.lookup_child(comp) {
                Some(c) => c,
                None => return Err(ENOENT),
            };
            cur = child;
            let mounted_root = cur.mounted.lock().as_ref().and_then(|w| w.upgrade()).map(|m| m.root.clone());
            if let Some(r) = mounted_root {
                cur = r;
            }
            if let InodeKind::Symlink(target) = &cur.kind {
                if !is_last || follow_last {
                    let target = target.clone();
                    let combined = if rest.is_empty() {
                        target.clone()
                    } else {
                        let mut s = target.clone();
                        if !s.ends_with('/') {
                            s.push('/');
                        }
                        s.push_str(rest);
                        s
                    };
                    let base = if target.starts_with('/') {
                        root_inode()
                    } else {
                        cur.parent_inode().unwrap_or_else(|| cur.clone())
                    };
                    return walk(&base, &combined, follow_last, depth + 1);
                }
            }
        }
    }
    Ok(cur)
}

pub fn vfs_lookup(start: &Arc<Inode>, path: &str, follow_last: bool) -> Result<Arc<Inode>, i32> {
    walk(start, path, follow_last, 0)
}

pub fn vfs_resolve_parent(start: &Arc<Inode>, path: &str) -> Result<(Arc<Inode>, String), i32> {
    let bytes = path.as_bytes();
    let mut len = bytes.len();
    if len == 0 {
        return Err(ENOENT);
    }
    if len >= PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    while len > 1 && bytes[len - 1] == b'/' {
        len -= 1;
    }
    let p = &path[..len];
    if p == "/" {
        return Err(EEXIST);
    }
    let (parent, name) = match p.rfind('/') {
        None => {
            if p.len() > NAME_MAX {
                return Err(ENAMETOOLONG);
            }
            (start.clone(), p.to_string())
        }
        Some(idx) => {
            let base = &p[idx + 1..];
            if base.is_empty() {
                return Err(ENOENT);
            }
            if base.len() > NAME_MAX {
                return Err(ENAMETOOLONG);
            }
            let dir = if idx == 0 { "/" } else { &p[..idx] };
            let par = walk(start, dir, true, 0)?;
            (par, base.to_string())
        }
    };
    if name.is_empty() {
        return Err(ENOENT);
    }
    if name == "." || name == ".." {
        return Err(EINVAL);
    }
    if !parent.is_dir() {
        return Err(ENOTDIR);
    }
    Ok((parent, name))
}

pub fn vfs_lookup_nofollow(start: &Arc<Inode>, path: &str) -> Result<Arc<Inode>, i32> {
    let (par, name) = vfs_resolve_parent(start, path)?;
    match par.lookup_child(&name) {
        Some(i) => Ok(i),
        None => Err(ENOENT),
    }
}

pub fn vfs_readlink(inode: &Arc<Inode>) -> Result<String, i32> {
    if !is_lnk(inode.mode()) {
        return Err(EINVAL);
    }
    match &inode.kind {
        InodeKind::Symlink(t) => Ok(t.clone()),
        _ => Err(EINVAL),
    }
}

fn path_has_trailing_slash(path: &str) -> bool {
    path.ends_with('/')
}

pub fn vfs_openat(start: &Arc<Inode>, path: &str, flags: i32, mode: u32) -> Result<Arc<File>, i32> {
    if path.is_empty() {
        return Err(ENOENT);
    }
    let acc = flags & O_ACCMODE;
    let follow = flags & O_NOFOLLOW == 0;
    let mut existed = true;
    let ino = match walk(start, path, follow, 0) {
        Ok(i) => i,
        Err(e) => {
            if e == ENOENT && flags & O_CREAT != 0 {
                if path_has_trailing_slash(path) {
                    return Err(EISDIR);
                }
                let (par, name) = vfs_resolve_parent(start, path)?;
                if !matches!(par.kind, InodeKind::Dir(_)) {
                    return Err(EROFS);
                }
                let mut cmode = mode & 0o7777;
                cmode &= !(current().umask() & 0o777);
                existed = false;
                ramfs_create(&par, &name, cmode)?
            } else {
                return Err(e);
            }
        }
    };
    if existed && is_lnk(ino.mode()) {
        // With O_NOFOLLOW we stop at the symlink; opening returns ELOOP.
        return Err(ELOOP);
    }
    if existed && flags & O_CREAT != 0 && flags & O_EXCL != 0 {
        return Err(EEXIST);
    }
    if flags & O_DIRECTORY != 0 && !ino.is_dir() {
        return Err(ENOTDIR);
    }
    if path_has_trailing_slash(path) && !ino.is_dir() {
        return Err(ENOTDIR);
    }
    if ino.is_dir() && (acc == O_WRONLY || acc == O_RDWR) {
        return Err(EISDIR);
    }
    if existed && is_reg(ino.mode()) && flags & O_TRUNC != 0 && (acc == O_WRONLY || acc == O_RDWR) {
        let _ = inode_truncate(&ino, 0);
    }
    if is_chr(ino.mode()) {
        let rdev = ino.rdev;
        if rdev == DEVT_TTY && current().get_tty().is_none() {
            return Err(ENXIO);
        }
        if rdev == DEVT_TTY || rdev == DEVT_CONSOLE || rdev == DEVT_TTYS0 {
            tty_open_current(flags);
        }
    }
    if is_fifo(ino.mode()) {
        if let InodeKind::Fifo(pipe) = &ino.kind {
            fifo_open(pipe, flags)?;
        }
    }
    Ok(File::new(ino, flags))
}

pub fn vfs_truncate(inode: &Arc<Inode>, size: u64) -> Result<(), i32> {
    if !is_reg(inode.mode()) {
        return Err(EINVAL);
    }
    inode_truncate(inode, size)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KStat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_nlink: u64,
    pub st_mode: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub pad0: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atime: u64,
    pub st_atime_nsec: u64,
    pub st_mtime: u64,
    pub st_mtime_nsec: u64,
    pub st_ctime: u64,
    pub st_ctime_nsec: u64,
    pub unused: [i64; 3],
}

pub fn vfs_stat(inode: &Arc<Inode>) -> KStat {
    let m = *inode.meta.lock();
    let mut size = inode.size();
    if is_chr(m.mode) {
        size = 0;
    }
    let ts = clock_realtime();
    let at = if m.atime.tv_sec != 0 { m.atime } else { ts };
    let mt = if m.mtime.tv_sec != 0 { m.mtime } else { ts };
    let ct = if m.ctime.tv_sec != 0 { m.ctime } else { ts };
    KStat {
        st_dev: 1,
        st_ino: inode.ino,
        st_nlink: if m.nlink > 0 { m.nlink as u64 } else { 1 },
        st_mode: m.mode,
        st_uid: m.uid,
        st_gid: m.gid,
        pad0: 0,
        st_rdev: inode.rdev as u64,
        st_size: size as i64,
        st_blksize: 4096,
        st_blocks: ((size + 511) / 512) as i64,
        st_atime: at.tv_sec as u64,
        st_atime_nsec: at.tv_nsec as u64,
        st_mtime: mt.tv_sec as u64,
        st_mtime_nsec: mt.tv_nsec as u64,
        st_ctime: ct.tv_sec as u64,
        st_ctime_nsec: ct.tv_nsec as u64,
        unused: [0; 3],
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct KStatfs {
    pub f_type: i64,
    pub f_bsize: i64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_fsid: [i32; 2],
    pub f_namelen: i64,
    pub f_frsize: i64,
    pub f_flags: i64,
    pub f_spare: [i64; 4],
}

pub fn vfs_statfs(inode: &Arc<Inode>) -> KStatfs {
    let is_proc = matches!(inode.kind, InodeKind::ProcDir(_) | InodeKind::ProcFile(_));
    KStatfs {
        f_type: if is_proc { 0x9fa0 } else { 0x0102_1994 },
        f_bsize: 4096,
        f_blocks: crate::mem::pmm::total_pages(),
        f_bfree: crate::mem::pmm::free_count(),
        f_bavail: crate::mem::pmm::free_count(),
        f_files: 0,
        f_ffree: 0,
        f_fsid: [0, 0],
        f_namelen: NAME_MAX as i64,
        f_frsize: 4096,
        f_flags: 0,
        f_spare: [0; 4],
    }
}

pub fn vfs_getcwd(cwd: &Arc<Inode>) -> Result<String, i32> {
    let root = root_inode();
    let rm = root_mount_arc();
    let mut comps: Vec<String> = Vec::new();
    let mut cur = cwd.clone();
    let mut guard = 0;
    while !Arc::ptr_eq(&cur, &root) {
        guard += 1;
        if guard > PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let mnt_opt = cur.mnt.lock().as_ref().and_then(|w| w.upgrade());
        if let Some(m) = mnt_opt {
            if !Arc::ptr_eq(&m, &rm) {
                let mp = m.mp.clone();
                let comp = mp.name.lock().clone();
                let next = mp.parent_inode().unwrap_or_else(|| root.clone());
                if !comp.is_empty() {
                    comps.push(comp);
                }
                cur = next;
                continue;
            }
        }
        let parent = match cur.parent_inode() {
            Some(p) => p,
            None => break,
        };
        let comp = cur.name.lock().clone();
        cur = parent;
        if !comp.is_empty() {
            comps.push(comp);
        }
    }
    let mut out = String::new();
    if comps.is_empty() {
        out.push('/');
    } else {
        for c in comps.iter().rev() {
            out.push('/');
            out.push_str(c);
        }
    }
    if out.len() >= PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    Ok(out)
}

pub fn vfs_mkdir(start: &Arc<Inode>, path: &str, mode: u32) -> Result<Arc<Inode>, i32> {
    let (par, name) = vfs_resolve_parent(start, path)?;
    if !matches!(par.kind, InodeKind::Dir(_)) {
        return Err(EROFS);
    }
    let m = mode & !(current().umask() & 0o777);
    ramfs_mkdir(&par, &name, m)
}

pub fn vfs_mknod(start: &Arc<Inode>, path: &str, mode: u32, rdev: u32) -> Result<Arc<Inode>, i32> {
    let (par, name) = vfs_resolve_parent(start, path)?;
    if !matches!(par.kind, InodeKind::Dir(_)) {
        return Err(EROFS);
    }
    let m = mode & !(current().umask() & 0o777);
    ramfs_mknod(&par, &name, m, rdev)
}

pub fn vfs_symlink(start: &Arc<Inode>, target: &str, path: &str) -> Result<Arc<Inode>, i32> {
    let (par, name) = vfs_resolve_parent(start, path)?;
    if !matches!(par.kind, InodeKind::Dir(_)) {
        return Err(EROFS);
    }
    ramfs_symlink(&par, &name, target)
}

pub fn vfs_unlink(start: &Arc<Inode>, path: &str, rmdir: bool) -> i32 {
    if path_has_trailing_slash(path) && !rmdir {
        return -ENOTDIR;
    }
    let (par, name) = match vfs_resolve_parent(start, path) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    if !matches!(par.kind, InodeKind::Dir(_)) {
        return -EROFS;
    }
    if rmdir {
        ramfs_rmdir(&par, &name)
    } else {
        ramfs_unlink(&par, &name)
    }
}

pub fn vfs_rename(oldstart: &Arc<Inode>, oldpath: &str, newstart: &Arc<Inode>, newpath: &str) -> i32 {
    let (oldpar, oldname) = match vfs_resolve_parent(oldstart, oldpath) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    let (newpar, newname) = match vfs_resolve_parent(newstart, newpath) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    ramfs_rename(&oldpar, &oldname, &newpar, &newname)
}

pub fn vfs_link(oldstart: &Arc<Inode>, oldpath: &str, newstart: &Arc<Inode>, newpath: &str) -> i32 {
    let target = match vfs_lookup(oldstart, oldpath, true) {
        Ok(t) => t,
        Err(e) => return -e,
    };
    let (par, name) = match vfs_resolve_parent(newstart, newpath) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    ramfs_link(&par, &name, &target)
}

pub fn vfs_access(start: &Arc<Inode>, path: &str, _mode: i32) -> i32 {
    match vfs_lookup(start, path, true) {
        Ok(_) => 0,
        Err(e) => -e,
    }
}

pub fn vfs_mount(target_path: &str, fstype: &str, start: &Arc<Inode>) -> i32 {
    let mp = match vfs_lookup(start, target_path, true) {
        Ok(i) => i,
        Err(e) => return -e,
    };
    if !mp.is_dir() {
        return -ENOTDIR;
    }
    if mp.mounted.lock().as_ref().and_then(|w| w.upgrade()).is_some() {
        return -EBUSY;
    }
    let root = match fstype {
        "proc" => procfs::create_procfs_root(),
        "ramfs" | "tmpfs" => create_ramfs_root(),
        _ => return -ENODEV,
    };
    let m = Arc::new(Mount {
        root: root.clone(),
        mp,
        path: target_path.to_string(),
        fstype: fstype.to_string(),
    });
    *root.mnt.lock() = Some(Arc::downgrade(&m));
    *root.parent.lock() = None;
    *root.name.lock() = String::new();
    *m.mp.mounted.lock() = Some(Arc::downgrade(&m));
    MOUNTS.lock().push(m);
    0
}

pub fn vfs_umount(target: &Arc<Inode>) -> i32 {
    let m = match target.mounted.lock().as_ref().and_then(|w| w.upgrade()) {
        Some(m) => m,
        None => return -EINVAL,
    };
    let rm = root_mount_arc();
    if Arc::ptr_eq(&m, &rm) {
        return -EBUSY;
    }
    {
        let mut mounts = MOUNTS.lock();
        if let Some(pos) = mounts.iter().position(|x| Arc::ptr_eq(x, &m)) {
            mounts.remove(pos);
        }
    }
    *target.mounted.lock() = None;
    *m.root.mnt.lock() = None;
    0
}

pub fn mounts_text() -> String {
    use core::fmt::Write;
    let rm = root_mount_arc();
    let mounts = MOUNTS.lock();
    let mut out = String::new();
    for m in mounts.iter() {
        let fs = if Arc::ptr_eq(m, &rm) { "rootfs" } else { m.fstype.as_str() };
        let _ = writeln!(out, "{} {} {} rw,relatime 0 0", fs, m.path, fs);
    }
    out
}

pub fn vfs_mounts_text() -> String {
    mounts_text()
}

#[allow(dead_code)]
pub fn vfs_getdents_file(f: &File, out: &mut [u8]) -> Result<usize, i32> {
    file_getdents64(f, out)
}
