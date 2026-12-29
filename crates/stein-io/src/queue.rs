//! Completion queue over owned slots and caller-vouched memory. `io_uring` or `epoll` on
//! Linux, `epoll` on Android and on Linux arches without the ring (see [`Want::Uring`]),
//! `kqueue` on Apple targets.
//!
//! Every operation ends with exactly one completion without [`F_MORE`]. Its slot and
//! the memory it names belong to the kernel until that completion is taken.
//! Ring-only operations complete with `EOPNOTSUPP` on the readiness backends, `epoll` and
//! `kqueue`, which share one emulation of the ring. See the `kqueue` module for what
//! it emulates of the Linux-only ops.
//!
//! The queue owns the memory the kernel reads by address, its slot headers and ring pages,
//! in one mapping. Leaking a queue leaks that mapping with it, so the kernel never writes
//! freed memory. A drop whose drain times out leaks it on purpose.

use std::net::SocketAddr;
use std::os::fd::{BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// `RESOLVE_*` flags for [`Op::Open2`]. `rustix`'s on Linux and Android, this crate's own
/// with the same values on Apple targets, so name it by this path.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use rustix::fs::ResolveFlags;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use stein_arena::{Bump, Grow};

use crate::error::IoError;
use crate::fd_table::FdTable;
use crate::pinned::Pinned;

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
compile_error!("stein-io runs on Linux, Android and Apple targets");

#[cfg(target_vendor = "apple")]
mod compat;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod epoll;
mod hold;
#[cfg(target_vendor = "apple")]
mod kqueue;
mod ready;
mod slot;
#[cfg(uring)]
mod uring;

#[cfg(target_vendor = "apple")]
pub use compat::{ResolveFlags, Statx, StatxTimestamp};
#[cfg(any(target_os = "linux", target_os = "android"))]
use epoll as poller;
#[cfg(target_vendor = "apple")]
use kqueue as poller;
#[cfg(any(feature = "driver", test))]
pub(crate) use poller::fds;
/// `struct statx` as [`statx_of`] reads it. `rustix`'s on Linux and Android, this crate's
/// own with the same layout on Apple targets, so name them by this path.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use rustix::fs::{Statx, StatxTimestamp};
pub use slot::Owned;
#[cfg(feature = "driver")]
pub(crate) use slot::refused;

use hold::Holds;
use slot::{Ahead, Behind, Member, PushMode, Side, Slot, State, Timer, Watch};

/// No slot, end of a list.
pub(crate) const NONE: u32 = u32::MAX;
/// Slots a queue may hold. An index leaves the top bit clear for the ring's cancel tag.
const MAX_SLOTS: u32 = 1 << 31;
/// Offset meaning the descriptor's own position.
pub const POSITION: u64 = u64::MAX;
/// Dir fd for paths relative to the working directory. `AT_FDCWD`, -100 on Linux and -2
/// on Apple targets.
pub const CWD: RawFd = libc::AT_FDCWD;
/// Regions a queue holds at once, see [`Queue::register`].
pub const REGIONS: usize = 16;
/// Provided buffer groups a queue holds at once, see [`Queue::add_group`].
pub const GROUPS: usize = 64;
/// More completions follow for the same operation.
pub const F_MORE: u32 = 1 << 1;
/// Took a provided buffer, index in the top 16 bits.
pub const F_BUFFER: u32 = 1 << 0;
/// A value posted by [`Op::Post`]. Not a kernel flag, clear of kernel bits.
pub const F_POSTED: u32 = 1 << 15;
/// Longest data length of one [`Op::Read`], [`Op::Write`], [`Op::Recv`] or [`Op::RecvAll`],
/// the kernel's `MAX_RW_COUNT`. Longer ones are refused, so every result fits an `i32`.
pub const MAX_RW_COUNT: u32 = 0x7fff_f000;
/// Longest wait, about 136 years. Longer timeouts and ticks wait this long.
const FOREVER: Duration = Duration::from_secs(u32::MAX as u64);

/// The descriptor an operation works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fd {
    /// A descriptor number the caller keeps open until the operation's final completion.
    Raw(RawFd),
    /// Index into the [`Queue::register_files`] table.
    Fixed(u32),
}

/// Memory an operation reads or writes. Made only by [`Queue::mem`] or [`Mem::raw`].
///
/// One from [`Queue::mem`] carries its region's stamp, and a push names it only while that
/// region is still registered with the same queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mem {
    ptr: *mut u8,
    len: u32,
    /// Registered buffer index, or `u16::MAX`.
    fixed: u16,
    /// Region stamp in the high bits, region index in the low byte. Zero for [`Mem::raw`].
    tag: u64,
}

/// Region stamps, unique for the process's life so no stale `Mem` matches a new region.
static STAMPS: AtomicU64 = AtomicU64::new(1);

impl Mem {
    /// No memory. For an unused [`Op::SendMsg`] control or an empty path.
    pub const EMPTY: Mem = Mem {
        ptr: core::ptr::null_mut(),
        len: 0,
        fixed: u16::MAX,
        tag: 0,
    };

    /// # Safety
    ///
    /// The `len` bytes at `ptr` stay valid until every operation naming them has
    /// its final completion taken, forever if the queue drops before that. Memory handed
    /// to [`Queue::provide`] counts as named until a completion hands its buffer back, or
    /// if its group is removed first, until every op that took from the group ended. No
    /// conflicting access meanwhile, and none by the queue either, so no op in flight
    /// writes bytes a path op names when it is pushed, as the push reads the path's end.
    pub unsafe fn raw(ptr: *mut u8, len: usize) -> Mem {
        Mem {
            ptr,
            len: len.min(u32::MAX as usize) as u32,
            fixed: u16::MAX,
            tag: 0,
        }
    }

    /// Address of the first byte.
    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Length in bytes, at most `u32::MAX`.
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The registered buffer index of a fixed region's memory, which reads and writes on
    /// the ring use.
    pub fn fixed(&self) -> Option<u16> {
        (self.fixed != u16::MAX).then_some(self.fixed)
    }

    /// `len` bytes from `at`, clamped.
    pub fn part(self, at: usize, len: usize) -> Mem {
        let at = at.min(self.len as usize);
        let len = len.min(self.len as usize - at);
        Mem {
            ptr: self.ptr.wrapping_add(at),
            len: len as u32,
            fixed: self.fixed,
            tag: self.tag,
        }
    }
}

/// Caller memory handed over once, by [`Queue::register`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region(pub u16);

/// A provided buffer ring from [`Queue::add_group`]. The kernel's buffer group id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group(pub u16);

/// Slot and generation of an operation in flight. Stale keys name nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key(pub u64);

impl Key {
    fn new(slot: u32, generation: u32) -> Key {
        Key(((generation as u64) << 32) | slot as u64)
    }

    /// The slot, in the low 32 bits.
    pub fn slot(self) -> u32 {
        self.0 as u32
    }

    /// The slot's generation when the push took it, in the high 32 bits.
    pub fn generation(self) -> u32 {
        (self.0 >> 32) as u32
    }
}

/// One completion, as [`Queue::pop`] and [`Queue::reap`] hand it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cqe {
    /// The tag the push gave, or a posted value, see [`Cqe::is_posted`].
    pub user: u64,
    /// Bytes moved, a descriptor, or negated errno.
    pub res: i32,
    /// [`F_MORE`], [`F_BUFFER`] with the buffer index, and [`F_POSTED`].
    pub flags: u32,
    /// Peer of [`Op::RecvFrom`] or one-shot [`Op::Accept`], if an internet address.
    pub addr: Option<SocketAddr>,
}

impl Cqe {
    /// All zeros, to fill an array [`Queue::reap`] writes into.
    pub const EMPTY: Cqe = Cqe {
        user: 0,
        res: 0,
        flags: 0,
        addr: None,
    };
}

impl Cqe {
    /// More completions follow for the same operation, which still holds its slot.
    pub fn more(&self) -> bool {
        self.flags & F_MORE != 0
    }

    /// Provided buffer index taken.
    pub fn buffer(&self) -> Option<u16> {
        (self.flags & F_BUFFER != 0).then_some((self.flags >> 16) as u16)
    }

    /// A posted value, carried in `user`.
    pub fn is_posted(&self) -> bool {
        self.flags & F_POSTED != 0
    }

    /// `res` as a count or descriptor, or its error.
    pub fn result(&self) -> Result<u32, Errno> {
        match self.res {
            raw if raw < 0 => Err(raw
                .checked_neg()
                .filter(|code| (1..4096).contains(code))
                .map_or(Errno::IO, Errno::from_raw_os_error)),
            raw => Ok(raw as u32),
        }
    }
}

/// A descriptor a [`Op::Close`] owns. Made only by [`Queue::close`], from an [`OwnedFd`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closing(RawFd);

impl Closing {
    /// The number being closed, for logs and bookkeeping. The queue still owns it.
    pub fn raw(&self) -> RawFd {
        self.0
    }
}

/// A socket option for [`Op::SetSockOpt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockOpt {
    level: u32,
    name: u32,
    value: Mem,
}

impl SockOpt {
    /// Option `name` at `SOL_*` level `level`, set to the bytes of `value`.
    ///
    /// # Safety
    ///
    /// Some options hold addresses, `SO_ATTACH_FILTER` and `XDP_UMEM_REG` say. Each one in
    /// `value` must be good for all the kernel does with it, and for as long.
    pub unsafe fn new(level: u32, name: u32, value: Mem) -> SockOpt {
        SockOpt { level, name, value }
    }
}

/// A ring an [`Op::Post`] posts to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingFd(RawFd);

impl RingFd {
    /// # Safety
    ///
    /// Until the final completion of every op naming it, `fd` is not an `io_uring` other
    /// than one a [`Queue`] of this crate reaps. Any other reads the value as one of its
    /// own completions, a forged one, and may free memory by it. The number is looked up
    /// when the op starts, behind a [`Queue::link`] later than the push, so keep it open.
    pub unsafe fn raw(fd: RawFd) -> RingFd {
        RingFd(fd)
    }
}

/// An operation, copied into its slot.
///
/// No ordering between operations on one descriptor on the ring. Keep one
/// receive and one send in flight per stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Op {
    /// Completes with zero.
    Nop,
    /// Read at `at`, or the position for [`POSITION`]. A descriptor that cannot seek, a
    /// pipe say, ignores `at` and reads what the stream holds. A socket refuses any `at` but
    /// zero and [`POSITION`] with `ESPIPE`. Every backend does the same.
    Read {
        /// The file.
        fd: Fd,
        /// Where the bytes land. The result counts the bytes read, zero at the end.
        mem: Mem,
        /// File offset, or [`POSITION`].
        at: u64,
    },
    /// Write `mem` at `at`, or the position for [`POSITION`]. Completes with the bytes
    /// written, which may be fewer. A descriptor that cannot seek takes `at` as
    /// [`Op::Read`] does. A blocking terminal with little room holds up the loop.
    Write {
        /// The file.
        fd: Fd,
        /// The bytes to write.
        mem: Mem,
        /// File offset, or [`POSITION`].
        at: u64,
    },
    /// Receive what is there into `mem`, up to its length. Zero is the end of the stream.
    Recv {
        /// The socket.
        fd: Fd,
        /// Where the bytes land.
        mem: Mem,
    },
    /// Multishot into buffers of `group`.
    RecvMulti {
        /// The socket.
        fd: Fd,
        /// The provided ring each receive takes a buffer from, see [`Cqe::buffer`].
        group: Group,
    },
    /// Send what fits, completing with the count sent. Linked to the next by
    /// [`Queue::link`], all of it. No `SIGPIPE`.
    Send {
        /// The socket.
        fd: Fd,
        /// The bytes to send.
        mem: Mem,
    },
    /// Send one datagram to `to`. No `SIGPIPE`.
    SendTo {
        /// The socket.
        fd: Fd,
        /// The datagram.
        mem: Mem,
        /// Where it goes.
        to: SocketAddr,
    },
    /// Source comes back in [`Cqe::addr`].
    RecvFrom {
        /// The socket.
        fd: Fd,
        /// Where the datagram lands, cut to its length.
        mem: Mem,
    },
    /// Fill all of `mem` from a stream, or up to its end. One completion. A cancel tells
    /// how much landed. `epoll` that cannot watch the socket, for want of memory say, does
    /// not. It fails with that error, and the stream has lost its place.
    RecvAll {
        /// The socket.
        fd: Fd,
        /// Where the bytes land.
        mem: Mem,
    },
    /// Multishot into buffers of `group`, laid out as `io_uring_recvmsg_out`.
    /// Header, name room if `name`, `control` bytes, payload. Result covers all of it.
    /// An empty datagram is delivered and ends it, as the kernel cannot tell it from the
    /// end of a stream.
    /// A push whose header, name room and `control` pass an `i32` count is refused with
    /// [`IoError::ControlTooLong`].
    RecvMsgMulti {
        /// The socket.
        fd: Fd,
        /// The provided ring each receive takes a buffer from, see [`Cqe::buffer`].
        group: Group,
        /// Leave [`ADDR_LEN`] bytes of room for the sender's address after the header.
        name: bool,
        /// Bytes of room for control messages, [`crate::msg::CONTROL_ROOM`] in the
        /// driver's layout.
        control: u32,
    },
    /// Send with encoded control messages, to `to` or the connected peer. No `SIGPIPE`.
    SendMsg {
        /// The socket.
        fd: Fd,
        /// The bytes to send.
        mem: Mem,
        /// Control messages as [`crate::msg::encode`] writes them, or [`Mem::EMPTY`].
        /// [`Queue::push_control`] fills it from a copy in the slot.
        control: Mem,
        /// The destination, `None` for a connected socket.
        to: Option<SocketAddr>,
    },
    /// Non-blocking, close-on-exec. Result is the caller's new descriptor. One-shot
    /// fills [`Cqe::addr`]. On `epoll` a listener others accept on too must not block, or a
    /// connection they took first holds up the loop until the next.
    Accept {
        /// The listening socket.
        fd: Fd,
        /// One completion per connection until cancelled or failed.
        multi: bool,
    },
    /// Connect a socket to `to`. Completes with zero once connected.
    Connect {
        /// The socket.
        fd: Fd,
        /// The peer.
        to: SocketAddr,
    },
    /// Wait for `POLL*` `events`. Result is what fired.
    Poll {
        /// The descriptor to watch.
        fd: Fd,
        /// `POLLIN`, `POLLOUT` and the like, as `poll(2)` takes them.
        events: u32,
        /// One completion per readiness until cancelled. `epoll` and `kqueue` may tell
        /// what was told before again, when only the other direction changed.
        multi: bool,
    },
    /// `path` is NUL terminated.
    Open {
        /// Directory a relative `path` resolves against, or [`CWD`].
        dir: RawFd,
        /// The path, NUL terminated.
        path: Mem,
        /// `O_*` flags.
        flags: OFlags,
        /// Permission bits for a file `flags` create.
        mode: Mode,
    },
    /// `openat2(2)`, `path` NUL terminated. `mode` stays empty unless `flags` create.
    Open2 {
        /// Directory a relative `path` resolves against, or [`CWD`].
        dir: RawFd,
        /// The path, NUL terminated.
        path: Mem,
        /// `O_*` flags.
        flags: OFlags,
        /// Permission bits for a file `flags` create.
        mode: Mode,
        /// How the path may resolve, `RESOLVE_*`.
        resolve: ResolveFlags,
    },
    /// Writes a `struct statx` to `out`, see [`statx_of`]. Empty path means `dir` itself.
    /// A symlink at the end of `path` is stated itself unless `follow`. Asks [`STATX_MASK`].
    Statx {
        /// Directory a relative `path` resolves against, or the descriptor stated for an
        /// empty one.
        dir: RawFd,
        /// The path, NUL terminated, or empty.
        path: Mem,
        /// At least [`STATX_LEN`] bytes the result lands in.
        out: Mem,
        /// Follow a symlink at the end of `path`.
        follow: bool,
    },
    /// `renameat(2)` of `from` to `to`, both NUL terminated.
    Rename {
        /// Directory a relative `from` resolves against, or [`CWD`].
        from_dir: RawFd,
        /// The old path.
        from: Mem,
        /// Directory a relative `to` resolves against, or [`CWD`].
        to_dir: RawFd,
        /// The new path.
        to: Mem,
    },
    /// `unlinkat(2)` of a NUL terminated path.
    Unlink {
        /// Directory a relative `path` resolves against, or [`CWD`].
        dir: RawFd,
        /// The path, NUL terminated.
        path: Mem,
        /// Remove an empty directory rather than a file.
        rmdir: bool,
    },
    /// `mkdirat(2)`, `path` NUL terminated. Needs kernel 5.15 on the ring.
    Mkdir {
        /// Directory a relative `path` resolves against, or [`CWD`].
        dir: RawFd,
        /// The path, NUL terminated.
        path: Mem,
        /// Permission bits of the new directory.
        mode: Mode,
    },
    /// Pushed by [`Queue::close`] only.
    Close {
        /// The descriptor the queue owns and closes.
        fd: Closing,
    },
    /// `fsync(2)`, or `fdatasync(2)` with `data_only`.
    Fsync {
        /// The file.
        fd: Fd,
        /// Sync the data and only the metadata needed to read it back.
        data_only: bool,
    },
    /// `sync_file_range(2)` of `len` bytes at `at`, `SYNC_FILE_RANGE_*` `flags`.
    SyncFileRange {
        /// The file.
        fd: Fd,
        /// Start of the range.
        at: u64,
        /// Length of the range, zero meaning to the end.
        len: u32,
        /// `SYNC_FILE_RANGE_*` bits.
        flags: u32,
    },
    /// `posix_fadvise(2)` of `len` bytes at `at`, zero meaning to the end.
    Fadvise {
        /// The file.
        fd: Fd,
        /// Start of the range.
        at: u64,
        /// Length of the range, zero meaning to the end.
        len: u32,
        /// `POSIX_FADV_*` advice.
        advice: i32,
    },
    /// `fallocate(2)` of `len` bytes at `at`, growing the file if it ends before.
    Fallocate {
        /// The file.
        fd: Fd,
        /// Start of the range.
        at: u64,
        /// Length of the range.
        len: u64,
    },
    /// Needs kernel 6.9 on the ring.
    Truncate {
        /// The file.
        fd: Fd,
        /// Its new length.
        len: u64,
    },
    /// Up to `len` bytes, one side a pipe. Short moves are not resubmitted. On
    /// `epoll` an empty `from` gives `EAGAIN` and a full `to` is waited on.
    Splice {
        /// Where the bytes come from.
        from: Fd,
        /// Offset in `from`, or [`POSITION`]. Must be [`POSITION`] for a pipe.
        at: u64,
        /// Where the bytes go.
        to: Fd,
        /// Most bytes to move.
        len: u32,
    },
    /// `setsockopt(2)`.
    SetSockOpt {
        /// The socket.
        fd: Fd,
        /// The option and its value.
        opt: SockOpt,
    },
    /// Completes with `ETIME`. A [`Queue::link`] after it holds, so the next waits that long.
    /// Before kernel 5.17 the ring cancels the next instead.
    Timeout {
        /// How long to wait. Anything past about 136 years waits that long.
        after: Duration,
    },
    /// Private futex wait on the `u32` at `word`. Ring only.
    FutexWait {
        /// Four aligned bytes holding the futex word.
        word: Mem,
        /// Wait only while the word holds this value.
        value: u32,
    },
    /// Post `value` to another ring's completion queue with [`F_POSTED`]. Ring only, the
    /// readiness backends complete it with `EOPNOTSUPP`.
    ///
    /// The ring gets a completion with `user_data` set to `value`, `res` to `i32::MIN` and
    /// no flags, which a queue of this crate reads as a posted value, see
    /// [`Cqe::is_posted`]. A number that is closed fails with `EBADF`, one that names
    /// something other than a ring with `EBADFD`. The driver posts only to a ring it
    /// adopted, see `Io::peer`.
    Post {
        /// The other ring.
        ring: RingFd,
        /// What its [`Cqe::user`] carries.
        value: u64,
    },
}

/// The backend a queue runs on. Every variant exists on every target, one a target lacks
/// fails to start. More backends may come, so a match needs a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
    /// Readiness, emulating completion. Linux.
    Epoll,
    /// Linux on an arch the ring is built for, see [`Want::Uring`].
    Uring,
    /// Readiness, emulating completion. Apple targets.
    Kqueue,
}

impl Backend {
    /// This target's readiness backend.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const READINESS: Backend = Backend::Epoll;
    /// This target's readiness backend.
    #[cfg(target_vendor = "apple")]
    pub const READINESS: Backend = Backend::Kqueue;
}

/// How a ring was set up. A newer kernel feature may add a setup, so a match needs a
/// wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RingFlags {
    /// Not a ring.
    None,
    /// `SINGLE_ISSUER` and `DEFER_TASKRUN`. Kernel 6.1.
    Deferred,
    /// `COOP_TASKRUN` only. Kernel 5.19.
    Coop,
    /// Only a larger completion queue.
    Plain,
}

/// The backend [`Queue::new`] asks for. Grows with [`Backend`], so a match needs a
/// wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Want {
    /// The ring, else `epoll`. `kqueue` on Apple targets.
    Any,
    /// `io_uring` only, Linux on x86_64, aarch64, riscv64, loongarch64 and powerpc64, the
    /// arches the `io-uring` crate has bindings for, or any arch built with
    /// `--cfg=io_uring_skip_arch_check`. Other Linux builds have no ring and refuse it with
    /// `ENOSYS`, as a kernel without `io_uring` does, so [`Want::Any`] starts `epoll` there.
    Uring,
    /// `epoll` only, Linux and Android.
    Epoll,
    /// `kqueue` only, Apple targets.
    Kqueue,
}

impl Want {
    /// This target's readiness backend, see [`Backend::READINESS`].
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const READINESS: Want = Want::Epoll;
    /// This target's readiness backend, see [`Backend::READINESS`].
    #[cfg(target_vendor = "apple")]
    pub const READINESS: Want = Want::Kqueue;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// How [`Queue::new`] starts a queue. Made by [`Setup::new`] or [`Setup::default`].
#[non_exhaustive]
pub struct Setup {
    /// The backend to start.
    pub want: Want,
    /// Only the creating thread submits and waits. Falls back on older kernels,
    /// see [`Queue::ring_flags`].
    pub single_issuer: bool,
    /// Registered buffer slots for fixed regions.
    pub fixed_buffers: u16,
    /// Every positioned read runs in the kernel's workers (`IOSQE_ASYNC`). A buffered read
    /// that misses the page cache otherwise waits out the disk inside the submitter's
    /// `io_uring_enter`, past its timeout and any wake. Costs a wake and a context switch
    /// per read, so one that hits the page cache runs 4-5 times slower, see
    /// [`Queue::push_punted`] to pick per read instead. No effect on `epoll`.
    pub punt_reads: bool,
}

impl Setup {
    /// `want` with every other knob off. Set the others on the result, its fields are public.
    pub const fn new(want: Want) -> Setup {
        Setup {
            want,
            single_issuer: false,
            fixed_buffers: 0,
            punt_reads: false,
        }
    }
}

impl Default for Setup {
    /// [`Setup::new`] of [`Want::Any`].
    fn default() -> Setup {
        Setup::new(Want::Any)
    }
}

/// A failed start, returning the store.
#[non_exhaustive]
pub struct Refused {
    /// The store the queue was to run on, to try again with.
    pub store: Owned,
    /// Why it did not start.
    pub error: IoError,
}

impl core::fmt::Debug for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Refused({})", self.error)
    }
}

/// A close that never reached the queue, returning the descriptor.
#[derive(Debug)]
#[non_exhaustive]
pub struct CloseRefused {
    /// The descriptor, still open and the caller's again.
    pub fd: OwnedFd,
    /// Why the close was not queued.
    pub error: IoError,
}

#[derive(Clone, Copy, Debug)]
struct RegionEntry {
    base: *mut u8,
    len: usize,
    fixed: u16,
    /// What a [`Mem`] of this region carries.
    tag: u64,
}

#[derive(Clone, Copy, Debug)]
struct GroupEntry {
    ring: *mut BufRingEntry,
    entries: u16,
    tail: u16,
    /// Next entry `epoll` takes, as the kernel's head. Unused on the ring.
    head: u16,
    /// Removed, kept until its ops end since they may still hold its buffers.
    removed: bool,
}

/// One entry of a provided buffer ring, `struct io_uring_buf`. The same layout on every
/// target, the readiness backends read it as the ring would. Written field by field so no
/// reference covers the tail the kernel reads in the first entry.
#[repr(C)]
pub struct BufRingEntry {
    addr: u64,
    len: u32,
    bid: u16,
    /// The ring's tail in the first entry.
    resv: u16,
}

const _: () = assert!(size_of::<BufRingEntry>() == RING_ENTRY);

/// Where the ring's [`Queue::link`] chain stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chain {
    /// The last entry carries no `IO_LINK`.
    Closed,
    /// The last entry carries `IO_LINK`, the next push joins.
    Open,
    /// As `Open`, but the member it waited for never came. A nop ends it before any other
    /// entry goes in, and a push it cannot precede is refused.
    Broken,
}

// One per queue.
#[allow(clippy::large_enum_variant)]
enum Engine {
    #[cfg(uring)]
    Uring(uring::Ring),
    Ready(poller::Poll),
}

/// A completion queue over owned slots, see the module docs.
pub struct Queue {
    /// Dropped first. A dup of the ring fd, from `Io::mailbox` or a clone of
    /// [`Queue::as_fd`], keeps the kernel context alive past it, so the order alone proves
    /// nothing. What does is the drain in the drop. Once it succeeds nothing is in flight,
    /// and safe code cannot submit to a ring whose queue is gone, so the kernel never
    /// touches `kernel` again. A drain that timed out leaks that mapping.
    engine: Engine,
    /// The mapping `sides` and `rings` view. Forgotten once a drain timed out.
    kernel: Option<Bump>,
    /// Headers the kernel reads and writes by address, one per slot. Zero until an op
    /// writes its own.
    sides: Pinned<Side>,
    /// Provided buffer ring pages, see [`Queue::add_ring`].
    rings: Pinned<u8>,
    /// Slots used so far, see [`Queue::fresh_slot`].
    slots: Grow<Slot>,
    /// The sizes asked for. `store.ops` is the most slots, as `slots.capacity()` is rounded
    /// up to pages.
    store: Owned,
    /// Readiness state per fd number, grown for higher ones, see [`Owned::new`]. Empty on
    /// the ring.
    watches: FdTable<Watch>,
    /// Head of the list of used slots that are free again.
    free: u32,
    live: u32,
    /// Slots whose generation ran out, never reused so no stale key names a new op.
    retired: u32,
    /// Readiness completions, oldest first.
    done: slot::List,
    /// Multishot ops to retry. An edge may have had more data than they took.
    retry: slot::List,
    /// Min-heap of the pending readiness timeouts, with room for one a slot, none on the
    /// ring. The slots know their place in it.
    timer_heap: Vec<Timer>,
    regions: [Option<RegionEntry>; REGIONS],
    groups: Groups,
    /// Drained by [`Queue::into_store`] or abandoned, the drop does not drain again.
    taken: bool,
    /// See [`Queue::link`].
    link: bool,
    chain: Chain,
    /// Pushes that may join a chain, wrapping. Lets the driver see a call that pushed none.
    pushes: u32,
    /// Slots waiting behind an open chain, or cancels to ask again, see [`Behind`].
    behind: u32,
    /// An op in flight may name a path in a region, see [`Queue::region_paths_clear`].
    region_paths: bool,
    /// Slot of the open chain's last member, ring only.
    #[cfg_attr(not(uring), allow(dead_code))]
    chain_tail: u32,
    /// Ring pages handed to groups.
    ring_pages: usize,
    /// In [`Queue::quiesce`], descriptors of discarded completions get closed.
    draining: bool,
}

// Only the cursor in `kernel` is a `Cell`, and nothing reads or moves it after the start.
impl core::panic::RefUnwindSafe for Queue {}

impl Queue {
    /// Start a queue and reserve the tables `store` asks for. Slots and what the kernel
    /// reads of them take memory on first use, and so do the watches of a readiness backend.
    ///
    /// Refuses more slots than a key can name, and tables that cannot be reserved, with
    /// `ENOMEM` for a size past the address space. The store comes back with the error.
    /// A start does not prove the memory is there, a shortage shows at the push that first
    /// needs it.
    pub fn new(store: Owned, setup: Setup) -> Result<Queue, Refused> {
        let ops = store.ops;
        if ops == 0 || ops > MAX_SLOTS as usize {
            return Err(Refused {
                store,
                error: IoError::TooManySlots(ops),
            });
        }
        let engine = match start(&setup, ops as u32) {
            Ok(engine) => engine,
            Err(error) => return Err(Refused { store, error }),
        };
        let tables = match slot::reserve(&store, matches!(engine, Engine::Ready(_))) {
            Ok(tables) => tables,
            Err(error) => return Err(Refused { store, error }),
        };
        Ok(Queue {
            engine,
            kernel: Some(tables.kernel.map),
            sides: tables.kernel.sides,
            rings: tables.kernel.rings,
            slots: tables.slots,
            store,
            watches: tables.watches,
            free: NONE,
            live: 0,
            retired: 0,
            done: slot::List::EMPTY,
            retry: slot::List::EMPTY,
            timer_heap: tables.timer_heap,
            regions: [None; REGIONS],
            groups: Groups {
                entry: [None; GROUPS],
                ops: [0; GROUPS],
                holds: core::array::from_fn(|_| Holds::new()),
            },
            taken: false,
            link: false,
            chain: Chain::Closed,
            pushes: 0,
            behind: 0,
            region_paths: false,
            chain_tail: NONE,
            ring_pages: 0,
            draining: false,
        })
    }

    /// The backend this queue started on.
    pub fn backend(&self) -> Backend {
        match self.engine {
            #[cfg(uring)]
            Engine::Uring(_) => Backend::Uring,
            Engine::Ready(_) => Backend::READINESS,
        }
    }

    /// [`RingFlags::None`] on the readiness backends.
    pub fn ring_flags(&self) -> RingFlags {
        match &self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.flags,
            Engine::Ready(_) => RingFlags::None,
        }
    }

    /// Readable when [`Queue::tick`] has work. On the readiness backends timeouts are not behind it,
    /// see [`Queue::next_deadline`]. Call [`Queue::submit`] before waiting on it, which also
    /// makes it readable for completions that are already waiting.
    ///
    /// On the ring this is the ring fd. Whoever holds a dup of it can post any completion
    /// with `MSG_RING` from raw `io_uring` code, a forged final one included, which would
    /// free a slot the kernel still uses. Safe code of this crate posts only with
    /// [`F_POSTED`], so hand a dup only to code you trust as much as this queue.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        match &self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.as_fd(),
            Engine::Ready(p) => p.as_fd(),
        }
    }

    /// Operations pushed whose final completion was not taken yet.
    pub fn in_flight(&self) -> usize {
        self.live as usize
    }

    /// Slots free for a push, retired ones not counted.
    pub fn room(&mut self) -> usize {
        self.store.ops - self.live as usize - self.retired as usize
    }

    /// Slots that served their 2^32 operations and are gone for good, as a reuse would
    /// let a [`Key`] that old name a new operation. Not counted in [`Queue::room`], and
    /// only a new queue gets them back.
    pub fn retired_slots(&self) -> usize {
        self.retired as usize
    }

    /// Presize the readiness watch table for descriptors below `n`, which also lets a queue
    /// made without one wait on descriptors. No-op on the ring.
    pub fn reserve_fds(&mut self, n: usize) {
        if matches!(self.engine, Engine::Ready(_)) && self.watches.len() < n {
            self.watches.cover_or_abort(n);
        }
    }

    /// Queue an operation tagged `user`. On the ring nothing is submitted until
    /// [`Queue::submit`] or [`Queue::tick`]. On the readiness backends file ops run here.
    #[inline]
    pub fn push(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        // The hot kinds go field by field. A whole op goes through memory, and a wide copy
        // right behind its narrow stores stalls.
        match op {
            Op::Nop => self.push_nop(user),
            Op::Read { fd, mem, at } => self.push_read(fd, mem, at, user),
            Op::Write { fd, mem, at } => self.push_write(fd, mem, at, user),
            Op::Recv { fd, mem } => self.push_recv(fd, mem, user),
            Op::Send { fd, mem } => self.push_send(fd, mem, user),
            _ => self.push_any(op, user),
        }
    }

    #[inline(never)]
    fn push_nop(&mut self, user: u64) -> Result<Key, IoError> {
        self.push_hot(Op::Nop, user)
    }

    #[inline(never)]
    fn push_read(&mut self, fd: Fd, mem: Mem, at: u64, user: u64) -> Result<Key, IoError> {
        self.push_hot(Op::Read { fd, mem, at }, user)
    }

    #[inline(never)]
    fn push_write(&mut self, fd: Fd, mem: Mem, at: u64, user: u64) -> Result<Key, IoError> {
        self.push_hot(Op::Write { fd, mem, at }, user)
    }

    #[inline(never)]
    fn push_recv(&mut self, fd: Fd, mem: Mem, user: u64) -> Result<Key, IoError> {
        self.push_hot(Op::Recv { fd, mem }, user)
    }

    #[inline(never)]
    fn push_send(&mut self, fd: Fd, mem: Mem, user: u64) -> Result<Key, IoError> {
        self.push_hot(Op::Send { fd, mem }, user)
    }

    /// [`Queue::push`] of any kind, the whole op through memory.
    #[inline(never)]
    fn push_any(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        self.push_with(op, user, None, false, PushMode::Normal)
    }

    /// [`Queue::push`] of an entry the kernel hands to a worker from the start
    /// (`IOSQE_ASYNC`) instead of trying it inline first. For an op expected to block, a
    /// buffered read that misses the page cache say, so the submitter's `io_uring_enter`
    /// does not wait it out. A hot op costs a wake and a context switch more this way, so
    /// push one that will likely complete at once with [`Queue::push`]. Joins a
    /// [`Queue::link`] chain as a push does. No effect on `epoll`.
    pub fn push_punted(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        self.push_with(op, user, None, false, PushMode::Punted)
    }

    /// [`Queue::push`] of a non-blocking read (`RWF_NOWAIT`), completing inline when pages
    /// are resident or failing with `EAGAIN` instead of blocking or punting to a worker. A
    /// file or target without such reads fails with `EOPNOTSUPP`. Joins a [`Queue::link`]
    /// chain as a push does. No effect on non-read ops.
    pub fn push_nowait(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        self.push_with(op, user, None, false, PushMode::Nowait)
    }

    /// [`Queue::push`] of an entry on the caller's own behalf, a re-arm say, that never
    /// joins a [`Queue::link`] chain and leaves a pending link to the next push. While a
    /// chain is open it waits in its slot and goes out once the chain ends, and so does one
    /// the ring has no room for until a later submit.
    pub fn push_apart(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        self.push_with(op, user, None, true, PushMode::Normal)
    }

    /// Push a [`Op::SendMsg`] with `control` copied into the slot. At most [`CONTROL_ROOM`] bytes.
    pub fn push_control(&mut self, op: Op, control: &[u8], user: u64) -> Result<Key, IoError> {
        if control.len() > CONTROL_ROOM {
            return Err(IoError::ControlTooLong {
                len: control.len(),
                max: CONTROL_ROOM,
            });
        }
        self.push_with(op, user, Some(control), false, PushMode::Normal)
    }

    /// Close `fd` as an operation. The queue owns it from here and never closes it again,
    /// whatever the completion says, since the kernel may have taken the number out of the
    /// table before a `->flush` error, `ECANCELED` included, and another open may reuse it.
    /// So a close is never cancelled, see [`Queue::cancel`]. One that never ran leaks its
    /// descriptor. That is one still in flight when a drain times out, and on the ring an
    /// `io_uring` fd, which the ring refuses to close. Close those yourself. A close behind
    /// a [`Queue::link`] chain runs once the chain ends, whatever its outcome. `epoll` chains
    /// nothing and closes at once, which cuts off a send that still waits for room.
    pub fn close(&mut self, fd: OwnedFd, user: u64) -> Result<Key, CloseRefused> {
        let raw = fd.into_raw_fd();
        self.push_with(
            Op::Close { fd: Closing(raw) },
            user,
            None,
            false,
            PushMode::Normal,
        )
        .map_err(|error| CloseRefused {
            // SAFETY: just taken from an `OwnedFd`, and the op never ran.
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            error,
        })
    }

    /// [`Queue::push`] inlined to a caller that names the op's kind, so the checks of the
    /// other kinds fold away and the op is stored once, straight into its slot.
    #[inline(always)]
    pub(crate) fn push_hot(&mut self, op: Op, user: u64) -> Result<Key, IoError> {
        if self.chain != Chain::Closed || self.link {
            return self.push_any(op, user);
        }
        self.check_here(&op)?;
        let slot_index = match self.free {
            NONE => self.fresh_slot()?,
            free => free,
        };
        let key = self.arm(slot_index, op, user, PushMode::Normal);
        let pushed = match &mut self.engine {
            // SAFETY: the slot was free, so the kernel holds no pointer into its side.
            #[cfg(uring)]
            Engine::Uring(ring) => ring.push(
                &op,
                unsafe { &mut *self.sides.at(slot_index as usize) },
                key,
                false,
                PushMode::Normal,
            ),
            Engine::Ready(_) => {
                self.start_ready(slot_index);
                Ok(())
            }
        };
        if let Err(error) = pushed {
            self.keep_apart(slot_index, false, error)?;
        }
        self.pushes = self.pushes.wrapping_add(1);
        Ok(key)
    }

    /// Inlined into each public push, so its constant arguments fold away.
    #[inline(always)]
    fn push_with(
        &mut self,
        op: Op,
        user: u64,
        control: Option<&[u8]>,
        apart: bool,
        mode: PushMode,
    ) -> Result<Key, IoError> {
        if self.chain != Chain::Closed || self.link {
            return self.push_chained(op, user, control, apart, mode);
        }
        // No chain pending, so the entry goes straight out. A free slot carries no chain
        // state, see `free_slot`.
        let mut op = op;
        let i = self.take_slot(&op)?;
        if let Some(bytes) = control {
            self.copy_control(i, &mut op, bytes);
        }
        let key = self.arm(i, op, user, mode);
        let pushed = match &mut self.engine {
            // SAFETY: slot `i` was free, so the kernel holds no pointer into its side.
            #[cfg(uring)]
            Engine::Uring(r) => r.push(
                &self.slots[i as usize].op,
                unsafe { &mut *self.sides.at(i as usize) },
                key,
                false,
                mode,
            ),
            Engine::Ready(_) => {
                self.start_ready(i);
                Ok(())
            }
        };
        if let Err(e) = pushed {
            self.keep_apart(i, apart, e)?;
        }
        if !apart {
            self.pushes = self.pushes.wrapping_add(1);
        }
        Ok(key)
    }

    /// [`Queue::push_with`] while a [`Queue::link`] is pending or a chain is open or broken.
    #[inline(never)]
    fn push_chained(
        &mut self,
        op: Op,
        user: u64,
        control: Option<&[u8]>,
        apart: bool,
        mode: PushMode,
    ) -> Result<Key, IoError> {
        // Taken first, so a refused push leaves no link for the next.
        let link = !apart && core::mem::take(&mut self.link);
        let pushed = self.push_slot(op, user, control, apart, link, mode);
        if pushed.is_err() && !apart {
            // The chain lost its member, so it ends here.
            self.break_chain();
        }
        pushed
    }

    /// Validate `op` and find it a free slot, not taken yet.
    #[inline]
    fn take_slot(&mut self, op: &Op) -> Result<u32, IoError> {
        self.check(op)?;
        match self.free {
            NONE => self.fresh_slot(),
            slot_index => Ok(slot_index),
        }
    }

    /// Make the next slot, the only entry of the empty free list. Its side stays untouched,
    /// so it takes no memory before an op needs it.
    #[cold]
    #[inline(never)]
    fn fresh_slot(&mut self) -> Result<u32, IoError> {
        let next = self.slots.len();
        if next >= self.store.ops {
            return Err(IoError::OpsFull);
        }
        self.slots.push(Slot::new()).map_err(|_| IoError::OpsFull)?;
        self.free = next as u32;
        Ok(self.free)
    }

    /// Copy `bytes` into free slot `i`'s control room and point the op's `control` at it.
    #[inline(never)]
    fn copy_control(&mut self, i: u32, op: &mut Op, bytes: &[u8]) {
        let Op::SendMsg { control: room, .. } = op else {
            return;
        };
        // Raw, so the address outlives the borrows of the whole side that follow.
        // SAFETY: slot `i` is free, so the kernel holds no pointer into its side.
        let c = unsafe { &raw mut (*self.sides.at(i as usize)).control.0 };
        // SAFETY: as above, and nothing else borrows it here.
        let copy = unsafe { &mut *c };
        copy[..bytes.len()].copy_from_slice(bytes);
        // SAFETY: the slot's own room, untouched while the op is in flight.
        *room = unsafe { Mem::raw(c.cast(), bytes.len()) };
    }

    /// Take free slot `i` for `op`. Its chain fields keep what `free_slot` left.
    #[inline(always)]
    fn arm(&mut self, i: u32, op: Op, user: u64, mode: PushMode) -> Key {
        let s = &mut self.slots[i as usize];
        self.free = s.next;
        (
            s.op,
            s.user,
            s.state,
            s.cancel,
            s.next,
            s.wait_next,
            s.wait_next_gen,
        ) = (op, user, State::Flying, false, NONE, NONE, 0);
        (s.progress, s.mode, s.whole) = (0, mode, false);
        let key = Key::new(i, s.generation);
        self.live += 1;
        if let Some(n) = group_of(&op).and_then(|g| self.groups.ops.get_mut(g)) {
            *n += 1;
        }
        key
    }

    fn push_slot(
        &mut self,
        mut op: Op,
        user: u64,
        control: Option<&[u8]>,
        apart: bool,
        link: bool,
        mode: PushMode,
    ) -> Result<Key, IoError> {
        let i = self.take_slot(&op)?;
        // A broken chain ends before anything joins it. An entry apart may wait behind it.
        if let Err(e) = self.mend()
            && !apart
        {
            return Err(e);
        }
        if let Some(bytes) = control {
            self.copy_control(i, &mut op, bytes);
        }
        #[cfg(uring)]
        let side = self.sides.at(i as usize);
        let linked = self.chain != Chain::Closed;
        // A close in a chain is cancelled with it and never runs, so a nop takes its place
        // and the close runs when the nop lands.
        let closes = matches!(op, Op::Close { .. });
        let after = linked && closes;
        // At the front it stays out, as the kernel cancels it when it refuses a later member.
        let link = link && (linked || !closes);
        // Apart from an open chain it waits, so what the ring would refuse is refused now.
        let wait = apart && linked;
        #[cfg(uring)]
        if wait {
            // Only the error matters, the entry goes out later with its own key.
            // SAFETY: as above, slot `i` is free.
            uring::encode(&op, unsafe { &mut *side }, Key(0), uring::NO_FLAGS, 0)?;
        }
        let key = self.arm(i, op, user, mode);
        let s = &mut self.slots[i as usize];
        // Read by `epoll` only, the ring sends a linked send whole by its flags.
        s.whole = link;
        s.after_chain = after;
        s.behind = if wait { Behind::Op } else { Behind::None };
        // Only the ring closes a chain.
        #[cfg_attr(not(uring), allow(unused_mut))]
        let mut closed = false;
        let pushed = match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(_) if wait => {
                self.behind += 1;
                Ok(())
            }
            #[cfg(uring)]
            Engine::Uring(r) => {
                let sent = if after { &Op::Nop } else { &op };
                let mode = if linked && mode == PushMode::Normal && uring::polls_if_punted(sent) {
                    PushMode::Punted
                } else {
                    mode
                };
                // SAFETY: as above, slot `i` was free.
                let pushed = r.push(sent, unsafe { &mut *side }, key, link, mode);
                if pushed.is_ok() && !apart {
                    closed = linked && !link;
                    if closed {
                        r.chain_closed();
                    }
                    self.chain = if link { Chain::Open } else { Chain::Closed };
                    if linked {
                        let tail = &mut self.slots[self.chain_tail as usize];
                        tail.wait_next = i;
                        tail.wait_next_gen = key.generation();
                        let member = &mut self.slots[i as usize];
                        member.member = Member::Held;
                        member.retry_next = r.last_place();
                    }
                    self.chain_tail = i;
                }
                pushed
            }
            Engine::Ready(_) => {
                self.start_ready(i);
                Ok(())
            }
        };
        if let Err(e) = pushed {
            self.keep_apart(i, apart, e)?;
        }
        if !apart {
            self.pushes = self.pushes.wrapping_add(1);
        }
        if closed {
            let _ = self.flush_behind();
        }
        Ok(key)
    }

    /// The ring took no entry for slot `i`. An entry apart keeps its slot and goes out with
    /// a later submit, any other gives it back.
    #[cold]
    fn keep_apart(&mut self, i: u32, apart: bool, error: IoError) -> Result<(), IoError> {
        if apart && matches!(error, IoError::OpsFull | IoError::Kernel(_)) {
            self.slots[i as usize].behind = Behind::Op;
            self.behind += 1;
            return Ok(());
        }
        self.release(i);
        Err(error)
    }

    /// The member a pending [`Queue::link`] or an open chain waits for never comes, a
    /// call refused it say. The link drops and the chain ends with a nop. If the ring has
    /// no room for the nop, it goes in before the next entry, or that entry is refused.
    pub fn break_chain(&mut self) {
        self.link = false;
        if self.chain == Chain::Open {
            self.chain = Chain::Broken;
        }
        let _ = self.mend();
    }

    /// End a broken chain with a nop without flushing behind entries yet.
    fn end_broken_chain(&mut self) -> Result<(), IoError> {
        if self.chain != Chain::Broken {
            return Ok(());
        }
        #[cfg(uring)]
        if let Engine::Uring(ring) = &mut self.engine {
            ring.end_chain()?;
        }
        self.chain = Chain::Closed;
        Ok(())
    }

    /// End a broken chain with a nop and push what waited behind it.
    fn mend(&mut self) -> Result<(), IoError> {
        self.end_broken_chain()?;
        let _ = self.flush_behind();
        Ok(())
    }

    /// A submit or tick ends a chain left open with a nop and drops a pending link, so
    /// what waits behind it goes out. If the chain alone filled the SQ, submitting it ends
    /// it in the kernel and frees room for what waited behind it.
    fn close_chain(&mut self) -> Result<(), IoError> {
        if self.chain == Chain::Closed && !self.link && self.behind == 0 {
            return Ok(());
        }
        self.link = false;
        if self.chain == Chain::Open {
            self.chain = Chain::Broken;
        }
        match self.end_broken_chain() {
            Ok(()) => {}
            #[cfg(uring)]
            Err(IoError::OpsFull) => {
                if let Engine::Uring(ring) = &mut self.engine {
                    let result = ring.submit();
                    ring.sync_chained();
                    if !ring.unsubmitted() {
                        self.chain = Chain::Closed;
                    }
                    result?;
                }
            }
            Err(err) => return Err(err),
        }
        self.flush_behind()
    }

    /// A [`Queue::link`] is pending or a chain is open or broken, so a call that pushes
    /// nothing must end it. Nothing to end otherwise.
    #[cfg(feature = "driver")]
    pub(crate) fn chain_pending(&self) -> bool {
        self.link || self.chain != Chain::Closed
    }

    /// Nothing waits on the readiness backends, which chain nothing.
    #[cfg(not(uring))]
    fn flush_behind(&mut self) -> Result<(), IoError> {
        Ok(())
    }

    /// Push what waited for a chain to close. Returns an error if the ring refuses an
    /// entry, leaving remaining entries queued for the next submit or tick.
    #[cfg(uring)]
    fn flush_behind(&mut self) -> Result<(), IoError> {
        let Engine::Uring(ring) = &mut self.engine else {
            return Ok(());
        };
        if self.behind == 0 || self.chain != Chain::Closed {
            return Ok(());
        }
        for slot_index in 0..self.slots.len() {
            // The count is exact, so the walk ends with the last one that waits.
            if self.behind == 0 {
                break;
            }
            let slot = &mut self.slots[slot_index];
            let key = Key::new(slot_index as u32, slot.generation);
            let pushed = match slot.behind {
                Behind::None => continue,
                Behind::Op => {
                    let nop = slot.void || slot.after_chain;
                    let sent = if nop { &Op::Nop } else { &slot.op };
                    // SAFETY: the slot's own side, which no entry of the kernel names yet.
                    ring.push(
                        sent,
                        unsafe { &mut *self.sides.at(slot_index) },
                        key,
                        false,
                        slot.mode,
                    )
                }
                Behind::Cancel => ring.cancel_again(slot, key),
            };
            pushed?;
            slot.behind = Behind::None;
            debug_assert!(self.behind > 0);
            self.behind = self.behind.saturating_sub(1);
        }
        debug_assert_eq!(self.behind, 0);
        self.behind = 0;
        Ok(())
    }

    /// Successful pushes that may join a chain, wrapping.
    #[cfg(feature = "driver")]
    pub(crate) fn pushes(&self) -> u32 {
        self.pushes
    }

    /// The next push joins a [`Queue::link`] chain, as the last ring entry carries
    /// `IO_LINK`. Such an op may look its descriptors up only when it starts, once the ops
    /// before it ended, so their numbers must stay open until it does. A
    /// [`Queue::push_apart`] never joins.
    pub fn in_chain(&self) -> bool {
        self.chain == Chain::Open
    }

    /// Entries pushed but not handed to the kernel yet, which name descriptors by number,
    /// those waiting behind a chain too. Always false on the readiness backends.
    pub fn unsubmitted(&mut self) -> bool {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.unsubmitted() || self.behind > 0,
            Engine::Ready(_) => false,
        }
    }

    /// Link the next push to the one after it. The second fails with `ECANCELED`
    /// if the first fails. A [`Queue::close`] as the second waits for the first and runs
    /// whatever its outcome. One at the front takes no link, it only goes out before the
    /// next. The kernel cancels all members when it refuses one as it reads the entries, for
    /// a path that is empty or too long say. A chain ends at the first push not linked to the
    /// next, at a refused push, or at the next [`Queue::submit`] or [`Queue::tick`], which end one
    /// left open with a nop and drop a pending link. Cancels and [`Queue::push_apart`]
    /// entries never join it, they wait until it ends. A linked [`Op::Send`] waits for all
    /// its bytes, so on a stream the next send cannot start before its rest, and a short
    /// one fails the link. An accept, or a read at zero or [`POSITION`], behind a member goes
    /// to a worker as with [`Queue::push_punted`], where it waits for a non blocking stream.
    /// A write to one that is full may fail with `EAGAIN` there. `epoll` runs in push order
    /// and chains nothing, there a linked send only goes whole.
    ///
    /// On the ring a chain goes to the kernel in one submit, as the kernel ends a chain at
    /// the end of each. A kernel short of memory may still take only its first members. The
    /// rest go in with a later submit as a chain of their own, which waits for none of the
    /// first ones and does not fail with them. So a later member may run or end before an
    /// earlier one, but a [`Queue::close`] still waits for all before it. Nothing reports the
    /// cut. Where the order must hold, push the next op once the completion of the one
    /// before is taken.
    ///
    /// A push that finds the submission queue full submits only the
    /// entries before the chain. The submission queue holds the slot count rounded up to a
    /// power of two, at most 4096 entries, so only a queue of more slots can build a chain
    /// longer than it. The member past it is refused with [`IoError::OpsFull`], which ends
    /// the chain before it as any refused push does. With 4096 slots or fewer both backends
    /// refuse the same members, those that find no free slot.
    pub fn link(&mut self) {
        self.link = true;
    }

    /// Completions the kernel dropped. Always zero on the readiness backends.
    pub fn overflow(&mut self) -> u32 {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.overflow(),
            Engine::Ready(_) => 0,
        }
    }

    /// Completions waiting in the kernel for CQ room.
    pub fn backlog(&mut self) -> bool {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.backlog(),
            Engine::Ready(_) => false,
        }
    }

    /// Provided buffer ring of `entries` (power of two) in the ring pages the store asked for.
    pub fn add_ring(&mut self, entries: u16) -> Result<Group, IoError> {
        let page_bytes = page_size();
        let slice = plan_ring_slice(self.ring_pages, self.store.pages, entries, page_bytes)?;
        let base = self.rings.at(slice.page_offset * page_bytes);
        // SAFETY: `slice.byte_len` bytes from `base` lie in the queue's ring pages, checked
        // by `plan_ring_slice`, and no group holds them yet.
        unsafe { core::ptr::write_bytes(base, 0, slice.byte_len) };
        // SAFETY: aligned to runtime `page_size()` by `slot::reserve`, `entries` zeroed records
        // fit within `slice.byte_len`, owned by the queue and unmapped only after its drop
        // drained it, which leaves nothing in flight to take from the group, or never when
        // the drain timed out. See the `engine` field for ring fd lifetimes.
        let group = unsafe { self.add_group(base.cast::<BufRingEntry>(), entries) }?;
        self.ring_pages += slice.pages;
        Ok(group)
    }

    /// Request cancellation. The op's own completion reports the outcome. False for stale
    /// keys and for a [`Op::Close`], which always runs, see [`Queue::close`]. While a
    /// [`Queue::link`] chain is open the cancel waits for it to end, and an op still
    /// waiting behind it never goes out and ends with `ECANCELED`. A member of a submitted
    /// chain cannot be stopped before it starts, so its cancel is asked again once the
    /// member before it ended, by the submit or tick after that completion is reaped. So is
    /// one that found the op between two waits, and one the ring had no room for.
    pub fn cancel(&mut self, key: Key) -> bool {
        let Some(s) = self.slots.get(key.slot() as usize) else {
            return false;
        };
        let armed = matches!(s.state, State::Flying | State::Queued);
        let close = matches!(s.op, Op::Close { .. });
        if s.generation != key.generation() || !armed || s.cancel || close {
            return false;
        }
        // Before `cancel_ready`, so a queued delivery ends when taken. See `rearm`.
        let s = &mut self.slots[key.slot() as usize];
        s.cancel = true;
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => {
                // Asked now, as the caller may close the number next.
                s.polls = uring::polls(&s.op);
                if s.behind == Behind::Op {
                    // Never went out, a nop goes in its place.
                    s.void = true;
                } else if self.chain != Chain::Closed || r.cancel(key).is_err() {
                    // In the chain it would wait behind it, or fail with it. One the ring
                    // has no room for waits as well.
                    debug_assert_eq!(s.behind, Behind::None);
                    s.behind = Behind::Cancel;
                    self.behind += 1;
                }
            }
            Engine::Ready(_) => self.cancel_ready(key.slot()),
        }
        true
    }

    /// Submit without waiting, ending a [`Queue::link`] chain left open. The readiness
    /// backends have nothing to submit and look at no descriptor, only a tick does, but
    /// completions already waiting make [`Queue::as_fd`] readable.
    pub fn submit(&mut self) -> Result<(), IoError> {
        self.close_chain()?;
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(ring) => ring.submit(),
            Engine::Ready(_) => {
                self.signal_waiting();
                Ok(())
            }
        }
    }

    /// Submit and wait for one completion or `timeout`. Signals and timeouts are not errors.
    /// Ends a [`Queue::link`] chain left open.
    pub fn tick(&mut self, timeout: Option<Duration>) -> Result<(), IoError> {
        if let Err(err) = self.close_chain() {
            #[cfg(uring)]
            if self.ready_to_reap_on_backpressure(&err) {
                return Ok(());
            }
            return Err(err);
        }
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(ring) => ring.wait(timeout),
            Engine::Ready(_) => self.tick_ready(timeout),
        }
    }

    /// Allow `tick` to return cleanly on `EBUSY` or `EAGAIN` when CQEs are ready to reap.
    #[cfg(uring)]
    fn ready_to_reap_on_backpressure(&mut self, err: &IoError) -> bool {
        matches!(err, IoError::Kernel(Errno::BUSY | Errno::AGAIN)) && self.ready()
    }

    /// Whether a non-waiting tick could find a completion. Conservative on the readiness backends.
    pub fn pending(&mut self) -> bool {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => self.behind > 0 || r.pending(),
            Engine::Ready(_) => self.live > 0,
        }
    }

    /// A completion can be taken without a tick.
    pub fn ready(&mut self) -> bool {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.ready(),
            Engine::Ready(_) => !self.done.is_empty(),
        }
    }

    /// The next available completion, see [`Queue::reap`].
    pub fn pop(&mut self) -> Option<Cqe> {
        let mut one = [Cqe::EMPTY];
        (self.reap(&mut one) == 1).then_some(one[0])
    }

    /// Fill `out` with available completions. Returns the count.
    pub fn reap(&mut self, out: &mut [Cqe]) -> usize {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => {
                let mut at = uring::Reap {
                    slots: &mut self.slots,
                    sides: &self.sides,
                    groups: &mut self.groups,
                    free: &mut self.free,
                    retired: &mut self.retired,
                    behind: &mut self.behind,
                    draining: self.draining,
                };
                let (n, freed) = r.reap(&mut at, out);
                self.live -= freed;
                n
            }
            Engine::Ready(_) => self.reap_ready(out),
        }
    }

    /// Hand over memory for ops to name by range. Registered as fixed if `fixed` and room.
    ///
    /// # Safety
    ///
    /// Valid until the region is unregistered or the queue drops, and past a drop while
    /// an operation naming it is in flight, forever if the drop's drain times out. A
    /// buffer of it offered to [`Queue::provide`] counts as named, as in [`Mem::raw`]. No
    /// conflicting access to a range while an op on it is in flight or it sits in a group.
    pub unsafe fn register(
        &mut self,
        base: *mut u8,
        len: usize,
        fixed: bool,
    ) -> Result<Region, IoError> {
        let Some(at) = self.regions.iter().position(Option::is_none) else {
            return Err(IoError::RegionsFull);
        };
        #[cfg(uring)]
        let fixed = match &mut self.engine {
            Engine::Uring(r) if fixed => r.fix(base, len),
            _ => u16::MAX,
        };
        #[cfg(not(uring))]
        let fixed = {
            let _ = fixed;
            u16::MAX
        };
        let tag = (STAMPS.fetch_add(1, Ordering::Relaxed) << 8) | at as u64;
        self.regions[at] = Some(RegionEntry {
            base,
            len,
            fixed,
            tag,
        });
        Ok(Region(at as u16))
    }

    /// Later pushes refuse a [`Mem`] of it. [`IoError::RegionBusy`] names a range of it
    /// this queue may still have the kernel touch, and the region stays. That is one an op
    /// in flight names, or a buffer offered to a group and not handed back by a completion
    /// yet, a removed group's too until its ops ended. Once this returns `Ok` nothing this
    /// queue lent reaches the region, so `register`'s promise ends here. Memory lent some
    /// other way, by [`Mem::raw`] or another queue, stays under that contract.
    pub fn unregister(&mut self, region: Region) -> Result<(), IoError> {
        let Some(entry) = self.regions.get(region.0 as usize).copied().flatten() else {
            return Ok(());
        };
        let base = entry.base as usize;
        let busy = self.busy(base, base.saturating_add(entry.len), true);
        if let Some((at, len)) = busy {
            return Err(IoError::RegionBusy {
                at: at.saturating_sub(base),
                len,
            });
        }
        self.regions[region.0 as usize] = None;
        #[cfg(uring)]
        if let Engine::Uring(r) = &mut self.engine {
            r.unfix(entry.fixed);
        }
        Ok(())
    }

    /// First range overlapping `[lo, hi)` the kernel may touch, as address and length.
    /// Ranges ops in flight write, or name at all with `any`, and every buffer a group
    /// holds, taken by the kernel or not, until a completion hands its bid back, in any
    /// order. A removed group's count until its ops ended.
    fn busy(&self, lo: usize, hi: usize, any: bool) -> Option<(usize, usize)> {
        if lo >= hi {
            return None;
        }
        let hit =
            |p: usize, n: usize| (n > 0 && p < hi && lo < p.saturating_add(n)).then_some((p, n));
        let live = self
            .slots
            .iter()
            .filter(|s| matches!(s.state, State::Flying | State::Queued));
        for s in live {
            let named = if any {
                mems(&s.op)
            } else {
                [written(&s.op), Mem::EMPTY]
            };
            if let Some(r) = named
                .iter()
                .find_map(|m| hit(m.ptr as usize, m.len as usize))
            {
                return Some(r);
            }
        }
        let groups = self.groups.entry.iter().zip(&self.groups.holds);
        groups
            .filter(|(e, _)| e.is_some())
            .find_map(|(_, h)| h.hit(lo, hi))
    }

    /// A region path clear of every range the kernel may write, since the push reads its
    /// end. Raw paths are vouched for by [`Mem::raw`]'s caller.
    fn path_clear(&self, m: &Mem) -> Result<(), IoError> {
        let Some(r) = self.regions.get((m.tag & 0xff) as usize).copied().flatten() else {
            return Ok(());
        };
        if m.tag == 0 || m.len == 0 || r.tag != m.tag {
            return Ok(());
        }
        let lo = m.ptr as usize;
        match self.busy(lo, lo + m.len as usize, false) {
            Some(_) => Err(IoError::RegionBusy {
                at: lo - r.base as usize,
                len: m.len as usize,
            }),
            None => Ok(()),
        }
    }

    /// `mem`, which the kernel may write, clear of every region path it has yet to read. It
    /// reads one as the entry goes in, so a later op may write first only while the path's own
    /// waits behind a chain. A buffer for a group is there at once, so it stays off the path of
    /// any op in flight.
    #[cold]
    #[inline(never)]
    fn region_paths_clear(&mut self, mem: &Mem, group: bool) -> Result<(), IoError> {
        let (lo, hi) = (
            mem.ptr as usize,
            (mem.ptr as usize).saturating_add(mem.len()),
        );
        let mut found = false;
        for slot in self.slots.iter() {
            for path in paths(&slot.op) {
                if path.tag == 0 || slot.state != State::Flying {
                    continue;
                }
                found = true;
                let at = path.ptr as usize;
                let apart = at >= hi || lo >= at.saturating_add(path.len());
                if apart || slot.void || !(group || slot.behind == Behind::Op) {
                    continue;
                }
                let region = self.regions.get((path.tag & 0xff) as usize);
                let base = region.copied().flatten().map_or(at, |r| r.base as usize);
                return Err(IoError::RegionBusy {
                    at: at.saturating_sub(base),
                    len: path.len(),
                });
            }
        }
        self.region_paths = found;
        Ok(())
    }

    /// Whether `region` is registered with the ring as a fixed buffer.
    pub fn is_fixed(&self, region: Region) -> bool {
        self.regions
            .get(region.0 as usize)
            .copied()
            .flatten()
            .is_some_and(|r| r.fixed != u16::MAX)
    }

    /// `len` bytes at `at` of a registered region, stamped with it so a push refuses the
    /// result once the region is unregistered. [`IoError::OutOfRegion`] for a range past
    /// its end, longer than `u32::MAX` or of an unknown region.
    pub fn mem(&self, region: Region, at: usize, len: usize) -> Result<Mem, IoError> {
        let Some(r) = self.regions.get(region.0 as usize).copied().flatten() else {
            return Err(IoError::OutOfRegion { at, len, size: 0 });
        };
        if at.checked_add(len).is_none_or(|end| end > r.len) || len > u32::MAX as usize {
            return Err(IoError::OutOfRegion {
                at,
                len,
                size: r.len,
            });
        }
        Ok(Mem {
            ptr: r.base.wrapping_add(at),
            len: len as u32,
            fixed: r.fixed,
            tag: r.tag,
        })
    }

    /// Provided buffer ring in caller memory. `entries` is a power of two, at most
    /// 32768. Empty until [`Queue::provide`]. Takes the first index no group holds and no
    /// op in flight was pushed against, so an earlier group's completions never count
    /// against this one. [`IoError::RegionsFull`] when there is none.
    ///
    /// # Safety
    ///
    /// `ring` is non-null, aligned to the runtime OS page size, holds `entries` zeroed
    /// entries, and is not touched by the caller. It stays valid until the queue drops,
    /// forever if an operation that takes from it is still in flight then.
    pub unsafe fn add_group(
        &mut self,
        ring: *mut BufRingEntry,
        entries: u16,
    ) -> Result<Group, IoError> {
        if !valid_ring_group(ring.addr(), entries, page_size()) {
            return Err(IoError::BadArena {
                bytes: entries as usize,
                buffer: 0,
            });
        }
        let free = |i: &usize| self.groups.entry[*i].is_none() && self.groups.ops[*i] == 0;
        let Some(at) = (0..GROUPS).find(free) else {
            return Err(IoError::RegionsFull);
        };
        #[cfg(uring)]
        if let Engine::Uring(r) = &mut self.engine {
            r.add_group(ring, entries, at as u16)?;
        }
        self.groups.entry[at] = Some(GroupEntry {
            ring,
            entries,
            tail: 0,
            head: 0,
            removed: false,
        });
        self.groups.holds[at].reset(entries);
        Ok(Group(at as u16))
    }

    /// Drop a group. Ops in flight that take from it end with `ENOBUFS`, and buffers
    /// they already took stay the caller's to keep valid until their completions. Its
    /// buffers count as held, see [`Queue::unregister`], and its index stays taken until
    /// those ops ended.
    pub fn remove_group(&mut self, group: Group) -> Result<(), IoError> {
        let g = group.0 as usize;
        let Some(entry) = self.groups.entry.get_mut(g).and_then(Option::as_mut) else {
            return Err(IoError::NoBufRing);
        };
        if entry.removed {
            return Err(IoError::NoBufRing);
        }
        entry.removed = true;
        if self.groups.ops[g] == 0 {
            self.groups.drop_index(g);
        }
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.remove_group(group.0),
            Engine::Ready(_) => Ok(()),
        }
    }

    /// Offer `mem` to a group as buffer `bid`. Visible at once. [`IoError::BuffersFull`]
    /// while every entry holds a buffer no completion has handed back yet, and
    /// [`IoError::Loaned`] while `bid` itself is held, so each held bid names one buffer.
    /// [`IoError::RegionBusy`] for memory an op in flight has as its path.
    pub fn provide(&mut self, group: Group, bid: u16, mem: Mem) -> Result<(), IoError> {
        self.vouched(&mem)?;
        if self.region_paths {
            self.region_paths_clear(&mem, true)?;
        }
        let i = group.0 as usize;
        let Some(g) = self.groups.entry.get_mut(i).and_then(Option::as_mut) else {
            return Err(IoError::NoBufRing);
        };
        let holds = &mut self.groups.holds[i];
        if g.removed {
            return Err(IoError::NoBufRing);
        }
        if holds.len() >= g.entries as usize {
            return Err(IoError::BuffersFull);
        }
        if !holds.insert(bid, mem.ptr as usize, mem.len) {
            return Err(IoError::Loaned(bid));
        }
        let base = g.ring;
        let e = base.wrapping_add((g.tail & (g.entries - 1)) as usize);
        // SAFETY: `e` is masked into the ring of `entries` records. Every entry the kernel
        // has not taken yet is still held, as only a completion of this group's own ops
        // hands a bid back, `add_group` reusing no index an earlier group's op is still in
        // flight on. Fewer than `entries` were held, so the kernel reads none past the tail
        // and this one is free. Fields are written through the raw pointer, so nothing
        // covers the first entry's tail.
        unsafe {
            (&raw mut (*e).addr).write(mem.ptr as u64);
            (&raw mut (*e).len).write(mem.len);
            (&raw mut (*e).bid).write(bid);
        }
        g.tail = g.tail.wrapping_add(1);
        // Release, so the entry is visible before the tail.
        // SAFETY: the tail is the first record's `resv`, an aligned u16 inside the ring that
        // the kernel only reads, atomically, and nothing else writes.
        unsafe { core::sync::atomic::AtomicU16::from_ptr(&raw mut (*base).resv) }
            .store(g.tail, Ordering::Release);
        Ok(())
    }

    /// Register an empty file table of `n` for [`Fd::Fixed`]. Ring only.
    pub fn register_files(&mut self, n: u32) -> Result<(), IoError> {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.register_files(n),
            Engine::Ready(_) => {
                let _ = n;
                Err(IoError::Unsupported)
            }
        }
    }

    /// Set or clear (`-1`) a file table entry. The table holds its own reference.
    pub fn set_file(&mut self, index: u32, fd: RawFd) -> Result<(), IoError> {
        match &mut self.engine {
            #[cfg(uring)]
            Engine::Uring(r) => r.set_file(index, fd),
            Engine::Ready(_) => {
                let _ = (index, fd);
                Err(IoError::Unsupported)
            }
        }
    }

    /// Earliest readiness timeout, for callers waiting on [`Queue::as_fd`]. `None` on the ring.
    pub fn next_deadline(&mut self) -> Option<std::time::Instant> {
        match self.engine {
            #[cfg(uring)]
            Engine::Uring(_) => None,
            Engine::Ready(_) => self.earliest(),
        }
    }

    /// Cancel everything but closes, which always run, and wait up to `limit`, discarding
    /// completions. Descriptors that discarded accepts and opens return are closed. True
    /// when nothing is left.
    pub fn quiesce(&mut self, limit: Duration) -> bool {
        if self.live == 0 {
            return true;
        }
        self.draining = true;
        let start = std::time::Instant::now();
        let mut sink = [Cqe::EMPTY; 32];
        // Room in a full CQ for the cancels. A reap on a readiness backend would run live
        // multishot ops again and throw away what they take, so there the cancels go first.
        if self.backend() == Backend::Uring {
            while self.reap(&mut sink) > 0 && start.elapsed() < limit {}
        }
        self.cancel_all();
        while self.live > 0 && start.elapsed() < limit {
            match self.tick(Some(Duration::from_millis(5))) {
                Ok(()) => {}
                // The kernel is short of memory for now.
                Err(IoError::Kernel(Errno::BUSY | Errno::AGAIN)) => {
                    std::thread::sleep(DRAIN_PAUSE);
                }
                Err(_) => break,
            }
            while self.reap(&mut sink) > 0 {}
        }
        self.draining = false;
        self.live == 0
    }

    /// Cancel, drain and return the store, with the watch table's size if that grew. The
    /// tables are unmapped, another queue reserves its own. `None` if draining timed out,
    /// and then what the kernel may still write leaks.
    pub fn into_store(mut self) -> Option<Owned> {
        if !self.quiesce(DRAIN) {
            self.abandon();
            return None;
        }
        self.taken = true;
        Some(Owned {
            ops: self.store.ops,
            // The ring keeps no table to tell the size by.
            fds: self.store.fds.max(self.watches.len()),
            pages: self.store.pages,
        })
    }

    /// What no op holds once none is in flight, group uses, removed groups and timers, for
    /// the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn leftovers(&self) -> usize {
        let uses: u32 = self.groups.ops.iter().sum();
        let removed = self.groups.entry.iter().flatten();
        let removed = removed.filter(|entry| entry.removed).count();
        uses as usize + removed + self.timer_heap.len()
    }

    /// Check exact `behind` count against slots, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn unsound_behind(&self) -> Option<String> {
        let actual = self
            .slots
            .iter()
            .filter(|slot| slot.behind != Behind::None)
            .count();
        if self.behind as usize != actual {
            return Some(format!(
                "behind count {} does not match {} waiting slots",
                self.behind, actual
            ));
        }
        None
    }

    /// A close landed early and waits for members before it, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn holds_close(&self) -> bool {
        self.slots.iter().any(|slot| slot.ahead == Ahead::Landed)
    }

    /// Check queue and ring bookkeeping invariants, for the simulation.
    #[cfg(all(test, sim))]
    pub(crate) fn unsound(&mut self) -> Option<String> {
        if let Some(text) = self.unsound_behind() {
            return Some(text);
        }
        #[cfg(uring)]
        if let Engine::Uring(ring) = &mut self.engine
            && let Some(text) = ring.unsound()
        {
            return Some(text);
        }
        None
    }

    /// Whether the queue takes `key` for a member that waits for the one before it.
    #[cfg(all(test, sim))]
    pub(crate) fn is_held(&self, key: Key) -> bool {
        self.slots.get(key.slot() as usize).is_some_and(|slot| {
            slot.state == State::Flying
                && slot.generation == key.generation()
                && matches!(slot.member, Member::Held | Member::HeldMissed)
        })
    }

    /// Whether `key` is flying in `Member::HeldMissed` with `Behind::None`, for split-chain tests.
    #[cfg(all(test, sim))]
    pub(crate) fn is_held_missed_only(&self, key: Key) -> bool {
        self.slots.get(key.slot() as usize).is_some_and(|slot| {
            slot.state == State::Flying
                && slot.generation == key.generation()
                && slot.member == Member::HeldMissed
                && slot.behind == Behind::None
        })
    }

    /// Leak the kernel mapping and skip the drain on drop. For a drain that timed out.
    fn abandon(&mut self) {
        core::mem::forget(self.kernel.take());
        self.taken = true;
    }

    /// For a driver whose own drain timed out, so the drop does not wait again.
    #[cfg(feature = "driver")]
    pub(crate) fn give_up(&mut self) {
        self.abandon();
    }

    fn cancel_all(&mut self) {
        for slot_index in 0..self.slots.len() as u32 {
            self.cancel(Key::new(
                slot_index,
                self.slots[slot_index as usize].generation,
            ));
        }
        let _ = self.submit();
    }

    /// Free a slot and bump its generation.
    fn release(&mut self, i: u32) {
        if self.slots[i as usize].heap_pos != NONE {
            self.timer_remove(i);
        }
        self.groups.ended(&self.slots[i as usize].op);
        free_slot(
            &mut self.slots,
            &mut self.free,
            &mut self.retired,
            &mut self.behind,
            i,
        );
        self.live -= 1;
    }

    /// A `Mem` of a region must name one this queue still has, by its stamp.
    #[inline(always)]
    fn vouched(&self, m: &Mem) -> Result<(), IoError> {
        if m.tag == 0 {
            return Ok(());
        }
        let at = (m.tag & 0xff) as usize;
        match self.regions.get(at).copied().flatten() {
            Some(r) if r.tag == m.tag => Ok(()),
            _ => Err(IoError::StaleMem),
        }
    }

    /// Backend-independent validation before an op takes a slot.
    fn check(&mut self, op: &Op) -> Result<(), IoError> {
        self.check_here(op)
    }

    #[inline(always)]
    fn check_here(&mut self, op: &Op) -> Result<(), IoError> {
        for m in mems(op) {
            self.vouched(&m)?;
        }
        for m in paths(op) {
            self.path_clear(&m)?;
        }
        if self.region_paths && self.behind > 0 {
            self.region_paths_clear(&written(op), false)?;
        }
        check_shape(op)?;
        if paths(op).iter().any(|path| path.tag != 0) {
            self.region_paths = true;
        }
        Ok(())
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if self.taken {
            return;
        }
        if !self.quiesce(DRAIN) {
            // The kernel may still write it.
            self.abandon();
        }
    }
}

const DRAIN: Duration = Duration::from_secs(2);
/// Wait in a drain before asking a kernel that refused for lack of memory again.
const DRAIN_PAUSE: Duration = Duration::from_millis(1);

#[cfg(uring)]
fn start(setup: &Setup, slots: u32) -> Result<Engine, IoError> {
    match setup.want {
        Want::Epoll => Ok(Engine::Ready(poller::Poll::new()?)),
        Want::Uring => Ok(Engine::Uring(uring::Ring::new(setup, slots)?)),
        Want::Any => match uring::Ring::new(setup, slots) {
            Ok(r) => Ok(Engine::Uring(r)),
            Err(_) => Ok(Engine::Ready(poller::Poll::new()?)),
        },
        Want::Kqueue => Err(IoError::Unsupported),
    }
}

/// A Linux arch the `io-uring` crate has no bindings for builds without the ring, which
/// then fails as on a kernel without `io_uring`.
#[cfg(all(target_os = "linux", not(uring)))]
fn start(setup: &Setup, _slots: u32) -> Result<Engine, IoError> {
    match setup.want {
        Want::Epoll | Want::Any => Ok(Engine::Ready(poller::Poll::new()?)),
        Want::Uring => Err(IoError::Kernel(Errno::NOSYS)),
        Want::Kqueue => Err(IoError::Unsupported),
    }
}

/// `flags` with `O_LARGEFILE` on 32-bit Linux, which a 64-bit kernel adds itself and a
/// 32-bit one needs to open a file past 2 GiB. Never beside `O_PATH`, which `openat2`
/// refuses with anything but `O_DIRECTORY`, `O_NOFOLLOW` and `O_CLOEXEC`.
#[cfg(target_os = "linux")]
fn wide_open(flags: OFlags) -> OFlags {
    if cfg!(target_pointer_width = "32") && !flags.contains(OFlags::PATH) {
        flags | OFlags::LARGEFILE
    } else {
        flags
    }
}

/// `AT_*` flags of a statx, empty path meaning the dir fd itself.
#[cfg(target_os = "linux")]
fn statx_flags(empty: bool, follow: bool) -> i32 {
    let empty = if empty { libc::AT_EMPTY_PATH } else { 0 };
    let nofollow = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    empty | nofollow
}

/// Apps run under a seccomp filter that kills on `io_uring_setup`, so no ring is tried.
#[cfg(target_os = "android")]
fn start(setup: &Setup, _slots: u32) -> Result<Engine, IoError> {
    match setup.want {
        Want::Epoll | Want::Any => Ok(Engine::Ready(poller::Poll::new()?)),
        Want::Uring | Want::Kqueue => Err(IoError::Unsupported),
    }
}

#[cfg(target_vendor = "apple")]
fn start(setup: &Setup, _slots: u32) -> Result<Engine, IoError> {
    match setup.want {
        Want::Kqueue | Want::Any => Ok(Engine::Ready(poller::Poll::new()?)),
        Want::Uring | Want::Epoll => Err(IoError::Unsupported),
    }
}

/// The memory an op names, [`Mem::EMPTY`] for none.
#[inline(always)]
fn mems(op: &Op) -> [Mem; 2] {
    let e = Mem::EMPTY;
    match *op {
        Op::Read { mem, .. }
        | Op::Write { mem, .. }
        | Op::Recv { mem, .. }
        | Op::Send { mem, .. }
        | Op::SendTo { mem, .. }
        | Op::RecvFrom { mem, .. }
        | Op::RecvAll { mem, .. } => [mem, e],
        Op::SendMsg { mem, control, .. } => [mem, control],
        Op::Open { path, .. }
        | Op::Open2 { path, .. }
        | Op::Unlink { path, .. }
        | Op::Mkdir { path, .. } => [path, e],
        Op::Statx { path, out, .. } => [path, out],
        Op::Rename { from, to, .. } => [from, to],
        Op::SetSockOpt { opt, .. } => [opt.value, e],
        Op::FutexWait { word, .. } => [word, e],
        _ => [e, e],
    }
}

/// The memory an op writes, [`Mem::EMPTY`] for none.
fn written(op: &Op) -> Mem {
    match *op {
        Op::Read { mem, .. }
        | Op::Recv { mem, .. }
        | Op::RecvFrom { mem, .. }
        | Op::RecvAll { mem, .. } => mem,
        Op::Statx { out, .. } => out,
        _ => Mem::EMPTY,
    }
}

/// The paths an op names, [`Mem::EMPTY`] for none.
#[inline(always)]
fn paths(op: &Op) -> [Mem; 2] {
    let e = Mem::EMPTY;
    match *op {
        Op::Open { path, .. }
        | Op::Open2 { path, .. }
        | Op::Unlink { path, .. }
        | Op::Mkdir { path, .. }
        | Op::Statx { path, .. } => [path, e],
        Op::Rename { from, to, .. } => [from, to],
        _ => [e, e],
    }
}

/// Buffer `at` of a provided ring, read field by field.
fn ring_entry(ring: *mut BufRingEntry, at: u16) -> (Mem, u16) {
    let e = ring.wrapping_add(at as usize);
    // SAFETY: `at` is masked into the ring of `entries` records, sized by `add_group`'s
    // contract or the queue's ring pages. The kernel only reads entries, and the queue writes
    // them only in `provide`, which `&mut self` keeps apart from every reader.
    let (addr, len, bid) = unsafe {
        (
            (&raw const (*e).addr).read(),
            (&raw const (*e).len).read(),
            (&raw const (*e).bid).read(),
        )
    };
    // SAFETY: vouched for by whoever provided it. A region's buffer keeps its region
    // registered while in the ring, as `unregister` refuses, and a raw one is held by
    // `Mem::raw`'s contract until a completion hands it back.
    (unsafe { Mem::raw(addr as *mut u8, len as usize) }, bid)
}

/// Paths end in NUL, stat and futex memory is large and aligned enough, and no read or
/// write is longer than [`MAX_RW_COUNT`].
#[inline(always)]
fn check_shape(op: &Op) -> Result<(), IoError> {
    let path = |m: &Mem| -> Result<(), IoError> {
        if m.len == 0 {
            return Ok(());
        }
        // SAFETY: in bounds, and vouched for by `Mem::raw`'s caller, which includes no op
        // in flight writing it. A region path `vouched` matched and `path_clear` found
        // clear of every range the kernel may write, so this read races no write.
        let last = unsafe { m.ptr.add(m.len as usize - 1).read() };
        if last != 0 {
            return Err(IoError::PathTooLong {
                len: m.len as usize,
                max: m.len as usize,
            });
        }
        Ok(())
    };
    match op {
        Op::Open { path: p, .. }
        | Op::Open2 { path: p, .. }
        | Op::Unlink { path: p, .. }
        | Op::Mkdir { path: p, .. } => path(p),
        Op::Statx { path: p, out, .. } if out.len() >= STATX_LEN => path(p),
        Op::Statx { out, .. } => Err(IoError::OutOfRegion {
            at: 0,
            len: STATX_LEN,
            size: out.len(),
        }),
        Op::Rename { from, to, .. } => path(from).and(path(to)),
        Op::FutexWait { word, .. } if word.len() < 4 || word.ptr.align_offset(4) != 0 => {
            Err(IoError::OutOfRegion {
                at: 0,
                len: 4,
                size: word.len(),
            })
        }
        Op::Read { mem, .. }
        | Op::Write { mem, .. }
        | Op::Recv { mem, .. }
        | Op::RecvAll { mem, .. }
            if mem.len > MAX_RW_COUNT =>
        {
            Err(IoError::TooLong {
                len: mem.len(),
                max: MAX_RW_COUNT as usize,
            })
        }
        Op::RecvMsgMulti { name, control, .. } if recv_msg_head(*name, *control).is_none() => {
            Err(IoError::ControlTooLong {
                len: *control as usize,
                max: i32::MAX as usize - recv_msg_head(*name, 0).unwrap_or(0),
            })
        }
        _ => Ok(()),
    }
}

/// Bytes before the payload of an [`Op::RecvMsgMulti`] buffer, its header, name room and
/// `control`. `None` past an `i32` count, as a result must fit one, on every `usize` width.
fn recv_msg_head(name: bool, control: u32) -> Option<usize> {
    let name_room = if name { ADDR_LEN } else { 0 };
    let head = (crate::msg::OUT_LEN + name_room).checked_add(control as usize)?;
    (head <= i32::MAX as usize).then_some(head)
}

/// Group index an op takes provided buffers from.
#[inline(always)]
fn group_of(op: &Op) -> Option<usize> {
    match op {
        Op::RecvMulti { group, .. } | Op::RecvMsgMulti { group, .. } => Some(group.0 as usize),
        _ => None,
    }
}

/// Provided buffer groups, one column entry per index.
struct Groups {
    entry: [Option<GroupEntry>; GROUPS],
    /// Ops in flight pushed against each index. An index is reused only at zero, so no
    /// completion of an earlier group hands back a later one's buffer.
    ops: [u32; GROUPS],
    /// Buffers each index lent the kernel, by bid, until a completion hands them back.
    holds: [Holds; GROUPS],
}

impl Groups {
    #[cfg(test)]
    pub(super) fn empty() -> Groups {
        Groups {
            entry: [None; GROUPS],
            ops: [0; GROUPS],
            holds: core::array::from_fn(|_| Holds::new()),
        }
    }

    /// An op that took from a group ended. A removed group goes with its last op.
    fn ended(&mut self, op: &Op) {
        let Some(g) = group_of(op) else { return };
        let Some(n) = self.ops.get_mut(g) else { return };
        *n = n.saturating_sub(1);
        let removed = self.entry[g].is_some_and(|e| e.removed);
        if *n == 0 && removed {
            self.drop_index(g);
        }
    }

    /// A completion of `op` handed buffer `bid` back.
    pub(super) fn handed_back(&mut self, op: &Op, bid: u16) {
        if let Some(h) = group_of(op).and_then(|g| self.holds.get_mut(g)) {
            h.remove(bid);
        }
    }

    /// Nothing can take from index `g` any more, so nothing it lent is held.
    fn drop_index(&mut self, g: usize) {
        self.entry[g] = None;
        self.holds[g].clear();
    }
}

/// Free slot `i` and bump its generation. One whose generation wraps retires instead, as a
/// reuse would let a key from 2^32 uses ago name the new op. Clears the chain fields, so a
/// push that joins no chain leaves them alone.
fn free_slot(
    slots: &mut [Slot],
    free: &mut u32,
    retired: &mut u32,
    behind: &mut u32,
    slot_index: u32,
) {
    let slot = &mut slots[slot_index as usize];
    if slot.behind != Behind::None {
        debug_assert!(*behind > 0);
        *behind = behind.saturating_sub(1);
    }
    (slot.state, slot.op, slot.behind) = (State::Free, Op::Nop, Behind::None);
    slot.member = Member::FIRST;
    (slot.after_chain, slot.void, slot.ahead) = (false, false, Ahead::Clear);
    (slot.heap_pos, slot.wait_next, slot.wait_next_gen) = (NONE, NONE, 0);
    slot.generation = slot.generation.wrapping_add(1);
    if slot.generation == 0 {
        slot.next = NONE;
        *retired += 1;
        return;
    }
    slot.next = *free;
    *free = slot_index;
}

/// Close the fd of a close that stood behind a chain as a nop, which ran or was cancelled
/// with the chain, so no close of it ran.
#[cfg(uring)]
fn close_after(op: &Op) {
    if let Op::Close { fd } = op {
        // SAFETY: the queue owns it since `Queue::close` and never closed it.
        drop(unsafe { OwnedFd::from_raw_fd(fd.raw()) });
    }
}

/// Close a descriptor an accept or open returned that nobody will see.
fn orphan(op: &Op, res: i32) {
    if res >= 0 && matches!(op, Op::Accept { .. } | Op::Open { .. } | Op::Open2 { .. }) {
        // SAFETY: fresh from the kernel and its completion is discarded, so nothing
        // else knows the number.
        drop(unsafe { OwnedFd::from_raw_fd(res) });
    }
}

/// One 4 KiB provided buffer ring page (256 entries).
///
/// Aligned only to 4 KiB. On systems whose runtime OS page size exceeds 4 KiB (such as
/// 16 KiB or 64 KiB kernels), [`Queue::add_group`] requires runtime page alignment, so
/// prefer [`Owned::with_rings`] with [`Queue::add_ring`] or memory aligned to the runtime
/// OS page size.
#[repr(C, align(4096))]
pub struct RingPage(pub [u8; PAGE]);

impl RingPage {
    /// A zeroed 4 KiB page.
    pub const ZERO: RingPage = RingPage([0; PAGE]);
}

const PAGE: usize = 4096;
/// `struct io_uring_buf` size.
const RING_ENTRY: usize = 16;

const _: () = assert!(PAGE.is_multiple_of(RING_ENTRY));

static CACHED_PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Runtime OS page size in bytes, always a power of two of at least 4 KiB.
pub(crate) fn page_size() -> usize {
    let cached = CACHED_PAGE_SIZE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    // SAFETY: `_SC_PAGESIZE` is a read-only POSIX query with no memory side effects.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let detected = normalize_page_size(raw);
    CACHED_PAGE_SIZE.store(detected, Ordering::Relaxed);
    detected
}

/// Normalize a raw `sysconf(_SC_PAGESIZE)` result, falling back to 4 KiB if invalid.
fn normalize_page_size(raw: libc::c_long) -> usize {
    let size = usize::try_from(raw).unwrap_or(0);
    if size >= PAGE && size <= u32::MAX as usize && size.is_power_of_two() {
        size
    } else {
        PAGE
    }
}

/// Runtime OS pages a provided ring of `entries` buffers takes, see [`Owned::with_rings`].
/// Asks the OS for its page size, [`ring_pages_for`] is `const`.
pub fn ring_pages(entries: usize) -> usize {
    ring_pages_for(entries, page_size())
}

/// [`ring_pages`] on an OS with pages of `page_bytes`.
pub const fn ring_pages_for(entries: usize, page_bytes: usize) -> usize {
    if page_bytes == 0 {
        return 0;
    }
    match page_bytes / RING_ENTRY {
        0 => entries.saturating_mul(RING_ENTRY).div_ceil(page_bytes),
        per_page => entries.div_ceil(per_page),
    }
}

/// Whether `entries` is a valid provided buffer ring entry count (power of two, 1..=32768).
fn valid_ring_entries(entries: u16) -> bool {
    entries.is_power_of_two()
}

/// Whether `addr` and `entries` satisfy provided buffer ring alignment and size rules
/// for a runtime page size of `page_bytes`.
fn valid_ring_group(addr: usize, entries: u16, page_bytes: usize) -> bool {
    addr != 0
        && valid_ring_entries(entries)
        && page_bytes >= PAGE
        && page_bytes.is_power_of_two()
        && addr.is_multiple_of(page_bytes)
}

/// Page-aligned slice reserved for one ring group inside the queue's ring pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RingSlice {
    page_offset: usize,
    pages: usize,
    byte_len: usize,
}

/// Compute the page-aligned slice for a new ring group of `entries` records.
fn plan_ring_slice(
    used_pages: usize,
    total_pages: usize,
    entries: u16,
    page_bytes: usize,
) -> Result<RingSlice, IoError> {
    if !valid_ring_entries(entries) {
        return Err(IoError::BadArena {
            bytes: entries as usize,
            buffer: 0,
        });
    }
    if page_bytes < PAGE || !page_bytes.is_power_of_two() {
        return Err(IoError::BadArena {
            bytes: page_bytes,
            buffer: PAGE,
        });
    }
    let pages = ring_pages_for(entries as usize, page_bytes);
    let Some(byte_len) = pages.checked_mul(page_bytes) else {
        return Err(IoError::BadArena {
            bytes: total_pages.saturating_mul(page_bytes),
            buffer: entries as usize * RING_ENTRY,
        });
    };
    let end_pages = used_pages.checked_add(pages);
    if end_pages.is_none_or(|end| end > total_pages) {
        return Err(IoError::BadArena {
            bytes: total_pages.saturating_mul(page_bytes),
            buffer: entries as usize * RING_ENTRY,
        });
    }
    Ok(RingSlice {
        page_offset: used_pages,
        pages,
        byte_len,
    })
}

/// Room a [`Op::Statx`] needs, including the kernel's reserve.
pub const STATX_LEN: usize = 256;
/// `STATX_BASIC_STATS`, the same bits on every target.
pub const STATX_BASIC_STATS: u32 = 0x7ff;
/// `STATX_MNT_ID`. Never set on Apple targets, which have no mount id.
pub const STATX_MNT_ID: u32 = 0x1000;
/// Fields every [`Op::Statx`] asks. Kernels since 5.8 fill the mount id unasked, older ones
/// leave it out of `stx_mask`.
pub const STATX_MASK: u32 = STATX_BASIC_STATS | STATX_MNT_ID;

const _: () = assert!(size_of::<Statx>() <= STATX_LEN);

/// The `struct statx` a [`Op::Statx`] wrote, if `bytes` holds one.
pub fn statx_of(bytes: &[u8]) -> Option<Statx> {
    if bytes.len() < size_of::<Statx>() {
        return None;
    }
    // SAFETY: length checked, plain integers, unaligned read.
    Some(unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<Statx>()) })
}

/// Address family of a `sockaddr`, a `u16` on Linux.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn family_of(bytes: &[u8]) -> Option<i32> {
    Some(u16::from_ne_bytes(bytes.get(0..2)?.try_into().ok()?).into())
}

/// Address family of a `sockaddr`, the byte after `sa_len` on Apple targets.
#[cfg(target_vendor = "apple")]
fn family_of(bytes: &[u8]) -> Option<i32> {
    Some((*bytes.get(1)?).into())
}

/// Address a [`Op::RecvFrom`] wrote, if an internet one.
pub fn addr_of(bytes: &[u8]) -> Option<SocketAddr> {
    let family = family_of(bytes)?;
    let port = u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?);
    match family {
        libc::AF_INET => {
            let ip: [u8; 4] = bytes.get(4..8)?.try_into().ok()?;
            Some(SocketAddr::from((ip, port)))
        }
        libc::AF_INET6 => {
            let flow = u32::from_be_bytes(bytes.get(4..8)?.try_into().ok()?);
            let ip: [u8; 16] = bytes.get(8..24)?.try_into().ok()?;
            let scope = u32::from_ne_bytes(bytes.get(24..28)?.try_into().ok()?);
            Some(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip.into(),
                port,
                flow,
                scope,
            )))
        }
        _ => None,
    }
}

/// Inline control room for [`Queue::push_control`].
pub const CONTROL_ROOM: usize = 64;

/// Bytes of room for a socket address, a `sockaddr_storage`. See [`addr_of`].
pub const ADDR_LEN: usize = size_of::<rustix::net::addr::SocketAddrStorage>();

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_proofs;
