#include "fs.h"
#include "sched.h"
#include "signal.h"
#include "mm.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "x86.h"

#define PIPE_PAGES 8

struct pipe {
    u8 *buf;
    u32 size;
    u32 head, tail, count;
    int readers;
    int writers;
    int read_waiters;
    int write_waiters;
    int read_chan;
    int write_chan;
    struct inode *inode;
};

struct pipe *pipe_alloc(void)
{
    struct pipe *p = kzalloc(sizeof(*p));
    if (!p) return NULL;
    u64 pa = pmm_alloc_pages(PIPE_PAGES);
    int npages = PIPE_PAGES;
    if (!pa) { pa = pmm_alloc_page(); npages = 1; }
    if (!pa) { kfree(p); return NULL; }
    p->buf = phys_to_virt(pa);
    p->size = (u32)npages * PAGE_SIZE;
    return p;
}

void pipe_free(struct pipe *p)
{
    if (!p) return;
    if (p->buf) pmm_free_pages(virt_to_phys(p->buf), (int)(p->size / PAGE_SIZE));
    kfree(p);
}

static void pipe_inode_release(struct inode *inode);

static struct fs_ops pipe_inode_ops = {
    .release = pipe_inode_release,
};

static struct inode *pipe_inode_new(void)
{
    struct inode *ino = inode_alloc(S_IFIFO | 0600, &pipe_inode_ops);
    if (!ino) return NULL;
    ino->size = 0;
    return ino;
}

static void pipe_inode_release(struct inode *inode)
{
    if (inode->fifo_pipe) {
        pipe_free(inode->fifo_pipe);
        inode->fifo_pipe = NULL;
    }
    kfree(inode->name);
    kfree(inode);
}

struct pipe *pipe_fifo_get(struct inode *inode)
{
    if (inode->fifo_pipe) return inode->fifo_pipe;
    struct pipe *p = pipe_alloc();
    if (!p) return NULL;
    p->inode = inode;
    inode->fifo_pipe = p;
    return p;
}

int pipe_create(struct file **rf, struct file **wf)
{
    struct pipe *p = pipe_alloc();
    if (!p) return -ENOMEM;
    struct inode *ino = pipe_inode_new();
    if (!ino) { pipe_free(p); return -ENOMEM; }
    ino->fifo_pipe = p;
    p->inode = ino;
    p->readers = 1;
    p->writers = 1;

    struct file *r = file_alloc(ino, O_RDONLY);
    struct file *w = file_alloc(ino, O_WRONLY);
    if (!r || !w) {
        if (r) file_deref(r);
        if (w) file_deref(w);
        inode_deref(ino);
        return -ENOMEM;
    }
    inode_deref(ino); /* drop creation reference; the two files (and dir, if any) own it now */
    *rf = r;
    *wf = w;
    return 0;
}

void pipe_fifo_open(struct pipe *p, int for_write)
{
    if (for_write) p->writers++;
    else p->readers++;
}

void pipe_fifo_close(struct pipe *p, int for_write)
{
    if (p->inode) p->inode->poll_seq++;
    if (for_write) {
        if (p->writers > 0) p->writers--;
        wakeup(&p->read_chan);
        wakeup(&p->write_chan);
    } else {
        if (p->readers > 0) p->readers--;
        wakeup(&p->write_chan);
        wakeup(&p->read_chan);
    }
}

int fifo_file_open(struct file *f, struct inode *inode, int flags)
{
    struct pipe *p = pipe_fifo_get(inode);
    if (!p) return -ENOMEM;
    int acc = flags & O_ACCMODE;
    int nb = (flags & O_NONBLOCK) != 0;
    if (acc == O_RDONLY) {
        while (!nb) {
            u64 fl = irq_save();
            if (p->writers > 0 || p->write_waiters > 0) { irq_restore(fl); break; }
            p->read_waiters++;
            irq_restore(fl);
            int r = sleep_on(&p->read_chan, 0, 1);
            fl = irq_save();
            if (p->read_waiters > 0) p->read_waiters--;
            irq_restore(fl);
            if (r < 0) return -EINTR;
        }
        p->readers++;
        wakeup(&p->write_chan);
    } else if (acc == O_WRONLY) {
        while (!nb) {
            u64 fl = irq_save();
            if (p->readers > 0 || p->read_waiters > 0) { irq_restore(fl); break; }
            p->write_waiters++;
            irq_restore(fl);
            int r = sleep_on(&p->write_chan, 0, 1);
            fl = irq_save();
            if (p->write_waiters > 0) p->write_waiters--;
            irq_restore(fl);
            if (r < 0) return -EINTR;
        }
        if (nb && p->readers == 0) return -ENXIO;
        p->writers++;
        wakeup(&p->read_chan);
    } else {
        p->readers++;
        p->writers++;
        wakeup(&p->read_chan);
        wakeup(&p->write_chan);
    }
    f->pipe_write = (acc == O_WRONLY);
    return 0;
}

static void ring_write(struct pipe *p, const u8 *src, u32 n)
{
    u32 first = MIN(n, p->size - p->tail);
    memcpy(p->buf + p->tail, src, first);
    if (n > first) memcpy(p->buf, src + first, n - first);
    p->tail = (p->tail + n) % p->size;
    p->count += n;
}

static void ring_read(struct pipe *p, u8 *dst, u32 n)
{
    u32 first = MIN(n, p->size - p->head);
    memcpy(dst, p->buf + p->head, first);
    if (n > first) memcpy(dst + first, p->buf, n - first);
    p->head = (p->head + n) % p->size;
    p->count -= n;
}

ssize_t pipe_read(struct pipe *p, void *buf, size_t count, int nonblock)
{
    if (count == 0) return 0;
    for (;;) {
        if (p->count > 0) {
            u32 n = (u32)MIN(count, (size_t)p->count);
            ring_read(p, buf, n);
            if (p->inode) p->inode->poll_seq++;
            wakeup(&p->write_chan);
            return (ssize_t)n;
        }
        if (p->writers == 0) return 0;
        if (nonblock) return -EAGAIN;
        int r = sleep_on(&p->read_chan, 0, 1);
        if (r < 0) return -EINTR;
    }
}

ssize_t pipe_write(struct pipe *p, const void *buf, size_t count, int nonblock)
{
    if (count == 0) return 0;
    const u8 *src = buf;
    size_t done = 0;
    for (;;) {
        if (p->readers == 0) {
            if (done) return (ssize_t)done;
            send_signal(current, SIGPIPE);
            return -EPIPE;
        }
        if (p->count < p->size) {
            u32 n = (u32)MIN(count - done, (size_t)(p->size - p->count));
            ring_write(p, src + done, n);
            if (p->inode) p->inode->poll_seq++;
            done += n;
            wakeup(&p->read_chan);
            if (done >= count) return (ssize_t)done;
            continue;
        }
        if (nonblock) return done ? (ssize_t)done : -EAGAIN;
        int r = sleep_on(&p->write_chan, 0, 1);
        if (r < 0) return done ? (ssize_t)done : -EINTR;
    }
}

int pipe_poll(struct pipe *p, int is_write)
{
    int ev = 0;
    if (is_write) {
        if (p->readers == 0) ev |= POLLERR;
        else if (p->count < p->size) ev |= POLLOUT | POLLWRNORM;
    } else {
        if (p->count > 0) ev |= POLLIN | POLLRDNORM;
        if (p->writers == 0) ev |= POLLHUP;
    }
    return ev;
}

int pipe_readable_count(struct pipe *p)
{
    return p ? (int)p->count : 0;
}
