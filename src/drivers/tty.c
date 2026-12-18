#include "tty.h"
#include "string.h"
#include "drivers.h"
#include "sched.h"
#include "signal.h"
#include "mm.h"
#include "errno.h"
#include "fcntl.h"

struct tty console_tty;
static int dummy;

static void ring_push(struct tty *t, u8 c)
{
    if (t->in_count >= TTY_BUF) return;
    t->inbuf[t->in_tail] = c;
    t->in_tail = (t->in_tail + 1) % TTY_BUF;
    t->in_count++;
}

static u8 ring_pop(struct tty *t)
{
    u8 c = t->inbuf[t->in_head];
    t->in_head = (t->in_head + 1) % TTY_BUF;
    t->in_count--;
    return c;
}

static void rec_push(struct tty *t, u16 len, u8 eof)
{
    if (t->rec_count >= TTY_NRECS) return;
    t->recs[t->rec_tail].len = len;
    t->recs[t->rec_tail].eof = eof;
    t->rec_tail = (t->rec_tail + 1) % TTY_NRECS;
    t->rec_count++;
}

static void rec_pop(struct tty *t)
{
    if (!t->rec_count) return;
    t->rec_head = (t->rec_head + 1) % TTY_NRECS;
    t->rec_count--;
}

void tty_flush_input(struct tty *t)
{
    t->in_head = t->in_tail = t->in_count = 0;
    t->rec_head = t->rec_tail = t->rec_count = 0;
    t->line_len = 0;
}

void tty_init(void)
{
    struct tty *t = &console_tty;
    memset(t, 0, sizeof(*t));
    t->termios.c_iflag = ICRNL | IXON;
    t->termios.c_oflag = OPOST | ONLCR;
    t->termios.c_cflag = B38400 | CS8 | CREAD | HUPCL | CLOCAL;
    t->termios.c_lflag = ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | IEXTEN;
    t->termios.c_cc[VINTR] = 3;
    t->termios.c_cc[VQUIT] = 28;
    t->termios.c_cc[VERASE] = 127;
    t->termios.c_cc[VKILL] = 21;
    t->termios.c_cc[VEOF] = 4;
    t->termios.c_cc[VTIME] = 0;
    t->termios.c_cc[VMIN] = 1;
    t->termios.c_cc[VSTART] = 17;
    t->termios.c_cc[VSTOP] = 19;
    t->termios.c_cc[VSUSP] = 26;
    t->termios.c_cc[VEOL] = 0;
    t->termios.c_cc[VREPRINT] = 18;
    t->termios.c_cc[VWERASE] = 23;
    t->termios.c_cc[VLNEXT] = 22;
    t->winsz.ws_row = 24;
    t->winsz.ws_col = 80;
    t->pgrp = 0;
    t->session = 0;
    (void)dummy;
}

static void tty_emit(struct tty *t, u8 c)
{
    if ((t->termios.c_oflag & OPOST) && c == '\n' && (t->termios.c_oflag & ONLCR))
        serial_putc('\r');
    serial_putc((char)c);
}

static void tty_echo_char(struct tty *t, u8 c)
{
    if (!(t->termios.c_lflag & ECHO)) return;
    if ((t->termios.c_lflag & ECHOCTL) && c < 0x20 && c != '\n' && c != '\t' && c != '\r') {
        serial_putc('^');
        serial_putc((char)(c + 0x40));
        return;
    }
    tty_emit(t, c);
}

static void erase_echo(struct tty *t, int n)
{
    while (n-- > 0) {
        if (t->termios.c_lflag & ECHO) {
            if (t->termios.c_lflag & ECHOE) {
                serial_putc('\b'); serial_putc(' '); serial_putc('\b');
            }
        }
    }
}

static void canon_deliver(struct tty *t, int add_nl)
{
    u32 len = t->line_len;
    if (add_nl && len < TTY_LINE) t->linebuf[len++] = '\n';
    /* Only deliver as many bytes as there is room in the ring. */
    u32 room = TTY_BUF - t->in_count;
    if (len > room) len = room;
    for (u32 i = 0; i < len; i++) ring_push(t, t->linebuf[i]);
    if (len > 0) rec_push(t, (u16)len, 0);
    t->line_len = 0;
    wakeup(&t->read_chan);
}

void tty_console_input(char ch)
{
    struct tty *t = &console_tty;
    u8 c = (u8)ch;
    tcflag_t iflag = t->termios.c_iflag;
    tcflag_t lflag = t->termios.c_lflag;

    if ((iflag & IGNCR) && c == '\r') return;
    if ((iflag & ICRNL) && c == '\r') c = '\n';
    else if ((iflag & INLCR) && c == '\n') c = '\r';
    if ((iflag & ISTRIP) && c == 0x7F) c = 0x1F; /* not important */

    if (lflag & ISIG) {
        u8 cc = t->termios.c_cc[VINTR];
        int sig = 0;
        if (cc && c == cc) sig = SIGINT;
        else if ((cc = t->termios.c_cc[VQUIT]) && c == cc) sig = SIGQUIT;
        else if ((cc = t->termios.c_cc[VSUSP]) && c == cc) sig = SIGTSTP;
        if (sig) {
            if (lflag & ECHO) {
                if (lflag & ECHOCTL) { serial_putc('^'); serial_putc((char)(cc + 0x40)); }
                if (lflag & ICANON) tty_emit(t, '\n');
            }
            if (!(lflag & NOFLSH)) tty_flush_input(t);
            if (t->pgrp > 0) send_signal_pgrp(t->pgrp, sig);
            return;
        }
    }

    if (lflag & ICANON) {
        u8 verase = t->termios.c_cc[VERASE];
        u8 vkill = t->termios.c_cc[VKILL];
        u8 veof = t->termios.c_cc[VEOF];
        u8 vwerase = t->termios.c_cc[VWERASE];
        if (verase && c == verase) {
            if (t->line_len > 0) {
                t->line_len--;
                if (lflag & ECHO) {
                    if (lflag & ECHOE) {
                        serial_putc('\b'); serial_putc(' '); serial_putc('\b');
                    } else {
                        tty_echo_char(t, verase);
                    }
                }
            }
            return;
        }
        if (vkill && c == vkill) {
            erase_echo(t, (int)t->line_len);
            t->line_len = 0;
            return;
        }
        if ((lflag & IEXTEN) && vwerase && c == vwerase) {
            u32 old = t->line_len;
            while (t->line_len > 0 && t->linebuf[t->line_len - 1] == ' ') t->line_len--;
            while (t->line_len > 0 && t->linebuf[t->line_len - 1] != ' ') t->line_len--;
            erase_echo(t, (int)(old - t->line_len));
            return;
        }
        if (veof && c == veof) {
            if (t->line_len > 0) canon_deliver(t, 0);
            rec_push(t, 0, 1);
            wakeup(&t->read_chan);
            return;
        }
        if (c == '\n') {
            if (lflag & ECHO) tty_emit(t, '\n');
            canon_deliver(t, 1);
            return;
        }
        if (t->line_len >= TTY_LINE) {
            /* Flush an overlong line as a partial record. */
            canon_deliver(t, 0);
        }
        t->linebuf[t->line_len++] = c;
        if (lflag & ECHO) tty_echo_char(t, c);
        return;
    }

    /* Non-canonical mode: deliver bytes immediately. */
    ring_push(t, c);
    if (lflag & ECHO) tty_echo_char(t, c);
    wakeup(&t->read_chan);
}

ssize_t tty_read(struct tty *t, void *buf, size_t count, int nonblock)
{
    u8 *out = buf;
    if (count == 0) return 0;
    u64 deadline = 0;

    for (;;) {
        tcflag_t lflag = t->termios.c_lflag;
        if (lflag & ICANON) {
            if (t->rec_count > 0) {
                struct tty_rec *r = &t->recs[t->rec_head];
                if (r->len == 0) {
                    rec_pop(t);
                    if (r->eof) return 0;
                    continue;
                }
                size_t n = MIN(count, (size_t)r->len);
                for (size_t i = 0; i < n; i++) out[i] = ring_pop(t);
                r->len = (u16)(r->len - n);
                if (r->len == 0) rec_pop(t);
                return (ssize_t)n;
            }
            /* Bytes may have been queued in raw mode before switching to canonical. */
            if (t->in_count > 0) {
                rec_push(t, (u16)t->in_count, 0);
                continue;
            }
        } else {
            if (t->in_count > 0) {
                size_t n = MIN(count, (size_t)t->in_count);
                for (size_t i = 0; i < n; i++) out[i] = ring_pop(t);
                return (ssize_t)n;
            }
        }
        if (nonblock) return -EAGAIN;
        if (!(lflag & ICANON) && !deadline) {
            u8 vt = t->termios.c_cc[VTIME];
            if (vt) deadline = jiffies + (u64)vt * HZ / 10;
        }
        int r = sleep_on(&t->read_chan, deadline, 1);
        if (r < 0) return -EINTR;
        if (deadline && jiffies >= deadline) {
            if ((t->termios.c_lflag & ICANON) ? (t->rec_count == 0 && t->in_count == 0)
                                               : (t->in_count == 0))
                return 0;
        }
    }
}

ssize_t tty_write(struct tty *t, const void *buf, size_t count)
{
    const u8 *p = buf;
    for (size_t i = 0; i < count; i++) tty_emit(t, p[i]);
    return (ssize_t)count;
}

static void tty_set_termios(struct tty *t, const struct termios *nt, int flush)
{
    int was_canon = (t->termios.c_lflag & ICANON) != 0;
    int now_canon = (nt->c_lflag & ICANON) != 0;
    t->termios = *nt;
    if (flush) {
        tty_flush_input(t);
        return;
    }
    if (was_canon && !now_canon) {
        /* Drop canonical framing; queued bytes remain readable in raw mode. */
        t->rec_head = t->rec_tail = t->rec_count = 0;
        t->line_len = 0;
    } else if (!was_canon && now_canon) {
        if (t->in_count > 0 && t->rec_count == 0)
            rec_push(t, (u16)t->in_count, 0);
    }
}

int tty_ioctl(struct tty *t, unsigned int cmd, u64 arg)
{
    switch (cmd) {
    case TCGETS:
        return copy_to_user((void *)arg, &t->termios, sizeof(t->termios));
    case TCSETS:
    case TCSETSW:
    case TCSETSF: {
        struct termios nt;
        int r = copy_from_user(&nt, (const void *)arg, sizeof(nt));
        if (r < 0) return r;
        tty_set_termios(t, &nt, cmd == TCSETSF);
        return 0;
    }
    case TCGETS2: {
        struct termios2 t2;
        memset(&t2, 0, sizeof(t2));
        t2.c_iflag = t->termios.c_iflag;
        t2.c_oflag = t->termios.c_oflag;
        t2.c_cflag = t->termios.c_cflag;
        t2.c_lflag = t->termios.c_lflag;
        t2.c_line = t->termios.c_line;
        memcpy(t2.c_cc, t->termios.c_cc, NCCS);
        t2.c_ispeed = t2.c_ospeed = 38400;
        return copy_to_user((void *)arg, &t2, sizeof(t2));
    }
    case TCSETS2:
    case TCSETSW2:
    case TCSETSF2: {
        struct termios2 t2;
        int r = copy_from_user(&t2, (const void *)arg, sizeof(t2));
        if (r < 0) return r;
        struct termios nt;
        memset(&nt, 0, sizeof(nt));
        nt.c_iflag = t2.c_iflag;
        nt.c_oflag = t2.c_oflag;
        nt.c_cflag = t2.c_cflag;
        nt.c_lflag = t2.c_lflag;
        nt.c_line = t2.c_line;
        memcpy(nt.c_cc, t2.c_cc, NCCS);
        tty_set_termios(t, &nt, cmd == TCSETSF2);
        return 0;
    }
    case TIOCGWINSZ:
        return copy_to_user((void *)arg, &t->winsz, sizeof(t->winsz));
    case TIOCSWINSZ: {
        struct winsize ws, old = t->winsz;
        int r = copy_from_user(&ws, (const void *)arg, sizeof(ws));
        if (r < 0) return r;
        t->winsz = ws;
        if (memcmp(&old, &ws, sizeof(ws)) != 0 && t->pgrp > 0)
            send_signal_pgrp(t->pgrp, SIGWINCH);
        return 0;
    }
    case TIOCGPGRP:
        return copy_to_user((void *)arg, &t->pgrp, sizeof(int));
    case TIOCSPGRP: {
        int pgrp;
        int r = copy_from_user(&pgrp, (const void *)arg, sizeof(int));
        if (r < 0) return r;
        if (pgrp <= 0) return -EINVAL;
        t->pgrp = pgrp;
        return 0;
    }
    case TIOCGSID:
        return copy_to_user((void *)arg, &t->session, sizeof(int));
    case TIOCSCTTY:
        if (!current) return -EPERM;
        current->tty = t;
        t->session = current->sid;
        t->pgrp = current->pgrp;
        return 0;
    case TIOCNOTTY:
        if (current && current->tty == t) {
            current->tty = NULL;
            if (t->session == current->sid) {
                t->session = 0;
                t->pgrp = 0;
            }
        }
        return 0;
    case TCFLSH:
        if (arg == 0 || arg == 2) tty_flush_input(t);
        return 0;
    case TCSBRK:
    case TCXONC:
    case TIOCEXCL:
    case TIOCNXCL:
    case TIOCOUTQ:
        return 0;
    case FIONREAD: {
        int n = (int)t->in_count;
        return copy_to_user((void *)arg, &n, sizeof(int));
    }
    case TIOCSTI: {
        char c;
        int r = copy_from_user(&c, (const void *)arg, 1);
        if (r < 0) return r;
        tty_console_input(c);
        return 0;
    }
    default:
        return -ENOTTY;
    }
}

int tty_poll(struct tty *t)
{
    int ev = POLLOUT | POLLWRNORM;
    int readable = (t->termios.c_lflag & ICANON) ? (t->rec_count > 0 || t->in_count > 0)
                                                 : (t->in_count > 0);
    if (readable) ev |= POLLIN | POLLRDNORM;
    return ev;
}

void tty_open(struct tty *t, int flags)
{
    if (!current) return;
    if (current->tty) return;
    if (flags & O_NOCTTY) return;
    if (t->session == 0 || t->session == current->sid) {
        t->session = current->sid;
        t->pgrp = current->pgrp;
        current->tty = t;
    }
}
