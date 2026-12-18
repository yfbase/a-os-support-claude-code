#ifndef TINYOS_TYPES_H
#define TINYOS_TYPES_H

#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>
#include <stdbool.h>

typedef uint8_t u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;
typedef int8_t s8;
typedef int16_t s16;
typedef int32_t s32;
typedef int64_t s64;
typedef long ssize_t;
typedef long off_t;

#define ALIGN_UP(x, a)   (((x) + ((a) - 1)) & ~((a) - 1))
#define ALIGN_DOWN(x, a) ((x) & ~((a) - 1))
#define ARRAY_SIZE(a)    (sizeof(a) / sizeof((a)[0]))
#define MIN(a, b)        ((a) < (b) ? (a) : (b))
#define MAX(a, b)        ((a) > (b) ? (a) : (b))
#ifndef offsetof
#define offsetof(t, m)   __builtin_offsetof(t, m)
#endif
#define container_of(p, t, m) ((t *)((char *)(p) - offsetof(t, m)))
#define PACKED           __attribute__((packed))
#define NORETURN         __attribute__((noreturn))
#define UNUSED(x)        ((void)(x))

#define PAGE_SIZE  4096UL
#define PAGE_SHIFT 12
#define PAGE_MASK  (~(PAGE_SIZE - 1))

/* Kernel lives in the top 2 GiB at KERNEL_VIRT_BASE, loaded at 64MiB physical.
 * Physical memory is mapped at PHYS_MAP_BASE; the entire low canonical half
 * is available to user space (except the 0..2MiB boot area and the stack). */
#define KERNEL_PHYS_BASE   0x0000000004000000UL
#define KERNEL_VIRT_BASE   0xFFFFFFFF80000000UL
#define KERNEL_BASE        KERNEL_PHYS_BASE
#define KERNEL_MAP_SIZE    0x0000000001000000UL  /* 16 MiB reserved for kernel image */
#define PHYS_MAP_BASE      0xFFFF800000000000UL
#define PHYS_MAP_MAX       0x0000000100000000UL  /* 4 GiB */
#define USER_TOP           0x0000800000000000UL  /* 128 TiB canonical low half */
#define USER_STACK_TOP     0x00007FFFFFFFE000UL
#define USER_STACK_SIZE    (8UL * 1024 * 1024)
#define USER_MMAP_TOP      (USER_STACK_TOP - USER_STACK_SIZE)
#define USER_BRK_LIMIT     USER_MMAP_TOP

static inline void *phys_to_virt(u64 pa) { return (void *)(PHYS_MAP_BASE + pa); }
static inline u64 virt_to_phys(const void *va)
{
    u64 v = (u64)va;
    if (v >= KERNEL_VIRT_BASE) return v - KERNEL_VIRT_BASE + KERNEL_PHYS_BASE;
    if (v >= PHYS_MAP_BASE && v < PHYS_MAP_BASE + PHYS_MAP_MAX) return v - PHYS_MAP_BASE;
    return v; /* identity (low .boot area) */
}

#endif
