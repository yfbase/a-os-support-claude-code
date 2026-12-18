#!/usr/bin/env python3
"""Wrap a low-address ELF64 kernel into an ELF32 container QEMU's -kernel accepts."""
import struct, sys

def main(src, dst):
    data = open(src, 'rb').read()
    if data[:4] != b'\x7fELF' or data[4] != 2:
        sys.exit('expected ELF64 input')
    e_entry, e_phoff = struct.unpack_from('<QQ', data, 24)
    e_phentsize, e_phnum = struct.unpack_from('<HH', data, 54)
    loads = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        p_type, p_flags, p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_align = \
            struct.unpack_from('<IIQQQQQQ', data, off)
        if p_type == 1 and p_memsz:
            loads.append((p_offset, p_vaddr, p_paddr, p_filesz, p_memsz, p_flags, p_align))
    ehsize, phentsize = 52, 32
    phoff = ehsize
    out = bytearray(b'\0' * (ehsize + phentsize * len(loads)))
    for i, (_, vaddr, paddr, filesz, memsz, flags, align) in enumerate(loads):
        off = len(out)
        out += data[loads[i][0]:loads[i][0] + filesz]
        while len(out) % 4096:
            out.append(0)
        # QEMU's Multiboot loader places segments at physical addresses; emit
        # the physical load address as both vaddr and paddr in the ELF32 wrapper.
        struct.pack_into('<IIIIIIII', out, phoff + i * phentsize,
                         1, off, paddr, paddr, filesz, memsz, flags, align or 4096)
    ident = b'\x7fELF' + bytes([1, 1, 1, 0]) + b'\0' * 8
    struct.pack_into('<16sHHIIIIIHHHHHH', out, 0, ident, 2, 3, 1, e_entry,
                     phoff, 0, 0, ehsize, phentsize, len(loads), 0, 0, 0)
    open(dst, 'wb').write(out)

if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2])
