//! `kqueue` poller for the readiness backend in `ready`, and the Apple syscalls it runs.
//!
//! Descriptors are watched with `EVFILT_READ` and `EVFILT_WRITE`, both `EV_CLEAR`, for
//! the edge triggers `epoll` gets from `EPOLLET`. A filter fires again only once its state
//! changed since it was taken, so a waiter list that stops short of `EAGAIN` waits for
//! new data, as on `epoll`. One `EVFILT_TIMER`, one-shot and rounded up to a millisecond,
//! is armed to the earliest deadline so the kqueue fd wakes for it. The tick's own kevent
//! timeout is exact. Wakers use `EVFILT_USER`, see `fds`.
//!
//! Linux-only operations are emulated with the closest call, or refused, as follows.
//!
//! - `RWF_NOWAIT` does not exist. A read or write at the position on a pipe or socket
//!   polls first, as `epoll` does on a kernel without `RWF_NOWAIT`.
//! - [`super::Op::Splice`] completes with `EOPNOTSUPP`.
//! - [`super::Op::Open2`] runs `openat(2)`. `BENEATH` maps to `O_RESOLVE_BENEATH`, whose
//!   escape error `ENOTCAPABLE` reads as Linux's `EXDEV`, and a system that ignores the
//!   flag gets `EOPNOTSUPP`, probed once. `NO_SYMLINKS` maps to `O_NOFOLLOW_ANY`.
//!   `NO_MAGICLINKS` holds already, Darwin has no magic links. `CACHED` completes with
//!   `EAGAIN`, never claiming a cached walk. `NO_XDEV` and `IN_ROOT` complete with
//!   `EOPNOTSUPP`. A mode without a create flag gets `EINVAL`, as `openat2` gives.
//! - [`super::Op::Statx`] runs `fstatat(2)`, or `fstat(2)` of `dir` for an empty path, and
//!   writes Linux's `struct statx` with the basic fields and the birth time. No mount id.
//! - [`super::Op::Fsync`] runs `F_FULLFSYNC`, which reaches the medium as Linux's `fsync`
//!   does and as std's `sync_all` and `sync_data` do here, for both `data_only` values.
//!   Plain `fsync(2)` where the file system refuses it.
//! - [`super::Op::SyncFileRange`] runs `fsync(2)` of the whole file, more than asked.
//! - [`super::Op::Fadvise`] takes Linux's advice numbers. `WILLNEED` runs `F_RDADVISE`,
//!   `SEQUENTIAL` and `NORMAL` turn read-ahead on with `F_RDAHEAD`, `RANDOM` turns it off.
//!   `DONTNEED` and `NOREUSE` do nothing. Others get `EINVAL`.
//! - [`super::Op::Fallocate`] runs `F_PREALLOCATE` for the part past the end, then
//!   `ftruncate(2)` to the new end. Holes inside the file are not filled.
//! - [`super::Op::Accept`] runs `accept(2)`, then sets `FD_CLOEXEC` and `O_NONBLOCK`. A
//!   `fork` racing it may inherit the descriptor.
//! - `MSG_NOSIGNAL` and `MSG_DONTWAIT` exist, so sends and receives match Linux.
//! - [`super::Op::FutexWait`] and [`super::Op::Post`] complete with `EOPNOTSUPP` as on
//!   `epoll`, and `register_files` is refused.
//!
//! Outside the queue, sockets, accepted connections and pipes get `FD_CLOEXEC` and
//! `O_NONBLOCK` after `socket(2)`, `accept(2)` or `pipe(2)`. An abstract Unix address
//! gets `EOPNOTSUPP`. Directories are listed with `getattrlistbulk(2)`. Control messages
//! use Darwin's 12-byte header and 4-byte alignment, and a `sockaddr` its family byte.
//! The driver's waker is a kqueue of its own with an `EVFILT_USER` event, and a stat
//! carries no mount id.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use rustix::event::kqueue::{self, EventFilter, EventFlags};
use rustix::io::Errno;

use super::ready::{EVENTS, Event};
use crate::error::IoError;

/// Ident of the deadline timer. Timers have their own ident space.
const TIMER: isize = 0;
/// Longest wait Darwin takes, 10^8 seconds as for `select(2)`. A longer one fails with
/// `EINVAL`, so waits clamp to it, still about three years.
const LONGEST: Duration = Duration::from_secs(100_000_000 - 1);

pub(super) struct Poll {
    kq: OwnedFd,
}

impl Poll {
    pub(super) fn new() -> Result<Poll, IoError> {
        let kq = kqueue::kqueue().map_err(IoError::Kernel)?;
        rustix::io::fcntl_setfd(&kq, rustix::io::FdFlags::CLOEXEC).map_err(IoError::Kernel)?;
        Ok(Poll { kq })
    }

    /// Arm for `at`, or disarm. Rounded up to whole milliseconds, which `rustix` passes
    /// exactly, at least one.
    pub(super) fn arm(&self, at: Option<Instant>) {
        let Some(at) = at else {
            let gone = kqueue::Event::new(
                EventFilter::Timer {
                    ident: TIMER,
                    timer: None,
                },
                EventFlags::DELETE,
                core::ptr::null_mut(),
            );
            // Not armed is fine.
            let _ = self.change(&[gone]);
            return;
        };
        let after = at.saturating_duration_since(Instant::now()).min(LONGEST);
        let millis = after
            .as_nanos()
            .div_ceil(1_000_000)
            .clamp(1, u64::MAX as u128);
        let timer = kqueue::Event::new(
            EventFilter::Timer {
                ident: TIMER,
                timer: Some(Duration::from_millis(millis as u64)),
            },
            EventFlags::ADD | EventFlags::ONESHOT,
            core::ptr::null_mut(),
        );
        // On failure the tick's own timeout still fires it.
        let _ = self.change(&[timer]);
    }

    pub(super) fn as_fd(&self) -> BorrowedFd<'_> {
        self.kq.as_fd()
    }

    /// Watch `fd` for both directions, `EV_CLEAR`. Fails only if neither filter takes.
    pub(super) fn add(&self, fd: RawFd) -> Result<(), Errno> {
        let flags = EventFlags::ADD | EventFlags::CLEAR | EventFlags::RECEIPT;
        let changes = [
            kqueue::Event::new(EventFilter::Read(fd), flags, core::ptr::null_mut()),
            kqueue::Event::new(EventFilter::Write(fd), flags, core::ptr::null_mut()),
        ];
        let [read, write] = self.receipts(&changes)?;
        match (read, write) {
            (Err(e), Err(_)) => Err(e),
            _ => Ok(()),
        }
    }

    /// Stop watching `fd`. Gone already is fine, a close drops its filters.
    pub(super) fn remove(&self, fd: RawFd) {
        let flags = EventFlags::DELETE | EventFlags::RECEIPT;
        let changes = [
            kqueue::Event::new(EventFilter::Read(fd), flags, core::ptr::null_mut()),
            kqueue::Event::new(EventFilter::Write(fd), flags, core::ptr::null_mut()),
        ];
        let _ = self.receipts(&changes);
    }

    /// Apply changes without waiting.
    fn change(&self, changes: &[kqueue::Event]) -> Result<(), Errno> {
        let mut none: [core::mem::MaybeUninit<kqueue::Event>; 0] = [];
        // SAFETY: the changes name descriptors the caller holds open, or stale numbers the
        // kernel refuses. A close removes a descriptor's filters, so none outlives it.
        unsafe { kqueue::kevent(&self.kq, changes, &mut none, Some(Duration::ZERO)) }?;
        Ok(())
    }

    /// Apply two `EV_RECEIPT` changes, each with its own outcome.
    fn receipts(&self, changes: &[kqueue::Event; 2]) -> Result<[Result<(), Errno>; 2], Errno> {
        let mut out = [core::mem::MaybeUninit::<kqueue::Event>::uninit(); 2];
        // SAFETY: as in `change`.
        let (got, _) =
            unsafe { kqueue::kevent(&self.kq, changes, &mut out, Some(Duration::ZERO)) }?;
        let mut each = [Ok(()); 2];
        for (slot, e) in each.iter_mut().zip(got.iter()) {
            // A receipt carries `EV_ERROR` with zero data for success.
            if e.data() != 0 {
                *slot = Err(Errno::from_raw_os_error(e.data() as i32));
            }
        }
        Ok(each)
    }

    /// Wait up to `timeout`, forever for `None`. Returns the events filled and whether the
    /// timer fired. Read and write of one descriptor come as two events.
    pub(super) fn wait(
        &self,
        timeout: Option<Duration>,
        out: &mut [Event; EVENTS],
    ) -> Result<(usize, bool), Errno> {
        let timeout = timeout.map(|d| d.min(LONGEST));
        let mut events = [core::mem::MaybeUninit::<kqueue::Event>::uninit(); EVENTS];
        // SAFETY: no changes, the kernel only fills `events`.
        let (got, _) = unsafe { kqueue::kevent(&self.kq, &[], &mut events, timeout) }?;
        let (mut n, mut timer) = (0, false);
        for e in got.iter() {
            let broken = e.flags().bits() & EV_ERROR != 0;
            let (fd, read, write) = match e.filter() {
                EventFilter::Read(fd) => (fd, true, broken),
                EventFilter::Write(fd) => (fd, broken, true),
                EventFilter::Timer { .. } => {
                    timer = true;
                    continue;
                }
                _ => continue,
            };
            let told = 0;
            out[n] = Event {
                fd,
                read,
                write,
                told,
            };
            n += 1;
        }
        Ok((n, timer))
    }

    /// The one-shot timer is gone once it fired.
    pub(super) fn expired(&self) -> bool {
        true
    }
}

/// `EV_ERROR`, which `rustix` keeps in the raw flags.
const EV_ERROR: u16 = libc::EV_ERROR;

/// Descriptors the driver makes that differ per target. The waker is an `EVFILT_USER`
/// event on a kqueue of its own, whose fd the driver polls for readable as it would an
/// eventfd. Wakes before a drain merge into one. Pipes get their flags after `pipe(2)`.
#[cfg(any(feature = "driver", test))]
#[cfg_attr(not(feature = "driver"), allow(dead_code))]
pub(crate) mod fds {
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::time::Duration;

    use rustix::event::kqueue::{self, EventFilter, EventFlags, UserFlags};
    use rustix::fs::OFlags;
    use rustix::io::{Errno, FdFlags};

    /// Ident of the wake event.
    const IDENT: isize = 1;

    fn user(flags: EventFlags, user_flags: UserFlags) -> kqueue::Event {
        let filter = EventFilter::User {
            ident: IDENT,
            flags: user_flags,
            user_flags: kqueue::UserDefinedFlags::new(0),
        };
        kqueue::Event::new(filter, flags, core::ptr::null_mut())
    }

    /// A fresh wake descriptor, readable once woken.
    pub(crate) fn waker() -> Result<OwnedFd, Errno> {
        let kq = kqueue::kqueue()?;
        rustix::io::fcntl_setfd(&kq, FdFlags::CLOEXEC)?;
        let add = user(EventFlags::ADD | EventFlags::CLEAR, UserFlags::empty());
        let mut none: [core::mem::MaybeUninit<kqueue::Event>; 0] = [];
        // SAFETY: a user event names no descriptor.
        unsafe { kqueue::kevent(&kq, &[add], &mut none, Some(Duration::ZERO)) }?;
        Ok(kq)
    }

    /// Wake whoever polls `fd`.
    pub(crate) fn wake(fd: BorrowedFd<'_>) {
        let fire = user(EventFlags::empty(), UserFlags::TRIGGER);
        let mut none: [core::mem::MaybeUninit<kqueue::Event>; 0] = [];
        // SAFETY: as in `waker`. A failure means the fd is gone, and so is its reader.
        let _ = unsafe { kqueue::kevent(fd, &[fire], &mut none, Some(Duration::ZERO)) };
    }

    /// Take a pending wake, so `fd` polls quiet until the next.
    pub(crate) fn drain(fd: BorrowedFd<'_>) {
        let mut sink = [core::mem::MaybeUninit::<kqueue::Event>::uninit(); 1];
        // SAFETY: as in `waker`.
        let _ = unsafe { kqueue::kevent(fd, &[], &mut sink, Some(Duration::ZERO)) };
    }

    /// A close-on-exec pipe, both ends non-blocking with `nonblock`. Read end first.
    pub(crate) fn pipe(nonblock: bool) -> Result<(OwnedFd, OwnedFd), Errno> {
        let (rx, tx) = rustix::pipe::pipe()?;
        for end in [&rx, &tx] {
            rustix::io::fcntl_setfd(end, FdFlags::CLOEXEC)?;
            if nonblock {
                rustix::fs::fcntl_setfl(end, OFlags::NONBLOCK)?;
            }
        }
        Ok((rx, tx))
    }

    /// Close-on-exec and non-blocking, as Linux sets at creation.
    #[cfg(test)]
    #[allow(clippy::panic)]
    fn flags(fd: &OwnedFd) {
        let set = rustix::io::fcntl_setfd(fd, FdFlags::CLOEXEC)
            .and_then(|()| rustix::io::ioctl_fionbio(fd, true));
        set.unwrap_or_else(|e| panic!("flags: {e}"));
    }

    /// A connected local pair, close-on-exec and non-blocking.
    #[cfg(test)]
    #[allow(clippy::panic)]
    pub(crate) fn socketpair(kind: rustix::net::SocketType) -> (OwnedFd, OwnedFd) {
        use rustix::net::{AddressFamily, SocketFlags};
        let made = rustix::net::socketpair(AddressFamily::UNIX, kind, SocketFlags::empty(), None);
        let (a, b) = made.unwrap_or_else(|e| panic!("socketpair: {e}"));
        flags(&a);
        flags(&b);
        (a, b)
    }

    /// A close-on-exec, non-blocking socket.
    #[cfg(test)]
    #[allow(clippy::panic)]
    pub(crate) fn socket(
        family: rustix::net::AddressFamily,
        kind: rustix::net::SocketType,
    ) -> OwnedFd {
        let made = rustix::net::socket(family, kind, None);
        let fd = made.unwrap_or_else(|e| panic!("socket: {e}"));
        flags(&fd);
        fd
    }
}

/// Apple syscalls of the readiness backend, as `ready::sys` returns them.
pub(super) mod sys {
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicU8, Ordering};

    use rustix::fs::{Mode, OFlags};
    use rustix::net::addr::SocketAddrStorage;

    use super::super::compat::{ResolveFlags, from_stat};
    use crate::queue::ready::sys::{mode_arg, path, ret, retry};
    use crate::queue::{CWD, Mem};

    // SAFETY for every call below: as in `ready::sys`, integers, raw fd numbers, memory
    // within a `Mem`'s length vouched for by its maker, or locals that outlive the call.

    /// `O_RESOLVE_BENEATH` from `<sys/fcntl.h>`, absent from `libc`.
    const O_RESOLVE_BENEATH: i32 = 0x1000;

    /// Linux's `POSIX_FADV_*` numbers.
    const FADV_NORMAL: i32 = 0;
    const FADV_RANDOM: i32 = 1;
    const FADV_SEQUENTIAL: i32 = 2;
    const FADV_WILLNEED: i32 = 3;
    const FADV_DONTNEED: i32 = 4;
    const FADV_NOREUSE: i32 = 5;

    /// No splice on Darwin.
    pub(in crate::queue) fn splice(_from: RawFd, _at: u64, _to: RawFd, _len: u32) -> i32 {
        -libc::EOPNOTSUPP
    }

    /// No `RWF_NOWAIT`, the caller polls first.
    pub(in crate::queue) fn nowait(_fd: RawFd, _m: Mem, _at: u64, _write: bool) -> i32 {
        -libc::EOPNOTSUPP
    }

    /// `F_PREALLOCATE` past the end, then the new size, as Linux's mode zero leaves it.
    pub(in crate::queue) fn fallocate(fd: RawFd, at: u64, len: u64) -> i32 {
        if len == 0 {
            return -libc::EINVAL;
        }
        let Some(end) = at.checked_add(len).filter(|e| *e <= i64::MAX as u64) else {
            return -libc::EFBIG;
        };
        let size = match size_of_fd(fd) {
            Ok(size) => size,
            Err(e) => return e,
        };
        if end <= size {
            return 0;
        }
        let mut store = libc::fstore_t {
            fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: (end - size) as libc::off_t,
            fst_bytesalloc: 0,
        };
        let mut r = preallocate(fd, &mut store);
        if r < 0 {
            // Contiguous space may be short where scattered space is not.
            store.fst_flags = libc::F_ALLOCATEALL;
            r = preallocate(fd, &mut store);
        }
        if r < 0 {
            return r;
        }
        retry(|| unsafe { libc::ftruncate(fd, end as libc::off_t) } as isize)
    }

    fn preallocate(fd: RawFd, store: &mut libc::fstore_t) -> i32 {
        let at: *mut libc::fstore_t = store;
        retry(|| unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, at) } as isize)
    }

    /// File size, or the negated errno.
    fn size_of_fd(fd: RawFd) -> Result<u64, i32> {
        let mut st = core::mem::MaybeUninit::<libc::stat>::uninit();
        let r = retry(|| unsafe { libc::fstat(fd, st.as_mut_ptr()) } as isize);
        if r < 0 {
            return Err(r);
        }
        // SAFETY: `fstat` succeeded and filled it.
        Ok(unsafe { st.assume_init() }.st_size.max(0) as u64)
    }

    /// `accept(2)`, then close-on-exec and non-blocking as `accept4` would set them.
    pub(in crate::queue) fn accept(
        fd: RawFd,
        peer: Option<(&mut SocketAddrStorage, &mut libc::socklen_t)>,
    ) -> i32 {
        let (name, len): (*mut libc::sockaddr, *mut libc::socklen_t) = match peer {
            Some((name, len)) => {
                *len = size_of::<SocketAddrStorage>() as libc::socklen_t;
                ((name as *mut SocketAddrStorage).cast(), len)
            }
            None => (core::ptr::null_mut(), core::ptr::null_mut()),
        };
        let got = retry(|| unsafe { libc::accept(fd, name, len) } as isize);
        if got < 0 {
            return got;
        }
        let set = cloexec_nonblock(got);
        if set < 0 {
            // A fresh descriptor nobody else knows.
            unsafe { libc::close(got) };
            return set;
        }
        got
    }

    /// Set `FD_CLOEXEC` and `O_NONBLOCK`. Zero or the negated errno.
    fn cloexec_nonblock(fd: RawFd) -> i32 {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return ret(-1);
        }
        let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
            return ret(-1);
        }
        0
    }

    /// Whether the kernel honors `O_RESOLVE_BENEATH`, probed once. Zero unknown, one yes,
    /// two no. An absolute path escapes any directory, so a kernel that honors the flag
    /// refuses `/` and one that ignores it opens it.
    static BENEATH: AtomicU8 = AtomicU8::new(0);

    fn beneath_honored() -> bool {
        match BENEATH.load(Ordering::Relaxed) {
            1 => return true,
            2 => return false,
            _ => {}
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | O_RESOLVE_BENEATH;
        let fd = unsafe { libc::openat(libc::AT_FDCWD, c"/".as_ptr(), flags) };
        let honored = fd < 0 && ret(-1) == -libc::ENOTCAPABLE;
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
        BENEATH.store(if honored { 1 } else { 2 }, Ordering::Relaxed);
        honored
    }

    /// `openat2(2)` by `openat(2)`, see the module doc for each resolve flag.
    pub(in crate::queue) fn open2(
        dir: RawFd,
        p: Mem,
        flags: OFlags,
        mode: Mode,
        resolve: ResolveFlags,
    ) -> i32 {
        if resolve.intersects(ResolveFlags::NO_XDEV | ResolveFlags::IN_ROOT) {
            return -libc::EOPNOTSUPP;
        }
        if resolve.contains(ResolveFlags::CACHED) {
            return -libc::EAGAIN;
        }
        if !mode.is_empty() && !flags.contains(OFlags::CREATE) {
            return -libc::EINVAL;
        }
        let mut oflags = flags.bits() as i32;
        if resolve.contains(ResolveFlags::BENEATH) {
            if !beneath_honored() {
                return -libc::EOPNOTSUPP;
            }
            oflags |= O_RESOLVE_BENEATH;
        }
        if resolve.contains(ResolveFlags::NO_SYMLINKS) {
            oflags |= libc::O_NOFOLLOW_ANY;
        }
        let mode = mode_arg(mode);
        match retry(|| unsafe { libc::openat(dir, path(p), oflags, mode) } as isize) {
            r if r == -libc::ENOTCAPABLE => -libc::EXDEV,
            r => r,
        }
    }

    /// `fstatat(2)` into a Linux `struct statx` at `out`, which holds `STATX_LEN` bytes.
    pub(in crate::queue) fn statx(dir: RawFd, p: Mem, out: Mem, follow: bool) -> i32 {
        let mut st = core::mem::MaybeUninit::<libc::stat>::uninit();
        let at = st.as_mut_ptr();
        let r = match (p.is_empty(), dir) {
            (true, CWD) => retry(|| unsafe { libc::stat(c".".as_ptr(), at) } as isize),
            (true, _) => retry(|| unsafe { libc::fstat(dir, at) } as isize),
            (false, _) => {
                let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
                retry(|| unsafe { libc::fstatat(dir, path(p), at, flags) } as isize)
            }
        };
        if r < 0 {
            return r;
        }
        // SAFETY: the stat succeeded and filled it.
        let st = unsafe { st.assume_init() };
        let sx = from_stat(&st);
        // SAFETY: `check_shape` made `out` at least `STATX_LEN`, a statx fits, unaligned.
        unsafe { core::ptr::write_unaligned(out.ptr().cast::<super::super::Statx>(), sx) };
        0
    }

    /// The whole file reaches the disk, more than the range asked.
    pub(in crate::queue) fn sync_range(fd: RawFd, _at: u64, _len: u32, _flags: u32) -> i32 {
        retry(|| unsafe { libc::fsync(fd) } as isize)
    }

    /// Linux's advice numbers onto Darwin's read-ahead controls.
    pub(in crate::queue) fn fadvise(fd: RawFd, at: u64, len: u32, advice: i32) -> i32 {
        match advice {
            FADV_WILLNEED => {
                let count = match len {
                    0 => match size_of_fd(fd) {
                        Ok(size) => size.saturating_sub(at),
                        Err(e) => return e,
                    },
                    n => u64::from(n),
                };
                let mut ra = libc::radvisory {
                    ra_offset: at.min(i64::MAX as u64) as libc::off_t,
                    ra_count: count.min(i32::MAX as u64) as libc::c_int,
                };
                let ra_ptr: *mut libc::radvisory = &mut ra;
                retry(|| unsafe { libc::fcntl(fd, libc::F_RDADVISE, ra_ptr) } as isize)
            }
            FADV_NORMAL | FADV_SEQUENTIAL => {
                retry(|| unsafe { libc::fcntl(fd, libc::F_RDAHEAD, 1) } as isize)
            }
            FADV_RANDOM => retry(|| unsafe { libc::fcntl(fd, libc::F_RDAHEAD, 0) } as isize),
            FADV_DONTNEED | FADV_NOREUSE => match size_of_fd(fd) {
                Ok(_) => 0,
                Err(e) => e,
            },
            _ => -libc::EINVAL,
        }
    }

    /// `F_FULLFSYNC`, plain `fsync(2)` where the file system has no full sync.
    pub(in crate::queue) fn fsync(fd: RawFd, _data_only: bool) -> i32 {
        match retry(|| unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } as isize) {
            r if r == -libc::ENOTSUP || r == -libc::EINVAL => {
                retry(|| unsafe { libc::fsync(fd) } as isize)
            }
            r => r,
        }
    }
}

#[cfg(test)]
mod tests;
