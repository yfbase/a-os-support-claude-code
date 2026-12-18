#include "fs.h"
#include "sched.h"
#include "signal.h"
#include "mm.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "x86.h"

#define EPOLL_CLOEXEC 02000000
#define EPOLL_CTL_ADD 1
#define EPOLL_CTL_DEL 2
#define EPOLL_CTL_MOD 3
#define EPOLLIN  0x001
#define EPOLLOUT 0x004
#define EPOLLERR 0x008
#define EPOLLHUP 0x010
#define EPOLLRDNORM 0x040
#define EPOLLWRNORM 0x100

struct epoll_event_k {
    u32 events;
    u64 data;
} PACKED;

struct eventfd_ctx {
    u64 count;
    int chan;
};

struct epitem {
    struct file *target;
    int fd;
    u32 events;
    u64 data;
    short last_rev;
    u64 last_seq;
    struct epitem *next;
};

struct epoll_ctx {
    struct epitem *items;
    int chan;
};

static void eventfd_inode_release(struct inode *inode)
{
    kfree(inode->priv);
    inode->priv = NULL;
    kfree(inode->name);
    kfree(inode);
}

static void epoll_inode_release(struct inode *inode)
{
    struct epoll_ctx *ctx = inode->priv;
    if (ctx) {
        struct epitem *e = ctx->items;
        while (e) {
            struct epitem *next = e->next;
            if (e->target) file_deref(e->target);
            kfree(e);
            e = next;
        }
        kfree(ctx);
    }
    inode->priv = NULL;
    kfree(inode->name);
    kfree(inode);
}

static struct fs_ops eventfd_inode_ops = {
    .release = eventfd_inode_release,
};

static struct fs_ops epoll_inode_ops = {
    .release = epoll_inode_release,
};

int eventfd_create(struct file **out, u64 initval, int nonblock, int cloexec)
{
    struct inode *ino = inode_alloc(S_IFCHR | 0600, &eventfd_inode_ops);
    if (!ino) return -ENOMEM;
    struct eventfd_ctx *ctx = kzalloc(sizeof(*ctx));
    if (!ctx) { inode_deref(ino); return -ENOMEM; }
    ctx->count = initval;
    ino->rdev = DEVT_EVENTFD;
    ino->priv = ctx;
    int flags = O_RDWR | (nonblock ? O_NONBLOCK : 0);
    struct file *f = file_alloc(ino, flags);
    inode_deref(ino);
    if (!f) return -ENOMEM;
    (void)cloexec;
    *out = f;
    return 0;
}

ssize_t eventfd_read(struct inode *ino, void *buf, size_t count, int nonblock)
{
    if (count < 8) return -EINVAL;
    struct eventfd_ctx *ctx = ino->priv;
    if (!ctx) return -EINVAL;
    u64 val;
    for (;;) {
        u64 flags = irq_save();
        if (ctx->count != 0) {
            val = ctx->count;
            ctx->count = 0;
            ino->poll_seq++;
            irq_restore(flags);
            break;
        }
        if (nonblock) { irq_restore(flags); return -EAGAIN; }
        if (signal_pending(current)) { irq_restore(flags); return -EINTR; }
        irq_restore(flags);
        int r = sleep_on(&ctx->chan, 0, 1);
        if (r < 0) return -EINTR;
    }
    memcpy(buf, &val, 8);
    return 8;
}

ssize_t eventfd_write(struct inode *ino, const void *buf, size_t count, int nonblock)
{
    if (count < 8) return -EINVAL;
    struct eventfd_ctx *ctx = ino->priv;
    if (!ctx) return -EINVAL;
    u64 val;
    memcpy(&val, buf, 8);
    if (val == ~0ULL) return -EINVAL;
    for (;;) {
        u64 flags = irq_save();
        if (ctx->count <= ~0ULL - val) {
            ctx->count += val;
            ino->poll_seq++;
            wakeup(&ctx->chan);
            irq_restore(flags);
            return 8;
        }
        if (nonblock) { irq_restore(flags); return -EAGAIN; }
        if (signal_pending(current)) { irq_restore(flags); return -EINTR; }
        irq_restore(flags);
        int r = sleep_on(&ctx->chan, 0, 1);
        if (r < 0) return -EINTR;
    }
}

int eventfd_poll(struct inode *ino)
{
    struct eventfd_ctx *ctx = ino->priv;
    if (!ctx) return POLLERR;
    int ev = POLLOUT | POLLWRNORM;
    if (ctx->count != 0) ev |= POLLIN | POLLRDNORM;
    return ev;
}

int epoll_create(struct file **out, int cloexec)
{
    struct inode *ino = inode_alloc(S_IFCHR | 0600, &epoll_inode_ops);
    if (!ino) return -ENOMEM;
    struct epoll_ctx *ctx = kzalloc(sizeof(*ctx));
    if (!ctx) { inode_deref(ino); return -ENOMEM; }
    ino->rdev = DEVT_EPOLL;
    ino->priv = ctx;
    struct file *f = file_alloc(ino, O_RDWR);
    inode_deref(ino);
    if (!f) return -ENOMEM;
    (void)cloexec;
    *out = f;
    return 0;
}

int epoll_ctl(struct file *epf, int op, int fd, u64 uevent)
{
    if (!epf || !epf->inode || epf->inode->rdev != DEVT_EPOLL) return -EINVAL;
    struct epoll_ctx *ctx = epf->inode->priv;
    if (!ctx) return -EINVAL;
    if (fd < 0 || fd >= NR_FD) return -EBADF;
    struct file *target = current->fdtab->files[fd];
    if (!target) return -EBADF;
    if (target == epf) return -EINVAL;
    u32 events = 0;
    u64 data = 0;
    if (op != EPOLL_CTL_DEL) {
        struct epoll_event_k ev;
        if (copy_from_user(&ev, (const void *)uevent, sizeof(ev)) < 0) return -EFAULT;
        events = ev.events;
        data = ev.data;
    }
    struct epitem **pp = &ctx->items;
    while (*pp) {
        if ((*pp)->fd == fd && (*pp)->target == target) break;
        pp = &(*pp)->next;
    }
    if (op == EPOLL_CTL_ADD) {
        if (*pp) return -EEXIST;
        struct epitem *e = kzalloc(sizeof(*e));
        if (!e) return -ENOMEM;
        file_ref(target);
        e->target = target;
        e->fd = fd;
        e->events = events;
        e->data = data;
        e->next = NULL;
        e->last_rev = 0;
        e->last_seq = 0;
        *pp = e;
        return 0;
    }
    if (op == EPOLL_CTL_MOD) {
        if (!*pp) return -ENOENT;
        (*pp)->events = events;
        (*pp)->data = data;
        (*pp)->last_rev = 0;
        (*pp)->last_seq = 0;
        return 0;
    }
    if (op == EPOLL_CTL_DEL) {
        if (!*pp) return -ENOENT;
        struct epitem *e = *pp;
        *pp = e->next;
        file_deref(e->target);
        kfree(e);
        return 0;
    }
    return -EINVAL;
}

s64 epoll_wait(struct file *epf, u64 uevents, int maxevents, int timeout_ms)
{
    if (!epf || !epf->inode || epf->inode->rdev != DEVT_EPOLL) return -EINVAL;
    if (maxevents <= 0 || maxevents > 4096) return -EINVAL;
    struct epoll_ctx *ctx = epf->inode->priv;
    if (!ctx) return -EINVAL;
    struct epoll_event_k out[64];
    if (maxevents > 64) maxevents = 64;
    u64 deadline = 0;
    if (timeout_ms > 0)
        deadline = jiffies + ((u64)timeout_ms * HZ + 999) / 1000;
    for (;;) {
        net_poll();
        int n = 0;
        for (struct epitem *e = ctx->items; e && n < maxevents; e = e->next) {
            short pol = (short)file_poll_events(e->target, (short)e->events);
            short rev = 0;
            if (e->events & 0x80000000u) {
                u64 seq = e->target->inode ? e->target->inode->poll_seq : 0;
                if (!pol) {
                    e->last_rev = 0;
                    e->last_seq = seq;
                } else if ((pol & ~e->last_rev) || seq != e->last_seq) {
                    e->last_rev = pol;
                    e->last_seq = seq;
                    rev = pol;
                }
            } else {
                rev = pol;
            }
            if (rev) {
                out[n].events = (u32)(u16)rev;
                out[n].data = e->data;
                n++;
            }
        }
        if (n > 0) {
            if (copy_to_user((void *)uevents, out, (size_t)n * sizeof(out[0])) < 0)
                return -EFAULT;
            return n;
        }
        if (timeout_ms == 0) return 0;
        if (deadline && jiffies >= deadline) return 0;
        if (signal_pending(current)) return -EINTR;
        u64 wake = jiffies + 1;
        if (deadline && deadline < wake) wake = deadline;
        int r = sleep_on(&ctx->chan, wake, 1);
        if (r < 0) return -EINTR;
    }
}

int close_range(unsigned int first, unsigned int last, unsigned int flags)
{
    if (flags & ~0x2u & ~0x4u) return -EINVAL;
    if (first > last) return -EINVAL;
    if (first >= NR_FD) return 0;
    if (last >= NR_FD) last = NR_FD - 1;
    for (unsigned int fd = first; fd <= last; fd++) {
        if (!current->fdtab->files[fd]) continue;
        if (flags & 0x4u) {
            current->fdtab->fd_flags[fd] |= FD_CLOEXEC;
        } else {
            struct file *f = current->fdtab->files[fd];
            current->fdtab->files[fd] = NULL;
            current->fdtab->fd_flags[fd] = 0;
            file_deref(f);
        }
    }
    return 0;
}
