use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use crate::arch::{
    write_cr3, wrmsr, Trapframe, HZ, MSR_FS_BASE, MSR_KERNEL_GS_BASE, PAGE_SIZE,
    USER_MMAP_TOP, USER_STACK_SIZE, USER_TOP,
};
use crate::errno::*;
use crate::fs::epoll::{epoll_ctl, epoll_wait, EventFd, Epoll};
use crate::fs::pipe::{pipe_readable_count, Pipe};
use crate::fs::{
    file_getdents64, file_lseek, file_poll_events, file_pread, file_pwrite, file_read, file_write,
    root_inode, vfs_access, vfs_getcwd, vfs_link, vfs_lookup, vfs_lookup_nofollow,
    vfs_mkdir, vfs_mknod, vfs_mount, vfs_openat, vfs_readlink, vfs_rename, vfs_stat, vfs_statfs,
    vfs_symlink, vfs_truncate, vfs_umount, vfs_unlink, CharData, File, Inode, InodeKind,
    KStat,
};
use crate::mem::mm::{
    copy_from_user, copy_from_user_value, copy_str_from_user, copy_to_user, copy_to_user_value,
    fill_user_zero,
};
use crate::mem::pmm;
use crate::mem::vmm::{pt_unmap_range, PROT_EXEC, PROT_READ, PROT_WRITE, PTE_ADDR_MASK};
use crate::proc::process::{do_clone3, do_execve, do_exit, do_exit_group, do_fork};
use crate::proc::signal::{send_signal, take_stop_signal, stop_current_signal};
use crate::proc::{
    current, current_mm, fd_get_current, futex_wake_mm, jiffies, signal_pending_current, sleep_on,
    task_find, task_list, task_remove, PosixTimer, Task, TASK_SLEEPING, TASK_STOPPED,
    TASK_ZOMBIE,
};
use crate::sysdefs::*;
use crate::time::{
    boot_epoch, clock_monotonic, clock_realtime, set_boot_epoch, time_ns_since_boot, Timespec,
};

const POLL_CHAN: u64 = u64::MAX - 1;
const SIGWAIT_CHAN: u64 = u64::MAX - 2;
const PAUSE_CHAN: u64 = u64::MAX - 3;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KPollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rlimit {
    cur: u64,
    max: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timeval {
    tv_sec: i64,
    tv_usec: i64,
}

fn neg(e: i32) -> i64 {
    -(e as i64)
}

fn copy_out_value<T: Copy>(addr: u64, val: &T) -> i64 {
    if addr == 0 {
        return 0;
    }
    match copy_to_user_value(addr, val) {
        Ok(()) => 0,
        Err(e) => neg(e),
    }
}

fn fd_get(fd: i32) -> Option<Arc<File>> {
    fd_get_current(fd)
}

fn fd_install(file: Arc<File>, cloexec: bool) -> Result<i32, i32> {
    current().fd_install(file, cloexec)
}

fn fd_install_at(file: Arc<File>, fd: i32, cloexec: bool) -> Result<i32, i32> {
    if fd < 0 || fd as usize >= NR_FD {
        return Err(EBADF);
    }
    current().fd_install_at(fd, file, cloexec)
}

fn start_inode(dirfd: i32) -> Result<Arc<Inode>, i32> {
    if dirfd == AT_FDCWD {
        return current().cwd_inode().ok_or(ENOENT);
    }
    let f = fd_get(dirfd).ok_or(EBADF)?;
    if !f.inode.is_dir() {
        return Err(ENOTDIR);
    }
    Ok(f.inode.clone())
}

fn copy_path(uptr: u64) -> Result<alloc::string::String, i32> {
    if uptr == 0 {
        return Err(EFAULT);
    }
    copy_str_from_user(uptr, PATH_MAX)
}

// ======================= basic I/O =======================

fn do_read_one(f: &File, ubuf: u64, count: usize) -> i64 {
    if count == 0 {
        return 0;
    }
    let count = count.min(0x7fff_f000);
    let n = count.min(4096);
    let mut buf = [0u8; 4096];
    match file_read(f, &mut buf[..n]) {
        Ok(r) => {
            if r > 0 && copy_to_user(ubuf, &buf[..r]).is_err() {
                return neg(EFAULT);
            }
            r as i64
        }
        Err(e) => neg(e),
    }
}

fn do_write_one(f: &File, ubuf: u64, count: usize) -> i64 {
    let count = count.min(0x7fff_f000);
    let mut done = 0usize;
    let mut buf = [0u8; 4096];
    while done < count {
        let chunk = (count - done).min(4096);
        if copy_from_user(ubuf + done as u64, &mut buf[..chunk]).is_err() {
            return if done > 0 { done as i64 } else { neg(EFAULT) };
        }
        match file_write(f, &buf[..chunk]) {
            Ok(r) => {
                done += r;
                if r < chunk {
                    break;
                }
            }
            Err(e) => {
                return if done > 0 { done as i64 } else { neg(e) };
            }
        }
    }
    done as i64
}

// ======================= stat / poll =======================

fn fill_statx(st: &KStat) -> [u8; 256] {
    let mut buf = [0u8; 256];
    let mask: u32 = 0x7ff;
    let blksize: u32 = 4096;
    buf[0..4].copy_from_slice(&mask.to_ne_bytes());
    buf[4..8].copy_from_slice(&blksize.to_ne_bytes());
    buf[16..20].copy_from_slice(&(st.st_nlink as u32).to_ne_bytes());
    buf[20..24].copy_from_slice(&st.st_uid.to_ne_bytes());
    buf[24..28].copy_from_slice(&st.st_gid.to_ne_bytes());
    buf[28..30].copy_from_slice(&(st.st_mode as u16).to_ne_bytes());
    buf[32..40].copy_from_slice(&st.st_ino.to_ne_bytes());
    buf[40..48].copy_from_slice(&(st.st_size as u64).to_ne_bytes());
    buf[48..56].copy_from_slice(&(st.st_blocks as u64).to_ne_bytes());
    let ts_at = (st.st_atime as i64, st.st_atime_nsec as u32, 0i32);
    buf[64..72].copy_from_slice(&ts_at.0.to_ne_bytes());
    buf[72..76].copy_from_slice(&ts_at.1.to_ne_bytes());
    buf[76..80].copy_from_slice(&ts_at.2.to_ne_bytes());
    let ts_ct = (st.st_ctime as i64, st.st_ctime_nsec as u32, 0i32);
    buf[96..104].copy_from_slice(&ts_ct.0.to_ne_bytes());
    buf[104..108].copy_from_slice(&ts_ct.1.to_ne_bytes());
    buf[108..112].copy_from_slice(&ts_ct.2.to_ne_bytes());
    let ts_mt = (st.st_mtime as i64, st.st_mtime_nsec as u32, 0i32);
    buf[112..120].copy_from_slice(&ts_mt.0.to_ne_bytes());
    buf[120..124].copy_from_slice(&ts_mt.1.to_ne_bytes());
    buf[124..128].copy_from_slice(&ts_mt.2.to_ne_bytes());
    let rdev_major = ((st.st_rdev >> 8) & 0xff) as u32;
    let rdev_minor = (st.st_rdev & 0xff) as u32;
    buf[128..132].copy_from_slice(&rdev_major.to_ne_bytes());
    buf[132..136].copy_from_slice(&rdev_minor.to_ne_bytes());
    buf[136..140].copy_from_slice(&0u32.to_ne_bytes());
    buf[140..144].copy_from_slice(&1u32.to_ne_bytes());
    buf
}

fn do_fstat_fd(fd: i32, ubuf: u64) -> i64 {
    let f = match fd_get(fd) {
        Some(f) => f,
        None => return neg(EBADF),
    };
    let mut st = vfs_stat(&f.inode);
    if is_fifo(f.inode.mode()) {
        if let InodeKind::Fifo(pipe) = &f.inode.kind {
            st.st_size = pipe_readable_count(pipe) as i64;
        }
    }
    match copy_to_user_value(ubuf, &st) {
        Ok(()) => 0,
        Err(e) => neg(e),
    }
}

fn do_stat_at(dirfd: i32, path: &str, ubuf: u64, flags: i32) -> i64 {
    let start = match start_inode(dirfd) {
        Ok(s) => s,
        Err(e) => return neg(e),
    };
    let ino = if flags & AT_EMPTY_PATH != 0 && path.is_empty() && dirfd != AT_FDCWD {
        start
    } else {
        match vfs_lookup(&start, path, flags & AT_SYMLINK_NOFOLLOW == 0) {
            Ok(i) => i,
            Err(e) => return neg(e),
        }
    };
    let st = vfs_stat(&ino);
    if ubuf != 0 {
        if copy_to_user_value(ubuf, &st).is_err() {
            return neg(EFAULT);
        }
    }
    0
}

fn do_poll(kfds: &mut [KPollFd], timeout_ms: i32) -> i64 {
    let deadline = if timeout_ms > 0 {
        jiffies() + ((timeout_ms as u64) * HZ + 999) / 1000
    } else {
        0
    };
    loop {
        crate::net::net_poll();
        let mut ready = 0i64;
        for pfd in kfds.iter_mut() {
            pfd.revents = 0;
            if pfd.fd < 0 {
                continue;
            }
            let f = match fd_get(pfd.fd) {
                Some(f) => f,
                None => {
                    pfd.revents = POLLNVAL;
                    ready += 1;
                    continue;
                }
            };
            let ev = file_poll_events(&f, pfd.events);
            pfd.revents = ev;
            if ev != 0 {
                ready += 1;
            }
        }
        if ready != 0 || timeout_ms == 0 {
            return ready;
        }
        if deadline != 0 && jiffies() >= deadline {
            return 0;
        }
        if signal_pending_current() {
            return neg(EINTR);
        }
        let mut wake = jiffies() + 1;
        if deadline != 0 && deadline < wake {
            wake = deadline;
        }
        if sleep_on(POLL_CHAN, wake, true).is_err() {
            return neg(EINTR);
        }
    }
}

fn sys_poll(ufds: u64, nfds_u: u64, timeout_ms: i32) -> i64 {
    if nfds_u > 4096 {
        return neg(EINVAL);
    }
    let nfds = nfds_u as usize;
    if nfds == 0 {
        if timeout_ms > 0 {
            let _ = sleep_on(
                POLL_CHAN,
                jiffies() + (timeout_ms as u64) * HZ / 1000 + 1,
                true,
            );
        }
        return 0;
    }
    let mut raw = vec![0u8; nfds * 8];
    if copy_from_user(ufds, &mut raw).is_err() {
        return neg(EFAULT);
    }
    let mut kfds = Vec::with_capacity(nfds);
    for i in 0..nfds {
        let b = &raw[i * 8..i * 8 + 8];
        kfds.push(KPollFd {
            fd: i32::from_ne_bytes(b[0..4].try_into().unwrap()),
            events: i16::from_ne_bytes(b[4..6].try_into().unwrap()),
            revents: i16::from_ne_bytes(b[6..8].try_into().unwrap()),
        });
    }
    let r = do_poll(&mut kfds, timeout_ms);
    if r >= 0 {
        for i in 0..nfds {
            let b = &mut raw[i * 8..i * 8 + 8];
            b[0..4].copy_from_slice(&kfds[i].fd.to_ne_bytes());
            b[4..6].copy_from_slice(&kfds[i].events.to_ne_bytes());
            b[6..8].copy_from_slice(&kfds[i].revents.to_ne_bytes());
        }
        if copy_to_user(ufds, &raw).is_err() {
            return neg(EFAULT);
        }
    }
    r
}

fn sys_ppoll(ufds: u64, nfds_u: u64, uts: u64) -> i64 {
    let mut timeout = -1i32;
    if uts != 0 {
        let mut ts = Timespec::default();
        if copy_from_user_value(uts, &mut ts).is_err() {
            return neg(EFAULT);
        }
        if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
            return neg(EINVAL);
        }
        let ms = ts.tv_sec.saturating_mul(1000) + (ts.tv_nsec + 999_999) / 1_000_000;
        timeout = if ms > 0x7fff_ffff {
            0x7fff_ffff
        } else {
            ms as i32
        };
    }
    sys_poll(ufds, nfds_u, timeout)
}

fn fdset_isset(set: u64, fd: i32) -> bool {
    if set == 0 {
        return false;
    }
    let mut b = [0u8; 1];
    if copy_from_user(set + (fd / 8) as u64, &mut b).is_err() {
        return false;
    }
    (b[0] >> (fd % 8)) & 1 != 0
}

fn fdset_put(set: u64, fd: i32, val: bool) {
    if set == 0 {
        return;
    }
    let mut b = [0u8; 1];
    let _ = copy_from_user(set + (fd / 8) as u64, &mut b);
    if val {
        b[0] |= 1u8 << (fd % 8);
    } else {
        b[0] &= !(1u8 << (fd % 8));
    }
    let _ = copy_to_user(set + (fd / 8) as u64, &b);
}

fn do_select(nfds: i32, ur: u64, uw: u64, ue: u64, timeout_ms: i32) -> i64 {
    if nfds < 0 || nfds > 1024 {
        return neg(EINVAL);
    }
    if nfds == 0 {
        if timeout_ms > 0 {
            let _ = sleep_on(
                POLL_CHAN,
                jiffies() + (timeout_ms as u64) * HZ / 1000 + 1,
                true,
            );
        }
        return 0;
    }
    let mut kfds: Vec<KPollFd> = Vec::new();
    for fd in 0..nfds {
        let r = fdset_isset(ur, fd);
        let w = fdset_isset(uw, fd);
        let e = fdset_isset(ue, fd);
        if !r && !w && !e {
            continue;
        }
        let mut events = 0i16;
        if r {
            events |= POLLIN;
        }
        if w {
            events |= POLLOUT;
        }
        if e {
            events |= POLLPRI;
        }
        kfds.push(KPollFd { fd, events, revents: 0 });
    }
    let mut ret = do_poll(&mut kfds, timeout_ms);
    if ret >= 0 {
        let mut count = 0i64;
        for p in kfds.iter() {
            let r = fdset_isset(ur, p.fd);
            let w = fdset_isset(uw, p.fd);
            let e = fdset_isset(ue, p.fd);
            let rev = p.revents;
            let rr = rev & (POLLIN | POLLHUP | POLLERR | POLLNVAL) != 0;
            let ww = rev & (POLLOUT | POLLERR | POLLHUP | POLLNVAL) != 0;
            let ee = rev & (POLLPRI | POLLERR | POLLNVAL) != 0;
            if r {
                fdset_put(ur, p.fd, rr);
            }
            if w {
                fdset_put(uw, p.fd, ww);
            }
            if e {
                fdset_put(ue, p.fd, ee);
            }
            if (r && rr) || (w && ww) || (e && ee) {
                count += 1;
            }
        }
        ret = count;
    }
    ret
}

// ======================= futex =======================

fn sys_futex(uaddr: u64, op: i32, val: u32, utime: u64, _uaddr2: u64, _val3: u32) -> i64 {
    let cmd = op & 0x7f;
    let clockrt = op & 256 != 0;
    if cmd == 0 || cmd == 9 {
        if uaddr & 3 != 0 {
            return neg(EINVAL);
        }
        let mut cur = [0u8; 4];
        if copy_from_user(uaddr, &mut cur).is_err() {
            return neg(EFAULT);
        }
        if u32::from_ne_bytes(cur) != val {
            return neg(EAGAIN);
        }
        let mut deadline = 0u64;
        if utime != 0 {
            let mut ts = Timespec::default();
            if copy_from_user_value(utime, &mut ts).is_err() {
                return neg(EFAULT);
            }
            if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                return neg(EINVAL);
            }
            let ns = (ts.tv_sec as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(ts.tv_nsec as u64);
            if cmd == 0 {
                deadline = jiffies() + ((ns as u128 * HZ as u128 + 999_999_999) / 1_000_000_000) as u64;
            } else {
                let now = time_ns_since_boot()
                    + if clockrt { boot_epoch() * 1_000_000_000 } else { 0 };
                if ns <= now {
                    return neg(ETIMEDOUT);
                }
                deadline = jiffies()
                    + (((ns - now) as u128 * HZ as u128 + 999_999_999) / 1_000_000_000) as u64;
            }
        }
        loop {
            if signal_pending_current() {
                return neg(EINTR);
            }
            if copy_from_user(uaddr, &mut cur).is_ok() && u32::from_ne_bytes(cur) != val {
                return neg(EAGAIN);
            }
            let t = current();
            t.futex_addr.store(uaddr, Ordering::Relaxed);
            t.wait_chan.store(0, Ordering::Relaxed);
            t.wake_tick.store(deadline, Ordering::Relaxed);
            t.sleep_intr.store(true, Ordering::Relaxed);
            t.set_state(TASK_SLEEPING);
            crate::proc::schedule();
            current().futex_addr.store(0, Ordering::Relaxed);
            current().wake_tick.store(0, Ordering::Relaxed);
            if signal_pending_current() {
                return neg(EINTR);
            }
            if deadline != 0 && jiffies() >= deadline {
                return neg(ETIMEDOUT);
            }
            return 0;
        }
    }
    if cmd == 1 || cmd == 10 {
        if uaddr & 3 != 0 {
            return neg(EINVAL);
        }
        let mm = match current_mm() {
            Some(m) => m,
            None => return neg(EINVAL),
        };
        let tasks = task_list();
        let mut count = 0i32;
        for t in tasks.iter() {
            if t.state() == TASK_SLEEPING && t.futex_addr.load(Ordering::Relaxed) == uaddr {
                if let Some(tmm) = t.mm_arc() {
                    if Arc::ptr_eq(&tmm, &mm) {
                        count += 1;
                    }
                }
            }
        }
        let n = (val as i32).min(count);
        futex_wake_mm(&mm, uaddr, n) as i64
    } else {
        neg(ENOSYS)
    }
}

// ======================= wait / time / signals =======================

fn sys_wait4(pid: i32, wstatus_u: u64, options: i32, rusage_u: u64) -> i64 {
    loop {
        let mut found = false;
        let mut have_child = false;
        let mut status = 0i32;
        let mut rpid = 0i32;
        {
            let tasks = task_list();
            let cur = current();
            for c in tasks.iter() {
                if c.pid != c.tgid {
                    continue;
                }
                if c.ppid() != cur.tgid {
                    continue;
                }
                if pid > 0 && c.pid != pid {
                    continue;
                }
                if pid == 0 && c.pgrp() != cur.pgrp() {
                    continue;
                }
                if pid < -1 && c.pgrp() != -pid {
                    continue;
                }
                have_child = true;
                if c.state() == TASK_ZOMBIE {
                    found = true;
                    rpid = c.pid;
                    status = c.exit_code.load(Ordering::Relaxed);
                    task_remove(c);
                    break;
                }
                if c.continued_flag.load(Ordering::Relaxed) && options & 8 != 0 {
                    c.continued_flag.store(false, Ordering::Relaxed);
                    found = true;
                    rpid = c.pid;
                    status = 0xffff;
                    break;
                }
                if c.state() == TASK_STOPPED
                    && !c.stop_reported.load(Ordering::Relaxed)
                    && options & 2 != 0
                {
                    c.stop_reported.store(true, Ordering::Relaxed);
                    found = true;
                    rpid = c.pid;
                    status = ((c.stop_sig.load(Ordering::Relaxed) & 0xff) << 8) | 0x7f;
                    break;
                }
            }
        }
        if found {
            if wstatus_u != 0 && copy_to_user(wstatus_u, &status.to_ne_bytes()).is_err() {
                return neg(EFAULT);
            }
            if rusage_u != 0 && fill_user_zero(rusage_u, 144).is_err() {
                return neg(EFAULT);
            }
            return rpid as i64;
        }
        if !have_child {
            return neg(ECHILD);
        }
        if options & 1 != 0 {
            return 0;
        }
        let chan = current() as *const Task as u64;
        if sleep_on(chan, 0, true).is_err() {
            return neg(EINTR);
        }
    }
}

fn do_nanosleep_common(urem: u64, deadline: u64) -> i64 {
    loop {
        let r = sleep_on(SIGWAIT_CHAN, deadline, true);
        if r.is_err() {
            let stopsig = take_stop_signal(current());
            if stopsig != 0 {
                stop_current_signal(stopsig);
                if jiffies() >= deadline {
                    return 0;
                }
                continue;
            }
            if urem != 0 {
                let remain = if deadline > jiffies() { deadline - jiffies() } else { 0 };
                let rem = Timespec {
                    tv_sec: (remain / HZ) as i64,
                    tv_nsec: ((remain % HZ) * (1_000_000_000 / HZ)) as i64,
                };
                let _ = copy_to_user_value(urem, &rem);
            }
            return neg(EINTR);
        }
        if jiffies() >= deadline {
            return 0;
        }
    }
}

fn sys_clock_gettime(clk: i32, uts: u64) -> i64 {
    let ts = match clk {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => clock_realtime(),
        CLOCK_MONOTONIC
        | CLOCK_MONOTONIC_RAW
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_BOOTTIME
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID => clock_monotonic(),
        _ => return neg(EINVAL),
    };
    copy_out_value(uts, &ts)
}

fn sys_rt_sigaction(sig: i32, uact: u64, uold: u64, sigsetsize: u64) -> i64 {
    if sig < 1 || sig as usize > NSIG || sigsetsize != 8 {
        return neg(EINVAL);
    }
    let sa = match current().sigacts_arc() {
        Some(sa) => sa,
        None => return neg(EINVAL),
    };
    let idx = (sig - 1) as usize;
    if uold != 0 {
        let old = sa.lock()[idx];
        if copy_to_user_value(uold, &old).is_err() {
            return neg(EFAULT);
        }
    }
    if uact != 0 {
        let mut nw = crate::proc::signal::SigAction {
            handler: SIG_DFL,
            flags: 0,
            restorer: 0,
            mask: 0,
        };
        if copy_from_user_value(uact, &mut nw).is_err() {
            return neg(EFAULT);
        }
        if sig == SIGKILL || sig == SIGSTOP {
            if nw.handler != SIG_DFL && nw.handler != SIG_IGN {
                return neg(EINVAL);
            }
        } else {
            nw.mask &= !((1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1)));
            sa.lock()[idx] = nw;
        }
    }
    0
}

fn sys_rt_sigprocmask(how: i32, uset: u64, uold: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != 8 {
        return neg(EINVAL);
    }
    let t = current();
    let old = t.sig_blocked.load(Ordering::Relaxed);
    if uold != 0 {
        if copy_to_user(uold, &old.to_ne_bytes()).is_err() {
            return neg(EFAULT);
        }
    }
    if uset != 0 {
        let mut raw = [0u8; 8];
        if copy_from_user(uset, &mut raw).is_err() {
            return neg(EFAULT);
        }
        let set = u64::from_ne_bytes(raw);
        let mut nb = old;
        match how {
            SIG_BLOCK => nb |= set,
            SIG_UNBLOCK => nb &= !set,
            SIG_SETMASK => nb = set,
            _ => return neg(EINVAL),
        }
        nb &= !((1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1)));
        t.sig_blocked.store(nb, Ordering::Relaxed);
    }
    0
}

fn sys_kill(pid: i32, sig: i32) -> i64 {
    if !(0..=NSIG as i32).contains(&sig) {
        return neg(EINVAL);
    }
    if pid > 0 {
        let t = match task_find(pid) {
            Some(t) => t,
            None => return neg(ESRCH),
        };
        if sig != 0 {
            send_signal(&t, sig);
        }
        return 0;
    }
    let pgrp = if pid == 0 { current().pgrp() } else { -pid };
    if sig == 0 {
        return 0;
    }
    crate::proc::send_signal_pgrp(pgrp, sig) as i64
}

fn sys_sigsuspend(uset: u64) -> i64 {
    let mut raw = [0u8; 8];
    if copy_from_user(uset, &mut raw).is_err() {
        return neg(EFAULT);
    }
    let set = u64::from_ne_bytes(raw);
    let old = current().sig_blocked.load(Ordering::Relaxed);
    let tmp = set & !((1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1)));
    loop {
        current().sig_blocked.store(tmp, Ordering::Relaxed);
        let r = sleep_on(SIGWAIT_CHAN, 0, true);
        if r.is_err() {
            break;
        }
    }
    current().sig_saved_mask.store(old, Ordering::Relaxed);
    current().sig_saved_valid.store(true, Ordering::Relaxed);
    neg(EINTR)
}

// ======================= memory syscalls =======================

fn sys_brk(addr: u64) -> i64 {
    let mm = match current_mm() {
        Some(m) => m,
        None => return 0,
    };
    let (brk_start, cur) = {
        let st = mm.state.lock();
        (st.brk_start, st.brk_end)
    };
    if addr == 0 || addr < brk_start {
        return cur as i64;
    }
    let oldend = crate::mem::align_up(cur, PAGE_SIZE);
    let newend = crate::mem::align_up(addr, PAGE_SIZE);
    if newend < oldend {
        let _ = mm.unmap_range(newend, oldend);
    } else if newend > oldend {
        if newend > USER_MMAP_TOP {
            return cur as i64;
        }
        {
            let st = mm.state.lock();
            for v in st.vmas.iter() {
                if v.start < newend && v.end > oldend {
                    return cur as i64;
                }
            }
        }
        if mm
            .add_vma(oldend, newend, PROT_READ | PROT_WRITE, true, None, 0)
            .is_err()
        {
            return cur as i64;
        }
    }
    mm.state.lock().brk_end = addr;
    addr as i64
}

fn sys_mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: i64, pgoff: u64) -> i64 {
    if len == 0 || len > USER_TOP {
        return neg(EINVAL);
    }
    let len = crate::mem::align_up(len, PAGE_SIZE);
    if len == 0 {
        return neg(ENOMEM);
    }
    let p = (prot & (PROT_READ | PROT_WRITE | PROT_EXEC) as u64) as u32;
    let is_anon = flags & MAP_ANONYMOUS != 0 || fd < 0;
    let mut file_ino: Option<Arc<Inode>> = None;
    if !is_anon {
        let f = match fd_get(fd as i32) {
            Some(f) => f,
            None => return neg(EBADF),
        };
        if !is_reg(f.inode.mode()) {
            return neg(ENODEV);
        }
        file_ino = Some(f.inode.clone());
    }
    if pgoff & (PAGE_SIZE - 1) != 0 {
        return neg(EINVAL);
    }
    let mm = match current_mm() {
        Some(m) => m,
        None => return neg(EINVAL),
    };
    let mut start = 0u64;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    if fixed {
        if addr & (PAGE_SIZE - 1) != 0 {
            return neg(EINVAL);
        }
        start = addr;
    } else if addr != 0 {
        let hint = crate::mem::align_down(addr, PAGE_SIZE);
        if hint >= 0x20_0000 && hint <= USER_TOP - len {
            let st = mm.state.lock();
            let overlap = st.vmas.iter().any(|v| v.start < hint + len && v.end > hint);
            drop(st);
            if !overlap {
                start = hint;
            }
        }
    }
    if start == 0 {
        start = match mm.find_free_area(len) {
            Some(s) => s,
            None => return neg(ENOMEM),
        };
    }
    if start < 0x20_0000 || start > USER_TOP - len {
        return neg(EINVAL);
    }
    let overlap = {
        let st = mm.state.lock();
        st.vmas.iter().any(|v| v.start < start + len && v.end > start)
    };
    if fixed {
        if flags & MAP_FIXED_NOREPLACE != 0 && overlap {
            return neg(EEXIST);
        }
        let _ = mm.unmap_range(start, start + len);
    } else if overlap {
        return neg(ENOMEM);
    }
    if mm
        .add_vma(start, start + len, p, is_anon, file_ino, pgoff / PAGE_SIZE)
        .is_err()
    {
        return neg(ENOMEM);
    }
    start as i64
}

fn sys_mremap(old_addr: u64, old_size: u64, new_size: u64, flags: u64, new_addr: u64) -> i64 {
    if old_addr & (PAGE_SIZE - 1) != 0 {
        return neg(EINVAL);
    }
    if new_size == 0 {
        return neg(EINVAL);
    }
    let old_size = crate::mem::align_up(old_size, PAGE_SIZE);
    let new_size = crate::mem::align_up(new_size, PAGE_SIZE);
    let mm = match current_mm() {
        Some(m) => m,
        None => return neg(EINVAL),
    };
    let info = match mm.find_vma_bounds(old_addr) {
        Some(v) => v,
        None => return neg(EFAULT),
    };
    let (v_start, v_end, v_prot, v_anon, v_inode, v_pgoff) = info;
    if new_size <= old_size {
        if new_size < old_size {
            let _ = mm.unmap_range(old_addr + new_size, old_addr + old_size);
        }
        return old_addr as i64;
    }
    let mut can_extend = v_start == old_addr && v_end == old_addr + old_size;
    if can_extend {
        if old_addr > USER_TOP - new_size {
            can_extend = false;
        } else {
            let mut st = mm.state.lock();
            let mut found_idx = None;
            for (i, w) in st.vmas.iter().enumerate() {
                if w.start == v_start && w.end == v_end {
                    found_idx = Some(i);
                }
                if w.start < old_addr + new_size && w.end > old_addr + old_size {
                    can_extend = false;
                    break;
                }
            }
            if can_extend {
                if let Some(i) = found_idx {
                    st.vmas[i].end = old_addr + new_size;
                } else {
                    can_extend = false;
                }
            }
        }
    }
    if can_extend {
        return old_addr as i64;
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return neg(ENOMEM);
    }
    let dest = if flags & MREMAP_FIXED != 0 {
        if new_addr & (PAGE_SIZE - 1) != 0 {
            return neg(EINVAL);
        }
        new_addr
    } else {
        match mm.find_free_area(new_size) {
            Some(d) => d,
            None => return neg(ENOMEM),
        }
    };
    if dest < 0x20_0000 || dest > USER_TOP - new_size {
        return neg(EINVAL);
    }
    if flags & MREMAP_FIXED != 0 {
        let _ = mm.unmap_range(dest, dest + new_size);
    } else {
        let st = mm.state.lock();
        if st.vmas.iter().any(|w| w.start < dest + new_size && w.end > dest) {
            return neg(ENOMEM);
        }
    }
    let new_pgoff = v_pgoff + (old_addr - v_start) / PAGE_SIZE;
    if mm
        .add_vma(dest, dest + new_size, v_prot, v_anon, v_inode, new_pgoff)
        .is_err()
    {
        return neg(ENOMEM);
    }
    let copy_len = old_size.min(new_size);
    let mut off = 0u64;
    while off < copy_len {
        let pa = mm.translate(old_addr + off);
        if pa != 0 {
            let page = unsafe {
                core::slice::from_raw_parts(
                    crate::mem::phys_to_virt(pa & PTE_ADDR_MASK) as *const u8,
                    PAGE_SIZE as usize,
                )
            };
            if mm.write_mm(dest + off, page).is_err() {
                return neg(EFAULT);
            }
        }
        off += PAGE_SIZE;
    }
    let _ = mm.unmap_range(old_addr, old_addr + old_size);
    dest as i64
}

fn sys_madvise(addr: u64, len: u64, advice: u64) -> i64 {
    if addr & (PAGE_SIZE - 1) != 0 {
        return neg(EINVAL);
    }
    if advice > 23 || advice == 5 || advice == 6 || advice == 7 {
        return neg(EINVAL);
    }
    if len == 0 {
        return 0;
    }
    let mm = match current_mm() {
        Some(m) => m,
        None => return neg(EINVAL),
    };
    if !mm.range_mapped(addr, len) {
        return neg(ENOMEM);
    }
    if advice == 4 || advice == 8 {
        let mut end = addr.wrapping_add(len);
        if end < addr {
            end = USER_TOP;
        }
        pt_unmap_range(mm.pml4_phys, addr, end);
        write_cr3(mm.pml4_phys);
    }
    0
}

fn sys_msync(addr: u64, len: u64, flags: u64) -> i64 {
    if flags & !7 != 0 {
        return neg(EINVAL);
    }
    if flags & 4 != 0 && flags & 1 != 0 {
        return neg(EINVAL);
    }
    if flags & 5 == 0 {
        return neg(EINVAL);
    }
    if addr & (PAGE_SIZE - 1) != 0 {
        return neg(EINVAL);
    }
    if len == 0 {
        return 0;
    }
    let mm = match current_mm() {
        Some(m) => m,
        None => return neg(EINVAL),
    };
    if !mm.range_mapped(addr, len) {
        return neg(ENOMEM);
    }
    0
}

fn sys_mincore(addr: u64, len: u64, vec: u64) -> i64 {
    if addr & (PAGE_SIZE - 1) != 0 {
        return neg(EINVAL);
    }
    if len == 0 {
        return 0;
    }
    if vec == 0 {
        return neg(EFAULT);
    }
    let mm = match current_mm() {
        Some(m) => m,
        None => return neg(EINVAL),
    };
    if !mm.range_mapped(addr, len) {
        return neg(ENOMEM);
    }
    let pages = (len + PAGE_SIZE - 1) / PAGE_SIZE;
    if pages > (1 << 20) {
        return neg(EINVAL);
    }
    for i in 0..pages {
        let present = if mm.translate(addr + i * PAGE_SIZE) != 0 { 1u8 } else { 0u8 };
        if copy_to_user(vec + i, &[present]).is_err() {
            return neg(EFAULT);
        }
    }
    0
}

// ======================= filesystem helpers =======================

fn do_openat(dirfd: i32, path: &str, flags: i32, mode: u32) -> i64 {
    let start = match start_inode(dirfd) {
        Ok(s) => s,
        Err(e) => return neg(e),
    };
    let f = match vfs_openat(&start, path, flags, mode) {
        Ok(f) => f,
        Err(e) => return neg(e),
    };
    match fd_install(f, flags & O_CLOEXEC != 0) {
        Ok(fd) => fd as i64,
        Err(e) => neg(e),
    }
}

fn do_pipe2(ufds: u64, flags: i32) -> i64 {
    let pipe = Pipe::new_connected();
    let ino = Inode::new(S_IFIFO | 0o600, InodeKind::Fifo(pipe), 0);
    let nonblock = if flags & O_NONBLOCK != 0 { O_NONBLOCK } else { 0 };
    let rf = File::new(ino.clone(), O_RDONLY | nonblock);
    let wf = File::new(ino, O_WRONLY | nonblock);
    let cloexec = flags & O_CLOEXEC != 0;
    let rfd = match fd_install(rf.clone(), cloexec) {
        Ok(fd) => fd,
        Err(e) => return neg(e),
    };
    let wfd = match fd_install(wf, cloexec) {
        Ok(fd) => fd,
        Err(e) => {
            if let Some(ft) = current().fdtab_arc() {
                ft.lock().files[rfd as usize] = None;
            }
            return neg(e);
        }
    };
    let fds = [rfd as i32, wfd as i32];
    if copy_to_user_value(ufds, &fds).is_err() {
        if let Some(ft) = current().fdtab_arc() {
            let mut g = ft.lock();
            g.files[rfd as usize] = None;
            g.files[wfd as usize] = None;
        }
        return neg(EFAULT);
    }
    0
}

fn do_readlinkat(dirfd: i32, path: &str, ubuf: u64, usize: u64) -> i64 {
    if usize == 0 {
        return neg(EINVAL);
    }
    let start = match start_inode(dirfd) {
        Ok(s) => s,
        Err(e) => return neg(e),
    };
    let ino = match vfs_lookup(&start, path, false) {
        Ok(i) => i,
        Err(e) => return neg(e),
    };
    if !is_lnk(ino.mode()) {
        return neg(EINVAL);
    }
    let target = match vfs_readlink(&ino) {
        Ok(t) => t,
        Err(e) => return neg(e),
    };
    let cap = usize.min((PATH_MAX - 1) as u64) as usize;
    let bytes = target.as_bytes();
    let n = bytes.len().min(cap);
    if copy_to_user(ubuf, &bytes[..n]).is_err() {
        return neg(EFAULT);
    }
    n as i64
}

fn do_unlinkat(dirfd: i32, path: &str, flags: i32) -> i64 {
    let start = match start_inode(dirfd) {
        Ok(s) => s,
        Err(e) => return neg(e),
    };
    vfs_unlink(&start, path, flags & AT_REMOVEDIR != 0) as i64
}

fn sys_utimensat(dirfd: i32, upath: u64, utimes: u64, flags: i32) -> i64 {
    let ts: [Timespec; 2];
    if utimes != 0 {
        let mut raw = [0u8; 32];
        if copy_from_user(utimes, &mut raw).is_err() {
            return neg(EFAULT);
        }
        let mut arr = [Timespec::default(); 2];
        for i in 0..2 {
            arr[i].tv_sec = i64::from_ne_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
            arr[i].tv_nsec = i64::from_ne_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        }
        ts = arr;
    } else {
        let now = clock_realtime();
        ts = [now, now];
    }
    let ino: Arc<Inode>;
    if upath == 0 {
        let f = match fd_get(dirfd) {
            Some(f) => f,
            None => return neg(EBADF),
        };
        ino = f.inode.clone();
    } else {
        let path = match copy_path(upath) {
            Ok(p) => p,
            Err(e) => return neg(e),
        };
        let start = match start_inode(dirfd) {
            Ok(s) => s,
            Err(e) => return neg(e),
        };
        ino = match vfs_lookup(&start, &path, flags & AT_SYMLINK_NOFOLLOW == 0) {
            Ok(i) => i,
            Err(e) => return neg(e),
        };
    }
    {
        let mut m = ino.meta.lock();
        if ts[0].tv_nsec >= 0 && ts[0].tv_nsec < 1_000_000_000 {
            m.atime = ts[0];
        }
        if ts[1].tv_nsec >= 0 && ts[1].tv_nsec < 1_000_000_000 {
            m.mtime = ts[1];
        }
    }
    0
}

fn sys_sendfile(out_fd: i32, in_fd: i32, uoffset: u64, count: u64) -> i64 {
    let out = match fd_get(out_fd) {
        Some(f) => f,
        None => return neg(EBADF),
    };
    let inf = match fd_get(in_fd) {
        Some(f) => f,
        None => return neg(EBADF),
    };
    let count = count.min(0x7fff_f000);
    let mut off;
    let use_off = uoffset != 0;
    if use_off {
        let mut raw = [0u8; 8];
        if copy_from_user(uoffset, &mut raw).is_err() {
            return neg(EFAULT);
        }
        let o = i64::from_ne_bytes(raw);
        if o < 0 {
            return neg(EINVAL);
        }
        off = o as u64;
    } else {
        off = inf.offset();
    }
    let mut done = 0u64;
    let mut buf = [0u8; 4096];
    while done < count {
        let chunk = ((count - done) as usize).min(4096);
        let r = match file_pread(&inf, &mut buf[..chunk], off) {
            Ok(r) => r,
            Err(e) => {
                if done == 0 {
                    return neg(e);
                }
                break;
            }
        };
        if r == 0 {
            break;
        }
        let w = match file_write(&out, &buf[..r]) {
            Ok(w) => w,
            Err(e) => {
                if done > 0 {
                    return done as i64;
                }
                return neg(e);
            }
        };
        off += w as u64;
        done += w as u64;
        if w < r {
            break;
        }
        if r < chunk {
            break;
        }
    }
    if use_off {
        let _ = copy_to_user_value(uoffset, &off);
    } else {
        inf.set_offset(off);
    }
    done as i64
}

fn sys_copy_file_range(
    in_fd: i32,
    uoff_in: u64,
    out_fd: i32,
    uoff_out: u64,
    len: u64,
    _flags: u32,
) -> i64 {
    let inf = match fd_get(in_fd) {
        Some(f) => f,
        None => return neg(EBADF),
    };
    let out = match fd_get(out_fd) {
        Some(f) => f,
        None => return neg(EBADF),
    };
    let mut oi: i64;
    let mut oo: i64;
    if uoff_in != 0 {
        let mut raw = [0u8; 8];
        if copy_from_user(uoff_in, &mut raw).is_err() {
            return neg(EFAULT);
        }
        oi = i64::from_ne_bytes(raw);
    } else {
        oi = inf.offset() as i64;
    }
    if uoff_out != 0 {
        let mut raw = [0u8; 8];
        if copy_from_user(uoff_out, &mut raw).is_err() {
            return neg(EFAULT);
        }
        oo = i64::from_ne_bytes(raw);
    } else {
        oo = out.offset() as i64;
    }
    if oi < 0 || oo < 0 {
        return neg(EINVAL);
    }
    let len = len.min(0x7fff_f000);
    let mut done = 0u64;
    let mut buf = [0u8; 4096];
    while done < len {
        let chunk = ((len - done) as usize).min(4096);
        let r = match file_pread(&inf, &mut buf[..chunk], oi as u64) {
            Ok(r) => r,
            Err(e) => {
                if done == 0 {
                    return neg(e);
                }
                break;
            }
        };
        if r == 0 {
            break;
        }
        let w = match file_pwrite(&out, &buf[..r], oo as u64) {
            Ok(w) => w,
            Err(e) => {
                if done > 0 {
                    return done as i64;
                }
                return neg(e);
            }
        };
        oi += w as i64;
        oo += w as i64;
        done += w as u64;
        if w < r {
            break;
        }
    }
    if uoff_in != 0 {
        let _ = copy_to_user_value(uoff_in, &oi);
    } else {
        inf.set_offset(oi as u64);
    }
    if uoff_out != 0 {
        let _ = copy_to_user_value(uoff_out, &oo);
    } else {
        out.set_offset(oo as u64);
    }
    done as i64
}

fn sys_execve_handler(tf: &mut Trapframe, upath: u64, uargv: u64, uenvp: u64) -> i64 {
    let path = match copy_path(upath) {
        Ok(p) => p,
        Err(e) => return neg(e),
    };
    do_execve(tf, &path, uargv, uenvp) as i64
}

// ======================= misc =======================

fn sys_sysinfo(uinfo: u64) -> i64 {
    let mut buf = [0u8; 112];
    let uptime = (jiffies() / HZ) as i64;
    let total = pmm::total_pages() * PAGE_SIZE;
    let freeb = pmm::free_count() * PAGE_SIZE;
    let procs = crate::proc::task_count() as u16;
    let mem_unit: u32 = 1;
    buf[0..8].copy_from_slice(&uptime.to_ne_bytes());
    buf[32..40].copy_from_slice(&total.to_ne_bytes());
    buf[40..48].copy_from_slice(&freeb.to_ne_bytes());
    buf[80..82].copy_from_slice(&procs.to_ne_bytes());
    buf[104..108].copy_from_slice(&mem_unit.to_ne_bytes());
    match copy_to_user(uinfo, &buf) {
        Ok(()) => 0,
        Err(e) => neg(e),
    }
}

fn default_rlimit(res: i32) -> Rlimit {
    match res {
        7 => Rlimit { cur: NR_FD as u64, max: NR_FD as u64 },
        3 => Rlimit { cur: USER_STACK_SIZE, max: !0u64 },
        4 => Rlimit { cur: 0, max: !0u64 },
        _ => Rlimit { cur: !0u64, max: !0u64 },
    }
}

fn sys_syslog(typ: i32, bufp: u64, len: i32) -> i64 {
    match typ {
        3 | 4 => {
            if len <= 0 {
                return neg(EINVAL);
            }
            let len = (len as usize).min(65536);
            let mut buf = vec![0u8; len];
            let n = crate::console::klog_read(&mut buf, typ == 4);
            if n > 0 && copy_to_user(bufp, &buf[..n]).is_err() {
                return neg(EFAULT);
            }
            n as i64
        }
        5 => {
            let _ = crate::console::klog_read(&mut [], true);
            0
        }
        9 => crate::console::klog_size() as i64,
        10 => 16384,
        0 | 1 | 6 | 7 | 8 => 0,
        _ => neg(EINVAL),
    }
}

// ======================= dispatcher =======================

pub fn dispatch(tf: &mut Trapframe) -> i64 {
    let nr = tf.rax;
    let a0 = tf.rdi;
    let a1 = tf.rsi;
    let a2 = tf.rdx;
    let a3 = tf.r10;
    let a4 = tf.r8;
    let a5 = tf.r9;
    let _ = a5;
    match nr {
        // ---- I/O ----
        0 => match fd_get(a0 as i32) {
            Some(f) => do_read_one(&f, a1, a2 as usize),
            None => neg(EBADF),
        },
        1 => match fd_get(a0 as i32) {
            Some(f) => do_write_one(&f, a1, a2 as usize),
            None => neg(EBADF),
        },
        16 => match fd_get(a0 as i32) {
            Some(f) => match crate::fs::vfs_ioctl(&f, a1 as u32, a2) {
                Ok(()) => 0,
                Err(e) => neg(e),
            },
            None => neg(EBADF),
        },
        17 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let n = (a2 as usize).min(4096);
            let mut buf = [0u8; 4096];
            match file_pread(&f, &mut buf[..n], a3) {
                Ok(r) => {
                    if r > 0 && copy_to_user(a1, &buf[..r]).is_err() {
                        return neg(EFAULT);
                    }
                    r as i64
                }
                Err(e) => neg(e),
            }
        }
        18 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let n = (a2 as usize).min(4096);
            let mut buf = [0u8; 4096];
            if copy_from_user(a1, &mut buf[..n]).is_err() {
                return neg(EFAULT);
            }
            match file_pwrite(&f, &buf[..n], a3) {
                Ok(r) => r as i64,
                Err(e) => neg(e),
            }
        }
        19 | 20 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let cnt = (a2 as usize).min(64);
            let mut raw = vec![0u8; cnt * 16];
            if copy_from_user(a1, &mut raw).is_err() {
                return neg(EFAULT);
            }
            let mut total = 0i64;
            for i in 0..cnt {
                let base = u64::from_ne_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
                let len = u64::from_ne_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
                let r = if nr == 19 {
                    do_read_one(&f, base, len as usize)
                } else {
                    do_write_one(&f, base, len as usize)
                };
                if r < 0 {
                    return if total > 0 { total } else { r };
                }
                total += r;
                if (r as u64) < len {
                    break;
                }
            }
            total
        }
        8 => match fd_get(a0 as i32) {
            Some(f) => match file_lseek(&f, a1 as i64, a2 as i32) {
                Ok(v) => v,
                Err(e) => neg(e),
            },
            None => neg(EBADF),
        },
        40 => sys_sendfile(a0 as i32, a1 as i32, a2, a3),
        326 => sys_copy_file_range(a0 as i32, a1, a2 as i32, a3, a4, a5 as u32),

        // ---- file descriptors ----
        2 | 257 => {
            let (dirfd, upath, flags, mode) = if nr == 2 {
                (AT_FDCWD, a0, a1 as i32, a2 as u32)
            } else {
                (a0 as i32, a1, a2 as i32, a3 as u32)
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_openat(dirfd, &path, flags, mode)
        }
        85 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_openat(AT_FDCWD, &path, O_CREAT | O_WRONLY | O_TRUNC, a1 as u32)
        }
        3 => {
            if a0 as usize >= NR_FD {
                return neg(EBADF);
            }
            let ft = match current().fdtab_arc() {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let old = ft.lock().files[a0 as usize].take();
            match old {
                Some(f) => {
                    drop(f);
                    0
                }
                None => neg(EBADF),
            }
        }
        32 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            match fd_install(f, false) {
                Ok(fd) => fd as i64,
                Err(e) => neg(e),
            }
        }
        33 | 292 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if (a1 as i32) < 0 || a1 as usize >= NR_FD {
                return neg(EBADF);
            }
            if a0 == a1 {
                return if nr == 292 { neg(EINVAL) } else { a1 as i64 };
            }
            let cloexec = nr == 292 && a2 as i32 & O_CLOEXEC != 0;
            match fd_install_at(f, a1 as i32, cloexec) {
                Ok(fd) => fd as i64,
                Err(e) => neg(e),
            }
        }
        72 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            match a1 as i32 {
                F_DUPFD | F_DUPFD_CLOEXEC => {
                    let mut minfd = a2 as i32;
                    if minfd < 0 {
                        minfd = 0;
                    }
                    let ft = match current().fdtab_arc() {
                        Some(ft) => ft,
                        None => return neg(EBADF),
                    };
                    let mut g = ft.lock();
                    if minfd as usize >= NR_FD {
                        return neg(EINVAL);
                    }
                    for i in minfd as usize..NR_FD {
                        if g.files[i].is_none() {
                            g.files[i] = Some(f.clone());
                            g.fd_flags[i] =
                                if a1 as i32 == F_DUPFD_CLOEXEC { FD_CLOEXEC } else { 0 };
                            return i as i64;
                        }
                    }
                    neg(EINVAL)
                }
                F_GETFD => {
                    let ft = match current().fdtab_arc() {
                        Some(ft) => ft,
                        None => return neg(EBADF),
                    };
                    ft.lock().fd_flags[a0 as usize] as i64
                }
                F_SETFD => {
                    if let Some(ft) = current().fdtab_arc() {
                        ft.lock().fd_flags[a0 as usize] = (a2 & FD_CLOEXEC as u64) as u8;
                    }
                    0
                }
                F_GETFL => f.get_flags() as i64,
                F_SETFL => {
                    let old = f.get_flags();
                    let nw = (old & !(O_APPEND | O_NONBLOCK))
                        | (a2 as i32 & (O_APPEND | O_NONBLOCK));
                    f.set_flags(nw);
                    0
                }
                F_GETLK => {
                    let mut fl = [0u8; 32];
                    let typ: i16 = 2; // F_UNLCK
                    fl[0..2].copy_from_slice(&typ.to_ne_bytes());
                    match copy_to_user(a2, &fl) {
                        Ok(()) => 0,
                        Err(e) => neg(e),
                    }
                }
                F_SETLK | F_SETLKW | F_SETOWN => 0,
                F_GETOWN => 0,
                F_GETPIPE_SZ | F_SETPIPE_SZ => 32768,
                _ => neg(EINVAL),
            }
        }
        22 | 293 => do_pipe2(a0, if nr == 22 { 0 } else { a1 as i32 }),

        // ---- stat ----
        4 | 6 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_stat_at(
                AT_FDCWD,
                &path,
                a1,
                if nr == 6 { AT_SYMLINK_NOFOLLOW } else { 0 },
            )
        }
        5 => do_fstat_fd(a0 as i32, a1),
        262 => {
            let path = match copy_path(a1) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_stat_at(a0 as i32, &path, a2, a3 as i32)
        }
        332 => {
            let path = match copy_path(a1) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let start = match start_inode(a0 as i32) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let ino = match vfs_lookup(&start, &path, a2 as i32 & AT_SYMLINK_NOFOLLOW == 0) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            let st = vfs_stat(&ino);
            let sb = fill_statx(&st);
            match copy_to_user(a4, &sb) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        137 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            let ino = match vfs_lookup(&cwd, &path, true) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            let st = vfs_statfs(&ino);
            match copy_to_user_value(a1, &st) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        138 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let st = vfs_statfs(&f.inode);
            match copy_to_user_value(a1, &st) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        78 => neg(ENOSYS),
        217 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let count = (a2 as usize).min(65536);
            if count == 0 {
                return neg(EINVAL);
            }
            let mut buf = vec![0u8; count];
            match file_getdents64(&f, &mut buf) {
                Ok(n) => {
                    if n > 0 && copy_to_user(a1, &buf[..n]).is_err() {
                        return neg(EFAULT);
                    }
                    n as i64
                }
                Err(e) => neg(e),
            }
        }

        // ---- memory ----
        9 => sys_mmap(a0, a1, a2, a3, a4 as i64, a5),
        10 => {
            if a0 & (PAGE_SIZE - 1) != 0 {
                return neg(EINVAL);
            }
            let mm = match current_mm() {
                Some(m) => m,
                None => return neg(EINVAL),
            };
            match mm.mprotect(a0, a1, a2 as u32) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        11 => {
            if a0 & (PAGE_SIZE - 1) != 0 || a1 == 0 {
                return neg(EINVAL);
            }
            let end = match a0.checked_add(a1) {
                Some(e) => e,
                None => return neg(EINVAL),
            };
            let mm = match current_mm() {
                Some(m) => m,
                None => return neg(EINVAL),
            };
            match mm.unmap_range(a0, end) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        12 => sys_brk(a0),
        25 => sys_mremap(a0, a1, a2, a3, a4),
        26 => sys_msync(a0, a1, a2),
        27 => sys_mincore(a0, a1, a2),
        28 => sys_madvise(a0, a1, a2),
        149 | 150 | 151 | 152 => 0,

        // ---- processes ----
        57 | 58 => do_fork(tf, SIGCHLD as u64, 0, 0, 0, 0) as i64,
        59 => sys_execve_handler(tf, a0, a1, a2),
        322 => neg(ENOSYS),
        56 => do_fork(tf, a0, a1, a2, a3, a4) as i64,
        435 => do_clone3(tf, a0, a1) as i64,
        60 => do_exit(((a0 & 0xff) << 8) as i32),
        231 => do_exit_group(((a0 & 0xff) << 8) as i32),
        61 => sys_wait4(a0 as i32, a1, a2 as i32, a3),
        39 => current().tgid as i64,
        186 => current().pid as i64,
        110 => current().ppid() as i64,
        111 => current().pgrp() as i64,
        112 => {
            if current().pgrp() == current().pid {
                return neg(EPERM);
            }
            let sid = current().pid;
            current().sid.store(sid, Ordering::Relaxed);
            current().pgrp.store(sid, Ordering::Relaxed);
            current().set_tty(None);
            sid as i64
        }
        109 => {
            let mut pid = a0 as i32;
            let mut pgid = a1 as i32;
            if pid == 0 {
                pid = current().pid;
            }
            if pgid == 0 {
                pgid = pid;
            }
            if pgid < 0 {
                return neg(EINVAL);
            }
            let t = match task_find(pid) {
                Some(t) => t,
                None => return neg(ESRCH),
            };
            if t.pid == t.sid() {
                return neg(EPERM);
            }
            t.pgrp.store(pgid, Ordering::Relaxed);
            0
        }
        121 => {
            let pid = a0 as i32;
            if pid == 0 {
                return current().pgrp() as i64;
            }
            match task_find(pid) {
                Some(t) => t.pgrp() as i64,
                None => neg(ESRCH),
            }
        }
        124 => {
            let pid = a0 as i32;
            if pid == 0 {
                return current().sid() as i64;
            }
            match task_find(pid) {
                Some(t) => t.sid() as i64,
                None => neg(ESRCH),
            }
        }
        24 => {
            crate::proc::schedule();
            0
        }
        102 | 104 | 107 | 108 => 0,
        113 | 114 | 115 | 116 | 117 | 119 | 122 | 123 => 0,
        118 | 120 => {
            if copy_to_user(a0, &0u32.to_ne_bytes()).is_err()
                || copy_to_user(a1, &0u32.to_ne_bytes()).is_err()
                || copy_to_user(a2, &0u32.to_ne_bytes()).is_err()
            {
                return neg(EFAULT);
            }
            0
        }
        95 => {
            let old = current().umask();
            current().set_umask((a0 as u32) & 0o777);
            old as i64
        }
        63 => {
            let mut u = [0u8; 6 * 65];
            let fields = [
                "Linux",
                "tinyos",
                "6.6.0-tinyos",
                "#1 SMP TinyOS",
                "x86_64",
                "(none)",
            ];
            for (i, s) in fields.iter().enumerate() {
                let b = s.as_bytes();
                u[i * 65..i * 65 + b.len()].copy_from_slice(b);
            }
            match copy_to_user(a0, &u) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        96 => {
            let ts = clock_realtime();
            let tv = Timeval { tv_sec: ts.tv_sec, tv_usec: ts.tv_nsec / 1000 };
            if copy_to_user_value(a0, &tv).is_err() {
                return neg(EFAULT);
            }
            if a1 != 0 {
                let tz = [0i32; 2];
                if copy_to_user_value(a1, &tz).is_err() {
                    return neg(EFAULT);
                }
            }
            0
        }
        201 => {
            let t = (boot_epoch() + jiffies() / HZ) as i64;
            if a0 != 0 && copy_to_user_value(a0, &t).is_err() {
                return neg(EFAULT);
            }
            t
        }
        228 => sys_clock_gettime(a0 as i32, a1),
        229 => {
            let ts = Timespec { tv_sec: 0, tv_nsec: (1_000_000_000 / HZ) as i64 };
            copy_out_value(a1, &ts)
        }
        227 => {
            let mut ts = Timespec::default();
            if copy_from_user_value(a1, &mut ts).is_err() {
                return neg(EFAULT);
            }
            if a0 as i32 == CLOCK_REALTIME {
                set_boot_epoch(ts.tv_sec as u64);
            }
            0
        }
        164 => {
            let mut tv = Timeval::default();
            if copy_from_user_value(a0, &mut tv).is_err() {
                return neg(EFAULT);
            }
            set_boot_epoch(tv.tv_sec as u64);
            0
        }
        35 => {
            let mut ts = Timespec::default();
            if copy_from_user_value(a0, &mut ts).is_err() {
                return neg(EFAULT);
            }
            if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                return neg(EINVAL);
            }
            let ns = (ts.tv_sec as u128) * 1_000_000_000 + ts.tv_nsec as u128;
            let ticks = ((ns * HZ as u128 + 999_999_999) / 1_000_000_000) as u64;
            if ticks == 0 {
                crate::proc::schedule();
                return 0;
            }
            do_nanosleep_common(a1, jiffies() + ticks)
        }
        230 => {
            let mut ts = Timespec::default();
            if copy_from_user_value(a2, &mut ts).is_err() {
                return neg(EFAULT);
            }
            if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                return neg(EINVAL);
            }
            let abs = a1 & 1 != 0;
            let ns = (ts.tv_sec as u128) * 1_000_000_000 + ts.tv_nsec as u128;
            let ticks = if abs {
                let now = time_ns_since_boot() as u128
                    + if a0 as i32 == CLOCK_REALTIME {
                        boot_epoch() as u128 * 1_000_000_000
                    } else {
                        0
                    };
                if ns <= now {
                    return 0;
                }
                (((ns - now) * HZ as u128 + 999_999_999) / 1_000_000_000) as u64
            } else {
                ((ns * HZ as u128 + 999_999_999) / 1_000_000_000) as u64
            };
            if ticks == 0 {
                crate::proc::schedule();
                return 0;
            }
            do_nanosleep_common(a3, jiffies() + ticks)
        }
        34 => {
            while !signal_pending_current() {
                if sleep_on(PAUSE_CHAN, 0, true).is_err() {
                    break;
                }
            }
            neg(EINTR)
        }
        37 => {
            let sec = a0 as u32;
            let old = if current().alarm_tick.load(Ordering::Relaxed) > jiffies() {
                (current().alarm_tick.load(Ordering::Relaxed) - jiffies() + HZ - 1) / HZ
            } else {
                0
            };
            current().alarm_interval.store(0, Ordering::Relaxed);
            let nt = if sec != 0 { jiffies() + sec as u64 * HZ } else { 0 };
            current().alarm_tick.store(nt, Ordering::Relaxed);
            old as i64
        }
        38 => {
            if a0 as i32 != 0 {
                return neg(EINVAL);
            }
            let mut raw = [0u8; 32];
            if copy_from_user(a1, &mut raw).is_err() {
                return neg(EFAULT);
            }
            let rd = |off: usize| -> (i64, i64) {
                (
                    i64::from_ne_bytes(raw[off..off + 8].try_into().unwrap()),
                    i64::from_ne_bytes(raw[off + 8..off + 16].try_into().unwrap()),
                )
            };
            let (iv_s, iv_us) = rd(0);
            let (vv_s, vv_us) = rd(16);
            let iv = (iv_s as u64).wrapping_mul(HZ) + ((iv_us as u64).wrapping_mul(HZ) / 1_000_000);
            let vv = (vv_s as u64).wrapping_mul(HZ) + ((vv_us as u64).wrapping_mul(HZ) / 1_000_000);
            current().alarm_interval.store(iv, Ordering::Relaxed);
            current().alarm_tick.store(
                if vv != 0 { jiffies() + vv } else { 0 },
                Ordering::Relaxed,
            );
            if a2 != 0 {
                let _ = copy_to_user(a2, &[0u8; 32]);
            }
            0
        }
        36 => {
            if a0 as i32 != 0 {
                return neg(EINVAL);
            }
            let mut it = [0u8; 32];
            let rem = {
                let at = current().alarm_tick.load(Ordering::Relaxed);
                if at > jiffies() { at - jiffies() } else { 0 }
            };
            let iv = current().alarm_interval.load(Ordering::Relaxed);
            let vals: [(i64, i64); 2] = [
                ((iv / HZ) as i64, ((iv % HZ) * 1_000_000 / HZ) as i64),
                ((rem / HZ) as i64, ((rem % HZ) * 1_000_000 / HZ) as i64),
            ];
            for (i, (s, us)) in vals.iter().enumerate() {
                it[i * 16..i * 16 + 8].copy_from_slice(&s.to_ne_bytes());
                it[i * 16 + 8..i * 16 + 16].copy_from_slice(&us.to_ne_bytes());
            }
            match copy_to_user(a1, &it) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        222 => {
            let mut signo = SIGALRM;
            if a1 != 0 {
                let mut sev = [0u8; 16];
                if copy_from_user(a1, &mut sev).is_err() {
                    return neg(EFAULT);
                }
                let sev_signo = i32::from_ne_bytes(sev[8..12].try_into().unwrap());
                let sev_notify = i32::from_ne_bytes(sev[12..16].try_into().unwrap());
                if sev_notify == 0 || sev_notify == 4 {
                    if sev_signo > 0 && (sev_signo as usize) < NSIG {
                        signo = sev_signo;
                    }
                } else if sev_notify == 1 {
                    signo = 0;
                }
            }
            let slot = {
                let mut pts = current().ptimers.lock();
                let mut slot = None;
                for i in 0..NR_POSIX_TIMERS {
                    if !pts[i].used {
                        pts[i] = PosixTimer {
                            used: true,
                            signo,
                            next_tick: 0,
                            interval: 0,
                        };
                        slot = Some(i);
                        break;
                    }
                }
                slot
            };
            let slot = match slot {
                Some(s) => s,
                None => return neg(EAGAIN),
            };
            let id = slot as i32;
            if a2 != 0 && copy_to_user_value(a2, &id).is_err() {
                current().ptimers.lock()[slot].used = false;
                return neg(EFAULT);
            }
            0
        }
        223 => {
            let id = a0 as i32;
            if id < 0 || id as usize >= NR_POSIX_TIMERS
                || !current().ptimers.lock()[id as usize].used
            {
                return neg(EINVAL);
            }
            let mut raw = [0u8; 32];
            if copy_from_user(a2, &mut raw).is_err() {
                return neg(EFAULT);
            }
            let sec = |off: usize| i64::from_ne_bytes(raw[off..off + 8].try_into().unwrap());
            let nsec = |off: usize| i64::from_ne_bytes(raw[off + 8..off + 16].try_into().unwrap());
            let iv_s = sec(0);
            let iv_n = nsec(0);
            let vv_s = sec(16);
            let vv_n = nsec(16);
            if a3 != 0 {
                let mut old = [0u8; 32];
                let (rem_ns, iv_ns) = {
                    let pts = current().ptimers.lock();
                    let pt = pts[id as usize];
                    let rem = if pt.next_tick > jiffies() { pt.next_tick - jiffies() } else { 0 };
                    (
                        (rem as u128 * (1_000_000_000 / HZ) as u128) as u64,
                        (pt.interval as u128 * (1_000_000_000 / HZ) as u128) as u64,
                    )
                };
                let put = |_off: usize, ns: u64| -> [u8; 16] {
                    let mut b = [0u8; 16];
                    b[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_ne_bytes());
                    b[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_ne_bytes());
                    b
                };
                old[0..16].copy_from_slice(&put(0, iv_ns));
                old[16..32].copy_from_slice(&put(16, rem_ns));
                if copy_to_user(a3, &old).is_err() {
                    return neg(EFAULT);
                }
            }
            if vv_s < 0
                || vv_n < 0
                || vv_n >= 1_000_000_000
                || iv_s < 0
                || iv_n < 0
                || iv_n >= 1_000_000_000
            {
                return neg(EINVAL);
            }
            let iv = (iv_s as u128 * HZ as u128
                + (iv_n as u128 * HZ as u128 + 999_999_999) / 1_000_000_000) as u64;
            let vv = (vv_s as u128 * HZ as u128
                + (vv_n as u128 * HZ as u128 + 999_999_999) / 1_000_000_000) as u64;
            let mut pts = current().ptimers.lock();
            pts[id as usize].interval = iv;
            pts[id as usize].next_tick = if vv != 0 { jiffies() + vv } else { 0 };
            0
        }
        224 => {
            let id = a0 as i32;
            if id < 0 || id as usize >= NR_POSIX_TIMERS
                || !current().ptimers.lock()[id as usize].used
            {
                return neg(EINVAL);
            }
            let (rem_ns, iv_ns) = {
                let pts = current().ptimers.lock();
                let pt = pts[id as usize];
                let rem = if pt.next_tick > jiffies() { pt.next_tick - jiffies() } else { 0 };
                (
                    (rem as u128 * (1_000_000_000 / HZ) as u128) as u64,
                    (pt.interval as u128 * (1_000_000_000 / HZ) as u128) as u64,
                )
            };
            let mut cur = [0u8; 32];
            let mut put = |off: usize, ns: u64| {
                cur[off..off + 8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_ne_bytes());
                cur[off + 8..off + 16]
                    .copy_from_slice(&((ns % 1_000_000_000) as i64).to_ne_bytes());
            };
            put(0, iv_ns);
            put(16, rem_ns);
            match copy_to_user(a1, &cur) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        225 => 0,
        226 => {
            let id = a0 as i32;
            if id < 0
                || id as usize >= NR_POSIX_TIMERS
                || !current().ptimers.lock()[id as usize].used
            {
                return neg(EINVAL);
            }
            let mut pts = current().ptimers.lock();
            pts[id as usize].used = false;
            pts[id as usize].next_tick = 0;
            pts[id as usize].interval = 0;
            0
        }
        99 => sys_sysinfo(a0),
        98 => {
            if a1 == 0 {
                return 0;
            }
            match fill_user_zero(a1, 144) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        100 => {
            let z = [0i64; 4];
            if a0 != 0 && copy_to_user_value(a0, &z).is_err() {
                return neg(EFAULT);
            }
            jiffies() as i64
        }
        97 | 160 => {
            if nr == 160 {
                return 0;
            }
            let rl = default_rlimit(a0 as i32);
            match copy_to_user_value(a1, &rl) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        302 => {
            if a3 != 0 {
                let rl = default_rlimit(a1 as i32);
                if copy_to_user_value(a3, &rl).is_err() {
                    return neg(EFAULT);
                }
            }
            0
        }
        13 => sys_rt_sigaction(a0 as i32, a1, a2, a3),
        14 => sys_rt_sigprocmask(a0 as i32, a1, a2, a3),
        127 => {
            let t = current();
            let p = t.sig_pending.load(Ordering::Relaxed) & t.sig_blocked.load(Ordering::Relaxed);
            match copy_to_user(a0, &p.to_ne_bytes()) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        130 => sys_sigsuspend(a0),
        131 => {
            if a1 != 0 {
                let mut old = [0u8; 24];
                let flags: i32 = 2;
                old[8..12].copy_from_slice(&flags.to_ne_bytes());
                let _ = copy_to_user(a1, &old);
            }
            0
        }
        62 => sys_kill(a0 as i32, a1 as i32),
        200 => {
            let t = match task_find(a0 as i32) {
                Some(t) => t,
                None => return neg(ESRCH),
            };
            if a1 as i32 != 0 {
                send_signal(&t, a1 as i32);
            }
            0
        }
        234 => {
            let t = match task_find(a1 as i32) {
                Some(t) => t,
                None => return neg(ESRCH),
            };
            if t.tgid != a0 as i32 {
                return neg(ESRCH);
            }
            if a2 as i32 != 0 {
                send_signal(&t, a2 as i32);
            }
            0
        }
        157 => {
            let opt = a0 as i32;
            if opt == 15 {
                let name = copy_str_from_user(a1, 16).unwrap_or_default();
                current().set_comm(&name);
                return 0;
            }
            if opt == 16 {
                let mut name = [0u8; 16];
                let c = current().comm_string();
                let b = c.as_bytes();
                let n = b.len().min(15);
                name[..n].copy_from_slice(&b[..n]);
                return match copy_to_user(a1, &name) {
                    Ok(()) => 0,
                    Err(e) => neg(e),
                };
            }
            if opt == 1 || opt == 4 || opt == 38 || opt == 39 {
                return 0;
            }
            neg(EINVAL)
        }
        158 => {
            let code = a0 as i32;
            match code {
                0x1001 => {
                    current().gs_base.store(a1, Ordering::Relaxed);
                    wrmsr(MSR_KERNEL_GS_BASE, a1);
                    0
                }
                0x1002 => {
                    current().fs_base.store(a1, Ordering::Relaxed);
                    wrmsr(MSR_FS_BASE, a1);
                    0
                }
                0x1003 => match copy_to_user(a1, &current().fs_base.load(Ordering::Relaxed).to_ne_bytes()) {
                    Ok(()) => 0,
                    Err(e) => neg(e),
                },
                0x1004 => match copy_to_user(a1, &current().gs_base.load(Ordering::Relaxed).to_ne_bytes()) {
                    Ok(()) => 0,
                    Err(e) => neg(e),
                },
                _ => neg(EINVAL),
            }
        }
        218 => {
            current().clear_child_tid.store(a0, Ordering::Relaxed);
            current().pid as i64
        }
        273 => {
            current().robust_list.store(a0, Ordering::Relaxed);
            0
        }
        274 => {
            if a1 != 0 {
                let _ = copy_to_user(a1, &current().robust_list.load(Ordering::Relaxed).to_ne_bytes());
            }
            if a2 != 0 {
                let len: u64 = 24;
                let _ = copy_to_user(a2, &len.to_ne_bytes());
            }
            0
        }
        204 => {
            let len = a1;
            if len < 8 {
                return neg(EINVAL);
            }
            let mask: u64 = 1;
            match copy_to_user(a2, &mask.to_ne_bytes()) {
                Ok(()) => 8,
                Err(e) => neg(e),
            }
        }
        203 | 142 | 143 | 144 => {
            if nr == 143 {
                let z = [0u8; 8];
                if copy_to_user(a1, &z).is_err() {
                    return neg(EFAULT);
                }
            }
            0
        }
        145 | 146 | 147 | 135 => 0,
        202 => sys_futex(a0, a1 as i32, a2 as u32, a3, a4, a5 as u32),
        290 => {
            let flags = a1 as i32;
            if flags & !(O_CLOEXEC | O_NONBLOCK | 1) != 0 {
                return neg(EINVAL);
            }
            let ino = Inode::new(
                S_IFCHR | 0o600,
                InodeKind::Char(CharData::EventFd(EventFd::new(a0))),
                DEVT_EVENTFD,
            );
            let nonblock = if flags & O_NONBLOCK != 0 { O_NONBLOCK } else { 0 };
            let f = File::new(ino, O_RDWR | nonblock);
            match fd_install(f, flags & O_CLOEXEC != 0) {
                Ok(fd) => fd as i64,
                Err(e) => neg(e),
            }
        }
        291 => {
            let flags = a0 as i32;
            if flags & !O_CLOEXEC != 0 {
                return neg(EINVAL);
            }
            let ino = Inode::new(
                S_IFCHR | 0o600,
                InodeKind::Char(CharData::Epoll(Epoll::new())),
                DEVT_EPOLL,
            );
            let f = File::new(ino, O_RDWR);
            match fd_install(f, flags & O_CLOEXEC != 0) {
                Ok(fd) => fd as i64,
                Err(e) => neg(e),
            }
        }
        233 => match fd_get(a0 as i32) {
            Some(f) => epoll_ctl(&f, a1 as i32, a2 as i32, a3) as i64,
            None => neg(EBADF),
        },
        232 | 281 => match fd_get(a0 as i32) {
            Some(f) => epoll_wait(&f, a1, a2 as i32, a3 as i32),
            None => neg(EBADF),
        },
        436 => {
            let first = a0 as u32;
            let mut last = a1 as u32;
            let flags = a2 as u32;
            if flags & !(0x2 | 0x4) != 0 {
                return neg(EINVAL);
            }
            if first > last {
                return neg(EINVAL);
            }
            if first as usize >= NR_FD {
                return 0;
            }
            if last as usize >= NR_FD {
                last = (NR_FD - 1) as u32;
            }
            let ft = match current().fdtab_arc() {
                Some(ft) => ft,
                None => return 0,
            };
            let mut g = ft.lock();
            for fd in first..=last {
                let i = fd as usize;
                if g.files[i].is_none() {
                    continue;
                }
                if flags & 0x4 != 0 {
                    g.fd_flags[i] |= FD_CLOEXEC;
                } else {
                    g.files[i] = None;
                    g.fd_flags[i] = 0;
                }
            }
            0
        }
        318 => {
            let len = (a1 as usize).min(0x10_0000);
            let mut done = 0usize;
            let mut buf = [0u8; 4096];
            while done < len {
                let chunk = (len - done).min(4096);
                let mut i = 0usize;
                while i < chunk {
                    let v = crate::fs::random_u64().to_ne_bytes();
                    let n = (chunk - i).min(8);
                    buf[i..i + n].copy_from_slice(&v[..n]);
                    i += n;
                }
                if copy_to_user(a0 + done as u64, &buf[..chunk]).is_err() {
                    return if done > 0 { done as i64 } else { neg(EFAULT) };
                }
                done += chunk;
            }
            done as i64
        }
        169 => {
            let magic2 = a1 as u32;
            let cmd = a2 as u32;
            if a0 as u32 != 0xfee1_dead {
                return neg(EINVAL);
            }
            if magic2 != 672_274_793
                && magic2 != 0x2812_1969
                && magic2 != 0x0512_1996
                && magic2 != 0x1604_1998
                && magic2 != 0x2011_1213
            {
                return neg(EINVAL);
            }
            if cmd == 0x0123_4567 || cmd == 0xa1b2_c3d4 {
                crate::arch::reboot_machine();
            }
            if cmd == 0x4321_fedc || cmd == 0xcdef_0123 {
                crate::arch::power_off();
            }
            neg(EINVAL)
        }
        103 => sys_syslog(a0 as i32, a1, a2 as i32),
        162 | 74 | 75 | 306 | 73 => 0,

        // ---- polling ----
        7 => sys_poll(a0, a1, a2 as i32),
        271 => sys_ppoll(a0, a1, a2),
        23 => {
            let mut timeout = -1i32;
            if a4 != 0 {
                let mut tv = Timeval::default();
                if copy_from_user_value(a4, &mut tv).is_err() {
                    return neg(EFAULT);
                }
                let mut tv_us = tv.tv_sec as i128 * 1_000_000 + tv.tv_usec as i128;
                if tv_us < 0 {
                    tv_us = 0;
                }
                let ms = (tv_us + 999) / 1000;
                timeout = if ms > 0x7fff_ffff { 0x7fff_ffff } else { ms as i32 };
            }
            do_select(a0 as i32, a1, a2, a3, timeout)
        }
        270 => {
            let mut timeout = -1i32;
            if a4 != 0 {
                let mut ts = Timespec::default();
                if copy_from_user_value(a4, &mut ts).is_err() {
                    return neg(EFAULT);
                }
                if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
                    return neg(EINVAL);
                }
                let ms = ts.tv_sec.saturating_mul(1000) + (ts.tv_nsec + 999_999) / 1_000_000;
                timeout = if ms > 0x7fff_ffff { 0x7fff_ffff } else { ms as i32 };
            }
            do_select(a0 as i32, a1, a2, a3, timeout)
        }

        // ---- directories / paths ----
        79 => {
            if a0 == 0 || a1 == 0 {
                return neg(EINVAL);
            }
            let size = a1.min(PATH_MAX as u64) as usize;
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            let path = match vfs_getcwd(&cwd) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let mut bytes = path.into_bytes();
            if bytes.len() + 1 > size {
                return neg(ERANGE);
            }
            bytes.push(0);
            if copy_to_user(a0, &bytes).is_err() {
                return neg(EFAULT);
            }
            bytes.len() as i64
        }
        80 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            let ino = match vfs_lookup(&cwd, &path, true) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            if !ino.is_dir() {
                return neg(ENOTDIR);
            }
            current().set_cwd(Some(ino));
            0
        }
        81 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if !f.inode.is_dir() {
                return neg(ENOTDIR);
            }
            current().set_cwd(Some(f.inode.clone()));
            0
        }
        21 | 269 | 439 => {
            let (dirfd, upath, mode) = match nr {
                21 => (AT_FDCWD, a0, a1 as i32),
                269 => (a0 as i32, a1, a2 as i32),
                _ => (a0 as i32, a1, a2 as i32),
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            vfs_access(&start, &path, mode) as i64
        }
        83 | 258 => {
            let (dirfd, upath, mode) = if nr == 83 {
                (AT_FDCWD, a0, a1 as u32)
            } else {
                (a0 as i32, a1, a2 as u32)
            };
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            match vfs_mkdir(&start, &path, mode) {
                Ok(_) => 0,
                Err(e) => neg(e),
            }
        }
        84 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            vfs_unlink(&cwd, &path, true) as i64
        }
        87 | 263 => {
            let (dirfd, upath, flags) = if nr == 87 {
                (AT_FDCWD, a0, 0)
            } else {
                (a0 as i32, a1, a2 as i32)
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_unlinkat(dirfd, &path, flags)
        }
        82 | 264 | 316 => {
            if nr == 316 && a4 != 0 {
                return neg(EINVAL);
            }
            let (oldfd, uold, newfd, unew) = if nr == 82 {
                (AT_FDCWD, a0, AT_FDCWD, a1)
            } else {
                (a0 as i32, a1, a2 as i32, a3)
            };
            let s1 = match start_inode(oldfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let s2 = match start_inode(newfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let p1 = match copy_path(uold) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let p2 = match copy_path(unew) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            vfs_rename(&s1, &p1, &s2, &p2) as i64
        }
        86 | 265 => {
            let (oldfd, uold, newfd, unew) = if nr == 86 {
                (AT_FDCWD, a0, AT_FDCWD, a1)
            } else {
                (a0 as i32, a1, a2 as i32, a3)
            };
            let s1 = match start_inode(oldfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let s2 = match start_inode(newfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let p1 = match copy_path(uold) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let p2 = match copy_path(unew) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            vfs_link(&s1, &p1, &s2, &p2) as i64
        }
        88 | 266 => {
            let (dirfd, utarget, ulink) = if nr == 88 {
                (AT_FDCWD, a0, a1)
            } else {
                (a1 as i32, a0, a2)
            };
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let target = match copy_path(utarget) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let linkpath = match copy_path(ulink) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            match vfs_symlink(&start, &target, &linkpath) {
                Ok(_) => 0,
                Err(e) => neg(e),
            }
        }
        89 | 267 => {
            let (dirfd, upath, ubuf, usize) = if nr == 89 {
                (AT_FDCWD, a0, a1, a2)
            } else {
                (a0 as i32, a1, a2, a3)
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            do_readlinkat(dirfd, &path, ubuf, usize)
        }
        133 | 259 => {
            let (dirfd, upath, mode, dev) = if nr == 133 {
                (AT_FDCWD, a0, a1 as u32, a2 as u32)
            } else {
                (a0 as i32, a1, a2 as u32, a3 as u32)
            };
            let major = (dev >> 8) & 0xfff;
            let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
            let rdev = (major << 8) | (minor & 0xff);
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            match vfs_mknod(&start, &path, mode, rdev) {
                Ok(_) => 0,
                Err(e) => neg(e),
            }
        }
        90 | 268 => {
            let (dirfd, upath, mode) = if nr == 90 {
                (AT_FDCWD, a0, a1 as u32)
            } else {
                (a0 as i32, a1, a2 as u32)
            };
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let ino = match vfs_lookup(&start, &path, true) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            let mt = ino.mode() & S_IFMT;
            ino.set_mode(mt | (mode & 0o7777));
            0
        }
        91 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            let mt = f.inode.mode() & S_IFMT;
            f.inode.set_mode(mt | ((a1 as u32) & 0o7777));
            0
        }
        92 | 93 | 94 | 260 => {
            if nr == 93 {
                let f = match fd_get(a0 as i32) {
                    Some(f) => f,
                    None => return neg(EBADF),
                };
                let mut m = f.inode.meta.lock();
                m.uid = a1 as u32;
                m.gid = a2 as u32;
                return 0;
            }
            let (dirfd, upath, uid, gid, follow) = if nr == 260 {
                (
                    a0 as i32,
                    a1,
                    a2 as u32,
                    a3 as u32,
                    a4 as i32 & AT_SYMLINK_NOFOLLOW == 0,
                )
            } else {
                (AT_FDCWD, a0, a1 as u32, a2 as u32, nr != 94)
            };
            let start = match start_inode(dirfd) {
                Ok(s) => s,
                Err(e) => return neg(e),
            };
            let path = match copy_path(upath) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let ino = match vfs_lookup(&start, &path, follow) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            let mut m = ino.meta.lock();
            m.uid = uid;
            m.gid = gid;
            0
        }
        76 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            let ino = match vfs_lookup(&cwd, &path, true) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            match vfs_truncate(&ino, a1) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        77 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            match vfs_truncate(&f.inode, a1) {
                Ok(()) => 0,
                Err(e) => neg(e),
            }
        }
        285 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if a1 != 0 {
                return neg(EOPNOTSUPP);
            }
            if !is_reg(f.inode.mode()) {
                return neg(ENODEV);
            }
            let end = a2.wrapping_add(a3);
            if end > f.inode.size() {
                let _ = vfs_truncate(&f.inode, end);
            }
            0
        }
        132 | 261 => 0,
        280 => sys_utimensat(a0 as i32, a1, a2, a3 as i32),
        165 => {
            let path = match copy_path(a1) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let fstype = match copy_path(a2) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            vfs_mount(&path, &fstype, &cwd) as i64
        }
        166 => {
            let path = match copy_path(a0) {
                Ok(p) => p,
                Err(e) => return neg(e),
            };
            let cwd = current().cwd_inode().unwrap_or_else(root_inode);
            let ino = match vfs_lookup_nofollow(&cwd, &path) {
                Ok(i) => i,
                Err(e) => return neg(e),
            };
            vfs_umount(&ino) as i64
        }

        // ---- sockets ----
        41 => {
            let ty = a1 as i32;
            let nonblock = ty & 0x800 != 0;
            let cloexec = ty & 0x80000 != 0;
            let base = ty & 0xf;
            match crate::net::socket_create(a0 as i32, base, a2 as i32, nonblock, cloexec) {
                Ok(f) => match fd_install(f, cloexec) {
                    Ok(fd) => fd as i64,
                    Err(e) => neg(e),
                },
                Err(e) => neg(e),
            }
        }
        53 => neg(EAFNOSUPPORT),
        42 | 43 | 49 | 50 | 48 | 51 | 52 | 54 | 55 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if !crate::net::socket_is(&f) {
                return neg(ENOTSOCK);
            }
            let r = match nr {
                42 => {
                    if a2 as i32 <= 0 || a2 as i32 > 128 {
                        return neg(EINVAL);
                    }
                    crate::net::socket_connect_user(&f, a1, a2 as i32)
                }
                43 => crate::net::socket_accept_user(&f, a1, a2, a3 as i32),
                49 => {
                    if a2 as i32 <= 0 || a2 as i32 > 128 {
                        return neg(EINVAL);
                    }
                    crate::net::socket_bind_user(&f, a1, a2 as i32)
                }
                50 => crate::net::socket_listen_file(&f, a1 as i32),
                48 => crate::net::socket_shutdown_file(&f, a1 as i32),
                51 => crate::net::socket_getname_user(&f, a1, a2, 0),
                52 => crate::net::socket_getname_user(&f, a1, a2, 1),
                54 => crate::net::socket_setsockopt_file(&f, a1 as i32, a2 as i32, a3, a4 as i32),
                _ => crate::net::socket_getsockopt_file(&f, a1 as i32, a2 as i32, a3, a4),
            };
            r as i64
        }
        44 | 45 | 46 | 47 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if !crate::net::socket_is(&f) {
                return neg(ENOTSOCK);
            }
            match nr {
                44 => crate::net::socket_sendto_user(&f, a1, a2 as usize, a3 as i32, a4, a5 as i32),
                45 => crate::net::socket_recvfrom_user(&f, a1, a2 as usize, a3 as i32, a4, a5),
                46 => crate::net::socket_sendmsg_user(&f, a1, a2 as i32) as i64,
                _ => crate::net::socket_recvmsg_user(&f, a1, a2 as i32) as i64,
            }
        }
        307 | 299 => {
            let f = match fd_get(a0 as i32) {
                Some(f) => f,
                None => return neg(EBADF),
            };
            if !crate::net::socket_is(&f) {
                return neg(ENOTSOCK);
            }
            let vlen = (a2 as usize).min(32);
            let mut count = 0i64;
            for i in 0..vlen {
                let ent = a1 + (i as u64) * 64;
                let r = if nr == 307 {
                    crate::net::socket_sendmsg_user(&f, ent, a3 as i32) as i64
                } else {
                    crate::net::socket_recvmsg_user(&f, ent, a3 as i32) as i64
                };
                if r < 0 {
                    if count == 0 {
                        return r;
                    }
                    break;
                }
                let mlen = r as u32;
                if copy_to_user(ent + 56, &mlen.to_ne_bytes()).is_err() {
                    return if count > 0 { count } else { neg(EFAULT) };
                }
                count += 1;
            }
            count
        }
        161 => 0,
        _ => neg(ENOSYS),
    }
}
