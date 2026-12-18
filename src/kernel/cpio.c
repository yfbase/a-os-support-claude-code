#include "fs.h"
#include "mm.h"
#include "string.h"
#include "errno.h"
#include "printk.h"

static u32 hexval(const char *p, int n)
{
    u32 v = 0;
    for (int i = 0; i < n; i++) {
        char c = p[i];
        v <<= 4;
        if (c >= '0' && c <= '9') v |= (u32)(c - '0');
        else if (c >= 'a' && c <= 'f') v |= (u32)(c - 'a' + 10);
        else if (c >= 'A' && c <= 'F') v |= (u32)(c - 'A' + 10);
    }
    return v;
}

static struct inode *ensure_dir_path(struct inode *root, const char *path)
{
    struct inode *cur = root;
    inode_ref(cur);
    char buf[PATH_MAX];
    if (strlen(path) >= sizeof(buf)) { inode_deref(cur); return NULL; }
    strcpy(buf, path);
    char *s = buf;
    while (*s) {
        while (*s == '/') s++;
        if (!*s) break;
        char *slash = strchr(s, '/');
        if (slash) *slash = 0;
        int err;
        struct inode *child = vfs_lookup(cur, s, 1, &err);
        if (!child) {
            if (err == -ENOENT) {
                struct inode *nd = NULL;
                int r = vfs_mkdir(cur, s, 0755, &nd);
                if (r < 0) { inode_deref(cur); return NULL; }
                child = nd;
            } else {
                inode_deref(cur);
                return NULL;
            }
        }
        inode_deref(cur);
        cur = child;
        if (!slash) break;
        s = slash + 1;
    }
    return cur;
}

static void cpio_add_entry(struct inode *root, const char *name, u32 mode, u32 rdev,
                           const u8 *data, size_t size)
{
    /* strip leading ./ or / */
    while (name[0] == '/') name++;
    while (name[0] == '.' && name[1] == '/') name += 2;
    while (name[0] == '/') name++;
    if (!name[0] || strcmp(name, ".") == 0) return;
    size_t len = strlen(name);
    while (len > 1 && name[len - 1] == '/') len--;
    char path[PATH_MAX];
    if (len >= sizeof(path)) return;
    memcpy(path, name, len);
    path[len] = 0;

    char *slash = strrchr(path, '/');
    struct inode *parent;
    const char *base;
    if (slash) {
        *slash = 0;
        parent = ensure_dir_path(root, *path ? path : "/");
        base = slash + 1;
    } else {
        parent = root;
        inode_ref(parent);
        base = path;
    }
    if (!parent) { kprintf("initramfs: cannot create parent for %s\n", name); return; }
    if (!base[0]) { inode_deref(parent); return; }

    int err;
    struct inode *ex = vfs_lookup(parent, base, 0, &err);
    if (ex) {
        int both_dir = S_ISDIR(ex->mode) && S_ISDIR(mode);
        inode_deref(ex);
        if (both_dir) { inode_deref(parent); return; }
        if (S_ISDIR(mode)) { inode_deref(parent); return; }
        if (parent->ops && parent->ops->unlink) parent->ops->unlink(parent, base);
    }

    struct inode *ino = NULL;
    u32 perm = mode & 07777;
    int r = -EINVAL;
    if (!parent->ops) { inode_deref(parent); return; }
    if (S_ISDIR(mode)) {
        r = parent->ops->mkdir ? parent->ops->mkdir(parent, base, perm, &ino) : -EROFS;
    } else if (S_ISREG(mode)) {
        r = parent->ops->create ? parent->ops->create(parent, base, perm, &ino) : -EROFS;
        if (r == 0 && ino && size > 0) ramfs_write_file(ino, data, 0, size);
    } else if (S_ISLNK(mode)) {
        char target[PATH_MAX];
        if (size < sizeof(target)) {
            memcpy(target, data, size);
            target[size] = 0;
            r = parent->ops->symlink ? parent->ops->symlink(parent, base, target, &ino) : -EROFS;
        }
    } else if (S_ISCHR(mode) || S_ISFIFO(mode) || S_ISBLK(mode)) {
        r = parent->ops->mknod ? parent->ops->mknod(parent, base, mode & (S_IFMT | 07777), rdev, &ino) : -EROFS;
    }
    if (r < 0) kprintf("initramfs: failed to add %s (%d)\n", name, r);
    if (ino) inode_deref(ino);
    inode_deref(parent);
}

void initramfs_load(u64 cpio_phys, u64 cpio_size)
{
    const u8 *data = phys_to_virt(cpio_phys);
    u64 off = 0;
    int count = 0;
    struct inode *root = vfs_root_inode();
    while (off + 110 <= cpio_size) {
        const char *hdr = (const char *)(data + off);
        if (memcmp(hdr, "070701", 6) != 0 && memcmp(hdr, "070702", 6) != 0) {
            kprintf("initramfs: bad cpio magic at offset %llu\n", off);
            break;
        }
        u32 mode = hexval(hdr + 14, 8);
        u32 filesize = hexval(hdr + 54, 8);
        u32 rdevmajor = hexval(hdr + 78, 8);
        u32 rdevminor = hexval(hdr + 86, 8);
        u32 namesize = hexval(hdr + 94, 8);
        if (namesize == 0 || off + 110 + namesize > cpio_size) break;
        const char *name = hdr + 110;
        u64 name_end = ALIGN_UP(off + 110 + namesize, 4);
        u64 data_end = ALIGN_UP(name_end + filesize, 4);
        if (name_end + filesize > cpio_size) break;
        if (strcmp(name, "TRAILER!!!") == 0) break;
        char clean[PATH_MAX];
        size_t nlen = strnlen(name, namesize);
        if (nlen >= sizeof(clean)) nlen = sizeof(clean) - 1;
        memcpy(clean, name, nlen);
        clean[nlen] = 0;
        if (filesize == 0 && clean[0] == '.') {
            /* handled inside cpio_add_entry */
        }
        cpio_add_entry(root, clean, mode, MKDEV(rdevmajor, rdevminor), data + name_end, filesize);
        count++;
        off = data_end;
    }
    kprintf("[initramfs] loaded %d entries from cpio\n", count);
}
