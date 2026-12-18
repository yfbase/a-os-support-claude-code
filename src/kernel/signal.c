#include "signal.h"
#include "sched.h"
#include "mm.h"
#include "string.h"
#include "x86.h"
#include "errno.h"
#include "printk.h"

#define SIGFRAME_MAGIC 0x53494746524D4531UL
#define UC_GREGS_OFF   40
#define UC_SIGMASK_OFF 296
#define UC_SIZE        968
#define INFO_SIZE      128

/* Layout matches Linux x86_64 rt_sigframe (without fpstate after it). */
struct sigframe {
    u64 pretcode;
    u8 uc[UC_SIZE];
    u8 info[INFO_SIZE];
    u64 magic;
};

static int sigbit(int sig) { return sig - 1; }

static int default_action(int sig)
{
    switch (sig) {
    case SIGCHLD: case SIGURG: case SIGWINCH: case SIGCONT:
        return 0; /* ignore */
    case SIGSTOP: case SIGTSTP: case SIGTTIN: case SIGTTOU:
        return 2; /* stop */
    default:
        return 1; /* terminate */
    }
}

static int is_ignored(struct task *t, int sig)
{
    if (sig == SIGKILL || sig == SIGSTOP) return 0;
    void *h = t->sigacts->actions[sig - 1].handler;
    if (h == SIG_IGN) return 1;
    if (h == SIG_DFL && default_action(sig) == 0) return 1;
    return 0;
}

int signal_pending(struct task *t)
{
    u64 pending = t->sig_pending & ~t->sig_blocked;
    if (t->sig_pending & (1UL << sigbit(SIGKILL))) return 1;
    for (int sig = 1; sig < NSIG; sig++) {
        if ((pending & (1UL << sigbit(sig))) && !is_ignored(t, sig))
            return 1;
    }
    return 0;
}

void signal_wake_if_pending(struct task *t)
{
    if (t->state == TASK_SLEEPING && t->sleep_intr && signal_pending(t)) {
        t->state = TASK_RUNNABLE;
        t->wake_tick = 0;
        need_resched = 1;
    }
}

int send_signal(struct task *t, int sig)
{
    if (!t || sig <= 0 || sig >= NSIG) return -EINVAL;
    if (t->state == TASK_ZOMBIE) return 0;
    u64 bit = 1UL << sigbit(sig);

    if (sig == SIGCONT) {
        t->sig_pending &= ~((1UL << sigbit(SIGSTOP)) | (1UL << sigbit(SIGTSTP)) |
                            (1UL << sigbit(SIGTTIN)) | (1UL << sigbit(SIGTTOU)));
        if (t->state == TASK_STOPPED) {
            t->state = TASK_RUNNABLE;
            need_resched = 1;
        }
    }
    if (sig == SIGKILL) {
        t->sig_pending |= bit;
        if (t->state == TASK_SLEEPING || t->state == TASK_STOPPED) {
            t->state = TASK_RUNNABLE;
            t->wake_tick = 0;
            need_resched = 1;
        }
        return 0;
    }
    if (t->sig_blocked & bit) {
        t->sig_pending |= bit;
        return 0;
    }
    if (sig == SIGSTOP) {
        t->sig_pending |= bit;
        if (t->state == TASK_SLEEPING && t->sleep_intr) {
            t->state = TASK_RUNNABLE;
            t->wake_tick = 0;
            need_resched = 1;
        }
        return 0;
    }
    if (is_ignored(t, sig)) {
        t->sig_pending |= bit;
        return 0;
    }
    t->sig_pending |= bit;
    if (t->state == TASK_SLEEPING && t->sleep_intr) {
        t->state = TASK_RUNNABLE;
        t->wake_tick = 0;
        need_resched = 1;
    }
    return 0;
}

int send_signal_pgrp(int pgrp, int sig)
{
    if (pgrp <= 0) return -ESRCH;
    int n = 0;
    struct task *t = idle_task.next;
    while (t && t != &idle_task) {
        if (t->pgrp == pgrp && t->pid > 0) {
            send_signal(t, sig);
            n++;
        }
        t = t->next;
    }
    return n ? 0 : -ESRCH;
}

void sig_init_task(struct task *t)
{
    t->sig_pending = 0;
    t->sig_blocked = 0;
    t->sig_saved_mask = 0;
    t->sig_saved_valid = 0;
    t->sig_fault_addr = 0;
    t->sig_fault_code = 0;
    t->stop_sig = 0;
    t->stop_reported = 0;
    t->continued_flag = 0;
}

static void notify_parent(struct task *t, int stop)
{
    struct task *p = task_find(t->ppid);
    if (!p) return;
    if (stop) {
        int sig = t->stop_sig;
        t->stop_sig = 0;
        t->stop_reported = 0;
        /* Send SIGCHLD unless parent asked not to be told about stops. */
        struct ksigaction *sa = &p->sigacts->actions[SIGCHLD - 1];
        if (!(sa->flags & SA_NOCLDSTOP)) send_signal(p, SIGCHLD);
        wakeup(p);
        (void)sig;
    } else {
        send_signal(p, SIGCHLD);
        wakeup(p);
    }
}

static void stop_current(int sig)
{
    current->stop_sig = sig;
    current->stop_reported = 0;
    current->continued_flag = 0;
    current->state = TASK_STOPPED;
    notify_parent(current, 1);
    while (current->state == TASK_STOPPED) {
        schedule();
    }
    if (current->state != TASK_ZOMBIE) {
        current->continued_flag = 1;
        notify_parent(current, 0);
    }
}

int take_stop_signal(struct task *t)
{
    if (!t) return 0;
    u64 pending = t->sig_pending & ~t->sig_blocked;
    int sigs[4] = { SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU };
    for (int i = 0; i < 4; i++) {
        int s = sigs[i];
        if ((pending & (1UL << sigbit(s))) && t->sigacts->actions[s - 1].handler == SIG_DFL) {
            t->sig_pending &= ~(1UL << sigbit(s));
            return s;
        }
    }
    return 0;
}

void stop_current_signal(int sig)
{
    stop_current(sig);
}

int do_sigreturn(struct trapframe *tf)
{
    struct sigframe frame;
    u64 base = tf->rsp - 8;
    if (copy_from_user(&frame, (const void *)base, sizeof(frame)) < 0 ||
        frame.magic != SIGFRAME_MAGIC) {
        do_exit_group(SIGSEGV);
    }
    u64 mask = 0;
    memcpy(&mask, frame.uc + UC_SIGMASK_OFF, sizeof(mask));
    current->sig_blocked = mask & ~((1UL << sigbit(SIGKILL)) | (1UL << sigbit(SIGSTOP)));
    const u64 *g = (const u64 *)(frame.uc + UC_GREGS_OFF);
    tf->r8 = g[0]; tf->r9 = g[1]; tf->r10 = g[2]; tf->r11 = g[3];
    tf->r12 = g[4]; tf->r13 = g[5]; tf->r14 = g[6]; tf->r15 = g[7];
    tf->rdi = g[8]; tf->rsi = g[9]; tf->rbp = g[10]; tf->rbx = g[11];
    tf->rdx = g[12]; tf->rax = g[13]; tf->rcx = g[14]; tf->rsp = g[15];
    tf->rip = g[16]; tf->rflags = g[17];
    tf->cs = 0x23; tf->ss = 0x1B;
    return 0;
}

void deliver_signals(struct trapframe *tf)
{
    if (!current || current->is_idle || !current->mm) return;
    if (!(tf->cs & 3)) return;

    u64 restore_mask = 0;
    int had_saved = 0, delivered = 0;
    if (current->sig_saved_valid) {
        had_saved = 1;
        restore_mask = current->sig_saved_mask;
        current->sig_saved_valid = 0;
    }
    for (;;) {
        u64 pending = current->sig_pending & ~current->sig_blocked;
        if (current->sig_pending & (1UL << sigbit(SIGKILL))) pending |= 1UL << sigbit(SIGKILL);
        if (!pending) break;

        int sig = 1;
        while (sig < NSIG && !(pending & (1UL << sigbit(sig)))) sig++;
        if (sig >= NSIG) break;
        current->sig_pending &= ~(1UL << sigbit(sig));

        struct ksigaction *sa = &current->sigacts->actions[sig - 1];
        void *handler = sa->handler;

        if (sig == SIGKILL) do_exit_group(SIGKILL);
        if (handler == SIG_IGN) continue;
        if (handler == SIG_DFL) {
            int act = default_action(sig);
            if (act == 0) continue;
            if (act == 2) { stop_current(sig); continue; }
            do_exit_group(sig);
        }

        if (!(sa->flags & SA_RESTORER) || !sa->restorer) {
            /* Without a restorer we cannot resume after the handler returns. */
            do_exit_group(sig);
        }

        /* Build a Linux-compatible rt_sigframe on the user stack. */
        u64 sp = tf->rsp;
        u64 fsize = sizeof(struct sigframe);
        if (sp < fsize + 0x1000) do_exit_group(SIGSEGV);
        u64 base = (sp - fsize) & ~0xFUL;
        base -= 8; /* handler must see rsp % 16 == 8 at entry, like a call */
        if (base < 0x1000) do_exit_group(SIGSEGV);

        struct sigframe frame;
        memset(&frame, 0, sizeof(frame));
        frame.pretcode = (u64)sa->restorer;
        frame.magic = SIGFRAME_MAGIC;

        u8 *uc = frame.uc;
        u64 *g = (u64 *)(uc + UC_GREGS_OFF);
        g[0] = tf->r8;  g[1] = tf->r9;  g[2] = tf->r10; g[3] = tf->r11;
        g[4] = tf->r12; g[5] = tf->r13; g[6] = tf->r14; g[7] = tf->r15;
        g[8] = tf->rdi; g[9] = tf->rsi; g[10] = tf->rbp; g[11] = tf->rbx;
        g[12] = tf->rdx; g[13] = tf->rax; g[14] = tf->rcx; g[15] = tf->rsp;
        g[16] = tf->rip; g[17] = tf->rflags;
        g[18] = (tf->cs & 0xffff) | ((tf->ss & 0xffff) << 16);
        g[19] = tf->error; g[20] = tf->vector; g[21] = 0; g[22] = 0;

        u64 saved_mask = (!delivered && had_saved) ? restore_mask : current->sig_blocked;
        memcpy(uc + UC_SIGMASK_OFF, &saved_mask, sizeof(saved_mask));

        int si_code = SI_USER;
        u64 si_addr = 0;
        if (sig == SIGSEGV || sig == SIGBUS) {
            si_addr = current->sig_fault_addr;
            si_code = current->sig_fault_code ? current->sig_fault_code
                                              : (sig == SIGSEGV ? 1 : 2);
            g[22] = si_addr;
        }
        s32 si_signo = sig, si_errno = 0;
        memcpy(frame.info + 0, &si_signo, 4);
        memcpy(frame.info + 4, &si_errno, 4);
        memcpy(frame.info + 8, &si_code, 4);
        if (sig == SIGSEGV || sig == SIGBUS) {
            memcpy(frame.info + 16, &si_addr, 8);
        } else {
            s32 spid = current->pid;
            u32 suid = 0;
            memcpy(frame.info + 16, &spid, 4);
            memcpy(frame.info + 20, &suid, 4);
        }

        if (copy_to_user((void *)base, &frame, sizeof(frame)) < 0) {
            do_exit_group(SIGSEGV);
        }

        u64 newmask = current->sig_blocked | sa->mask;
        if (!(sa->flags & SA_NODEFER)) newmask |= 1UL << sigbit(sig);
        newmask &= ~((1UL << sigbit(SIGKILL)) | (1UL << sigbit(SIGSTOP)));
        current->sig_blocked = newmask;
        if (sa->flags & SA_RESETHAND) sa->handler = SIG_DFL;

        tf->rdi = (u64)sig;
        tf->rsi = base + 8 + UC_SIZE;
        tf->rdx = base + 8;
        tf->rip = (u64)handler;
        tf->rsp = base;
        tf->rflags &= ~(0x400UL | 0x100UL); /* clear DF and TF */
        tf->cs = 0x23;
        tf->ss = 0x1B;
        delivered = 1;
    }
    if (had_saved && !delivered) current->sig_blocked = restore_mask;
}
