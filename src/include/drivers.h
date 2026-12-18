#ifndef TINYOS_DRIVERS_H
#define TINYOS_DRIVERS_H

#include "types.h"

/* serial (COM1 / ttyS0) */
void serial_early_init(void);
void serial_init(void);
void serial_enable_irq(void);
void serial_putc(char c);
void serial_write(const char *s, size_t n);
void serial_irq(void);

/* 8259 PIC */
void pic_init(void);
void pic_unmask(int irq);
void pic_mask(int irq);
void pic_eoi(int irq);

/* 8253/8254 PIT */
void pit_init(int hz);

/* CMOS RTC */
u64 rtc_read_epoch(void);

#endif
