#ifndef TINYOS_SYSCALL_H
#define TINYOS_SYSCALL_H

#include "cpu.h"

long syscall_dispatch(struct trapframe *tf);

#endif
