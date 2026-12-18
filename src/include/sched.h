#ifndef TINYOS_SCHED_H
#define TINYOS_SCHED_H

#include "types.h"
#include "cpu.h"
#include "signal.h"

#define HZ 100
#define NR_FD 128
#define KSTACK_PAGES 4
#define KSTACK_SIZE  (KSTACK_PAGES * PAGE_SIZE)
#define TASK_STRUCT_PAGES 2

struct mm;
struct inode;
struct file;
struct tty;

struct context {
    u64 rsp;
};

enum task_state {
    TASK_RUNNABLE = 0,
    TASK_RUNNING,
    TASK_SLEEPING,
    TASK_ZOMBIE,
    TASK_STOPPED,
};

struct fdtable {
    struct file *files[NR_FD];
    u8 fd_flags[NR_FD];
    int refcount;
};

struct sighand {
    struct ksigaction actions[NSIG];
    int refcount;
};

#define NR_POSIX_TIMERS 8
struct posix_timer {
    int used;
    int signo;
    u64 next_tick;
    u64 interval;
};

struct task {
    struct context ctx;
    u64 kstack;
    u64 kstack_top;

    int pid;
    int tgid;
    int ppid;
    int pgrp;
    int sid;
    int state;
    int exit_code;
    int is_idle;
    int stop_sig;
    int stop_reported;
    int continued_flag;

    struct mm *mm;
    struct inode *cwd;
    struct fdtable *fdtab;
    struct sighand *sigacts;
    struct tty *tty;

    char comm[16];
    u64 fs_base;
    u64 gs_base;

    u64 clear_child_tid;
    u64 robust_list;

    u64 sig_pending;
    u64 sig_blocked;
    u64 sig_saved_mask;
    int sig_saved_valid;
    u64 sig_fault_addr;
    int sig_fault_code;

    void *wait_chan;
    u64 wake_tick;
    int sleep_intr;
    u64 alarm_tick;
    u64 alarm_interval;
    struct posix_timer ptimers[NR_POSIX_TIMERS];

    u64 futex_addr;
    u64 start_tick;
    u64 min_flt;

    u32 umask;

    char *exe_path;
    char cmdline[256];
    int cmdline_len;

    struct fpu_state fpu;
    struct task *next;
};

extern struct task *current;
extern struct task idle_task;
extern volatile u64 jiffies;
extern volatile int need_resched;
extern u64 boot_epoch;

void sched_init(void);
void task_list_add(struct task *t);
void task_list_remove(struct task *t);
struct task *task_find(int pid);
void schedule(void);
void sched_tick(void);
void wakeup(void *chan);
int sleep_on(void *chan, u64 deadline_tick, int interruptible);
void msleep(u64 ticks);
u64 get_ticks(void);
void task_set_mm(struct task *t, struct mm *mm);
void set_need_resched(void);

/* process lifecycle (proc.c) */
struct task *task_alloc(void);
void do_exit(int status) NORETURN;
void do_exit_group(int status) NORETURN;
int do_fork(struct trapframe *tf, u64 flags, u64 stack, u64 ptid, u64 ctid, u64 tls);
int do_clone3(struct trapframe *tf, u64 uargs, u64 size);
int do_execve(struct trapframe *tf, const char *path, char *const *argv, char *const *envp);
int kernel_exec_init(const char *path, char *const argv[], char *const envp[]);
void task_free(struct task *t);
void wake_parent(struct task *t);
struct fdtable *fdtable_alloc(void);
void fdtable_ref(struct fdtable *ft);
void fdtable_unref(struct fdtable *ft);
struct fdtable *fdtable_clone(struct fdtable *src);
struct sighand *sighand_alloc(void);
void sighand_ref(struct sighand *sh);
void sighand_unref(struct sighand *sh);

#endif
