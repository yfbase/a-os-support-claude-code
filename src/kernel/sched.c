#include "sched.h"
#include "mm.h"
#include "signal.h"
#include "x86.h"
#include "string.h"
#include "printk.h"
#include "time.h"
#include "errno.h"

struct task *current;
struct task idle_task;
volatile u64 jiffies;
volatile int need_resched;
u64 boot_epoch;

void sched_init(void)
{
    memset(&idle_task, 0, sizeof(idle_task));
    idle_task.pid = 0;
    idle_task.is_idle = 1;
    idle_task.state = TASK_RUNNING;
    idle_task.kstack = (u64)boot_stack_top - 16384;
    idle_task.kstack_top = (u64)&boot_stack_top;
    idle_task.next = &idle_task;
    current = &idle_task;
    fpu_init_state(&idle_task.fpu);
    jiffies = 0;
    need_resched = 0;
}

void task_list_add(struct task *t)
{
    struct task *p = &idle_task;
    while (p->next != &idle_task) p = p->next;
    p->next = t;
    t->next = &idle_task;
}

void task_list_remove(struct task *t)
{
    if (t == &idle_task) return;
    struct task *p = &idle_task;
    while (p->next != &idle_task && p->next != t) p = p->next;
    if (p->next == t) p->next = t->next;
    t->next = NULL;
}

struct task *task_find(int pid)
{
    struct task *t = idle_task.next;
    while (t && t != &idle_task) {
        if (t->pid == pid) return t;
        t = t->next;
    }
    return NULL;
}

void schedule(void)
{
    u64 flags = irq_save();
    struct task *prev = current;
    if (prev->state == TASK_RUNNING) prev->state = TASK_RUNNABLE;

    struct task *next = NULL;
    struct task *cand = prev->next ? prev->next : &idle_task;
    while (cand != prev) {
        if (!cand->is_idle && cand->state == TASK_RUNNABLE) { next = cand; break; }
        cand = cand->next ? cand->next : &idle_task;
    }
    if (!next) {
        if (prev->state == TASK_RUNNABLE) next = prev;
        else next = &idle_task;
    }
    need_resched = 0;
    if (next == prev) {
        prev->state = TASK_RUNNING;
        irq_restore(flags);
        return;
    }

    next->state = TASK_RUNNING;

    /* Save user FS/GS bases of the outgoing task (currently in MSRs). */
    prev->fs_base = rdmsr(MSR_FS_BASE);
    prev->gs_base = rdmsr(MSR_KERNEL_GS_BASE);

    current = next;
    u64 pml4 = next->is_idle ? kernel_pml4_phys : next->mm->pml4_phys;
    write_cr3(pml4);
    tss_set_rsp0(next->kstack_top);
    syscall_kstack = next->kstack_top;
    wrmsr(MSR_FS_BASE, next->fs_base);
    wrmsr(MSR_KERNEL_GS_BASE, next->gs_base);

    fpu_save(&prev->fpu);
    fpu_restore(&next->fpu);

    switch_context(&prev->ctx.rsp, &next->ctx.rsp);
    irq_restore(flags);
}

void sched_tick(void)
{
    jiffies++;
    struct task *t = idle_task.next;
    while (t && t != &idle_task) {
        if (t->state == TASK_SLEEPING && t->wake_tick && jiffies >= t->wake_tick) {
            t->wake_tick = 0;
            t->state = TASK_RUNNABLE;
        }
        if (t->alarm_tick && jiffies >= t->alarm_tick) {
            t->alarm_tick = t->alarm_interval ? jiffies + t->alarm_interval : 0;
            send_signal(t, SIGALRM);
        }
        for (int i = 0; i < NR_POSIX_TIMERS; i++) {
            struct posix_timer *pt = &t->ptimers[i];
            if (!pt->used || !pt->next_tick || jiffies < pt->next_tick)
                continue;
            pt->next_tick = pt->interval ? pt->next_tick + pt->interval : 0;
            if (pt->next_tick && pt->next_tick <= jiffies)
                pt->next_tick = jiffies + pt->interval;
            if (pt->signo > 0 && pt->signo < NSIG)
                send_signal(t, pt->signo);
        }
        t = t->next;
    }
    need_resched = 1;
}

void wakeup(void *chan)
{
    struct task *t = idle_task.next;
    int woke = 0;
    while (t && t != &idle_task) {
        if (t->state == TASK_SLEEPING && t->wait_chan == chan) {
            t->wait_chan = NULL;
            t->wake_tick = 0;
            t->state = TASK_RUNNABLE;
            woke = 1;
        }
        t = t->next;
    }
    if (woke) need_resched = 1;
}

int sleep_on(void *chan, u64 deadline_tick, int interruptible)
{
    u64 flags = irq_save();
    if (interruptible && signal_pending(current)) {
        irq_restore(flags);
        return -EINTR;
    }
    current->wait_chan = chan;
    current->wake_tick = deadline_tick;
    current->sleep_intr = interruptible;
    current->state = TASK_SLEEPING;
    schedule();
    current->wait_chan = NULL;
    current->wake_tick = 0;
    irq_restore(flags);
    if (interruptible && signal_pending(current)) return -EINTR;
    return 0;
}

void msleep(u64 ticks)
{
    if (!ticks) { schedule(); return; }
    sleep_on((void *)&idle_task, jiffies + ticks, 1);
}

u64 get_ticks(void) { return jiffies; }

void set_need_resched(void) { need_resched = 1; }

void task_set_mm(struct task *t, struct mm *mm)
{
    t->mm = mm;
}
