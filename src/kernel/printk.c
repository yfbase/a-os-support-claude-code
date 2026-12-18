#include "printk.h"
#include "string.h"
#include "x86.h"
#include "drivers.h"

#define KLOG_SIZE 16384
static char klog_buf[KLOG_SIZE];
static size_t klog_head;   /* next write position */
static size_t klog_len;

void klog_write(const char *s, size_t n)
{
    size_t i;
    for (i = 0; i < n; i++) {
        klog_buf[klog_head] = s[i];
        klog_head = (klog_head + 1) % KLOG_SIZE;
        if (klog_len < KLOG_SIZE) klog_len++;
    }
}

size_t klog_size(void) { return klog_len; }

int klog_read(char *buf, size_t len, int clear)
{
    size_t n = MIN(len, klog_len);
    size_t start = (klog_head + KLOG_SIZE - klog_len) % KLOG_SIZE;
    size_t i;
    for (i = 0; i < n; i++) buf[i] = klog_buf[(start + i) % KLOG_SIZE];
    if (clear) klog_len = 0;
    return (int)n;
}

static void kputs(const char *s, size_t n)
{
    size_t i;
    for (i = 0; i < n; i++) {
        char c = s[i];
        if (c == '\n') serial_putc('\r');
        serial_putc(c);
    }
    klog_write(s, n);
}

void kprintf(const char *fmt, ...)
{
    char buf[1024];
    va_list ap;
    int n;
    va_start(ap, fmt);
    n = kvsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (n > (int)sizeof(buf) - 1) n = (int)sizeof(buf) - 1;
    if (n > 0) kputs(buf, (size_t)n);
}

void kvprintf(const char *fmt, va_list ap)
{
    char buf[1024];
    int n = kvsnprintf(buf, sizeof(buf), fmt, ap);
    if (n > (int)sizeof(buf) - 1) n = (int)sizeof(buf) - 1;
    if (n > 0) kputs(buf, (size_t)n);
}

void panic(const char *fmt, ...)
{
    char buf[768];
    va_list ap;
    cli();
    va_start(ap, fmt);
    int n = kvsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    static const char ph[] = "\n========== KERNEL PANIC ==========\n"; kputs(ph, strlen(ph));
    if (n > 0) kputs(buf, (size_t)MIN(n, (int)sizeof(buf) - 1));
    kputs("\n", 1);
    static const char sh[] = "System halted.\n"; kputs(sh, strlen(sh));
    for (;;) { cli(); hlt(); }
}
