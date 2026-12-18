#![allow(dead_code)]
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::errno::*;
use crate::fs::{file_poll_events, File, Inode};
use crate::mem::mm::{copy_from_user, copy_to_user};
use crate::proc::{current, fd_get_current, jiffies, sleep_on, wakeup, signal_pending_current};
use crate::sync::{alloc_channel, SpinLock};
use crate::sysdefs::*;

pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CTL_MOD: i32 = 3;
pub const EPOLLIN: u32 = 0x001;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;
pub const EPOLLRDNORM: u32 = 0x040;
pub const EPOLLWRNORM: u32 = 0x100;
pub const EPOLLET: u32 = 0x8000_0000;

pub struct EventFd {
    pub count: SpinLock<u64>,
    pub chan: u64,
}

impl EventFd {
    pub fn new(init: u64) -> Arc<Self> {
        Arc::new(Self { count: SpinLock::new(init), chan: alloc_channel() })
    }
}

pub fn eventfd_read(ef: &EventFd, inode: &Inode, out: &mut [u8], nonblock: bool) -> Result<usize, i32> {
    if out.len() < 8 {
        return Err(EINVAL);
    }
    loop {
        {
            let mut cnt = ef.count.lock();
            if *cnt != 0 {
                let val = *cnt;
                *cnt = 0;
                drop(cnt);
                inode.bump_poll_seq();
                out[..8].copy_from_slice(&val.to_ne_bytes());
                return Ok(8);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if signal_pending_current() {
                return Err(EINTR);
            }
        }
        if let Err(e) = sleep_on(ef.chan, 0, true) {
            return Err(e);
        }
    }
}

pub fn eventfd_write(ef: &EventFd, inode: &Inode, data: &[u8], nonblock: bool) -> Result<usize, i32> {
    if data.len() < 8 {
        return Err(EINVAL);
    }
    let val = u64::from_ne_bytes(data[..8].try_into().unwrap());
    if val == u64::MAX {
        return Err(EINVAL);
    }
    loop {
        {
            let mut cnt = ef.count.lock();
            if cnt.checked_add(val).is_some() {
                *cnt += val;
                drop(cnt);
                inode.bump_poll_seq();
                wakeup(ef.chan);
                return Ok(8);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if signal_pending_current() {
                return Err(EINTR);
            }
        }
        if let Err(e) = sleep_on(ef.chan, 0, true) {
            return Err(e);
        }
    }
}

pub fn eventfd_poll(ef: &EventFd) -> i16 {
    let mut ev = POLLOUT | POLLWRNORM;
    if *ef.count.lock() != 0 {
        ev |= POLLIN | POLLRDNORM;
    }
    ev
}

pub struct EpItem {
    pub target: Arc<File>,
    pub fd: i32,
    pub events: u32,
    pub data: u64,
    pub last_rev: i16,
    pub last_seq: u64,
}

pub struct Epoll {
    pub items: SpinLock<Vec<EpItem>>,
    pub chan: u64,
}

impl Epoll {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { items: SpinLock::new(Vec::new()), chan: alloc_channel() })
    }
}

pub fn epoll_ctl(epf: &File, op: i32, fd: i32, uevent: u64) -> i32 {
    if epf.inode.rdev != DEVT_EPOLL {
        return -EINVAL;
    }
    let ep = match &epf.inode.kind {
        crate::fs::InodeKind::Char(crate::fs::CharData::Epoll(ep)) => ep.clone(),
        _ => return -EINVAL,
    };
    if fd < 0 || fd as usize >= NR_FD {
        return -EBADF;
    }
    let target = match fd_get_current(fd) {
        Some(t) => t,
        None => return -EBADF,
    };
    if Arc::as_ptr(&target) as *const File == epf as *const File {
        return -EINVAL;
    }
    let mut events = 0u32;
    let mut data = 0u64;
    if op != EPOLL_CTL_DEL {
        let mut raw = [0u8; 12];
        if copy_from_user(uevent, &mut raw).is_err() {
            return -EFAULT;
        }
        events = u32::from_ne_bytes(raw[0..4].try_into().unwrap());
        data = u64::from_ne_bytes(raw[4..12].try_into().unwrap());
    }
    let mut items = ep.items.lock();
    let pos = items.iter().position(|e| e.fd == fd && Arc::ptr_eq(&e.target, &target));
    match op {
        EPOLL_CTL_ADD => {
            if pos.is_some() {
                return -EEXIST;
            }
            items.push(EpItem {
                target,
                fd,
                events,
                data,
                last_rev: 0,
                last_seq: 0,
            });
            0
        }
        EPOLL_CTL_MOD => {
            if let Some(i) = pos {
                let e = &mut items[i];
                e.events = events;
                e.data = data;
                e.last_rev = 0;
                e.last_seq = 0;
                0
            } else {
                -ENOENT
            }
        }
        EPOLL_CTL_DEL => {
            if let Some(i) = pos {
                items.remove(i);
                0
            } else {
                -ENOENT
            }
        }
        _ => -EINVAL,
    }
}

pub fn epoll_wait(epf: &File, uevents: u64, maxevents: i32, timeout_ms: i32) -> i64 {
    if epf.inode.rdev != DEVT_EPOLL {
        return -EINVAL as i64;
    }
    if maxevents <= 0 || maxevents > 4096 {
        return -EINVAL as i64;
    }
    let ep = match &epf.inode.kind {
        crate::fs::InodeKind::Char(crate::fs::CharData::Epoll(ep)) => ep.clone(),
        _ => return -EINVAL as i64,
    };
    let maxevents = maxevents.min(64) as usize;
    let deadline = if timeout_ms > 0 {
        jiffies() + ((timeout_ms as u64) * 100 + 999) / 1000
    } else {
        0
    };
    loop {
        crate::net::net_poll();
        let mut out: Vec<(u32, u64)> = Vec::new();
        {
            let mut items = ep.items.lock();
            let cur = current();
            for e in items.iter_mut() {
                if out.len() >= maxevents {
                    break;
                }
                let pol = file_poll_events(&e.target, e.events as i16);
                let mut rev = 0i16;
                if e.events & EPOLLET != 0 {
                    let seq = e.target.inode.poll_seq();
                    if pol == 0 {
                        e.last_rev = 0;
                        e.last_seq = seq;
                    } else if pol & !e.last_rev != 0 || seq != e.last_seq {
                        e.last_rev = pol;
                        e.last_seq = seq;
                        rev = pol;
                    }
                } else {
                    rev = pol;
                }
                let _ = cur;
                if rev != 0 {
                    out.push((rev as u16 as u32, e.data));
                }
            }
        }
        if !out.is_empty() {
            let mut buf = Vec::with_capacity(out.len() * 12);
            for (ev, data) in &out {
                buf.extend_from_slice(&ev.to_ne_bytes());
                buf.extend_from_slice(&data.to_ne_bytes());
            }
            if copy_to_user(uevents, &buf).is_err() {
                return -EFAULT as i64;
            }
            return out.len() as i64;
        }
        if timeout_ms == 0 {
            return 0;
        }
        if deadline != 0 && jiffies() >= deadline {
            return 0;
        }
        if signal_pending_current() {
            return -EINTR as i64;
        }
        let mut wake = jiffies() + 1;
        if deadline != 0 && deadline < wake {
            wake = deadline;
        }
        if sleep_on(ep.chan, wake, true).is_err() {
            return -EINTR as i64;
        }
    }
}
