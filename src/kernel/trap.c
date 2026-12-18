#include "cpu.h"
#include "sched.h"
#include "signal.h"
#include "mm.h"
#include "drivers.h"
#include "x86.h"
#include "printk.h"
#include "string.h"
#include "syscall.h"
#include "fs.h"

static const char *exc_name(int v)
{
    static const char *names[32] = {
        "divide error", "debug", "NMI", "breakpoint", "overflow", "bound range",
        "invalid opcode", "device not available", "double fault", "coprocessor segment",
        "invalid TSS", "segment not present", "stack fault", "general protection",
        "page fault", "reserved", "x87 FPU error", "alignment check", "machine check",
        "SIMD FPU", "virtualization", "control protection", "reserved", "reserved",
        "reserved", "reserved", "reserved", "reserved", "reserved", "reserved",
        "reserved", "reserved"
    };
    return (v >= 0 && v < 32) ? names[v] : "unknown";
}

static void dump_frame(struct trapframe *tf)
{
    kprintf("vector=%llu (%s) error=%llx\n", tf->vector,
            tf->vector < 32 ? exc_name((int)tf->vector) : "irq", tf->error);
    kprintf("rip=%llx cs=%llx rflags=%llx rsp=%llx ss=%llx\n",
            tf->rip, tf->cs, tf->rflags, tf->rsp, tf->ss);
    kprintf("rax=%llx rbx=%llx rcx=%llx rdx=%llx\n", tf->rax, tf->rbx, tf->rcx, tf->rdx);
    kprintf("rsi=%llx rdi=%llx rbp=%llx r8=%llx r9=%llx\n", tf->rsi, tf->rdi, tf->rbp, tf->r8, tf->r9);
    kprintf("r10=%llx r11=%llx r12=%llx r13=%llx r14=%llx r15=%llx\n",
            tf->r10, tf->r11, tf->r12, tf->r13, tf->r14, tf->r15);
    kprintf("cr2=%llx cr3=%llx current pid=%d comm=%s\n", read_cr2(), read_cr3(),
            current ? current->pid : -1, current ? current->comm : "?");
}

static void force_signal(int sig)
{
    if (!current || current->is_idle) return;
    u64 bit = 1UL << (sig - 1);
    current->sig_pending |= bit;
    current->sig_blocked &= ~bit;
}

void trap_handler(struct trapframe *tf)
{
    u64 vec = tf->vector;
    int from_user = (tf->cs & 3) != 0;

    if (vec == TF_VECTOR_SYSCALL) {
        if (tf->rax == 15) {
            do_sigreturn(tf);
        } else {
            tf->rax = (u64)syscall_dispatch(tf);
        }
        if (need_resched) schedule();
    } else if (vec < 32) {
        if (vec == 14) {
            u64 cr2 = read_cr2();
            if (from_user && current->mm &&
                mm_handle_fault(current->mm, cr2, tf->error) == 0) {
                /* handled: return to user and retry the faulting instruction */
                goto out;
            }
            if (!from_user) {
                kprintf("\n!!! KERNEL PAGE FAULT at %llx\n", cr2);
                dump_frame(tf);
                panic("kernel page fault");
            }
            kprintf("[trap] user page fault pid=%d comm=%s rip=%llx cr2=%llx err=%llx rsp=%llx\n",
                    current->pid, current->comm, tf->rip, cr2, tf->error, tf->rsp);
            current->sig_fault_addr = cr2;
            current->sig_fault_code = (tf->error & 1) ? 2 : 1;
            force_signal(SIGSEGV);
        } else {
            if (!from_user) {
                kprintf("\n!!! KERNEL EXCEPTION\n");
                dump_frame(tf);
                panic("unhandled kernel exception %llu", vec);
            }
            kprintf("[trap] user exception pid=%d comm=%s vec=%llu err=%llx rip=%llx rsp=%llx\n",
                    current->pid, current->comm, vec, tf->error, tf->rip, tf->rsp);
            int sig = SIGSEGV;
            switch (vec) {
            case 0: sig = SIGFPE; break;
            case 1: case 3: sig = SIGTRAP; break;
            case 4: case 6: sig = SIGILL; break;
            case 5: sig = SIGBUS; break;
            case 7: case 16: case 19: sig = SIGFPE; break;
            case 11: case 17: sig = SIGBUS; break;
            default: sig = SIGSEGV; break;
            }
            force_signal(sig);
        }
    } else if (vec >= 32 && vec < 48) {
        int irq = (int)vec - 32;
        if (irq == 0) {
            pic_eoi(0);
            net_poll();
            sched_tick(); /* advances jiffies and wakes timers */
        } else if (irq == 4) {
            serial_irq();
            pic_eoi(4);
        } else if (irq == 7) {
            /* possibly spurious IRQ7: do not send EOI blindly */
            u8 isr = inb(0x20);
            if (!(isr & 0x80)) pic_eoi(7);
            else need_resched = 1;
        } else if (irq == 15) {
            outb(0x20, 0x20); /* spurious or unexpected slave IRQ */
        } else {
            pic_eoi(irq);
        }
    } else {
        kprintf("\n!!! UNEXPECTED INTERRUPT\n");
        dump_frame(tf);
        panic("unexpected interrupt %llu", vec);
    }

out:
    if (from_user) {
        if (need_resched) schedule();
        deliver_signals(tf);
    } else {
        if (vec >= 32 && need_resched) schedule();
    }
}
