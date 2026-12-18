#ifndef TINYOS_FS_H
#define TINYOS_FS_H

#include "types.h"
#include "time.h"

struct inode;
struct file;
struct mount;
struct fs_ops;
struct pipe;
struct tty;
struct task;

/* POSIX file mode bits */
#define S_IFMT   0170000
#define S_IFIFO  0010000
#define S_IFCHR  0020000
#define S_IFDIR  0040000
#define S_IFBLK  0060000
#define S_IFREG  0100000
#define S_IFLNK  0120000
#define S_IFSOCK 0140000
#define S_ISUID  0004000
#define S_ISGID  0002000
#define S_ISVTX  0001000

#define S_ISREG(m)  (((m) & S_IFMT) == S_IFREG)
#define S_ISDIR(m)  (((m) & S_IFMT) == S_IFDIR)
#define S_ISCHR(m)  (((m) & S_IFMT) == S_IFCHR)
#define S_ISFIFO(m) (((m) & S_IFMT) == S_IFIFO)
#define S_ISLNK(m)  (((m) & S_IFMT) == S_IFLNK)
#define S_ISBLK(m)  (((m) & S_IFMT) == S_IFBLK)
#define S_ISSOCK(m) (((m) & S_IFMT) == S_IFSOCK)

#define DT_UNKNOWN 0
#define DT_FIFO 1
#define DT_CHR  2
#define DT_DIR  4
#define DT_BLK  6
#define DT_REG  8
#define DT_LNK  10
#define DT_SOCK 12

#define NAME_MAX 255
#define PATH_MAX 4096

/* Device numbers (major << 8 | minor for our small minors) */
#define DEV_MAJOR(r) (((r) >> 8) & 0xFF)
#define DEV_MINOR(r) ((r) & 0xFF)
#define MKDEV(ma, mi) (((ma) << 8) | ((mi) & 0xFF))
#define DEVT_CONSOLE MKDEV(5, 1)
#define DEVT_TTY     MKDEV(5, 0)
#define DEVT_TTYS0   MKDEV(4, 64)
#define DEVT_NULL    MKDEV(1, 3)
#define DEVT_ZERO    MKDEV(1, 5)
#define DEVT_FULL    MKDEV(1, 7)
#define DEVT_RANDOM  MKDEV(1, 8)
#define DEVT_URANDOM MKDEV(1, 9)
#define DEVT_EVENTFD MKDEV(10, 0)
#define DEVT_EPOLL   MKDEV(10, 1)
#define DEVT_SOCKET  MKDEV(10, 2)

struct fs_ops {
    struct inode *(*lookup)(struct inode *dir, const char *name);
    int (*create)(struct inode *dir, const char *name, u32 mode, struct inode **out);
    int (*mkdir)(struct inode *dir, const char *name, u32 mode, struct inode **out);
    int (*unlink)(struct inode *dir, const char *name);
    int (*rmdir)(struct inode *dir, const char *name);
    int (*rename)(struct inode *olddir, const char *oldname,
                  struct inode *newdir, const char *newname);
    int (*symlink)(struct inode *dir, const char *name, const char *target,
                   struct inode **out);
    int (*link)(struct inode *dir, const char *name, struct inode *target);
    int (*mknod)(struct inode *dir, const char *name, u32 mode, u32 rdev,
                 struct inode **out);
    ssize_t (*read)(struct inode *inode, u64 off, void *buf, size_t len);
    ssize_t (*write)(struct inode *inode, u64 off, const void *buf, size_t len);
    int (*truncate)(struct inode *inode, u64 size);
    int (*readdir)(struct inode *dir, u64 index, char *name, size_t namelen,
                   u64 *ino, u8 *dtype);
    void (*release)(struct inode *inode);
};

struct inode {
    u64 ino;
    u32 mode;
    u32 nlink;
    u64 size;
    u32 uid;
    u32 gid;
    u32 rdev;
    int refcount;
    struct fs_ops *ops;
    struct inode *parent;
    char *name;
    struct mount *mounted;  /* a mount is attached on top of this inode */
    struct mount *mnt;      /* this inode is the root of this mount */
    struct timespec atime, mtime, ctime;
    struct pipe *fifo_pipe;
    void *priv;
    int dynamic_read;   /* file size/content produced lazily by ->read (procfs) */
    u64 poll_seq;       /* bumped on readiness-changing activity (epoll edge) */
};

struct file {
    int refcount;
    int flags;
    u64 offset;
    struct inode *inode;
    int pipe_write; /* for FIFO/pipe ends: 0 read end, 1 write end */
};

struct mount {
    struct inode *root;
    struct inode *mp;       /* mountpoint inode in the parent fs */
    char path[256];
    char fstype[16];
    struct mount *next;
};

struct kstat {
    u64 st_dev;
    u64 st_ino;
    u64 st_nlink;
    u32 st_mode;
    u32 st_uid;
    u32 st_gid;
    u32 __pad0;
    u64 st_rdev;
    s64 st_size;
    s64 st_blksize;
    s64 st_blocks;
    u64 st_atime;
    u64 st_atime_nsec;
    u64 st_mtime;
    u64 st_mtime_nsec;
    u64 st_ctime;
    u64 st_ctime_nsec;
    s64 __unused[3];
};

struct kstatfs {
    s64 f_type;
    s64 f_bsize;
    u64 f_blocks;
    u64 f_bfree;
    u64 f_bavail;
    u64 f_files;
    u64 f_ffree;
    s32 f_fsid[2];
    s64 f_namelen;
    s64 f_frsize;
    s64 f_flags;
    s64 f_spare[4];
};

struct linux_dirent64 {
    u64 d_ino;
    s64 d_off;
    u16 d_reclen;
    u8 d_type;
    char d_name[];
} PACKED;

extern struct fs_ops ramfs_ops;
extern struct fs_ops procfs_ops;
extern struct mount *root_mount;
extern struct mount *mounts;
extern char boot_cmdline[512];

/* VFS core */
void vfs_init(void);
struct inode *inode_alloc(u32 mode, struct fs_ops *ops);
void inode_ref(struct inode *inode);
void inode_deref(struct inode *inode);
struct inode *vfs_lookup(struct inode *start, const char *path, int follow_last, int *err);
struct inode *vfs_lookup_nofollow(struct inode *start, const char *path, int *err);
int vfs_resolve_parent(struct inode *start, const char *path, struct inode **parent,
                       char *name, int *err);
struct file *file_alloc(struct inode *inode, int flags);
void file_ref(struct file *f);
void file_deref(struct file *f);
int vfs_openat(struct inode *start, const char *path, int flags, u32 mode,
               struct file **out);
ssize_t vfs_file_read(struct file *f, void *buf, size_t count);
ssize_t vfs_file_write(struct file *f, const void *buf, size_t count);
ssize_t vfs_pread(struct file *f, void *buf, size_t count, u64 off);
ssize_t vfs_pwrite(struct file *f, const void *buf, size_t count, u64 off);
s64 vfs_lseek(struct file *f, s64 off, int whence);
int vfs_getdents64(struct file *f, void *kbuf, size_t count);
int vfs_ioctl(struct file *f, unsigned int cmd, u64 arg);
int vfs_readlink(struct inode *inode, char *buf, size_t size);
int vfs_stat(struct inode *inode, struct kstat *st);
int vfs_statfs(struct inode *inode, struct kstatfs *st);
int vfs_truncate(struct inode *inode, u64 size);
int vfs_getcwd(struct inode *cwd, char *buf, size_t size);
int vfs_mount(const char *target_path, const char *fstype, struct inode *start);
int vfs_umount(struct inode *target);
u64 vfs_mounts_text(char *buf, size_t size);
struct inode *vfs_create_special(u32 mode, u32 rdev);

/* path operations: start = directory for relative paths (AT_FDCWD resolved by caller) */
int vfs_mkdir(struct inode *start, const char *path, u32 mode, struct inode **out);
int vfs_mknod(struct inode *start, const char *path, u32 mode, u32 rdev, struct inode **out);
int vfs_unlink(struct inode *start, const char *path, int rmdir_flag);
int vfs_rename(struct inode *start, const char *oldpath, struct inode *newstart,
               const char *newpath);
int vfs_symlink(struct inode *start, const char *target, const char *path, struct inode **out);
int vfs_link(struct inode *oldstart, const char *oldpath, struct inode *newstart,
             const char *newpath);
int vfs_access(struct inode *start, const char *path, int mode);

/* ramfs (also used for the initramfs root) */
struct inode *ramfs_create_root(void);
int ramfs_write_file(struct inode *file, const void *data, u64 off, size_t len);
int ramfs_mkdir_p(struct inode *dir, const char *path, u32 mode, struct inode **out);
void vfs_set_root(struct mount *m);
struct inode *vfs_root_inode(void);

/* procfs */
struct inode *procfs_create_root(void);

/* pipes */
struct pipe;
int pipe_create(struct file **rf, struct file **wf);
struct pipe *pipe_alloc(void);
void pipe_free(struct pipe *p);
struct pipe *pipe_fifo_get(struct inode *inode);
void pipe_fifo_open(struct pipe *p, int for_write);
void pipe_fifo_close(struct pipe *p, int for_write);
ssize_t pipe_read(struct pipe *p, void *buf, size_t count, int nonblock);
ssize_t pipe_write(struct pipe *p, const void *buf, size_t count, int nonblock);
int pipe_poll(struct pipe *p, int is_write);
int pipe_readable_count(struct pipe *p);
int fifo_file_open(struct file *f, struct inode *inode, int flags);

/* eventfd / epoll */
int eventfd_create(struct file **out, u64 initval, int nonblock, int cloexec);
ssize_t eventfd_read(struct inode *ino, void *buf, size_t count, int nonblock);
ssize_t eventfd_write(struct inode *ino, const void *buf, size_t count, int nonblock);
int eventfd_poll(struct inode *ino);
int epoll_create(struct file **out, int cloexec);
int epoll_ctl(struct file *epf, int op, int fd, u64 uevent);
s64 epoll_wait(struct file *epf, u64 uevents, int maxevents, int timeout_ms);
int close_range(unsigned int first, unsigned int last, unsigned int flags);
int file_poll_events(struct file *f, short events);

/* initramfs */
struct phys_region;
void initramfs_load(u64 cpio_phys, u64 cpio_size);

/* misc kernel info */
u64 random_u64(void);
int klog_read(char *buf, size_t len, int clear);
size_t klog_size(void);
void power_off(void);
void reboot_machine(void);

void net_init(void);
void net_poll(void);
int socket_create(struct file **out, int domain, int type, int protocol, int nonblock);
int socket_is(struct file *f);
int socket_connect_user(struct file *f, u64 uaddr, int len);
int socket_bind_user(struct file *f, u64 uaddr, int len);
int socket_listen_file(struct file *f, int backlog);
int socket_accept_user(struct file *f, u64 uaddr, u64 ualenptr, int flags);
int socket_getname_user(struct file *f, u64 uaddr, u64 ulenptr, int peer);
int socket_setsockopt_file(struct file *f, int level, int optname, u64 val, int len);
int socket_getsockopt_file(struct file *f, int level, int optname, u64 val, u64 lenptr);
int socket_shutdown_file(struct file *f, int how);
int socket_sendto_user(struct file *f, u64 ubuf, size_t len, int flags, u64 uaddr, int alen);
int socket_recvfrom_user(struct file *f, u64 ubuf, size_t len, int flags, u64 uaddr, u64 ualenptr);
int socket_sendmsg_user(struct file *f, u64 umsg, int flags);
int socket_recvmsg_user(struct file *f, u64 umsg, int flags);
ssize_t socket_read_file(struct file *f, void *buf, size_t count);
ssize_t socket_write_file(struct file *f, const void *buf, size_t count);
short socket_poll(struct inode *ino);

#endif
