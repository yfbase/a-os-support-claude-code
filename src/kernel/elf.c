#include "elf.h"
#include "fs.h"
#include "sched.h"
#include "string.h"
#include "errno.h"
#include "x86.h"
#include "printk.h"

#define EI_NIDENT 16
#define ET_EXEC 2
#define ET_DYN  3
#define EM_X86_64 62
#define PT_LOAD 1
#define PT_INTERP 3
#define PT_PHDR 6
#define PF_X 1
#define PF_W 2
#define PF_R 4
#define MAX_PHDRS 128

struct elf64_ehdr {
    u8 e_ident[EI_NIDENT];
    u16 e_type;
    u16 e_machine;
    u32 e_version;
    u64 e_entry;
    u64 e_phoff;
    u64 e_shoff;
    u32 e_flags;
    u16 e_ehsize;
    u16 e_phentsize;
    u16 e_phnum;
    u16 e_shentsize;
    u16 e_shnum;
    u16 e_shstrndx;
} PACKED;

struct elf64_phdr {
    u32 p_type;
    u32 p_flags;
    u64 p_offset;
    u64 p_vaddr;
    u64 p_paddr;
    u64 p_filesz;
    u64 p_memsz;
    u64 p_align;
} PACKED;

static struct elf64_phdr phdr_buf[MAX_PHDRS];

static int inode_read_all(struct inode *inode, u64 off, void *buf, size_t len)
{
    if (off + len > inode->size) return -ENOEXEC;
    ssize_t r = inode->ops->read(inode, off, buf, len);
    return r == (ssize_t)len ? 0 : -EIO;
}

/* Map [va_page, va_page+4096) and return a kernel pointer to its page data. */
static u8 *elf_ensure_page(struct mm *mm, u64 va_page, u32 prot)
{
    u64 flags = 0;
    u64 pa = pt_lookup(mm->pml4_phys, va_page, &flags);
    if (!pa) {
        u64 frame = pmm_alloc_page();
        if (!frame) return NULL;
        u64 pflags = PTE_P | PTE_U;
        if (prot & PROT_WRITE) pflags |= PTE_W;
        if (!(prot & PROT_EXEC)) pflags |= PTE_NX;
        if (pt_map_page(mm->pml4_phys, va_page, frame, pflags) < 0) {
            pmm_free_page(frame);
            return NULL;
        }
        pa = frame;
    } else if (flags & PTE_PS) {
        return NULL;
    }
    return phys_to_virt(pa & PTE_ADDR_MASK);
}

static void vma_destroy_node(struct vma *v)
{
    if (v->inode) inode_deref(v->inode);
    kfree(v);
}

/* Replace [start, end) in the VMA list with a new ELF (anonymous) VMA.
 * Existing resident pages are kept, only their protection is updated. */
static int elf_vma_replace(struct mm *mm, u64 start, u64 end, u32 prot)
{
    start = ALIGN_DOWN(start, PAGE_SIZE);
    end = ALIGN_UP(end, PAGE_SIZE);
    struct vma **pp = &mm->vmas;
    while (*pp) {
        struct vma *v = *pp;
        if (v->end <= start) { pp = &v->next; continue; }
        if (v->start >= end) break;
        if (v->start < start) {
            if (v->end > end) {
                struct vma *nv = kzalloc(sizeof(*nv));
                if (!nv) return -ENOMEM;
                *nv = *v;
                nv->start = end;
                nv->pgoff += (end - v->start) / PAGE_SIZE;
                if (nv->inode) inode_ref(nv->inode);
                nv->next = v->next;
                v->end = start;
                v->next = nv;
                break;
            }
            v->end = start;
            pp = &v->next;
            continue;
        }
        if (v->end > end) {
            if (!v->is_anon) v->pgoff += (end - v->start) / PAGE_SIZE;
            v->start = end;
            break;
        }
        *pp = v->next;
        vma_destroy_node(v);
    }
    struct vma *nv = kzalloc(sizeof(*nv));
    if (!nv) return -ENOMEM;
    nv->start = start;
    nv->end = end;
    nv->prot = prot;
    nv->is_anon = 1;
    nv->inode = NULL;
    pp = &mm->vmas;
    while (*pp && (*pp)->start < start) pp = &(*pp)->next;
    nv->next = *pp;
    *pp = nv;
    pt_protect_range(mm->pml4_phys, start, end, prot);
    return 0;
}

/* Load an ELF image into @mm. If @fixed_bias is non-NULL the image must be
 * mapped with that bias (used for ET_DYN interpreter). Returns main details. */
static int map_elf(struct mm *mm, struct inode *inode, struct elf64_ehdr *eh_out,
                   struct elf_info *info, int choose_bias, char *interp_path, size_t interp_cap)
{
    struct elf64_ehdr eh;
    int err = inode_read_all(inode, 0, &eh, sizeof(eh));
    if (err < 0) return err;
    if (memcmp(eh.e_ident, "\x7f" "ELF", 4) != 0) return -ENOEXEC;
    if (eh.e_ident[4] != 2 || eh.e_ident[5] != 1) return -ENOEXEC;
    if (eh.e_type != ET_EXEC && eh.e_type != ET_DYN) return -ENOEXEC;
    if (eh.e_machine != EM_X86_64) return -ENOEXEC;
    if (eh.e_phentsize < sizeof(struct elf64_phdr) || eh.e_phnum == 0 || eh.e_phnum > MAX_PHDRS)
        return -ENOEXEC;
    if (eh.e_phoff + (u64)eh.e_phnum * eh.e_phentsize > inode->size) return -ENOEXEC;
    if (inode_read_all(inode, eh.e_phoff, phdr_buf, (size_t)eh.e_phnum * eh.e_phentsize) < 0)
        return -ENOEXEC;
    if (eh_out) *eh_out = eh;

    u64 min_start = ~0UL, max_end = 0;
    char interp_found[256];
    interp_found[0] = 0;
    int first_load_idx = -1;
    for (u16 i = 0; i < eh.e_phnum; i++) {
        struct elf64_phdr *ph = &phdr_buf[i];
        if (ph->p_type == PT_INTERP && interp_cap) {
            u64 n = MIN((u64)interp_cap - 1, ph->p_filesz);
            if (n > 0 && ph->p_offset + n <= inode->size) {
                if (inode_read_all(inode, ph->p_offset, interp_found, (size_t)n) == 0) {
                    interp_found[n] = 0;
                }
            }
        }
        if (ph->p_type != PT_LOAD || ph->p_memsz == 0) continue;
        if (ph->p_filesz > ph->p_memsz) return -ENOEXEC;
        if (first_load_idx < 0) first_load_idx = i;
        u64 s = ALIGN_DOWN(ph->p_vaddr, PAGE_SIZE);
        u64 e = ALIGN_UP(ph->p_vaddr + ph->p_memsz, PAGE_SIZE);
        if (e <= s || e < ph->p_vaddr) return -ENOEXEC;
        if (s < min_start) min_start = s;
        if (e > max_end) max_end = e;
    }
    if (max_end == 0 || min_start == ~0UL) return -ENOEXEC;

    u64 bias = 0;
    if (eh.e_type == ET_DYN) {
        if (choose_bias) {
            u64 span = max_end - min_start;
            u64 where = mm_find_free_area(mm, span);
            if (!where) return -ENOMEM;
            bias = where - min_start;
        } else {
            bias = 0x40000000UL;
            if (bias + min_start < 0x200000) return -ENOEXEC;
        }
    } else {
        if (min_start < 0x200000) return -ENOEXEC;
    }

    u64 phdr_vaddr = 0;
    int have_phdr = 0;
    for (u16 i = 0; i < eh.e_phnum; i++) {
        struct elf64_phdr *ph = &phdr_buf[i];
        if (ph->p_type == PT_PHDR) {
            phdr_vaddr = bias + ph->p_vaddr;
            have_phdr = 1;
            break;
        }
    }
    if (!have_phdr && first_load_idx >= 0) {
        struct elf64_phdr *ph = &phdr_buf[first_load_idx];
        if (ph->p_offset <= eh.e_phoff &&
            eh.e_phoff + (u64)eh.e_phnum * eh.e_phentsize <= ph->p_offset + ph->p_filesz) {
            phdr_vaddr = bias + ph->p_vaddr + (eh.e_phoff - ph->p_offset);
            have_phdr = 1;
        }
    }

    for (u16 i = 0; i < eh.e_phnum; i++) {
        struct elf64_phdr *ph = &phdr_buf[i];
        if (ph->p_type != PT_LOAD || ph->p_memsz == 0) continue;
        u64 vaddr = bias + ph->p_vaddr;
        if (vaddr < ph->p_vaddr) return -ENOEXEC;
        u64 seg_start = ALIGN_DOWN(vaddr, PAGE_SIZE);
        u64 seg_end = ALIGN_UP(vaddr + ph->p_memsz, PAGE_SIZE);
        if (seg_end <= seg_start || seg_end > USER_TOP) return -ENOEXEC;
        if (seg_start < 0x200000) return -ENOEXEC;

        u32 prot = 0;
        if (ph->p_flags & PF_R) prot |= PROT_READ;
        if (ph->p_flags & PF_W) prot |= PROT_WRITE;
        if (ph->p_flags & PF_X) prot |= PROT_EXEC;

        u64 file_end = vaddr + ph->p_filesz;
        for (u64 page = seg_start; page < seg_end; page += PAGE_SIZE) {
            u8 *kp = elf_ensure_page(mm, page, prot);
            if (!kp) return -ENOMEM;
            u64 cs = MAX(page, vaddr);
            u64 ce = MIN(page + PAGE_SIZE, file_end);
            if (ce > cs) {
                u64 foff = ph->p_offset + (cs - vaddr);
                size_t len = (size_t)(ce - cs);
                ssize_t r = inode->ops->read(inode, foff, kp + (cs - page), len);
                if (r != (ssize_t)len) return -EIO;
            }
            u64 zs = MAX(page, file_end);
            u64 ze = MIN(page + PAGE_SIZE, vaddr + ph->p_memsz);
            if (ze > zs) memset(kp + (zs - page), 0, (size_t)(ze - zs));
        }
        if (elf_vma_replace(mm, seg_start, seg_end, prot) < 0) return -ENOMEM;
    }

    info->entry = bias + eh.e_entry;
    info->phdr = phdr_vaddr;
    info->phent = eh.e_phentsize;
    info->phnum = eh.e_phnum;
    info->load_bias = bias;
    info->start = info->entry;
    info->brk_start = ALIGN_UP(max_end + bias, PAGE_SIZE);
    if (interp_path && interp_cap) {
        strncpy(interp_path, interp_found, interp_cap - 1);
        interp_path[interp_cap - 1] = 0;
    }
    return 0;
}

int elf_load(struct mm *mm, struct inode *inode, struct elf_info *info)
{
    struct elf64_ehdr eh;
    char interp_path[256];
    memset(info, 0, sizeof(*info));
    memset(interp_path, 0, sizeof(interp_path));
    int r = map_elf(mm, inode, &eh, info, 1, interp_path, sizeof(interp_path));
    if (r < 0) return r;
    mm->brk_start = info->brk_start;
    mm->brk_end = info->brk_start;

    if (interp_path[0]) {
        int err = 0;
        struct inode *ii = vfs_lookup(vfs_root_inode(), interp_path, 1, &err);
        if (!ii) {
            kprintf("[elf] cannot find interpreter '%s' (%d)\n", interp_path, err);
            return err ? err : -ENOENT;
        }
        struct elf_info iinfo;
        memset(&iinfo, 0, sizeof(iinfo));
        r = map_elf(mm, ii, NULL, &iinfo, 0, NULL, 0);
        inode_deref(ii);
        if (r < 0) {
            kprintf("[elf] failed to load interpreter '%s': %d\n", interp_path, r);
            return r;
        }
        info->interp_base = iinfo.load_bias;
        info->start = iinfo.entry;
    }
    return 0;
}
