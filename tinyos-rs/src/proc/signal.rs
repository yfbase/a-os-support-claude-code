use core::sync::atomic::Ordering;
use crate::arch::Trapframe;
use crate::errno::*;
use crate::mem::mm::{copy_from_user, copy_to_user};
use crate::proc::{current, jiffies, schedule, send_signal_pgrp, task_find, wakeup, Task, TASK_RUNNABLE, TASK_SLEEPING, TASK_STOPPED, TASK_ZOMBIE};
use crate::sysdefs::*;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

pub type SigActions = [SigAction; NSIG];

pub fn new_sigactions() -> SigActions {
    [SigAction { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 }; NSIG]
}

fn sigbit(sig: i32) -> u32 {
    (sig - 1) as u32
}

fn default_action(sig: i32) -> i32 {
    match sig {
        SIGCHLD | SIGURG | SIGWINCH | SIGCONT => 0,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => 2,
        _ => 1,
    }
}

fn action_of(t: &Task, sig: i32) -> SigAction {
    match t.sigacts_arc() {
        Some(sa) => sa.lock()[(sig - 1) as usize],
        None => SigAction { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 },
    }
}

fn set_action(t: &Task, sig: i32, act: SigAction) {
    if let Some(sa) = t.sigacts_arc() {
        sa.lock()[(sig - 1) as usize] = act;
    }
}

fn is_ignored(t: &Task, sig: i32) -> bool {
    if sig == SIGKILL || sig == SIGSTOP {
        return false;
    }
    let a = action_of(t, sig);
    if a.handler == SIG_IGN {
        return true;
    }
    if a.handler == SIG_DFL && default_action(sig) == 0 {
        return true;
    }
    false
}

pub fn signal_pending(t: &Task) -> bool {
    let pending_raw = t.sig_pending.load(Ordering::Relaxed);
    let blocked = t.sig_blocked.load(Ordering::Relaxed);
    if pending_raw & (1u64 << sigbit(SIGKILL)) != 0 {
        return true;
    }
    let pending = pending_raw & !blocked;
    for sig in 1..(NSIG as i32) {
        let bit = 1u64 << sigbit(sig);
        if pending & bit != 0 && !is_ignored(t, sig) {
            return true;
        }
    }
    false
}

pub fn signal_wake_if_pending(t: &Task) {
    if t.state() == TASK_SLEEPING && t.sleep_intr.load(Ordering::Relaxed) && signal_pending(t) {
        t.set_state(TASK_RUNNABLE);
        t.wake_tick.store(0, Ordering::Relaxed);
        crate::proc::set_need_resched();
    }
}

pub fn send_signal(t: &Task, sig: i32) -> i32 {
    if sig <= 0 || sig as usize >= NSIG {
        return -EINVAL;
    }
    if t.state() == TASK_ZOMBIE {
        return 0;
    }
    let bit = 1u64 << sigbit(sig);
    if sig == SIGCONT {
        let mask = (1u64 << sigbit(SIGSTOP))
            | (1u64 << sigbit(SIGTSTP))
            | (1u64 << sigbit(SIGTTIN))
            | (1u64 << sigbit(SIGTTOU));
        t.sig_pending.fetch_and(!mask, Ordering::Relaxed);
        if t.state() == TASK_STOPPED {
            t.set_state(TASK_RUNNABLE);
            crate::proc::set_need_resched();
        }
    }
    if sig == SIGKILL {
        t.sig_pending.fetch_or(bit, Ordering::Relaxed);
        if t.state() == TASK_SLEEPING || t.state() == TASK_STOPPED {
            t.set_state(TASK_RUNNABLE);
            t.wake_tick.store(0, Ordering::Relaxed);
            crate::proc::set_need_resched();
        }
        return 0;
    }
    if t.sig_blocked.load(Ordering::Relaxed) & bit != 0 {
        t.sig_pending.fetch_or(bit, Ordering::Relaxed);
        return 0;
    }
    if sig == SIGSTOP {
        t.sig_pending.fetch_or(bit, Ordering::Relaxed);
        if t.state() == TASK_SLEEPING && t.sleep_intr.load(Ordering::Relaxed) {
            t.set_state(TASK_RUNNABLE);
            t.wake_tick.store(0, Ordering::Relaxed);
            crate::proc::set_need_resched();
        }
        return 0;
    }
    if is_ignored(t, sig) {
        t.sig_pending.fetch_or(bit, Ordering::Relaxed);
        return 0;
    }
    t.sig_pending.fetch_or(bit, Ordering::Relaxed);
    if t.state() == TASK_SLEEPING && t.sleep_intr.load(Ordering::Relaxed) {
        t.set_state(TASK_RUNNABLE);
        t.wake_tick.store(0, Ordering::Relaxed);
        crate::proc::set_need_resched();
    }
    0
}

pub fn sig_init_task(t: &Task) {
    t.sig_pending.store(0, Ordering::Relaxed);
    t.sig_blocked.store(0, Ordering::Relaxed);
    t.sig_saved_mask.store(0, Ordering::Relaxed);
    t.sig_saved_valid.store(false, Ordering::Relaxed);
    t.sig_fault_addr.store(0, Ordering::Relaxed);
    t.sig_fault_code.store(0, Ordering::Relaxed);
    t.stop_sig.store(0, Ordering::Relaxed);
    t.stop_reported.store(false, Ordering::Relaxed);
    t.continued_flag.store(false, Ordering::Relaxed);
}

fn notify_parent(t: &Task, stop: bool) {
    let p = match task_find(t.ppid()) {
        Some(p) => p,
        None => return,
    };
    if stop {
        t.stop_sig.store(0, Ordering::Relaxed);
        t.stop_reported.store(false, Ordering::Relaxed);
        let sa = action_of(&p, SIGCHLD);
        if sa.flags & SA_NOCLDSTOP == 0 {
            send_signal(&p, SIGCHLD);
        }
        wakeup(alloc::sync::Arc::as_ptr(&p) as *const Task as u64);
    } else {
        send_signal(&p, SIGCHLD);
        wakeup(alloc::sync::Arc::as_ptr(&p) as *const Task as u64);
    }
}

fn stop_current(sig: i32) {
    let t = current();
    t.stop_sig.store(sig, Ordering::Relaxed);
    t.stop_reported.store(false, Ordering::Relaxed);
    t.continued_flag.store(false, Ordering::Relaxed);
    t.set_state(TASK_STOPPED);
    notify_parent(t, true);
    while current().state() == TASK_STOPPED {
        schedule();
    }
    if current().state() != TASK_ZOMBIE {
        current().continued_flag.store(true, Ordering::Relaxed);
        notify_parent(current(), false);
    }
}

pub fn take_stop_signal(t: &Task) -> i32 {
    let pending = t.sig_pending.load(Ordering::Relaxed) & !t.sig_blocked.load(Ordering::Relaxed);
    for s in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
        let bit = 1u64 << sigbit(s);
        if pending & bit != 0 && action_of(t, s).handler == SIG_DFL {
            t.sig_pending.fetch_and(!bit, Ordering::Relaxed);
            return s;
        }
    }
    0
}

pub fn stop_current_signal(sig: i32) {
    stop_current(sig);
}

const SIGFRAME_MAGIC: u64 = 0x5349_4746_524D_4531;
const UC_SIZE: usize = 968;
const UC_GREGS_OFF: usize = 40;
const UC_SIGMASK_OFF: usize = 296;
const INFO_SIZE: usize = 128;
const SIGFRAME_SIZE: usize = 8 + UC_SIZE + INFO_SIZE + 8; // pretcode + uc + info + magic

fn get_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap())
}
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}
fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_ne_bytes());
}

pub fn do_sigreturn(tf: &mut Trapframe) -> i32 {
    let base = tf.rsp.wrapping_sub(8);
    let mut frame = [0u8; SIGFRAME_SIZE];
    if copy_from_user(base, &mut frame).is_err() || get_u64(&frame, 8 + UC_SIZE + INFO_SIZE) != SIGFRAME_MAGIC {
        crate::proc::process::do_exit_group(SIGSEGV);
    }
    let uc = &frame[8..8 + UC_SIZE];
    let mask = get_u64(uc, UC_SIGMASK_OFF)
        & !((1u64 << sigbit(SIGKILL)) | (1u64 << sigbit(SIGSTOP)));
    current().sig_blocked.store(mask, Ordering::Relaxed);
    let gregs = &uc[UC_GREGS_OFF..UC_GREGS_OFF + 18 * 8];
    let g = |i: usize| get_u64(gregs, i * 8);
    tf.r8 = g(0);
    tf.r9 = g(1);
    tf.r10 = g(2);
    tf.r11 = g(3);
    tf.r12 = g(4);
    tf.r13 = g(5);
    tf.r14 = g(6);
    tf.r15 = g(7);
    tf.rdi = g(8);
    tf.rsi = g(9);
    tf.rbp = g(10);
    tf.rbx = g(11);
    tf.rdx = g(12);
    tf.rax = g(13);
    tf.rcx = g(14);
    tf.rsp = g(15);
    tf.rip = g(16);
    tf.rflags = g(17);
    tf.cs = 0x23;
    tf.ss = 0x1B;
    0
}

pub fn deliver_signals(tf: &mut Trapframe) {
    let t = current();
    if t.is_idle || t.mm_arc().is_none() {
        return;
    }
    if tf.cs & 3 == 0 {
        return;
    }
    let restore_mask = t.sig_saved_mask.load(Ordering::Relaxed);
    let had_saved = t.sig_saved_valid.swap(false, Ordering::Relaxed);
    let mut delivered = false;

    loop {
        let pending_raw = t.sig_pending.load(Ordering::Relaxed);
        let blocked = t.sig_blocked.load(Ordering::Relaxed);
        let mut pending = pending_raw & !blocked;
        if pending_raw & (1u64 << sigbit(SIGKILL)) != 0 {
            pending |= 1u64 << sigbit(SIGKILL);
        }
        if pending == 0 {
            break;
        }
        let mut sig = 1i32;
        while sig < NSIG as i32 && pending & (1u64 << sigbit(sig)) == 0 {
            sig += 1;
        }
        if sig >= NSIG as i32 {
            break;
        }
        let bit = 1u64 << sigbit(sig);
        t.sig_pending.fetch_and(!bit, Ordering::Relaxed);

        let sa = action_of(t, sig);
        let handler = sa.handler;

        if sig == SIGKILL {
            crate::proc::process::do_exit_group(SIGKILL);
        }
        if handler == SIG_IGN {
            continue;
        }
        if handler == SIG_DFL {
            let act = default_action(sig);
            if act == 0 {
                continue;
            }
            if act == 2 {
                stop_current(sig);
                continue;
            }
            crate::proc::process::do_exit_group(sig);
        }
        if sa.flags & SA_RESTORER == 0 || sa.restorer == 0 {
            crate::proc::process::do_exit_group(sig);
        }

        let sp = tf.rsp;
        let fsize = SIGFRAME_SIZE as u64;
        if sp < fsize + 0x1000 {
            crate::proc::process::do_exit_group(SIGSEGV);
        }
        let mut base = (sp - fsize) & !0xF;
        base -= 8;
        if base < 0x1000 {
            crate::proc::process::do_exit_group(SIGSEGV);
        }

        let mut frame = [0u8; SIGFRAME_SIZE];
        put_u64(&mut frame, 0, sa.restorer);
        put_u64(&mut frame, 8 + UC_SIZE + INFO_SIZE, SIGFRAME_MAGIC);
        {
            let uc = &mut frame[8..8 + UC_SIZE];
            let g_off = UC_GREGS_OFF;
            put_u64(uc, g_off + 0 * 8, tf.r8);
            put_u64(uc, g_off + 1 * 8, tf.r9);
            put_u64(uc, g_off + 2 * 8, tf.r10);
            put_u64(uc, g_off + 3 * 8, tf.r11);
            put_u64(uc, g_off + 4 * 8, tf.r12);
            put_u64(uc, g_off + 5 * 8, tf.r13);
            put_u64(uc, g_off + 6 * 8, tf.r14);
            put_u64(uc, g_off + 7 * 8, tf.r15);
            put_u64(uc, g_off + 8 * 8, tf.rdi);
            put_u64(uc, g_off + 9 * 8, tf.rsi);
            put_u64(uc, g_off + 10 * 8, tf.rbp);
            put_u64(uc, g_off + 11 * 8, tf.rbx);
            put_u64(uc, g_off + 12 * 8, tf.rdx);
            put_u64(uc, g_off + 13 * 8, tf.rax);
            put_u64(uc, g_off + 14 * 8, tf.rcx);
            put_u64(uc, g_off + 15 * 8, tf.rsp);
            put_u64(uc, g_off + 16 * 8, tf.rip);
            put_u64(uc, g_off + 17 * 8, tf.rflags);
            put_u64(uc, g_off + 18 * 8, (tf.cs & 0xffff) | ((tf.ss & 0xffff) << 16));
            put_u64(uc, g_off + 19 * 8, tf.error);
            put_u64(uc, g_off + 20 * 8, tf.vector);
            put_u64(uc, g_off + 21 * 8, 0);
            put_u64(uc, g_off + 22 * 8, 0);

            let saved_mask = if !delivered && had_saved {
                restore_mask
            } else {
                t.sig_blocked.load(Ordering::Relaxed)
            };
            put_u64(uc, UC_SIGMASK_OFF, saved_mask);

            let mut si_code = SI_USER;
            let mut si_addr = 0u64;
            if sig == SIGSEGV || sig == SIGBUS {
                si_addr = t.sig_fault_addr.load(Ordering::Relaxed);
                let fc = t.sig_fault_code.load(Ordering::Relaxed);
                si_code = if fc != 0 {
                    fc
                } else if sig == SIGSEGV {
                    1
                } else {
                    2
                };
                put_u64(uc, g_off + 22 * 8, si_addr);
            }
            let info_off = 8 + UC_SIZE;
            put_u32(&mut frame, info_off, sig as u32);
            put_u32(&mut frame, info_off + 4, 0);
            put_u32(&mut frame, info_off + 8, si_code as u32);
            if sig == SIGSEGV || sig == SIGBUS {
                put_u64(&mut frame, info_off + 16, si_addr);
            } else {
                put_u32(&mut frame, info_off + 16, t.pid as u32);
                put_u32(&mut frame, info_off + 20, 0);
            }
        }

        if copy_to_user(base, &frame).is_err() {
            crate::proc::process::do_exit_group(SIGSEGV);
        }

        let mut newmask = t.sig_blocked.load(Ordering::Relaxed) | sa.mask;
        if sa.flags & SA_NODEFER == 0 {
            newmask |= bit;
        }
        newmask &= !((1u64 << sigbit(SIGKILL)) | (1u64 << sigbit(SIGSTOP)));
        t.sig_blocked.store(newmask, Ordering::Relaxed);
        if sa.flags & SA_RESETHAND != 0 {
            let mut na = sa;
            na.handler = SIG_DFL;
            set_action(t, sig, na);
        }

        tf.rdi = sig as u64;
        tf.rsi = base + 8 + UC_SIZE as u64;
        tf.rdx = base + 8;
        tf.rip = handler;
        tf.rsp = base;
        tf.rflags &= !(0x400 | 0x100);
        tf.cs = 0x23;
        tf.ss = 0x1B;
        delivered = true;
    }
    if had_saved && !delivered {
        t.sig_blocked.store(restore_mask, Ordering::Relaxed);
    }
    let _ = jiffies();
    let _ = send_signal_pgrp;
}
