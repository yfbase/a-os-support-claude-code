#include "fs.h"
#include "x86.h"

void power_off(void)
{
    cli();
    /* ACPI PM1a_CNT (QEMU pc/q35) then Bochs/older QEMU shutdown port. */
    outw(0x604, 0x2000);
    outw(0xB004, 0x2000);
    outw(0x4004, 0x3400);
    for (;;) { cli(); hlt(); }
}

void reboot_machine(void)
{
    cli();
    outb(0xCF9, 0x02);
    outb(0xCF9, 0x06);
    outb(0x64, 0xFE);
    /* Fallback: triple fault by loading a null IDT and raising an exception. */
    struct { u16 limit; u64 base; } PACKED idtr = { 0, 0 };
    __asm__ volatile("lidt (%0); int3" : : "r"(&idtr) : "memory");
    for (;;) { cli(); hlt(); }
}
