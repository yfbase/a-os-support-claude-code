#ifndef TINYOS_MM_H
#define TINYOS_MM_H

#include "types.h"

/* Page table entry flags */
#define PTE_P   0x001UL
#define PTE_W   0x002UL
#define PTE_U   0x004UL
#define PTE_PWT 0x008UL
#define PTE_PCD 0x010UL
#define PTE_A   0x020UL
#define PTE_D   0x040UL
#define PTE_PS  0x080UL
#define PTE_G   0x100UL
#define PTE_NX  (1UL << 63)
#define PTE_ADDR_MASK 0x000FFFFFFFFFF000UL

#define MAX_PHYS_REGIONS 64
struct phys_region {
    u64 start;
    u64 end;
    int usable;
};

/* Physical memory manager */
void pmm_init(struct phys_region *regions, int nr, u64 max_phys,
              u64 initrd_start, u64 initrd_end, u64 mb_start, u64 mb_end);
u64 pmm_alloc_pages(int n);
u64 pmm_alloc_page(void);
void pmm_free_pages(u64 pa, int n);
void pmm_free_page(u64 pa);
u64 pmm_total_pages(void);
u64 pmm_free_count(void);

/* Virtual memory / kernel page tables */
void vmm_init(u64 max_phys);
extern u64 kernel_pml4[512];
extern u64 kernel_pd[512];
extern u64 kernel_pml4_phys;
void vmm_load_kernel(void);
u64 *pt_walk(u64 pml4_phys, u64 va, int create);
u64 pt_lookup(u64 pml4_phys, u64 va, u64 *out_flags);
int pt_map_page(u64 pml4_phys, u64 va, u64 pa, u64 flags);
void pt_unmap_page(u64 pml4_phys, u64 va, int free_frame);
void pt_free_user_tables(u64 pml4_phys);
void pt_unmap_range(u64 pml4_phys, u64 start, u64 end);
void pt_protect_range(u64 pml4_phys, u64 start, u64 end, u32 prot);

/* Kernel heap */
void kheap_init(void);
void *kmalloc(size_t size);
void *kzalloc(size_t size);
void kfree(void *ptr);
void *krealloc(void *ptr, size_t size);
size_t ksize(const void *ptr);

/* Process address spaces */
struct inode;
struct vma {
    u64 start;
    u64 end;
    u32 prot;
    int is_anon;
    struct inode *inode;   /* file-backed mapping (private) */
    u64 pgoff;
    struct vma *next;
};

struct mm {
    u64 pml4_phys;
    struct vma *vmas;
    u64 brk_start;
    u64 brk_end;
    u64 mmap_top;
    int refcount;
};

#define PROT_READ  1
#define PROT_WRITE 2
#define PROT_EXEC  4

struct mm *mm_create(void);
struct mm *mm_fork(struct mm *old);
void mm_destroy(struct mm *mm);
void mm_switch(struct mm *mm);
int mm_add_vma(struct mm *mm, u64 start, u64 end, u32 prot, int is_anon,
               struct inode *inode, u64 pgoff);
struct vma *mm_find_vma(struct mm *mm, u64 addr);
int mm_handle_fault(struct mm *mm, u64 addr, u64 error_code);
int mm_ensure_page(struct mm *mm, u64 addr, int write);
int mm_unmap_range(struct mm *mm, u64 start, u64 end);
int mm_mprotect(struct mm *mm, u64 start, u64 size, u32 prot);
u64 mm_find_free_area(struct mm *mm, u64 len);
void mm_free_page_tables_only(u64 pml4_phys);

/* User memory access (current address space) */
int copy_from_user(void *dst, const void *src, size_t n);
int copy_to_user(void *dst, const void *src, size_t n);
int copy_str_from_user(char *dst, const char *src, size_t max);
u64 mm_translate(struct mm *mm, u64 va, u64 *flags);

#endif
