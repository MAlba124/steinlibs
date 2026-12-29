//! Cross-thread wakeups. Values posted into another driver's completion queue.
//! `MSG_RING` between rings, an 8-byte-per-value pipe for a readiness target.
//!
//! A [`Waker`] wakes a driver from any thread, one without a driver of its own too. A
//! descriptor the driver polls, an eventfd on Linux and a kqueue with an `EVFILT_USER`
//! event on Apple targets, its wakes merged into one [`Kind::Wake`] until the next look.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::queue::fds;
#[cfg(all(test, sim))]
use crate::sim::shim::rx as rustix;

/// Handle to send to another thread. Owns its fd, so it may outlive the target.
#[derive(Debug)]
pub struct Mailbox {
    fd: OwnedFd,
    ring: bool,
}

/// A [`Mailbox`] adopted by a sending driver. Made only by [`Io::peer`], and a post
/// goes only to a peer the driver still has, so no copy reaches another descriptor.
/// Each adoption has its own stamp, so a copy kept past [`Io::close`] matches no peer
/// that later takes the same number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    fd: RawFd,
    ring: bool,
    stamp: u64,
}

/// Peer stamps, unique for the process's life.
static STAMPS: AtomicU64 = AtomicU64::new(1);

impl Peer {
    /// The descriptor, to close with [`Io::close`].
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    /// A ring target, posted to with `MSG_RING`, else a readiness target's pipe.
    pub fn is_ring(&self) -> bool {
        self.ring
    }
}

/// Values read off the pipe per batch.
const MAIL_BATCH: usize = 64;

/// Wakes one driver from any thread. Clones share the wake descriptor, which outlives the
/// driver, so a wake after it is gone does nothing.
#[derive(Clone, Debug)]
pub struct Waker(Arc<OwnedFd>);

impl Waker {
    /// The driver gets a [`Kind::Wake`] completion, one for every wake before it looks.
    pub fn wake(&self) {
        fds::wake(self.0.as_fd());
    }
}

impl Io {
    /// One per sender, made on the owning thread. On a ring it is a dup of the ring fd,
    /// and whoever holds that can post any completion with `MSG_RING` from raw `io_uring`
    /// code, a forged final one for an op in flight included, which frees memory the
    /// kernel still uses. Safe code of this crate only posts values, so hand a mailbox only
    /// to code you trust as much as this driver.
    pub fn mailbox(&mut self) -> Result<Mailbox, IoError> {
        if self.q.backend() == Backend::Uring {
            let fd = rustix::io::fcntl_dupfd_cloexec(self.as_fd(), 0).map_err(IoError::Kernel)?;
            return Ok(Mailbox { fd, ring: true });
        }
        if self.mail.is_none() {
            self.start_mail()?;
        }
        let Some((_, tx)) = &self.mail else {
            return Err(IoError::Kernel(Errno::BADF));
        };
        let fd = rustix::io::fcntl_dupfd_cloexec(tx, 0).map_err(IoError::Kernel)?;
        Ok(Mailbox { fd, ring: false })
    }

    fn start_mail(&mut self) -> Result<(), IoError> {
        let (rx, tx) = fds::pipe(true).map_err(IoError::Kernel)?;
        let fd = rx.as_raw_fd();
        self.mail = Some((rx, tx));
        self.mail_rearm = false;
        self.arm_mail(fd).inspect_err(|_| self.drop_mail())
    }

    /// Stop polling the mailbox pipe. The next [`Io::mailbox`] starts a new one.
    fn drop_mail(&mut self) {
        self.mail_rearm = false;
        if let Some((rx, _)) = self.mail.take() {
            // Readiness backend watches by number, which gets reused.
            self.q.forget(rx.as_raw_fd());
        }
    }

    /// Stop polling the wake descriptor. The next [`Io::waker`] starts a new one.
    fn drop_wake(&mut self) {
        self.wake_rearm = false;
        if let Some(fd) = self.wake.take() {
            self.q.forget(fd.as_raw_fd());
        }
    }

    fn arm_mail(&mut self, fd: RawFd) -> Result<(), IoError> {
        let poll = queue::Op::Poll {
            fd: raw(fd),
            events: libc::POLLIN as u32,
            multi: false,
        };
        // Never in a caller's chain, see `Queue::push_apart`.
        self.q.push_apart(poll, MAIL).map(drop)
    }

    /// A waker for this driver, its wake descriptor made and polled on the first call.
    ///
    /// While a full queue holds the poll back, a wake shows on the [`Io::tick`] or
    /// [`Io::flush`] after an op ended.
    pub fn waker(&mut self) -> Result<Waker, IoError> {
        if self.wake.is_none() {
            let fd = fds::waker().map_err(IoError::Kernel)?;
            self.arm_wake(fd.as_raw_fd())?;
            self.wake = Some(fd);
            self.wake_rearm = false;
        }
        let Some(fd) = &self.wake else {
            return Err(IoError::Kernel(Errno::BADF));
        };
        let theirs = rustix::io::fcntl_dupfd_cloexec(fd, 0).map_err(IoError::Kernel)?;
        Ok(Waker(Arc::new(theirs)))
    }

    fn ensure_wake_armed(&mut self) -> Result<(), IoError> {
        let Some(fd) = self.wake.as_ref().map(AsRawFd::as_raw_fd) else {
            self.wake_rearm = false;
            return Ok(());
        };
        if let Err(err) = self.arm_wake(fd) {
            if !is_transient_arm_error(&err) {
                self.drop_wake();
            }
            return Err(err);
        }
        self.wake_rearm = false;
        Ok(())
    }

    fn ensure_mail_armed(&mut self) -> Result<(), IoError> {
        let Some(fd) = self.mail.as_ref().map(|(rx, _)| rx.as_raw_fd()) else {
            self.mail_rearm = false;
            return Ok(());
        };
        if let Err(err) = self.arm_mail(fd) {
            if !is_transient_arm_error(&err) {
                self.drop_mail();
            }
            return Err(err);
        }
        self.mail_rearm = false;
        Ok(())
    }

    /// Rearm wake or mailbox polls deferred by a full queue.
    pub(super) fn retry_own_rearms(&mut self) {
        if self.wake_rearm
            && let Err(err) = self.ensure_wake_armed()
            && !is_transient_arm_error(&err)
        {
            self.deliver_wake(Err(errno_of(err)));
        }
        if self.mail_rearm
            && let Err(err) = self.ensure_mail_armed()
            && !is_transient_arm_error(&err)
        {
            self.deliver_mail(MAIL, Err(errno_of(err)));
        }
    }

    fn deliver_wake(&mut self, result: Result<u32, Errno>) {
        // Marked `more` so nothing looks up its fake op id.
        self.done.push_back(Completion {
            op: OpId::from_user_data(WAKE),
            kind: Kind::Wake,
            fd: -1,
            result,
            buf: None,
            addr: None,
            more: true,
        });
    }

    pub(super) fn arm_wake(&mut self, fd: RawFd) -> Result<(), IoError> {
        let poll = queue::Op::Poll {
            fd: raw(fd),
            events: libc::POLLIN as u32,
            multi: false,
        };
        self.q.push_apart(poll, WAKE).map(drop)
    }

    /// Drains the wake descriptor, delivers one [`Kind::Wake`] and polls again. A failed
    /// poll tears down the descriptor, while a transiently full queue defers rearming so
    /// existing [`Waker`] clones stay usable once room returns.
    fn woken(&mut self, res: i32) {
        let Some(wake_fd) = &self.wake else {
            return;
        };
        let raw_fd = wake_fd.as_raw_fd();
        if res < 0 {
            self.drop_wake();
            return self.deliver_wake(Err(errno_of_res(res)));
        }
        fds::drain(wake_fd.as_fd());
        let result = match self.arm_wake(raw_fd) {
            Ok(()) => Ok(0),
            // This wake arrived, only the next poll has to wait for room.
            Err(err) if is_transient_arm_error(&err) => {
                self.wake_rearm = true;
                Ok(0)
            }
            Err(err) => {
                self.drop_wake();
                Err(errno_of(err))
            }
        };
        self.deliver_wake(result);
    }

    /// Adopt a mailbox. Close with [`Io::close`] on [`Peer::fd`].
    pub fn peer(&mut self, m: Mailbox) -> Peer {
        let fd = self.own(m.fd);
        let stamp = STAMPS.fetch_add(1, Ordering::Relaxed);
        let p = Peer {
            fd,
            ring: m.ring,
            stamp,
        };
        self.peers.push(p);
        p
    }

    /// Deliver `value` as a [`Kind::Msg`] on the peer, waking it. Completes here with `Ok(0)`.
    /// Ordered per sender, but one in an [`Io::chain`] waits for its turn while later ones
    /// outside go past. A ring target never reports full, kernel buffers unboundedly
    /// (kernel 7.1). A pipe target holds 8192 values, then `EAGAIN`.
    /// Bound the real queue yourself, the post is only the wake.
    /// Epoll driver to ring target fails with `EOPNOTSUPP`. Self-post is allowed.
    /// [`IoError::Kernel`] with `EBADF` for a peer already closed.
    pub fn post(&mut self, to: Peer, value: u64) -> Result<OpId, IoError> {
        self.call(|io| io.post_in(to, value))
    }

    fn post_in(&mut self, to: Peer, value: u64) -> Result<OpId, IoError> {
        if !self.peers.contains(&to) {
            return Err(IoError::Kernel(Errno::BADF));
        }
        let id = self.insert(Op::new(Kind::Post, to.fd))?;
        if !to.ring {
            let r = match borrow(&self.owned, to.fd) {
                Some(pipe) => write_value(pipe, value),
                None => Err(Errno::BADF),
            };
            self.retire(id, r.map(|()| 0), None);
            return Ok(id);
        }
        // SAFETY: a peer adopted from a mailbox, so a driver's ring, and its close waits
        // until no op names it.
        let ring = unsafe { queue::RingFd::raw(to.fd) };
        self.submit(id, queue::Op::Post { ring, value })?;
        Ok(id)
    }

    /// Marked `more` so nothing looks up its fake op id.
    pub(super) fn deliver_msg(&mut self, value: u64) {
        self.deliver_mail(value, Ok(0));
    }

    fn deliver_mail(&mut self, value: u64, result: Result<u32, Errno>) {
        self.done.push_back(Completion {
            op: OpId::from_user_data(value),
            kind: Kind::Msg,
            fd: -1,
            result,
            buf: None,
            addr: None,
            more: true,
        });
    }

    /// Driver's own close or mailbox poll. A close needs nothing, the queue owns its fd.
    pub(super) fn own_entry(&mut self, c: &Cqe) {
        if c.user == WAKE {
            return self.woken(c.res);
        }
        if c.user != MAIL {
            return;
        }
        if c.res < 0 {
            // Not polled again, so no spin on a poll that fails at once. No value.
            self.drop_mail();
            return self.deliver_mail(MAIL, Err(errno_of_res(c.res)));
        }
        if !self.read_mail() {
            // Polled again once the harvest is over, or senders could keep it going.
            self.mail_rearm = true;
            return;
        }
        let Some(fd) = self.mail.as_ref().map(|(rx, _)| rx.as_raw_fd()) else {
            return;
        };
        if let Err(err) = self.arm_mail(fd) {
            if is_transient_arm_error(&err) {
                self.mail_rearm = true;
                return;
            }
            self.drop_mail();
            self.deliver_mail(MAIL, Err(errno_of(err)));
        }
    }

    /// Reads at most what `done` has room for. The rest waits in the pipe. False once
    /// `done` is full.
    fn read_mail(&mut self) -> bool {
        let room = (self.done.capacity() - self.done.len()).min(MAIL_BATCH);
        if room == 0 {
            return false;
        }
        let mut raw = [0u8; MAIL_BATCH * 8];
        let Some((rx, _)) = &self.mail else {
            return true;
        };
        let read_bytes = loop {
            match rustix::io::read(rx, &mut raw[..room * 8]) {
                Ok(count) => break count,
                Err(Errno::INTR) => continue,
                Err(_) => return true,
            }
        };
        for word in raw[..read_bytes].as_chunks::<8>().0 {
            self.deliver_msg(u64::from_ne_bytes(*word));
        }
        self.done.len() < self.done.capacity()
    }

    /// Completions dropped for lack of kernel memory. Always zero on readiness backends.
    pub fn cq_overflow(&mut self) -> u32 {
        self.q.overflow()
    }

    /// Completions held in the kernel for CQ room. They arrive on the next [`Io::tick`].
    pub fn cq_backlog(&mut self) -> bool {
        self.q.backlog()
    }
}

/// Transient queue pressure errors that leave the underlying descriptor healthy.
fn is_transient_arm_error(error: &IoError) -> bool {
    matches!(
        error,
        IoError::OpsFull | IoError::Kernel(Errno::AGAIN | Errno::BUSY | Errno::INTR)
    )
}

/// The errno a failed push reports, `ENOBUFS` for a full queue.
fn errno_of(e: IoError) -> Errno {
    match e {
        IoError::Kernel(e) => e,
        _ => Errno::NOBUFS,
    }
}

/// 8-byte pipe writes are atomic.
fn write_value(pipe: BorrowedFd<'_>, value: u64) -> Result<(), Errno> {
    loop {
        match rustix::io::write(pipe, &value.to_ne_bytes()) {
            Err(Errno::INTR) => continue,
            r => return r.map(|_| ()),
        }
    }
}
