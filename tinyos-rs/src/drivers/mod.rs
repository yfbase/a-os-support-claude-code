pub mod tty;

use crate::arch::{inb, io_wait, outb};
use crate::console::serial_enable_irq;

const COM1: u16 = 0x3F8;
const PIC1_CMD: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_CMD: u16 = 0xA0;
const PIC2_DATA: u16 = 0xA1;

pub fn pic_init() {
    outb(PIC1_CMD, 0x11);
    io_wait();
    outb(PIC2_CMD, 0x11);
    io_wait();
    outb(PIC1_DATA, 0x20);
    io_wait();
    outb(PIC2_DATA, 0x28);
    io_wait();
    outb(PIC1_DATA, 0x04);
    io_wait();
    outb(PIC2_DATA, 0x02);
    io_wait();
    outb(PIC1_DATA, 0x01);
    io_wait();
    outb(PIC2_DATA, 0x01);
    io_wait();
    outb(PIC1_DATA, 0xFF);
    outb(PIC2_DATA, 0xFF);
    outb(PIC1_DATA, inb(PIC1_DATA) & !(1 << 2));
}

pub fn pic_unmask(irq: i32) {
    if irq < 8 {
        outb(PIC1_DATA, inb(PIC1_DATA) & !(1 << irq));
    } else {
        let irq = irq - 8;
        outb(PIC2_DATA, inb(PIC2_DATA) & !(1 << irq));
        outb(PIC1_DATA, inb(PIC1_DATA) & !(1 << 2));
    }
}

#[allow(dead_code)]
pub fn pic_mask(irq: i32) {
    if irq < 8 {
        outb(PIC1_DATA, inb(PIC1_DATA) | (1 << irq));
    } else {
        outb(PIC2_DATA, inb(PIC2_DATA) | (1 << (irq - 8)));
    }
}

pub fn pic_eoi(irq: i32) {
    if irq >= 8 {
        outb(PIC2_CMD, 0x20);
    }
    outb(PIC1_CMD, 0x20);
}

pub fn pit_init(hz: u32) {
    let mut div = 1_193_182 / hz.max(1);
    if div > 0xFFFF {
        div = 0xFFFF;
    }
    outb(0x43, 0x36);
    outb(0x40, (div & 0xFF) as u8);
    outb(0x40, ((div >> 8) & 0xFF) as u8);
}

fn cmos_read(reg: u8) -> u8 {
    outb(0x70, 0x80 | reg);
    inb(0x71)
}

fn bcd(v: u8) -> u8 {
    (v & 0x0F) + ((v >> 4) * 10)
}

fn days_from_civil(y: i32, m: i32, d: i32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) as u32 + 2) / 5 + d as u32 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era as i64 * 146097 + doe as i64 - 719468
}

pub fn rtc_read_epoch() -> u64 {
    for _ in 0..1_000_000 {
        if cmos_read(0x0A) & 0x80 == 0 {
            break;
        }
    }
    let mut sec = cmos_read(0x00);
    let mut min = cmos_read(0x02);
    let mut hour = cmos_read(0x04);
    let mut day = cmos_read(0x07);
    let mut month = cmos_read(0x08);
    let mut year = cmos_read(0x09);
    let b = cmos_read(0x0B);
    let pm = hour & 0x80;
    hour &= 0x7F;
    if b & 0x04 == 0 {
        sec = bcd(sec);
        min = bcd(min);
        hour = bcd(hour);
        day = bcd(day);
        month = bcd(month);
        year = bcd(year);
    }
    if b & 0x02 == 0 && pm != 0 {
        hour = (hour + 12) % 24;
    }
    let full_year = 2000 + year as i32;
    let days = days_from_civil(full_year, month as i32, day as i32);
    (days * 86400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64) as u64
}

pub fn serial_irq() {
    for _ in 0..128 {
        let iir = inb(COM1 + 2);
        if iir & 0x01 != 0 {
            break;
        }
        let cause = (iir >> 1) & 0x07;
        if cause == 2 || cause == 6 {
            while inb(COM1 + 5) & 0x01 != 0 {
                let c = inb(COM1);
                tty::tty_console_input(c);
            }
        } else if cause == 3 {
            let _ = inb(COM1 + 5);
        } else {
            break;
        }
    }
}

pub fn serial_start_irq() {
    serial_enable_irq();
}

pub fn power_off() -> ! {
    crate::arch::power_off()
}

#[allow(dead_code)]
pub fn reboot_machine() -> ! {
    crate::arch::reboot_machine()
}
