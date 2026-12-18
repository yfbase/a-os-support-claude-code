#include "drivers.h"
#include "x86.h"

void pit_init(int hz)
{
    u32 div = 1193182u / (u32)hz;
    if (div > 0xFFFF) div = 0xFFFF;
    outb(0x43, 0x36); /* channel 0, lobyte/hibyte, mode 3 */
    outb(0x40, (u8)(div & 0xFF));
    outb(0x40, (u8)((div >> 8) & 0xFF));
}
