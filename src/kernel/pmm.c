#include "mm.h"
#include "string.h"
#include "printk.h"

/* 1 bit per 4KiB page, covers up to 4 GiB. */
#define MAX_PAGES (PHYS_MAP_MAX / PAGE_SIZE)
static u64 pmm_bitmap[MAX_PAGES / 64];
static u64 total_pages;
static u64 free_pages;
static u64 alloc_hint;

static inline int bit_test(u64 idx) { return (pmm_bitmap[idx / 64] >> (idx % 64)) & 1; }
static inline void bit_set(u64 idx) { pmm_bitmap[idx / 64] |= 1UL << (idx % 64); }
static inline void bit_clear(u64 idx) { pmm_bitmap[idx / 64] &= ~(1UL << (idx % 64)); }

static void pmm_free_range(u64 start, u64 end)
{
    start = ALIGN_UP(start, PAGE_SIZE);
    end = ALIGN_DOWN(end, PAGE_SIZE);
    if (end > PHYS_MAP_MAX) end = PHYS_MAP_MAX;
    for (u64 a = start; a < end; a += PAGE_SIZE) {
        u64 idx = a >> PAGE_SHIFT;
        if (bit_test(idx)) {
            bit_clear(idx);
            free_pages++;
        }
    }
}

static void pmm_reserve_range(u64 start, u64 end)
{
    start = ALIGN_DOWN(start, PAGE_SIZE);
    end = ALIGN_UP(end, PAGE_SIZE);
    if (end > PHYS_MAP_MAX) end = PHYS_MAP_MAX;
    for (u64 a = start; a < end; a += PAGE_SIZE) {
        u64 idx = a >> PAGE_SHIFT;
        if (!bit_test(idx)) {
            bit_set(idx);
            free_pages--;
        }
    }
}

void pmm_init(struct phys_region *regions, int nr, u64 max_phys,
              u64 initrd_start, u64 initrd_end, u64 mb_start, u64 mb_end)
{
    if (max_phys > PHYS_MAP_MAX) max_phys = PHYS_MAP_MAX;
    total_pages = max_phys / PAGE_SIZE;
    free_pages = 0;
    memset(pmm_bitmap, 0xFF, sizeof(pmm_bitmap));

    for (int i = 0; i < nr; i++) {
        if (regions[i].usable)
            pmm_free_range(MAX(regions[i].start, 0x100000UL), regions[i].end);
    }

    extern char _boot_end[];
    extern char _kernel_end[];
    extern char _kernel_phys_end[];
    /* Reserve boot area, low 1MiB and the physical kernel image. */
    pmm_reserve_range(0, (u64)_boot_end);
    pmm_reserve_range(KERNEL_PHYS_BASE, (u64)_kernel_phys_end);
    if (initrd_end > initrd_start)
        pmm_reserve_range(initrd_start, initrd_end);
    if (mb_end > mb_start)
        pmm_reserve_range(mb_start, mb_end);
    alloc_hint = ALIGN_UP((u64)_kernel_phys_end, PAGE_SIZE) >> PAGE_SHIFT;
    if (alloc_hint >= total_pages) alloc_hint = 0;
}

static int find_free_run(u64 start, u64 n, u64 *out)
{
    if (n == 0 || n > total_pages) return 0;
    for (u64 i = start; i + n <= total_pages; ) {
        if (bit_test(i)) { i++; continue; }
        u64 j = 1;
        while (j < n && !bit_test(i + j)) j++;
        if (j == n) { *out = i; return 1; }
        i += j;
    }
    return 0;
}

u64 pmm_alloc_pages(int n)
{
    if (n <= 0) return 0;
    if ((u64)n > free_pages) return 0;
    u64 idx = 0;
    if (!find_free_run(alloc_hint, (u64)n, &idx)) {
        if (!find_free_run(0, (u64)n, &idx)) return 0;
    }
    for (int i = 0; i < n; i++) bit_set(idx + i);
    free_pages -= (u64)n;
    alloc_hint = idx + (u64)n;
    if (alloc_hint >= total_pages) alloc_hint = 0;
    u64 pa = idx << PAGE_SHIFT;
    /* Zero pages (we are called only after the physical map exists). */
    memset(phys_to_virt(pa), 0, (size_t)n * PAGE_SIZE);
    return pa;
}

u64 pmm_alloc_page(void) { return pmm_alloc_pages(1); }

void pmm_free_pages(u64 pa, int n)
{
    if (!pa || pa >= PHYS_MAP_MAX) return;
    u64 idx = pa >> PAGE_SHIFT;
    for (int i = 0; i < n && idx + (u64)i < total_pages; i++) {
        if (bit_test(idx + i)) {
            bit_clear(idx + i);
            free_pages++;
        }
    }
    if (idx < alloc_hint) alloc_hint = idx;
}

void pmm_free_page(u64 pa) { pmm_free_pages(pa, 1); }
u64 pmm_total_pages(void) { return total_pages; }
u64 pmm_free_count(void) { return free_pages; }
