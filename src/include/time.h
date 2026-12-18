#ifndef TINYOS_TIME_H
#define TINYOS_TIME_H

#include "types.h"

struct timespec {
    s64 tv_sec;
    s64 tv_nsec;
};
struct timeval {
    s64 tv_sec;
    s64 tv_usec;
};
struct timezone {
    int tz_minuteswest;
    int tz_dsttime;
};

#define CLOCK_REALTIME           0
#define CLOCK_MONOTONIC          1
#define CLOCK_PROCESS_CPUTIME_ID 2
#define CLOCK_THREAD_CPUTIME_ID  3
#define CLOCK_MONOTONIC_RAW      4
#define CLOCK_REALTIME_COARSE    5
#define CLOCK_MONOTONIC_COARSE   6
#define CLOCK_BOOTTIME           7

extern u64 boot_epoch;
void clock_realtime(struct timespec *ts);
void clock_monotonic(struct timespec *ts);
u64 time_ns_since_boot(void);

#endif
