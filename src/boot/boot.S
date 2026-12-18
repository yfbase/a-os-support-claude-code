/* Multiboot entry: 32-bit -> long mode -> high-half 64-bit kernel.
 * Kernel is loaded at physical 64MiB and linked at 0xFFFFFFFF80000000. */
.set MB1_MAGIC, 0x1BADB002
.set KERNEL_PHYS_BASE, 0x04000000

.section .multiboot, "a"
.align 8
/* Multiboot 1 header (flags = 0) */
mb1_header:
    .long MB1_MAGIC
    .long 0
    .long -(MB1_MAGIC + 0)

.section .boot, "ax"
.code32
.global _start
_start:
    cli
    cld
    mov %eax, mb_magic
    mov %ebx, mb_info

    /* Zero boot page tables (pml4, low pdpt, low pd, high pdpt, high pd) */
    mov $boot_pml4, %edi
    xor %eax, %eax
    mov $(4096 * 5 / 4), %ecx
    rep stosl

    /* Low identity map: PML4[0] -> boot_pdpt -> boot_pd (0..1 GiB) */
    mov $boot_pdpt, %eax
    or $0x3, %eax
    mov %eax, boot_pml4
    mov $boot_pd, %eax
    or $0x3, %eax
    mov %eax, boot_pdpt

    mov $boot_pd, %edi
    xor %ebx, %ebx
    mov $512, %ecx
1:
    mov %ebx, %eax
    or $0x83, %eax
    mov %eax, (%edi)
    movl $0, 4(%edi)
    add $0x200000, %ebx
    add $8, %edi
    loop 1b

    /* High-half kernel mapping: PML4[511] -> boot_pdpt_high[510] -> boot_pd_high.
     * Maps physical 64MiB..(64MiB+16MiB) at 0xFFFFFFFF80000000. */
    mov $boot_pdpt_high, %eax
    or $0x3, %eax
    mov %eax, boot_pml4 + 511 * 8
    mov $boot_pd_high, %eax
    or $0x3, %eax
    mov %eax, boot_pdpt_high + 510 * 8
    mov $boot_pd_high, %edi
    mov $(KERNEL_PHYS_BASE), %ebx
    mov $8, %ecx
2:
    mov %ebx, %eax
    or $0x83, %eax
    mov %eax, (%edi)
    movl $0, 4(%edi)
    add $0x200000, %ebx
    add $8, %edi
    loop 2b

    /* CR4.PAE = 1 */
    mov %cr4, %eax
    or $(1 << 5), %eax
    mov %eax, %cr4

    /* CR3 = boot_pml4 */
    mov $boot_pml4, %eax
    mov %eax, %cr3

    /* EFER.LME = 1, EFER.NXE = 1 */
    mov $0xC0000080, %ecx
    rdmsr
    or $((1 << 8) | (1 << 11)), %eax
    wrmsr

    /* CR0.PG = 1, CR0.PE = 1 */
    mov %cr0, %eax
    or $((1 << 31) | (1 << 0)), %eax
    mov %eax, %cr0

    lgdt boot_gdt_desc
    ljmp $0x08, $boot64

.code64
boot64:
    mov $0x10, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %ss
    xor %ax, %ax
    mov %ax, %fs
    mov %ax, %gs

    /* Zero the kernel BSS (high virtual addresses) before entering C. */
    movabs $__bss_start, %rdi
    movabs $__bss_end, %rcx
    sub %rdi, %rcx
    xor %eax, %eax
    rep stosb

    movabs $boot_stack_top, %rsp
    mov mb_magic(%rip), %edi
    mov mb_info(%rip), %esi
    movabs $kernel_entry, %rax
    call *%rax
3:  cli
    hlt
    jmp 3b

.code32
.align 16
boot_gdt:
    .quad 0
    .quad 0x00AF9A000000FFFF   /* 0x08: 64-bit kernel code */
    .quad 0x00CF92000000FFFF   /* 0x10: kernel data */
boot_gdt_end:
boot_gdt_desc:
    .short boot_gdt_end - boot_gdt - 1
    .long boot_gdt

.align 8
.global mb_magic
mb_magic: .long 0
.global mb_info
mb_info:  .long 0

.align 4096
boot_pml4:
    .skip 4096
boot_pdpt:
    .skip 4096
boot_pd:
    .skip 4096
boot_pdpt_high:
    .skip 4096
boot_pd_high:
    .skip 4096

/* Boot/idle stack lives in the high-half kernel BSS. */
.section .bss
.align 16
boot_stack:
    .skip 16384
.global boot_stack_top
boot_stack_top:
