use alloc::collections::VecDeque;
use alloc::sync::Arc;
use crate::errno::*;
use crate::fs::Inode;
use crate::proc::{sleep_on, wakeup, signal_pending_current, send_signal_current};
use crate::sync::{alloc_channel, SpinLock};
use crate::sysdefs::*;

pub const PIPE_CAP: usize = 8 * 4096;

pub struct PipeState {
    pub data: VecDeque<u8>,
    pub readers: i32,
    pub writers: i32,
    pub read_waiters: i32,
    pub write_waiters: i32,
}

pub struct Pipe {
    pub state: SpinLock<PipeState>,
    pub read_chan: u64,
    pub write_chan: u64,
}

impl Pipe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: SpinLock::new(PipeState {
                data: VecDeque::new(),
                readers: 0,
                writers: 0,
                read_waiters: 0,
                write_waiters: 0,
            }),
            read_chan: alloc_channel(),
            write_chan: alloc_channel(),
        })
    }

    pub fn new_connected() -> Arc<Self> {
        let p = Self::new();
        {
            let mut st = p.state.lock();
            st.readers = 1;
            st.writers = 1;
        }
        p
    }
}

/// Open a FIFO end. This may block for the peer end to appear.
pub fn fifo_open(pipe: &Pipe, flags: i32) -> Result<(), i32> {
    let acc = flags & O_ACCMODE;
    let nb = flags & O_NONBLOCK != 0;
    if acc == O_RDONLY {
        while !nb {
            {
                let mut st = pipe.state.lock();
                if st.writers > 0 || st.write_waiters > 0 {
                    st.readers += 1;
                    break;
                }
                st.read_waiters += 1;
            }
            let r = sleep_on(pipe.read_chan, 0, true);
            {
                let mut st = pipe.state.lock();
                if st.read_waiters > 0 {
                    st.read_waiters -= 1;
                }
                if r.is_err() {
                    return Err(EINTR);
                }
                if st.writers > 0 || st.write_waiters > 0 {
                    st.readers += 1;
                    break;
                }
            }
        }
        if nb {
            pipe.state.lock().readers += 1;
        }
        wakeup(pipe.write_chan);
    } else if acc == O_WRONLY {
        while !nb {
            {
                let mut st = pipe.state.lock();
                if st.readers > 0 || st.read_waiters > 0 {
                    st.writers += 1;
                    break;
                }
                st.write_waiters += 1;
            }
            let r = sleep_on(pipe.write_chan, 0, true);
            {
                let mut st = pipe.state.lock();
                if st.write_waiters > 0 {
                    st.write_waiters -= 1;
                }
                if r.is_err() {
                    return Err(EINTR);
                }
                if st.readers > 0 || st.read_waiters > 0 {
                    st.writers += 1;
                    break;
                }
            }
        }
        if nb {
            let mut st = pipe.state.lock();
            if st.readers == 0 {
                return Err(ENXIO);
            }
            st.writers += 1;
        }
        wakeup(pipe.read_chan);
    } else {
        let mut st = pipe.state.lock();
        st.readers += 1;
        st.writers += 1;
        drop(st);
        wakeup(pipe.read_chan);
        wakeup(pipe.write_chan);
    }
    Ok(())
}

pub fn fifo_close(pipe: &Pipe, inode: &Inode, flags: i32) {
    inode.bump_poll_seq();
    let acc = flags & O_ACCMODE;
    if acc == O_RDONLY {
        let mut st = pipe.state.lock();
        if st.readers > 0 {
            st.readers -= 1;
        }
        drop(st);
        wakeup(pipe.write_chan);
        wakeup(pipe.read_chan);
    } else if acc == O_WRONLY {
        let mut st = pipe.state.lock();
        if st.writers > 0 {
            st.writers -= 1;
        }
        drop(st);
        wakeup(pipe.read_chan);
        wakeup(pipe.write_chan);
    } else {
        let mut st = pipe.state.lock();
        if st.readers > 0 {
            st.readers -= 1;
        }
        if st.writers > 0 {
            st.writers -= 1;
        }
        drop(st);
        wakeup(pipe.write_chan);
        wakeup(pipe.read_chan);
    }
}

pub fn pipe_read(pipe: &Pipe, inode: &Inode, out: &mut [u8], nonblock: bool) -> Result<usize, i32> {
    if out.is_empty() {
        return Ok(0);
    }
    loop {
        {
            let mut st = pipe.state.lock();
            if !st.data.is_empty() {
                let n = out.len().min(st.data.len());
                for b in out.iter_mut().take(n) {
                    *b = st.data.pop_front().unwrap();
                }
                drop(st);
                inode.bump_poll_seq();
                wakeup(pipe.write_chan);
                return Ok(n);
            }
            if st.writers == 0 {
                return Ok(0);
            }
            if nonblock {
                return Err(EAGAIN);
            }
        }
        if let Err(e) = sleep_on(pipe.read_chan, 0, true) {
            return Err(e);
        }
    }
}

pub fn pipe_write(pipe: &Pipe, inode: &Inode, data: &[u8], nonblock: bool) -> Result<usize, i32> {
    if data.is_empty() {
        return Ok(0);
    }
    let mut done = 0usize;
    loop {
        {
            let mut st = pipe.state.lock();
            if st.readers == 0 {
                drop(st);
                if done > 0 {
                    return Ok(done);
                }
                send_signal_current(SIGPIPE);
                return Err(EPIPE);
            }
            if st.data.len() < PIPE_CAP {
                let room = PIPE_CAP - st.data.len();
                let n = (data.len() - done).min(room);
                for &b in &data[done..done + n] {
                    st.data.push_back(b);
                }
                done += n;
                drop(st);
                inode.bump_poll_seq();
                wakeup(pipe.read_chan);
                if done >= data.len() {
                    return Ok(done);
                }
                continue;
            }
            if nonblock {
                return if done > 0 { Ok(done) } else { Err(EAGAIN) };
            }
        }
        match sleep_on(pipe.write_chan, 0, true) {
            Ok(()) => {}
            Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
        }
        let _ = signal_pending_current();
    }
}

pub fn pipe_poll(pipe: &Pipe, is_write: bool) -> i16 {
    let st = pipe.state.lock();
    let mut ev = 0i16;
    if is_write {
        if st.readers == 0 {
            ev |= POLLERR;
        } else if st.data.len() < PIPE_CAP {
            ev |= POLLOUT | POLLWRNORM;
        }
    } else {
        if !st.data.is_empty() {
            ev |= POLLIN | POLLRDNORM;
        }
        if st.writers == 0 {
            ev |= POLLHUP;
        }
    }
    ev
}

pub fn pipe_readable_count(pipe: &Pipe) -> usize {
    pipe.state.lock().data.len()
}
