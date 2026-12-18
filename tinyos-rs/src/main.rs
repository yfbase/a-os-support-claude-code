#![no_main]
#![no_std]
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(bad_asm_style)]
#![allow(dead_code)]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::global_asm;
use core::panic::PanicInfo;

mod arch;
mod console;
mod drivers;
mod errno;
mod fs;
mod mem;
mod memops;
mod net;
mod proc;
mod sync;
mod syscall;
mod sysdefs;
mod time;
mod trap;

use arch::*;
use console::*;
use mem::{align_up, pmm};

global_asm!(include_str!("../asm/boot.S"));
global_asm!(include_str!("../asm/isr.S"));

#[unsafe(no_mangle)]
pub static mut boot_stack: [u8; 16384] = [0; 16384];

#[inline]
pub fn boot_stack_top() -> u64 {
    (&raw mut boot_stack) as u64 + 16384
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    panic_console(info)
}

#[repr(C, packed)]
struct Mb1Info {
    flags: u32,
    mem_lower: u32,
    mem_upper: u32,
    boot_device: u32,
    cmdline: u32,
    mods_count: u32,
    mods_addr: u32,
    syms: [u32; 4],
    mmap_length: u32,
    mmap_addr: u32,
    drives_length: u32,
    drives_addr: u32,
    config_table: u32,
    boot_loader_name: u32,
    apm_table: u32,
}

#[repr(C, packed)]
struct Mb1Module {
    mod_start: u32,
    mod_end: u32,
    string: u32,
    reserved: u32,
}

#[repr(C, packed)]
struct Mb1Mmap {
    size: u32,
    addr: u64,
    len: u64,
    typ: u32,
}

unsafe extern "C" {
    static _boot_end: u8;
    static _kernel_phys_end: u8;
}

fn read_cmdline_phys(addr: u64, out: &mut [u8; 512]) {
    if addr == 0 {
        out[0] = 0;
        return;
    }
    let ptr = mem::phys_to_virt(addr) as *const u8;
    let mut i = 0usize;
    while i + 1 < out.len() {
        let c = unsafe { *ptr.add(i) };
        if c == 0 {
            break;
        }
        out[i] = c;
        i += 1;
    }
    out[i] = 0;
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_entry(magic: u32, info: u32) -> ! {
    serial_init();
    kprintln!("\n[TinyOS-RS] booting x86_64 no_std kernel");
    kprintln!("[boot] magic={:x} info={:x}", magic, info);

    if magic != 0x2BAD_B002 {
        panic!("unsupported boot magic {:x}", magic);
    }

    let mb = info as u64 as *const Mb1Info;
    let flags = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).flags)) };
    let mut regions = [pmm::PhysRegion { start: 0, end: 0, usable: false }; 64];
    let mut nr_regions = 0usize;
    let mut max_phys = 0u64;
    let mut initrd_start = 0u64;
    let mut initrd_end = 0u64;
    let mut cmdline_addr = 0u64;

    if flags & (1 << 2) != 0 {
        cmdline_addr =
            unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).cmdline)) } as u64;
    }

    if flags & (1 << 6) != 0 {
        let mmap_len =
            unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).mmap_length)) };
        let mmap_addr =
            unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).mmap_addr)) } as u64;
        let mut off = 0u64;
        while off < mmap_len as u64 {
            let e = (mmap_addr + off) as *const Mb1Mmap;
            let addr = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*e).addr)) };
            let len = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*e).len)) };
            let typ = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*e).typ)) };
            let size = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*e).size)) };
            if nr_regions < regions.len() {
                regions[nr_regions] = pmm::PhysRegion {
                    start: addr,
                    end: addr + len,
                    usable: typ == 1,
                };
                nr_regions += 1;
            }
            if typ == 1 && addr + len > max_phys {
                max_phys = addr + len;
            }
            off += size as u64 + 4;
        }
    } else if flags & 1 != 0 {
        let end = 0x10_0000u64
            + unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).mem_upper)) } as u64
                * 1024;
        regions[0] = pmm::PhysRegion {
            start: 0x10_0000,
            end,
            usable: true,
        };
        nr_regions = 1;
        max_phys = end;
    } else {
        regions[0] = pmm::PhysRegion {
            start: 0x10_0000,
            end: 128 * 1024 * 1024,
            usable: true,
        };
        nr_regions = 1;
        max_phys = 128 * 1024 * 1024;
    }

    if flags & (1 << 3) != 0 {
        let count = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).mods_count)) };
        let addr = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*mb).mods_addr)) } as u64;
        if count > 0 {
            let m = addr as *const Mb1Module;
            initrd_start =
                unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*m).mod_start)) } as u64;
            initrd_end =
                unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*m).mod_end)) } as u64;
        }
    }
    if max_phys > PHYS_MAP_MAX {
        max_phys = PHYS_MAP_MAX;
    }
    max_phys = align_up(max_phys, 0x20_0000);

    kprintln!(
        "[boot] regions={} max_phys={} MiB initrd={:x}..{:x}",
        nr_regions,
        max_phys >> 20,
        initrd_start,
        initrd_end
    );

    fpu_init();
    mem::vmm::init(max_phys);
    let boot_end = (&raw const _boot_end) as u64;
    let kernel_end = (&raw const _kernel_phys_end) as u64;
    pmm::init(
        &regions[..nr_regions],
        max_phys,
        initrd_start,
        initrd_end,
        info as u64,
        info as u64 + 4096,
        boot_end,
        kernel_end,
    );
    mem::heap::init();
    kprintln!(
        "[mem] physical pages={} free={} ({} MiB)",
        pmm::total_pages(),
        pmm::free_count(),
        (pmm::free_count() * PAGE_SIZE) >> 20
    );

    let mut cmdline_buf = [0u8; 512];
    read_cmdline_phys(cmdline_addr, &mut cmdline_buf);
    let cmdline_len = cmdline_buf.iter().position(|&c| c == 0).unwrap_or(cmdline_buf.len());
    let cmdline = core::str::from_utf8(&cmdline_buf[..cmdline_len])
        .unwrap_or("")
        .to_string();
    let mut init_path = "/init".to_string();
    for tok in cmdline.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("init=") {
            if !rest.is_empty() {
                init_path = rest.to_string();
            }
        }
    }
    fs::procfs::set_boot_cmdline(&cmdline);

    gdt_init(boot_stack_top());
    idt_init();
    proc::sched_init(boot_stack_top());
    time::set_boot_epoch(drivers::rtc_read_epoch());
    drivers::tty::tty_init();
    fs::vfs_init();
    net::net_init();

    if initrd_end <= initrd_start {
        panic!("no initramfs module (pass -initrd rootfs.cpio)");
    }
    fs::cpio::initramfs_load(initrd_start, initrd_end - initrd_start);

    drivers::serial_start_irq();
    drivers::pic_init();
    drivers::pit_init(HZ as u32);
    syscall_msr_init(boot_stack_top());
    drivers::pic_unmask(0);
    drivers::pic_unmask(4);

    let envp: Vec<String> = [
        "PATH=/bin:/sbin:/usr/bin:/usr/sbin",
        "HOME=/",
        "TERM=linux",
        "USER=root",
        "LOGNAME=root",
        "SHELL=/bin/sh",
        "PWD=/",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let argv = alloc::vec![init_path.clone()];
    let mut r = proc::process::kernel_exec_init(&init_path, &argv, &envp);
    if r < 0 {
        kprintln!("[kernel] trying fallback /bin/sh");
        let sh_argv = alloc::vec!["/bin/sh".to_string()];
        r = proc::process::kernel_exec_init("/bin/sh", &sh_argv, &envp);
        if r < 0 {
            panic!("cannot start init process: {}", r);
        }
    }
    kprintln!("[kernel] starting init '{}'; spawning idle loop", init_path);

    sti();
    loop {
        proc::schedule();
        sti();
        hlt();
        cli();
    }
}
