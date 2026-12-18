#ifndef TINYOS_ELF_H
#define TINYOS_ELF_H

#include "types.h"
#include "mm.h"

struct elf_info {
    u64 entry;        /* main executable entry point */
    u64 phdr;         /* main executable program headers (runtime address) */
    u64 phent;
    u64 phnum;
    u64 brk_start;
    u64 load_bias;
    u64 interp_base;  /* PT_INTERP load bias (AT_BASE), 0 if static */
    u64 start;        /* initial RIP: interpreter entry or main entry */
};

int elf_load(struct mm *mm, struct inode *inode, struct elf_info *info);

#endif
