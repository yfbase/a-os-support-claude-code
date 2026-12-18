#include "fs.h"
#include "mm.h"
#include "sched.h"
#include "signal.h"
#include "tty.h"
#include "drivers.h"
#include "string.h"
#include "errno.h"
#include "fcntl.h"
#include "x86.h"
#include "printk.h"

struct mount *mounts;
struct mount *root_mount;
static u64 next_ino = 1;

#define IS_ERR(p) ((u64)(p) >= (u64)-4095)
#define PTR_ERR(p) ((int)(s64)(p))
#define ERR_PTR(e) ((struct inode *)(s64)(e))

static inline struct timespec now_ts(void)
{
    struct timespec ts;
    clock_realtime(&ts);
    return ts;
}

void vfs_init(void)
{
    struct inode *root = ramfs_create_root();
    if (!root) panic("vfs_init: cannot create root inode");
    struct mount *m = kzalloc(sizeof(*m));
    m->root = root;
    m->mp = root;
    strcpy(m->path, "/");
    strcpy(m->fstype, "rootfs");
    root->mnt = m;
    root->mounted = NULL;
    mounts = root_mount = m;
    next_ino = 1;
}

struct inode *vfs_root_inode(void) { return root_mount->root; }

struct inode *inode_alloc(u32 mode, struct fs_ops *ops)
{
    struct inode *ino = kzalloc(sizeof(*ino));
    if (!ino) return NULL;
    ino->ino = next_ino++;
    ino->mode = mode;
    ino->nlink = 1;
    ino->refcount = 1;
    ino->ops = ops;
    struct timespec ts = now_ts();
    ino->atime = ino->mtime = ino->ctime = ts;
    return ino;
}

void inode_ref(struct inode *inode)
{
    if (inode) inode->refcount++;
}

void inode_deref(struct inode *inode)
{
    if (!inode) return;
    if (--inode->refcount > 0) return;
    if (inode->ops && inode->ops->release) {
        inode->ops->release(inode);
    } else {
        kfree(inode->name);
        kfree(inode);
    }
}

int vfs_readlink(struct inode *inode, char *buf, size_t size)
{
    if (!S_ISLNK(inode->mode)) return -EINVAL;
    if (size == 0) return -EINVAL;
    size_t want = (size_t)inode->size;
    if (want > size - 1) want = size - 1;
    ssize_t n = inode->ops->read(inode, 0, buf, want);
    if (n < 0) return (int)n;
    buf[n] = 0;
    return (int)n;
}

/* ======================= Path resolution ======================= */
static struct inode *walk(struct inode *start, const char *path, int follow_last, int depth)
{
    if (depth > 16) return ERR_PTR(-ELOOP);
    char *buf = kmalloc(PATH_MAX);
    if (!buf) return ERR_PTR(-ENOMEM);
    size_t plen = strlen(path);
    if (plen >= PATH_MAX) { kfree(buf); return ERR_PTR(-ENAMETOOLONG); }
    memcpy(buf, path, plen + 1);

    struct inode *cur;
    if (buf[0] == '/') cur = root_mount->root;
    else cur = start;
    if (!cur) { kfree(buf); return ERR_PTR(-ENOENT); }
    inode_ref(cur);

    char *s = buf;
    for (;;) {
        while (*s == '/') s++;
        if (!*s) break;

        char *slash = strchr(s, '/');
        char *rest = slash ? slash + 1 : s + strlen(s);
        if (slash) *slash = 0;
        int is_last = 1;
        for (char *q = rest; *q; q++) if (*q != '/') { is_last = 0; break; }

        if (strcmp(s, ".") == 0) {
            /* nothing */
        } else if (strcmp(s, "..") == 0) {
            struct inode *up = NULL;
            if (cur->mnt && cur->mnt != root_mount) {
                struct inode *mp = cur->mnt->mp;
                if (mp && mp->parent && mp->parent != mp) up = mp->parent;
                else if (mp) up = mp;
            }
            if (!up) {
                if (cur->parent && cur->parent != cur) up = cur->parent;
                else up = cur;
            }
            inode_ref(up);
            inode_deref(cur);
            cur = up;
        } else {
            if (!S_ISDIR(cur->mode)) {
                inode_deref(cur); kfree(buf); return ERR_PTR(-ENOTDIR);
            }
            if (!cur->ops || !cur->ops->lookup) {
                inode_deref(cur); kfree(buf); return ERR_PTR(-ENOENT);
            }
            struct inode *child = cur->ops->lookup(cur, s);
            if (!child) {
                inode_deref(cur); kfree(buf); return ERR_PTR(-ENOENT);
            }
            inode_deref(cur);
            cur = child;
            if (cur->mounted) {
                struct inode *r = cur->mounted->root;
                inode_ref(r);
                inode_deref(cur);
                cur = r;
            }
            if (S_ISLNK(cur->mode) && (!is_last || follow_last)) {
                char *target = kmalloc(PATH_MAX);
                char *combined = kmalloc(PATH_MAX * 2);
                if (!target || !combined) {
                    kfree(target); kfree(combined);
                    inode_deref(cur); kfree(buf); return ERR_PTR(-ENOMEM);
                }
                int n = vfs_readlink(cur, target, PATH_MAX);
                if (n < 0) {
                    kfree(target); kfree(combined);
                    inode_deref(cur); kfree(buf); return ERR_PTR(n);
                }
                char *r = rest;
                while (*r == '/') r++;
                size_t need = strlen(target) + (*r ? strlen(r) + 1 : 0) + 1;
                if (need > PATH_MAX * 2) {
                    kfree(target); kfree(combined);
                    inode_deref(cur); kfree(buf); return ERR_PTR(-ENAMETOOLONG);
                }
                strcpy(combined, target);
                if (*r) { strcat(combined, "/"); strcat(combined, r); }
                int abs = target[0] == '/';
                struct inode *base;
                if (abs) base = root_mount->root;
                else base = (cur->parent && cur->parent != cur) ? cur->parent : cur;
                inode_ref(base);
                inode_deref(cur);
                struct inode *res = walk(base, combined, follow_last, depth + 1);
                inode_deref(base);
                kfree(target); kfree(combined); kfree(buf);
                return res;
            }
        }
        if (slash) *slash = '/';
        s = rest;
    }
    kfree(buf);
    return cur;
}

struct inode *vfs_lookup(struct inode *start, const char *path, int follow_last, int *err)
{
    struct inode *r = walk(start, path, follow_last, 0);
    if (IS_ERR(r)) { if (err) *err = PTR_ERR(r); return NULL; }
    if (err) *err = 0;
    return r;
}

struct inode *vfs_lookup_nofollow(struct inode *start, const char *path, int *err)
{
    struct inode *par; char name[NAME_MAX + 1]; int e;
    if (vfs_resolve_parent(start, path, &par, name, &e) < 0) {
        if (err) *err = e;
        return NULL;
    }
    if (!par->ops || !par->ops->lookup) {
        inode_deref(par);
        if (err) *err = -ENOENT;
        return NULL;
    }
    struct inode *ino = par->ops->lookup(par, name);
    inode_deref(par);
    if (!ino) {
        if (err) *err = -ENOENT;
        return NULL;
    }
    if (IS_ERR(ino)) {
        if (err) *err = PTR_ERR(ino);
        return NULL;
    }
    if (err) *err = 0;
    return ino;
}

int vfs_resolve_parent(struct inode *start, const char *path, struct inode **parent,
                       char *name, int *err)
{
    size_t len = strlen(path);
    if (len == 0 || len >= PATH_MAX) { *err = len ? -ENAMETOOLONG : -ENOENT; return -1; }
    char *p = kmalloc(PATH_MAX);
    if (!p) { *err = -ENOMEM; return -1; }
    memcpy(p, path, len + 1);
    while (len > 1 && p[len - 1] == '/') p[--len] = 0;
    if (len == 1 && p[0] == '/') { kfree(p); *err = -EEXIST; return -1; }
    char *slash = strrchr(p, '/');
    struct inode *par;
    if (!slash) {
        par = start;
        inode_ref(par);
        if (strlen(p) > NAME_MAX) { inode_deref(par); kfree(p); *err = -ENAMETOOLONG; return -1; }
        strcpy(name, p);
    } else {
        char *base = slash + 1;
        if (*base == 0 || strlen(base) > NAME_MAX) {
            kfree(p); *err = *base ? -ENAMETOOLONG : -ENOENT; return -1;
        }
        strcpy(name, base);
        if (slash == p) strcpy(p, "/");
        else *slash = 0;
        par = walk(start, p, 1, 0);
        if (IS_ERR(par)) { *err = PTR_ERR(par); kfree(p); return -1; }
    }
    kfree(p);
    if (strcmp(name, ".") == 0 || strcmp(name, "..") == 0) {
        inode_deref(par); *err = -EINVAL; return -1;
    }
    if (!S_ISDIR(par->mode)) { inode_deref(par); *err = -ENOTDIR; return -1; }
    *parent = par;
    *err = 0;
    return 0;
}

/* ======================= Open file descriptions ======================= */
struct file *file_alloc(struct inode *inode, int flags)
{
    struct file *f = kzalloc(sizeof(*f));
    if (!f) return NULL;
    f->refcount = 1;
    f->flags = flags;
    f->offset = 0;
    f->inode = inode;
    inode_ref(inode);
    return f;
}

void file_ref(struct file *f) { if (f) f->refcount++; }

void file_deref(struct file *f)
{
    if (!f) return;
    if (--f->refcount > 0) return;
    struct inode *ino = f->inode;
    if (ino && S_ISFIFO(ino->mode) && ino->fifo_pipe) {
        int acc = f->flags & O_ACCMODE;
        if (acc == O_RDONLY) pipe_fifo_close(ino->fifo_pipe, 0);
        else if (acc == O_WRONLY) pipe_fifo_close(ino->fifo_pipe, 1);
        else { pipe_fifo_close(ino->fifo_pipe, 0); pipe_fifo_close(ino->fifo_pipe, 1); }
    }
    inode_deref(ino);
    kfree(f);
}

static int path_has_trailing_slash(const char *path)
{
    size_t n = strlen(path);
    return n > 0 && path[n - 1] == '/';
}

int vfs_openat(struct inode *start, const char *path, int flags, u32 mode, struct file **out)
{
    if (!path || !*path) return -ENOENT;
    int acc = flags & O_ACCMODE;
    int err = 0;
    int follow = !(flags & O_NOFOLLOW);
    struct inode *ino = walk(start, path, follow, 0);

    if (IS_ERR(ino)) {
        err = PTR_ERR(ino);
        if (err == -ENOENT && (flags & O_CREAT)) {
            if (path_has_trailing_slash(path)) return -EISDIR;
            struct inode *par; char name[NAME_MAX + 1];
            if (vfs_resolve_parent(start, path, &par, name, &err) < 0) return err;
            if (!par->ops || !par->ops->create) { inode_deref(par); return -EROFS; }
            u32 cmode = mode & 07777;
            if (current) cmode &= ~current->umask;
            int r = par->ops->create(par, name, cmode, &ino);
            inode_deref(par);
            if (r < 0) return r;
        } else {
            return err;
        }
    } else {
        if (S_ISLNK(ino->mode)) { inode_deref(ino); return -ELOOP; }
        if ((flags & O_CREAT) && (flags & O_EXCL)) { inode_deref(ino); return -EEXIST; }
        if ((flags & O_DIRECTORY) && !S_ISDIR(ino->mode)) { inode_deref(ino); return -ENOTDIR; }
        if (path_has_trailing_slash(path) && !S_ISDIR(ino->mode)) { inode_deref(ino); return -ENOTDIR; }
        if (S_ISDIR(ino->mode) && (acc == O_WRONLY || acc == O_RDWR)) { inode_deref(ino); return -EISDIR; }
        if (S_ISREG(ino->mode) && (flags & O_TRUNC) && (acc == O_WRONLY || acc == O_RDWR)) {
            if (ino->ops->truncate) ino->ops->truncate(ino, 0);
        }
    }

    if (S_ISCHR(ino->mode)) {
        u32 rdev = ino->rdev;
        if (rdev == DEVT_TTY && (!current || !current->tty)) { inode_deref(ino); return -ENXIO; }
        if (rdev == DEVT_TTY || rdev == DEVT_CONSOLE || rdev == DEVT_TTYS0) {
            tty_open(&console_tty, flags);
        }
    }

    struct file *f = file_alloc(ino, flags);
    if (!f) { inode_deref(ino); return -ENOMEM; }
    if (S_ISFIFO(ino->mode)) {
        int r = fifo_file_open(f, ino, flags);
        if (r < 0) { file_deref(f); inode_deref(ino); return r; }
    }
    *out = f;
    inode_deref(ino);
    return 0;
}

/* ======================= Character devices ======================= */
u64 random_u64(void)
{
    static u64 state = 0;
    if (!state) state = rdtsc() ^ (jiffies << 32) ^ 0x9E3779B97F4A7C15UL;
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    return state * 0x2545F4914F6CDD1DUL;
}

static void fill_random(void *buf, size_t n)
{
    u8 *p = buf;
    while (n >= 8) { u64 v = random_u64(); memcpy(p, &v, 8); p += 8; n -= 8; }
    if (n) { u64 v = random_u64(); memcpy(p, &v, n); }
}

static struct tty *chr_tty(u32 rdev)
{
    if (rdev == DEVT_TTY) return current ? current->tty : NULL;
    if (rdev == DEVT_CONSOLE || rdev == DEVT_TTYS0) return &console_tty;
    return NULL;
}

static ssize_t chr_read(struct inode *ino, void *buf, size_t count, int nonblock)
{
    u32 rdev = ino->rdev;
    struct tty *t = chr_tty(rdev);
    if (t) return tty_read(t, buf, count, nonblock);
    switch (rdev) {
    case DEVT_NULL: return 0;
    case DEVT_ZERO:
    case DEVT_FULL:
        memset(buf, 0, count); return (ssize_t)count;
    case DEVT_RANDOM:
    case DEVT_URANDOM:
        fill_random(buf, count); return (ssize_t)count;
    case DEVT_EVENTFD:
        return eventfd_read(ino, buf, count, nonblock);
    default:
        return -ENXIO;
    }
}

static ssize_t chr_write(struct inode *ino, const void *buf, size_t count, int nonblock)
{
    u32 rdev = ino->rdev;
    struct tty *t = chr_tty(rdev);
    if (t) return tty_write(t, buf, count);
    switch (rdev) {
    case DEVT_NULL:
    case DEVT_ZERO:
    case DEVT_RANDOM:
    case DEVT_URANDOM:
        return (ssize_t)count;
    case DEVT_FULL:
        return -ENOSPC;
    case DEVT_EVENTFD:
        return eventfd_write(ino, buf, count, nonblock);
    default:
        return -ENXIO;
    }
}

/* ======================= File read/write ======================= */
ssize_t vfs_file_read(struct file *f, void *buf, size_t count)
{
    if (!f || !f->inode) return -EBADF;
    int acc = f->flags & O_ACCMODE;
    if (acc == O_WRONLY) return -EBADF;
    struct inode *ino = f->inode;
    u32 type = ino->mode & S_IFMT;
    if (type == S_IFIFO) {
        if (!ino->fifo_pipe) return -EBADF;
        return pipe_read(ino->fifo_pipe, buf, count, (f->flags & O_NONBLOCK) != 0);
    }
    if (type == S_IFDIR) return -EISDIR;
    if (type == S_IFCHR) return chr_read(ino, buf, count, (f->flags & O_NONBLOCK) != 0);
    if (type == S_IFSOCK) return socket_read_file(f, buf, count);
    if (type != S_IFREG && type != S_IFLNK) return -EINVAL;
    if (!ino->dynamic_read) {
        if (f->offset >= ino->size) return 0;
        if (count > ino->size - f->offset) count = (size_t)(ino->size - f->offset);
    }
    if (count == 0) return 0;
    ssize_t r = ino->ops->read(ino, f->offset, buf, count);
    if (r > 0) f->offset += (u64)r;
    return r;
}

ssize_t vfs_file_write(struct file *f, const void *buf, size_t count)
{
    if (!f || !f->inode) return -EBADF;
    if ((f->flags & O_ACCMODE) == O_RDONLY) return -EBADF;
    struct inode *ino = f->inode;
    u32 type = ino->mode & S_IFMT;
    if (type == S_IFIFO) {
        if (!ino->fifo_pipe) return -EBADF;
        return pipe_write(ino->fifo_pipe, buf, count, (f->flags & O_NONBLOCK) != 0);
    }
    if (type == S_IFDIR) return -EISDIR;
    if (type == S_IFCHR) return chr_write(ino, buf, count, (f->flags & O_NONBLOCK) != 0);
    if (type == S_IFSOCK) return socket_write_file(f, buf, count);
    if (type != S_IFREG) return -EINVAL;
    if (!ino->ops->write) return -EINVAL;
    if (f->flags & O_APPEND) f->offset = ino->size;
    ssize_t r = ino->ops->write(ino, f->offset, buf, count);
    if (r > 0) f->offset += (u64)r;
    return r;
}

ssize_t vfs_pread(struct file *f, void *buf, size_t count, u64 off)
{
    if (!f || !f->inode) return -EBADF;
    if ((f->flags & O_ACCMODE) == O_WRONLY) return -EBADF;
    struct inode *ino = f->inode;
    if (!S_ISREG(ino->mode) && !S_ISLNK(ino->mode)) return -ESPIPE;
    if (!ino->dynamic_read) {
        if (off >= ino->size) return 0;
        if (count > ino->size - off) count = (size_t)(ino->size - off);
    }
    return ino->ops->read(ino, off, buf, count);
}

ssize_t vfs_pwrite(struct file *f, const void *buf, size_t count, u64 off)
{
    if (!f || !f->inode) return -EBADF;
    if ((f->flags & O_ACCMODE) == O_RDONLY) return -EBADF;
    struct inode *ino = f->inode;
    if (!S_ISREG(ino->mode)) return -ESPIPE;
    if (!ino->ops->write) return -EINVAL;
    return ino->ops->write(ino, off, buf, count);
}

s64 vfs_lseek(struct file *f, s64 off, int whence)
{
    struct inode *ino = f->inode;
    u32 type = ino->mode & S_IFMT;
    if (type == S_IFCHR || type == S_IFIFO) return -ESPIPE;
    s64 base;
    if (whence == SEEK_SET) base = 0;
    else if (whence == SEEK_CUR) base = (s64)f->offset;
    else if (whence == SEEK_END) base = (s64)ino->size;
    else return -EINVAL;
    s64 noff = base + off;
    if (noff < 0) return -EINVAL;
    f->offset = (u64)noff;
    return noff;
}

int vfs_getdents64(struct file *f, void *kbuf, size_t count)
{
    struct inode *dir = f->inode;
    if (!S_ISDIR(dir->mode)) return -ENOTDIR;
    u8 *out = kbuf;
    size_t filled = 0;
    u64 idx = f->offset;
    char name[NAME_MAX + 1];

    for (;;) {
        u64 ino = 0;
        u8 dtype = DT_UNKNOWN;
        if (idx == 0) {
            strcpy(name, "."); ino = dir->ino; dtype = DT_DIR;
        } else if (idx == 1) {
            strcpy(name, "..");
            struct inode *p = dir->parent ? dir->parent : dir;
            ino = p->ino; dtype = DT_DIR;
        } else {
            if (!dir->ops || !dir->ops->readdir) break;
            if (dir->ops->readdir(dir, idx - 2, name, sizeof(name), &ino, &dtype) < 0) break;
        }
        size_t nlen = strlen(name);
        size_t reclen = ALIGN_UP(19 + nlen + 1, 8);
        if (filled + reclen > count) {
            if (filled == 0) return -EINVAL;
            break;
        }
        struct linux_dirent64 *d = (struct linux_dirent64 *)(out + filled);
        d->d_ino = ino;
        d->d_off = (s64)(idx + 1);
        d->d_reclen = (u16)reclen;
        d->d_type = dtype;
        memcpy(d->d_name, name, nlen + 1);
        memset((u8 *)d + 19 + nlen, 0, reclen - 19 - nlen);
        filled += reclen;
        idx++;
    }
    f->offset = idx;
    return (int)filled;
}

int vfs_ioctl(struct file *f, unsigned int cmd, u64 arg)
{
    struct inode *ino = f->inode;
    if (!ino) return -ENOTTY;
    if (S_ISCHR(ino->mode)) {
        struct tty *t = chr_tty(ino->rdev);
        if (t) return tty_ioctl(t, cmd, arg);
        return -ENOTTY;
    }
    if (S_ISFIFO(ino->mode)) {
        if (cmd == FIONREAD) {
            int n = pipe_readable_count(ino->fifo_pipe);
            return copy_to_user((void *)arg, &n, sizeof(int));
        }
        return -ENOTTY;
    }
    return -ENOTTY;
}

int vfs_truncate(struct inode *inode, u64 size)
{
    if (!S_ISREG(inode->mode)) return -EINVAL;
    if (!inode->ops->truncate) return -EINVAL;
    return inode->ops->truncate(inode, size);
}

int vfs_stat(struct inode *inode, struct kstat *st)
{
    memset(st, 0, sizeof(*st));
    st->st_dev = 1;
    st->st_ino = inode->ino;
    st->st_nlink = inode->nlink ? inode->nlink : 1;
    st->st_mode = inode->mode;
    st->st_uid = inode->uid;
    st->st_gid = inode->gid;
    st->st_rdev = inode->rdev;
    u64 size = inode->size;
    if (S_ISCHR(inode->mode)) size = 0;
    st->st_size = (s64)size;
    st->st_blksize = 4096;
    st->st_blocks = (s64)((size + 511) / 512);
    struct timespec ts = now_ts();
    struct timespec at = inode->atime.tv_sec ? inode->atime : ts;
    struct timespec mt = inode->mtime.tv_sec ? inode->mtime : ts;
    struct timespec ct = inode->ctime.tv_sec ? inode->ctime : ts;
    st->st_atime = (u64)at.tv_sec; st->st_atime_nsec = (u64)at.tv_nsec;
    st->st_mtime = (u64)mt.tv_sec; st->st_mtime_nsec = (u64)mt.tv_nsec;
    st->st_ctime = (u64)ct.tv_sec; st->st_ctime_nsec = (u64)ct.tv_nsec;
    return 0;
}

int vfs_statfs(struct inode *inode, struct kstatfs *st)
{
    memset(st, 0, sizeof(*st));
    st->f_type = (inode->ops == &procfs_ops) ? 0x9fa0 : 0x01021994;
    st->f_bsize = 4096;
    st->f_frsize = 4096;
    st->f_blocks = pmm_total_pages();
    st->f_bfree = pmm_free_count();
    st->f_bavail = pmm_free_count();
    st->f_namelen = NAME_MAX;
    return 0;
}

/* ======================= getcwd ======================= */
int vfs_getcwd(struct inode *cwd, char *buf, size_t size)
{
    char *tmp = kmalloc(PATH_MAX);
    if (!tmp) return -ENOMEM;
    size_t pos = PATH_MAX;
    tmp[--pos] = 0;
    struct inode *cur = cwd;
    inode_ref(cur);
    int err = 0;
    while (cur != root_mount->root) {
        const char *comp;
        struct inode *next;
        if (cur->mnt && cur->mnt != root_mount) {
            struct inode *mp = cur->mnt->mp;
            if (!mp) break;
            comp = mp->name ? mp->name : "";
            next = (mp->parent && mp->parent != mp) ? mp->parent : root_mount->root;
        } else {
            if (!cur->parent || cur->parent == cur) break;
            comp = cur->name ? cur->name : "";
            next = cur->parent;
        }
        size_t clen = strlen(comp);
        if (clen == 0) {
            inode_ref(next); inode_deref(cur); cur = next; continue;
        }
        if (pos < clen + 2) { err = -ENAMETOOLONG; inode_deref(cur); cur = NULL; break; }
        pos -= clen;
        memcpy(tmp + pos, comp, clen);
        tmp[--pos] = '/';
        inode_ref(next);
        inode_deref(cur);
        cur = next;
    }
    if (cur) inode_deref(cur);
    if (err) { kfree(tmp); return err; }
    if (tmp[pos] == 0) { tmp[--pos] = '/'; }
    size_t len = strlen(tmp + pos) + 1;
    if (len > size) { kfree(tmp); return -ERANGE; }
    memcpy(buf, tmp + pos, len);
    kfree(tmp);
    return 0;
}

/* ======================= Directory operations ======================= */
int vfs_mkdir(struct inode *start, const char *path, u32 mode, struct inode **out)
{
    struct inode *par; char name[NAME_MAX + 1]; int err;
    if (vfs_resolve_parent(start, path, &par, name, &err) < 0) return err;
    if (!par->ops || !par->ops->mkdir) { inode_deref(par); return -EROFS; }
    if (current) mode &= ~current->umask;
    struct inode *ino = NULL;
    int r = par->ops->mkdir(par, name, mode & 07777, &ino);
    inode_deref(par);
    if (r < 0) return r;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

int vfs_mknod(struct inode *start, const char *path, u32 mode, u32 rdev, struct inode **out)
{
    struct inode *par; char name[NAME_MAX + 1]; int err;
    if (vfs_resolve_parent(start, path, &par, name, &err) < 0) return err;
    if (!par->ops || !par->ops->mknod) { inode_deref(par); return -EROFS; }
    if (current) mode &= ~current->umask;
    struct inode *ino = NULL;
    int r = par->ops->mknod(par, name, mode, rdev, &ino);
    inode_deref(par);
    if (r < 0) return r;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

int vfs_unlink(struct inode *start, const char *path, int rmdir_flag)
{
    if (path_has_trailing_slash(path) && !rmdir_flag) return -ENOTDIR;
    struct inode *par; char name[NAME_MAX + 1]; int err;
    if (vfs_resolve_parent(start, path, &par, name, &err) < 0) return err;
    int r;
    if (rmdir_flag) {
        if (!par->ops || !par->ops->rmdir) r = -EROFS;
        else r = par->ops->rmdir(par, name);
    } else {
        if (!par->ops || !par->ops->unlink) r = -EROFS;
        else r = par->ops->unlink(par, name);
    }
    inode_deref(par);
    return r;
}

int vfs_symlink(struct inode *start, const char *target, const char *path, struct inode **out)
{
    struct inode *par; char name[NAME_MAX + 1]; int err;
    if (vfs_resolve_parent(start, path, &par, name, &err) < 0) return err;
    if (!par->ops || !par->ops->symlink) { inode_deref(par); return -EROFS; }
    struct inode *ino = NULL;
    int r = par->ops->symlink(par, name, target, &ino);
    inode_deref(par);
    if (r < 0) return r;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

int vfs_link(struct inode *oldstart, const char *oldpath, struct inode *newstart, const char *newpath)
{
    int err;
    struct inode *target = vfs_lookup(oldstart, oldpath, 1, &err);
    if (!target) return err;
    struct inode *par; char name[NAME_MAX + 1];
    if (vfs_resolve_parent(newstart, newpath, &par, name, &err) < 0) { inode_deref(target); return err; }
    int r;
    if (!par->ops || !par->ops->link) r = -EROFS;
    else r = par->ops->link(par, name, target);
    inode_deref(par);
    inode_deref(target);
    return r;
}

int vfs_rename(struct inode *oldstart, const char *oldpath, struct inode *newstart, const char *newpath)
{
    struct inode *oldpar, *newpar; char oldname[NAME_MAX + 1], newname[NAME_MAX + 1]; int err;
    if (vfs_resolve_parent(oldstart, oldpath, &oldpar, oldname, &err) < 0) return err;
    if (vfs_resolve_parent(newstart, newpath, &newpar, newname, &err) < 0) {
        inode_deref(oldpar); return err;
    }
    int r;
    if (!oldpar->ops || !oldpar->ops->rename) r = -EROFS;
    else r = oldpar->ops->rename(oldpar, oldname, newpar, newname);
    inode_deref(oldpar);
    inode_deref(newpar);
    return r;
}

int vfs_access(struct inode *start, const char *path, int mode)
{
    int err;
    struct inode *ino = vfs_lookup(start, path, 1, &err);
    if (!ino) return err;
    /* Running as root: permissions are not enforced. */
    (void)mode;
    inode_deref(ino);
    return 0;
}

/* ======================= Mounts ======================= */
int vfs_mount(const char *target_path, const char *fstype, struct inode *start)
{
    int err;
    struct inode *mp = vfs_lookup(start, target_path, 1, &err);
    if (!mp) return err;
    if (!S_ISDIR(mp->mode)) { inode_deref(mp); return -ENOTDIR; }
    if (mp->mounted) { inode_deref(mp); return -EBUSY; }

    struct inode *root = NULL;
    if (strcmp(fstype, "proc") == 0) {
        root = procfs_create_root();
    } else if (strcmp(fstype, "ramfs") == 0 || strcmp(fstype, "tmpfs") == 0) {
        root = ramfs_create_root();
    } else {
        inode_deref(mp);
        return -ENODEV;
    }
    if (!root) { inode_deref(mp); return -ENOMEM; }

    struct mount *m = kzalloc(sizeof(*m));
    if (!m) { inode_deref(root); inode_deref(mp); return -ENOMEM; }
    m->root = root;
    m->mp = mp;
    inode_ref(mp);
    strncpy(m->path, target_path, sizeof(m->path) - 1);
    strncpy(m->fstype, fstype, sizeof(m->fstype) - 1);
    root->mnt = m;
    root->mounted = NULL;
    root->parent = root;
    if (root->name) { kfree(root->name); root->name = kstrdup(""); }
    mp->mounted = m;

    struct mount **pp = &mounts;
    while (*pp) pp = &(*pp)->next;
    *pp = m;
    inode_deref(mp); /* lookup ref; mount holds its own ref */
    return 0;
}

int vfs_umount(struct inode *target)
{
    if (!target || !target->mounted) return -EINVAL;
    struct mount *m = target->mounted;
    if (m == root_mount) return -EBUSY;
    struct mount **pp = &mounts;
    while (*pp && *pp != m) pp = &(*pp)->next;
    if (*pp) *pp = m->next;
    target->mounted = NULL;
    struct inode *root = m->root;
    root->mnt = NULL;
    inode_deref(root);
    inode_deref(m->mp);
    kfree(m);
    return 0;
}

u64 vfs_mounts_text(char *buf, size_t size)
{
    size_t off = 0;
    for (struct mount *m = mounts; m; m = m->next) {
        const char *src = (m == root_mount) ? "rootfs" : m->fstype;
        const char *fs = (m == root_mount) ? "rootfs" : m->fstype;
        int n = ksnprintf(buf + off, off < size ? size - off : 0, "%s %s %s rw,relatime 0 0\n",
                          src, m->path, fs);
        if (n > 0) off += (size_t)n;
        if (off >= size) break;
    }
    return off < size ? off : size;
}
