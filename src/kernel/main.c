#include "types.h"
#include "x86.h"
#include "string.h"
#include "printk.h"
#include "mm.h"
#include "cpu.h"
#include "sched.h"
#include "signal.h"
#include "fs.h"
#include "tty.h"
#include "drivers.h"
#include "time.h"
#include "errno.h"

extern char _kernel_end[];
extern char _kernel_phys_end[];

char boot_cmdline[512];
char init_path[256] = "/init";

struct mb1_info {
    u32 flags;
    u32 mem_lower;
    u32 mem_upper;
    u32 boot_device;
    u32 cmdline;
    u32 mods_count;
    u32 mods_addr;
    u32 syms[4];
    u32 mmap_length;
    u32 mmap_addr;
    u32 drives_length;
    u32 drives_addr;
    u32 config_table;
    u32 boot_loader_name;
    u32 apm_table;
} PACKED;

struct mb1_module {
    u32 mod_start;
    u32 mod_end;
    u32 string;
    u32 reserved;
} PACKED;

struct mb1_mmap {
    u32 size;
    u64 addr;
    u64 len;
    u32 type;
} PACKED;

static struct phys_region regions[MAX_PHYS_REGIONS];
static int nr_regions;

static void add_region(u64 start, u64 end, int usable)
{
    if (nr_regions >= MAX_PHYS_REGIONS) return;
    regions[nr_regions].start = start;
    regions[nr_regions].end = end;
    regions[nr_regions].usable = usable;
    nr_regions++;
}

static void parse_cmdline(const char *cmd)
{
    strncpy(boot_cmdline, cmd ? cmd : "", sizeof(boot_cmdline) - 1);
    boot_cmdline[sizeof(boot_cmdline) - 1] = 0;
    const char *p = boot_cmdline;
    while (*p) {
        while (*p == ' ') p++;
        if (strncmp(p, "init=", 5) == 0) {
            const char *q = p + 5;
            size_t n = 0;
            while (q[n] && q[n] != ' ' && n + 1 < sizeof(init_path)) {
                init_path[n] = q[n];
                n++;
            }
            init_path[n] = 0;
        }
        while (*p && *p != ' ') p++;
    }
}

void kernel_entry(u32 magic, u32 info) NORETURN;

void kernel_entry(u32 magic, u32 info)
{
    serial_init();
    kprintf("\n[TinyOS] booting x86_64 monolithic kernel\n");

    u64 info_phys = info;
    struct mb1_info *mb = (struct mb1_info *)(u64)info_phys;
    u64 kernel_end = (u64)_kernel_phys_end;
    kprintf("[boot] multiboot magic=%x info=%llx kernel_phys=%llx..%llx\n", magic, info_phys,
            (u64)KERNEL_PHYS_BASE, kernel_end);

    u64 max_phys = 0;
    u64 initrd_start = 0, initrd_end = 0;

    if (magic != 0x2BADB002) panic("unsupported boot magic %x", magic);
    if (mb->flags & (1u << 2)) parse_cmdline((const char *)(u64)mb->cmdline);
    else boot_cmdline[0] = 0;

    if (mb->flags & (1u << 6)) {
        u32 off = 0;
        while (off < mb->mmap_length) {
            struct mb1_mmap *e = (struct mb1_mmap *)(u64)(mb->mmap_addr + off);
            add_region(e->addr, e->addr + e->len, e->type == 1);
            if (e->type == 1 && e->addr + e->len > max_phys) max_phys = e->addr + e->len;
            off += e->size + 4;
        }
    } else if (mb->flags & 1) {
        u64 end = 0x100000ULL + (u64)mb->mem_upper * 1024;
        add_region(0x100000, end, 1);
        max_phys = end;
    } else {
        add_region(0x100000, 128 * 1024 * 1024ULL, 1);
        max_phys = 128 * 1024 * 1024ULL;
    }
    if (mb->flags & (1u << 3)) {
        struct mb1_module *mods = (struct mb1_module *)(u64)mb->mods_addr;
        if (mb->mods_count > 0) {
            initrd_start = mods[0].mod_start;
            initrd_end = mods[0].mod_end;
        }
    }
    if (max_phys > PHYS_MAP_MAX) max_phys = PHYS_MAP_MAX;
    max_phys = ALIGN_UP(max_phys, 0x200000UL);
    kprintf("[boot] usable regions=%d max_phys=%llu MiB initrd=%llx..%llx cmdline='%s'\n",
            nr_regions, max_phys >> 20, initrd_start, initrd_end, boot_cmdline);

    fpu_init();
    vmm_init(max_phys);
    pmm_init(regions, nr_regions, max_phys, initrd_start, initrd_end, info_phys, info_phys + 4096);
    kheap_init();

    kprintf("[mem] physical pages=%llu free=%llu (%llu MiB)\n",
            pmm_total_pages(), pmm_free_count(), (pmm_free_count() * PAGE_SIZE) >> 20);

    gdt_init();
    idt_init();
    sched_init();
    boot_epoch = rtc_read_epoch();
    tty_init();
    vfs_init();
    net_init();

    if (initrd_end <= initrd_start) panic("no initramfs module (pass -initrd rootfs.cpio)");
    initramfs_load(initrd_start, initrd_end - initrd_start);

    serial_init();
    serial_enable_irq();
    pic_init();
    pit_init(HZ);
    syscall_msr_init();
    pic_unmask(0);
    pic_unmask(4);

    static char *argv[] = { "/init", NULL };
    static char *envp[] = {
        "PATH=/bin:/sbin:/usr/bin:/usr/sbin",
        "HOME=/",
        "TERM=linux",
        "USER=root",
        "LOGNAME=root",
        "SHELL=/bin/sh",
        "PWD=/",
        NULL
    };
    argv[0] = init_path;
    int r = kernel_exec_init(init_path, argv, envp);
    if (r < 0) {
        kprintf("[kernel] trying fallback /bin/sh\n");
        static char *sh_argv[] = { "/bin/sh", NULL };
        r = kernel_exec_init("/bin/sh", sh_argv, envp);
        if (r < 0) panic("cannot start init process: %d", r);
    }
    kprintf("[kernel] starting init '%s'; spawning idle loop\n", init_path);

    sti();
    for (;;) {
        schedule();
        sti();
        hlt();
        cli();
    }
}
