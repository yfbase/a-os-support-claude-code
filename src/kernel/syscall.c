#include "sched.h"
#include "mm.h"
#include "fs.h"
#include "signal.h"
#include "tty.h"
#include "cpu.h"
#include "x86.h"
#include "time.h"
#include "drivers.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "syscall.h"
#include "printk.h"

static u8 io_buf[4096];
struct rlimit_k { u64 cur, max; };
static int poll_chan;
static int sigwait_chan;
static int pause_chan;

/* ======================= helpers ======================= */
static struct file *fd_get(int fd)
{
    if (fd < 0 || fd >= NR_FD) return NULL;
    return current->fdtab->files[fd];
}

static int fd_install(struct file *f, int cloexec)
{
    for (int i = 0; i < NR_FD; i++) {
        if (!current->fdtab->files[i]) {
            current->fdtab->files[i] = f;
            current->fdtab->fd_flags[i] = cloexec ? FD_CLOEXEC : 0;
            return i;
        }
    }
    return -EMFILE;
}

static int fd_install_at(struct file *f, int fd, int cloexec)
{
    if (fd < 0 || fd >= NR_FD) return -EBADF;
    if (current->fdtab->files[fd]) file_deref(current->fdtab->files[fd]);
    current->fdtab->files[fd] = f;
    current->fdtab->fd_flags[fd] = cloexec ? FD_CLOEXEC : 0;
    return fd;
}

static struct inode *start_inode(int dirfd, int *err)
{
    if (dirfd == AT_FDCWD) return current->cwd;
    struct file *f = fd_get(dirfd);
    if (!f) { *err = -EBADF; return NULL; }
    if (!S_ISDIR(f->inode->mode)) { *err = -ENOTDIR; return NULL; }
    return f->inode;
}

static int copy_path(u64 uptr, char *buf)
{
    if (!uptr) return -EFAULT;
    int r = copy_str_from_user(buf, (const char *)uptr, PATH_MAX);
    return r < 0 ? r : 0;
}

static int k_mm_write(struct mm *mm, u64 va, const void *src, size_t n)
{
    if (va >= USER_TOP) return -EFAULT;
    const u8 *s = src;
    while (n > 0) {
        if (mm_ensure_page(mm, va, 1) < 0) return -EFAULT;
        u64 pa = mm_translate(mm, va, NULL);
        if (!pa) return -EFAULT;
        size_t chunk = MIN(n, (size_t)(PAGE_SIZE - (va & (PAGE_SIZE - 1))));
        memcpy(phys_to_virt(pa), s, chunk);
        va += chunk; s += chunk; n -= chunk;
    }
    return 0;
}

/* ======================= I/O ======================= */
static s64 do_read_one(struct file *f, u64 ubuf, size_t count)
{
    if (count == 0) return 0;
    if (count > 0x7ffff000UL) count = 0x7ffff000UL;
    size_t n = MIN(count, sizeof(io_buf));
    s64 r = vfs_file_read(f, io_buf, n);
    if (r < 0) return r;
    if (r > 0 && copy_to_user((void *)ubuf, io_buf, (size_t)r) < 0) return -EFAULT;
    return r;
}

static s64 do_write_one(struct file *f, u64 ubuf, size_t count)
{
    if (count > 0x7ffff000UL) count = 0x7ffff000UL;
    size_t done = 0;
    while (done < count) {
        size_t chunk = MIN(count - done, sizeof(io_buf));
        if (copy_from_user(io_buf, (const void *)(ubuf + done), chunk) < 0)
            return done ? (s64)done : -EFAULT;
        s64 r = vfs_file_write(f, io_buf, chunk);
        if (r < 0) return done ? (s64)done : r;
        done += (size_t)r;
        if ((size_t)r < chunk) break;
    }
    return (s64)done;
}

/* ======================= stat ======================= */
static int fill_statx(const struct kstat *st, u8 *buf)
{
    memset(buf, 0, 256);
    u32 mask = 0x7ff, blksize = 4096;
    u64 zero = 0;
    memcpy(buf + 0, &mask, 4);
    memcpy(buf + 4, &blksize, 4);
    memcpy(buf + 8, &zero, 8);
    u32 nlink = (u32)st->st_nlink, uid = st->st_uid, gid = st->st_gid;
    u16 mode = (u16)st->st_mode;
    memcpy(buf + 16, &nlink, 4);
    memcpy(buf + 20, &uid, 4);
    memcpy(buf + 24, &gid, 4);
    memcpy(buf + 28, &mode, 2);
    u64 ino = st->st_ino, size = (u64)st->st_size, blocks = (u64)st->st_blocks;
    memcpy(buf + 32, &ino, 8);
    memcpy(buf + 40, &size, 8);
    memcpy(buf + 48, &blocks, 8);
    memcpy(buf + 56, &zero, 8);
    struct { s64 sec; u32 nsec; s32 res; } ts;
    ts.sec = (s64)st->st_atime; ts.nsec = (u32)st->st_atime_nsec; ts.res = 0; memcpy(buf + 64, &ts, 16);
    ts.sec = 0; ts.nsec = 0; memcpy(buf + 80, &ts, 16);
    ts.sec = (s64)st->st_ctime; ts.nsec = (u32)st->st_ctime_nsec; memcpy(buf + 96, &ts, 16);
    ts.sec = (s64)st->st_mtime; ts.nsec = (u32)st->st_mtime_nsec; memcpy(buf + 112, &ts, 16);
    u32 rdev_major = DEV_MAJOR((u32)st->st_rdev), rdev_minor = DEV_MINOR((u32)st->st_rdev);
    u32 dev_major = 0, dev_minor = 1;
    memcpy(buf + 128, &rdev_major, 4);
    memcpy(buf + 132, &rdev_minor, 4);
    memcpy(buf + 136, &dev_major, 4);
    memcpy(buf + 140, &dev_minor, 4);
    return 0;
}

static s64 do_fstat_fd(int fd, u64 ubuf)
{
    struct file *f = fd_get(fd);
    if (!f) return -EBADF;
    struct kstat st;
    vfs_stat(f->inode, &st);
    if (S_ISFIFO(f->inode->mode) && f->inode->fifo_pipe)
        st.st_size = pipe_readable_count(f->inode->fifo_pipe);
    return copy_to_user((void *)ubuf, &st, sizeof(st));
}

static s64 do_stat_at(int dirfd, const char *path, u64 ubuf, int flags, s64 *out_ino)
{
    int err = 0;
    struct inode *start = start_inode(dirfd, &err);
    if (!start) return err;
    struct inode *ino;
    if ((flags & AT_EMPTY_PATH) && path[0] == 0 && dirfd != AT_FDCWD) {
        ino = start; inode_ref(ino);
    } else {
        ino = vfs_lookup(start, path, !(flags & AT_SYMLINK_NOFOLLOW), &err);
        if (!ino) return err;
    }
    struct kstat st;
    vfs_stat(ino, &st);
    if (out_ino) *out_ino = (s64)ino->ino;
    inode_deref(ino);
    if (ubuf && copy_to_user((void *)ubuf, &st, sizeof(st)) < 0) return -EFAULT;
    return 0;
}

/* ======================= poll / select ======================= */
struct kpollfd { int fd; short events; short revents; };

int file_poll_events(struct file *f, short events)
{
    struct inode *ino = f->inode;
    if (!ino) return 0;
    u32 type = ino->mode & S_IFMT;
    int ev = 0;
    if (type == S_IFIFO) {
        struct pipe *p = ino->fifo_pipe;
        if (!p) return POLLERR;
        int acc = f->flags & O_ACCMODE;
        if (acc == O_WRONLY) ev = pipe_poll(p, 1);
        else if (acc == O_RDONLY) ev = pipe_poll(p, 0);
        else ev = pipe_poll(p, 0) | pipe_poll(p, 1);
    } else if (type == S_IFCHR) {
        struct tty *t = NULL;
        if (ino->rdev == DEVT_TTY || ino->rdev == DEVT_CONSOLE || ino->rdev == DEVT_TTYS0)
            t = (ino->rdev == DEVT_TTY) ? (current ? current->tty : NULL) : &console_tty;
        if (t) ev = tty_poll(t);
        else if (ino->rdev == DEVT_EVENTFD) ev = eventfd_poll(ino);
        else if (ino->rdev == DEVT_EPOLL) ev = 0;
        else ev = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;
    } else if (type == S_IFSOCK) {
        ev = socket_poll(ino);
    } else {
        ev = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;
    }
    return ev & (events | POLLERR | POLLHUP | POLLNVAL);
}

static int do_poll(struct kpollfd *fds, int nfds, int timeout_ms)
{
    u64 deadline = 0;
    if (timeout_ms > 0) deadline = jiffies + ((u64)timeout_ms * HZ + 999) / 1000;
    for (;;) {
        net_poll();
        int ready = 0;
        for (int i = 0; i < nfds; i++) {
            fds[i].revents = 0;
            if (fds[i].fd < 0) continue;
            struct file *f = fd_get(fds[i].fd);
            if (!f) { fds[i].revents = POLLNVAL; ready++; continue; }
            short ev = (short)file_poll_events(f, fds[i].events);
            fds[i].revents = ev;
            if (ev) ready++;
        }
        if (ready || timeout_ms == 0) return ready;
        if (deadline && jiffies >= deadline) return 0;
        if (signal_pending(current)) return -EINTR;
        u64 wake = jiffies + 1;
        if (deadline && deadline < wake) wake = deadline;
        int r = sleep_on(&poll_chan, wake, 1);
        if (r < 0) return -EINTR;
    }
}

static s64 sys_poll(u64 ufds, u64 nfds_u, int timeout_ms)
{
    if (nfds_u > 4096) return -EINVAL;
    int nfds = (int)nfds_u;
    if (nfds == 0) {
        if (timeout_ms > 0) sleep_on(&poll_chan, jiffies + (u64)timeout_ms * HZ / 1000 + 1, 1);
        return 0;
    }
    struct kpollfd *kfds = kzalloc((size_t)nfds * sizeof(*kfds));
    if (!kfds) return -ENOMEM;
    if (copy_from_user(kfds, (const void *)ufds, (size_t)nfds * sizeof(*kfds)) < 0) {
        kfree(kfds); return -EFAULT;
    }
    int r = do_poll(kfds, nfds, timeout_ms);
    if (r >= 0) {
        if (copy_to_user((void *)ufds, kfds, (size_t)nfds * sizeof(*kfds)) < 0) r = -EFAULT;
    }
    kfree(kfds);
    return r;
}

static s64 sys_ppoll(u64 ufds, u64 nfds_u, u64 uts)
{
    int timeout = -1;
    if (uts) {
        struct timespec ts;
        if (copy_from_user(&ts, (const void *)uts, sizeof(ts)) < 0) return -EFAULT;
        if (ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000L) return -EINVAL;
        s64 ms = ts.tv_sec * 1000 + (ts.tv_nsec + 999999) / 1000000;
        timeout = ms > 0x7fffffff ? 0x7fffffff : (int)ms;
    }
    return sys_poll(ufds, nfds_u, timeout);
}

static int fdset_isset(const u8 *set, int fd)
{
    if (!set) return 0;
    u8 b = 0;
    if (copy_from_user(&b, set + fd / 8, 1) < 0) return 0;
    return (b >> (fd % 8)) & 1;
}

static void fdset_put(u8 *set, int fd, int val)
{
    if (!set) return;
    u8 b = 0;
    copy_from_user(&b, set + fd / 8, 1);
    if (val) b |= (u8)(1u << (fd % 8)); else b &= (u8)~(1u << (fd % 8));
    copy_to_user(set + fd / 8, &b, 1);
}

static s64 do_select(int nfds, u64 ur, u64 uw, u64 ue, int timeout_ms)
{
    if (nfds < 0 || nfds > 1024) return -EINVAL;
    if (nfds == 0) {
        if (timeout_ms > 0) sleep_on(&poll_chan, jiffies + (u64)timeout_ms * HZ / 1000 + 1, 1);
        return 0;
    }
    struct kpollfd *kfds = kzalloc((size_t)nfds * sizeof(*kfds));
    if (!kfds) return -ENOMEM;
    int n = 0;
    for (int fd = 0; fd < nfds; fd++) {
        int r = fdset_isset((const u8 *)ur, fd), w = fdset_isset((const u8 *)uw, fd),
            e = fdset_isset((const u8 *)ue, fd);
        if (!r && !w && !e) continue;
        kfds[n].fd = fd;
        kfds[n].events = (short)((r ? POLLIN : 0) | (w ? POLLOUT : 0) | (e ? POLLPRI : 0));
        kfds[n].revents = 0;
        n++;
    }
    int ret = do_poll(kfds, n, timeout_ms);
    int count = 0;
    if (ret >= 0) {
        for (int i = 0; i < n; i++) {
            int r = fdset_isset((const u8 *)ur, kfds[i].fd), w = fdset_isset((const u8 *)uw, kfds[i].fd),
                e = fdset_isset((const u8 *)ue, kfds[i].fd);
            short rev = kfds[i].revents;
            int rr = (rev & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) != 0;
            int ww = (rev & (POLLOUT | POLLERR | POLLHUP | POLLNVAL)) != 0;
            int ee = (rev & (POLLPRI | POLLERR | POLLNVAL)) != 0;
            if (r) fdset_put((u8 *)ur, kfds[i].fd, rr);
            if (w) fdset_put((u8 *)uw, kfds[i].fd, ww);
            if (e) fdset_put((u8 *)ue, kfds[i].fd, ee);
            if ((r && rr) || (w && ww) || (e && ee)) count++;
        }
        ret = count;
    }
    kfree(kfds);
    return ret;
}

/* ======================= futex ======================= */
static void futex_wake_addr(struct mm *mm, u64 uaddr, int n)
{
    struct task *t = idle_task.next;
    int woken = 0;
    while (t && t != &idle_task && woken < n) {
        if (t->state == TASK_SLEEPING && t->futex_addr == uaddr && t->mm == mm) {
            t->futex_addr = 0;
            t->wake_tick = 0;
            t->state = TASK_RUNNABLE;
            need_resched = 1;
            woken++;
        }
        t = t->next;
    }
}

static s64 sys_futex(u64 uaddr, int op, u32 val, u64 utime, u64 uaddr2, u32 val3)
{
    int cmd = op & 0x7f;
    int priv = (op & 128) != 0;
    int clockrt = (op & 256) != 0;
    (void)priv; (void)val3; (void)uaddr2;
    if (cmd == 0 || cmd == 9) { /* FUTEX_WAIT / WAIT_BITSET */
        if (uaddr & 3) return -EINVAL;
        u32 cur = 0;
        if (copy_from_user(&cur, (const void *)uaddr, 4) < 0) return -EFAULT;
        if (cur != val) return -EAGAIN;
        u64 deadline = 0;
        if (utime) {
            struct timespec ts;
            if (copy_from_user(&ts, (const void *)utime, sizeof(ts)) < 0) return -EFAULT;
            if (ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000L) return -EINVAL;
            u64 ns = (u64)ts.tv_sec * 1000000000UL + (u64)ts.tv_nsec;
            if (cmd == 0) {
                deadline = jiffies + (ns * HZ + 999999999UL) / 1000000000UL;
            } else {
                u64 now = time_ns_since_boot() + (clockrt ? boot_epoch * 1000000000UL : 0);
                if (ns <= now) return -ETIMEDOUT;
                deadline = jiffies + ((ns - now) * HZ + 999999999UL) / 1000000000UL;
            }
        }
        for (;;) {
            u64 flags = irq_save();
            if (signal_pending(current)) { irq_restore(flags); return -EINTR; }
            if (copy_from_user(&cur, (const void *)uaddr, 4) == 0 && cur != val) {
                irq_restore(flags); return -EAGAIN;
            }
            current->futex_addr = uaddr;
            current->wait_chan = NULL;
            current->wake_tick = deadline;
            current->sleep_intr = 1;
            current->state = TASK_SLEEPING;
            schedule();
            current->futex_addr = 0;
            current->wake_tick = 0;
            irq_restore(flags);
            if (signal_pending(current)) return -EINTR;
            if (deadline && jiffies >= deadline) return -ETIMEDOUT;
            return 0;
        }
    }
    if (cmd == 1 || cmd == 10) { /* FUTEX_WAKE */
        if (uaddr & 3) return -EINVAL;
        u64 flags = irq_save();
        int before = 0;
        struct task *t = idle_task.next;
        int count = 0;
        while (t && t != &idle_task) {
            if (t->state == TASK_SLEEPING && t->futex_addr == uaddr && t->mm == current->mm) count++;
            t = t->next;
        }
        int n = (int)MIN((u64)val, (u64)count);
        futex_wake_addr(current->mm, uaddr, n);
        irq_restore(flags);
        return before + n;
    }
    return -ENOSYS;
}

/* ======================= wait4 ======================= */
static s64 sys_wait4(int pid, u64 wstatus_u, int options, u64 rusage_u)
{
    for (;;) {
        struct task *c = idle_task.next;
        struct task *found = NULL;
        int have_child = 0;
        int status = 0;
        while (c && c != &idle_task) {
            if (c->pid != c->tgid) { c = c->next; continue; }
            if (c->ppid != current->tgid) { c = c->next; continue; }
            if (pid > 0 && c->pid != pid) { c = c->next; continue; }
            if (pid == 0 && c->pgrp != current->pgrp) { c = c->next; continue; }
            if (pid < -1 && c->pgrp != -pid) { c = c->next; continue; }
            have_child = 1;
            if (c->state == TASK_ZOMBIE) {
                found = c; status = c->exit_code; break;
            }
            if (c->continued_flag && (options & 8)) {
                c->continued_flag = 0; found = c; status = 0xffff; break;
            }
            if (c->state == TASK_STOPPED && !c->stop_reported && (options & 2)) {
                c->stop_reported = 1;
                found = c; status = ((c->stop_sig & 0xff) << 8) | 0x7f; break;
            }
            c = c->next;
        }
        if (found) {
            int rpid = found->pid;
            if (found->state == TASK_ZOMBIE) {
                task_list_remove(found);
                task_free(found);
            }
            if (wstatus_u && copy_to_user((void *)wstatus_u, &status, sizeof(int)) < 0) return -EFAULT;
            if (rusage_u) {
                u8 zeros[144];
                memset(zeros, 0, sizeof(zeros));
                if (copy_to_user((void *)rusage_u, zeros, sizeof(zeros)) < 0) return -EFAULT;
            }
            return rpid;
        }
        if (!have_child) return -ECHILD;
        if (options & 1) return 0; /* WNOHANG */
        int r = sleep_on(current, 0, 1);
        if (r < 0) return -EINTR;
    }
}

/* ======================= time ======================= */
static s64 do_nanosleep_common(u64 ureq, u64 urem, u64 deadline, u64 total_ticks)
{
    (void)ureq; (void)total_ticks;
    for (;;) {
        int r = sleep_on(&sigwait_chan, deadline, 1);
        if (r < 0) {
            int stopsig = take_stop_signal(current);
            if (stopsig) {
                stop_current_signal(stopsig);
                if (jiffies >= deadline) return 0;
                continue;
            }
            if (urem) {
                u64 remain = deadline > jiffies ? deadline - jiffies : 0;
                struct timespec rem = { (s64)(remain / HZ), (s64)((remain % HZ) * (1000000000UL / HZ)) };
                copy_to_user((void *)urem, &rem, sizeof(rem));
            }
            return -EINTR;
        }
        if (jiffies >= deadline) return 0;
    }
}

static s64 sys_clock_gettime(int clk, u64 uts)
{
    struct timespec ts;
    if (clk == CLOCK_REALTIME || clk == CLOCK_REALTIME_COARSE) clock_realtime(&ts);
    else if (clk == CLOCK_MONOTONIC || clk == CLOCK_MONOTONIC_RAW || clk == CLOCK_MONOTONIC_COARSE ||
             clk == CLOCK_BOOTTIME || clk == CLOCK_PROCESS_CPUTIME_ID || clk == CLOCK_THREAD_CPUTIME_ID)
        clock_monotonic(&ts);
    else return -EINVAL;
    return copy_to_user((void *)uts, &ts, sizeof(ts));
}

/* ======================= signals ======================= */
static s64 sys_rt_sigaction(int sig, u64 uact, u64 uold, u64 sigsetsize)
{
    if (sig < 1 || sig > NSIG || sigsetsize != 8) return -EINVAL;
    struct ksigaction *k = &current->sigacts->actions[sig - 1];
    if (uold) {
        struct ksigaction old = *k;
        if (copy_to_user((void *)uold, &old, sizeof(old)) < 0) return -EFAULT;
    }
    if (uact) {
        struct ksigaction nw;
        if (copy_from_user(&nw, (const void *)uact, sizeof(nw)) < 0) return -EFAULT;
        if (sig == SIGKILL || sig == SIGSTOP) {
            if (nw.handler != SIG_DFL && nw.handler != SIG_IGN) return -EINVAL;
        } else {
            nw.mask &= ~((1UL << (SIGKILL - 1)) | (1UL << (SIGSTOP - 1)));
            *k = nw;
        }
    }
    return 0;
}

static s64 sys_rt_sigprocmask(int how, u64 uset, u64 uold, u64 sigsetsize)
{
    if (sigsetsize != 8) return -EINVAL;
    u64 old = current->sig_blocked;
    if (uold && copy_to_user((void *)uold, &old, sizeof(old)) < 0) return -EFAULT;
    if (uset) {
        u64 set = 0;
        if (copy_from_user(&set, (const void *)uset, sizeof(set)) < 0) return -EFAULT;
        if (how == SIG_BLOCK) current->sig_blocked |= set;
        else if (how == SIG_UNBLOCK) current->sig_blocked &= ~set;
        else if (how == SIG_SETMASK) current->sig_blocked = set;
        else return -EINVAL;
        current->sig_blocked &= ~((1UL << (SIGKILL - 1)) | (1UL << (SIGSTOP - 1)));
    }
    return 0;
}

static s64 sys_kill(int pid, int sig)
{
    if (sig < 0 || sig > NSIG) return -EINVAL;
    if (pid > 0) {
        struct task *t = task_find(pid);
        if (!t) return -ESRCH;
        if (sig) send_signal(t, sig);
        return 0;
    }
    int pgrp = pid == 0 ? current->pgrp : -pid;
    if (sig == 0) return 0;
    int r = send_signal_pgrp(pgrp, sig);
    return r;
}

static s64 sys_sigsuspend(u64 uset)
{
    u64 set = 0, old = current->sig_blocked;
    if (copy_from_user(&set, (const void *)uset, sizeof(set)) < 0) return -EFAULT;
    u64 tmp = set & ~((1UL << (SIGKILL - 1)) | (1UL << (SIGSTOP - 1)));
    for (;;) {
        current->sig_blocked = tmp;
        int r = sleep_on(&sigwait_chan, 0, 1);
        if (r < 0) break;
    }
    /* Keep the temporary mask active so deliver_signals sees the signal;
       handler's sigframe is built with the original mask. */
    current->sig_saved_mask = old;
    current->sig_saved_valid = 1;
    return -EINTR;
}

/* ======================= process ======================= */
static s64 sys_brk(u64 addr)
{
    struct mm *mm = current->mm;
    u64 cur = mm->brk_end;
    if (addr == 0 || addr < mm->brk_start) return (s64)cur;
    u64 oldend = ALIGN_UP(cur, PAGE_SIZE);
    u64 newend = ALIGN_UP(addr, PAGE_SIZE);
    if (newend < oldend) {
        mm_unmap_range(mm, newend, oldend);
    } else if (newend > oldend) {
        if (newend > USER_BRK_LIMIT) return (s64)cur;
        for (struct vma *v = mm->vmas; v; v = v->next)
            if (v->start < newend && v->end > oldend) return (s64)cur;
        if (mm_add_vma(mm, oldend, newend, PROT_READ | PROT_WRITE, 1, NULL, 0) < 0)
            return (s64)cur;
    }
    mm->brk_end = addr;
    return (s64)addr;
}

static s64 sys_mmap(u64 addr, u64 len, u64 prot, u64 flags, s64 fd, u64 pgoff)
{
    if (len == 0 || len > USER_TOP) return -EINVAL;
    len = ALIGN_UP(len, PAGE_SIZE);
    if (len == 0) return -ENOMEM;
    u32 p = (u32)(prot & (PROT_READ | PROT_WRITE | PROT_EXEC));
    int is_anon = (flags & MAP_ANONYMOUS) != 0 || fd < 0;
    struct inode *file_ino = NULL;
    if (!is_anon) {
        struct file *f = fd_get((int)fd);
        if (!f) return -EBADF;
        if (!S_ISREG(f->inode->mode)) return -ENODEV;
        file_ino = f->inode;
    }
    if (pgoff & (PAGE_SIZE - 1)) return -EINVAL;
    struct mm *mm = current->mm;
    u64 start = 0;
    int fixed = (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE)) != 0;

    if (fixed) {
        if (addr & (PAGE_SIZE - 1)) return -EINVAL;
        start = addr;
    } else if (addr) {
        u64 hint = ALIGN_DOWN(addr, PAGE_SIZE);
        if (hint >= 0x200000 && hint <= USER_TOP - len) {
            int overlap = 0;
            for (struct vma *v = mm->vmas; v; v = v->next)
                if (v->start < hint + len && v->end > hint) { overlap = 1; break; }
            if (!overlap) start = hint;
        }
    }
    if (!start) start = mm_find_free_area(mm, len);
    if (!start) return -ENOMEM;
    if (start < 0x200000 || start > USER_TOP - len) return -EINVAL;

    if (fixed) {
        if (flags & MAP_FIXED_NOREPLACE) {
            for (struct vma *v = mm->vmas; v; v = v->next)
                if (v->start < start + len && v->end > start) return -EEXIST;
        }
        mm_unmap_range(mm, start, start + len);
    } else {
        for (struct vma *v = mm->vmas; v; v = v->next)
            if (v->start < start + len && v->end > start) return -ENOMEM;
    }
    if (mm_add_vma(mm, start, start + len, p, is_anon, file_ino, pgoff / PAGE_SIZE) < 0)
        return -ENOMEM;
    return (s64)start;
}

static s64 sys_mremap(u64 old_addr, u64 old_size, u64 new_size, u64 flags, u64 new_addr)
{
    if (old_addr & (PAGE_SIZE - 1)) return -EINVAL;
    if (new_size == 0) return -EINVAL;
    old_size = ALIGN_UP(old_size, PAGE_SIZE);
    new_size = ALIGN_UP(new_size, PAGE_SIZE);
    struct mm *mm = current->mm;
    struct vma *v = mm_find_vma(mm, old_addr);
    if (!v) return -EFAULT;
    if (new_size <= old_size) {
        if (new_size < old_size) mm_unmap_range(mm, old_addr + new_size, old_addr + old_size);
        return (s64)old_addr;
    }
    int can_extend = (v->start == old_addr && v->end == old_addr + old_size);
    if (can_extend) {
        if (old_addr > USER_TOP - new_size) can_extend = 0;
        for (struct vma *w = mm->vmas; w && can_extend; w = w->next)
            if (w != v && w->start < old_addr + new_size && w->end > old_addr + old_size) can_extend = 0;
    }
    if (can_extend) { v->end = old_addr + new_size; return (s64)old_addr; }
    if (!(flags & MREMAP_MAYMOVE)) return -ENOMEM;
    u64 dest;
    if (flags & MREMAP_FIXED) {
        if (new_addr & (PAGE_SIZE - 1)) return -EINVAL;
        dest = new_addr;
    } else {
        dest = mm_find_free_area(mm, new_size);
        if (!dest) return -ENOMEM;
    }
    if (dest < 0x200000 || dest > USER_TOP - new_size) return -EINVAL;
    if (flags & MREMAP_FIXED) mm_unmap_range(mm, dest, dest + new_size);
    else {
        for (struct vma *w = mm->vmas; w; w = w->next)
            if (w->start < dest + new_size && w->end > dest) return -ENOMEM;
    }
    u64 new_pgoff = v->pgoff + (old_addr - v->start) / PAGE_SIZE;
    if (mm_add_vma(mm, dest, dest + new_size, v->prot, v->is_anon, v->inode, new_pgoff) < 0)
        return -ENOMEM;
    u64 copy_len = MIN(old_size, new_size);
    for (u64 off = 0; off < copy_len; off += PAGE_SIZE) {
        u64 fl = 0;
        u64 pa = pt_lookup(mm->pml4_phys, old_addr + off, &fl);
        if (pa && (fl & PTE_P) && (fl & PTE_U) && !(fl & PTE_PS)) {
            if (k_mm_write(mm, dest + off, phys_to_virt(pa), PAGE_SIZE) < 0)
                return -EFAULT;
        }
    }
    mm_unmap_range(mm, old_addr, old_addr + old_size);
    return (s64)dest;
}

static int mm_range_mapped(struct mm *mm, u64 addr, u64 len)
{
    if (len == 0) return 1;
    if (addr & (PAGE_SIZE - 1)) return 0;
    u64 end = addr + len;
    if (end < addr || end > USER_TOP) return 0;
    u64 cur = addr;
    while (cur < end) {
        struct vma *v = mm_find_vma(mm, cur);
        if (!v || v->start > cur || v->end <= cur) return 0;
        cur = v->end;
    }
    return 1;
}

static s64 sys_madvise(u64 addr, u64 len, u64 advice)
{
    if (addr & (PAGE_SIZE - 1)) return -EINVAL;
    if (advice > 23 || advice == 5 || advice == 6 || advice == 7) return -EINVAL;
    if (len == 0) return 0;
    if (!mm_range_mapped(current->mm, addr, len)) return -ENOMEM;
    if (advice == 4 || advice == 8) { /* MADV_DONTNEED / MADV_FREE */
        u64 end = addr + len;
        if (end < addr) end = USER_TOP;
        pt_unmap_range(current->mm->pml4_phys, addr, end);
        write_cr3(current->mm->pml4_phys);
    }
    return 0;
}

static s64 sys_msync(u64 addr, u64 len, u64 flags)
{
    if (flags & ~7u) return -EINVAL;
    if ((flags & 4) && (flags & 1)) return -EINVAL;
    if (!(flags & 5)) return -EINVAL;
    if (addr & (PAGE_SIZE - 1)) return -EINVAL;
    if (len == 0) return 0;
    if (!mm_range_mapped(current->mm, addr, len)) return -ENOMEM;
    return 0;
}

static s64 sys_mincore(u64 addr, u64 len, u64 vec)
{
    if (addr & (PAGE_SIZE - 1)) return -EINVAL;
    if (len == 0) return 0;
    if (!vec) return -EFAULT;
    if (!mm_range_mapped(current->mm, addr, len)) return -ENOMEM;
    u64 pages = (len + PAGE_SIZE - 1) / PAGE_SIZE;
    if (pages > (1UL << 20)) return -EINVAL;
    for (u64 i = 0; i < pages; i++) {
        u8 present = pt_lookup(current->mm->pml4_phys, addr + i * PAGE_SIZE, NULL) ? 1 : 0;
        if (copy_to_user((void *)(vec + i), &present, 1) < 0) return -EFAULT;
    }
    return 0;
}

/* ======================= fs syscalls ======================= */
static s64 do_openat(int dirfd, const char *path, int flags, u32 mode)
{
    int err = 0;
    struct inode *start = start_inode(dirfd, &err);
    if (!start) return err;
    struct file *f = NULL;
    int r = vfs_openat(start, path, flags, mode, &f);
    if (r < 0) return r;
    int fd = fd_install(f, (flags & O_CLOEXEC) != 0);
    if (fd < 0) { file_deref(f); return fd; }
    return fd;
}

static s64 do_pipe2(u64 ufds, int flags)
{
    struct file *rf = NULL, *wf = NULL;
    int r = pipe_create(&rf, &wf);
    if (r < 0) return r;
    rf->flags |= (flags & O_NONBLOCK);
    wf->flags |= (flags & O_NONBLOCK);
    int rfd = fd_install(rf, (flags & O_CLOEXEC) != 0);
    if (rfd < 0) { file_deref(rf); file_deref(wf); return rfd; }
    int wfd = fd_install(wf, (flags & O_CLOEXEC) != 0);
    if (wfd < 0) {
        file_deref(wf);
        file_deref(rf);
        current->fdtab->files[rfd] = NULL;
        return wfd;
    }
    int fds[2] = { rfd, wfd };
    if (copy_to_user((void *)ufds, fds, sizeof(fds)) < 0) {
        file_deref(current->fdtab->files[rfd]); current->fdtab->files[rfd] = NULL;
        file_deref(current->fdtab->files[wfd]); current->fdtab->files[wfd] = NULL;
        return -EFAULT;
    }
    return 0;
}

static s64 do_readlinkat(int dirfd, const char *path, u64 ubuf, u64 usize)
{
    if (usize == 0) return -EINVAL;
    int err = 0;
    struct inode *start = start_inode(dirfd, &err);
    if (!start) return err;
    struct inode *ino = vfs_lookup(start, path, 0, &err);
    if (!ino) return err;
    if (!S_ISLNK(ino->mode)) { inode_deref(ino); return -EINVAL; }
    size_t cap = (size_t)MIN(usize, (u64)PATH_MAX - 1);
    char *kbuf = kmalloc(PATH_MAX);
    if (!kbuf) { inode_deref(ino); return -ENOMEM; }
    int n = vfs_readlink(ino, kbuf, cap + 1);
    inode_deref(ino);
    if (n < 0) { kfree(kbuf); return n; }
    if (copy_to_user((void *)ubuf, kbuf, (size_t)n) < 0) { kfree(kbuf); return -EFAULT; }
    kfree(kbuf);
    return n;
}

static s64 do_unlinkat(int dirfd, const char *path, int flags)
{
    int err = 0;
    struct inode *start = start_inode(dirfd, &err);
    if (!start) return err;
    return vfs_unlink(start, path, (flags & AT_REMOVEDIR) != 0);
}

static s64 sys_utimensat(int dirfd, u64 upath, u64 utimes, int flags)
{
    struct timespec ts[2];
    int have_times = 0;
    if (utimes) {
        if (copy_from_user(ts, (const void *)utimes, sizeof(ts)) < 0) return -EFAULT;
        have_times = 1;
    } else {
        clock_realtime(&ts[0]);
        ts[1] = ts[0];
    }
    int err = 0;
    struct inode *ino = NULL;
    if (!upath) {
        struct file *f = fd_get(dirfd);
        if (!f) return -EBADF;
        ino = f->inode;
        inode_ref(ino);
    } else {
        char *path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        struct inode *start = start_inode(dirfd, &err);
        if (start) ino = vfs_lookup(start, path, !(flags & AT_SYMLINK_NOFOLLOW), &err);
        else err = err ? err : -EBADF;
        kfree(path);
        if (!ino) return err;
    }
    /* UTIME_NOW / UTIME_OMIT special values ignored; treat as current time. */
    if (ts[0].tv_nsec >= 0 && ts[0].tv_nsec < 1000000000L) ino->atime = ts[0];
    if (ts[1].tv_nsec >= 0 && ts[1].tv_nsec < 1000000000L) ino->mtime = ts[1];
    inode_deref(ino);
    (void)have_times;
    return 0;
}

static s64 sys_sendfile(int out_fd, int in_fd, u64 uoffset, u64 count)
{
    struct file *out = fd_get(out_fd), *in = fd_get(in_fd);
    if (!out || !in) return -EBADF;
    if (count > 0x7ffff000UL) count = 0x7ffff000UL;
    u64 off = 0;
    int use_off = 0;
    if (uoffset) {
        s64 o = 0;
        if (copy_from_user(&o, (const void *)uoffset, sizeof(o)) < 0) return -EFAULT;
        if (o < 0) return -EINVAL;
        off = (u64)o;
        use_off = 1;
    } else off = in->offset;
    u64 done = 0;
    while (done < count) {
        size_t chunk = MIN(count - done, sizeof(io_buf));
        s64 r = vfs_pread(in, io_buf, chunk, off);
        if (r <= 0) { if (r < 0 && !done) return r; break; }
        s64 w = vfs_file_write(out, io_buf, (size_t)r);
        if (w < 0) return done ? (s64)done : w;
        off += (u64)w;
        done += (u64)w;
        if (w < r) break;
        if (r < (s64)chunk) break;
    }
    if (use_off) copy_to_user((void *)uoffset, &off, sizeof(u64));
    else in->offset = off;
    return (s64)done;
}

static s64 sys_copy_file_range(int in_fd, u64 uoff_in, int out_fd, u64 uoff_out, u64 len, u32 flags)
{
    (void)flags;
    struct file *in = fd_get(in_fd), *out = fd_get(out_fd);
    if (!in || !out) return -EBADF;
    s64 oi = 0, oo = 0;
    if (uoff_in) { if (copy_from_user(&oi, (const void *)uoff_in, 8) < 0) return -EFAULT; } else oi = (s64)in->offset;
    if (uoff_out) { if (copy_from_user(&oo, (const void *)uoff_out, 8) < 0) return -EFAULT; } else oo = (s64)out->offset;
    if (oi < 0 || oo < 0) return -EINVAL;
    if (len > 0x7ffff000UL) len = 0x7ffff000UL;
    u64 done = 0;
    while (done < len) {
        size_t chunk = MIN(len - done, sizeof(io_buf));
        s64 r = vfs_pread(in, io_buf, chunk, (u64)oi);
        if (r <= 0) { if (r < 0 && !done) return r; break; }
        s64 w = vfs_pwrite(out, io_buf, (size_t)r, (u64)oo);
        if (w < 0) return done ? (s64)done : w;
        oi += w; oo += w; done += (u64)w;
        if (w < r) break;
    }
    if (uoff_in) copy_to_user((void *)uoff_in, &oi, 8); else in->offset = (u64)oi;
    if (uoff_out) copy_to_user((void *)uoff_out, &oo, 8); else out->offset = (u64)oo;
    return (s64)done;
}

static s64 sys_execve_handler(struct trapframe *tf, u64 upath, u64 uargv, u64 uenvp)
{
    char *path = kmalloc(PATH_MAX);
    if (!path) return -ENOMEM;
    int r = copy_path(upath, path);
    if (r < 0) { kfree(path); return r; }
    r = do_execve(tf, path, (char *const *)uargv, (char *const *)uenvp);
    kfree(path);
    return r;
}

/* ======================= sysinfo / misc ======================= */
static int task_count(void)
{
    int n = 0;
    struct task *t = idle_task.next;
    while (t && t != &idle_task) { n++; t = t->next; }
    return n;
}

static s64 sys_sysinfo(u64 uinfo)
{
    u8 buf[112];
    memset(buf, 0, sizeof(buf));
    s64 uptime = (s64)(jiffies / HZ);
    u64 zero = 0, total = pmm_total_pages() * PAGE_SIZE, freeb = pmm_free_count() * PAGE_SIZE;
    u16 procs = (u16)task_count(), pad = 0;
    u32 mem_unit = 1;
    memcpy(buf + 0, &uptime, 8);
    memcpy(buf + 8, &zero, 8); memcpy(buf + 16, &zero, 8); memcpy(buf + 24, &zero, 8);
    memcpy(buf + 32, &total, 8);
    memcpy(buf + 40, &freeb, 8);
    memcpy(buf + 48, &zero, 8);
    memcpy(buf + 56, &zero, 8);
    memcpy(buf + 64, &zero, 8);
    memcpy(buf + 72, &zero, 8);
    memcpy(buf + 80, &procs, 2);
    memcpy(buf + 82, &pad, 2);
    memcpy(buf + 88, &zero, 8);
    memcpy(buf + 96, &zero, 8);
    memcpy(buf + 104, &mem_unit, 4);
    return copy_to_user((void *)uinfo, buf, sizeof(buf));
}

static void default_rlimit(int res, struct rlimit_k *r)
{
    if (res == 7) { r->cur = NR_FD; r->max = NR_FD; }
    else if (res == 3) { r->cur = USER_STACK_SIZE; r->max = ~0UL; }
    else if (res == 4) { r->cur = 0; r->max = ~0UL; }
    else { r->cur = ~0UL; r->max = ~0UL; }
}

static s64 sys_syslog(int type, u64 bufp, int len)
{
    switch (type) {
    case 3: case 4: {
        if (len <= 0) return -EINVAL;
        if (len > 65536) len = 65536;
        char *buf = kmalloc((size_t)len);
        if (!buf) return -ENOMEM;
        int n = klog_read(buf, (size_t)len, type == 4);
        if (n > 0 && copy_to_user((void *)bufp, buf, (size_t)n) < 0) n = -EFAULT;
        kfree(buf);
        return n;
    }
    case 5: return klog_read(NULL, 0, 1);
    case 9: return (s64)klog_size();
    case 10: return 16384;
    case 0: case 1: case 6: case 7: case 8: return 0;
    default: return -EINVAL;
    }
}

/* ======================= main dispatcher ======================= */
long syscall_dispatch(struct trapframe *tf)
{
    u64 nr = tf->rax;
    u64 a0 = tf->rdi, a1 = tf->rsi, a2 = tf->rdx, a3 = tf->r10, a4 = tf->r8, a5 = tf->r9;
    (void)a5;
    char *path = NULL, *path2 = NULL;
    s64 ret = -ENOSYS;
    switch (nr) {
    /* ---- I/O ---- */
    case 0: { /* read */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        return do_read_one(f, a1, (size_t)a2);
    }
    case 1: { /* write */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        return do_write_one(f, a1, (size_t)a2);
    }
    case 16: { /* ioctl */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        return vfs_ioctl(f, (unsigned int)a1, a2);
    }
    case 17: { /* pread64 */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        size_t n = MIN((size_t)a2, sizeof(io_buf));
        s64 r = vfs_pread(f, io_buf, n, a3);
        if (r > 0 && copy_to_user((void *)a1, io_buf, (size_t)r) < 0) return -EFAULT;
        return r;
    }
    case 18: { /* pwrite64 */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        size_t n = MIN((size_t)a2, sizeof(io_buf));
        if (copy_from_user(io_buf, (const void *)a1, n) < 0) return -EFAULT;
        return vfs_pwrite(f, io_buf, n, a3);
    }
    case 19: { /* readv */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        struct iovec_k { u64 base, len; } iov[64];
        int cnt = (int)MIN(a2, 64UL);
        if (copy_from_user(iov, (const void *)a1, (size_t)cnt * sizeof(iov[0])) < 0) return -EFAULT;
        s64 total = 0;
        for (int i = 0; i < cnt; i++) {
            s64 r = do_read_one(f, iov[i].base, (size_t)iov[i].len);
            if (r < 0) return total ? total : r;
            total += r;
            if ((u64)r < iov[i].len) break;
        }
        return total;
    }
    case 20: { /* writev */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        struct iovec_k { u64 base, len; } iov[64];
        int cnt = (int)MIN(a2, 64UL);
        if (copy_from_user(iov, (const void *)a1, (size_t)cnt * sizeof(iov[0])) < 0) return -EFAULT;
        s64 total = 0;
        for (int i = 0; i < cnt; i++) {
            s64 r = do_write_one(f, iov[i].base, (size_t)iov[i].len);
            if (r < 0) return total ? total : r;
            total += r;
            if ((u64)r < iov[i].len) break;
        }
        return total;
    }
    case 8: { /* lseek */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        return vfs_lseek(f, (s64)a1, (int)a2);
    }
    case 40: /* sendfile */
        return sys_sendfile((int)a0, (int)a1, a2, a3);
    case 326: /* copy_file_range */
        return sys_copy_file_range((int)a0, a1, (int)a2, a3, a4, (u32)a5);

    /* ---- file descriptors ---- */
    case 2:   /* open */
    case 257: { /* openat */
        int dirfd = (nr == 2) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 2) ? a0 : a1;
        int flags = (int)((nr == 2) ? a1 : a2);
        u32 mode = (u32)((nr == 2) ? a2 : a3);
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_openat(dirfd, path, flags, mode);
        kfree(path);
        return ret;
    }
    case 85: { /* creat */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_openat(AT_FDCWD, path, O_CREAT | O_WRONLY | O_TRUNC, (u32)a1);
        kfree(path);
        return ret;
    }
    case 3: { /* close */
        if (a0 >= NR_FD) return -EBADF;
        struct file *f = current->fdtab->files[a0];
        if (!f) return -EBADF;
        current->fdtab->files[a0] = NULL;
        file_deref(f);
        return 0;
    }
    case 32: { /* dup */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        int fd = fd_install(f, 0);
        if (fd < 0) return fd;
        file_ref(f);
        return fd;
    }
    case 33: /* dup2 */
    case 292: { /* dup3 */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if ((int)a1 < 0 || a1 >= NR_FD) return -EBADF;
        if (a0 == a1) return (nr == 292) ? -EINVAL : (s64)a1;
        file_ref(f);
        return fd_install_at(f, (int)a1, nr == 292 && (a2 & O_CLOEXEC));
    }
    case 72: { /* fcntl */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        switch ((int)a1) {
        case F_DUPFD: case F_DUPFD_CLOEXEC: {
            int minfd = (int)a2;
            if (minfd < 0) minfd = 0;
            for (int i = minfd; i < NR_FD; i++) {
                if (!current->fdtab->files[i]) {
                    current->fdtab->files[i] = f; file_ref(f);
                    current->fdtab->fd_flags[i] = ((int)a1 == F_DUPFD_CLOEXEC) ? FD_CLOEXEC : 0;
                    return i;
                }
            }
            return -EINVAL;
        }
        case F_GETFD: return current->fdtab->fd_flags[(int)a0];
        case F_SETFD: current->fdtab->fd_flags[(int)a0] = (u8)(a2 & FD_CLOEXEC); return 0;
        case F_GETFL: return f->flags;
        case F_SETFL:
            f->flags = (f->flags & ~(O_APPEND | O_NONBLOCK)) | ((int)a2 & (O_APPEND | O_NONBLOCK));
            return 0;
        case F_GETLK: {
            u8 fl[32]; memset(fl, 0, sizeof(fl));
            s16 type = 2; /* F_UNLCK */
            memcpy(fl, &type, 2);
            return copy_to_user((void *)a2, fl, sizeof(fl));
        }
        case F_SETLK: case F_SETLKW: case F_SETOWN: return 0;
        case F_GETOWN: return 0;
        case F_GETPIPE_SZ: return 32768;
        case F_SETPIPE_SZ: return 32768;
        default: return -EINVAL;
        }
    }
    case 22:   /* pipe */
    case 293:  /* pipe2 */
        return do_pipe2(a0, nr == 22 ? 0 : (int)a1);

    /* ---- stat ---- */
    case 4: case 6: { /* stat / lstat */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_stat_at(AT_FDCWD, path, a1, nr == 6 ? AT_SYMLINK_NOFOLLOW : 0, NULL);
        kfree(path);
        return ret;
    }
    case 5: /* fstat */
        return do_fstat_fd((int)a0, a1);
    case 262: { /* newfstatat */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a1, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_stat_at((int)a0, path, a2, (int)a3, NULL);
        kfree(path);
        return ret;
    }
    case 332: { /* statx */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a1, path);
        if (r < 0) { kfree(path); return r; }
        int err = 0;
        struct inode *start = start_inode((int)a0, &err);
        if (!start) { kfree(path); return err; }
        struct inode *ino = vfs_lookup(start, path, !((int)a2 & AT_SYMLINK_NOFOLLOW), &err);
        kfree(path);
        if (!ino) return err;
        struct kstat st; vfs_stat(ino, &st); inode_deref(ino);
        u8 sb[256]; fill_statx(&st, sb);
        return copy_to_user((void *)a4, sb, sizeof(sb));
    }
    case 137: { /* statfs */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        int err = 0;
        struct inode *ino = vfs_lookup(current->cwd, path, 1, &err);
        kfree(path);
        if (!ino) return err;
        struct kstatfs st; vfs_statfs(ino, &st); inode_deref(ino);
        return copy_to_user((void *)a1, &st, sizeof(st));
    }
    case 138: { /* fstatfs */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        struct kstatfs st; vfs_statfs(f->inode, &st);
        return copy_to_user((void *)a1, &st, sizeof(st));
    }
    case 78: /* getdents (old) */ return -ENOSYS;
    case 217: { /* getdents64 */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        size_t count = (size_t)a2;
        if (count > 65536) count = 65536;
        if (count == 0) return -EINVAL;
        u8 *kbuf = kmalloc(count);
        if (!kbuf) return -ENOMEM;
        int n = vfs_getdents64(f, kbuf, count);
        if (n > 0 && copy_to_user((void *)a1, kbuf, (size_t)n) < 0) n = -EFAULT;
        kfree(kbuf);
        return n;
    }

    /* ---- memory ---- */
    case 9:  return sys_mmap(a0, a1, a2, a3, (s64)a4, a5);
    case 10: /* mprotect */
        if (a0 & (PAGE_SIZE - 1)) return -EINVAL;
        return mm_mprotect(current->mm, a0, a1, (u32)a2);
    case 11: /* munmap */
        if (a0 & (PAGE_SIZE - 1) || !a1) return -EINVAL;
        return mm_unmap_range(current->mm, a0, a0 + a1);
    case 12: return sys_brk(a0);
    case 25: return sys_mremap(a0, a1, a2, a3, a4);
    case 26: return sys_msync(a0, a1, a2);
    case 27: return sys_mincore(a0, a1, a2);
    case 28: return sys_madvise(a0, a1, a2);
    case 149: case 150: case 151: case 152: /* mlock family */ return 0;

    /* ---- processes ---- */
    case 57:  /* fork */
        return do_fork(tf, SIGCHLD, 0, 0, 0, 0);
    case 58:  /* vfork */
        return do_fork(tf, SIGCHLD, 0, 0, 0, 0);
    case 59:  /* execve */
        return sys_execve_handler(tf, a0, a1, a2);
    case 322: { /* execveat */
        return -ENOSYS;
    }
    case 56:  /* clone: flags, stack, ptid, ctid, tls */
        return do_fork(tf, a0, a1, a2, a3, a4);
    case 435: return do_clone3(tf, a0, a1); /* clone3 */
    case 60:  /* exit */
        do_exit((int)((a0 & 0xff) << 8));
    case 231: /* exit_group */
        do_exit_group((int)((a0 & 0xff) << 8));
    case 61:  /* wait4 */
        return sys_wait4((int)a0, a1, (int)a2, a3);
    case 39: return current->tgid; /* getpid */
    case 186: return current->pid; /* gettid */
    case 110: return current->ppid;
    case 111: return current->pgrp;
    case 112: { /* setsid */
        if (current->pgrp == current->pid) return -EPERM;
        current->sid = current->pid;
        current->pgrp = current->pid;
        current->tty = NULL;
        return current->sid;
    }
    case 109: { /* setpgid */
        int pid = (int)a0, pgid = (int)a1;
        if (pid == 0) pid = current->pid;
        if (pgid == 0) pgid = pid;
        if (pgid < 0) return -EINVAL;
        struct task *t = task_find(pid);
        if (!t) return -ESRCH;
        if (t->pid == t->sid) return -EPERM;
        t->pgrp = pgid;
        return 0;
    }
    case 121: { /* getpgid */
        int pid = (int)a0;
        if (pid == 0) return current->pgrp;
        struct task *t = task_find(pid);
        return t ? t->pgrp : -ESRCH;
    }
    case 124: { /* getsid */
        int pid = (int)a0;
        if (pid == 0) return current->sid;
        struct task *t = task_find(pid);
        return t ? t->sid : -ESRCH;
    }
    case 24: /* sched_yield */ schedule(); return 0;
    case 102: case 104: case 107: case 108: /* getuid, getgid, geteuid, getegid */ return 0;
    case 113: case 114: case 115: case 116: case 117: case 119: case 122: case 123:
        return 0; /* set*id */
    case 118: case 120: { /* getresuid / getresgid */
        u32 z = 0;
        if (copy_to_user((void *)a0, &z, 4) < 0 || copy_to_user((void *)a1, &z, 4) < 0 ||
            copy_to_user((void *)a2, &z, 4) < 0) return -EFAULT;
        return 0;
    }
    case 95: { /* umask */
        u32 old = current->umask;
        current->umask = (u32)a0 & 0777;
        return old;
    }
    case 63: { /* uname */
        struct { char sysname[65], nodename[65], release[65], version[65], machine[65], domainname[65]; } u;
        memset(&u, 0, sizeof(u));
        strcpy(u.sysname, "Linux");
        strcpy(u.nodename, "tinyos");
        strcpy(u.release, "6.6.0-tinyos");
        strcpy(u.version, "#1 SMP TinyOS");
        strcpy(u.machine, "x86_64");
        strcpy(u.domainname, "(none)");
        return copy_to_user((void *)a0, &u, sizeof(u));
    }
    case 96: { /* gettimeofday */
        struct timespec ts; clock_realtime(&ts);
        struct timeval tv = { ts.tv_sec, ts.tv_nsec / 1000 };
        if (copy_to_user((void *)a0, &tv, sizeof(tv)) < 0) return -EFAULT;
        if (a1) { struct timezone tz = { 0, 0 }; if (copy_to_user((void *)a1, &tz, sizeof(tz)) < 0) return -EFAULT; }
        return 0;
    }
    case 201: { /* time */
        s64 t = (s64)(boot_epoch + jiffies / HZ);
        if (a0 && copy_to_user((void *)a0, &t, sizeof(t)) < 0) return -EFAULT;
        return t;
    }
    case 228: /* clock_gettime */ return sys_clock_gettime((int)a0, a1);
    case 229: { /* clock_getres */
        struct timespec ts = { 0, 1000000000L / HZ };
        return copy_to_user((void *)a1, &ts, sizeof(ts));
    }
    case 227: { /* clock_settime */
        struct timespec ts;
        if (copy_from_user(&ts, (const void *)a1, sizeof(ts)) < 0) return -EFAULT;
        if ((int)a0 == CLOCK_REALTIME) boot_epoch = (u64)ts.tv_sec;
        return 0;
    }
    case 164: { /* settimeofday */
        struct timeval tv;
        if (copy_from_user(&tv, (const void *)a0, sizeof(tv)) < 0) return -EFAULT;
        boot_epoch = (u64)tv.tv_sec;
        return 0;
    }
    case 35: { /* nanosleep */
        struct timespec ts;
        if (copy_from_user(&ts, (const void *)a0, sizeof(ts)) < 0) return -EFAULT;
        if (ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000L) return -EINVAL;
        u64 ns = (u64)ts.tv_sec * 1000000000UL + (u64)ts.tv_nsec;
        u64 ticks = (ns * HZ + 999999999UL) / 1000000000UL;
        if (ticks == 0) { schedule(); return 0; }
        return do_nanosleep_common(a0, a1, jiffies + ticks, ticks);
    }
    case 230: { /* clock_nanosleep */
        struct timespec ts;
        if (copy_from_user(&ts, (const void *)a2, sizeof(ts)) < 0) return -EFAULT;
        if (ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000L) return -EINVAL;
        int abs = (a1 & 1) != 0;
        u64 ns = (u64)ts.tv_sec * 1000000000UL + (u64)ts.tv_nsec;
        u64 ticks;
        if (abs) {
            u64 now = time_ns_since_boot();
            if ((int)a0 == CLOCK_REALTIME) now += boot_epoch * 1000000000UL;
            if (ns <= now) return 0;
            ticks = ((ns - now) * HZ + 999999999UL) / 1000000000UL;
        } else {
            ticks = (ns * HZ + 999999999UL) / 1000000000UL;
        }
        if (ticks == 0) { schedule(); return 0; }
        return do_nanosleep_common(a2, a3, jiffies + ticks, ticks);
    }
    case 34: { /* pause */
        while (!signal_pending(current)) {
            if (sleep_on(&pause_chan, 0, 1) < 0) break;
        }
        return -EINTR;
    }
    case 37: { /* alarm */
        unsigned int sec = (unsigned int)a0;
        u64 old = 0;
        if (current->alarm_tick > jiffies) old = (current->alarm_tick - jiffies + HZ - 1) / HZ;
        current->alarm_interval = 0;
        current->alarm_tick = sec ? jiffies + (u64)sec * HZ : 0;
        return (s64)old;
    }
    case 38: { /* setitimer */
        struct { struct timeval it_interval, it_value; } it;
        if ((int)a0 != 0) return -EINVAL;
        if (copy_from_user(&it, (const void *)a1, sizeof(it)) < 0) return -EFAULT;
        u64 iv = (u64)it.it_interval.tv_sec * HZ + (u64)(it.it_interval.tv_usec * HZ / 1000000);
        u64 vv = (u64)it.it_value.tv_sec * HZ + (u64)(it.it_value.tv_usec * HZ / 1000000);
        current->alarm_interval = iv;
        current->alarm_tick = vv ? jiffies + vv : 0;
        if (a2) { struct { struct timeval it_interval, it_value; } z; memset(&z, 0, sizeof(z)); copy_to_user((void *)a2, &z, sizeof(z)); }
        return 0;
    }
    case 36: { /* getitimer */
        if ((int)a0 != 0) return -EINVAL;
        struct { struct timeval it_interval, it_value; } it;
        memset(&it, 0, sizeof(it));
        u64 rem = current->alarm_tick > jiffies ? current->alarm_tick - jiffies : 0;
        it.it_interval.tv_sec = (s64)(current->alarm_interval / HZ);
        it.it_interval.tv_usec = (s64)((current->alarm_interval % HZ) * 1000000 / HZ);
        it.it_value.tv_sec = (s64)(rem / HZ);
        it.it_value.tv_usec = (s64)((rem % HZ) * 1000000 / HZ);
        return copy_to_user((void *)a1, &it, sizeof(it));
    }
    case 222: { /* timer_create */
        struct { u64 sigev_value; int sigev_signo; int sigev_notify; } sev;
        int signo = SIGALRM;
        if (a1) {
            if (copy_from_user(&sev, (const void *)a1, sizeof(sev)) < 0) return -EFAULT;
            if (sev.sigev_notify == 0 || sev.sigev_notify == 4) {
                if (sev.sigev_signo > 0 && sev.sigev_signo < NSIG)
                    signo = sev.sigev_signo;
            } else if (sev.sigev_notify == 1) { /* SIGEV_NONE */
                signo = 0;
            }
        }
        int slot = -1;
        for (int i = 0; i < NR_POSIX_TIMERS; i++) {
            if (!current->ptimers[i].used) { slot = i; break; }
        }
        if (slot < 0) return -EAGAIN;
        struct posix_timer *pt = &current->ptimers[slot];
        pt->used = 1;
        pt->signo = signo;
        pt->next_tick = 0;
        pt->interval = 0;
        int id = slot;
        if (a2 && copy_to_user((void *)a2, &id, sizeof(id)) < 0) {
            pt->used = 0;
            return -EFAULT;
        }
        return 0;
    }
    case 223: { /* timer_settime */
        int id = (int)a0;
        if (id < 0 || id >= NR_POSIX_TIMERS || !current->ptimers[id].used) return -EINVAL;
        struct { struct { s64 sec, nsec; } interval, value; } its, old;
        if (copy_from_user(&its, (const void *)a2, sizeof(its)) < 0) return -EFAULT;
        struct posix_timer *pt = &current->ptimers[id];
        if (a3) {
            memset(&old, 0, sizeof(old));
            u64 rem = pt->next_tick > jiffies ? pt->next_tick - jiffies : 0;
            u64 rem_ns = rem * (1000000000UL / HZ);
            old.value.sec = (s64)(rem_ns / 1000000000UL);
            old.value.nsec = (s64)(rem_ns % 1000000000UL);
            u64 iv_ns = pt->interval * (1000000000UL / HZ);
            old.interval.sec = (s64)(iv_ns / 1000000000UL);
            old.interval.nsec = (s64)(iv_ns % 1000000000UL);
            if (copy_to_user((void *)a3, &old, sizeof(old)) < 0) return -EFAULT;
        }
        if (its.value.sec < 0 || its.value.nsec < 0 || its.value.nsec >= 1000000000L ||
            its.interval.sec < 0 || its.interval.nsec < 0 || its.interval.nsec >= 1000000000L)
            return -EINVAL;
        u64 iv = (u64)its.interval.sec * HZ +
                 ((u64)its.interval.nsec * HZ + 999999999UL) / 1000000000UL;
        u64 vv = (u64)its.value.sec * HZ +
                 ((u64)its.value.nsec * HZ + 999999999UL) / 1000000000UL;
        pt->interval = iv;
        pt->next_tick = vv ? jiffies + vv : 0;
        return 0;
    }
    case 224: { /* timer_gettime */
        int id = (int)a0;
        if (id < 0 || id >= NR_POSIX_TIMERS || !current->ptimers[id].used) return -EINVAL;
        struct { struct { s64 sec, nsec; } interval, value; } cur;
        memset(&cur, 0, sizeof(cur));
        struct posix_timer *pt = &current->ptimers[id];
        u64 rem = pt->next_tick > jiffies ? pt->next_tick - jiffies : 0;
        u64 rem_ns = rem * (1000000000UL / HZ);
        cur.value.sec = (s64)(rem_ns / 1000000000UL);
        cur.value.nsec = (s64)(rem_ns % 1000000000UL);
        u64 iv_ns = pt->interval * (1000000000UL / HZ);
        cur.interval.sec = (s64)(iv_ns / 1000000000UL);
        cur.interval.nsec = (s64)(iv_ns % 1000000000UL);
        return copy_to_user((void *)a1, &cur, sizeof(cur));
    }
    case 225: /* timer_getoverrun */ return 0;
    case 226: { /* timer_delete */
        int id = (int)a0;
        if (id < 0 || id >= NR_POSIX_TIMERS || !current->ptimers[id].used) return -EINVAL;
        current->ptimers[id].used = 0;
        current->ptimers[id].next_tick = 0;
        current->ptimers[id].interval = 0;
        return 0;
    }
    case 99: return sys_sysinfo(a0);
    case 98: { /* getrusage */
        u8 z[144]; memset(z, 0, sizeof(z));
        return copy_to_user((void *)a1, z, sizeof(z));
    }
    case 100: { /* times */
        s64 z[4] = { 0, 0, 0, 0 };
        if (a0 && copy_to_user((void *)a0, z, sizeof(z)) < 0) return -EFAULT;
        return (s64)jiffies;
    }
    case 97: case 160: { /* getrlimit / setrlimit */
        if (nr == 160) return 0;
        struct rlimit_k rl;
        default_rlimit((int)a0, &rl);
        return copy_to_user((void *)a1, &rl, sizeof(rl));
    }
    case 302: { /* prlimit64 */
        if (a3) {
            struct rlimit_k rl;
            default_rlimit((int)a1, &rl);
            if (copy_to_user((void *)a3, &rl, sizeof(rl)) < 0) return -EFAULT;
        }
        return 0;
    }
    case 13: return sys_rt_sigaction((int)a0, a1, a2, a3);
    case 14: return sys_rt_sigprocmask((int)a0, a1, a2, a3);
    case 127: { /* rt_sigpending */
        u64 p = current->sig_pending & current->sig_blocked;
        return copy_to_user((void *)a0, &p, 8);
    }
    case 130: return sys_sigsuspend(a0);
    case 131: { /* sigaltstack */
        u8 old[24]; memset(old, 0, sizeof(old));
        s32 flags = 2; /* SS_DISABLE */
        memcpy(old + 8, &flags, 4);
        if (a1) copy_to_user((void *)a1, old, sizeof(old));
        return 0;
    }
    case 62: return sys_kill((int)a0, (int)a1);
    case 200: { /* tkill */
        struct task *t = task_find((int)a0);
        if (!t) return -ESRCH;
        if ((int)a1) send_signal(t, (int)a1);
        return 0;
    }
    case 234: { /* tgkill */
        struct task *t = task_find((int)a1);
        if (!t || t->tgid != (int)a0) return -ESRCH;
        if ((int)a2) send_signal(t, (int)a2);
        return 0;
    }
    case 157: { /* prctl */
        int opt = (int)a0;
        if (opt == 15) { /* PR_SET_NAME */
            char name[17]; memset(name, 0, sizeof(name));
            copy_str_from_user(name, (const char *)a1, 16);
            strncpy(current->comm, name, 15); current->comm[15] = 0;
            return 0;
        }
        if (opt == 16) { /* PR_GET_NAME */
            char name[16]; memset(name, 0, sizeof(name));
            strncpy(name, current->comm, 15);
            return copy_to_user((void *)a1, name, 16);
        }
        if (opt == 1) return 0;  /* PR_SET_PDEATHSIG */
        if (opt == 4) return 0;  /* PR_SET_DUMPABLE */
        if (opt == 38 || opt == 39) return 0; /* NO_NEW_PRIVS */
        return -EINVAL;
    }
    case 158: { /* arch_prctl */
        int code = (int)a0;
        if (code == 0x1001) { /* ARCH_SET_GS */
            current->gs_base = a1;
            wrmsr(MSR_KERNEL_GS_BASE, a1);
            return 0;
        }
        if (code == 0x1002) { /* ARCH_SET_FS */
            current->fs_base = a1;
            wrmsr(MSR_FS_BASE, a1);
            return 0;
        }
        if (code == 0x1003) return copy_to_user((void *)a1, &current->fs_base, 8);
        if (code == 0x1004) return copy_to_user((void *)a1, &current->gs_base, 8);
        return -EINVAL;
    }
    case 218: /* set_tid_address */
        current->clear_child_tid = a0;
        return current->pid;
    case 273: /* set_robust_list */
        current->robust_list = a0;
        return 0;
    case 274: { /* get_robust_list */
        if (a1) copy_to_user((void *)a1, &current->robust_list, 8);
        if (a2) { u64 len = 24; copy_to_user((void *)a2, &len, 8); }
        return 0;
    }
    case 204: { /* sched_getaffinity */
        size_t len = (size_t)a1;
        if (len < 8) return -EINVAL;
        u64 mask = 1;
        return copy_to_user((void *)a2, &mask, 8) < 0 ? -EFAULT : 8;
    }
    case 203: case 142: case 143: case 144: /* affinity/param/scheduler */
        if (nr == 143) { u8 z[8]; memset(z, 0, 8); if (copy_to_user((void *)a1, z, 8) < 0) return -EFAULT; }
        return 0;
    case 145: case 146: case 147: return 0;
    case 135: return 0; /* personality */
    case 202: return sys_futex(a0, (int)a1, (u32)a2, a3, a4, (u32)a5);
    case 290: { /* eventfd2 */
        int flags = (int)a1;
        if (flags & ~(O_CLOEXEC | O_NONBLOCK | 1)) return -EINVAL;
        struct file *f = NULL;
        int r = eventfd_create(&f, a0, (flags & O_NONBLOCK) != 0, (flags & O_CLOEXEC) != 0);
        if (r < 0) return r;
        int fd = fd_install(f, (flags & O_CLOEXEC) != 0);
        if (fd < 0) { file_deref(f); return fd; }
        return fd;
    }
    case 291: { /* epoll_create1 */
        int flags = (int)a0;
        if (flags & ~O_CLOEXEC) return -EINVAL;
        struct file *f = NULL;
        int r = epoll_create(&f, (flags & O_CLOEXEC) != 0);
        if (r < 0) return r;
        int fd = fd_install(f, (flags & O_CLOEXEC) != 0);
        if (fd < 0) { file_deref(f); return fd; }
        return fd;
    }
    case 233: { /* epoll_ctl */
        struct file *epf = fd_get((int)a0);
        if (!epf) return -EBADF;
        return epoll_ctl(epf, (int)a1, (int)a2, a3);
    }
    case 232:   /* epoll_wait */
    case 281: { /* epoll_pwait */
        struct file *epf = fd_get((int)a0);
        if (!epf) return -EBADF;
        return epoll_wait(epf, a1, (int)a2, (int)a3);
    }
    case 436: return close_range((unsigned int)a0, (unsigned int)a1, (unsigned int)a2);
    case 318: { /* getrandom */
        size_t len = (size_t)a1, done = 0;
        if (len > 0x100000) len = 0x100000;
        while (done < len) {
            size_t chunk = MIN(len - done, sizeof(io_buf));
            for (size_t i = 0; i < chunk; i += 8) {
                u64 v = random_u64();
                memcpy(io_buf + i, &v, MIN((size_t)8, chunk - i));
            }
            if (copy_to_user((void *)(a0 + done), io_buf, chunk) < 0)
                return done ? (s64)done : -EFAULT;
            done += chunk;
        }
        return (s64)done;
    }
    case 169: { /* reboot */
        u32 magic2 = (u32)a1, cmd = (u32)a2;
        if ((u32)a0 != 0xfee1dead) return -EINVAL;
        if (magic2 != 672274793 && magic2 != 0x28121969 && magic2 != 0x05121996 &&
            magic2 != 0x16041998 && magic2 != 0x20111213)
            return -EINVAL;
        if (cmd == 0x01234567 || cmd == 0xa1b2c3d4) reboot_machine();
        if (cmd == 0x4321fedc || cmd == 0xcdef0123) power_off();
        return -EINVAL;
    }
    case 103: return sys_syslog((int)a0, a1, (int)a2);
    case 162: case 74: case 75: case 306: return 0; /* sync, fsync, fdatasync, syncfs */
    case 73: return 0; /* flock */

    /* ---- polling ---- */
    case 7:   return sys_poll(a0, a1, (int)a2);
    case 271: return sys_ppoll(a0, a1, a2);
    case 23: { /* select */
        s64 tv_us = 0;
        if (a4) {
            struct timeval tv;
            if (copy_from_user(&tv, (const void *)a4, sizeof(tv)) < 0) return -EFAULT;
            tv_us = tv.tv_sec * 1000000 + tv.tv_usec;
            if (tv_us < 0) tv_us = 0;
        }
        int timeout = a4 ? (int)((tv_us + 999) / 1000) : -1;
        return do_select((int)a0, a1, a2, a3, timeout);
    }
    case 270: { /* pselect6 */
        int timeout = -1;
        if (a4) {
            struct timespec ts;
            if (copy_from_user(&ts, (const void *)a4, sizeof(ts)) < 0) return -EFAULT;
            if (ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1000000000L) return -EINVAL;
            s64 ms = ts.tv_sec * 1000 + (ts.tv_nsec + 999999) / 1000000;
            timeout = ms > 0x7fffffff ? 0x7fffffff : (int)ms;
        }
        return do_select((int)a0, a1, a2, a3, timeout);
    }

    /* ---- directories / paths ---- */
    case 79: { /* getcwd */
        if (!a0 || !a1) return -EINVAL;
        u64 size = a1;
        if (size > PATH_MAX) size = PATH_MAX;
        char *tmp = kmalloc(PATH_MAX);
        if (!tmp) return -ENOMEM;
        int r = vfs_getcwd(current->cwd, tmp, (size_t)size);
        if (r < 0) { kfree(tmp); return r; }
        size_t len = strlen(tmp) + 1;
        if (copy_to_user((void *)a0, tmp, len) < 0) r = -EFAULT; else r = (int)len;
        kfree(tmp);
        return r;
    }
    case 80: { /* chdir */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        int err = 0;
        struct inode *ino = vfs_lookup(current->cwd, path, 1, &err);
        kfree(path);
        if (!ino) return err;
        if (!S_ISDIR(ino->mode)) { inode_deref(ino); return -ENOTDIR; }
        inode_deref(current->cwd);
        current->cwd = ino;
        return 0;
    }
    case 81: { /* fchdir */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!S_ISDIR(f->inode->mode)) return -ENOTDIR;
        inode_deref(current->cwd);
        current->cwd = f->inode;
        inode_ref(current->cwd);
        return 0;
    }
    case 21: /* access */
    case 269: { /* faccessat */
        int dirfd = (nr == 21) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 21) ? a0 : a1;
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        ret = vfs_access(start, path, (int)(nr == 21 ? a1 : a2));
        kfree(path);
        return ret;
    }
    case 439: { /* faccessat2 */
        int err = 0;
        struct inode *start = start_inode((int)a0, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a1, path);
        if (r < 0) { kfree(path); return r; }
        ret = vfs_access(start, path, (int)a2);
        kfree(path);
        return ret;
    }
    case 83: case 258: { /* mkdir / mkdirat */
        int dirfd = (nr == 83) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 83) ? a0 : a1;
        u32 mode = (u32)(nr == 83 ? a1 : a2);
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        struct inode *out = NULL;
        ret = vfs_mkdir(start, path, mode, &out);
        if (out) inode_deref(out);
        kfree(path);
        return ret;
    }
    case 84: { /* rmdir */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        ret = vfs_unlink(current->cwd, path, 1);
        kfree(path);
        return ret;
    }
    case 87: /* unlink */
    case 263: { /* unlinkat */
        int dirfd = (nr == 87) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 87) ? a0 : a1;
        int flags = (nr == 87) ? 0 : (int)a2;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_unlinkat(dirfd, path, flags);
        kfree(path);
        return ret;
    }
    case 82: case 264: case 316: { /* rename / renameat / renameat2 */
        int oldfd = (nr == 82) ? AT_FDCWD : (int)a0;
        u64 uold = (nr == 82) ? a0 : a1;
        int newfd = (nr == 82) ? AT_FDCWD : (int)a2;
        u64 unew = (nr == 82) ? a1 : a3;
        if (nr == 316 && a4 != 0) return -EINVAL;
        int err1 = 0, err2 = 0;
        struct inode *s1 = start_inode(oldfd, &err1), *s2 = start_inode(newfd, &err2);
        if (!s1) return err1;
        if (!s2) return err2;
        path = kmalloc(PATH_MAX); path2 = kmalloc(PATH_MAX);
        if (!path || !path2) { kfree(path); kfree(path2); return -ENOMEM; }
        int r = copy_path(uold, path); if (r < 0) { kfree(path); kfree(path2); return r; }
        r = copy_path(unew, path2); if (r < 0) { kfree(path); kfree(path2); return r; }
        ret = vfs_rename(s1, path, s2, path2);
        kfree(path); kfree(path2);
        return ret;
    }
    case 86: case 265: { /* link / linkat */
        int oldfd = (nr == 86) ? AT_FDCWD : (int)a0;
        u64 uold = (nr == 86) ? a0 : a1;
        int newfd = (nr == 86) ? AT_FDCWD : (int)a2;
        u64 unew = (nr == 86) ? a1 : a3;
        int err1 = 0, err2 = 0;
        struct inode *s1 = start_inode(oldfd, &err1), *s2 = start_inode(newfd, &err2);
        if (!s1) return err1;
        if (!s2) return err2;
        path = kmalloc(PATH_MAX); path2 = kmalloc(PATH_MAX);
        if (!path || !path2) { kfree(path); kfree(path2); return -ENOMEM; }
        int r = copy_path(uold, path); if (r < 0) { kfree(path); kfree(path2); return r; }
        r = copy_path(unew, path2); if (r < 0) { kfree(path); kfree(path2); return r; }
        ret = vfs_link(s1, path, s2, path2);
        kfree(path); kfree(path2);
        return ret;
    }
    case 88: case 266: { /* symlink / symlinkat */
        int dirfd = (nr == 88) ? AT_FDCWD : (int)a1;
        u64 utarget = a0;
        u64 ulink = (nr == 88) ? a1 : a2;
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX); path2 = kmalloc(PATH_MAX);
        if (!path || !path2) { kfree(path); kfree(path2); return -ENOMEM; }
        int r = copy_path(utarget, path); if (r < 0) { kfree(path); kfree(path2); return r; }
        r = copy_path(ulink, path2); if (r < 0) { kfree(path); kfree(path2); return r; }
        struct inode *out = NULL;
        ret = vfs_symlink(start, path, path2, &out);
        if (out) inode_deref(out);
        kfree(path); kfree(path2);
        return ret;
    }
    case 89: case 267: { /* readlink / readlinkat */
        int dirfd = (nr == 89) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 89) ? a0 : a1;
        u64 ubuf = (nr == 89) ? a1 : a2;
        u64 usize = (nr == 89) ? a2 : a3;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        ret = do_readlinkat(dirfd, path, ubuf, usize);
        kfree(path);
        return ret;
    }
    case 133: case 259: { /* mknod / mknodat */
        int dirfd = (nr == 133) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 133) ? a0 : a1;
        u32 mode = (u32)(nr == 133 ? a1 : a2);
        u32 dev = (u32)(nr == 133 ? a2 : a3);
        u32 major = (dev >> 8) & 0xfff;
        u32 minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
        u32 rdev = MKDEV(major, minor);
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        struct inode *out = NULL;
        ret = vfs_mknod(start, path, mode, rdev, &out);
        if (out) inode_deref(out);
        kfree(path);
        return ret;
    }
    case 90: case 268: { /* chmod / fchmodat */
        int dirfd = (nr == 90) ? AT_FDCWD : (int)a0;
        u64 upath = (nr == 90) ? a0 : a1;
        u32 mode = (u32)(nr == 90 ? a1 : a2);
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        struct inode *ino = vfs_lookup(start, path, 1, &err);
        kfree(path);
        if (!ino) return err;
        ino->mode = (ino->mode & S_IFMT) | (mode & 07777);
        inode_deref(ino);
        return 0;
    }
    case 91: { /* fchmod */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        f->inode->mode = (f->inode->mode & S_IFMT) | ((u32)a1 & 07777);
        return 0;
    }
    case 92: case 93: case 94: case 260: { /* chown family */
        int dirfd = (nr == 260) ? (int)a0 : AT_FDCWD;
        u64 upath = (nr == 260) ? a1 : (nr == 93 ? 0 : a0);
        if (nr == 93) { /* fchown */
            struct file *f = fd_get((int)a0);
            if (!f) return -EBADF;
            f->inode->uid = (u32)a1; f->inode->gid = (u32)a2;
            return 0;
        }
        int err = 0;
        struct inode *start = start_inode(dirfd, &err);
        if (!start) return err;
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(upath, path);
        if (r < 0) { kfree(path); return r; }
        struct inode *ino = vfs_lookup(start, path, nr != 94, &err);
        kfree(path);
        if (!ino) return err;
        if (nr == 260 || nr == 92 || nr == 94) { ino->uid = (u32)a1; ino->gid = (u32)a2; }
        inode_deref(ino);
        return 0;
    }
    case 76: { /* truncate */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        int err = 0;
        struct inode *ino = vfs_lookup(current->cwd, path, 1, &err);
        kfree(path);
        if (!ino) return err;
        ret = vfs_truncate(ino, a1);
        inode_deref(ino);
        return ret;
    }
    case 77: { /* ftruncate */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        return vfs_truncate(f->inode, a1);
    }
    case 285: { /* fallocate */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (a1 != 0) return -EOPNOTSUPP;
        if (!S_ISREG(f->inode->mode)) return -ENODEV;
        if (a2 + a3 > f->inode->size) vfs_truncate(f->inode, a2 + a3);
        return 0;
    }
    case 132: case 261: { /* utime / futimesat (old) */ return 0; }
    case 280: { /* utimensat */
        return sys_utimensat((int)a0, a1, a2, (int)a3);
    }
    case 165: { /* mount */
        path = kmalloc(PATH_MAX); path2 = kmalloc(64);
        if (!path || !path2) { kfree(path); kfree(path2); return -ENOMEM; }
        int r = copy_path(a1, path);
        if (r < 0) { kfree(path); kfree(path2); return r; }
        r = copy_path(a2, path2);
        if (r < 0) { kfree(path); kfree(path2); return r; }
        ret = vfs_mount(path, path2, current->cwd);
        kfree(path); kfree(path2);
        return ret;
    }
    case 166: { /* umount2 */
        path = kmalloc(PATH_MAX);
        if (!path) return -ENOMEM;
        int r = copy_path(a0, path);
        if (r < 0) { kfree(path); return r; }
        int err = 0;
        struct inode *ino = vfs_lookup_nofollow(current->cwd, path, &err);
        kfree(path);
        if (!ino) return err;
        ret = vfs_umount(ino);
        inode_deref(ino);
        return ret;
    }
    case 41: { /* socket */
        int type = (int)a1;
        int nonblock = (type & 0x800) != 0;
        int cloexec = (type & 0x80000) != 0;
        int base = type & 0xf;
        struct file *f = NULL;
        int r = socket_create(&f, (int)a0, base, (int)a2, nonblock);
        if (r < 0) return r;
        int fd = fd_install(f, cloexec);
        if (fd < 0) { file_deref(f); return fd; }
        return fd;
    }
    case 53: /* socketpair */ return -EAFNOSUPPORT;
    case 42: { /* connect */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        if ((int)a2 <= 0 || (int)a2 > 128) return -EINVAL;
        return socket_connect_user(f, a1, (int)a2);
    }
    case 43: { /* accept */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_accept_user(f, a1, a2, (int)a3);
    }
    case 49: { /* bind */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        if ((int)a2 <= 0 || (int)a2 > 128) return -EINVAL;
        return socket_bind_user(f, a1, (int)a2);
    }
    case 50: { /* listen */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_listen_file(f, (int)a1);
    }
    case 44: { /* sendto */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_sendto_user(f, a1, (size_t)a2, (int)a3, a4, (int)a5);
    }
    case 45: { /* recvfrom */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_recvfrom_user(f, a1, (size_t)a2, (int)a3, a4, a5);
    }
    case 46: { /* sendmsg */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_sendmsg_user(f, a1, (int)a2);
    }
    case 47: { /* recvmsg */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_recvmsg_user(f, a1, (int)a2);
    }
    case 48: { /* shutdown */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_shutdown_file(f, (int)a1);
    }
    case 51: { /* getsockname */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_getname_user(f, a1, a2, 0);
    }
    case 52: { /* getpeername */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_getname_user(f, a1, a2, 1);
    }
    case 54: { /* setsockopt */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_setsockopt_file(f, (int)a1, (int)a2, a3, (int)a4);
    }
    case 55: { /* getsockopt */
        struct file *f = fd_get((int)a0);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        return socket_getsockopt_file(f, (int)a1, (int)a2, a3, a4);
    }
    case 307: { /* sendmmsg */
        int fd = (int)a0;
        struct file *f = fd_get(fd);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        unsigned int vlen = (unsigned int)a2;
        if (vlen > 32) vlen = 32;
        int sent = 0;
        for (unsigned int i = 0; i < vlen; i++) {
            u64 ent = a1 + (u64)i * 64;
            int r = socket_sendmsg_user(f, ent, (int)a3);
            if (r < 0) {
                if (sent == 0) return r;
                break;
            }
            u32 mlen = (u32)r;
            if (copy_to_user((void *)(ent + 56), &mlen, sizeof(mlen)) < 0) return sent ? sent : -EFAULT;
            sent++;
        }
        return sent;
    }
    case 299: { /* recvmmsg */
        int fd = (int)a0;
        struct file *f = fd_get(fd);
        if (!f) return -EBADF;
        if (!socket_is(f)) return -ENOTSOCK;
        unsigned int vlen = (unsigned int)a2;
        if (vlen > 32) vlen = 32;
        int got = 0;
        for (unsigned int i = 0; i < vlen; i++) {
            u64 ent = a1 + (u64)i * 64;
            int r = socket_recvmsg_user(f, ent, (int)a3);
            if (r < 0) {
                if (got == 0) return r;
                break;
            }
            u32 mlen = (u32)r;
            if (copy_to_user((void *)(ent + 56), &mlen, sizeof(mlen)) < 0) return got ? got : -EFAULT;
            got++;
        }
        return got;
    }
    case 161: return 0; /* chroot (ignored) */
    default:
        return -ENOSYS;
    }
    return ret;
}
