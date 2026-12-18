#include "drivers.h"
#include "x86.h"

static u8 cmos_read(u8 reg)
{
    outb(0x70, (u8)(0x80 | reg));
    return inb(0x71);
}

static int bcd(u8 v) { return (v & 0x0F) + ((v >> 4) * 10); }

/* Days since 1970-01-01 from a civil date (Howard Hinnant's algorithm). */
static s64 days_from_civil(int y, int m, int d)
{
    y -= m <= 2;
    int era = (y >= 0 ? y : y - 399) / 400;
    unsigned yoe = (unsigned)(y - era * 400);
    unsigned doy = (153u * (unsigned)(m + (m > 2 ? -3 : 9)) + 2) / 5 + (unsigned)d - 1;
    unsigned doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    return (s64)era * 146097 + (s64)doe - 719468;
}

u64 rtc_read_epoch(void)
{
    u8 sec, min, hour, day, month, year, b;
    for (int tries = 0; tries < 1000000; tries++) {
        if (!(cmos_read(0x0A) & 0x80)) break;
    }
    sec = cmos_read(0x00);
    min = cmos_read(0x02);
    hour = cmos_read(0x04);
    day = cmos_read(0x07);
    month = cmos_read(0x08);
    year = cmos_read(0x09);
    b = cmos_read(0x0B);
    int pm = hour & 0x80;
    hour &= 0x7F;
    if (!(b & 0x04)) {
        sec = (u8)bcd(sec); min = (u8)bcd(min); hour = (u8)bcd(hour);
        day = (u8)bcd(day); month = (u8)bcd(month); year = (u8)bcd(year);
    }
    if (!(b & 0x02) && pm) hour = (u8)((hour + 12) % 24);
    int full_year = 2000 + year;
    s64 days = days_from_civil(full_year, month, day);
    return (u64)(days * 86400 + hour * 3600 + min * 60 + sec);
}
