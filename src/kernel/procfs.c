#include "fs.h"
#include "mm.h"
#include "sched.h"
#include "tty.h"
#include "string.h"
#include "errno.h"
#include "printk.h"

enum proc_kind {
    PROC_ROOT = 1,
    PROC_SELF,
    PROC_MEMINFO, PROC_CPUINFO, PROC_UPTIME, PROC_VERSION, PROC_MOUNTS,
    PROC_LOADAVG, PROC_FILESYSTEMS, PROC_STAT, PROC_DEVICES, PROC_CMDLINE,
    PROC_PID_DIR,
    PROC_PID_STAT, PROC_PID_STATUS, PROC_PID_CMDLINE, PROC_PID_COMM,
    PROC_PID_MAPS, PROC_PID_EXE, PROC_PID_CWD,
    PROC_PID_STATM, PROC_PID_FD_DIR, PROC_PID_FD_LINK, PROC_PID_NS_DIR,
    PROC_PID_NS_LINK, PROC_PID_ROOT,
};

struct proc_priv {
    int kind;
    int pid;
    char *sym;
    char *buf;
    size_t len;
    int generated;
};

struct proc_entry {
    const char *name;
    int kind;
    u8 dtype;
};

static const struct proc_entry root_entries[] = {
    { "self",        PROC_SELF,        DT_LNK },
    { "meminfo",     PROC_MEMINFO,     DT_REG },
    { "cpuinfo",     PROC_CPUINFO,     DT_REG },
    { "uptime",      PROC_UPTIME,      DT_REG },
    { "version",     PROC_VERSION,     DT_REG },
    { "mounts",      PROC_MOUNTS,      DT_REG },
    { "loadavg",     PROC_LOADAVG,     DT_REG },
    { "filesystems", PROC_FILESYSTEMS, DT_REG },
    { "stat",        PROC_STAT,        DT_REG },
    { "devices",     PROC_DEVICES,     DT_REG },
    { "cmdline",     PROC_CMDLINE,     DT_REG },
};

static const struct proc_entry pid_entries[] = {
    { "stat",    PROC_PID_STAT,    DT_REG },
    { "status",  PROC_PID_STATUS,  DT_REG },
    { "cmdline", PROC_PID_CMDLINE, DT_REG },
    { "comm",    PROC_PID_COMM,    DT_REG },
    { "maps",    PROC_PID_MAPS,    DT_REG },
    { "exe",     PROC_PID_EXE,     DT_LNK },
    { "cwd",     PROC_PID_CWD,     DT_LNK },
    { "root",    PROC_PID_ROOT,    DT_LNK },
    { "statm",   PROC_PID_STATM,   DT_REG },
    { "fd",      PROC_PID_FD_DIR,  DT_DIR },
    { "ns",      PROC_PID_NS_DIR,  DT_DIR },
};

struct inode *procfs_create_root(void);

static void procfs_release(struct inode *inode)
{
    struct proc_priv *p = inode->priv;
    if (p) {
        kfree(p->sym);
        kfree(p->buf);
        kfree(p);
    }
    if (inode->parent && inode->parent != inode) inode_deref(inode->parent);
    kfree(inode->name);
    kfree(inode);
}

static struct inode *proc_new_inode(int kind, int pid, u32 mode, struct inode *parent,
                                    const char *name)
{
    struct inode *ino = inode_alloc(mode, &procfs_ops);
    if (!ino) return NULL;
    struct proc_priv *p = kzalloc(sizeof(*p));
    if (!p) { kfree(ino); return NULL; }
    p->kind = kind;
    p->pid = pid;
    ino->priv = p;
    ino->nlink = S_ISDIR(mode) ? 2 : 1;
    if (S_ISREG(mode)) ino->dynamic_read = 1;
    ino->name = kstrdup(name ? name : "");
    if (parent) {
        ino->parent = parent;
        inode_ref(parent);
    } else {
        ino->parent = ino;
    }
    return ino;
}

static struct inode *proc_symlink(int kind, int pid, struct inode *parent, const char *name,
                                  const char *target)
{
    struct inode *ino = proc_new_inode(kind, pid, S_IFLNK | 0777, parent, name);
    if (!ino) return NULL;
    struct proc_priv *p = ino->priv;
    p->sym = kstrdup(target);
    ino->size = target ? strlen(target) : 0;
    return ino;
}

static int all_digits(const char *s)
{
    if (!*s) return 0;
    for (; *s; s++) if (*s < '0' || *s > '9') return 0;
    return 1;
}

static int parse_int(const char *s)
{
    int v = 0;
    while (*s >= '0' && *s <= '9') { v = v * 10 + (*s - '0'); s++; }
    return v;
}

static struct inode *proc_root_lookup(struct inode *dir, const char *name)
{
    for (size_t i = 0; i < ARRAY_SIZE(root_entries); i++) {
        if (strcmp(name, root_entries[i].name) == 0) {
            int kind = root_entries[i].kind;
            if (kind == PROC_SELF) {
                char buf[16];
                ksnprintf(buf, sizeof(buf), "%d", current ? current->tgid : 1);
                return proc_symlink(PROC_SELF, 0, dir, "self", buf);
            }
            u32 mode = S_IFREG | 0444;
            return proc_new_inode(kind, 0, mode, dir, name);
        }
    }
    if (all_digits(name)) {
        int pid = parse_int(name);
        if (!task_find(pid)) return NULL;
        return proc_new_inode(PROC_PID_DIR, pid, S_IFDIR | 0555, dir, name);
    }
    return NULL;
}

static struct inode *proc_pid_lookup(struct inode *dir, const char *name)
{
    struct proc_priv *pp = dir->priv;
    struct task *t = task_find(pp->pid);
    if (!t) return NULL;
    for (size_t i = 0; i < ARRAY_SIZE(pid_entries); i++) {
        if (strcmp(name, pid_entries[i].name) != 0) continue;
        int kind = pid_entries[i].kind;
        if (kind == PROC_PID_EXE) {
            char path[256];
            if (t->exe_path && t->exe_path[0]) {
                strncpy(path, t->exe_path, sizeof(path) - 1);
                path[sizeof(path) - 1] = 0;
            } else {
                ksnprintf(path, sizeof(path), "/bin/%s", t->comm[0] ? t->comm : "init");
            }
            return proc_symlink(kind, pp->pid, dir, name, path);
        }
        if (kind == PROC_PID_CWD) {
            char path[256];
            if (t->cwd) {
                if (vfs_getcwd(t->cwd, path, sizeof(path)) < 0) strcpy(path, "/");
            } else strcpy(path, "/");
            return proc_symlink(kind, pp->pid, dir, name, path);
        }
        if (kind == PROC_PID_ROOT) return proc_symlink(kind, pp->pid, dir, name, "/");
        if (kind == PROC_PID_FD_DIR || kind == PROC_PID_NS_DIR)
            return proc_new_inode(kind, pp->pid, S_IFDIR | 0555, dir, name);
        return proc_new_inode(kind, pp->pid, S_IFREG | 0444, dir, name);
    }
    return NULL;
}

static void fd_symlink_target(struct file *f, char *out, size_t cap)
{
    out[0] = '\0';
    if (!f || !f->inode) { strncpy(out, "/", cap - 1); return; }
    struct inode *ino = f->inode;
    if (ino->fifo_pipe) {
        ksnprintf(out, cap, "pipe:[%llu]", (unsigned long long)ino->ino);
        return;
    }
    if (ino->ops == &ramfs_ops || ino->ops == &procfs_ops) {
        if (vfs_getcwd(ino, out, cap) == 0) return;
        strncpy(out, "/", cap - 1);
        out[cap - 1] = 0;
        return;
    }
    if (ino->rdev == DEVT_EVENTFD) strncpy(out, "anon_inode:[eventfd]", cap - 1);
    else if (ino->rdev == DEVT_EPOLL) strncpy(out, "anon_inode:[eventpoll]", cap - 1);
    else if (ino->rdev == DEVT_NULL) strncpy(out, "/dev/null", cap - 1);
    else if (ino->rdev == DEVT_ZERO) strncpy(out, "/dev/zero", cap - 1);
    else if (ino->rdev == DEVT_CONSOLE || ino->rdev == DEVT_TTY || ino->rdev == DEVT_TTYS0)
        strncpy(out, "/dev/ttyS0", cap - 1);
    else ksnprintf(out, cap, "anon_inode:[%llu]", (unsigned long long)ino->ino);
    out[cap - 1] = 0;
}

static struct inode *proc_pid_fd_lookup(struct inode *dir, const char *name)
{
    struct proc_priv *pp = dir->priv;
    if (!all_digits(name)) return NULL;
    int fd = parse_int(name);
    if (fd < 0 || fd >= NR_FD) return NULL;
    struct task *t = task_find(pp->pid);
    if (!t || !t->fdtab) return NULL;
    struct file *f = t->fdtab->files[fd];
    if (!f) return NULL;
    char target[512];
    fd_symlink_target(f, target, sizeof(target));
    return proc_symlink(PROC_PID_FD_LINK, pp->pid, dir, name, target);
}

static struct inode *proc_pid_ns_lookup(struct inode *dir, const char *name)
{
    struct proc_priv *pp = dir->priv;
    static const struct { const char *n, *t; } ns[] = {
        { "pid", "pid:[4026531836]" }, { "net", "net:[4026531840]" },
        { "mnt", "mnt:[4026531840]" }, { "uts", "uts:[4026531838]" },
        { "ipc", "ipc:[4026531839]" }, { "user", "user:[4026531837]" },
        { "cgroup", "cgroup:[4026531835]" }, { "time", "time:[4026531834]" },
    };
    for (size_t i = 0; i < ARRAY_SIZE(ns); i++)
        if (strcmp(name, ns[i].n) == 0)
            return proc_symlink(PROC_PID_NS_LINK, pp->pid, dir, name, ns[i].t);
    return NULL;
}

static struct inode *procfs_lookup(struct inode *dir, const char *name)
{
    struct proc_priv *p = dir->priv;
    if (!p) return NULL;
    if (p->kind == PROC_ROOT) return proc_root_lookup(dir, name);
    if (p->kind == PROC_PID_DIR) return proc_pid_lookup(dir, name);
    if (p->kind == PROC_PID_FD_DIR) return proc_pid_fd_lookup(dir, name);
    if (p->kind == PROC_PID_NS_DIR) return proc_pid_ns_lookup(dir, name);
    return NULL;
}

/* ---------------- content generation ---------------- */
static void appendf(char *buf, size_t cap, size_t *off, const char *fmt, ...)
{
    if (*off >= cap) return;
    va_list ap;
    va_start(ap, fmt);
    int n = kvsnprintf(buf + *off, cap - *off, fmt, ap);
    va_end(ap);
    if (n > 0) *off += (size_t)n;
}

static char state_char(int st)
{
    switch (st) {
    case TASK_RUNNING: case TASK_RUNNABLE: return 'R';
    case TASK_SLEEPING: return 'S';
    case TASK_ZOMBIE: return 'Z';
    case TASK_STOPPED: return 'T';
    default: return '?';
    }
}

static u64 task_vsize(struct task *t)
{
    if (!t->mm) return 0;
    u64 total = 0;
    for (struct vma *v = t->mm->vmas; v; v = v->next) total += v->end - v->start;
    return total;
}

static void generate_pid_stat(char *buf, size_t cap, size_t *off, struct task *t)
{
    u64 vsz = task_vsize(t);
    unsigned long utime = 0;
    unsigned long long sec = jiffies / HZ;
    int tick = (int)(jiffies % HZ);
    appendf(buf, cap, off,
        "%d (%s) %c %d %d %d 1024 %d 0 0 0 0 0 %llu %llu 0 0 20 0 1 0 %llu %llu 0 "
        "18446744073709551615 4194304 4194304 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        t->pid, t->comm[0] ? t->comm : "task", state_char(t->state), t->ppid, t->pgrp, t->sid,
        t->tty ? t->tty->pgrp : 0,
        (unsigned long long)(utime + sec), (unsigned long long)tick,
        (unsigned long long)t->start_tick, (unsigned long long)vsz / 4096);
}

static void generate_pid_status(char *buf, size_t cap, size_t *off, struct task *t)
{
    const char *st = t->state == TASK_ZOMBIE ? "Z (zombie)" :
                     t->state == TASK_STOPPED ? "T (stopped)" :
                     t->state == TASK_SLEEPING ? "S (sleeping)" : "R (running)";
    appendf(buf, cap, off, "Name:\t%s\nState:\t%s\nTgid:\t%d\nPid:\t%d\nPPid:\t%d\n",
            t->comm, st, t->pid, t->pid, t->ppid);
    appendf(buf, cap, off, "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nFDSize:\t128\nThreads:\t1\n");
    appendf(buf, cap, off, "VmSize:\t%llu kB\nVmRSS:\t0 kB\n",
            (unsigned long long)task_vsize(t) / 1024);
    appendf(buf, cap, off, "SigQ:\t0/0\nSigPnd:\t%016llx\nShdPnd:\t%016llx\nSigBlk:\t%016llx\nSigIgn:\t0\nSigCgt:\t0\n",
            (unsigned long long)t->sig_pending, (unsigned long long)t->sig_pending,
            (unsigned long long)t->sig_blocked);
}

static void proc_generate(struct inode *inode)
{
    struct proc_priv *p = inode->priv;
    if (p->generated) return;
    p->generated = 1;
    const size_t cap = 8192;
    char *buf = kzalloc(cap);
    if (!buf) return;
    size_t off = 0;
    struct mount *m;
    struct task *t;

    switch (p->kind) {
    case PROC_MEMINFO:
        appendf(buf, cap, &off,
            "MemTotal:       %8llu kB\nMemFree:        %8llu kB\nMemAvailable:   %8llu kB\n"
            "Buffers:        %8u kB\nCached:         %8u kB\nSwapCached:     %8u kB\n"
            "SwapTotal:      %8u kB\nSwapFree:       %8u kB\nShmem:          %8u kB\n",
            (unsigned long long)pmm_total_pages() * 4, (unsigned long long)pmm_free_count() * 4,
            (unsigned long long)pmm_free_count() * 4, 0u, 0u, 0u, 0u, 0u, 0u);
        break;
    case PROC_CPUINFO:
        appendf(buf, cap, &off,
            "processor\t: 0\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel\t\t: 6\n"
            "model name\t: TinyOS Virtual CPU\nstepping\t: 3\ncpu MHz\t\t: 1000.000\n"
            "cache size\t: 64 KB\nphysical id\t: 0\nsiblings\t: 1\ncore id\t\t: 0\n"
            "cpu cores\t: 1\nfpu\t\t: yes\nflags\t\t: fpu tsc msr pae cx8 apic sep cmov pat pse36 clflush mmx fxsr sse sse2\n"
            "\n");
        break;
    case PROC_UPTIME: {
        u64 sec = jiffies / HZ;
        u64 cs = (jiffies % HZ) * 100 / HZ;
        appendf(buf, cap, &off, "%llu.%02llu %llu.%02llu\n",
                (unsigned long long)sec, (unsigned long long)cs, 0ULL, 0ULL);
        break;
    }
    case PROC_VERSION:
        appendf(buf, cap, &off, "Linux version 6.6.0-tinyos (tinyos@qemu) (gcc) #1 SMP PREEMPT\n");
        break;
    case PROC_MOUNTS:
        off = vfs_mounts_text(buf, cap);
        break;
    case PROC_LOADAVG:
        appendf(buf, cap, &off, "0.00 0.00 0.00 1/1 %d\n", current ? current->pid : 1);
        break;
    case PROC_FILESYSTEMS:
        appendf(buf, cap, &off, "nodev\tproc\nnodev\tsysfs\nnodev\ttmpfs\n\tramfs\n\trootfs\n");
        break;
    case PROC_STAT:
        appendf(buf, cap, &off, "cpu  %llu 0 %llu %llu 0 0 0 0 0 0\ncpu0 %llu 0 %llu %llu 0 0 0 0 0 0\n",
                (unsigned long long)jiffies / 2, (unsigned long long)0, (unsigned long long)jiffies / 2,
                (unsigned long long)jiffies / 2, (unsigned long long)0, (unsigned long long)jiffies / 2);
        appendf(buf, cap, &off, "btime %llu\nprocesses 1\nprocs_running 1\nprocs_blocked 0\n",
                (unsigned long long)boot_epoch);
        break;
    case PROC_DEVICES:
        appendf(buf, cap, &off, "Character devices:\n  1 null\n  1 zero\n  1 full\n  1 random\n  1 urandom\n"
                "  4 ttyS0\n  5 tty\n  5 console\n");
        break;
    case PROC_CMDLINE:
        appendf(buf, cap, &off, "%s\n", boot_cmdline);
        break;
    case PROC_PID_STAT:
        t = task_find(p->pid);
        if (t) generate_pid_stat(buf, cap, &off, t);
        break;
    case PROC_PID_STATUS:
        t = task_find(p->pid);
        if (t) generate_pid_status(buf, cap, &off, t);
        break;
    case PROC_PID_CMDLINE:
        t = task_find(p->pid);
        if (t) {
            int n = t->cmdline_len;
            if (n <= 0) {
                n = (int)strlen(t->comm) + 1;
                if (n > (int)cap) n = (int)cap;
                memcpy(buf, t->comm, (size_t)n);
                off = (size_t)n;
            } else {
                if (n > (int)cap) n = (int)cap;
                memcpy(buf, t->cmdline, (size_t)n);
                off = (size_t)n;
            }
        }
        break;
    case PROC_PID_COMM:
        t = task_find(p->pid);
        if (t) appendf(buf, cap, &off, "%s\n", t->comm);
        break;
    case PROC_PID_STATM:
        t = task_find(p->pid);
        appendf(buf, cap, &off, "%llu 0 0 0 0 0 0\n",
                (unsigned long long)((t && t->mm) ? task_vsize(t) / PAGE_SIZE : 0));
        break;
    case PROC_PID_MAPS:
        t = task_find(p->pid);
        if (t && t->mm) {
            for (struct vma *v = t->mm->vmas; v; v = v->next) {
                appendf(buf, cap, &off, "%llx-%llx %c%c%c%c 00000000 00:00 0\n",
                        (unsigned long long)v->start, (unsigned long long)v->end,
                        (v->prot & PROT_READ) ? 'r' : '-', (v->prot & PROT_WRITE) ? 'w' : '-',
                        (v->prot & PROT_EXEC) ? 'x' : '-', 'p');
            }
        }
        break;
    default:
        break;
    }
    (void)m;
    p->buf = buf;
    p->len = off;
}

static ssize_t procfs_read(struct inode *inode, u64 off, void *buf, size_t len)
{
    struct proc_priv *p = inode->priv;
    if (S_ISLNK(inode->mode)) {
        if (!p->sym || off >= inode->size) return 0;
        if (len > inode->size - off) len = (size_t)(inode->size - off);
        memcpy(buf, p->sym + off, len);
        return (ssize_t)len;
    }
    proc_generate(inode);
    if (!p->buf || off >= p->len) return 0;
    if (len > p->len - off) len = p->len - off;
    memcpy(buf, p->buf + off, len);
    return (ssize_t)len;
}

static int procfs_readdir(struct inode *dir, u64 index, char *name, size_t namelen,
                          u64 *ino, u8 *dtype)
{
    struct proc_priv *p = dir->priv;
    if (!p) return -ENOENT;
    if (p->kind == PROC_ROOT) {
        size_t n = ARRAY_SIZE(root_entries);
        if (index < n) {
            strncpy(name, root_entries[index].name, namelen - 1);
            name[namelen - 1] = 0;
            *ino = 1000 + index;
            *dtype = root_entries[index].dtype;
            return 0;
        }
        u64 skip = index - n;
        struct task *t = idle_task.next;
        while (t && t != &idle_task) {
            if (t->pid > 0) {
                if (skip == 0) {
                    ksnprintf(name, namelen, "%d", t->pid);
                    *ino = 2000 + (u64)t->pid;
                    *dtype = DT_DIR;
                    return 0;
                }
                skip--;
            }
            t = t->next;
        }
        return -ENOENT;
    }
    if (p->kind == PROC_PID_DIR) {
        if (index < ARRAY_SIZE(pid_entries)) {
            strncpy(name, pid_entries[index].name, namelen - 1);
            name[namelen - 1] = 0;
            *ino = 3000 + index;
            *dtype = pid_entries[index].dtype;
            return 0;
        }
    }
    if (p->kind == PROC_PID_FD_DIR) {
        struct task *t = task_find(p->pid);
        if (t && t->fdtab) {
            u64 skip = index;
            for (int fd = 0; fd < NR_FD; fd++) {
                if (!t->fdtab->files[fd]) continue;
                if (skip == 0) {
                    ksnprintf(name, namelen, "%d", fd);
                    *ino = 4000 + (u64)fd;
                    *dtype = DT_LNK;
                    return 0;
                }
                skip--;
            }
        }
    }
    if (p->kind == PROC_PID_NS_DIR) {
        static const char *nsnames[] = { "pid", "net", "mnt", "uts", "ipc", "user", "cgroup", "time" };
        if (index < ARRAY_SIZE(nsnames)) {
            strncpy(name, nsnames[index], namelen - 1);
            name[namelen - 1] = 0;
            *ino = 5000 + index;
            *dtype = DT_LNK;
            return 0;
        }
    }
    return -ENOENT;
}

struct fs_ops procfs_ops = {
    .lookup = procfs_lookup,
    .read = procfs_read,
    .readdir = procfs_readdir,
    .release = procfs_release,
};

struct inode *procfs_create_root(void)
{
    return proc_new_inode(PROC_ROOT, 0, S_IFDIR | 0555, NULL, "");
}
