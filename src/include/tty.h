#ifndef TINYOS_TTY_H
#define TINYOS_TTY_H

#include "types.h"

typedef unsigned char cc_t;
typedef unsigned int tcflag_t;
typedef unsigned int speed_t;

#define NCCS 19

struct termios {
    tcflag_t c_iflag;
    tcflag_t c_oflag;
    tcflag_t c_cflag;
    tcflag_t c_lflag;
    cc_t c_line;
    cc_t c_cc[NCCS];
};

struct termios2 {
    tcflag_t c_iflag;
    tcflag_t c_oflag;
    tcflag_t c_cflag;
    tcflag_t c_lflag;
    cc_t c_line;
    cc_t c_cc[NCCS];
    speed_t c_ispeed;
    speed_t c_ospeed;
};

struct winsize {
    unsigned short ws_row;
    unsigned short ws_col;
    unsigned short ws_xpixel;
    unsigned short ws_ypixel;
};

/* c_iflag */
#define IGNBRK   0000001
#define BRKINT   0000002
#define IGNPAR   0000004
#define PARMRK   0000010
#define INPCK    0000020
#define ISTRIP   0000040
#define INLCR    0000100
#define IGNCR    0000200
#define ICRNL    0000400
#define IUCLC    0001000
#define IXON     0002000
#define IXANY    0004000
#define IXOFF    0010000
#define IMAXBEL  0020000
#define IUTF8    0040000
/* c_oflag */
#define OPOST    0000001
#define OLCUC    0000002
#define ONLCR    0000004
#define OCRNL    0000010
#define ONOCR    0000020
#define ONLRET   0000040
#define OFILL    0000100
#define OFDEL    0000200
/* c_cflag */
#define CSIZE    0000060
#define CS5      0000000
#define CS6      0000020
#define CS7      0000040
#define CS8      0000060
#define CSTOPB   0000100
#define CREAD    0000200
#define PARENB   0000400
#define PARODD   0001000
#define HUPCL    0002000
#define CLOCAL   0004000
#define B38400   0000017
#define CBAUD    0010017
/* c_lflag */
#define ISIG     0000001
#define ICANON   0000002
#define XCASE    0000004
#define ECHO     0000010
#define ECHOE    0000020
#define ECHOK    0000040
#define ECHONL   0000100
#define NOFLSH   0000200
#define TOSTOP   0000400
#define ECHOCTL  0001000
#define ECHOPRT  0002000
#define ECHOKE   0004000
#define FLUSHO   0010000
#define PENDIN   0040000
#define IEXTEN   0100000
/* c_cc indices */
#define VINTR    0
#define VQUIT    1
#define VERASE   2
#define VKILL    3
#define VEOF     4
#define VTIME    5
#define VMIN     6
#define VSWTC    7
#define VSTART   8
#define VSTOP    9
#define VSUSP    10
#define VEOL     11
#define VREPRINT 12
#define VDISCARD 13
#define VWERASE  14
#define VLNEXT   15
#define VEOL2    16

/* ioctls */
#define TCGETS     0x5401
#define TCSETS     0x5402
#define TCSETSW    0x5403
#define TCSETSF   0x5404
#define TCGETS2    0x802C542AUL
#define TCSETS2    0x402C542BUL
#define TCSETSW2   0x402C542CUL
#define TCSETSF2   0x402C542DUL
#define TCSBRK     0x5409
#define TCXONC     0x540A
#define TCFLSH     0x540B
#define TIOCEXCL   0x540C
#define TIOCNXCL   0x540D
#define TIOCSCTTY  0x540E
#define TIOCGPGRP  0x540F
#define TIOCSPGRP  0x5410
#define TIOCOUTQ   0x5411
#define TIOCSTI    0x5412
#define TIOCGWINSZ 0x5413
#define TIOCSWINSZ 0x5414
#define FIONREAD   0x541B
#define TIOCNOTTY  0x5422
#define TIOCGSID   0x5429

#define TTY_BUF   4096
#define TTY_LINE  1024
#define TTY_NRECS 64

struct tty_rec {
    u16 len;
    u8 eof;
    u8 pad;
};

struct tty {
    struct termios termios;
    struct winsize winsz;
    int pgrp;
    int session;
    int exclusive;

    u8 inbuf[TTY_BUF];
    u32 in_head, in_tail, in_count;
    struct tty_rec recs[TTY_NRECS];
    u32 rec_head, rec_tail, rec_count;
    u8 linebuf[TTY_LINE];
    u32 line_len;

    int read_chan;
};

extern struct tty console_tty;

void tty_init(void);
void tty_console_input(char c);
ssize_t tty_read(struct tty *t, void *buf, size_t count, int nonblock);
ssize_t tty_write(struct tty *t, const void *buf, size_t count);
int tty_ioctl(struct tty *t, unsigned int cmd, u64 arg);
void tty_open(struct tty *t, int flags);
void tty_flush_input(struct tty *t);
int tty_poll(struct tty *t);

#endif
