//! Early serial console and kernel log ring.

use core::fmt::{self, Write};
use crate::arch::{inb, outb};
use crate::sync::SpinLock;

const COM1: u16 = 0x3F8;
const KLOG_SIZE: usize = 16384;

struct Klog {
    buf: [u8; KLOG_SIZE],
    head: usize,
    len: usize,
}

impl Klog {
    const fn new() -> Self {
        Self { buf: [0; KLOG_SIZE], head: 0, len: 0 }
    }
    fn push(&mut self, s: &[u8]) {
        for &b in s {
            self.buf[self.head] = b;
            self.head = (self.head + 1) % KLOG_SIZE;
            if self.len < KLOG_SIZE {
                self.len += 1;
            }
        }
    }
    fn read(&mut self, out: &mut [u8], clear: bool) -> usize {
        let n = out.len().min(self.len);
        let start = (self.head + KLOG_SIZE - self.len) % KLOG_SIZE;
        for (i, b) in out.iter_mut().take(n).enumerate() {
            *b = self.buf[(start + i) % KLOG_SIZE];
        }
        if clear {
            self.len = 0;
        }
        n
    }
    fn size(&self) -> usize {
        self.len
    }
}

static KLOG: SpinLock<Klog> = SpinLock::new(Klog::new());

pub fn klog_size() -> usize {
    KLOG.lock().size()
}

pub fn klog_read(out: &mut [u8], clear: bool) -> usize {
    KLOG.lock().read(out, clear)
}

#[allow(dead_code)]
pub fn serial_early_init() {
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x80);
    outb(COM1, 0x01);
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03);
    outb(COM1 + 2, 0xC7);
    outb(COM1 + 4, 0x0B);
}

pub fn serial_init() {
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x80);
    outb(COM1, 0x01);
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03);
    outb(COM1 + 2, 0xC7);
    outb(COM1 + 4, 0x0B);
}

pub fn serial_enable_irq() {
    while inb(COM1 + 5) & 0x01 != 0 {
        let _ = inb(COM1);
    }
    outb(COM1 + 1, 0x01);
}

#[inline]
pub fn serial_putc(c: u8) {
    while inb(COM1 + 5) & 0x20 == 0 {}
    outb(COM1, c);
}

pub fn serial_write(s: &[u8]) {
    for &b in s {
        serial_putc(b);
    }
}

pub struct ConsoleWriter;

impl Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut last = 0;
        for chunk in s.split_inclusive('\n') {
            let trimmed = chunk.trim_end_matches('\n');
            if !trimmed.is_empty() {
                let mut buf = [0u8; 256];
                let mut idx = 0;
                for b in trimmed.bytes() {
                    buf[idx] = b;
                    idx += 1;
                    if idx == buf.len() {
                        serial_write(&buf);
                        KLOG.lock().push(&buf);
                        idx = 0;
                    }
                }
                if idx > 0 {
                    serial_write(&buf[..idx]);
                    KLOG.lock().push(&buf[..idx]);
                }
            }
            if chunk.ends_with('\n') {
                serial_write(b"\r\n");
                KLOG.lock().push(b"\n");
            }
            last += chunk.len();
        }
        let _ = last;
        Ok(())
    }
}

pub fn kprint(args: fmt::Arguments) {
    let _ = ConsoleWriter.write_fmt(args);
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::console::kprint(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! kprintln {
    () => { $crate::console::kprint(format_args!("\n")) };
    ($($arg:tt)*) => {{
        $crate::console::kprint(format_args!("{}\n", format_args!($($arg)*)));
    }};
}

pub fn panic_console(info: &core::panic::PanicInfo) -> ! {
    crate::arch::cli();
    kprint(format_args!("\n========== KERNEL PANIC ==========\n{}\nSystem halted.\n", info));
    crate::arch::panic_halt();
}
