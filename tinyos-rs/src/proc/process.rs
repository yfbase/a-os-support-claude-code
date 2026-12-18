use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use crate::arch::{
    fpu_save, fork_ret, wrmsr, write_cr3, Trapframe, HZ, MSR_FS_BASE, MSR_KERNEL_GS_BASE,
    USER_STACK_SIZE, USER_STACK_TOP,
};
use crate::drivers::tty::console_tty;
use crate::errno::*;
use crate::fs::{root_inode, vfs_lookup, File, Inode};
use crate::mem::mm::{copy_from_user, copy_str_from_user, copy_to_user, Mm};
use crate::mem::vmm::{kernel_pml4_phys, PROT_READ, PROT_WRITE};
use crate::proc::elf::{elf_load, ElfInfo};
use crate::proc::signal::{new_sigactions, send_signal};
use crate::proc::{
    clear_child_tid, current, next_pid, schedule, task_add, task_find, task_list,
    task_remove, Task, TASK_RUNNABLE, TASK_ZOMBIE,
};
use crate::sync::SpinLock;
use crate::sysdefs::*;

fn copy_user_strv(user_ptr: u64, max: usize) -> Result<Vec<String>, i32> {
    let mut out = Vec::new();
    if user_ptr == 0 {
        return Ok(out);
    }
    for n in 0..max {
        let mut raw = [0u8; 8];
        copy_from_user(user_ptr + (n as u64) * 8, &mut raw)?;
        let up = u64::from_ne_bytes(raw);
        if up == 0 {
            break;
        }
        let s = copy_str_from_user(up, PATH_MAX)?;
        out.push(s);
    }
    Ok(out)
}

fn mm_write_u64(mm: &Arc<Mm>, va: u64, val: u64) -> Result<(), i32> {
    mm.write_mm(va, &val.to_ne_bytes())
}

fn push_bytes(mm: &Arc<Mm>, sp: &mut u64, data: &[u8]) -> Result<(), i32> {
    let nsp = crate::mem::align_down(sp.checked_sub(data.len() as u64).ok_or(E2BIG)?, 16);
    if nsp < USER_STACK_TOP - USER_STACK_SIZE {
        return Err(E2BIG);
    }
    *sp = nsp;
    mm.write_mm(nsp, data)
}

fn push_string(mm: &Arc<Mm>, sp: &mut u64, s: &str) -> Result<u64, i32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    let len = bytes.len() as u64;
    let nsp = sp.checked_sub(len).ok_or(E2BIG)?;
    if nsp < USER_STACK_TOP - USER_STACK_SIZE {
        return Err(E2BIG);
    }
    *sp = nsp;
    mm.write_mm(nsp, &bytes)?;
    Ok(nsp)
}

fn setup_stack(
    mm: &Arc<Mm>,
    ei: &ElfInfo,
    argv: &[String],
    envp: &[String],
    execfn: &str,
) -> Result<Trapframe, i32> {
    mm.add_vma(
        USER_STACK_TOP - USER_STACK_SIZE,
        USER_STACK_TOP,
        PROT_READ | PROT_WRITE,
        true,
        None,
        0,
    )?;
    let mut sp = USER_STACK_TOP;
    let argc = argv.len().min(63);
    let envc = envp.len().min(63);
    let mut env_ptrs = vec![0u64; envc];
    let mut argv_ptrs = vec![0u64; argc];
    for i in (0..envc).rev() {
        env_ptrs[i] = push_string(mm, &mut sp, &envp[i])?;
    }
    for i in (0..argc).rev() {
        argv_ptrs[i] = push_string(mm, &mut sp, &argv[i])?;
    }
    let mut rnd = [0u8; 16];
    for i in (0..16).step_by(8) {
        let v = crate::fs::random_u64().to_ne_bytes();
        rnd[i..i + 8].copy_from_slice(&v);
    }
    push_bytes(mm, &mut sp, &rnd)?;
    let random_ptr = sp;
    let platform_ptr = push_string(mm, &mut sp, "x86_64")?;
    let execfn_owned = if execfn.is_empty() {
        if argc > 0 { argv[0].as_str() } else { "/init" }
    } else {
        execfn
    };
    let execfn_ptr = push_string(mm, &mut sp, execfn_owned)?;

    let nq = 1 + (argc as u64 + 1) + 1 + (envc as u64 + 1) + 1 + 18 * 2;
    let base = crate::mem::align_down(sp.checked_sub(nq * 8).ok_or(E2BIG)?, 16);
    if base < USER_STACK_TOP - USER_STACK_SIZE {
        return Err(E2BIG);
    }
    let mut p = base;
    mm_write_u64(mm, p, argc as u64)?;
    p += 8;
    for i in 0..argc {
        mm_write_u64(mm, p, argv_ptrs[i])?;
        p += 8;
    }
    mm_write_u64(mm, p, 0)?;
    p += 8;
    for i in 0..envc {
        mm_write_u64(mm, p, env_ptrs[i])?;
        p += 8;
    }
    mm_write_u64(mm, p, 0)?;
    p += 8;
    let auxv: [(u64, u64); 18] = [
        (3, ei.phdr),
        (4, ei.phent),
        (5, ei.phnum),
        (6, 4096),
        (7, ei.interp_base),
        (8, 0),
        (9, ei.entry),
        (11, 0),
        (12, 0),
        (13, 0),
        (14, 0),
        (15, platform_ptr),
        (16, 0),
        (17, HZ),
        (23, 0),
        (25, random_ptr),
        (31, execfn_ptr),
        (0, 0),
    ];
    for &(k, v) in auxv.iter() {
        mm_write_u64(mm, p, k)?;
        p += 8;
        mm_write_u64(mm, p, v)?;
        p += 8;
    }
    let mut tf = Trapframe::default();
    tf.rip = if ei.start != 0 { ei.start } else { ei.entry };
    tf.rsp = base;
    tf.rflags = 0x202;
    tf.cs = 0x23;
    tf.ss = 0x1B;
    Ok(tf)
}

fn load_exec(
    mm: &Arc<Mm>,
    path: &str,
    inode: &Arc<Inode>,
    argv_in: &[String],
    envp: &[String],
) -> Result<Trapframe, i32> {
    if inode.is_dir() {
        return Err(EACCES);
    }
    let sz = inode.size();
    let mut head = Vec::new();
    if sz >= 2 {
        let n = sz.min(256) as usize;
        head.resize(n, 0);
        if crate::fs::inode_read_at(inode, 0, &mut head).is_err() {
            return Err(EIO);
        }
    }
    let mut final_argv: Vec<String> = Vec::new();
    let ei: ElfInfo;
    if head.len() >= 2 && head[0] == b'#' && head[1] == b'!' {
        let mut p = 2usize;
        while p < head.len() && (head[p] == b' ' || head[p] == b'\t') {
            p += 1;
        }
        let mut interp = Vec::new();
        while p < head.len()
            && head[p] != b' '
            && head[p] != b'\t'
            && head[p] != b'\n'
            && head[p] != b'\r'
        {
            if interp.len() + 1 < 256 {
                interp.push(head[p]);
            }
            p += 1;
        }
        while p < head.len() && (head[p] == b' ' || head[p] == b'\t') {
            p += 1;
        }
        let mut optarg = Vec::new();
        while p < head.len() && head[p] != b'\n' && head[p] != b'\r' {
            if optarg.len() + 1 < 256 {
                optarg.push(head[p]);
            }
            p += 1;
        }
        while matches!(optarg.last(), Some(b' ') | Some(b'\t')) {
            optarg.pop();
        }
        if interp.is_empty() {
            return Err(ENOEXEC);
        }
        let interp_s = String::from_utf8_lossy(&interp).into_owned();
        let optarg_s = String::from_utf8_lossy(&optarg).into_owned();
        let root = root_inode();
        let ii = vfs_lookup(&root, &interp_s, true)?;
        ei = elf_load(mm, &ii)?;
        final_argv.push(interp_s);
        if !optarg_s.is_empty() {
            final_argv.push(optarg_s);
        }
        final_argv.push(path.to_string());
        for a in argv_in.iter().skip(1) {
            if final_argv.len() >= 63 {
                break;
            }
            final_argv.push(a.clone());
        }
    } else {
        ei = elf_load(mm, inode)?;
        for a in argv_in.iter() {
            if final_argv.len() >= 63 {
                break;
            }
            final_argv.push(a.clone());
        }
        if final_argv.is_empty() {
            final_argv.push(path.to_string());
        }
    }
    if final_argv.is_empty() {
        final_argv.push(path.to_string());
    }
    setup_stack(mm, &ei, &final_argv, envp, path)
}

fn set_comm_cmdline(t: &Task, path: &str, argv: &[String]) {
    let base = path.rsplit('/').next().unwrap_or(path);
    t.set_comm(base);
    *t.exe_path.lock() = Some(path.to_string());
    let mut cmd = Vec::new();
    for a in argv {
        if cmd.len() >= 256 {
            break;
        }
        let bytes = a.as_bytes();
        let mut l = bytes.len() + 1;
        if cmd.len() + l > 256 {
            l = 256 - cmd.len();
        }
        let copy = bytes.len().min(l);
        cmd.extend_from_slice(&bytes[..copy]);
        if l > copy {
            cmd.push(0);
        }
        if l == bytes.len() + 1 {
            // NUL already included via copy + push above
        }
    }
    *t.cmdline.lock() = cmd;
}

pub fn do_execve(tf: &mut Trapframe, path: &str, uargv: u64, uenvp: u64) -> i32 {
    let cwd = match current().cwd_inode() {
        Some(c) => c,
        None => root_inode(),
    };
    let inode = match vfs_lookup(&cwd, path, true) {
        Ok(i) => i,
        Err(e) => return -e,
    };
    if inode.is_dir() {
        return -EACCES;
    }
    let kargv = match copy_user_strv(uargv, 63) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    let kenvp = match copy_user_strv(uenvp, 63) {
        Ok(v) => v,
        Err(e) => return -e,
    };
    let nm = match Mm::create() {
        Some(m) => m,
        None => return -ENOMEM,
    };
    let newtf = match load_exec(&nm, path, &inode, &kargv, &kenvp) {
        Ok(t) => t,
        Err(e) => return -e,
    };

    let cur = current();
    if let Some(ft) = cur.fdtab_arc() {
        let mut g = ft.lock();
        for fd in 0..NR_FD {
            if g.files[fd].is_some() && g.fd_flags[fd] & FD_CLOEXEC != 0 {
                g.files[fd] = None;
            }
            g.fd_flags[fd] &= !FD_CLOEXEC;
        }
    }
    if let Some(sa) = cur.sigacts_arc() {
        let mut g = sa.lock();
        for a in g.iter_mut() {
            if a.handler != SIG_DFL && a.handler != SIG_IGN {
                a.handler = SIG_DFL;
            }
        }
    }
    cur.sig_pending.store(0, Ordering::Relaxed);
    cur.fs_base.store(0, Ordering::Relaxed);
    cur.gs_base.store(0, Ordering::Relaxed);
    wrmsr(MSR_FS_BASE, 0);
    wrmsr(MSR_KERNEL_GS_BASE, 0);
    cur.clear_child_tid.store(0, Ordering::Relaxed);

    let old = cur.mm.lock().replace(nm.clone());
    write_cr3(nm.pml4_phys);
    drop(old);
    set_comm_cmdline(cur, path, &kargv);
    *tf = newtf;
    0
}

fn build_initial_stack(t: &Task, tf: &Trapframe) {
    let tfp = (t.kstack_top - core::mem::size_of::<Trapframe>() as u64) as *mut Trapframe;
    unsafe {
        core::ptr::write(tfp, *tf);
        let sw = (tfp as *mut u64).sub(7);
        for i in 0..6 {
            *sw.add(i) = 0;
        }
        *sw.add(6) = fork_ret as *const () as u64;
        t.set_ctx_rsp(sw as u64);
    }
}

pub fn kernel_exec_init(path: &str, argv: &[String], envp: &[String]) -> i32 {
    let root = root_inode();
    let inode = match vfs_lookup(&root, path, true) {
        Ok(i) => i,
        Err(e) => {
            crate::kprintln!("[kernel] cannot find init '{}' ({})", path, e);
            return -e;
        }
    };
    let con = match vfs_lookup(&root, "/dev/console", true)
        .or_else(|_| vfs_lookup(&root, "/dev/ttyS0", true))
    {
        Ok(i) => i,
        Err(e) => {
            crate::kprintln!("[kernel] no console device in initramfs");
            return -e;
        }
    };
    let pid = next_pid();
    let t = match Task::alloc(pid, pid, false, 0) {
        Some(t) => t,
        None => return -ENOMEM,
    };
    t.ppid.store(0, Ordering::Relaxed);
    t.pgrp.store(pid, Ordering::Relaxed);
    t.sid.store(pid, Ordering::Relaxed);
    t.set_state(TASK_RUNNABLE);
    t.set_umask(0o022);
    let tty = console_tty();
    {
        let mut st = tty.state.lock();
        st.session = pid;
        st.pgrp = pid;
    }
    t.set_tty(Some(tty));
    let ft = Task::new_fdtable();
    {
        let mut g = ft.lock();
        for fd in 0..3 {
            g.files[fd] = Some(File::new(con.clone(), O_RDWR));
        }
    }
    t.set_fdtab(Some(ft));
    t.set_sigacts(Some(Arc::new(SpinLock::new(new_sigactions()))));
    t.set_cwd(Some(root.clone()));
    let mm = match Mm::create() {
        Some(m) => m,
        None => return -ENOMEM,
    };
    t.set_mm(Some(mm.clone()));
    let tf = match load_exec(&mm, path, &inode, argv, envp) {
        Ok(tf) => tf,
        Err(e) => {
            crate::kprintln!("[kernel] failed to load init '{}': {}", path, e);
            return -e;
        }
    };
    set_comm_cmdline(&t, path, argv);
    build_initial_stack(&t, &tf);
    task_add(t);
    0
}

fn reap_group_zombies(tgid: i32, except_pid: i32) {
    let tasks = task_list();
    for t in tasks.iter() {
        if !t.is_idle
            && t.tgid == tgid
            && t.pid != tgid
            && t.pid != except_pid
            && t.state() == TASK_ZOMBIE
        {
            task_remove(t);
        }
    }
}

pub fn do_fork(tf: &Trapframe, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> i32 {
    let parent = current();
    let parent_mm = match parent.mm_arc() {
        Some(m) => m,
        None => return -EINVAL,
    };
    let is_thread = flags & CLONE_THREAD != 0;
    let shared_mask = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND;
    if is_thread {
        if flags & shared_mask != shared_mask {
            return -EINVAL;
        }
    } else if flags & (shared_mask | CLONE_THREAD) != 0 {
        return -ENOSYS;
    }
    let pid = next_pid();
    let tgid = if is_thread { parent.tgid } else { pid };
    let child = match Task::alloc(pid, tgid, false, 0) {
        Some(c) => c,
        None => return -ENOMEM,
    };
    if is_thread {
        child.set_mm(Some(parent_mm.clone()));
        child.set_fdtab(parent.fdtab_arc());
        child.set_sigacts(parent.sigacts_arc());
        child.set_cwd(parent.cwd_inode());
        child.ppid.store(parent.ppid(), Ordering::Relaxed);
        child.robust_list.store(0, Ordering::Relaxed);
    } else {
        let cmm = match Mm::fork(&parent_mm) {
            Some(m) => m,
            None => return -ENOMEM,
        };
        child.set_mm(Some(cmm));
        let clone_ft = Task::new_fdtable();
        if let Some(pft) = parent.fdtab_arc() {
            let pg = pft.lock();
            let mut cg = clone_ft.lock();
            for i in 0..NR_FD {
                cg.files[i] = pg.files[i].clone();
                cg.fd_flags[i] = pg.fd_flags[i];
            }
        }
        child.set_fdtab(Some(clone_ft));
        let mut acts = new_sigactions();
        if let Some(psa) = parent.sigacts_arc() {
            acts = *psa.lock();
        }
        child.set_sigacts(Some(Arc::new(SpinLock::new(acts))));
        child.set_cwd(parent.cwd_inode());
        child.ppid.store(parent.tgid, Ordering::Relaxed);
        child.robust_list.store(parent.robust_list.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    child.pgrp.store(parent.pgrp(), Ordering::Relaxed);
    child.sid.store(parent.sid(), Ordering::Relaxed);
    child.set_state(TASK_RUNNABLE);
    child.set_umask(parent.umask());
    child.set_tty(parent.get_tty());
    child.fs_base.store(
        if flags & CLONE_SETTLS != 0 {
            tls
        } else {
            parent.fs_base.load(Ordering::Relaxed)
        },
        Ordering::Relaxed,
    );
    child.gs_base.store(parent.gs_base.load(Ordering::Relaxed), Ordering::Relaxed);
    child.sig_blocked.store(parent.sig_blocked.load(Ordering::Relaxed), Ordering::Relaxed);
    child.sig_pending.store(0, Ordering::Relaxed);
    child.sig_saved_mask.store(0, Ordering::Relaxed);
    child.sig_saved_valid.store(false, Ordering::Relaxed);
    child.sig_fault_addr.store(0, Ordering::Relaxed);
    child.sig_fault_code.store(0, Ordering::Relaxed);
    child.clear_child_tid.store(
        if flags & CLONE_CHILD_CLEARTID != 0 { ctid } else { 0 },
        Ordering::Relaxed,
    );
    *child.exe_path.lock() = parent.exe_path.lock().clone();
    *child.cmdline.lock() = parent.cmdline.lock().clone();
    child.set_comm(&parent.comm_string());
    unsafe {
        fpu_save(child.fpu_ptr());
    }

    if flags & CLONE_PARENT_SETTID != 0 {
        let pid_bytes = (child.pid as u32).to_ne_bytes();
        let _ = copy_to_user(ptid, &pid_bytes);
    }
    if flags & CLONE_CHILD_SETTID != 0 && ctid != 0 {
        let pid_bytes = (child.pid as u32).to_ne_bytes();
        if let Some(cmm) = child.mm_arc() {
            let _ = cmm.write_mm(ctid, &pid_bytes);
        }
    }

    let ctf = (child.kstack_top - core::mem::size_of::<Trapframe>() as u64) as *mut Trapframe;
    unsafe {
        core::ptr::write(ctf, *tf);
        (*ctf).rax = 0;
        if stack != 0 {
            (*ctf).rsp = stack;
        }
        (*ctf).cs = 0x23;
        (*ctf).ss = 0x1B;
        let sw = (ctf as *mut u64).sub(7);
        for i in 0..6 {
            *sw.add(i) = 0;
        }
        *sw.add(6) = fork_ret as *const () as u64;
        child.set_ctx_rsp(sw as u64);
    }

    if is_thread {
        reap_group_zombies(parent.tgid, 0);
    }
    let child_pid = child.pid;
    task_add(child);
    child_pid
}

pub fn do_clone3(tf: &Trapframe, uargs: u64, size: u64) -> i32 {
    if size < 64 {
        return -EINVAL;
    }
    let mut raw = [0u8; 88];
    let n = size.min(88) as usize;
    if copy_from_user(uargs, &mut raw[..n]).is_err() {
        return -EFAULT;
    }
    let f = |i: usize| u64::from_ne_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
    let flags = f(0);
    let child_tid = f(2);
    let parent_tid = f(3);
    let stack = f(5);
    let stack_size = f(6);
    let tls = f(7);
    if stack_size != 0 && stack == 0 {
        return -EINVAL;
    }
    let mut child_stack = 0u64;
    if stack != 0 {
        if stack.checked_add(stack_size).is_none() {
            return -EINVAL;
        }
        child_stack = stack + stack_size;
    }
    do_fork(tf, flags, child_stack, parent_tid, child_tid, tls)
}

fn release_task_refs(t: &Task) {
    t.set_fdtab(None);
    t.set_sigacts(None);
    t.set_cwd(None);
    let oldmm = t.mm.lock().take();
    if let Some(mm) = oldmm {
        if Arc::strong_count(&mm) <= 1 {
            write_cr3(kernel_pml4_phys());
        }
        drop(mm);
    }
}

fn thread_exit_tail(t: &Task) -> ! {
    clear_child_tid(t);
    release_task_refs(t);
    t.set_state(TASK_ZOMBIE);
    reap_group_zombies(t.tgid, t.pid);
    schedule();
    panic!("do_exit returned (pid {})", t.pid);
}

fn group_exit_tail(t: &Task) -> ! {
    clear_child_tid(t);
    {
        let others = task_list();
        for u in others.iter() {
            if !Arc::ptr_eq(u, &task_find(t.pid).unwrap_or_else(|| u.clone())) {
                // handled below by pointer comparison; avoid helper allocation
            }
        }
        let tptr = t as *const Task;
        for u in others.iter() {
            if (Arc::as_ptr(u) as *const Task) != tptr && u.tgid == t.tgid {
                task_remove(u);
                release_task_refs(u);
            }
        }
    }
    release_task_refs(t);
    if t.pid != 1 {
        let tasks = task_list();
        for c in tasks.iter() {
            if c.ppid() == t.tgid {
                c.ppid.store(1, Ordering::Relaxed);
            }
        }
    }
    t.set_state(TASK_ZOMBIE);
    {
        let ppid = t.ppid();
        if let Some(parent) = task_find(ppid) {
            if parent.pid != t.pid {
                send_signal(&parent, SIGCHLD);
                crate::proc::wakeup(Arc::as_ptr(&parent) as *const Task as u64);
            }
        }
    }
    if t.pid == 1 {
        crate::kprintln!("\n[kernel] init exited (status {}); powering off", t.exit_code.load(Ordering::Relaxed));
        crate::drivers::power_off();
    }
    schedule();
    panic!("do_exit returned (pid {})", t.pid);
}

pub fn do_exit(status: i32) -> ! {
    crate::arch::cli();
    let t = current();
    t.exit_code.store(status & 0xffff, Ordering::Relaxed);
    if t.pid != t.tgid {
        thread_exit_tail(t);
    }
    group_exit_tail(t)
}

pub fn do_exit_group(status: i32) -> ! {
    crate::arch::cli();
    let t = current();
    if t.pid != t.tgid {
        t.exit_code.store(status & 0xffff, Ordering::Relaxed);
        {
            if let Some(leader) = task_find(t.tgid) {
                let tptr = t as *const Task;
                if (Arc::as_ptr(&leader) as *const Task) != tptr {
                    send_signal(&leader, SIGKILL);
                }
            }
        }
        thread_exit_tail(t);
    }
    t.exit_code.store(status & 0xffff, Ordering::Relaxed);
    group_exit_tail(t)
}
