#include "string.h"

void *memset(void *dst, int c, size_t n)
{
    u8 *d = dst;
    while (n--) *d++ = (u8)c;
    return dst;
}

void *memcpy(void *dst, const void *src, size_t n)
{
    u8 *d = dst;
    const u8 *s = src;
    while (n--) *d++ = *s++;
    return dst;
}

void *memmove(void *dst, const void *src, size_t n)
{
    u8 *d = dst;
    const u8 *s = src;
    if (d < s) {
        while (n--) *d++ = *s++;
    } else if (d > s) {
        d += n; s += n;
        while (n--) *--d = *--s;
    }
    return dst;
}

int memcmp(const void *a, const void *b, size_t n)
{
    const u8 *x = a, *y = b;
    while (n--) {
        if (*x != *y) return (int)*x - (int)*y;
        x++; y++;
    }
    return 0;
}

size_t strlen(const char *s)
{
    size_t n = 0;
    while (s[n]) n++;
    return n;
}

size_t strnlen(const char *s, size_t n)
{
    size_t i = 0;
    while (i < n && s[i]) i++;
    return i;
}

int strcmp(const char *a, const char *b)
{
    while (*a && *a == *b) { a++; b++; }
    return (unsigned char)*a - (unsigned char)*b;
}

int strncmp(const char *a, const char *b, size_t n)
{
    while (n && *a && *a == *b) { a++; b++; n--; }
    if (!n) return 0;
    return (unsigned char)*a - (unsigned char)*b;
}

char *strcpy(char *dst, const char *src)
{
    char *d = dst;
    while ((*d++ = *src++)) {}
    return dst;
}

char *strcat(char *dst, const char *src)
{
    char *d = dst + strlen(dst);
    while ((*d++ = *src++)) {}
    return dst;
}

char *strncpy(char *dst, const char *src, size_t n)
{
    size_t i = 0;
    for (; i < n && src[i]; i++) dst[i] = src[i];
    for (; i < n; i++) dst[i] = 0;
    return dst;
}

char *strchr(const char *s, int c)
{
    for (; *s; s++) if (*s == (char)c) return (char *)s;
    return c == 0 ? (char *)s : NULL;
}

char *strrchr(const char *s, int c)
{
    const char *last = NULL;
    for (; *s; s++) if (*s == (char)c) last = s;
    if (c == 0) return (char *)s;
    return (char *)last;
}

char *strstr(const char *hay, const char *needle)
{
    size_t nl = strlen(needle);
    if (!nl) return (char *)hay;
    for (; *hay; hay++)
        if (!strncmp(hay, needle, nl)) return (char *)hay;
    return NULL;
}

/* Formatting helpers */
struct fmt_out {
    char *buf;
    size_t size;
    size_t pos;
};

static void fo_putc(struct fmt_out *o, char c)
{
    if (o->pos + 1 < o->size) o->buf[o->pos] = c;
    o->pos++;
}

static void fo_puts(struct fmt_out *o, const char *s, int len)
{
    int i;
    if (len < 0) len = (int)strlen(s);
    for (i = 0; i < len; i++) fo_putc(o, s[i]);
}

static void fo_pad(struct fmt_out *o, char c, int n)
{
    while (n-- > 0) fo_putc(o, c);
}

static void fmt_uint(struct fmt_out *o, u64 v, unsigned base, int upper, int width,
                     int zero, int left, int neg, int plus, int space, int prefix)
{
    const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
    char tmp[32];
    int len = 0, total;
    if (v == 0) tmp[len++] = '0';
    while (v) { tmp[len++] = digits[v % base]; v /= base; }
    total = len + (neg || plus || space ? 1 : 0) + prefix;
    if (!left && !zero) fo_pad(o, ' ', width - total);
    if (neg) fo_putc(o, '-');
    else if (plus) fo_putc(o, '+');
    else if (space) fo_putc(o, ' ');
    if (prefix) { fo_putc(o, '0'); fo_putc(o, upper ? 'X' : 'x'); }
    if (!left && zero) fo_pad(o, '0', width - total);
    while (len--) fo_putc(o, tmp[len]);
    if (left) fo_pad(o, ' ', width - total);
}

int kvsnprintf(char *buf, size_t size, const char *fmt, va_list ap)
{
    struct fmt_out o = { buf, size, 0 };
    int left = 0;

    for (; *fmt; fmt++) {
        if (*fmt != '%') { fo_putc(&o, *fmt); continue; }
        fmt++;
        int zero = 0, plus = 0, space = 0, leftj = 0, alt = 0, width = 0, lng = 0;
        for (;; fmt++) {
            if (*fmt == '0') zero = 1;
            else if (*fmt == '-') leftj = 1;
            else if (*fmt == '+') plus = 1;
            else if (*fmt == ' ') space = 1;
            else if (*fmt == '#') alt = 1;
            else break;
        }
        if (*fmt == '*') { width = va_arg(ap, int); fmt++; }
        else while (*fmt >= '0' && *fmt <= '9') { width = width * 10 + (*fmt - '0'); fmt++; }
        if (*fmt == 'l') { lng = 1; fmt++; if (*fmt == 'l') { lng = 2; fmt++; } }
        else if (*fmt == 'z') { lng = 1; fmt++; }
        else if (*fmt == 'h') { fmt++; if (*fmt == 'h') fmt++; }
        if (leftj) zero = 0;
        switch (*fmt) {
        case '%': fo_putc(&o, '%'); break;
        case 'c': {
            char c = (char)va_arg(ap, int);
            if (!leftj) fo_pad(&o, ' ', width - 1);
            fo_putc(&o, c);
            if (leftj) fo_pad(&o, ' ', width - 1);
            break;
        }
        case 's': {
            const char *s = va_arg(ap, const char *);
            if (!s) s = "(null)";
            int len = (int)strlen(s);
            if (width && len > width && 0) len = width;
            if (!leftj && width > len) fo_pad(&o, ' ', width - len);
            fo_puts(&o, s, len);
            if (leftj && width > len) fo_pad(&o, ' ', width - len);
            break;
        }
        case 'd': case 'i': {
            s64 sv;
            if (lng == 2) sv = va_arg(ap, long long);
            else if (lng == 1) sv = va_arg(ap, long);
            else sv = va_arg(ap, int);
            int neg = sv < 0;
            u64 uv = neg ? (u64)(-(sv + 1)) + 1 : (u64)sv;
            fmt_uint(&o, uv, 10, 0, width, zero, leftj, neg, plus, space, 0);
            break;
        }
        case 'u': case 'x': case 'X': case 'o': case 'p': {
            u64 uv;
            unsigned base = 10;
            int upper = 0, prefix = 0;
            if (*fmt == 'p') {
                uv = (u64)va_arg(ap, void *);
                fmt_uint(&o, uv, 16, 0, width, zero, leftj, 0, 0, 0, 1);
                break;
            }
            if (lng == 2) uv = va_arg(ap, unsigned long long);
            else if (lng == 1) uv = va_arg(ap, unsigned long);
            else uv = va_arg(ap, unsigned int);
            if (*fmt == 'x') { base = 16; upper = 0; if (alt && uv) prefix = 1; }
            else if (*fmt == 'X') { base = 16; upper = 1; if (alt && uv) prefix = 1; }
            else if (*fmt == 'o') { base = 8; if (alt) prefix = 0; }
            fmt_uint(&o, uv, base, upper, width, zero, leftj, 0, 0, 0, prefix);
            break;
        }
        default:
            fo_putc(&o, '%');
            fo_putc(&o, *fmt ? *fmt : '?');
            break;
        }
        (void)left;
    }
    if (size) buf[o.pos < size ? o.pos : size - 1] = 0;
    return (int)o.pos;
}

int ksnprintf(char *buf, size_t size, const char *fmt, ...)
{
    va_list ap;
    int r;
    va_start(ap, fmt);
    r = kvsnprintf(buf, size, fmt, ap);
    va_end(ap);
    return r;
}

char *kstrndup(const char *s, size_t n)
{
    extern void *kmalloc(size_t);
    size_t len = strnlen(s, n);
    char *p = kmalloc(len + 1);
    if (!p) return NULL;
    memcpy(p, s, len);
    p[len] = 0;
    return p;
}

char *kstrdup(const char *s)
{
    return kstrndup(s, 1u << 30);
}
