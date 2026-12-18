pub mod signal;
pub mod elf;
pub mod process;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use crate::arch::{
    fpu_init_state, fpu_restore, fpu_save, irq_restore, irq_save, rdmsr, switch_context, tss_set_rsp0,
    set_syscall_kstack, write_cr3, wrmsr, MSR_FS_BASE, MSR_KERNEL_GS_BASE, HZ, PAGE_SHIFT, PAGE_SIZE,
};
use crate::drivers::tty::Tty;
use crate::errno::*;
use crate::fs::{FdTable, File, Inode};
use crate::mem::mm::Mm;
use crate::mem::pmm;
use crate::sync::SpinLock;
use crate::sysdefs::*;

pub const TASK_RUNNABLE: i32 = 0;
pub const TASK_RUNNING: i32 = 1;
pub const TASK_SLEEPING: i32 = 2;
pub const TASK_ZOMBIE: i32 = 3;
pub const TASK_STOPPED: i32 = 4;

pub const KSTACK_PAGES: usize = 4;
pub const KSTACK_SIZE: u64 = (KSTACK_PAGES as u64) * PAGE_SIZE;

#[repr(C)]
pub struct Context {
    pub rsp: u64,
}

#[repr(C, align(16))]
pub struct FpuState {
    pub data: [u8; 512],
}

pub struct KernelStack {
    pub pa: u64,
    pub pages: usize,
    pub base: u64,
    pub top: u64,
}

impl KernelStack {
    pub fn alloc(pages: usize) -> Option<Self> {
        let pa = pmm::alloc_pages(pages);
        if pa == 0 {
            return None;
        }
        let base = crate::mem::phys_to_virt(pa);
        let top = base + (pages as u64) * PAGE_SIZE;
        Some(Self { pa, pages, base, top })
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        pmm::free_pages(self.pa, self.pages);
    }
}

#[derive(Clone, Copy, Default)]
pub struct PosixTimer {
    pub used: bool,
    pub signo: i32,
    pub next_tick: u64,
    pub interval: u64,
}

pub struct Task {
    pub pid: i32,
    pub tgid: i32,
    pub ppid: AtomicI32,
    pub pgrp: AtomicI32,
    pub sid: AtomicI32,
    pub state: AtomicI32,
    pub exit_code: AtomicI32,
    pub is_idle: bool,
    pub stop_sig: AtomicI32,
    pub stop_reported: AtomicBool,
    pub continued_flag: AtomicBool,

    pub mm: SpinLock<Option<Arc<Mm>>>,
    pub cwd: SpinLock<Option<Arc<Inode>>>,
    pub fdtab: SpinLock<Option<Arc<SpinLock<FdTable>>>>,
    pub sigacts: SpinLock<Option<Arc<SpinLock<signal::SigActions>>>>,
    pub tty: SpinLock<Option<Arc<Tty>>>,

    pub comm: SpinLock<String>,
    pub exe_path: SpinLock<Option<String>>,
    pub cmdline: SpinLock<Vec<u8>>,

    pub fs_base: AtomicU64,
    pub gs_base: AtomicU64,
    pub clear_child_tid: AtomicU64,
    pub robust_list: AtomicU64,

    pub sig_pending: AtomicU64,
    pub sig_blocked: AtomicU64,
    pub sig_saved_mask: AtomicU64,
    pub sig_saved_valid: AtomicBool,
    pub sig_fault_addr: AtomicU64,
    pub sig_fault_code: AtomicI32,

    pub wait_chan: AtomicU64,
    pub wake_tick: AtomicU64,
    pub sleep_intr: AtomicBool,
    pub alarm_tick: AtomicU64,
    pub alarm_interval: AtomicU64,
    pub ptimers: SpinLock<[PosixTimer; NR_POSIX_TIMERS]>,

    pub futex_addr: AtomicU64,
    pub start_tick: AtomicU64,
    pub min_flt: AtomicU64,
    pub umask: AtomicU32,

    pub kstack: Option<KernelStack>,
    pub kstack_top: u64,
    pub ctx: UnsafeCell<Context>,
    pub fpu: UnsafeCell<FpuState>,
}

// Tasks are only accessed from kernel mode on a single CPU; schedules are
// serialized by the global scheduler, so the context/FPU cells need no lock.
unsafe impl Send for Task {}
unsafe impl Sync for Task {}

impl Task {
    pub fn alloc(pid: i32, tgid: i32, is_idle: bool, boot_stack_top: u64) -> Option<Arc<Task>> {
        let (kstack, kstack_top) = if is_idle {
            (None, boot_stack_top)
        } else {
            let ks = KernelStack::alloc(KSTACK_PAGES)?;
            let top = ks.top;
            (Some(ks), top)
        };
        let j = jiffies();
        let t = Arc::new(Task {
            pid,
            tgid,
            ppid: AtomicI32::new(0),
            pgrp: AtomicI32::new(pid),
            sid: AtomicI32::new(pid),
            state: AtomicI32::new(TASK_RUNNABLE),
            exit_code: AtomicI32::new(0),
            is_idle,
            stop_sig: AtomicI32::new(0),
            stop_reported: AtomicBool::new(false),
            continued_flag: AtomicBool::new(false),
            mm: SpinLock::new(None),
            cwd: SpinLock::new(None),
            fdtab: SpinLock::new(None),
            sigacts: SpinLock::new(None),
            tty: SpinLock::new(None),
            comm: SpinLock::new(String::new()),
            exe_path: SpinLock::new(None),
            cmdline: SpinLock::new(Vec::new()),
            fs_base: AtomicU64::new(0),
            gs_base: AtomicU64::new(0),
            clear_child_tid: AtomicU64::new(0),
            robust_list: AtomicU64::new(0),
            sig_pending: AtomicU64::new(0),
            sig_blocked: AtomicU64::new(0),
            sig_saved_mask: AtomicU64::new(0),
            sig_saved_valid: AtomicBool::new(false),
            sig_fault_addr: AtomicU64::new(0),
            sig_fault_code: AtomicI32::new(0),
            wait_chan: AtomicU64::new(0),
            wake_tick: AtomicU64::new(0),
            sleep_intr: AtomicBool::new(false),
            alarm_tick: AtomicU64::new(0),
            alarm_interval: AtomicU64::new(0),
            ptimers: SpinLock::new([PosixTimer::default(); NR_POSIX_TIMERS]),
            futex_addr: AtomicU64::new(0),
            start_tick: AtomicU64::new(j),
            min_flt: AtomicU64::new(0),
            umask: AtomicU32::new(0),
            kstack,
            kstack_top,
            ctx: UnsafeCell::new(Context { rsp: 0 }),
            fpu: UnsafeCell::new(FpuState { data: [0; 512] }),
        });
        fpu_init_state(t.fpu_ptr());
        Some(t)
    }

    pub fn ctx_rsp_ptr(&self) -> *mut u64 {
        self.ctx.get() as *mut u64
    }
    pub fn ctx_rsp(&self) -> u64 {
        unsafe { (*self.ctx.get()).rsp }
    }
    pub fn set_ctx_rsp(&self, rsp: u64) {
        unsafe {
            (*self.ctx.get()).rsp = rsp;
        }
    }
    pub fn fpu_ptr(&self) -> *mut u8 {
        self.fpu.get() as *mut u8
    }

    pub fn state(&self) -> i32 {
        self.state.load(Ordering::Relaxed)
    }
    pub fn state_code(&self) -> i32 {
        self.state.load(Ordering::Relaxed)
    }
    pub fn set_state(&self, s: i32) {
        self.state.store(s, Ordering::Relaxed);
    }
    pub fn ppid(&self) -> i32 {
        self.ppid.load(Ordering::Relaxed)
    }
    pub fn pgrp(&self) -> i32 {
        self.pgrp.load(Ordering::Relaxed)
    }
    pub fn sid(&self) -> i32 {
        self.sid.load(Ordering::Relaxed)
    }
    pub fn umask(&self) -> u32 {
        self.umask.load(Ordering::Relaxed)
    }
    pub fn set_umask(&self, v: u32) {
        self.umask.store(v, Ordering::Relaxed);
    }
    pub fn sig_pending_val(&self) -> u64 {
        self.sig_pending.load(Ordering::Relaxed)
    }
    pub fn sig_blocked_val(&self) -> u64 {
        self.sig_blocked.load(Ordering::Relaxed)
    }
    pub fn set_sig_blocked(&self, v: u64) {
        self.sig_blocked.store(v, Ordering::Relaxed);
    }

    pub fn comm_string(&self) -> String {
        self.comm.lock().clone()
    }
    pub fn set_comm(&self, name: &str) {
        let mut s = String::new();
        for c in name.chars() {
            if s.len() + c.len_utf8() > 15 {
                break;
            }
            s.push(c);
        }
        *self.comm.lock() = s;
    }
    pub fn exe_path_string(&self) -> Option<String> {
        self.exe_path.lock().clone()
    }
    pub fn cmdline_bytes(&self) -> Vec<u8> {
        self.cmdline.lock().clone()
    }

    pub fn mm_arc(&self) -> Option<Arc<Mm>> {
        self.mm.lock().clone()
    }
    pub fn set_mm(&self, mm: Option<Arc<Mm>>) {
        *self.mm.lock() = mm;
    }
    pub fn cwd_inode(&self) -> Option<Arc<Inode>> {
        self.cwd.lock().clone()
    }
    pub fn set_cwd(&self, cwd: Option<Arc<Inode>>) {
        *self.cwd.lock() = cwd;
    }
    pub fn get_tty(&self) -> Option<Arc<Tty>> {
        self.tty.lock().clone()
    }
    pub fn set_tty(&self, tty: Option<Arc<Tty>>) {
        *self.tty.lock() = tty;
    }
    pub fn clear_tty_if(&self, t: &Arc<Tty>) -> bool {
        let mut g = self.tty.lock();
        if let Some(cur) = g.as_ref() {
            if Arc::ptr_eq(cur, t) {
                *g = None;
                return true;
            }
        }
        false
    }
    pub fn tty_pgrp(&self) -> i32 {
        match self.get_tty() {
            Some(t) => t.state.lock().pgrp,
            None => 0,
        }
    }
    pub fn vsize(&self) -> u64 {
        match self.mm_arc() {
            Some(mm) => mm.vsize(),
            None => 0,
        }
    }
    pub fn mm_vmas(&self) -> Vec<(u64, u64, u32)> {
        match self.mm_arc() {
            Some(mm) => mm.vmas_info(),
            None => Vec::new(),
        }
    }

    pub fn fdtab_arc(&self) -> Option<Arc<SpinLock<FdTable>>> {
        self.fdtab.lock().clone()
    }
    pub fn set_fdtab(&self, ft: Option<Arc<SpinLock<FdTable>>>) {
        *self.fdtab.lock() = ft;
    }
    pub fn sigacts_arc(&self) -> Option<Arc<SpinLock<signal::SigActions>>> {
        self.sigacts.lock().clone()
    }
    pub fn set_sigacts(&self, sa: Option<Arc<SpinLock<signal::SigActions>>>) {
        *self.sigacts.lock() = sa;
    }

    pub fn fd_get(&self, fd: i32) -> Option<Arc<File>> {
        if fd < 0 || fd as usize >= NR_FD {
            return None;
        }
        let ft = self.fdtab_arc()?;
        ft.lock().files[fd as usize].clone()
    }
    pub fn fd_install(&self, file: Arc<File>, cloexec: bool) -> Result<i32, i32> {
        let ft = self.fdtab_arc().ok_or(EBADF)?;
        let mut g = ft.lock();
        for i in 0..NR_FD {
            if g.files[i].is_none() {
                g.files[i] = Some(file);
                g.fd_flags[i] = if cloexec { FD_CLOEXEC } else { 0 };
                return Ok(i as i32);
            }
        }
        Err(EMFILE)
    }
    pub fn fd_install_at(&self, fd: i32, file: Arc<File>, cloexec: bool) -> Result<i32, i32> {
        if fd < 0 || fd as usize >= NR_FD {
            return Err(EBADF);
        }
        let ft = self.fdtab_arc().ok_or(EBADF)?;
        let mut g = ft.lock();
        g.files[fd as usize] = Some(file);
        g.fd_flags[fd as usize] = if cloexec { FD_CLOEXEC } else { 0 };
        Ok(fd)
    }
    pub fn new_fdtable() -> Arc<SpinLock<FdTable>> {
        Arc::new(SpinLock::new(FdTable::new()))
    }
}

// ======================= global scheduler state =======================

static TASKS: SpinLock<Vec<Arc<Task>>> = SpinLock::new(Vec::new());
static CURRENT_ARC: SpinLock<Option<Arc<Task>>> = SpinLock::new(None);
static CURRENT_PTR: AtomicPtr<Task> = AtomicPtr::new(ptr::null_mut());
static JIFFIES: AtomicU64 = AtomicU64::new(0);
static NEED_RESCHED: AtomicBool = AtomicBool::new(false);
static NEXT_PID: AtomicI32 = AtomicI32::new(1);

pub fn current() -> &'static Task {
    unsafe { &*CURRENT_PTR.load(Ordering::Acquire) }
}

pub fn current_arc() -> Arc<Task> {
    CURRENT_ARC.lock().as_ref().unwrap().clone()
}

pub fn current_mm() -> Option<Arc<Mm>> {
    current().mm_arc()
}

pub fn inc_min_flt() {
    current().min_flt.fetch_add(1, Ordering::Relaxed);
}

pub fn next_pid() -> i32 {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

pub fn jiffies() -> u64 {
    JIFFIES.load(Ordering::Relaxed)
}

pub fn need_resched() -> bool {
    NEED_RESCHED.load(Ordering::Relaxed)
}

pub fn set_need_resched() {
    NEED_RESCHED.store(true, Ordering::Relaxed);
}

pub fn sched_init(boot_stack_top: u64) {
    let idle = Task::alloc(0, 0, true, boot_stack_top).expect("idle task");
    idle.set_state(TASK_RUNNING);
    TASKS.lock().push(idle.clone());
    *CURRENT_ARC.lock() = Some(idle.clone());
    CURRENT_PTR.store(Arc::as_ptr(&idle) as *mut Task, Ordering::Release);
    JIFFIES.store(0, Ordering::Relaxed);
    NEED_RESCHED.store(false, Ordering::Relaxed);
}

pub fn task_add(t: Arc<Task>) {
    TASKS.lock().push(t);
}

pub fn task_remove(t: &Arc<Task>) {
    let ptr_t = Arc::as_ptr(t) as *const Task;
    TASKS.lock().retain(|x| Arc::as_ptr(x) as *const Task != ptr_t);
}

pub fn task_find(pid: i32) -> Option<Arc<Task>> {
    if pid <= 0 {
        return None;
    }
    let tasks = TASKS.lock();
    for t in tasks.iter() {
        if !t.is_idle && t.pid == pid {
            return Some(t.clone());
        }
    }
    None
}

pub fn task_list() -> Vec<Arc<Task>> {
    let tasks = TASKS.lock();
    tasks.iter().filter(|t| !t.is_idle).cloned().collect()
}

pub fn task_count() -> usize {
    TASKS.lock().iter().filter(|t| !t.is_idle).count()
}

pub fn schedule() {
    let flags = irq_save();
    let prev_ptr = CURRENT_PTR.load(Ordering::Acquire);
    if prev_ptr.is_null() {
        irq_restore(flags);
        return;
    }
    let prev = unsafe { &*prev_ptr };
    if prev.state() == TASK_RUNNING {
        prev.set_state(TASK_RUNNABLE);
    }

    let next_ptr: *const Task;
    let next_kstack_top: u64;
    let next_pml4: u64;
    let next_fs: u64;
    let next_gs: u64;
    {
        let tasks = TASKS.lock();
        let prev_idx = tasks
            .iter()
            .position(|t| Arc::as_ptr(t) as *const Task == prev_ptr as *const Task)
            .unwrap_or(0);
        let mut chosen: Option<usize> = None;
        let n = tasks.len();
        for off in 1..=n {
            let idx = (prev_idx + off) % n;
            let t = &tasks[idx];
            if !t.is_idle && t.state() == TASK_RUNNABLE {
                chosen = Some(idx);
                break;
            }
        }
        if chosen.is_none() {
            if prev.state() == TASK_RUNNABLE {
                chosen = Some(prev_idx);
            } else {
                chosen = tasks.iter().position(|t| t.is_idle);
            }
        }
        let idx = chosen.unwrap_or(0);
        let next_arc = tasks[idx].clone();
        next_ptr = Arc::as_ptr(&next_arc) as *const Task;
        let next = unsafe { &*next_ptr };
        next_kstack_top = next.kstack_top;
        next_pml4 = if next.is_idle {
            crate::mem::vmm::kernel_pml4_phys()
        } else {
            next.mm
                .lock()
                .as_ref()
                .map(|m| m.pml4_phys)
                .unwrap_or_else(crate::mem::vmm::kernel_pml4_phys)
        };
        next_fs = next.fs_base.load(Ordering::Relaxed);
        next_gs = next.gs_base.load(Ordering::Relaxed);
        if Arc::as_ptr(&next_arc) as *const Task == prev_ptr as *const Task {
            next.set_state(TASK_RUNNING);
            // Reuse next_arc just to own the ref for this branch; drops at scope end.
            drop(next_arc);
            NEED_RESCHED.store(false, Ordering::Relaxed);
            drop(tasks);
            irq_restore(flags);
            return;
        }
        next.set_state(TASK_RUNNING);
        *CURRENT_ARC.lock() = Some(next_arc);
    }
    // All Arc locals are now dropped; only global tables own tasks across switch.
    let next = unsafe { &*next_ptr };
    let prev_fs = rdmsr(MSR_FS_BASE);
    let prev_gs = rdmsr(MSR_KERNEL_GS_BASE);
    prev.fs_base.store(prev_fs, Ordering::Relaxed);
    prev.gs_base.store(prev_gs, Ordering::Relaxed);
    CURRENT_PTR.store(next_ptr as *mut Task, Ordering::Release);
    write_cr3(next_pml4);
    tss_set_rsp0(next_kstack_top);
    set_syscall_kstack(next_kstack_top);
    wrmsr(MSR_FS_BASE, next_fs);
    wrmsr(MSR_KERNEL_GS_BASE, next_gs);
    unsafe {
        fpu_save(prev.fpu_ptr());
        fpu_restore(next.fpu_ptr());
        switch_context(prev.ctx_rsp_ptr(), next.ctx_rsp_ptr());
    }
    let _ = next;
    irq_restore(flags);
}

pub fn sched_tick() {
    let j = JIFFIES.fetch_add(1, Ordering::Relaxed) + 1;
    let tasks = TASKS.lock();
    for t in tasks.iter() {
        if t.is_idle {
            continue;
        }
        if t.state() == TASK_SLEEPING {
            let wt = t.wake_tick.load(Ordering::Relaxed);
            if wt != 0 && j >= wt {
                t.wake_tick.store(0, Ordering::Relaxed);
                t.set_state(TASK_RUNNABLE);
            }
        }
        let at = t.alarm_tick.load(Ordering::Relaxed);
        if at != 0 && j >= at {
            let iv = t.alarm_interval.load(Ordering::Relaxed);
            t.alarm_tick.store(if iv != 0 { j + iv } else { 0 }, Ordering::Relaxed);
            signal::send_signal(t, SIGALRM);
        }
        let mut sigs = [0i32; NR_POSIX_TIMERS];
        let mut nsig = 0usize;
        {
            let mut pts = t.ptimers.lock();
            for pt in pts.iter_mut() {
                if !pt.used || pt.next_tick == 0 || j < pt.next_tick {
                    continue;
                }
                pt.next_tick = if pt.interval != 0 { pt.next_tick + pt.interval } else { 0 };
                if pt.next_tick != 0 && pt.next_tick <= j {
                    pt.next_tick = j + pt.interval;
                }
                if pt.signo > 0 && (pt.signo as usize) < NSIG && nsig < sigs.len() {
                    sigs[nsig] = pt.signo;
                    nsig += 1;
                }
            }
        }
        for &s in sigs.iter().take(nsig) {
            signal::send_signal(t, s);
        }
    }
    NEED_RESCHED.store(true, Ordering::Relaxed);
}

pub fn wakeup(chan: u64) {
    let tasks = TASKS.lock();
    let mut woke = false;
    for t in tasks.iter() {
        if t.is_idle {
            continue;
        }
        if t.state() == TASK_SLEEPING && t.wait_chan.load(Ordering::Relaxed) == chan {
            t.wait_chan.store(0, Ordering::Relaxed);
            t.wake_tick.store(0, Ordering::Relaxed);
            t.set_state(TASK_RUNNABLE);
            woke = true;
        }
    }
    if woke {
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
}

pub fn sleep_on(chan: u64, deadline_tick: u64, interruptible: bool) -> Result<(), i32> {
    let flags = irq_save();
    let cur = current();
    if interruptible && signal::signal_pending(cur) {
        irq_restore(flags);
        return Err(EINTR);
    }
    cur.wait_chan.store(chan, Ordering::Relaxed);
    cur.wake_tick.store(deadline_tick, Ordering::Relaxed);
    cur.sleep_intr.store(interruptible, Ordering::Relaxed);
    cur.set_state(TASK_SLEEPING);
    schedule();
    cur.wait_chan.store(0, Ordering::Relaxed);
    cur.wake_tick.store(0, Ordering::Relaxed);
    irq_restore(flags);
    if interruptible && signal::signal_pending(cur) {
        Err(EINTR)
    } else {
        Ok(())
    }
}

pub fn msleep(ticks: u64) {
    if ticks == 0 {
        schedule();
        return;
    }
    let _ = sleep_on(1, jiffies() + ticks, true);
}

pub fn fd_get_current(fd: i32) -> Option<Arc<File>> {
    current().fd_get(fd)
}

pub fn signal_pending_current() -> bool {
    signal::signal_pending(current())
}

pub fn send_signal_current(sig: i32) {
    signal::send_signal(current(), sig);
}

pub fn send_signal_pgrp(pgrp: i32, sig: i32) -> i32 {
    if pgrp <= 0 {
        return -ESRCH;
    }
    let tasks = task_list();
    let mut n = 0;
    for t in tasks {
        if t.pgrp() == pgrp && t.pid > 0 {
            signal::send_signal(&t, sig);
            n += 1;
        }
    }
    if n > 0 {
        0
    } else {
        -ESRCH
    }
}

pub fn futex_wake_mm(mm: &Arc<Mm>, uaddr: u64, n: i32) -> i32 {
    let tasks = task_list();
    let mut woken = 0i32;
    for t in tasks {
        if woken >= n {
            break;
        }
        if t.state() == TASK_SLEEPING && t.futex_addr.load(Ordering::Relaxed) == uaddr {
            let same_mm = match (t.mm_arc(), Some(mm.clone())) {
                (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
                _ => false,
            };
            if same_mm {
                t.futex_addr.store(0, Ordering::Relaxed);
                t.wake_tick.store(0, Ordering::Relaxed);
                t.set_state(TASK_RUNNABLE);
                NEED_RESCHED.store(true, Ordering::Relaxed);
                woken += 1;
            }
        }
    }
    woken
}

pub fn clear_child_tid(task: &Task) {
    let addr = task.clear_child_tid.swap(0, Ordering::Relaxed);
    if addr != 0 {
        if let Some(mm) = task.mm_arc() {
            let zero = [0u8; 4];
            let _ = mm.write_mm(addr, &zero);
            let tasks = task_list();
            for w in tasks {
                if w.state() == TASK_SLEEPING && w.futex_addr.load(Ordering::Relaxed) == addr {
                    let same = match (w.mm_arc(), Some(mm.clone())) {
                        (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
                        _ => false,
                    };
                    if same {
                        w.futex_addr.store(0, Ordering::Relaxed);
                        w.wake_tick.store(0, Ordering::Relaxed);
                        w.set_state(TASK_RUNNABLE);
                        NEED_RESCHED.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

pub fn hz() -> u64 {
    HZ
}

pub fn page_shift() -> u64 {
    PAGE_SHIFT
}
