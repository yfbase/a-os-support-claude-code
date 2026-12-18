#include "cpu.h"
#include "x86.h"
#include "string.h"
#include "printk.h"

struct gdt_entry {
    u16 limit_low;
    u16 base_low;
    u8 base_mid;
    u8 access;
    u8 gran;
    u8 base_high;
} PACKED;

struct tss64 {
    u32 reserved0;
    u64 rsp0;
    u64 rsp1;
    u64 rsp2;
    u64 reserved1;
    u64 ist[7];
    u64 reserved2;
    u16 reserved3;
    u16 iomap_base;
} PACKED;

struct gdtr {
    u16 limit;
    u64 base;
} PACKED;

static struct gdt_entry gdt[7] __attribute__((aligned(16)));
static struct tss64 tss __attribute__((aligned(16)));
struct cpu_local cpu_local;
u64 syscall_kstack;

extern void gdt_flush(u64 gdtr_addr, u16 tss_sel);

static void set_gdt(int i, u32 base, u32 limit, u8 access, u8 gran)
{
    gdt[i].limit_low = limit & 0xFFFF;
    gdt[i].base_low = base & 0xFFFF;
    gdt[i].base_mid = (base >> 16) & 0xFF;
    gdt[i].access = access;
    gdt[i].gran = ((limit >> 16) & 0x0F) | (gran & 0xF0);
    gdt[i].base_high = (base >> 24) & 0xFF;
}

void gdt_init(void)
{
    memset(gdt, 0, sizeof(gdt));
    memset(&tss, 0, sizeof(tss));
    set_gdt(1, 0, 0xFFFFF, 0x9A, 0xAF); /* 0x08 kernel code, long mode */
    set_gdt(2, 0, 0xFFFFF, 0x92, 0xCF); /* 0x10 kernel data */
    set_gdt(3, 0, 0xFFFFF, 0xF2, 0xCF); /* 0x18 user data (0x1B) */
    set_gdt(4, 0, 0xFFFFF, 0xFA, 0xAF); /* 0x20 user code (0x23) */
    u64 tss_addr = (u64)&tss;
    u32 limit = sizeof(tss) - 1;
    set_gdt(5, (u32)tss_addr, limit, 0x89, 0x00); /* 0x28 TSS low */
    /* 16-byte TSS descriptor: upper 8 bytes hold base[63:32]. */
    ((u64 *)gdt)[6] = tss_addr >> 32;
    tss.iomap_base = sizeof(tss);

    struct gdtr gdtr = { sizeof(gdt) - 1, (u64)gdt };
    gdt_flush((u64)&gdtr, 0x28);
    tss_set_rsp0((u64)&boot_stack_top);
}

void tss_set_rsp0(u64 rsp)
{
    tss.rsp0 = rsp;
}

/* ======================= IDT ======================= */
struct idt_entry {
    u16 off_low;
    u16 sel;
    u8 ist;
    u8 type;
    u16 off_mid;
    u32 off_high;
    u32 zero;
} PACKED;

struct idtr {
    u16 limit;
    u64 base;
} PACKED;

static struct idt_entry idt[256] __attribute__((aligned(16)));

static void set_idt(int vec, u64 handler)
{
    idt[vec].off_low = handler & 0xFFFF;
    idt[vec].sel = 0x08;
    idt[vec].ist = 0;
    idt[vec].type = 0x8E; /* present, DPL0, interrupt gate */
    idt[vec].off_mid = (handler >> 16) & 0xFFFF;
    idt[vec].off_high = (handler >> 32) & 0xFFFFFFFF;
    idt[vec].zero = 0;
}

extern void isr_default(void);

void idt_init(void)
{
    memset(idt, 0, sizeof(idt));
    for (int i = 0; i < 48; i++) set_idt(i, (u64)isr_stub_table[i]);
    for (int i = 48; i < 256; i++) set_idt(i, (u64)isr_default);
    struct idtr idtr = { sizeof(idt) - 1, (u64)idt };
    __asm__ volatile("lidt (%0)" : : "r"(&idtr) : "memory");
}

/* ======================= Syscall MSRs ======================= */
extern void syscall_entry(void);
extern char boot_stack_top[];

void syscall_msr_init(void)
{
    u64 efer = rdmsr(MSR_EFER);
    efer |= 1; /* SCE */
    wrmsr(MSR_EFER, efer);
    /* STAR: kernel CS = 0x08, user CS base = 0x10 (user CS = 0x20|3) */
    wrmsr(MSR_STAR, (0x10UL << 48) | (0x08UL << 32));
    wrmsr(MSR_LSTAR, (u64)syscall_entry);
    wrmsr(MSR_CSTAR, 0);
    wrmsr(MSR_SFMASK, 0x47700UL); /* IF, TF, DF, IOPL, NT, AC */
    wrmsr(MSR_GS_BASE, (u64)&cpu_local);
    wrmsr(MSR_KERNEL_GS_BASE, 0);
    wrmsr(MSR_FS_BASE, 0);
    syscall_kstack = (u64)&boot_stack_top;
}

/* ======================= FPU/SSE ======================= */
void fpu_init(void)
{
    u64 cr0 = read_cr0();
    cr0 &= ~((1UL << 2) | (1UL << 3)); /* clear EM, TS */
    cr0 |= (1UL << 1);                 /* MP */
    write_cr0(cr0);
    u64 cr4 = read_cr4();
    cr4 |= (1UL << 9) | (1UL << 10);   /* OSFXSR, OSXMMEXCPT */
    write_cr4(cr4);
}

void fpu_init_state(void *buf)
{
    /* fninit then save a clean state */
    __asm__ volatile("fninit");
    fpu_save(buf);
    /* Ensure MXCSR is the reset value 0x1F80 (fninit does not touch MXCSR). */
    u32 mxcsr = 0x1F80;
    __asm__ volatile("ldmxcsr %0" : : "m"(mxcsr));
    fpu_save(buf);
}
