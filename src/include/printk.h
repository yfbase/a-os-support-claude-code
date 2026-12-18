#ifndef TINYOS_PRINTK_H
#define TINYOS_PRINTK_H

#include "types.h"

void kprintf(const char *fmt, ...);
void kvprintf(const char *fmt, va_list ap);
void panic(const char *fmt, ...) NORETURN;
void klog_write(const char *s, size_t n);
int klog_read(char *buf, size_t len, int clear);
size_t klog_size(void);
void serial_early_init(void);

#endif
