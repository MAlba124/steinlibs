//! `epoll` poller for the readiness backend in `ready`, and the Linux syscalls it runs.
//! Android apps run under a seccomp filter that kills on calls bionic did not wrap at the
//! app's API level, so there the newer ones are emulated or refused.
//!
//! Descriptors are watched edge triggered for both directions with `EPOLLRDHUP`. A
//! `timerfd` in the set is armed to the earliest deadline, so the epoll fd wakes for it.
//!
//! This backend serves the kernels the ring does not start on, those before 5.11 among
//! them, so a wait never needs `epoll_pwait2`, see [`LONGEST`].

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

#[cfg(all(test, sim))]
use crate::sim::shim::{os as libc, rx as rustix};
use rustix::event::epoll;
use rustix::io::Errno;

use super::ready::{EVENTS, Event};
use crate::error::IoError;

/// Timer epoll tag, above any fd.
const TIMER: u64 = u64::MAX;
/// Longest single wait, `i32::MAX` milliseconds or about 24.8 days. `rustix` refuses a
/// longer one with `EINVAL` on its libc backend, which Android always uses, and on its raw
/// backend passes it to `epoll_pwait2`, which kernels before 5.11 lack. A shorter one goes
/// to `epoll_pwait` or `epoll_wait`, which every kernel this backend serves has.
const LONGEST: Duration = Duration::from_millis(i32::MAX as u64);

pub(super) struct Poll {
    ep: OwnedFd,
    /// Armed to the earliest timeout so the epoll fd wakes for it.
    timer: OwnedFd,
}

impl Poll {
    /// Miri has no `timerfd` and only edge triggered epoll. An unwatched eventfd stands in,
    /// the tick's own timeout fires the timers.
    #[cfg(miri)]
    pub(super) fn new() -> Result<Poll, IoError> {
        let ep = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(IoError::Kernel)?;
        let timer = rustix::event::eventfd(0, rustix::event::EventfdFlags::NONBLOCK);
        let timer = timer.map_err(IoError::Kernel)?;
        Ok(Poll { ep, timer })
    }

    #[cfg(not(miri))]
    pub(super) fn new() -> Result<Poll, IoError> {
        use rustix::time::{TimerfdClockId, TimerfdFlags, timerfd_create};
        let ep = epoll::create(epoll::CreateFlags::CLOEXEC).map_err(IoError::Kernel)?;
        let flags = TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK;
        let timer = timerfd_create(TimerfdClockId::Monotonic, flags).map_err(IoError::Kernel)?;
        let data = epoll::EventData::new_u64(TIMER);
        epoll::add(&ep, &timer, data, epoll::EventFlags::IN).map_err(IoError::Kernel)?;
        Ok(Poll { ep, timer })
    }

    /// Descriptors that name nothing, for proofs that stub every call on them. Never dropped.
    #[cfg(kani)]
    pub(super) fn unreal() -> Poll {
        use std::os::fd::FromRawFd;
        // SAFETY: never used and never closed, see above.
        let made = |fd| unsafe { OwnedFd::from_raw_fd(fd) };
        Poll {
            ep: made(1000),
            timer: made(1001),
        }
    }

    /// Nothing to arm, see [`Poll::new`].
    #[cfg(miri)]
    pub(super) fn arm(&self, _at: Option<Instant>) {}

    /// Arm for `at`, or disarm. Past deadlines arm 1ns out since zero disarms.
    #[cfg(not(miri))]
    pub(super) fn arm(&self, at: Option<Instant>) {
        use rustix::time::{Itimerspec, TimerfdTimerFlags, Timespec, timerfd_settime};
        let after = at.map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
                .max(Duration::from_nanos(1))
        });
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let value = Timespec {
            tv_sec: after.as_secs().min(i32::MAX as u64) as _,
            tv_nsec: after.subsec_nanos() as _,
        };
        let spec = Itimerspec {
            it_interval: zero,
            it_value: value,
        };
        // On failure the tick's own timeout still fires it.
        let _ = timerfd_settime(&self.timer, TimerfdTimerFlags::empty(), &spec);
    }

    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        self.ep.as_fd()
    }

    /// Watch `fd` edge triggered for both directions and for what a poll may ask besides.
    pub(super) fn add(&self, fd: RawFd) -> Result<(), Errno> {
        let flags = epoll::EventFlags::IN
            | epoll::EventFlags::OUT
            | epoll::EventFlags::RDHUP
            | epoll::EventFlags::PRI
            | epoll::EventFlags::ET;
        let flags = flags.bits();
        match self.ctl(libc::EPOLL_CTL_ADD, fd, flags) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => self.ctl(libc::EPOLL_CTL_MOD, fd, flags),
            Err(e) => Err(e),
        }
    }

    /// Stop watching `fd`. Gone already is fine.
    pub(super) fn remove(&self, fd: RawFd) {
        let _ = self.ctl(libc::EPOLL_CTL_DEL, fd, 0);
    }

    /// `epoll_ctl(2)` on a raw number, with its own number as the tag.
    fn ctl(&self, op: i32, fd: RawFd, events: u32) -> Result<(), Errno> {
        let mut ev = libc::epoll_event {
            events,
            u64: fd as u64,
        };
        // SAFETY: an owned epoll fd, a raw number the caller holds open or a stale one that
        // fails, and a local event.
        match unsafe { libc::epoll_ctl(self.ep.as_raw_fd(), op, fd, &mut ev) } {
            0 => Ok(()),
            _ => Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO)),
        }
    }

    /// Wait up to `timeout`, forever for `None`. Returns the events filled and whether the
    /// timer fired. A timeout past [`LONGEST`] is a row of waits of at most that.
    pub(super) fn wait(
        &self,
        timeout: Option<Duration>,
        out: &mut [Event; EVENTS],
    ) -> Result<(usize, bool), Errno> {
        match timeout {
            Some(far) if far > LONGEST => self.wait_long(far, out),
            _ => self.wait_once(timeout, out),
        }
    }

    /// [`Poll::wait`] past [`LONGEST`], until an event, the timer or the whole timeout.
    #[cold]
    fn wait_long(
        &self,
        mut left: Duration,
        out: &mut [Event; EVENTS],
    ) -> Result<(usize, bool), Errno> {
        loop {
            let step = left.min(LONGEST);
            let began = Instant::now();
            let got = self.wait_once(Some(step), out)?;
            if got != (0, false) || step == left {
                return Ok(got);
            }
            left = left.saturating_sub(began.elapsed());
        }
    }

    /// One `epoll_wait` of at most [`LONGEST`].
    fn wait_once(
        &self,
        timeout: Option<Duration>,
        out: &mut [Event; EVENTS],
    ) -> Result<(usize, bool), Errno> {
        let ts = timeout.map(|d| {
            let d = d.min(LONGEST);
            rustix::time::Timespec {
                tv_sec: d.as_secs() as _,
                tv_nsec: d.subsec_nanos() as _,
            }
        });
        let mut events = [core::mem::MaybeUninit::<epoll::Event>::uninit(); EVENTS];
        let (got, _) = epoll::wait(&self.ep, &mut events[..], ts.as_ref())?;
        let (mut n, mut timer) = (0, false);
        for e in got.iter() {
            let tag = e.data.u64();
            if tag == TIMER {
                timer = true;
                continue;
            }
            let flags = e.flags;
            let broken = flags.intersects(epoll::EventFlags::ERR | epoll::EventFlags::HUP);
            let read = epoll::EventFlags::IN | epoll::EventFlags::RDHUP;
            let once = epoll::EventFlags::PRI | epoll::EventFlags::ERR;
            out[n] = Event {
                fd: tag as RawFd,
                read: broken || flags.intersects(read),
                write: broken || flags.contains(epoll::EventFlags::OUT),
                told: match flags.contains(epoll::EventFlags::PRI) {
                    true => (flags & once).bits() as u16,
                    false => 0,
                },
            };
            n += 1;
        }
        Ok((n, timer))
    }

    /// Drain the timerfd after it fired. True when it had expired.
    pub(super) fn expired(&self) -> bool {
        let mut sink = [0u8; 8];
        rustix::io::read(&self.timer, &mut sink).is_ok()
    }
}

/// Descriptors the driver makes that differ per target. The waker is an eventfd, which
/// serves the ring too.
#[cfg(any(feature = "driver", test))]
#[cfg_attr(not(feature = "driver"), allow(dead_code))]
pub(crate) mod fds {
    use std::os::fd::{BorrowedFd, OwnedFd};

    #[cfg(all(test, sim))]
    use crate::sim::shim::rx as rustix;
    use rustix::event::{EventfdFlags, eventfd};
    use rustix::io::Errno;
    use rustix::pipe::PipeFlags;

    /// A fresh wake descriptor, readable once woken.
    pub(crate) fn waker() -> Result<OwnedFd, Errno> {
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
    }

    /// Wake whoever polls `fd`. A full counter is a wake already pending.
    pub(crate) fn wake(fd: BorrowedFd<'_>) {
        let _ = rustix::io::write(fd, &1u64.to_ne_bytes());
    }

    /// Take a pending wake, so `fd` polls quiet until the next.
    pub(crate) fn drain(fd: BorrowedFd<'_>) {
        let mut n = [0u8; 8];
        let _ = rustix::io::read(fd, &mut n);
    }

    /// A close-on-exec pipe, both ends non-blocking with `nonblock`. Read end first.
    pub(crate) fn pipe(nonblock: bool) -> Result<(OwnedFd, OwnedFd), Errno> {
        let flags = match nonblock {
            true => PipeFlags::CLOEXEC | PipeFlags::NONBLOCK,
            false => PipeFlags::CLOEXEC,
        };
        rustix::pipe::pipe_with(flags)
    }

    /// A connected local pair, close-on-exec and non-blocking.
    #[cfg(test)]
    #[allow(clippy::panic)]
    pub(crate) fn socketpair(kind: rustix::net::SocketType) -> (OwnedFd, OwnedFd) {
        use rustix::net::{AddressFamily, SocketFlags};
        let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
        let made = rustix::net::socketpair(AddressFamily::UNIX, kind, flags, None);
        made.unwrap_or_else(|e| panic!("socketpair: {e}"))
    }

    /// A close-on-exec, non-blocking socket.
    #[cfg(test)]
    #[allow(clippy::panic)]
    pub(crate) fn socket(
        family: rustix::net::AddressFamily,
        kind: rustix::net::SocketType,
    ) -> OwnedFd {
        use rustix::net::SocketFlags;
        let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
        let made = rustix::net::socket_with(family, kind, flags, None);
        made.unwrap_or_else(|e| panic!("socket: {e}"))
    }
}

/// Linux syscalls of the readiness backend, as `ready::sys` returns them.
pub(super) mod sys {
    use std::os::fd::RawFd;

    use rustix::fs::{Mode, OFlags, ResolveFlags};
    use rustix::net::addr::SocketAddrStorage;

    use crate::queue::Mem;
    use crate::queue::ready::sys::{path, retry};
    #[cfg(all(test, sim))]
    use crate::sim::shim::os as libc;

    #[cfg(test)]
    thread_local! {
        /// Bytes a `nowait` moves at most, as with no more in the page cache. With zero the
        /// file has no non-blocking path.
        pub(in crate::queue) static NOWAIT_ROOM: std::cell::Cell<usize> =
            const { std::cell::Cell::new(usize::MAX) };
    }

    // SAFETY for every call below: as in `ready::sys`, integers, raw fd numbers, memory
    // within a `Mem`'s length vouched for by its maker, or locals that outlive the call.

    pub(in crate::queue) fn splice(from: RawFd, at: u64, to: RawFd, len: u32) -> i32 {
        let mut off = at as libc::loff_t;
        let offp = if at == crate::queue::POSITION {
            core::ptr::null_mut()
        } else {
            &mut off as *mut libc::loff_t
        };
        let flags = libc::SPLICE_F_NONBLOCK;
        retry(|| unsafe {
            libc::splice(from, offp, to, core::ptr::null_mut(), len as usize, flags)
        })
    }

    pub(in crate::queue) fn fallocate(fd: RawFd, at: u64, len: u64) -> i32 {
        let (at, len) = (at.cast_signed(), len.cast_signed());
        retry(|| unsafe { libc::fallocate64(fd, 0, at, len) } as isize)
    }

    /// `preadv2` or `pwritev2` at `at` (or position for [`crate::queue::POSITION`]) with
    /// `RWF_NOWAIT`. `EOPNOTSUPP` for a file without a non-blocking path.
    #[cfg(target_os = "linux")]
    pub(in crate::queue) fn nowait(fd: RawFd, m: Mem, at: u64, write: bool) -> i32 {
        #[cfg(all(test, sim))]
        if crate::sim::active() {
            return crate::sim::shim::nowait(fd, m, at, write);
        }
        #[cfg(test)]
        let m = match NOWAIT_ROOM.get() {
            0 => return -libc::EOPNOTSUPP,
            room => m.part(0, room),
        };
        let iov = libc::iovec {
            iov_base: m.ptr().cast(),
            iov_len: m.len(),
        };
        let nr = if write {
            libc::SYS_pwritev2
        } else {
            libc::SYS_preadv2
        };
        let (pos_lo, pos_hi) = if at == crate::queue::POSITION {
            (-1 as libc::c_long, -1 as libc::c_long)
        } else if cfg!(target_pointer_width = "64") {
            (at as libc::c_long, 0)
        } else {
            (at as u32 as libc::c_long, (at >> 32) as u32 as libc::c_long)
        };
        let iov: *const libc::iovec = &iov;
        retry(
            || unsafe { libc::syscall(nr, fd, iov, 1, pos_lo, pos_hi, libc::RWF_NOWAIT) } as isize,
        )
    }

    pub(in crate::queue) fn accept(
        fd: RawFd,
        peer: Option<(&mut SocketAddrStorage, &mut libc::socklen_t)>,
    ) -> i32 {
        let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        let (name, len): (*mut libc::sockaddr, *mut libc::socklen_t) = match peer {
            Some((name, len)) => {
                *len = size_of::<SocketAddrStorage>() as libc::socklen_t;
                ((name as *mut SocketAddrStorage).cast(), len)
            }
            None => (core::ptr::null_mut(), core::ptr::null_mut()),
        };
        retry(|| unsafe { libc::accept4(fd, name, len, flags) } as isize)
    }

    /// `struct open_how` as `openat2(2)` reads it.
    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    #[cfg(target_os = "linux")]
    pub(in crate::queue) fn open2(
        dir: RawFd,
        p: Mem,
        flags: OFlags,
        mode: Mode,
        resolve: ResolveFlags,
    ) -> i32 {
        #[cfg(all(test, sim))]
        if crate::sim::active() {
            return crate::sim::shim::open(dir, p, flags.bits());
        }
        let how = OpenHow {
            flags: crate::queue::wide_open(flags).bits() as u64,
            mode: mode.bits() as u64,
            resolve: resolve.bits(),
        };
        let size = size_of_val(&how);
        let how: *const OpenHow = &how;
        retry(|| unsafe { libc::syscall(libc::SYS_openat2, dir, path(p), how, size) } as isize)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::queue) fn statx(dir: RawFd, p: Mem, out: Mem, follow: bool) -> i32 {
        let flags = crate::queue::statx_flags(p.is_empty(), follow);
        let buf = out.ptr().cast::<libc::statx>();
        let mask = crate::queue::STATX_MASK;
        retry(|| unsafe { libc::statx(dir, path(p), flags, mask, buf) } as isize)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::queue) fn sync_range(fd: RawFd, at: u64, len: u32, flags: u32) -> i32 {
        let (at, len) = (at as libc::off64_t, len as libc::off64_t);
        retry(|| unsafe { libc::sync_file_range(fd, at, len, flags) } as isize)
    }

    /// No `preadv2` before Android 13, the caller polls instead.
    #[cfg(target_os = "android")]
    pub(in crate::queue) fn nowait(_fd: RawFd, _m: Mem, _at: u64, _write: bool) -> i32 {
        -libc::EOPNOTSUPP
    }

    /// No `openat2` before Android 12, as on a kernel older than 5.6.
    #[cfg(target_os = "android")]
    pub(in crate::queue) fn open2(
        _dir: RawFd,
        _p: Mem,
        _flags: OFlags,
        _mode: Mode,
        _resolve: ResolveFlags,
    ) -> i32 {
        -libc::ENOSYS
    }

    /// `fstatat(2)` into a `struct statx` at `out`, which holds `STATX_LEN` bytes. No
    /// mount id.
    #[cfg(target_os = "android")]
    pub(in crate::queue) fn statx(dir: RawFd, p: Mem, out: Mem, follow: bool) -> i32 {
        let mut st = core::mem::MaybeUninit::<libc::stat>::uninit();
        let at = st.as_mut_ptr();
        let empty = if p.is_empty() { libc::AT_EMPTY_PATH } else { 0 };
        let flags = empty | if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        let r = retry(|| unsafe { libc::fstatat(dir, path(p), at, flags) } as isize);
        if r < 0 {
            return r;
        }
        // SAFETY: the stat succeeded and filled it.
        let st = unsafe { st.assume_init() };
        let sx = from_stat(&st);
        // SAFETY: `check_shape` made `out` at least `STATX_LEN`, a statx fits, unaligned.
        unsafe { core::ptr::write_unaligned(out.ptr().cast::<libc::statx>(), sx) };
        0
    }

    #[cfg(target_os = "android")]
    fn stamp(sec: i64, nsec: i64) -> libc::statx_timestamp {
        // SAFETY: integers, all zeros is valid.
        let mut at: libc::statx_timestamp = unsafe { core::mem::zeroed() };
        at.tv_sec = sec;
        at.tv_nsec = u32::try_from(nsec).unwrap_or(0);
        at
    }

    /// A `struct stat` in statx shape. The field types differ between 32 and 64 bit Android.
    #[cfg(target_os = "android")]
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(st: &libc::stat) -> libc::statx {
        let dev = st.st_dev as u64;
        let rdev = st.st_rdev as u64;
        // SAFETY: integers, all zeros is valid.
        let mut sx: libc::statx = unsafe { core::mem::zeroed() };
        sx.stx_mask = crate::queue::STATX_BASIC_STATS;
        sx.stx_blksize = st.st_blksize as u32;
        sx.stx_nlink = st.st_nlink as u32;
        sx.stx_uid = st.st_uid;
        sx.stx_gid = st.st_gid;
        sx.stx_mode = st.st_mode as u16;
        sx.stx_ino = st.st_ino as u64;
        sx.stx_size = st.st_size as u64;
        sx.stx_blocks = st.st_blocks as u64;
        sx.stx_atime = stamp(st.st_atime as i64, st.st_atime_nsec as i64);
        sx.stx_ctime = stamp(st.st_ctime as i64, st.st_ctime_nsec as i64);
        sx.stx_mtime = stamp(st.st_mtime as i64, st.st_mtime_nsec as i64);
        sx.stx_rdev_major = rustix::fs::major(rdev);
        sx.stx_rdev_minor = rustix::fs::minor(rdev);
        sx.stx_dev_major = rustix::fs::major(dev);
        sx.stx_dev_minor = rustix::fs::minor(dev);
        sx
    }

    /// Bionic wraps it from API 26, the libc crate does not bind it.
    /// ARM32 EABI reorders arguments as `(fd, flags, offset, len)` and splits 64-bit values
    /// into 32-bit words explicitly to avoid AAPCS variadic padding in `r3`.
    #[cfg(all(target_os = "android", target_arch = "arm"))]
    pub(in crate::queue) fn sync_range(fd: RawFd, at: u64, len: u32, flags: u32) -> i32 {
        #[cfg(target_endian = "little")]
        let (off_lo, off_hi, len_lo, len_hi) = (at as u32, (at >> 32) as u32, len, 0u32);
        #[cfg(target_endian = "big")]
        let (off_lo, off_hi, len_lo, len_hi) = ((at >> 32) as u32, at as u32, 0u32, len);
        retry(|| unsafe {
            libc::syscall(
                libc::SYS_arm_sync_file_range,
                fd,
                flags,
                off_lo,
                off_hi,
                len_lo,
                len_hi,
            )
        } as isize)
    }

    #[cfg(all(target_os = "android", target_arch = "x86"))]
    pub(in crate::queue) fn sync_range(fd: RawFd, at: u64, len: u32, flags: u32) -> i32 {
        let (off_lo, off_hi) = (at as u32, (at >> 32) as u32);
        retry(|| unsafe {
            libc::syscall(
                libc::SYS_sync_file_range,
                fd,
                off_lo,
                off_hi,
                len,
                0u32,
                flags,
            )
        } as isize)
    }

    #[cfg(all(target_os = "android", target_pointer_width = "64"))]
    pub(in crate::queue) fn sync_range(fd: RawFd, at: u64, len: u32, flags: u32) -> i32 {
        let (at, len) = (at as libc::off64_t, len as libc::off64_t);
        retry(|| unsafe { libc::syscall(libc::SYS_sync_file_range, fd, at, len, flags) } as isize)
    }

    /// Returns the error itself, as `posix_fadvise` does not set `errno`.
    pub(in crate::queue) fn fadvise(fd: RawFd, at: u64, len: u32, advice: i32) -> i32 {
        let (at, len) = (at.cast_signed(), i64::from(len));
        -unsafe { libc::posix_fadvise64(fd, at, len, advice) }
    }

    pub(in crate::queue) fn fsync(fd: RawFd, data_only: bool) -> i32 {
        retry(|| unsafe {
            if data_only {
                libc::fdatasync(fd)
            } else {
                libc::fsync(fd)
            }
        } as isize)
    }
}

#[cfg(kani)]
mod kani_proofs;
