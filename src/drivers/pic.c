#include "drivers.h"
#include "x86.h"

#define PIC1_CMD  0x20
#define PIC1_DATA 0x21
#define PIC2_CMD  0xA0
#define PIC2_DATA 0xA1

void pic_init(void)
{
    outb(PIC1_CMD, 0x11); io_wait();
    outb(PIC2_CMD, 0x11); io_wait();
    outb(PIC1_DATA, 0x20); io_wait(); /* master vector offset 32 */
    outb(PIC2_DATA, 0x28); io_wait(); /* slave vector offset 40 */
    outb(PIC1_DATA, 0x04); io_wait(); /* slave on IRQ2 */
    outb(PIC2_DATA, 0x02); io_wait();
    outb(PIC1_DATA, 0x01); io_wait(); /* 8086 mode */
    outb(PIC2_DATA, 0x01); io_wait();
    outb(PIC1_DATA, 0xFF);
    outb(PIC2_DATA, 0xFF);
    /* Cascade line must stay unmasked so slave IRQs can pass. */
    outb(PIC1_DATA, (u8)(inb(PIC1_DATA) & ~(1 << 2)));
}

void pic_unmask(int irq)
{
    if (irq < 8) {
        outb(PIC1_DATA, (u8)(inb(PIC1_DATA) & ~(1 << irq)));
    } else {
        irq -= 8;
        outb(PIC2_DATA, (u8)(inb(PIC2_DATA) & ~(1 << irq)));
        outb(PIC1_DATA, (u8)(inb(PIC1_DATA) & ~(1 << 2)));
    }
}

void pic_mask(int irq)
{
    if (irq < 8) outb(PIC1_DATA, (u8)(inb(PIC1_DATA) | (1 << irq)));
    else outb(PIC2_DATA, (u8)(inb(PIC2_DATA) | (1 << (irq - 8))));
}

void pic_eoi(int irq)
{
    if (irq >= 8) outb(PIC2_CMD, 0x20);
    outb(PIC1_CMD, 0x20);
}
