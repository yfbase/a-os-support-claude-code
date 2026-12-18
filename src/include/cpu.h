#ifndef TINYOS_CPU_H
#define TINYOS_CPU_H

#include "types.h"

struct trapframe {
    u64 r15, r14, r13, r12, r11, r10, r9, r8;
    u64 rdi, rsi, rbp, rbx, rdx, rcx, rax;
    u64 vector, error;
    u64 rip, cs, rflags, rsp, ss;
};

struct fpu_state {
    u8 data[512];
} __attribute__((aligned(16)));

struct cpu_local {
    u64 user_rsp;   /* offset 0, used by syscall entry via %gs */
    u64 scratch;
};

#define TF_VECTOR_SYSCALL 0x100

extern struct cpu_local cpu_local;
extern u64 syscall_kstack;
extern char boot_stack_top[];
extern void (*isr_stub_table[48])(void);

void gdt_init(void);
void idt_init(void);
void tss_set_rsp0(u64 rsp);
void syscall_msr_init(void);
void fpu_init(void);
void fpu_save(void *buf);
void fpu_restore(const void *buf);
void fpu_init_state(void *buf);
void switch_context(u64 *old_rsp, u64 *new_rsp);
void trap_handler(struct trapframe *tf);
void trap_return(struct trapframe *tf) NORETURN;
void fork_ret(void) NORETURN;

#endif
