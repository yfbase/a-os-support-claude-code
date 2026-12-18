#include "sched.h"
#include "mm.h"
#include "fs.h"
#include "elf.h"
#include "tty.h"
#include "signal.h"
#include "x86.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "printk.h"

#define CLONE_VM             0x00000100
#define CLONE_FS             0x00000200
#define CLONE_FILES          0x00000400
#define CLONE_SIGHAND        0x00000800
#define CLONE_VFORK          0x00004000
#define CLONE_THREAD         0x00010000
#define CLONE_SETTLS         0x00080000
#define CLONE_PARENT_SETTID  0x00100000
#define CLONE_CHILD_CLEARTID 0x00200000
#define CLONE_CHILD_SETTID   0x01000000

static int next_pid = 1;

struct fdtable *fdtable_alloc(void)
{
    struct fdtable *ft = kzalloc(sizeof(*ft));
    if (ft) ft->refcount = 1;
    return ft;
}

void fdtable_ref(struct fdtable *ft)
{
    if (ft) ft->refcount++;
}

void fdtable_unref(struct fdtable *ft)
{
    if (!ft) return;
    if (--ft->refcount > 0) return;
    for (int i = 0; i < NR_FD; i++)
        if (ft->files[i]) file_deref(ft->files[i]);
    kfree(ft);
}

struct fdtable *fdtable_clone(struct fdtable *src)
{
    struct fdtable *ft = fdtable_alloc();
    if (!ft) return NULL;
    for (int i = 0; i < NR_FD; i++) {
        ft->files[i] = src->files[i];
        if (ft->files[i]) file_ref(ft->files[i]);
        ft->fd_flags[i] = src->fd_flags[i];
    }
    return ft;
}

struct sighand *sighand_alloc(void)
{
    struct sighand *sh = kzalloc(sizeof(*sh));
    if (sh) sh->refcount = 1;
    return sh;
}

void sighand_ref(struct sighand *sh)
{
    if (sh) sh->refcount++;
}

void sighand_unref(struct sighand *sh)
{
    if (!sh) return;
    if (--sh->refcount > 0) return;
    kfree(sh);
}

struct task *task_alloc(void)
{
    u64 tpa = pmm_alloc_pages(TASK_STRUCT_PAGES);
    u64 kpa = pmm_alloc_pages(KSTACK_PAGES);
    if (!tpa || !kpa) {
        if (tpa) pmm_free_pages(tpa, TASK_STRUCT_PAGES);
        if (kpa) pmm_free_pages(kpa, KSTACK_PAGES);
        return NULL;
    }
    struct task *t = phys_to_virt(tpa);
    t->kstack = (u64)phys_to_virt(kpa);
    t->kstack_top = t->kstack + KSTACK_SIZE;
    fpu_init_state(&t->fpu);
    sig_init_task(t);
    memset(t->ptimers, 0, sizeof(t->ptimers));
    return t;
}

void task_free(struct task *t)
{
    if (!t || t->is_idle) return;
    kfree(t->exe_path);
    t->exe_path = NULL;
    pmm_free_pages(virt_to_phys((void *)t->kstack), KSTACK_PAGES);
    pmm_free_pages(virt_to_phys(t), TASK_STRUCT_PAGES);
}

/* ---------------- user memory writes into a target mm ---------------- */
static int mm_write(struct mm *mm, u64 va, const void *src, size_t n)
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

static int mm_write_u64(struct mm *mm, u64 va, u64 val)
{
    return mm_write(mm, va, &val, sizeof(val));
}

/* ---------------- auxiliary vector / stack ---------------- */
#define AT_NULL     0
#define AT_PHDR     3
#define AT_PHENT    4
#define AT_PHNUM    5
#define AT_PAGESZ   6
#define AT_BASE     7
#define AT_FLAGS    8
#define AT_ENTRY    9
#define AT_UID      11
#define AT_EUID     12
#define AT_GID      13
#define AT_EGID     14
#define AT_PLATFORM 15
#define AT_HWCAP    16
#define AT_CLKTCK   17
#define AT_SECURE   23
#define AT_RANDOM   25
#define AT_EXECFN   31

static int push_bytes(struct mm *mm, u64 *sp, const void *data, size_t len)
{
    u64 nsp = ALIGN_DOWN(*sp - len, 16);
    if (nsp < USER_STACK_TOP - USER_STACK_SIZE) return -E2BIG;
    *sp = nsp;
    return mm_write(mm, nsp, data, len);
}

static int push_string(struct mm *mm, u64 *sp, const char *s, u64 *out)
{
    size_t len = strlen(s) + 1;
    u64 nsp = *sp - len;
    if (nsp < USER_STACK_TOP - USER_STACK_SIZE) return -E2BIG;
    *sp = nsp;
    *out = nsp;
    return mm_write(mm, nsp, s, len);
}

static int setup_stack(struct mm *mm, struct elf_info *ei, char **argv, int argc,
                       char **envp, int envc, const char *execfn, struct trapframe *tf)
{
    if (mm_add_vma(mm, USER_STACK_TOP - USER_STACK_SIZE, USER_STACK_TOP,
                   PROT_READ | PROT_WRITE, 1, NULL, 0) < 0)
        return -ENOMEM;

    u64 sp = USER_STACK_TOP;
    u64 env_ptrs[64], argv_ptrs[64];
    if (argc > 63) argc = 63;
    if (envc > 63) envc = 63;
    for (int i = envc - 1; i >= 0; i--) {
        if (push_string(mm, &sp, envp[i], &env_ptrs[i]) < 0) return -E2BIG;
    }
    for (int i = argc - 1; i >= 0; i--) {
        if (push_string(mm, &sp, argv[i], &argv_ptrs[i]) < 0) return -E2BIG;
    }
    u64 random_ptr, platform_ptr, execfn_ptr;
    u8 rnd[16];
    for (int i = 0; i < 16; i += 8) { u64 v = random_u64(); memcpy(rnd + i, &v, 8); }
    if (push_bytes(mm, &sp, rnd, sizeof(rnd)) < 0) return -E2BIG;
    random_ptr = sp;
    if (push_string(mm, &sp, "x86_64", &platform_ptr) < 0) return -E2BIG;
    if (push_string(mm, &sp, execfn ? execfn : (argc ? argv[0] : "/init"), &execfn_ptr) < 0)
        return -E2BIG;

    /* argc + argv[] + NULL + envp[] + NULL + 18 auxv pairs */
    u64 nq = 1 + (u64)(argc + 1) + 1 + (u64)(envc + 1) + 1 + 18 * 2;
    u64 base = ALIGN_DOWN(sp - nq * 8, 16);
    if (base < USER_STACK_TOP - USER_STACK_SIZE) return -E2BIG;

    u64 p = base;
    u64 val = (u64)argc;
    if (mm_write_u64(mm, p, val) < 0) return -EFAULT; p += 8;
    for (int i = 0; i < argc; i++) { if (mm_write_u64(mm, p, argv_ptrs[i]) < 0) return -EFAULT; p += 8; }
    if (mm_write_u64(mm, p, 0) < 0) return -EFAULT; p += 8;
    for (int i = 0; i < envc; i++) { if (mm_write_u64(mm, p, env_ptrs[i]) < 0) return -EFAULT; p += 8; }
    if (mm_write_u64(mm, p, 0) < 0) return -EFAULT; p += 8;

    struct { u64 k, v; } auxv[18] = {
        { AT_PHDR, ei->phdr }, { AT_PHENT, ei->phent }, { AT_PHNUM, ei->phnum },
        { AT_PAGESZ, PAGE_SIZE }, { AT_BASE, ei->interp_base }, { AT_FLAGS, 0 }, { AT_ENTRY, ei->entry },
        { AT_UID, 0 }, { AT_EUID, 0 }, { AT_GID, 0 }, { AT_EGID, 0 },
        { AT_PLATFORM, platform_ptr }, { AT_HWCAP, 0 }, { AT_CLKTCK, HZ },
        { AT_SECURE, 0 }, { AT_RANDOM, random_ptr }, { AT_EXECFN, execfn_ptr },
        { AT_NULL, 0 },
    };
    for (int i = 0; i < 18; i++) {
        if (mm_write_u64(mm, p, auxv[i].k) < 0) return -EFAULT; p += 8;
        if (mm_write_u64(mm, p, auxv[i].v) < 0) return -EFAULT; p += 8;
    }

    memset(tf, 0, sizeof(*tf));
    tf->rip = ei->start ? ei->start : ei->entry;
    tf->rsp = base;
    tf->rflags = 0x202;
    tf->cs = 0x23;
    tf->ss = 0x1B;
    return 0;
}

/* Build the executable image in @mm. Handles #! scripts. */
static int load_exec(struct mm *mm, const char *path, struct inode *inode,
                     char **argv_in, int argc_in, char **envp, int envc,
                     struct trapframe *tf)
{
    struct elf_info ei;
    char *final_argv[64];
    int final_argc = 0;
    char interp[256], optarg[256];
    memset(interp, 0, sizeof(interp));
    memset(optarg, 0, sizeof(optarg));

    if (S_ISDIR(inode->mode)) return -EACCES;
    char head[258];
    memset(head, 0, sizeof(head));
    if (inode->size >= 2) {
        size_t n = MIN((size_t)256, (size_t)inode->size);
        if (inode->ops->read(inode, 0, head, n) < 0) return -EIO;
        head[n] = 0;
    }

    if (head[0] == '#' && head[1] == '!') {
        char *p = head + 2;
        while (*p == ' ' || *p == '\t') p++;
        size_t ilen = 0;
        while (*p && *p != ' ' && *p != '\t' && *p != '\n' && *p != '\r') {
            if (ilen + 1 < sizeof(interp)) interp[ilen++] = *p;
            p++;
        }
        interp[ilen] = 0;
        while (*p == ' ' || *p == '\t') p++;
        size_t olen = 0;
        while (*p && *p != '\n' && *p != '\r') {
            if (olen + 1 < sizeof(optarg)) optarg[olen++] = *p;
            p++;
        }
        while (olen > 0 && (optarg[olen - 1] == ' ' || optarg[olen - 1] == '\t')) olen--;
        optarg[olen] = 0;
        if (ilen == 0) return -ENOEXEC;

        int err = 0;
        struct inode *ii = vfs_lookup(vfs_root_inode(), interp, 1, &err);
        if (!ii) return err ? err : -ENOENT;
        int r = elf_load(mm, ii, &ei);
        inode_deref(ii);
        if (r < 0) return r;

        final_argv[final_argc++] = interp;
        if (olen > 0) final_argv[final_argc++] = optarg;
        final_argv[final_argc++] = (char *)path;
        for (int i = 1; i < argc_in && final_argc < 63; i++) final_argv[final_argc++] = argv_in[i];
    } else {
        int r = elf_load(mm, inode, &ei);
        if (r < 0) return r;
        for (int i = 0; i < argc_in && final_argc < 63; i++) final_argv[final_argc++] = argv_in[i];
        if (final_argc == 0) final_argv[final_argc++] = (char *)path;
    }
    if (final_argc == 0) final_argv[final_argc++] = (char *)path;
    return setup_stack(mm, &ei, final_argv, final_argc, envp, envc, path, tf);
}

/* ---------------- execve ---------------- */
static void free_strv(char **v, int n)
{
    for (int i = 0; i < n; i++) kfree(v[i]);
}

static int copy_user_strv(u64 user_ptr, char **out, int *out_n, int max)
{
    int n = 0;
    if (user_ptr == 0) { *out_n = 0; return 0; }
    for (; n < max; n++) {
        u64 up = 0;
        if (copy_from_user(&up, (const void *)(user_ptr + (u64)n * 8), 8) < 0) goto fault;
        if (up == 0) break;
        char *s = kmalloc(PATH_MAX);
        if (!s) goto fault;
        int r = copy_str_from_user(s, (const char *)up, PATH_MAX);
        if (r < 0) { kfree(s); goto fault; }
        out[n] = s;
    }
    *out_n = n;
    return 0;
fault:
    free_strv(out, n);
    *out_n = 0;
    return -EFAULT;
}

static void set_comm_cmdline(struct task *t, const char *path, char **argv, int argc)
{
    const char *base = path;
    for (const char *p = path; *p; p++) if (*p == '/') base = p + 1;
    strncpy(t->comm, base, sizeof(t->comm) - 1);
    t->comm[sizeof(t->comm) - 1] = 0;
    kfree(t->exe_path);
    t->exe_path = kstrdup(path);
    int off = 0;
    for (int i = 0; i < argc && off < (int)sizeof(t->cmdline); i++) {
        int l = (int)strlen(argv[i]) + 1;
        if (off + l > (int)sizeof(t->cmdline)) l = (int)sizeof(t->cmdline) - off;
        memcpy(t->cmdline + off, argv[i], (size_t)l);
        off += l;
    }
    t->cmdline_len = off;
}

int do_execve(struct trapframe *tf, const char *path, char *const *argv_u, char *const *envp_u)
{
    char *kargv[64], *kenvp[64];
    int argc = 0, envc = 0;
    memset(kargv, 0, sizeof(kargv));
    memset(kenvp, 0, sizeof(kenvp));

    int err = 0;
    struct inode *inode = vfs_lookup(current->cwd, path, 1, &err);
    if (!inode) return err ? err : -ENOENT;
    if (S_ISDIR(inode->mode)) { inode_deref(inode); return -EACCES; }

    if (copy_user_strv((u64)argv_u, kargv, &argc, 63) < 0 ||
        copy_user_strv((u64)envp_u, kenvp, &envc, 63) < 0) {
        free_strv(kargv, argc); free_strv(kenvp, envc);
        inode_deref(inode);
        return -EFAULT;
    }

    struct mm *nm = mm_create();
    if (!nm) {
        free_strv(kargv, argc); free_strv(kenvp, envc); inode_deref(inode);
        return -ENOMEM;
    }
    struct trapframe newtf;
    int r = load_exec(nm, path, inode, kargv, argc, kenvp, envc, &newtf);
    if (r < 0) {
        mm_destroy(nm);
        free_strv(kargv, argc); free_strv(kenvp, envc); inode_deref(inode);
        return r;
    }

    /* Commit: close CLOEXEC descriptors, reset signals and TLS. */
    for (int fd = 0; fd < NR_FD; fd++) {
        if (current->fdtab->files[fd] && (current->fdtab->fd_flags[fd] & FD_CLOEXEC)) {
            file_deref(current->fdtab->files[fd]);
            current->fdtab->files[fd] = NULL;
        }
        current->fdtab->fd_flags[fd] &= ~FD_CLOEXEC;
    }
    for (int s = 0; s < NSIG; s++) {
        void *h = current->sigacts->actions[s].handler;
        if (h != SIG_DFL && h != SIG_IGN) current->sigacts->actions[s].handler = SIG_DFL;
    }
    current->sig_pending = 0;
    current->fs_base = 0;
    current->gs_base = 0;
    wrmsr(MSR_FS_BASE, 0);
    wrmsr(MSR_KERNEL_GS_BASE, 0);
    current->clear_child_tid = 0;

    struct mm *old = current->mm;
    current->mm = nm;
    write_cr3(nm->pml4_phys);
    mm_destroy(old);

    set_comm_cmdline(current, path, kargv, argc);
    *tf = newtf;
    free_strv(kargv, argc); free_strv(kenvp, envc);
    inode_deref(inode);
    return 0;
}

/* ---------------- initial process ---------------- */
int kernel_exec_init(const char *path, char *const argv[], char *const envp[])
{
    int err = 0;
    struct inode *inode = vfs_lookup(vfs_root_inode(), path, 1, &err);
    if (!inode) {
        kprintf("[kernel] cannot find init '%s' (%d)\n", path, err);
        return err ? err : -ENOENT;
    }
    struct inode *con = vfs_lookup(vfs_root_inode(), "/dev/console", 1, &err);
    if (!con) con = vfs_lookup(vfs_root_inode(), "/dev/ttyS0", 1, &err);
    if (!con) { inode_deref(inode); kprintf("[kernel] no console device in initramfs\n"); return -ENOENT; }

    struct task *t = task_alloc();
    if (!t) { inode_deref(inode); inode_deref(con); return -ENOMEM; }
    t->pid = next_pid++; /* 1 */
    t->tgid = t->pid;
    t->ppid = 0;
    t->pgrp = t->pid;
    t->sid = t->pid;
    t->umask = 0022;
    t->state = TASK_RUNNABLE;
    t->start_tick = jiffies;
    t->tty = &console_tty;
    console_tty.session = t->sid;
    console_tty.pgrp = t->pgrp;
    t->fdtab = fdtable_alloc();
    t->sigacts = sighand_alloc();
    if (!t->fdtab || !t->sigacts) { inode_deref(inode); inode_deref(con); return -ENOMEM; }

    t->cwd = vfs_root_inode();
    inode_ref(t->cwd);
    for (int fd = 0; fd < 3; fd++) {
        t->fdtab->files[fd] = file_alloc(con, O_RDWR);
    }
    inode_deref(con);

    struct mm *mm = mm_create();
    if (!mm) { inode_deref(inode); return -ENOMEM; }
    t->mm = mm;

    char *kargv[64]; int argc = 0;
    char *kenvp[64]; int envc = 0;
    while (argv && argv[argc] && argc < 63) { kargv[argc] = argv[argc]; argc++; }
    while (envp && envp[envc] && envc < 63) { kenvp[envc] = envp[envc]; envc++; }

    struct trapframe tf;
    int r = load_exec(mm, path, inode, kargv, argc, kenvp, envc, &tf);
    inode_deref(inode);
    if (r < 0) {
        kprintf("[kernel] failed to load init '%s': %d\n", path, r);
        mm_destroy(mm);
        return r;
    }
    set_comm_cmdline(t, path, kargv, argc);

    struct trapframe *tfp = (struct trapframe *)(t->kstack_top - sizeof(struct trapframe));
    *tfp = tf;
    u64 *sw = (u64 *)tfp - 7;
    for (int i = 0; i < 6; i++) sw[i] = 0;
    sw[6] = (u64)fork_ret;
    t->ctx.rsp = (u64)sw;

    task_list_add(t);
    return 0;
}

/* ---------------- fork / clone ---------------- */
static void reap_group_zombies(int tgid, int except_pid)
{
    struct task *t = idle_task.next;
    while (t && t != &idle_task) {
        struct task *next = t->next;
        if (!t->is_idle && t->tgid == tgid && t->pid != tgid &&
            t->pid != except_pid && t->state == TASK_ZOMBIE) {
            task_list_remove(t);
            task_free(t);
        }
        t = next;
    }
}

int do_fork(struct trapframe *tf, u64 flags, u64 stack, u64 ptid, u64 ctid, u64 tls)
{
    if (!current || !current->mm) return -EINVAL;
    struct task *parent = current;
    int is_thread = (flags & CLONE_THREAD) != 0;
    u64 shared_mask = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND;
    if (is_thread) {
        if ((flags & shared_mask) != shared_mask) return -EINVAL;
    } else if (flags & (shared_mask | CLONE_THREAD)) {
        return -ENOSYS;
    }

    struct task *child = task_alloc();
    if (!child) return -ENOMEM;

    if (is_thread) {
        child->mm = parent->mm;
        parent->mm->refcount++;
        child->fdtab = parent->fdtab;
        fdtable_ref(child->fdtab);
        child->sigacts = parent->sigacts;
        sighand_ref(child->sigacts);
        child->cwd = parent->cwd;
        if (child->cwd) inode_ref(child->cwd);
        child->ppid = parent->ppid;
        child->robust_list = 0;
    } else {
        child->mm = mm_fork(parent->mm);
        if (!child->mm) { task_free(child); return -ENOMEM; }
        child->fdtab = fdtable_clone(parent->fdtab);
        child->sigacts = sighand_alloc();
        if (!child->fdtab || !child->sigacts) {
            if (child->fdtab) fdtable_unref(child->fdtab);
            if (child->sigacts) sighand_unref(child->sigacts);
            mm_destroy(child->mm);
            task_free(child);
            return -ENOMEM;
        }
        memcpy(child->sigacts->actions, parent->sigacts->actions, sizeof(child->sigacts->actions));
        child->cwd = parent->cwd;
        if (child->cwd) inode_ref(child->cwd);
        child->ppid = parent->tgid;
        child->robust_list = parent->robust_list;
    }

    child->pid = next_pid++;
    child->tgid = is_thread ? parent->tgid : child->pid;
    child->pgrp = parent->pgrp;
    child->sid = parent->sid;
    child->state = TASK_RUNNABLE;
    child->umask = parent->umask;
    child->tty = parent->tty;
    child->start_tick = jiffies;
    child->fs_base = (flags & CLONE_SETTLS) ? tls : parent->fs_base;
    child->gs_base = parent->gs_base;
    child->sig_blocked = parent->sig_blocked;
    child->sig_pending = 0;
    child->sig_saved_mask = 0;
    child->sig_saved_valid = 0;
    child->sig_fault_addr = 0;
    child->sig_fault_code = 0;
    child->clear_child_tid = (flags & CLONE_CHILD_CLEARTID) ? ctid : 0;
    if (parent->exe_path) child->exe_path = kstrdup(parent->exe_path);
    memcpy(child->cmdline, parent->cmdline, sizeof(child->cmdline));
    child->cmdline_len = parent->cmdline_len;
    memcpy(child->comm, parent->comm, sizeof(child->comm));
    fpu_save(&child->fpu);

    if (flags & CLONE_PARENT_SETTID) {
        u32 pid = (u32)child->pid;
        copy_to_user((void *)ptid, &pid, sizeof(pid));
    }
    if ((flags & CLONE_CHILD_SETTID) && ctid) {
        u32 pid = (u32)child->pid;
        mm_write(child->mm, ctid, &pid, sizeof(pid));
    }

    struct trapframe *ctf = (struct trapframe *)(child->kstack_top - sizeof(struct trapframe));
    *ctf = *tf;
    ctf->rax = 0;
    if (stack) ctf->rsp = stack;
    ctf->cs = 0x23;
    ctf->ss = 0x1B;
    u64 *sw = (u64 *)ctf - 7;
    for (int i = 0; i < 6; i++) sw[i] = 0;
    sw[6] = (u64)fork_ret;
    child->ctx.rsp = (u64)sw;

    if (is_thread) reap_group_zombies(parent->tgid, 0);
    task_list_add(child);
    return child->pid;
}

struct clone_args_k {
    u64 flags;
    u64 pidfd;
    u64 child_tid;
    u64 parent_tid;
    u64 exit_signal;
    u64 stack;
    u64 stack_size;
    u64 tls;
    u64 set_tid;
    u64 set_tid_size;
    u64 cgroup;
};

int do_clone3(struct trapframe *tf, u64 uargs, u64 size)
{
    if (size < 64) return -EINVAL;
    struct clone_args_k ca;
    memset(&ca, 0, sizeof(ca));
    size_t n = size < sizeof(ca) ? (size_t)size : sizeof(ca);
    if (copy_from_user(&ca, (const void *)uargs, n) < 0) return -EFAULT;
    if (ca.stack_size && !ca.stack) return -EINVAL;
    u64 stack = 0;
    if (ca.stack) {
        if (ca.stack + ca.stack_size < ca.stack) return -EINVAL;
        stack = ca.stack + ca.stack_size;
    }
    return do_fork(tf, ca.flags, stack, ca.parent_tid, ca.child_tid, ca.tls);
}

/* ---------------- exit ---------------- */
static void clear_child_tid_wake(struct task *t)
{
    if (t->clear_child_tid && t->mm) {
        u32 zero = 0;
        copy_to_user((void *)t->clear_child_tid, &zero, sizeof(zero));
        u64 addr = t->clear_child_tid;
        struct task *w = idle_task.next;
        while (w && w != &idle_task) {
            if (w->state == TASK_SLEEPING && w->futex_addr == addr && w->mm == t->mm) {
                w->futex_addr = 0;
                w->wake_tick = 0;
                w->state = TASK_RUNNABLE;
                need_resched = 1;
            }
            w = w->next;
        }
    }
    t->clear_child_tid = 0;
}

static void release_task_refs(struct task *t)
{
    if (t->fdtab) { fdtable_unref(t->fdtab); t->fdtab = NULL; }
    if (t->sigacts) { sighand_unref(t->sigacts); t->sigacts = NULL; }
    if (t->cwd) { inode_deref(t->cwd); t->cwd = NULL; }
    if (t->mm) {
        struct mm *mm = t->mm;
        t->mm = NULL;
        if (--mm->refcount <= 0) {
            if (current == t) write_cr3(kernel_pml4_phys);
            mm_destroy(mm);
        }
    }
}

static void thread_exit_tail(struct task *t)
{
    clear_child_tid_wake(t);
    release_task_refs(t);
    t->state = TASK_ZOMBIE;
    reap_group_zombies(t->tgid, t->pid);
    schedule();
    panic("do_exit returned (pid %d)", t->pid);
}

static void group_exit_tail(struct task *t)
{
    clear_child_tid_wake(t);
    struct task *u = idle_task.next;
    while (u && u != &idle_task) {
        struct task *next = u->next;
        if (u != t && u->tgid == t->tgid) {
            task_list_remove(u);
            release_task_refs(u);
            task_free(u);
        }
        u = next;
    }
    release_task_refs(t);
    if (t->pid != 1) {
        struct task *c = idle_task.next;
        while (c && c != &idle_task) {
            if (c->ppid == t->tgid) c->ppid = 1;
            c = c->next;
        }
    }
    t->state = TASK_ZOMBIE;
    struct task *parent = task_find(t->ppid);
    if (parent && parent->pid != t->pid) {
        send_signal(parent, SIGCHLD);
        wakeup(parent);
    }
    if (t->pid == 1) {
        kprintf("\n[kernel] init exited (status %d); powering off\n", t->exit_code);
        power_off();
    }
    schedule();
    panic("do_exit returned (pid %d)", t->pid);
}

void do_exit(int status)
{
    cli();
    struct task *t = current;
    t->exit_code = status & 0xffff;
    if (t->pid != t->tgid) thread_exit_tail(t);
    group_exit_tail(t);
}

void do_exit_group(int status)
{
    cli();
    struct task *t = current;
    if (t->pid != t->tgid) {
        struct task *leader = task_find(t->tgid);
        t->exit_code = status & 0xffff;
        if (leader && leader != t) send_signal(leader, SIGKILL);
        thread_exit_tail(t);
    }
    t->exit_code = status & 0xffff;
    group_exit_tail(t);
}
