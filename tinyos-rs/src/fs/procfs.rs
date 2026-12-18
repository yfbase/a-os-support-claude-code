use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::Ordering;
use crate::arch::{HZ, PAGE_SIZE};
use crate::fs::{vfs_getcwd, vfs_mounts_text, File, Inode, InodeKind};
use crate::proc::{current, jiffies, task_find, task_list, Task};
use crate::sync::SpinLock;
use crate::sysdefs::*;
use crate::time::boot_epoch;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcDirKind {
    Root,
    Pid(i32),
    PidFd(i32),
    PidNs(i32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProcFileKind {
    Meminfo,
    Cpuinfo,
    Uptime,
    Version,
    Mounts,
    Loadavg,
    Filesystems,
    Stat,
    Devices,
    Cmdline,
    PidStat(i32),
    PidStatus(i32),
    PidCmdline(i32),
    PidComm(i32),
    PidMaps(i32),
    PidStatm(i32),
}

static BOOT_CMDLINE: SpinLock<Option<String>> = SpinLock::new(None);

pub fn set_boot_cmdline(s: &str) {
    *BOOT_CMDLINE.lock() = Some(s.to_string());
}

const ROOT_ENTRIES: [(&str, u8); 11] = [
    ("self", DT_LNK),
    ("meminfo", DT_REG),
    ("cpuinfo", DT_REG),
    ("uptime", DT_REG),
    ("version", DT_REG),
    ("mounts", DT_REG),
    ("loadavg", DT_REG),
    ("filesystems", DT_REG),
    ("stat", DT_REG),
    ("devices", DT_REG),
    ("cmdline", DT_REG),
];

const PID_ENTRIES: [(&str, u8); 11] = [
    ("stat", DT_REG),
    ("status", DT_REG),
    ("cmdline", DT_REG),
    ("comm", DT_REG),
    ("maps", DT_REG),
    ("exe", DT_LNK),
    ("cwd", DT_LNK),
    ("root", DT_LNK),
    ("statm", DT_REG),
    ("fd", DT_DIR),
    ("ns", DT_DIR),
];

const NS_NAMES: [(&str, &str); 8] = [
    ("pid", "pid:[4026531836]"),
    ("net", "net:[4026531840]"),
    ("mnt", "mnt:[4026531840]"),
    ("uts", "uts:[4026531838]"),
    ("ipc", "ipc:[4026531839]"),
    ("user", "user:[4026531837]"),
    ("cgroup", "cgroup:[4026531835]"),
    ("time", "time:[4026531834]"),
];

pub fn create_procfs_root() -> Arc<Inode> {
    let ino = Inode::new(S_IFDIR | 0o555, InodeKind::ProcDir(ProcDirKind::Root), 0);
    ino.meta.lock().nlink = 2;
    ino
}

fn new_proc_file(parent: &Arc<Inode>, kind: ProcFileKind, name: &str) -> Arc<Inode> {
    let ino = Inode::new(S_IFREG | 0o444, InodeKind::ProcFile(kind), 0);
    ino.set_parent(parent, name);
    ino
}

fn new_proc_dir(parent: &Arc<Inode>, kind: ProcDirKind, name: &str) -> Arc<Inode> {
    let ino = Inode::new(S_IFDIR | 0o555, InodeKind::ProcDir(kind), 0);
    ino.meta.lock().nlink = 2;
    ino.set_parent(parent, name);
    ino
}

fn new_proc_symlink(parent: &Arc<Inode>, name: &str, target: &str) -> Arc<Inode> {
    let ino = Inode::new(S_IFLNK | 0o777, InodeKind::Symlink(target.to_string()), 0);
    ino.meta.lock().size = target.len() as u64;
    ino.set_parent(parent, name);
    ino
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_int(s: &str) -> i32 {
    let mut v: i32 = 0;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((b - b'0') as i32);
        }
    }
    v
}

pub fn lookup_proc_dir(parent: &Arc<Inode>, kind: ProcDirKind, name: &str) -> Option<Arc<Inode>> {
    match kind {
        ProcDirKind::Root => {
            match name {
                "self" => {
                    let target = format!("{}", current().tgid);
                    Some(new_proc_symlink(parent, "self", &target))
                }
                "meminfo" => Some(new_proc_file(parent, ProcFileKind::Meminfo, name)),
                "cpuinfo" => Some(new_proc_file(parent, ProcFileKind::Cpuinfo, name)),
                "uptime" => Some(new_proc_file(parent, ProcFileKind::Uptime, name)),
                "version" => Some(new_proc_file(parent, ProcFileKind::Version, name)),
                "mounts" => Some(new_proc_file(parent, ProcFileKind::Mounts, name)),
                "loadavg" => Some(new_proc_file(parent, ProcFileKind::Loadavg, name)),
                "filesystems" => Some(new_proc_file(parent, ProcFileKind::Filesystems, name)),
                "stat" => Some(new_proc_file(parent, ProcFileKind::Stat, name)),
                "devices" => Some(new_proc_file(parent, ProcFileKind::Devices, name)),
                "cmdline" => Some(new_proc_file(parent, ProcFileKind::Cmdline, name)),
                _ => {
                    if all_digits(name) {
                        let pid = parse_int(name);
                        if task_find(pid).is_some() {
                            return Some(new_proc_dir(parent, ProcDirKind::Pid(pid), name));
                        }
                    }
                    None
                }
            }
        }
        ProcDirKind::Pid(pid) => {
            let t = task_find(pid)?;
            match name {
                "stat" => Some(new_proc_file(parent, ProcFileKind::PidStat(pid), name)),
                "status" => Some(new_proc_file(parent, ProcFileKind::PidStatus(pid), name)),
                "cmdline" => Some(new_proc_file(parent, ProcFileKind::PidCmdline(pid), name)),
                "comm" => Some(new_proc_file(parent, ProcFileKind::PidComm(pid), name)),
                "maps" => Some(new_proc_file(parent, ProcFileKind::PidMaps(pid), name)),
                "statm" => Some(new_proc_file(parent, ProcFileKind::PidStatm(pid), name)),
                "exe" => {
                    let path = match t.exe_path_string() {
                        Some(p) if !p.is_empty() => p,
                        _ => {
                            let c = t.comm_string();
                            let c = if c.is_empty() { "init".to_string() } else { c };
                            format!("/bin/{}", c)
                        }
                    };
                    Some(new_proc_symlink(parent, name, &path))
                }
                "cwd" => {
                    let path = match t.cwd_inode() {
                        Some(c) => vfs_getcwd(&c).unwrap_or_else(|_| "/".to_string()),
                        None => "/".to_string(),
                    };
                    Some(new_proc_symlink(parent, name, &path))
                }
                "root" => Some(new_proc_symlink(parent, name, "/")),
                "fd" => Some(new_proc_dir(parent, ProcDirKind::PidFd(pid), name)),
                "ns" => Some(new_proc_dir(parent, ProcDirKind::PidNs(pid), name)),
                _ => None,
            }
        }
        ProcDirKind::PidFd(pid) => {
            if !all_digits(name) {
                return None;
            }
            let fd = parse_int(name);
            if fd < 0 || fd as usize >= NR_FD {
                return None;
            }
            let t = task_find(pid)?;
            let f = t.fd_get(fd)?;
            let target = fd_symlink_target(&f);
            Some(new_proc_symlink(parent, name, &target))
        }
        ProcDirKind::PidNs(pid) => {
            let _ = task_find(pid)?;
            for (n, target) in NS_NAMES.iter() {
                if *n == name {
                    return Some(new_proc_symlink(parent, name, target));
                }
            }
            None
        }
    }
}

fn fd_symlink_target(f: &File) -> String {
    let ino = &f.inode;
    if matches!(ino.kind, InodeKind::Fifo(_)) {
        return format!("pipe:[{}]", ino.ino);
    }
    if ino.parent_inode().is_some() {
        if let Ok(p) = vfs_getcwd(ino) {
            return p;
        }
    }
    match ino.rdev {
        DEVT_EVENTFD => "anon_inode:[eventfd]".to_string(),
        DEVT_EPOLL => "anon_inode:[eventpoll]".to_string(),
        DEVT_NULL => "/dev/null".to_string(),
        DEVT_ZERO => "/dev/zero".to_string(),
        DEVT_CONSOLE | DEVT_TTY | DEVT_TTYS0 => "/dev/ttyS0".to_string(),
        _ => {
            if matches!(ino.kind, InodeKind::Socket(_)) {
                format!("socket:[{}]", ino.ino)
            } else {
                format!("anon_inode:[{}]", ino.ino)
            }
        }
    }
}

pub fn readdir_proc_dir(kind: ProcDirKind, index: u64) -> Option<(String, u64, u8)> {
    match kind {
        ProcDirKind::Root => {
            let n = ROOT_ENTRIES.len() as u64;
            if index < n {
                let (name, dtype) = ROOT_ENTRIES[index as usize];
                return Some((name.to_string(), 1000 + index, dtype));
            }
            let mut skip = index - n;
            let tasks = task_list();
            for t in tasks {
                if t.pid > 0 {
                    if skip == 0 {
                        return Some((format!("{}", t.pid), 2000 + t.pid as u64, DT_DIR));
                    }
                    skip -= 1;
                }
            }
            None
        }
        ProcDirKind::Pid(_) => {
            if index < PID_ENTRIES.len() as u64 {
                let (name, dtype) = PID_ENTRIES[index as usize];
                return Some((name.to_string(), 3000 + index, dtype));
            }
            None
        }
        ProcDirKind::PidFd(pid) => {
            let t = task_find(pid)?;
            let mut skip = index;
            for fd in 0..NR_FD {
                if t.fd_get(fd as i32).is_none() {
                    continue;
                }
                if skip == 0 {
                    return Some((format!("{}", fd), 4000 + fd as u64, DT_LNK));
                }
                skip -= 1;
            }
            None
        }
        ProcDirKind::PidNs(_) => {
            if index < NS_NAMES.len() as u64 {
                let (name, _) = NS_NAMES[index as usize];
                return Some((name.to_string(), 5000 + index, DT_LNK));
            }
            None
        }
    }
}

fn state_char(code: i32) -> char {
    match code {
        0 | 1 => 'R',
        2 => 'S',
        3 => 'Z',
        4 => 'T',
        _ => '?',
    }
}

fn state_name(code: i32) -> &'static str {
    match code {
        0 | 1 => "R (running)",
        2 => "S (sleeping)",
        3 => "Z (zombie)",
        4 => "T (stopped)",
        _ => "R (running)",
    }
}

fn append_task_stat(out: &mut String, t: &Task) {
    let vsz = t.vsize();
    let j = jiffies();
    let sec = j / HZ;
    let tick = j % HZ;
    let comm = t.comm_string();
    let comm = if comm.is_empty() { "task".to_string() } else { comm };
    let _ = write!(
        out,
        "{} ({}) {} {} {} {} 1024 {} 0 0 0 0 0 {} {} 0 0 20 0 1 0 {} {} 0 18446744073709551615 4194304 4194304 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        t.pid,
        comm,
        state_char(t.state_code()),
        t.ppid(),
        t.pgrp(),
        t.sid(),
        t.tty_pgrp(),
        sec,
        tick,
        t.start_tick.load(Ordering::Relaxed),
        vsz / PAGE_SIZE
    );
}

fn append_task_status(out: &mut String, t: &Task) {
    let comm = t.comm_string();
    let _ = write!(
        out,
        "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\n",
        comm,
        state_name(t.state_code()),
        t.tgid,
        t.pid,
        t.ppid()
    );
    let _ = write!(
        out,
        "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nFDSize:\t128\nThreads:\t1\n"
    );
    let _ = write!(
        out,
        "VmSize:\t{} kB\nVmRSS:\t0 kB\n",
        t.vsize() / 1024
    );
    let _ = write!(
        out,
        "SigQ:\t0/0\nSigPnd:\t{:016x}\nShdPnd:\t{:016x}\nSigBlk:\t{:016x}\nSigIgn:\t0\nSigCgt:\t0\n",
        t.sig_pending_val(),
        t.sig_pending_val(),
        t.sig_blocked_val()
    );
}

pub fn generate_proc_file(kind: ProcFileKind) -> Option<Vec<u8>> {
    let mut out = String::new();
    match kind {
        ProcFileKind::Meminfo => {
            let total = crate::mem::pmm::total_pages() * 4;
            let free = crate::mem::pmm::free_count() * 4;
            let _ = write!(
                out,
                "MemTotal:       {:8} kB\nMemFree:        {:8} kB\nMemAvailable:   {:8} kB\nBuffers:               0 kB\nCached:                0 kB\nSwapCached:            0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\nShmem:                 0 kB\n",
                total, free, free
            );
        }
        ProcFileKind::Cpuinfo => {
            out.push_str("processor\t: 0\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel\t\t: 6\nmodel name\t: TinyOS Virtual CPU\nstepping\t: 3\ncpu MHz\t\t: 1000.000\ncache size\t: 64 KB\nphysical id\t: 0\nsiblings\t: 1\ncore id\t\t: 0\ncpu cores\t: 1\nfpu\t\t: yes\nflags\t\t: fpu tsc msr pae cx8 apic sep cmov pat pse36 clflush mmx fxsr sse sse2\n\n");
        }
        ProcFileKind::Uptime => {
            let j = jiffies();
            let sec = j / HZ;
            let cs = (j % HZ) * 100 / HZ;
            let _ = write!(out, "{}.{:02} 0.00\n", sec, cs);
        }
        ProcFileKind::Version => {
            out.push_str("Linux version 6.6.0-tinyos (tinyos@qemu) (gcc) #1 SMP PREEMPT\n");
        }
        ProcFileKind::Mounts => {
            out = vfs_mounts_text();
        }
        ProcFileKind::Loadavg => {
            let _ = write!(out, "0.00 0.00 0.00 1/1 {}\n", current().pid);
        }
        ProcFileKind::Filesystems => {
            out.push_str("nodev\tproc\nnodev\tsysfs\nnodev\ttmpfs\n\tramfs\n\trootfs\n");
        }
        ProcFileKind::Stat => {
            let j = jiffies();
            let _ = write!(
                out,
                "cpu  {} 0 {} {} 0 0 0 0 0 0\ncpu0 {} 0 {} {} 0 0 0 0 0 0\n",
                j / 2, j / 2, j / 2, j / 2, j / 2, j / 2
            );
            let _ = write!(
                out,
                "btime {}\nprocesses 1\nprocs_running 1\nprocs_blocked 0\n",
                boot_epoch()
            );
        }
        ProcFileKind::Devices => {
            out.push_str("Character devices:\n  1 null\n  1 zero\n  1 full\n  1 random\n  1 urandom\n  4 ttyS0\n  5 tty\n  5 console\n");
        }
        ProcFileKind::Cmdline => {
            if let Some(c) = BOOT_CMDLINE.lock().as_ref() {
                out.push_str(c);
            }
            out.push('\n');
        }
        ProcFileKind::PidStat(pid) => {
            if let Some(t) = task_find(pid) {
                append_task_stat(&mut out, &t);
            }
        }
        ProcFileKind::PidStatus(pid) => {
            if let Some(t) = task_find(pid) {
                append_task_status(&mut out, &t);
            }
        }
        ProcFileKind::PidCmdline(pid) => {
            if let Some(t) = task_find(pid) {
                let cmd = t.cmdline_bytes();
                if !cmd.is_empty() {
                    return Some(cmd);
                }
                let mut comm = t.comm_string().into_bytes();
                comm.push(0);
                return Some(comm);
            }
        }
        ProcFileKind::PidComm(pid) => {
            if let Some(t) = task_find(pid) {
                let _ = writeln!(out, "{}", t.comm_string());
            }
        }
        ProcFileKind::PidStatm(pid) => {
            let vsz = match task_find(pid) {
                Some(t) => t.vsize(),
                None => 0,
            };
            let _ = write!(out, "{} 0 0 0 0 0 0\n", vsz / PAGE_SIZE);
        }
        ProcFileKind::PidMaps(pid) => {
            if let Some(t) = task_find(pid) {
                for (start, end, prot) in t.mm_vmas() {
                    let _ = writeln!(
                        out,
                        "{:x}-{:x} {}{}{}p 00000000 00:00 0",
                        start,
                        end,
                        if prot & 1 != 0 { 'r' } else { '-' },
                        if prot & 2 != 0 { 'w' } else { '-' },
                        if prot & 4 != 0 { 'x' } else { '-' }
                    );
                }
            }
        }
    }
    Some(out.into_bytes())
}
