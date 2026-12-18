#include "mm.h"
#include "string.h"
#include "printk.h"

/* Simple slab allocator for objects up to 2048 bytes, backed by single pages.
 * Larger allocations are served from contiguous pages. */

#define SLAB_MAGIC  0x51AB51ABU
#define LARGE_MAGIC 0x4C415247U
#define SLAB_HDR    64

static const size_t class_size[] = { 16, 32, 64, 128, 256, 512, 1024, 2048 };
#define NCLASSES ARRAY_SIZE(class_size)

struct slab {
    u32 magic;
    u32 cls;
    u32 inuse;
    u32 total;
    struct slab *next;
    struct slab *prev;
    void *freelist;
    u32 pad[8];
};

struct large_hdr {
    u32 magic;
    u32 npages;
    u64 size;
    u64 pad;
};

static struct slab *class_list[NCLASSES];

void kheap_init(void)
{
    memset(class_list, 0, sizeof(class_list));
}

static int size_to_class(size_t size)
{
    for (int i = 0; i < (int)NCLASSES; i++)
        if (size <= class_size[i]) return i;
    return -1;
}

void *kmalloc(size_t size)
{
    if (size == 0) size = 1;
    int ci = size_to_class(size);
    if (ci < 0) {
        size_t total = size + sizeof(struct large_hdr);
        int npages = (int)((total + PAGE_SIZE - 1) / PAGE_SIZE);
        u64 pa = pmm_alloc_pages(npages);
        if (!pa) return NULL;
        struct large_hdr *h = phys_to_virt(pa);
        h->magic = LARGE_MAGIC;
        h->npages = (u32)npages;
        h->size = size;
        return (char *)h + sizeof(struct large_hdr);
    }
    struct slab *s = class_list[ci];
    while (s && !s->freelist) s = s->next;
    if (!s) {
        u64 pa = pmm_alloc_page();
        if (!pa) return NULL;
        s = phys_to_virt(pa);
        s->magic = SLAB_MAGIC;
        s->cls = (u32)ci;
        s->inuse = 0;
        s->total = (u32)((PAGE_SIZE - SLAB_HDR) / class_size[ci]);
        s->freelist = NULL;
        s->next = class_list[ci];
        s->prev = NULL;
        if (class_list[ci]) class_list[ci]->prev = s;
        class_list[ci] = s;
        /* Build freelist */
        char *base = (char *)s + SLAB_HDR;
        for (u32 i = 0; i < s->total; i++) {
            void *obj = base + (size_t)i * class_size[ci];
            *(void **)obj = s->freelist;
            s->freelist = obj;
        }
    }
    void *obj = s->freelist;
    s->freelist = *(void **)obj;
    s->inuse++;
    return obj;
}

void *kzalloc(size_t size)
{
    void *p = kmalloc(size);
    if (p) memset(p, 0, size);
    return p;
}

size_t ksize(const void *ptr)
{
    if (!ptr) return 0;
    /* All heap pointers (slab objects and large allocations) live in the physmap. */
    u64 kva = (u64)ptr & ~(u64)(PAGE_SIZE - 1);
    struct slab *s = (struct slab *)kva;
    if (s->magic == SLAB_MAGIC) return class_size[s->cls];
    if (s->magic == LARGE_MAGIC) return ((struct large_hdr *)kva)->size;
    return 0;
}

void kfree(void *ptr)
{
    if (!ptr) return;
    u64 kva = (u64)ptr & ~(u64)(PAGE_SIZE - 1);
    u32 magic = *(u32 *)kva;
    if (magic == SLAB_MAGIC) {
        struct slab *s = (struct slab *)kva;
        *(void **)ptr = s->freelist;
        s->freelist = ptr;
        s->inuse--;
        if (s->inuse == 0) {
            if (s->prev) s->prev->next = s->next; else class_list[s->cls] = s->next;
            if (s->next) s->next->prev = s->prev;
            pmm_free_page(kva - PHYS_MAP_BASE);
        }
    } else if (magic == LARGE_MAGIC) {
        struct large_hdr *h = (struct large_hdr *)kva;
        pmm_free_pages(kva - PHYS_MAP_BASE, (int)h->npages);
    } else {
        kprintf("kfree: bad pointer %p\n", ptr);
    }
}

void *krealloc(void *ptr, size_t size)
{
    if (!ptr) return kmalloc(size);
    if (size == 0) { kfree(ptr); return NULL; }
    size_t old = ksize(ptr);
    if (old >= size) return ptr;
    void *np = kmalloc(size);
    if (!np) return NULL;
    memcpy(np, ptr, old);
    kfree(ptr);
    return np;
}
