use core::sync::atomic::Ordering;
use crate::arch::{inb, outb, read_cr2, Trapframe, TF_VECTOR_SYSCALL};
use crate::drivers::{pic_eoi, serial_irq};
use crate::proc::signal::{deliver_signals, do_sigreturn};
use crate::proc::{current, schedule, sched_tick, set_need_resched, need_resched};
use crate::sysdefs::*;

const EXC_NAMES: [&str; 32] = [
    "divide error", "debug", "NMI", "breakpoint", "overflow", "bound range",
    "invalid opcode", "device not available", "double fault", "coprocessor segment",
    "invalid TSS", "segment not present", "stack fault", "general protection",
    "page fault", "reserved", "x87 FPU error", "alignment check", "machine check",
    "SIMD FPU", "virtualization", "control protection", "reserved", "reserved",
    "reserved", "reserved", "reserved", "reserved", "reserved", "reserved",
    "reserved", "reserved",
];

fn force_signal(sig: i32) {
    let t = current();
    if t.is_idle {
        return;
    }
    let bit = 1u64 << (sig - 1);
    t.sig_pending.fetch_or(bit, Ordering::Relaxed);
    t.sig_blocked.fetch_and(!bit, Ordering::Relaxed);
    set_need_resched();
}

#[unsafe(no_mangle)]
pub extern "C" fn trap_handler(tfp: *mut Trapframe) {
    let tf = unsafe { &mut *tfp };
    let vec = tf.vector;
    let from_user = tf.cs & 3 != 0;

    if vec == TF_VECTOR_SYSCALL {
        if tf.rax == 15 {
            do_sigreturn(tf);
        } else {
            let ret = crate::syscall::dispatch(tf);
            tf.rax = ret as u64;
        }
        if need_resched() {
            schedule();
        }
    } else if vec < 32 {
        if vec == 14 {
            let cr2 = read_cr2();
            if from_user {
                if let Some(mm) = current().mm_arc() {
                    if mm.handle_fault(cr2, tf.error).is_ok() {
                        // Fault resolved: return to user and retry the instruction.
                    } else {
                        crate::kprintln!(
                            "[trap] user page fault pid={} comm={} rip={:x} cr2={:x} err={:x} rsp={:x}",
                            current().pid,
                            current().comm_string(),
                            tf.rip,
                            cr2,
                            tf.error,
                            tf.rsp
                        );
                        current().sig_fault_addr.store(cr2, Ordering::Relaxed);
                        current().sig_fault_code.store(
                            if tf.error & 1 != 0 { 2 } else { 1 },
                            Ordering::Relaxed,
                        );
                        force_signal(SIGSEGV);
                    }
                } else {
                    force_signal(SIGSEGV);
                }
            } else {
                crate::kprintln!("\n!!! KERNEL PAGE FAULT at {:x}", cr2);
                crate::arch::dump_frame(tf);
                panic!("kernel page fault");
            }
        } else if !from_user {
            crate::kprintln!("\n!!! KERNEL EXCEPTION");
            crate::arch::dump_frame(tf);
            panic!("unhandled kernel exception {}", vec);
        } else {
            crate::kprintln!(
                "[trap] user exception pid={} comm={} vec={} ({}) err={:x} rip={:x} rsp={:x}",
                current().pid,
                current().comm_string(),
                vec,
                EXC_NAMES.get(vec as usize).copied().unwrap_or("unknown"),
                tf.error,
                tf.rip,
                tf.rsp
            );
            let sig = match vec {
                0 => SIGFPE,
                1 | 3 => SIGTRAP,
                4 | 6 => SIGILL,
                5 => SIGBUS,
                7 | 16 | 19 => SIGFPE,
                11 | 17 => SIGBUS,
                _ => SIGSEGV,
            };
            force_signal(sig);
        }
    } else if vec >= 32 && vec < 48 {
        let irq = (vec - 32) as i32;
        if irq == 0 {
            pic_eoi(0);
            crate::net::net_poll();
            sched_tick();
        } else if irq == 4 {
            serial_irq();
            pic_eoi(4);
        } else if irq == 7 {
            let isr = inb(0x20);
            if isr & 0x80 == 0 {
                pic_eoi(7);
            } else {
                set_need_resched();
            }
        } else if irq == 15 {
            outb(0x20, 0x20);
        } else {
            pic_eoi(irq);
        }
    } else {
        crate::kprintln!("\n!!! UNEXPECTED INTERRUPT");
        crate::arch::dump_frame(tf);
        panic!("unexpected interrupt {}", vec);
    }

    if from_user {
        if need_resched() {
            schedule();
        }
        deliver_signals(tf);
    } else if vec >= 32 && need_resched() {
        schedule();
    }
}
