#include "fs.h"
#include "mm.h"
#include "string.h"
#include "errno.h"
#include "printk.h"
#include "fcntl.h"

struct ramfs_dentry {
    char *name;
    struct inode *inode;
    struct ramfs_dentry *next;
};

struct ramfs_priv {
    struct ramfs_dentry *children;
    u8 **pages;
    u64 cap;
};

static struct inode *ramfs_new_child(struct inode *dir, const char *name, u32 mode);

static struct ramfs_dentry *find_dentry(struct inode *dir, const char *name)
{
    if (!dir || !dir->priv) return NULL;
    struct ramfs_priv *dp = dir->priv;
    for (struct ramfs_dentry *d = dp->children; d; d = d->next)
        if (strcmp(d->name, name) == 0) return d;
    return NULL;
}

static int add_dentry(struct inode *dir, const char *name, struct inode *ino)
{
    struct ramfs_priv *dp = dir->priv;
    struct ramfs_dentry *d = kzalloc(sizeof(*d));
    if (!d) return -ENOMEM;
    d->name = kstrdup(name);
    if (!d->name) { kfree(d); return -ENOMEM; }
    d->inode = ino;
    d->next = NULL;
    if (!dp->children) {
        dp->children = d;
    } else {
        struct ramfs_dentry *p = dp->children;
        while (p->next) p = p->next;
        p->next = d;
    }
    return 0;
}

struct inode *ramfs_create_root(void)
{
    struct inode *root = inode_alloc(S_IFDIR | 0755, &ramfs_ops);
    if (!root) return NULL;
    root->priv = kzalloc(sizeof(struct ramfs_priv));
    root->parent = root;
    root->name = kstrdup("");
    root->nlink = 2;
    return root;
}

static struct inode *ramfs_new_child(struct inode *dir, const char *name, u32 mode)
{
    if (!dir || !S_ISDIR(dir->mode) || !dir->priv) return NULL;
    if (find_dentry(dir, name)) return NULL;
    struct inode *ino = inode_alloc(mode, &ramfs_ops);
    if (!ino) return NULL;
    ino->priv = kzalloc(sizeof(struct ramfs_priv));
    if (!ino->priv) { kfree(ino); return NULL; }
    ino->parent = dir;
    ino->name = kstrdup(name);
    ino->nlink = S_ISDIR(mode) ? 2 : 1;
    if (add_dentry(dir, name, ino) < 0) {
        kfree(ino->name); kfree(ino->priv); kfree(ino);
        return NULL;
    }
    inode_ref(ino); /* reference returned to caller; initial ref belongs to dentry */
    return ino;
}

static u8 *ramfs_get_page(struct ramfs_priv *rp, u64 idx, int create)
{
    if (idx >= rp->cap) {
        if (!create) return NULL;
        u64 newcap = rp->cap ? rp->cap * 2 : 16;
        while (newcap <= idx) newcap *= 2;
        u8 **np = krealloc(rp->pages, (size_t)newcap * sizeof(u8 *));
        if (!np) return NULL;
        memset(np + rp->cap, 0, (size_t)(newcap - rp->cap) * sizeof(u8 *));
        rp->pages = np;
        rp->cap = newcap;
    }
    if (!rp->pages[idx]) {
        if (!create) return NULL;
        u64 pa = pmm_alloc_page();
        if (!pa) return NULL;
        rp->pages[idx] = phys_to_virt(pa);
    }
    return rp->pages[idx];
}

int ramfs_write_file(struct inode *file, const void *data, u64 off, size_t len)
{
    if (!S_ISREG(file->mode) && !S_ISLNK(file->mode)) return -EINVAL;
    struct ramfs_priv *rp = file->priv;
    const u8 *src = data;
    size_t done = 0;
    while (done < len) {
        u64 pos = off + done;
        u64 idx = pos / PAGE_SIZE;
        u64 poff = pos % PAGE_SIZE;
        size_t n = MIN(len - done, (size_t)(PAGE_SIZE - poff));
        u8 *page = ramfs_get_page(rp, idx, 1);
        if (!page) return done ? (int)done : -ENOMEM;
        memcpy(page + poff, src + done, n);
        done += n;
    }
    if (off + len > file->size) file->size = off + len;
    return 0;
}

static ssize_t ramfs_read(struct inode *inode, u64 off, void *buf, size_t len)
{
    struct ramfs_priv *rp = inode->priv;
    u8 *dst = buf;
    if (off >= inode->size) return 0;
    if (len > inode->size - off) len = (size_t)(inode->size - off);
    size_t done = 0;
    while (done < len) {
        u64 pos = off + done;
        u64 idx = pos / PAGE_SIZE;
        u64 poff = pos % PAGE_SIZE;
        size_t n = MIN(len - done, (size_t)(PAGE_SIZE - poff));
        u8 *page = ramfs_get_page(rp, idx, 0);
        if (page) memcpy(dst + done, page + poff, n);
        else memset(dst + done, 0, n);
        done += n;
    }
    return (ssize_t)done;
}

static ssize_t ramfs_write(struct inode *inode, u64 off, const void *buf, size_t len)
{
    int r = ramfs_write_file(inode, buf, off, len);
    return r < 0 ? r : (ssize_t)len;
}

static int ramfs_truncate(struct inode *inode, u64 size)
{
    struct ramfs_priv *rp = inode->priv;
    u64 keep = (size + PAGE_SIZE - 1) / PAGE_SIZE;
    for (u64 i = keep; i < rp->cap; i++) {
        if (rp->pages[i]) {
            pmm_free_page(virt_to_phys(rp->pages[i]));
            rp->pages[i] = NULL;
        }
    }
    if (size < inode->size && (size % PAGE_SIZE) && keep > 0) {
        u8 *page = ramfs_get_page(rp, keep - 1, 0);
        if (page) memset(page + (size % PAGE_SIZE), 0, PAGE_SIZE - (size % PAGE_SIZE));
    }
    inode->size = size;
    return 0;
}

static struct inode *ramfs_lookup(struct inode *dir, const char *name)
{
    if (!S_ISDIR(dir->mode)) return NULL;
    struct ramfs_dentry *d = find_dentry(dir, name);
    if (!d) return NULL;
    inode_ref(d->inode);
    return d->inode;
}

static int ramfs_create(struct inode *dir, const char *name, u32 mode, struct inode **out)
{
    if (!S_ISDIR(dir->mode)) return -ENOTDIR;
    if (find_dentry(dir, name)) return -EEXIST;
    struct inode *ino = ramfs_new_child(dir, name, S_IFREG | (mode & 07777));
    if (!ino) return -ENOMEM;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

static int ramfs_mkdir(struct inode *dir, const char *name, u32 mode, struct inode **out)
{
    if (!S_ISDIR(dir->mode)) return -ENOTDIR;
    if (find_dentry(dir, name)) return -EEXIST;
    struct inode *ino = ramfs_new_child(dir, name, S_IFDIR | (mode & 07777));
    if (!ino) return -ENOMEM;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

static int ramfs_symlink(struct inode *dir, const char *name, const char *target, struct inode **out)
{
    if (!S_ISDIR(dir->mode)) return -ENOTDIR;
    if (find_dentry(dir, name)) return -EEXIST;
    struct inode *ino = ramfs_new_child(dir, name, S_IFLNK | 0777);
    if (!ino) return -ENOMEM;
    ramfs_write_file(ino, target, 0, strlen(target));
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

static int ramfs_mknod(struct inode *dir, const char *name, u32 mode, u32 rdev, struct inode **out)
{
    if (!S_ISDIR(dir->mode)) return -ENOTDIR;
    if (find_dentry(dir, name)) return -EEXIST;
    u32 type = mode & S_IFMT;
    if (type == 0) type = S_IFREG;
    if (type != S_IFCHR && type != S_IFIFO && type != S_IFREG && type != S_IFBLK)
        return -EINVAL;
    struct inode *ino = ramfs_new_child(dir, name, type | (mode & 07777));
    if (!ino) return -ENOMEM;
    ino->rdev = rdev;
    if (out) *out = ino; else inode_deref(ino);
    return 0;
}

static int ramfs_unlink(struct inode *dir, const char *name)
{
    struct ramfs_priv *dp = dir->priv;
    struct ramfs_dentry **pp = &dp->children;
    while (*pp && strcmp((*pp)->name, name) != 0) pp = &(*pp)->next;
    if (!*pp) return -ENOENT;
    struct ramfs_dentry *d = *pp;
    if (S_ISDIR(d->inode->mode)) return -EISDIR;
    *pp = d->next;
    struct inode *ino = d->inode;
    kfree(d->name);
    kfree(d);
    if (ino->nlink > 0) ino->nlink--;
    inode_deref(ino);
    return 0;
}

static int ramfs_rmdir(struct inode *dir, const char *name)
{
    struct ramfs_priv *dp = dir->priv;
    struct ramfs_dentry **pp = &dp->children;
    while (*pp && strcmp((*pp)->name, name) != 0) pp = &(*pp)->next;
    if (!*pp) return -ENOENT;
    struct ramfs_dentry *d = *pp;
    if (!S_ISDIR(d->inode->mode)) return -ENOTDIR;
    struct ramfs_priv *cp = d->inode->priv;
    if (cp->children) return -ENOTEMPTY;
    *pp = d->next;
    struct inode *ino = d->inode;
    kfree(d->name);
    kfree(d);
    ino->nlink = 0;
    inode_deref(ino);
    return 0;
}

static void detach_dentry(struct inode *dir, struct ramfs_dentry *target)
{
    struct ramfs_priv *dp = dir->priv;
    struct ramfs_dentry **pp = &dp->children;
    while (*pp && *pp != target) pp = &(*pp)->next;
    if (*pp) *pp = target->next;
}

static int ramfs_rename(struct inode *olddir, const char *oldname,
                        struct inode *newdir, const char *newname)
{
    if (olddir->ops != &ramfs_ops || newdir->ops != &ramfs_ops) return -EXDEV;
    struct ramfs_dentry *old = find_dentry(olddir, oldname);
    if (!old) return -ENOENT;
    struct inode *ino = old->inode;
    if (olddir == newdir && strcmp(oldname, newname) == 0) return 0;

    struct ramfs_dentry *existing = find_dentry(newdir, newname);
    if (existing) {
        if (existing->inode == ino) return 0;
        struct inode *t = existing->inode;
        if (S_ISDIR(ino->mode) && !S_ISDIR(t->mode)) return -ENOTDIR;
        if (!S_ISDIR(ino->mode) && S_ISDIR(t->mode)) return -EISDIR;
        if (S_ISDIR(t->mode)) {
            struct ramfs_priv *tp = t->priv;
            if (tp->children) return -ENOTEMPTY;
        }
        detach_dentry(newdir, existing);
        kfree(existing->name);
        kfree(existing);
        if (t->nlink > 0) t->nlink--;
        inode_deref(t);
    }

    detach_dentry(olddir, old);
    char *nn = kstrdup(newname);
    if (!nn) return -ENOMEM;
    kfree(old->name);
    old->name = nn;
    old->next = NULL;
    struct ramfs_priv *ndp = newdir->priv;
    if (!ndp->children) ndp->children = old;
    else {
        struct ramfs_dentry *p = ndp->children;
        while (p->next) p = p->next;
        p->next = old;
    }
    ino->parent = newdir;
    kfree(ino->name);
    ino->name = kstrdup(newname);
    return 0;
}

static int ramfs_link(struct inode *dir, const char *name, struct inode *target)
{
    if (S_ISDIR(target->mode)) return -EPERM;
    if (find_dentry(dir, name)) return -EEXIST;
    if (add_dentry(dir, name, target) < 0) return -ENOMEM;
    inode_ref(target);
    target->nlink++;
    return 0;
}

static int ramfs_readdir(struct inode *dir, u64 index, char *name, size_t namelen,
                         u64 *ino, u8 *dtype)
{
    struct ramfs_priv *dp = dir->priv;
    u64 i = 0;
    for (struct ramfs_dentry *d = dp->children; d; d = d->next, i++) {
        if (i == index) {
            strncpy(name, d->name, namelen - 1);
            name[namelen - 1] = 0;
            *ino = d->inode->ino;
            u32 m = d->inode->mode & S_IFMT;
            *dtype = m == S_IFREG ? DT_REG : m == S_IFDIR ? DT_DIR : m == S_IFCHR ? DT_CHR :
                     m == S_IFIFO ? DT_FIFO : m == S_IFLNK ? DT_LNK : DT_UNKNOWN;
            return 0;
        }
    }
    return -ENOENT;
}

static void ramfs_release(struct inode *inode)
{
    struct ramfs_priv *rp = inode->priv;
    if (rp) {
        struct ramfs_dentry *d = rp->children;
        while (d) {
            struct ramfs_dentry *next = d->next;
            kfree(d->name);
            if (d->inode) inode_deref(d->inode);
            kfree(d);
            d = next;
        }
        for (u64 i = 0; i < rp->cap; i++) {
            if (rp->pages && rp->pages[i]) pmm_free_page(virt_to_phys(rp->pages[i]));
        }
        kfree(rp->pages);
        kfree(rp);
    }
    if (inode->fifo_pipe) {
        pipe_free(inode->fifo_pipe);
        inode->fifo_pipe = NULL;
    }
    kfree(inode->name);
    kfree(inode);
}

struct fs_ops ramfs_ops = {
    .lookup = ramfs_lookup,
    .create = ramfs_create,
    .mkdir = ramfs_mkdir,
    .unlink = ramfs_unlink,
    .rmdir = ramfs_rmdir,
    .rename = ramfs_rename,
    .symlink = ramfs_symlink,
    .link = ramfs_link,
    .mknod = ramfs_mknod,
    .read = ramfs_read,
    .write = ramfs_write,
    .truncate = ramfs_truncate,
    .readdir = ramfs_readdir,
    .release = ramfs_release,
};
