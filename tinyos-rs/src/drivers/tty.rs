use alloc::sync::Arc;
use crate::arch::HZ;
use crate::console::serial_putc;
use crate::errno::*;
use crate::mem::mm::{copy_from_user_value, copy_to_user_value};
use crate::proc::{current, jiffies, send_signal_pgrp, sleep_on, wakeup, signal_pending_current};
use crate::sync::{alloc_channel, SpinLock};
use crate::sysdefs::*;

#[derive(Clone, Copy)]
struct TtyRec {
    len: u16,
    eof: bool,
}

pub struct TtyState {
    pub termios: Termios,
    pub winsz: Winsize,
    pub pgrp: i32,
    pub session: i32,
    inbuf: [u8; TTY_BUF],
    in_head: usize,
    in_tail: usize,
    in_count: usize,
    recs: [TtyRec; TTY_NRECS],
    rec_head: usize,
    rec_tail: usize,
    rec_count: usize,
    linebuf: [u8; TTY_LINE],
    line_len: usize,
}

pub struct Tty {
    pub state: SpinLock<TtyState>,
    pub read_chan: u64,
}

static CONSOLE_TTY: SpinLock<Option<Arc<Tty>>> = SpinLock::new(None);

pub fn console_tty() -> Arc<Tty> {
    CONSOLE_TTY.lock().as_ref().unwrap().clone()
}

pub fn tty_init() {
    let t = Tty {
        state: SpinLock::new(TtyState {
            termios: Termios {
                c_iflag: ICRNL | IXON,
                c_oflag: OPOST | ONLCR,
                c_cflag: B38400 | CS8 | CREAD | HUPCL | CLOCAL,
                c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | IEXTEN,
                c_line: 0,
                c_cc: {
                    let mut cc = [0u8; NCCS];
                    cc[VINTR] = 3;
                    cc[VQUIT] = 28;
                    cc[VERASE] = 127;
                    cc[VKILL] = 21;
                    cc[VEOF] = 4;
                    cc[VTIME] = 0;
                    cc[VMIN] = 1;
                    cc[VSTART] = 17;
                    cc[VSTOP] = 19;
                    cc[VSUSP] = 26;
                    cc[VREPRINT] = 18;
                    cc[VWERASE] = 23;
                    cc[VLNEXT] = 22;
                    cc
                },
            },
            winsz: Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 },
            pgrp: 0,
            session: 0,
            inbuf: [0; TTY_BUF],
            in_head: 0,
            in_tail: 0,
            in_count: 0,
            recs: [TtyRec { len: 0, eof: false }; TTY_NRECS],
            rec_head: 0,
            rec_tail: 0,
            rec_count: 0,
            linebuf: [0; TTY_LINE],
            line_len: 0,
        }),
        read_chan: alloc_channel(),
    };
    *CONSOLE_TTY.lock() = Some(Arc::new(t));
}

impl TtyState {
    fn ring_push(&mut self, c: u8) {
        if self.in_count >= TTY_BUF {
            return;
        }
        self.inbuf[self.in_tail] = c;
        self.in_tail = (self.in_tail + 1) % TTY_BUF;
        self.in_count += 1;
    }
    fn ring_pop(&mut self) -> u8 {
        let c = self.inbuf[self.in_head];
        self.in_head = (self.in_head + 1) % TTY_BUF;
        self.in_count -= 1;
        c
    }
    fn rec_push(&mut self, len: u16, eof: bool) {
        if self.rec_count >= TTY_NRECS {
            return;
        }
        self.recs[self.rec_tail] = TtyRec { len, eof };
        self.rec_tail = (self.rec_tail + 1) % TTY_NRECS;
        self.rec_count += 1;
    }
    fn rec_pop(&mut self) {
        if self.rec_count == 0 {
            return;
        }
        self.rec_head = (self.rec_head + 1) % TTY_NRECS;
        self.rec_count -= 1;
    }
    fn flush_input(&mut self) {
        self.in_head = 0;
        self.in_tail = 0;
        self.in_count = 0;
        self.rec_head = 0;
        self.rec_tail = 0;
        self.rec_count = 0;
        self.line_len = 0;
    }
    fn emit(&self, c: u8) {
        if self.termios.c_oflag & OPOST != 0 && c == b'\n' && self.termios.c_oflag & ONLCR != 0 {
            serial_putc(b'\r');
        }
        serial_putc(c);
    }
    fn echo_char(&self, c: u8) {
        if self.termios.c_lflag & ECHO == 0 {
            return;
        }
        if self.termios.c_lflag & ECHOCTL != 0 && c < 0x20 && c != b'\n' && c != b'\t' && c != b'\r' {
            serial_putc(b'^');
            serial_putc(c + 0x40);
            return;
        }
        self.emit(c);
    }
    fn erase_echo(&self, mut n: usize) {
        while n > 0 {
            if self.termios.c_lflag & ECHO != 0 && self.termios.c_lflag & ECHOE != 0 {
                serial_putc(8);
                serial_putc(b' ');
                serial_putc(8);
            }
            n -= 1;
        }
    }
    fn canon_deliver(&mut self, add_nl: bool) {
        let mut len = self.line_len;
        if add_nl && len < TTY_LINE {
            self.linebuf[len] = b'\n';
            len += 1;
        }
        let room = TTY_BUF - self.in_count;
        let len = len.min(room);
        for i in 0..len {
            let c = self.linebuf[i];
            self.ring_push(c);
        }
        if len > 0 {
            self.rec_push(len as u16, false);
        }
        self.line_len = 0;
    }
}

#[allow(dead_code)]
pub fn tty_flush_input(t: &Tty) {
    t.state.lock().flush_input();
}

struct SignalToSend(i32, i32);

pub fn tty_console_input(ch: u8) {
    let t = match CONSOLE_TTY.lock().as_ref() {
        Some(t) => t.clone(),
        None => return,
    };
    let mut wake = false;
    let mut sig_to_send: Option<SignalToSend> = None;
    {
        let mut st = t.state.lock();
        let iflag = st.termios.c_iflag;
        let lflag = st.termios.c_lflag;
        let mut c = ch;
        if iflag & IGNCR != 0 && c == b'\r' {
            return;
        }
        if iflag & ICRNL != 0 && c == b'\r' {
            c = b'\n';
        } else if iflag & INLCR != 0 && c == b'\n' {
            c = b'\r';
        }
        if iflag & ISTRIP != 0 && c == 0x7F {
            c = 0x1F;
        }
        if lflag & ISIG != 0 {
            let intr = st.termios.c_cc[VINTR];
            let quit = st.termios.c_cc[VQUIT];
            let susp = st.termios.c_cc[VSUSP];
            let mut sig = 0i32;
            let mut ch_cc = 0u8;
            if intr != 0 && c == intr {
                sig = SIGINT;
                ch_cc = intr;
            } else if quit != 0 && c == quit {
                sig = SIGQUIT;
                ch_cc = quit;
            } else if susp != 0 && c == susp {
                sig = SIGTSTP;
                ch_cc = susp;
            }
            if sig != 0 {
                if lflag & ECHO != 0 {
                    if lflag & ECHOCTL != 0 {
                        serial_putc(b'^');
                        serial_putc(ch_cc + 0x40);
                    }
                    if lflag & ICANON != 0 {
                        st.emit(b'\n');
                    }
                }
                if lflag & NOFLSH == 0 {
                    st.flush_input();
                }
                if st.pgrp > 0 {
                    sig_to_send = Some(SignalToSend(st.pgrp, sig));
                }
            }
        } else {
            // fall through to line discipline below
        }
        if sig_to_send.is_none() {
            if lflag & ICANON != 0 {
                let verase = st.termios.c_cc[VERASE];
                let vkill = st.termios.c_cc[VKILL];
                let veof = st.termios.c_cc[VEOF];
                let vwerase = st.termios.c_cc[VWERASE];
                if verase != 0 && c == verase {
                    if st.line_len > 0 {
                        st.line_len -= 1;
                        if lflag & ECHO != 0 {
                            if lflag & ECHOE != 0 {
                                serial_putc(8);
                                serial_putc(b' ');
                                serial_putc(8);
                            } else {
                                st.echo_char(verase);
                            }
                        }
                    }
                    return;
                }
                if vkill != 0 && c == vkill {
                    let n = st.line_len;
                    st.erase_echo(n);
                    st.line_len = 0;
                    return;
                }
                if lflag & IEXTEN != 0 && vwerase != 0 && c == vwerase {
                    let old = st.line_len;
                    while st.line_len > 0 && st.linebuf[st.line_len - 1] == b' ' {
                        st.line_len -= 1;
                    }
                    while st.line_len > 0 && st.linebuf[st.line_len - 1] != b' ' {
                        st.line_len -= 1;
                    }
                    let removed = old - st.line_len;
                    st.erase_echo(removed);
                    return;
                }
                if veof != 0 && c == veof {
                    if st.line_len > 0 {
                        st.canon_deliver(false);
                    }
                    st.rec_push(0, true);
                    wake = true;
                } else if c == b'\n' {
                    if lflag & ECHO != 0 {
                        st.emit(b'\n');
                    }
                    st.canon_deliver(true);
                    wake = true;
                } else {
                    if st.line_len >= TTY_LINE {
                        st.canon_deliver(false);
                        wake = true;
                    }
                    let li = st.line_len;
                    st.linebuf[li] = c;
                    st.line_len = li + 1;
                    if lflag & ECHO != 0 {
                        st.echo_char(c);
                    }
                }
            } else {
                st.ring_push(c);
                if lflag & ECHO != 0 {
                    st.echo_char(c);
                }
                wake = true;
            }
        }
    }
    if wake {
        wakeup(t.read_chan);
    }
    if let Some(SignalToSend(pgrp, sig)) = sig_to_send {
        send_signal_pgrp(pgrp, sig);
    }
}

pub fn tty_read(t: &Arc<Tty>, out: &mut [u8], nonblock: bool) -> Result<usize, i32> {
    if out.is_empty() {
        return Ok(0);
    }
    let mut deadline = 0u64;
    loop {
        {
            let mut st = t.state.lock();
            let lflag = st.termios.c_lflag;
            if lflag & ICANON != 0 {
                if st.rec_count > 0 {
                    let len = st.recs[st.rec_head].len;
                    let eof = st.recs[st.rec_head].eof;
                    if len == 0 {
                        st.rec_pop();
                        if eof {
                            return Ok(0);
                        }
                        continue;
                    }
                    let n = out.len().min(len as usize);
                    for i in 0..n {
                        out[i] = st.ring_pop();
                    }
                    let rh = st.rec_head;
                    st.recs[rh].len -= n as u16;
                    if st.recs[rh].len == 0 {
                        st.rec_pop();
                    }
                    return Ok(n);
                }
                if st.in_count > 0 {
                    let cnt = st.in_count as u16;
                    st.rec_push(cnt, false);
                    continue;
                }
            } else if st.in_count > 0 {
                let n = out.len().min(st.in_count);
                for i in 0..n {
                    out[i] = st.ring_pop();
                }
                return Ok(n);
            }
            if nonblock {
                return Err(EAGAIN);
            }
            if lflag & ICANON == 0 && deadline == 0 {
                let vt = st.termios.c_cc[VTIME];
                if vt != 0 {
                    deadline = jiffies() + (vt as u64) * HZ / 10;
                }
            }
        }
        if signal_pending_current() {
            return Err(EINTR);
        }
        if let Err(e) = sleep_on(t.read_chan, deadline, true) {
            return Err(e);
        }
        if deadline != 0 && jiffies() >= deadline {
            let st = t.state.lock();
            let empty = if st.termios.c_lflag & ICANON != 0 {
                st.rec_count == 0 && st.in_count == 0
            } else {
                st.in_count == 0
            };
            if empty {
                return Ok(0);
            }
        }
    }
}

pub fn tty_write(t: &Arc<Tty>, data: &[u8]) -> Result<usize, i32> {
    let st = t.state.lock();
    for &b in data {
        st.emit(b);
    }
    Ok(data.len())
}

fn set_termios(st: &mut TtyState, nt: &Termios, flush: bool) {
    let was_canon = st.termios.c_lflag & ICANON != 0;
    let now_canon = nt.c_lflag & ICANON != 0;
    st.termios = *nt;
    if flush {
        st.flush_input();
        return;
    }
    if was_canon && !now_canon {
        st.rec_head = 0;
        st.rec_tail = 0;
        st.rec_count = 0;
        st.line_len = 0;
    } else if !was_canon && now_canon && st.in_count > 0 && st.rec_count == 0 {
        let cnt = st.in_count as u16;
        st.rec_push(cnt, false);
    }
}

pub fn tty_open_current(flags: i32) {
    let t = console_tty();
    if current().get_tty().is_some() {
        return;
    }
    if flags & O_NOCTTY != 0 {
        return;
    }
    let mut st = t.state.lock();
    let sid = current().sid();
    if st.session == 0 || st.session == sid {
        st.session = sid;
        st.pgrp = current().pgrp();
        drop(st);
        current().set_tty(Some(t));
    }
}

#[allow(dead_code)]
pub fn tty_open_tty(t: &Arc<Tty>, flags: i32) {
    if current().get_tty().is_some() || flags & O_NOCTTY != 0 {
        return;
    }
    let mut st = t.state.lock();
    let sid = current().sid();
    if st.session == 0 || st.session == sid {
        st.session = sid;
        st.pgrp = current().pgrp();
        drop(st);
        current().set_tty(Some(t.clone()));
    }
}

pub fn tty_poll(t: &Arc<Tty>) -> i16 {
    let st = t.state.lock();
    let mut ev = POLLOUT | POLLWRNORM;
    let readable = if st.termios.c_lflag & ICANON != 0 {
        st.rec_count > 0 || st.in_count > 0
    } else {
        st.in_count > 0
    };
    if readable {
        ev |= POLLIN | POLLRDNORM;
    }
    ev
}

pub fn tty_ioctl_arg(t: &Arc<Tty>, cmd: u32, arg: u64) -> Result<(), i32> {
    match cmd {
        TCGETS => {
            let termios = t.state.lock().termios;
            copy_to_user_value(arg, &termios)
        }
        TCSETS | TCSETSW | TCSETSF => {
            let mut nt = Termios {
                c_iflag: 0,
                c_oflag: 0,
                c_cflag: 0,
                c_lflag: 0,
                c_line: 0,
                c_cc: [0; NCCS],
            };
            copy_from_user_value(arg, &mut nt)?;
            let mut st = t.state.lock();
            set_termios(&mut st, &nt, cmd == TCSETSF);
            Ok(())
        }
        TCGETS2 => {
            let termios = t.state.lock().termios;
            let t2 = Termios2 {
                c_iflag: termios.c_iflag,
                c_oflag: termios.c_oflag,
                c_cflag: termios.c_cflag,
                c_lflag: termios.c_lflag,
                c_line: termios.c_line,
                c_cc: termios.c_cc,
                c_ispeed: 38400,
                c_ospeed: 38400,
            };
            copy_to_user_value(arg, &t2)
        }
        TCSETS2 | TCSETSW2 | TCSETSF2 => {
            let mut t2 = Termios2 {
                c_iflag: 0,
                c_oflag: 0,
                c_cflag: 0,
                c_lflag: 0,
                c_line: 0,
                c_cc: [0; NCCS],
                c_ispeed: 0,
                c_ospeed: 0,
            };
            copy_from_user_value(arg, &mut t2)?;
            let nt = Termios {
                c_iflag: t2.c_iflag,
                c_oflag: t2.c_oflag,
                c_cflag: t2.c_cflag,
                c_lflag: t2.c_lflag,
                c_line: t2.c_line,
                c_cc: t2.c_cc,
            };
            let mut st = t.state.lock();
            set_termios(&mut st, &nt, cmd == TCSETSF2);
            Ok(())
        }
        TIOCGWINSZ => {
            let ws = t.state.lock().winsz;
            copy_to_user_value(arg, &ws)
        }
        TIOCSWINSZ => {
            let mut ws = Winsize::default();
            copy_from_user_value(arg, &mut ws)?;
            let mut send = false;
            let pgrp;
            {
                let mut st = t.state.lock();
                let old = st.winsz;
                st.winsz = ws;
                if old != ws && st.pgrp > 0 {
                    send = true;
                }
                pgrp = st.pgrp;
            }
            if send {
                send_signal_pgrp(pgrp, SIGWINCH);
            }
            Ok(())
        }
        TIOCGPGRP => {
            let pgrp = t.state.lock().pgrp;
            copy_to_user_value(arg, &pgrp)
        }
        TIOCSPGRP => {
            let mut pgrp = 0i32;
            copy_from_user_value(arg, &mut pgrp)?;
            if pgrp <= 0 {
                return Err(EINVAL);
            }
            t.state.lock().pgrp = pgrp;
            Ok(())
        }
        TIOCGSID => {
            let sid = t.state.lock().session;
            copy_to_user_value(arg, &sid)
        }
        TIOCSCTTY => {
            let mut st = t.state.lock();
            st.session = current().sid();
            st.pgrp = current().pgrp();
            drop(st);
            current().set_tty(Some(t.clone()));
            Ok(())
        }
        TIOCNOTTY => {
            if current().clear_tty_if(t) {
                let mut st = t.state.lock();
                if st.session == current().sid() {
                    st.session = 0;
                    st.pgrp = 0;
                }
            }
            Ok(())
        }
        TCFLSH => {
            if arg == 0 || arg == 2 {
                t.state.lock().flush_input();
            }
            Ok(())
        }
        TCSBRK | TCXONC | TIOCEXCL | TIOCNXCL | TIOCOUTQ => Ok(()),
        FIONREAD => {
            let n = t.state.lock().in_count as i32;
            copy_to_user_value(arg, &n)
        }
        TIOCSTI => {
            let mut b = [0u8; 1];
            crate::mem::mm::copy_from_user(arg, &mut b)?;
            tty_console_input(b[0]);
            Ok(())
        }
        _ => Err(ENOTTY),
    }
}
