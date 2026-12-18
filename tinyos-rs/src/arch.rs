//! x86_64 architecture primitives, GDT/TSS/IDT and syscall MSR setup.
//! All privileged/raw register operations are contained in this module.

use core::arch::asm;

pub const HZ: u64 = 100;
pub const PAGE_SIZE: u64 = 4096;
pub const PAGE_SHIFT: u64 = 12;
pub const PHYS_MAP_BASE: u64 = 0xFFFF_8000_0000_0000;
pub const PHYS_MAP_MAX: u64 = 0x1_0000_0000;
pub const KERNEL_VIRT_BASE: u64 = 0xFFFF_FFFF_8000_0000;
pub const KERNEL_PHYS_BASE: u64 = 0x0400_0000;
pub const KERNEL_MAP_SIZE: u64 = 16 * 1024 * 1024;
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;
pub const USER_STACK_TOP: u64 = 0x0000_7FFF_FFFF_E000;
pub const USER_STACK_SIZE: u64 = 8 * 1024 * 1024;
pub const USER_MMAP_TOP: u64 = USER_STACK_TOP - USER_STACK_SIZE;
pub const USER_MIN_ADDR: u64 = 0x20_0000;

#[inline(always)]
pub fn outb(port: u16, val: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") val, options(nostack, preserves_flags)) }
}

#[inline(always)]
pub fn outw(port: u16, val: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") val, options(nostack, preserves_flags)) }
}

#[inline(always)]
pub fn outl(port: u16, val: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") val, options(nostack, preserves_flags)) }
}

#[inline(always)]
pub fn inb(port: u16) -> u8 {
    let val: u8;
    unsafe { asm!("in al, dx", out("al") val, in("dx") port, options(nostack, preserves_flags)) }
    val
}

#[inline(always)]
#[allow(dead_code)]
pub fn inw(port: u16) -> u16 {
    let val: u16;
    unsafe { asm!("in ax, dx", out("ax") val, in("dx") port, options(nostack, preserves_flags)) }
    val
}

#[inline(always)]
pub fn inl(port: u16) -> u32 {
    let val: u32;
    unsafe { asm!("in eax, dx", out("eax") val, in("dx") port, options(nostack, preserves_flags)) }
    val
}

#[inline(always)]
pub fn io_wait() {
    outb(0x80, 0);
}

#[inline(always)]
pub fn cli() {
    unsafe { asm!("cli", options(nomem, nostack, preserves_flags)) }
}

#[inline(always)]
pub fn sti() {
    unsafe { asm!("sti", options(nomem, nostack, preserves_flags)) }
}

#[inline(always)]
pub fn hlt() {
    unsafe { asm!("hlt", options(nomem, nostack, preserves_flags)) }
}

#[inline(always)]
#[allow(dead_code)]
pub fn cld() {
    unsafe { asm!("cld", options(nomem, nostack, preserves_flags)) }
}

#[inline(always)]
pub fn pause() {
    unsafe { asm!("pause", options(nomem, nostack, preserves_flags)) }
}

#[inline]
pub fn irq_save() -> u64 {
    let flags: u64;
    unsafe {
        asm!("pushfq; pop {0}; cli", out(reg) flags, options(nomem, preserves_flags));
    }
    flags
}

#[inline]
pub fn irq_restore(flags: u64) {
    unsafe {
        asm!("push {0}; popfq", in(reg) flags, options(nomem));
    }
}

#[inline]
pub fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdmsr", out("eax") lo, out("edx") hi, in("ecx") msr, options(nomem, nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline]
pub fn wrmsr(msr: u32, val: u64) {
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") val as u32,
            in("edx") (val >> 32) as u32,
            options(nomem, nostack, preserves_flags)
        );
    }
}

#[inline]
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)); }
    ((hi as u64) << 32) | lo as u64
}

#[inline]
pub fn read_cr0() -> u64 {
    let v: u64;
    unsafe { asm!("mov {0}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

#[inline]
pub fn write_cr0(v: u64) {
    unsafe { asm!("mov cr0, {0}", in(reg) v, options(nomem, nostack, preserves_flags)); }
}

#[inline]
pub fn read_cr2() -> u64 {
    let v: u64;
    unsafe { asm!("mov {0}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

#[inline]
pub fn read_cr3() -> u64 {
    let v: u64;
    unsafe { asm!("mov {0}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

#[inline]
pub fn write_cr3(v: u64) {
    unsafe { asm!("mov cr3, {0}", in(reg) v, options(nomem, nostack)); }
}

#[inline]
pub fn read_cr4() -> u64 {
    let v: u64;
    unsafe { asm!("mov {0}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)); }
    v
}

#[inline]
pub fn write_cr4(v: u64) {
    unsafe { asm!("mov cr4, {0}", in(reg) v, options(nomem, nostack, preserves_flags)); }
}

#[inline]
pub fn invlpg(va: u64) {
    unsafe { asm!("invlpg [{0}]", in(reg) va, options(nostack)); }
}

pub const MSR_EFER: u32 = 0xC000_0080;
pub const MSR_STAR: u32 = 0xC000_0081;
pub const MSR_LSTAR: u32 = 0xC000_0082;
pub const MSR_CSTAR: u32 = 0xC000_0083;
pub const MSR_SFMASK: u32 = 0xC000_0084;
pub const MSR_FS_BASE: u32 = 0xC000_0100;
pub const MSR_GS_BASE: u32 = 0xC000_0101;
pub const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Trapframe {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

pub const TF_VECTOR_SYSCALL: u64 = 0x100;

unsafe extern "C" {
    pub fn switch_context(old_rsp: *mut u64, new_rsp: *mut u64);
    pub fn fpu_save(buf: *mut u8);
    pub fn fpu_restore(buf: *const u8);
    pub fn gdt_flush(gdtr_addr: u64, tss_sel: u16);
    #[allow(dead_code)]
pub fn trap_return(tf: *const Trapframe) -> !;
    pub fn fork_ret() -> !;
    pub fn syscall_entry();
    static isr_stub_table: [u64; 48];
    fn isr_default();
}

#[repr(C, align(16))]
pub struct CpuLocal {
    pub user_rsp: u64,
    pub pad: [u64; 7],
}

static mut CPU_LOCAL: CpuLocal = CpuLocal { user_rsp: 0, pad: [0; 7] };

#[unsafe(no_mangle)]
pub static mut syscall_kstack: u64 = 0;

#[repr(C, packed)]
struct Gdtr {
    limit: u16,
    base: u64,
}

#[repr(C, packed)]
struct Idtr {
    limit: u16,
    base: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    off_low: u16,
    sel: u16,
    ist: u8,
    typ: u8,
    off_mid: u16,
    off_high: u32,
    zero: u32,
}

#[repr(C, packed)]
struct Tss64 {
    reserved0: u32,
    rsp0: u64,
    rsp1: u64,
    rsp2: u64,
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}

static mut GDT: [u64; 7] = [0; 7];
static mut TSS: Tss64 = Tss64 {
    reserved0: 0,
    rsp0: 0,
    rsp1: 0,
    rsp2: 0,
    reserved1: 0,
    ist: [0; 7],
    reserved2: 0,
    reserved3: 0,
    iomap_base: 0,
};

static mut IDT: [IdtEntry; 256] = [IdtEntry {
    off_low: 0,
    sel: 0,
    ist: 0,
    typ: 0,
    off_mid: 0,
    off_high: 0,
    zero: 0,
}; 256];

fn tss_descriptor(base: u64, limit: u32) -> (u64, u64) {
    let mut low: u64 = 0;
    low |= (limit & 0xFFFF) as u64;
    low |= (base & 0xFF_FFFF) << 16;
    low |= 0x89u64 << 40;
    low |= (((limit >> 16) & 0xF) as u64) << 48;
    low |= (((base >> 24) & 0xFF) as u64) << 56;
    (low, base >> 32)
}

pub fn gdt_init(boot_stack_top: u64) {
    unsafe {
        let gdt = &raw mut GDT;
        (*gdt)[0] = 0;
        (*gdt)[1] = 0x00AF_9A00_0000_FFFF; // kernel code
        (*gdt)[2] = 0x00CF_9200_0000_FFFF; // kernel data
        (*gdt)[3] = 0x00CF_F200_0000_FFFF; // user data
        (*gdt)[4] = 0x00AF_FA00_0000_FFFF; // user code
        let tss_addr = (&raw mut TSS) as u64;
        let limit = core::mem::size_of::<Tss64>() as u32 - 1;
        let (low, high) = tss_descriptor(tss_addr, limit);
        (*gdt)[5] = low;
        (*gdt)[6] = high;
        TSS.iomap_base = core::mem::size_of::<Tss64>() as u16;
        TSS.rsp0 = boot_stack_top;
        let gdtr = Gdtr {
            limit: (core::mem::size_of::<[u64; 7]>() - 1) as u16,
            base: gdt as u64,
        };
        gdt_flush(&gdtr as *const Gdtr as u64, 0x28);
    }
}

pub fn tss_set_rsp0(rsp: u64) {
    unsafe {
        TSS.rsp0 = rsp;
    }
}

fn set_idt_entry(idt: &mut [IdtEntry; 256], vec: usize, handler: u64) {
    idt[vec] = IdtEntry {
        off_low: (handler & 0xFFFF) as u16,
        sel: 0x08,
        ist: 0,
        typ: 0x8E,
        off_mid: ((handler >> 16) & 0xFFFF) as u16,
        off_high: (handler >> 32) as u32,
        zero: 0,
    };
}

pub fn idt_init() {
    unsafe {
        let idt = &raw mut IDT;
        let table = (&raw const isr_stub_table) as *const u64;
        for i in 0..48 {
            set_idt_entry(&mut *idt, i, *table.add(i));
        }
        let def = isr_default as *const () as u64;
        for i in 48..256 {
            set_idt_entry(&mut *idt, i, def);
        }
        let idtr = Idtr {
            limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
            base: (&raw const IDT) as u64,
        };
        asm!("lidt [{0}]", in(reg) &idtr as *const Idtr, options(nostack));
    }
}

pub fn syscall_msr_init(boot_stack_top: u64) {
    unsafe {
        let mut efer = rdmsr(MSR_EFER);
        efer |= 1; // SCE
        wrmsr(MSR_EFER, efer);
        wrmsr(MSR_STAR, (0x10u64 << 48) | (0x08u64 << 32));
        wrmsr(MSR_LSTAR, syscall_entry as *const () as u64);
        wrmsr(MSR_CSTAR, 0);
        wrmsr(MSR_SFMASK, 0x47700);
        let local = (&raw mut CPU_LOCAL) as u64;
        wrmsr(MSR_GS_BASE, local);
        wrmsr(MSR_KERNEL_GS_BASE, 0);
        wrmsr(MSR_FS_BASE, 0);
        syscall_kstack = boot_stack_top;
    }
}

pub fn fpu_init() {
    let mut cr0 = read_cr0();
    cr0 &= !((1 << 2) | (1 << 3)); // clear EM, TS
    cr0 |= 1 << 1; // MP
    write_cr0(cr0);
    let mut cr4 = read_cr4();
    cr4 |= (1 << 9) | (1 << 10); // OSFXSR, OSXMMEXCPT
    write_cr4(cr4);
}

pub fn fpu_init_state(buf: *mut u8) {
    unsafe {
        asm!("fninit", options(nostack));
        fpu_save(buf);
        let mut mxcsr: u32 = 0x1F80;
        asm!("ldmxcsr [{0}]", in(reg) &mut mxcsr as *mut u32, options(nostack));
        fpu_save(buf);
    }
}

pub fn set_syscall_kstack(top: u64) {
    unsafe {
        syscall_kstack = top;
    }
}

#[allow(dead_code)]
pub fn get_syscall_kstack() -> u64 {
    unsafe { syscall_kstack }
}

#[allow(dead_code)]
pub fn cpu_local_addr() -> u64 {
    (&raw mut CPU_LOCAL) as u64
}

pub fn panic_halt() -> ! {
    loop {
        cli();
        hlt();
    }
}

pub fn power_off() -> ! {
    cli();
    outw(0x604, 0x2000);
    outw(0xB004, 0x2000);
    outw(0x4004, 0x3400);
    panic_halt();
}

pub fn reboot_machine() -> ! {
    cli();
    outb(0xCF9, 0x02);
    outb(0xCF9, 0x06);
    outb(0x64, 0xFE);
    let idtr = Idtr { limit: 0, base: 0 };
    unsafe {
        asm!("lidt [{0}]", in(reg) &idtr as *const Idtr, options(nostack));
        asm!("int3");
    }
    panic_halt();
}

pub fn dump_frame(tf: &Trapframe) {
    crate::kprintln!(
        "vector={} error={:x} rip={:x} cs={:x} rflags={:x} rsp={:x} ss={:x}",
        tf.vector,
        tf.error,
        tf.rip,
        tf.cs,
        tf.rflags,
        tf.rsp,
        tf.ss
    );
    crate::kprintln!(
        "rax={:x} rbx={:x} rcx={:x} rdx={:x} rsi={:x} rdi={:x}",
        tf.rax, tf.rbx, tf.rcx, tf.rdx, tf.rsi, tf.rdi
    );
    crate::kprintln!(
        "rbp={:x} r8={:x} r9={:x} r10={:x} r11={:x} r12={:x} r13={:x} r14={:x} r15={:x}",
        tf.rbp, tf.r8, tf.r9, tf.r10, tf.r11, tf.r12, tf.r13, tf.r14, tf.r15
    );
}
