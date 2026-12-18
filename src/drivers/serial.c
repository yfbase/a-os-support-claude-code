#include "drivers.h"
#include "x86.h"
#include "tty.h"

#define COM1 0x3F8

static void serial_hw_init(int enable_rx_irq)
{
    outb(COM1 + 1, 0x00); /* disable interrupts */
    outb(COM1 + 3, 0x80); /* DLAB */
    outb(COM1 + 0, 0x01); /* 115200 baud */
    outb(COM1 + 1, 0x00);
    outb(COM1 + 3, 0x03); /* 8N1 */
    outb(COM1 + 2, 0xC7); /* FIFO enable, clear, 14-byte threshold */
    outb(COM1 + 4, 0x0B); /* DTR | RTS | OUT2 (IRQ enable) */
    outb(COM1 + 1, enable_rx_irq ? 0x01 : 0x00);
}

void serial_early_init(void)
{
    serial_hw_init(0);
}

void serial_init(void)
{
    serial_hw_init(0);
}

void serial_enable_irq(void)
{
    while (inb(COM1 + 5) & 0x01) (void)inb(COM1);
    outb(COM1 + 1, 0x01);
}

void serial_putc(char c)
{
    while (!(inb(COM1 + 5) & 0x20)) {}
    outb(COM1, (u8)c);
}

void serial_write(const char *s, size_t n)
{
    for (size_t i = 0; i < n; i++) serial_putc(s[i]);
}

void serial_irq(void)
{
    for (int i = 0; i < 128; i++) {
        u8 iir = inb(COM1 + 2);
        if (iir & 0x01) break; /* no interrupt pending */
        u8 cause = (iir >> 1) & 0x07;
        if (cause == 2 || cause == 6) {
            while (inb(COM1 + 5) & 0x01) {
                char c = (char)inb(COM1);
                tty_console_input(c);
            }
        } else if (cause == 3) {
            (void)inb(COM1 + 5);
        } else {
            break;
        }
    }
}
