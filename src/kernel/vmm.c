#include "mm.h"
#include "x86.h"
#include "string.h"
#include "printk.h"

u64 kernel_pml4[512] __attribute__((aligned(4096)));
u64 kernel_pd[512] __attribute__((aligned(4096)));
u64 kernel_pml4_phys;

static u64 kernel_pdpt[512] __attribute__((aligned(4096)));
static u64 kernel_pdpt_high[512] __attribute__((aligned(4096)));
static u64 kernel_pd_high[512] __attribute__((aligned(4096)));
static u64 physmap_pdpt[512] __attribute__((aligned(4096)));
static u64 physmap_pd[4][512] __attribute__((aligned(4096)));

#define KERNEL_PD_COUNT (KERNEL_MAP_SIZE / 0x200000UL)

void vmm_init(u64 max_phys)
{
    memset(kernel_pml4, 0, sizeof(kernel_pml4));
    memset(kernel_pd, 0, sizeof(kernel_pd));
    memset(kernel_pdpt, 0, sizeof(kernel_pdpt));
    memset(kernel_pdpt_high, 0, sizeof(kernel_pdpt_high));
    memset(kernel_pd_high, 0, sizeof(kernel_pd_high));
    memset(physmap_pdpt, 0, sizeof(physmap_pdpt));
    memset(physmap_pd, 0, sizeof(physmap_pd));

    /* Low supervisor identity map for the first 2MiB (boot area + boot stack). */
    kernel_pd[0] = 0x0UL | PTE_P | PTE_W | PTE_PS;
    kernel_pdpt[0] = virt_to_phys(kernel_pd) | PTE_P | PTE_W;
    kernel_pml4[0] = virt_to_phys(kernel_pdpt) | PTE_P | PTE_W;

    /* High-half kernel mapping at KERNEL_VIRT_BASE (PML4[511], PDPT[510], PD[0..]). */
    for (u64 i = 0; i < KERNEL_PD_COUNT; i++) {
        kernel_pd_high[i] =
            (KERNEL_PHYS_BASE + i * 0x200000UL) | PTE_P | PTE_W | PTE_PS;
    }
    kernel_pdpt_high[510] = virt_to_phys(kernel_pd_high) | PTE_P | PTE_W;
    kernel_pml4[511] = virt_to_phys(kernel_pdpt_high) | PTE_P | PTE_W;

    /* Physical memory map at PHYS_MAP_BASE (PML4 index 256). Map the full
     * 4 GiB window so PCI MMIO BARs (e.g. e1000) are reachable via phys_to_virt. */
    if (max_phys > PHYS_MAP_MAX) max_phys = PHYS_MAP_MAX;
    for (int p = 0; p < 4; p++) {
        physmap_pdpt[p] = virt_to_phys(physmap_pd[p]) | PTE_P | PTE_W;
        for (int j = 0; j < 512; j++) {
            u64 pa = ((u64)p << 30) + ((u64)j << 21);
            u64 flags = PTE_P | PTE_W | PTE_PS;
            if (pa >= 0xC0000000UL) flags |= PTE_PCD | PTE_PWT;
            physmap_pd[p][j] = pa | flags;
        }
    }
    kernel_pml4[256] = virt_to_phys(physmap_pdpt) | PTE_P | PTE_W;
    kernel_pml4_phys = virt_to_phys(kernel_pml4);

    vmm_load_kernel();
}

void vmm_load_kernel(void)
{
    write_cr3(kernel_pml4_phys);
}

/* Walk page tables. Returns pointer to the leaf PTE, or NULL. Sets *ps_flag if a 2MiB page is hit. */
static u64 *pt_walk_ex(u64 pml4_phys, u64 va, int create, int *ps_flag)
{
    if (ps_flag) *ps_flag = 0;
    if (va >= PHYS_MAP_BASE) {
        /* Only support canonical low addresses via this helper. */
        if (va < USER_TOP) return NULL;
    }
    u64 *pml4 = phys_to_virt(pml4_phys & PTE_ADDR_MASK);
    u64 i4 = (va >> 39) & 0x1FF;
    if (!(pml4[i4] & PTE_P)) {
        if (!create) return NULL;
        u64 pa = pmm_alloc_page();
        if (!pa) return NULL;
        pml4[i4] = pa | PTE_P | PTE_W | PTE_U;
    }
    if (pml4[i4] & PTE_PS) { if (ps_flag) *ps_flag = 1; return &pml4[i4]; }
    u64 *pdpt = phys_to_virt(pml4[i4] & PTE_ADDR_MASK);
    u64 i3 = (va >> 30) & 0x1FF;
    if (!(pdpt[i3] & PTE_P)) {
        if (!create) return NULL;
        u64 pa = pmm_alloc_page();
        if (!pa) return NULL;
        pdpt[i3] = pa | PTE_P | PTE_W | PTE_U;
    }
    if (pdpt[i3] & PTE_PS) { if (ps_flag) *ps_flag = 1; return &pdpt[i3]; }
    u64 *pd = phys_to_virt(pdpt[i3] & PTE_ADDR_MASK);
    u64 i2 = (va >> 21) & 0x1FF;
    if (!(pd[i2] & PTE_P)) {
        if (!create) return NULL;
        u64 pa = pmm_alloc_page();
        if (!pa) return NULL;
        pd[i2] = pa | PTE_P | PTE_W | PTE_U;
    }
    if (pd[i2] & PTE_PS) { if (ps_flag) *ps_flag = 1; return &pd[i2]; }
    u64 *pt = phys_to_virt(pd[i2] & PTE_ADDR_MASK);
    u64 i1 = (va >> 12) & 0x1FF;
    return &pt[i1];
}

u64 *pt_walk(u64 pml4_phys, u64 va, int create)
{
    return pt_walk_ex(pml4_phys, va, create, NULL);
}

u64 pt_lookup(u64 pml4_phys, u64 va, u64 *out_flags)
{
    int ps = 0;
    u64 *pte = pt_walk_ex(pml4_phys, va, 0, &ps);
    if (!pte || !(*pte & PTE_P)) return 0;
    if (out_flags) *out_flags = *pte & ~PTE_ADDR_MASK;
    if (ps) {
        /* 2MiB page: keep offset within the large page */
        return (*pte & 0x000FFFFFFFE00000UL) | (va & 0x1FFFFFUL);
    }
    return (*pte & PTE_ADDR_MASK) | (va & 0xFFFUL);
}

int pt_map_page(u64 pml4_phys, u64 va, u64 pa, u64 flags)
{
    u64 *pte = pt_walk(pml4_phys, va, 1);
    if (!pte) return -1;
    *pte = (pa & PTE_ADDR_MASK) | flags | PTE_P;
    return 0;
}

void pt_unmap_page(u64 pml4_phys, u64 va, int free_frame)
{
    int ps = 0;
    u64 *pte = pt_walk_ex(pml4_phys, va, 0, &ps);
    if (!pte || !(*pte & PTE_P) || ps) return;
    if (free_frame) pmm_free_page(*pte & PTE_ADDR_MASK);
    *pte = 0;
}

/* Free all user-half page-table pages and user data frames (skips shared kernel entries). */
void pt_free_user_tables(u64 pml4_phys)
{
    u64 *pml4 = phys_to_virt(pml4_phys & PTE_ADDR_MASK);
    for (u64 i4 = 0; i4 < 256; i4++) {
        if (!(pml4[i4] & PTE_P)) continue;
        u64 *pdpt = phys_to_virt(pml4[i4] & PTE_ADDR_MASK);
        for (u64 i3 = 0; i3 < 512; i3++) {
            if (!(pdpt[i3] & PTE_P)) continue;
            u64 *pd = phys_to_virt(pdpt[i3] & PTE_ADDR_MASK);
            for (u64 i2 = 0; i2 < 512; i2++) {
                if (!(pd[i2] & PTE_P)) continue;
                if (pd[i2] & PTE_PS) continue; /* shared kernel 2MiB mapping, never owned */
                u64 *pt = phys_to_virt(pd[i2] & PTE_ADDR_MASK);
                for (u64 i1 = 0; i1 < 512; i1++) {
                    if (pt[i1] & PTE_ADDR_MASK) pmm_free_page(pt[i1] & PTE_ADDR_MASK);
                }
                pmm_free_page(pd[i2] & PTE_ADDR_MASK);
            }
            pmm_free_page(pdpt[i3] & PTE_ADDR_MASK);
        }
        pmm_free_page(pml4[i4] & PTE_ADDR_MASK);
    }
    pml4[0] = 0;
}

void mm_free_page_tables_only(u64 pml4_phys)
{
    pmm_free_page(pml4_phys & PTE_ADDR_MASK);
}

/* Unmap and free all present user 4K pages in [start, end), traversing only
 * existing page-table levels so huge sparse reservations stay cheap. */
void pt_unmap_range(u64 pml4_phys, u64 start, u64 end)
{
    start = ALIGN_DOWN(start, PAGE_SIZE);
    end = ALIGN_UP(end, PAGE_SIZE);
    if (end <= start || end > USER_TOP) return;
    u64 *pml4 = phys_to_virt(pml4_phys & PTE_ADDR_MASK);
    for (u64 i4 = (start >> 39) & 0x1FF; i4 <= (((end - 1) >> 39) & 0x1FF); i4++) {
        if (!(pml4[i4] & PTE_P) || (pml4[i4] & PTE_PS)) continue;
        u64 *pdpt = phys_to_virt(pml4[i4] & PTE_ADDR_MASK);
        u64 s3 = (i4 == ((start >> 39) & 0x1FF)) ? ((start >> 30) & 0x1FF) : 0;
        u64 e3 = (i4 == (((end - 1) >> 39) & 0x1FF)) ? (((end - 1) >> 30) & 0x1FF) : 511;
        for (u64 i3 = s3; i3 <= e3; i3++) {
            if (!(pdpt[i3] & PTE_P) || (pdpt[i3] & PTE_PS)) continue;
            u64 *pd = phys_to_virt(pdpt[i3] & PTE_ADDR_MASK);
            u64 s2 = (i3 == s3) ? ((start >> 21) & 0x1FF) : 0;
            u64 e2 = (i3 == e3) ? (((end - 1) >> 21) & 0x1FF) : 511;
            for (u64 i2 = s2; i2 <= e2; i2++) {
                if (!(pd[i2] & PTE_P) || (pd[i2] & PTE_PS)) continue;
                u64 *pt = phys_to_virt(pd[i2] & PTE_ADDR_MASK);
                u64 s1 = (i2 == s2) ? ((start >> 12) & 0x1FF) : 0;
                u64 e1 = (i2 == e2) ? (((end - 1) >> 12) & 0x1FF) : 511;
                for (u64 i1 = s1; i1 <= e1; i1++) {
                    if (pt[i1] & PTE_ADDR_MASK) {
                        pmm_free_page(pt[i1] & PTE_ADDR_MASK);
                        pt[i1] = 0;
                    }
                }
            }
        }
    }
}

/* Update protection flags of resident user pages in [start, end). */
void pt_protect_range(u64 pml4_phys, u64 start, u64 end, u32 prot)
{
    start = ALIGN_DOWN(start, PAGE_SIZE);
    end = ALIGN_UP(end, PAGE_SIZE);
    if (end <= start || end > USER_TOP) return;
    u64 base_flags = PTE_U;
    if (prot & PROT_WRITE) base_flags |= PTE_W;
    if (!(prot & PROT_EXEC)) base_flags |= PTE_NX;
    u64 *pml4 = phys_to_virt(pml4_phys & PTE_ADDR_MASK);
    for (u64 i4 = (start >> 39) & 0x1FF; i4 <= (((end - 1) >> 39) & 0x1FF); i4++) {
        if (!(pml4[i4] & PTE_P) || (pml4[i4] & PTE_PS)) continue;
        u64 *pdpt = phys_to_virt(pml4[i4] & PTE_ADDR_MASK);
        u64 s3 = (i4 == ((start >> 39) & 0x1FF)) ? ((start >> 30) & 0x1FF) : 0;
        u64 e3 = (i4 == (((end - 1) >> 39) & 0x1FF)) ? (((end - 1) >> 30) & 0x1FF) : 511;
        for (u64 i3 = s3; i3 <= e3; i3++) {
            if (!(pdpt[i3] & PTE_P) || (pdpt[i3] & PTE_PS)) continue;
            u64 *pd = phys_to_virt(pdpt[i3] & PTE_ADDR_MASK);
            u64 s2 = (i3 == s3) ? ((start >> 21) & 0x1FF) : 0;
            u64 e2 = (i3 == e3) ? (((end - 1) >> 21) & 0x1FF) : 511;
            for (u64 i2 = s2; i2 <= e2; i2++) {
                if (!(pd[i2] & PTE_P) || (pd[i2] & PTE_PS)) continue;
                u64 *pt = phys_to_virt(pd[i2] & PTE_ADDR_MASK);
                u64 s1 = (i2 == s2) ? ((start >> 12) & 0x1FF) : 0;
                u64 e1 = (i2 == e2) ? (((end - 1) >> 12) & 0x1FF) : 511;
                for (u64 i1 = s1; i1 <= e1; i1++) {
                    u64 pa = pt[i1] & PTE_ADDR_MASK;
                    if (!pa) continue;
                    u64 pfl = PTE_P | base_flags;
                    if (!(prot & (PROT_READ | PROT_WRITE | PROT_EXEC))) pfl &= ~PTE_P;
                    pt[i1] = pa | pfl;
                }
            }
        }
    }
}
