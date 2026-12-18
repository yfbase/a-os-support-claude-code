#include "mm.h"
#include "fs.h"
#include "sched.h"
#include "string.h"
#include "errno.h"
#include "x86.h"
#include "printk.h"

struct mm *mm_create(void)
{
    struct mm *mm = kzalloc(sizeof(*mm));
    if (!mm) return NULL;
    u64 pml4_pa = pmm_alloc_page();
    if (!pml4_pa) { kfree(mm); return NULL; }
    u64 *pml4 = phys_to_virt(pml4_pa);
    memset(pml4, 0, PAGE_SIZE);
    for (int i = 256; i < 512; i++) pml4[i] = kernel_pml4[i];

    /* Private lower-half tables that also carry the shared supervisor kernel mapping. */
    u64 pdpt_pa = pmm_alloc_page();
    u64 pd_pa = pmm_alloc_page();
    if (!pdpt_pa || !pd_pa) {
        if (pdpt_pa) pmm_free_page(pdpt_pa);
        if (pd_pa) pmm_free_page(pd_pa);
        pmm_free_page(pml4_pa);
        kfree(mm);
        return NULL;
    }
    memset(phys_to_virt(pdpt_pa), 0, PAGE_SIZE);
    memset(phys_to_virt(pd_pa), 0, PAGE_SIZE);
    pml4[0] = pdpt_pa | PTE_P | PTE_W | PTE_U;
    u64 *pdpt = phys_to_virt(pdpt_pa);
    pdpt[0] = pd_pa | PTE_P | PTE_W | PTE_U;
    u64 *pd = phys_to_virt(pd_pa);
    pd[0] = kernel_pd[0]; /* 0..2MiB supervisor identity (boot area, low mappings forbidden) */

    mm->pml4_phys = pml4_pa;
    mm->vmas = NULL;
    mm->brk_start = 0;
    mm->brk_end = 0;
    mm->mmap_top = USER_MMAP_TOP;
    mm->refcount = 1;
    return mm;
}

void mm_switch(struct mm *mm)
{
    write_cr3(mm ? mm->pml4_phys : kernel_pml4_phys);
}

struct vma *mm_find_vma(struct mm *mm, u64 addr)
{
    for (struct vma *v = mm->vmas; v; v = v->next) {
        if (addr >= v->start && addr < v->end) return v;
    }
    return NULL;
}

int mm_add_vma(struct mm *mm, u64 start, u64 end, u32 prot, int is_anon,
               struct inode *inode, u64 pgoff)
{
    struct vma *v = kzalloc(sizeof(*v));
    if (!v) return -ENOMEM;
    v->start = start;
    v->end = end;
    v->prot = prot;
    v->is_anon = is_anon;
    v->inode = inode;
    if (inode) inode_ref(inode);
    v->pgoff = pgoff;
    struct vma **pp = &mm->vmas;
    while (*pp && (*pp)->start < start) pp = &(*pp)->next;
    v->next = *pp;
    *pp = v;
    return 0;
}

static void vma_destroy(struct vma *v)
{
    if (v->inode) inode_deref(v->inode);
    kfree(v);
}

static u64 unprot_flags(u32 prot)
{
    u64 f = PTE_P | PTE_U;
    if (prot & PROT_WRITE) f |= PTE_W;
    if (!(prot & PROT_EXEC)) f |= PTE_NX;
    return f;
}

static void unmap_user_page(struct mm *mm, u64 va)
{
    u64 flags = 0;
    u64 pa = pt_lookup(mm->pml4_phys, va, &flags);
    if (pa && !(flags & PTE_PS)) {
        pt_unmap_page(mm->pml4_phys, va, 1);
        invlpg(va);
    }
}

int mm_unmap_range(struct mm *mm, u64 start, u64 end)
{
    start = ALIGN_DOWN(start, PAGE_SIZE);
    end = ALIGN_UP(end, PAGE_SIZE);
    struct vma **pp = &mm->vmas;
    while (*pp) {
        struct vma *v = *pp;
        if (v->end <= start) { pp = &v->next; continue; }
        if (v->start >= end) break;
        u64 os = MAX(v->start, start);
        u64 oe = MIN(v->end, end);
        pt_unmap_range(mm->pml4_phys, os, oe);
        if (os == v->start && oe == v->end) {
            *pp = v->next;
            vma_destroy(v);
        } else if (os == v->start) {
            if (!v->is_anon && v->inode) v->pgoff += (oe - os) / PAGE_SIZE;
            v->start = oe;
            pp = &v->next;
        } else if (oe == v->end) {
            v->end = os;
            pp = &v->next;
        } else {
            struct vma *nv = kzalloc(sizeof(*nv));
            if (!nv) break;
            *nv = *v;
            nv->start = oe;
            if (!v->is_anon && v->inode) {
                nv->pgoff += (oe - v->start) / PAGE_SIZE;
                inode_ref(v->inode);
            }
            v->end = os;
            nv->next = v->next;
            v->next = nv;
            pp = &nv->next;
        }
    }
    if (current && current->mm == mm) write_cr3(mm->pml4_phys);
    return 0;
}

static struct inode *page_fault_inode;

int mm_ensure_page(struct mm *mm, u64 addr, int write)
{
    u64 va = ALIGN_DOWN(addr, PAGE_SIZE);
    if (va >= USER_TOP) return -EFAULT;
    u64 flags = 0;
    u64 pa = pt_lookup(mm->pml4_phys, va, &flags);
    if (pa) {
        if (flags & PTE_PS) return -EFAULT;
        if (write && !(flags & PTE_W)) return -EFAULT;
        return 0;
    }
    struct vma *v = mm_find_vma(mm, addr);
    if (!v) return -EFAULT;
    if (!(v->prot & (PROT_READ | PROT_WRITE | PROT_EXEC))) return -EFAULT;
    if (write && !(v->prot & PROT_WRITE)) return -EFAULT;

    u64 frame = pmm_alloc_page();
    if (!frame) return -ENOMEM;
    u8 *page = phys_to_virt(frame);
    if (!v->is_anon && v->inode) {
        u64 pgoff = v->pgoff + (va - v->start) / PAGE_SIZE;
        u64 file_off = pgoff * PAGE_SIZE;
        if (v->inode->size > file_off && v->inode->ops && v->inode->ops->read) {
            size_t want = (size_t)MIN((u64)PAGE_SIZE, v->inode->size - file_off);
            v->inode->ops->read(v->inode, file_off, page, want);
        }
    }
    if (pt_map_page(mm->pml4_phys, va, frame, unprot_flags(v->prot)) < 0) {
        pmm_free_page(frame);
        return -ENOMEM;
    }
    invlpg(va);
    (void)page_fault_inode;
    return 0;
}

int mm_handle_fault(struct mm *mm, u64 addr, u64 error_code)
{
    if (!mm) return -EFAULT;
    if (addr >= USER_TOP) return -EFAULT;
    if (error_code & 1) {
        /* Protection violation: could be a write to a read-only page. */
        return -EFAULT;
    }
    int write = (error_code & 2) != 0;
    int fetch = (error_code & 0x10) != 0;
    struct vma *v = mm_find_vma(mm, addr);
    if (!v) return -EFAULT;
    if (!(v->prot & (PROT_READ | PROT_WRITE | PROT_EXEC))) return -EFAULT;
    if (write && !(v->prot & PROT_WRITE)) return -EFAULT;
    if (fetch && !(v->prot & PROT_EXEC) && !(v->prot & PROT_READ)) return -EFAULT;
    int r = mm_ensure_page(mm, addr, write);
    if (r == 0 && current) current->min_flt++;
    return r;
}

static struct vma *vma_split(struct mm *mm, struct vma *v, u64 addr)
{
    (void)mm;
    if (addr <= v->start) return v;
    if (addr >= v->end) return v->next;
    struct vma *nv = kzalloc(sizeof(*nv));
    if (!nv) return NULL;
    *nv = *v;
    nv->start = addr;
    if (!v->is_anon && v->inode) {
        nv->pgoff += (addr - v->start) / PAGE_SIZE;
        inode_ref(v->inode);
    }
    v->end = addr;
    nv->next = v->next;
    v->next = nv;
    return nv;
}

int mm_mprotect(struct mm *mm, u64 start, u64 size, u32 prot)
{
    if (size == 0) return 0;
    if (prot & ~(PROT_READ | PROT_WRITE | PROT_EXEC)) return -EINVAL;
    u64 a0 = ALIGN_DOWN(start, PAGE_SIZE);
    u64 a1 = ALIGN_UP(start + size, PAGE_SIZE);
    if (a1 < a0 || a1 > USER_TOP) return -ENOMEM;

    /* Validate full coverage. */
    u64 cursor = a0;
    for (struct vma *v = mm->vmas; v && cursor < a1; v = v->next) {
        if (v->end <= cursor) continue;
        if (v->start > cursor) return -ENOMEM;
        cursor = v->end;
    }
    if (cursor < a1) return -ENOMEM;

    struct vma *v = mm->vmas;
    while (v) {
        if (v->end <= a0) { v = v->next; continue; }
        if (v->start >= a1) break;
        v = vma_split(mm, v, a0);
        if (!v) break;
        if (v->end > a1) {
            if (!vma_split(mm, v, a1)) break;
        }
        v->prot = prot;
        pt_protect_range(mm->pml4_phys, v->start, v->end, prot);
        v = v->next;
    }
    if (current && current->mm == mm) write_cr3(mm->pml4_phys);
    return 0;
}

u64 mm_find_free_area(struct mm *mm, u64 len)
{
    const u64 min_addr = 0x200000UL;
    if (!mm || len == 0) return 0;
    len = ALIGN_UP(len, PAGE_SIZE);
    if (len > USER_TOP - min_addr) return 0;
    u64 top = mm->mmap_top;
    if (top > USER_TOP) top = USER_TOP;
    for (;;) {
        if (top < min_addr + len) return 0;
        u64 cand = ALIGN_DOWN(top - len, PAGE_SIZE);
        int moved = 0;
        for (struct vma *v = mm->vmas; v; v = v->next) {
            if (cand < v->end && cand + len > v->start) {
                if (v->start < min_addr + len) return 0;
                top = v->start;
                moved = 1;
                break;
            }
        }
        if (!moved) return cand;
    }
}

struct mm *mm_fork(struct mm *old)
{
    struct mm *nm = mm_create();
    if (!nm) return NULL;
    nm->brk_start = old->brk_start;
    nm->brk_end = old->brk_end;
    nm->mmap_top = old->mmap_top;

    struct vma **tail = &nm->vmas;
    for (struct vma *v = old->vmas; v; v = v->next) {
        struct vma *nv = kzalloc(sizeof(*nv));
        if (!nv) { mm_destroy(nm); return NULL; }
        *nv = *v;
        nv->next = NULL;
        if (nv->inode) inode_ref(nv->inode);
        *tail = nv;
        tail = &nv->next;
    }

    /* Copy all resident user pages. */
    for (struct vma *v = old->vmas; v; v = v->next) {
        u64 a0 = ALIGN_UP(v->start, PAGE_SIZE);
        for (u64 a = a0; a < v->end; a += PAGE_SIZE) {
            u64 flags = 0;
            u64 pa = pt_lookup(old->pml4_phys, a, &flags);
            if (!pa || !(flags & PTE_P) || !(flags & PTE_U) || (flags & PTE_PS)) continue;
            u64 nf = pmm_alloc_page();
            if (!nf) { mm_destroy(nm); return NULL; }
            memcpy(phys_to_virt(nf), phys_to_virt(pa), PAGE_SIZE);
            u64 nflags = (flags & (PTE_P | PTE_W | PTE_U | PTE_NX));
            if (pt_map_page(nm->pml4_phys, a, nf, nflags) < 0) {
                pmm_free_page(nf);
                mm_destroy(nm);
                return NULL;
            }
        }
    }
    return nm;
}

void mm_destroy(struct mm *mm)
{
    if (!mm) return;
    struct vma *v = mm->vmas;
    while (v) {
        struct vma *next = v->next;
        vma_destroy(v);
        v = next;
    }
    mm->vmas = NULL;
    if (mm->pml4_phys) {
        pt_free_user_tables(mm->pml4_phys);
        pmm_free_page(mm->pml4_phys);
    }
    kfree(mm);
}

u64 mm_translate(struct mm *mm, u64 va, u64 *flags)
{
    if (!mm) return 0;
    return pt_lookup(mm->pml4_phys, va, flags);
}

int copy_to_user(void *dst, const void *src, size_t n)
{
    if (!current || !current->mm) return -EFAULT;
    struct mm *mm = current->mm;
    const u8 *s = src;
    u64 d = (u64)dst;
    while (n > 0) {
        if (d >= USER_TOP) return -EFAULT;
        if (mm_ensure_page(mm, d, 1) < 0) return -EFAULT;
        u64 pa = mm_translate(mm, d, NULL);
        if (!pa) return -EFAULT;
        size_t chunk = MIN(n, (size_t)(PAGE_SIZE - (d & (PAGE_SIZE - 1))));
        memcpy(phys_to_virt(pa), s, chunk);
        d += chunk; s += chunk; n -= chunk;
    }
    return 0;
}

int copy_from_user(void *dst, const void *src, size_t n)
{
    if (!current || !current->mm) return -EFAULT;
    struct mm *mm = current->mm;
    u8 *d = dst;
    u64 s = (u64)src;
    while (n > 0) {
        if (s >= USER_TOP) return -EFAULT;
        if (mm_ensure_page(mm, s, 0) < 0) return -EFAULT;
        u64 pa = mm_translate(mm, s, NULL);
        if (!pa) return -EFAULT;
        size_t chunk = MIN(n, (size_t)(PAGE_SIZE - (s & (PAGE_SIZE - 1))));
        memcpy(d, phys_to_virt(pa), chunk);
        s += chunk; d += chunk; n -= chunk;
    }
    return 0;
}

int copy_str_from_user(char *dst, const char *src, size_t max)
{
    if (!max) return -EINVAL;
    for (size_t i = 0; i < max; i++) {
        char c;
        if (copy_from_user(&c, src + i, 1) < 0) return -EFAULT;
        dst[i] = c;
        if (c == 0) return (int)i;
    }
    dst[max - 1] = 0;
    return -ENAMETOOLONG;
}
