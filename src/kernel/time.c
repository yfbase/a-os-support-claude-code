#include "time.h"
#include "sched.h"
#include "x86.h"

u64 time_ns_since_boot(void)
{
    u64 flags = irq_save();
    u64 t = jiffies;
    irq_restore(flags);
    return t * (1000000000UL / HZ);
}

void clock_monotonic(struct timespec *ts)
{
    u64 ns = time_ns_since_boot();
    ts->tv_sec = (s64)(ns / 1000000000UL);
    ts->tv_nsec = (s64)(ns % 1000000000UL);
}

void clock_realtime(struct timespec *ts)
{
    u64 ns = time_ns_since_boot();
    ts->tv_sec = (s64)(boot_epoch + ns / 1000000000UL);
    ts->tv_nsec = (s64)(ns % 1000000000UL);
}
