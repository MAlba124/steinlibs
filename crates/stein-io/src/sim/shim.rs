//! Where the crate meets the fake kernel. Every call goes to the fake while a simulation
//! runs on this thread, and to the real one else, so the other unit tests notice nothing.
//!
//! Three layers. [`IoUring`] stands in for the ring's two queues and its enter. [`os`] and
//! [`rx`] are `libc` and `rustix` with the calls the crate makes replaced. The symbols
//! below them catch what `std` calls by itself, the close of an `OwnedFd` and the clock.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use io_uring::types::SubmitArgs;
use io_uring::{cqueue, squeue};

use super::kernel::{Kernel, Object, Owner, Span};
use super::mix::{Backing, Knob};
use super::ring::{Entry, Group, Reply};
use super::sock::sockaddr;
use super::{with, with_no_unwind};
use crate::queue::Mem;

fn refused(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}

/// A kernel result, negated errno below zero.
fn counted(res: i32) -> io::Result<usize> {
    usize::try_from(res).map_err(|_| refused(-res))
}

/// `io_uring::IoUring`, or a ring of the fake kernel. One a queue, so its size is no matter.
#[allow(clippy::large_enum_variant)]
pub(crate) enum IoUring {
    Real(io_uring::IoUring),
    Fake { ring: u32, fd: OwnedFd },
}

/// `io_uring::Builder`, keeping what the fake needs to know.
pub(crate) struct Builder {
    real: io_uring::Builder,
    mode: Backing,
    cq_entries: u32,
}

impl Builder {
    pub(crate) fn setup_single_issuer(&mut self) -> &mut Builder {
        self.real.setup_single_issuer();
        self
    }

    pub(crate) fn setup_defer_taskrun(&mut self) -> &mut Builder {
        self.real.setup_defer_taskrun();
        self.mode = Backing::Deferred;
        self
    }

    pub(crate) fn setup_coop_taskrun(&mut self) -> &mut Builder {
        self.real.setup_coop_taskrun();
        self.mode = Backing::Coop;
        self
    }

    pub(crate) fn setup_taskrun_flag(&mut self) -> &mut Builder {
        self.real.setup_taskrun_flag();
        self
    }

    pub(crate) fn setup_cqsize(&mut self, entries: u32) -> &mut Builder {
        self.real.setup_cqsize(entries);
        self.cq_entries = entries;
        self
    }

    pub(crate) fn setup_submit_all(&mut self) -> &mut Builder {
        self.real.setup_submit_all();
        self
    }

    pub(crate) fn build(&self, entries: u32) -> io::Result<IoUring> {
        match with(|kernel| kernel.ring_setup(entries, self.cq_entries, self.mode)) {
            // SAFETY: a number the fake kernel just opened, closed through it too.
            Some(Ok((fd, ring))) => Ok(IoUring::Fake {
                ring,
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            }),
            Some(Err(errno)) => Err(refused(errno)),
            None => self.real.build(entries).map(IoUring::Real),
        }
    }
}

/// The features the crate asks for.
pub(crate) enum Params<'ring> {
    Real(&'ring io_uring::Parameters),
    Fake { sq_entries: u32 },
}

impl Params<'_> {
    pub(crate) fn sq_entries(&self) -> u32 {
        match self {
            Params::Real(params) => params.sq_entries(),
            Params::Fake { sq_entries } => *sq_entries,
        }
    }

    pub(crate) fn is_feature_ext_arg(&self) -> bool {
        match self {
            Params::Real(params) => params.is_feature_ext_arg(),
            Params::Fake { .. } => true,
        }
    }

    pub(crate) fn is_feature_skip_cqe_on_success(&self) -> bool {
        match self {
            Params::Real(params) => params.is_feature_skip_cqe_on_success(),
            Params::Fake { .. } => true,
        }
    }

    pub(crate) fn is_feature_rw_cur_pos(&self) -> bool {
        match self {
            Params::Real(params) => params.is_feature_rw_cur_pos(),
            Params::Fake { .. } => true,
        }
    }
}

impl AsRawFd for IoUring {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            IoUring::Real(ring) => ring.as_raw_fd(),
            IoUring::Fake { fd, .. } => fd.as_raw_fd(),
        }
    }
}

/// Run `f` on the ring's record in the fake kernel.
fn on_ring<T: Default>(ring: u32, work: impl FnOnce(&mut Kernel, u32) -> T) -> T {
    with(|kernel| work(kernel, ring)).unwrap_or_default()
}

impl IoUring {
    pub(crate) fn builder() -> Builder {
        Builder {
            real: io_uring::IoUring::builder(),
            mode: Backing::Plain,
            cq_entries: 0,
        }
    }

    pub(crate) fn params(&self) -> Params<'_> {
        match self {
            IoUring::Real(ring) => Params::Real(ring.params()),
            IoUring::Fake { ring, .. } => Params::Fake {
                sq_entries: on_ring(*ring, |kernel, ring| {
                    kernel.rings[ring as usize].entries as u32
                }),
            },
        }
    }

    pub(crate) fn submission(&mut self) -> Submission<'_> {
        match self {
            IoUring::Real(ring) => Submission::Real(ring.submission()),
            IoUring::Fake { ring, .. } => {
                on_ring(*ring, Kernel::ring_look);
                Submission::Fake(*ring)
            }
        }
    }

    pub(crate) fn completion(&mut self) -> Completion<'_> {
        match self {
            IoUring::Real(ring) => Completion::Real(ring.completion()),
            IoUring::Fake { ring, .. } => {
                on_ring(*ring, Kernel::ring_look);
                // The tail is read once, what comes later is seen by the next look.
                let left = on_ring(*ring, |kernel, ring| kernel.rings[ring as usize].cq.len());
                Completion::Fake { ring: *ring, left }
            }
        }
    }

    pub(crate) fn submitter(&self) -> Submitter<'_> {
        match self {
            IoUring::Real(ring) => Submitter::Real(ring.submitter()),
            IoUring::Fake { ring, .. } => Submitter::Fake(*ring),
        }
    }

    pub(crate) fn submit(&self) -> io::Result<usize> {
        self.submit_and_wait(0)
    }

    pub(crate) fn submit_and_wait(&self, want: usize) -> io::Result<usize> {
        match self {
            IoUring::Real(ring) => ring.submit_and_wait(want),
            IoUring::Fake { ring, .. } => fake_submit(*ring, want, None),
        }
    }
}

/// `Submitter::submit_and_wait` and `submit_with_args` of `io-uring` 0.7.15.
fn fake_submit(ring: u32, want: usize, timeout: Option<u64>) -> io::Result<usize> {
    counted(on_ring(ring, |kernel, ring| {
        let len = kernel.rings[ring as usize].sq.len() as u32;
        let overflowed = !kernel.rings[ring as usize].overflow.is_empty();
        let get = want > 0 || overflowed || kernel.ring_taskrun(ring);
        let until = timeout.map(|nanos| kernel.now.saturating_add(nanos));
        kernel.ring_enter(ring, len, want as u32, u32::from(get), until)
    }))
}

/// `squeue::PushError`, which only its own crate can make.
#[derive(Debug)]
pub(crate) struct Full;

pub(crate) enum Submission<'ring> {
    Real(squeue::SubmissionQueue<'ring>),
    Fake(u32),
}

impl Submission<'_> {
    /// # Safety
    ///
    /// As `SubmissionQueue::push`, what the entry names outlives the operation.
    pub(crate) unsafe fn push(&mut self, entry: &squeue::Entry) -> Result<(), Full> {
        let ring = match self {
            // SAFETY: the caller's promise.
            Submission::Real(queue) => return unsafe { queue.push(entry) }.map_err(|_| Full),
            Submission::Fake(ring) => *ring,
        };
        // SAFETY: both are the kernel's 64 byte entry, plain integers.
        let entry = unsafe { core::ptr::read((&raw const *entry).cast::<Entry>()) };
        let pushed = on_ring(ring, |kernel, ring| {
            let queue = &mut kernel.rings[ring as usize];
            let room = queue.sq.len() < queue.entries;
            if room {
                queue.sq.push(entry);
            } else {
                kernel.saw("sq full");
            }
            room
        });
        match pushed {
            true => Ok(()),
            false => Err(Full),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Submission::Real(queue) => queue.len(),
            Submission::Fake(ring) => {
                on_ring(*ring, |kernel, ring| kernel.rings[ring as usize].sq.len())
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn is_full(&self) -> bool {
        match self {
            Submission::Real(queue) => queue.is_full(),
            Submission::Fake(ring) => on_ring(*ring, |kernel, ring| {
                let queue = &kernel.rings[ring as usize];
                let full = queue.sq.len() >= queue.entries;
                if full {
                    kernel.saw("chain fills sq");
                }
                full
            }),
        }
    }

    pub(crate) fn taskrun(&self) -> bool {
        match self {
            Submission::Real(queue) => queue.taskrun(),
            Submission::Fake(ring) => on_ring(*ring, Kernel::ring_taskrun),
        }
    }

    pub(crate) fn cq_overflow(&self) -> bool {
        match self {
            Submission::Real(queue) => queue.cq_overflow(),
            Submission::Fake(ring) => on_ring(*ring, |kernel, ring| {
                !kernel.rings[ring as usize].overflow.is_empty()
            }),
        }
    }
}

pub(crate) enum Completion<'ring> {
    Real(cqueue::CompletionQueue<'ring>),
    Fake { ring: u32, left: usize },
}

impl Completion<'_> {
    pub(crate) fn next(&mut self) -> Option<cqueue::Entry> {
        match self {
            Completion::Real(queue) => queue.next(),
            Completion::Fake { left: 0, .. } => None,
            Completion::Fake { ring, left } => {
                *left -= 1;
                let take =
                    |kernel: &mut Kernel, ring: u32| kernel.rings[ring as usize].cq.pop_front();
                let reply: Reply = on_ring(*ring, take)?;
                // SAFETY: both are the kernel's 16 byte completion, plain integers.
                Some(unsafe { core::ptr::read((&raw const reply).cast::<cqueue::Entry>()) })
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Completion::Real(queue) => queue.is_empty(),
            Completion::Fake { left, .. } => *left == 0,
        }
    }

    pub(crate) fn overflow(&self) -> u32 {
        match self {
            Completion::Real(queue) => queue.overflow(),
            Completion::Fake { .. } => 0,
        }
    }
}

pub(crate) enum Submitter<'ring> {
    Real(io_uring::Submitter<'ring>),
    Fake(u32),
}

impl Submitter<'_> {
    /// # Safety
    ///
    /// As `Submitter::enter`.
    pub(crate) unsafe fn enter<Arg>(
        &self,
        submit: u32,
        want: u32,
        flags: u32,
        arg: Option<&Arg>,
    ) -> io::Result<usize> {
        match self {
            // SAFETY: the caller's promise.
            Submitter::Real(real) => unsafe { real.enter::<Arg>(submit, want, flags, arg) },
            Submitter::Fake(ring) => counted(on_ring(*ring, |kernel, ring| {
                kernel.saw("submit before chain");
                kernel.ring_enter(ring, submit, want, flags, None)
            })),
        }
    }

    pub(crate) fn submit_with_args(
        &self,
        want: usize,
        args: &SubmitArgs<'_, '_>,
    ) -> io::Result<usize> {
        let ring = match self {
            Submitter::Real(real) => return real.submit_with_args(want, args),
            Submitter::Fake(ring) => *ring,
        };
        // SAFETY: `SubmitArgs` is the kernel's `io_uring_getevents_arg`, a mask, its size, a
        // pad and the address of a timespec that `args` borrows, so it is alive.
        let nanos = unsafe {
            let words = core::ptr::read((&raw const *args).cast::<[u64; 3]>());
            let spec = *(words[2] as usize as *const [u64; 2]);
            spec[0]
                .saturating_mul(1_000_000_000)
                .saturating_add(spec[1])
        };
        fake_submit(ring, want, Some(nanos))
    }

    pub(crate) fn register_buffers_sparse(&self, count: u32) -> io::Result<()> {
        match self {
            Submitter::Real(real) => real.register_buffers_sparse(count),
            Submitter::Fake(ring) => {
                on_ring(*ring, |kernel, ring| {
                    kernel.rings[ring as usize].fixed = vec![Span::EMPTY; count as usize];
                });
                Ok(())
            }
        }
    }

    /// # Safety
    ///
    /// As `Submitter::register_buffers_update`.
    pub(crate) unsafe fn register_buffers_update(
        &self,
        at: u32,
        buffers: &[libc::iovec],
        tags: Option<&[u64]>,
    ) -> io::Result<()> {
        match self {
            Submitter::Real(real) => {
                // SAFETY: the caller's promise.
                unsafe { real.register_buffers_update(at, buffers, tags) }.map(drop)
            }
            Submitter::Fake(ring) => {
                on_ring(*ring, |kernel, ring| {
                    let fixed = &mut kernel.rings[ring as usize].fixed;
                    for (slot, buffer) in fixed[at as usize..].iter_mut().zip(buffers) {
                        *slot = Span {
                            at: buffer.iov_base as usize,
                            len: buffer.iov_len,
                        };
                    }
                });
                Ok(())
            }
        }
    }

    /// # Safety
    ///
    /// As `Submitter::register_buf_ring_with_flags`.
    pub(crate) unsafe fn register_buf_ring_with_flags(
        &self,
        base: u64,
        entries: u16,
        id: u16,
        flags: u16,
    ) -> io::Result<()> {
        match self {
            Submitter::Real(real) => {
                // SAFETY: the caller's promise.
                unsafe { real.register_buf_ring_with_flags(base, entries, id, flags) }
            }
            Submitter::Fake(ring) => {
                let taken = on_ring(*ring, |kernel, ring| {
                    let groups = &mut kernel.rings[ring as usize].groups;
                    let taken = groups.iter().any(|group| group.id == id);
                    if !taken {
                        groups.push(Group {
                            id,
                            base: base as usize,
                            entries,
                            head: 0,
                        });
                    }
                    taken
                });
                match taken {
                    true => Err(refused(libc::EEXIST)),
                    false => Ok(()),
                }
            }
        }
    }

    pub(crate) fn unregister_buf_ring(&self, id: u16) -> io::Result<()> {
        match self {
            Submitter::Real(real) => real.unregister_buf_ring(id),
            Submitter::Fake(ring) => {
                on_ring(*ring, |kernel, ring| {
                    kernel.rings[ring as usize]
                        .groups
                        .retain(|group| group.id != id);
                });
                Ok(())
            }
        }
    }

    pub(crate) fn register_files_sparse(&self, count: u32) -> io::Result<()> {
        match self {
            Submitter::Real(real) => real.register_files_sparse(count),
            // The fixed file table is not modelled.
            Submitter::Fake(_) => Err(refused(libc::EINVAL)),
        }
    }

    pub(crate) fn register_files_update(&self, at: u32, fds: &[RawFd]) -> io::Result<usize> {
        match self {
            Submitter::Real(real) => real.register_files_update(at, fds),
            Submitter::Fake(_) => Err(refused(libc::ENXIO)),
        }
    }
}

fn set_errno(errno: i32) {
    // SAFETY: the calling thread's own errno.
    unsafe { *libc::__errno_location() = errno };
}

/// A kernel result as a libc wrapper gives it.
fn answer(res: i32) -> isize {
    if res < 0 {
        set_errno(-res);
        return -1;
    }
    res as isize
}

fn span(at: *const libc::c_void, len: usize) -> Span {
    Span {
        at: at as usize,
        len,
    }
}

impl Kernel {
    /// A call on an open file. A signal interrupts one that sleeps, see signal(7), which
    /// a call on a file may while the others of the crate do not wait.
    fn call(&mut self, fd: RawFd, work: impl FnOnce(&mut Kernel, u32) -> i32) -> i32 {
        let sleeps = matches!(self.object_of(fd), Some(Object::File { .. } | Object::Dir));
        if sleeps && self.strikes(Knob::eintr) {
            return -libc::EINTR;
        }
        self.races();
        let res = match self.desc_of(fd) {
            Some(desc) => work(self, desc),
            None => -libc::EBADF,
        };
        super::kernel::note!(self, "   call on fd {fd} gives {res}");
        res
    }

    /// [`Kernel::call`] of a kind that sleeps on a blocking descriptor with nothing there,
    /// unless a flag says not to. The queue has one thread, which would hang.
    fn socket_call(
        &mut self,
        fd: RawFd,
        flags: i32,
        work: impl FnOnce(&mut Kernel, u32) -> i32,
    ) -> i32 {
        let res = self.call(fd, work);
        self.may_block(fd, flags & libc::MSG_DONTWAIT != 0, res);
        res
    }

    fn may_block(&mut self, fd: RawFd, flagged: bool, res: i32) {
        let blocks = [-libc::EAGAIN, -libc::EINPROGRESS].contains(&res);
        let blocking = |desc: u32| !self.descs[desc as usize].nonblock;
        if blocks && !flagged && self.desc_of(fd).is_some_and(blocking) {
            self.fail(format!("a call on blocking fd {fd} hangs"));
        }
    }

    /// A call on a path.
    fn path_call(
        &mut self,
        path: *const libc::c_char,
        work: impl FnOnce(&mut Kernel, Vec<u8>) -> i32,
    ) -> i32 {
        if self.strikes(Knob::eintr) {
            return -libc::EINTR;
        }
        let name = self.path_in(path as usize, "a path call");
        let res = work(self, name);
        super::kernel::note!(self, "   path call gives {res}");
        res
    }

    fn receive_message(&mut self, desc: u32, header: *mut libc::msghdr) -> i32 {
        // SAFETY: the caller passes a header and one iovec that outlive the call.
        let (data, name) = unsafe { (*(*header).msg_iov, (*header).msg_name) };
        let got = self.receive(desc, span(data.iov_base, data.iov_len), "recvmsg");
        if got.res < 0 {
            return got.res;
        }
        let from = got.from.map(sockaddr).filter(|_| !name.is_null());
        if let Some(from) = from {
            self.copy_out(name as usize, &from, "recvmsg");
        }
        // SAFETY: as above.
        unsafe {
            (*header).msg_namelen = if from.is_some() { 16 } else { 0 };
            (*header).msg_controllen = 0;
            (*header).msg_flags = got.flags as i32;
        }
        got.res
    }
}

/// A `preadv2` or `pwritev2` with `RWF_NOWAIT`.
pub(crate) fn nowait(fd: RawFd, mem: Mem, at: u64, write: bool) -> i32 {
    let data = span(mem.ptr().cast(), mem.len());
    let run = |kernel: &mut Kernel| {
        kernel.call(fd, |kernel, desc| {
            let file = matches!(kernel.object(desc), Object::File { .. });
            if file && kernel.strikes(Knob::punt) {
                return -libc::EAGAIN;
            }
            if kernel.old_pipe(desc) {
                super::tally("a pipe has no RWF_NOWAIT");
                return -libc::EOPNOTSUPP;
            }
            match write {
                true => kernel.write(desc, at as i64, data, "pwritev2"),
                false => kernel.read(desc, at as i64, data, "preadv2"),
            }
        })
    };
    loop {
        match with(run) {
            Some(res) if res != -libc::EINTR => return res,
            None => return -libc::ENOSYS,
            _ => {}
        }
    }
}

impl Kernel {
    /// Whether this pipe is of a kernel that cannot read or write it with `RWF_NOWAIT`.
    fn old_pipe(&self, desc: u32) -> bool {
        let (Object::PipeRead(pipe) | Object::PipeWrite(pipe)) = self.object(desc) else {
            return false;
        };
        let draw = super::rng::scramble(u64::from(pipe) ^ 0x01d) % 1000;
        draw < u64::from(self.mix.get(Knob::old_pipe))
    }
}

/// An `openat2`.
pub(crate) fn open(_dir: RawFd, path: Mem, flags: u32) -> i32 {
    let run = |kernel: &mut Kernel| {
        kernel.path_call(path.ptr().cast(), |kernel, name| {
            kernel.open_path(&name, flags as i32)
        })
    };
    loop {
        match with(run) {
            Some(res) if res != -libc::EINTR => return res,
            None => return -libc::ENOSYS,
            _ => {}
        }
    }
}

/// `libc` with the crate's calls replaced.
pub(crate) mod os {
    pub(crate) use ::libc::*;

    use super::{answer, sockaddr, span};
    use crate::sim::kernel::Object;
    use crate::sim::with;

    /// Calls answered by the fake kernel, or by the real function of the same name.
    macro_rules! calls {
        ($(fn $name:ident($($arg:ident: $kind:ty),*) -> $ret:ty = $body:expr;)*) => {$(
            pub(crate) unsafe fn $name($($arg: $kind),*) -> $ret {
                match with($body) {
                    Some(res) => answer(res) as $ret,
                    // SAFETY: the caller's promise.
                    None => unsafe { ::libc::$name($($arg),*) },
                }
            }
        )*};
    }

    calls! {
        fn recv(fd: c_int, buf: *mut c_void, len: size_t, flags: c_int) -> ssize_t =
            |kernel| kernel.socket_call(fd, flags, |kernel, desc| kernel.receive(desc, span(buf, len), "recv").res);
        fn send(fd: c_int, buf: *const c_void, len: size_t, flags: c_int) -> ssize_t =
            |kernel| kernel.socket_call(fd, flags, |kernel, desc| kernel.transmit(desc, span(buf, len), None, "send"));
        fn recvmsg(fd: c_int, header: *mut msghdr, flags: c_int) -> ssize_t =
            |kernel| kernel.socket_call(fd, flags, |kernel, desc| kernel.receive_message(desc, header));
        fn read(fd: c_int, buf: *mut c_void, len: size_t) -> ssize_t =
            |kernel| kernel.socket_call(fd, 0, |kernel, desc| kernel.read(desc, -1, span(buf, len), "read"));
        fn write(fd: c_int, buf: *const c_void, len: size_t) -> ssize_t =
            |kernel| kernel.socket_call(fd, 0, |kernel, desc| kernel.write(desc, -1, span(buf, len), "write"));
        fn pread64(fd: c_int, buf: *mut c_void, len: size_t, at: off64_t) -> ssize_t =
            |kernel| kernel.call(fd, |kernel, desc| kernel.pread(desc, at, span(buf, len)));
        fn pwrite64(fd: c_int, buf: *const c_void, len: size_t, at: off64_t) -> ssize_t =
            |kernel| kernel.call(fd, |kernel, desc| kernel.pwrite(desc, at, span(buf, len)));
        fn ftruncate64(fd: c_int, len: off64_t) -> c_int =
            |kernel| kernel.call(fd, |kernel, desc| kernel.resize(desc, len as u64, true));
        fn fallocate64(fd: c_int, mode: c_int, at: off64_t, len: off64_t) -> c_int =
            |kernel| kernel.call(fd, |kernel, desc| kernel.resize(desc, (at + len) as u64, false));
        fn fsync(fd: c_int) -> c_int =
            |kernel| kernel.call(fd, |kernel, desc| kernel.sync(desc));
        fn fdatasync(fd: c_int) -> c_int =
            |kernel| kernel.call(fd, |kernel, desc| kernel.sync(desc));
        fn sync_file_range(fd: c_int, at: off64_t, len: off64_t, flags: c_uint) -> c_int =
            |kernel| kernel.call(fd, |kernel, desc| kernel.sync(desc));
        fn setsockopt(fd: c_int, level: c_int, name: c_int, value: *const c_void, len: socklen_t) -> c_int =
            |kernel| kernel.call(fd, |_, _| 0);
        fn renameat(from_dir: c_int, from: *const c_char, to_dir: c_int, to: *const c_char) -> c_int =
            |kernel| kernel.path_call(from, |kernel, name| {
                let to = kernel.path_in(to as usize, "rename");
                kernel.rename_path(&name, &to)
            });
        fn unlinkat(dir: c_int, path: *const c_char, flags: c_int) -> c_int =
            |kernel| kernel.path_call(path, |kernel, name| {
                kernel.unlink_path(&name, flags & AT_REMOVEDIR != 0)
            });
        fn mkdirat(dir: c_int, path: *const c_char, mode: mode_t) -> c_int =
            |kernel| kernel.path_call(path, |kernel, name| kernel.make_dir(&name));
        fn openat64(dir: c_int, path: *const c_char, flags: c_int, mode: c_uint) -> c_int =
            |kernel| kernel.path_call(path, |kernel, name| kernel.open_path(&name, flags));
        fn statx(dir: c_int, path: *const c_char, flags: c_int, mask: c_uint, out: *mut statx) -> c_int =
            |kernel| kernel.path_call(path, |kernel, name| {
                kernel.stat_into(dir, &name, out as usize, "statx")
            });
        fn epoll_ctl(epoll: c_int, op: c_int, fd: c_int, event: *mut epoll_event) -> c_int =
            |kernel| {
                // SAFETY: the caller passes an event that outlives the call.
                let (events, data) = unsafe { ((*event).events, (*event).u64) };
                kernel.epoll_ctl(epoll, op, fd, events, data)
            };
    }

    pub(crate) unsafe fn connect(fd: c_int, to: *const sockaddr, len: socklen_t) -> c_int {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            let to = kernel.copy_in(span(to.cast(), len as usize), "connect");
            let to = crate::queue::addr_of(&to);
            kernel.socket_call(fd, 0, |kernel, desc| match to {
                Some(to) => kernel.connect(desc, to),
                None => -EAFNOSUPPORT,
            })
        };
        match with(run) {
            Some(res) => answer(res) as c_int,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::connect(fd, to, len) },
        }
    }

    pub(crate) unsafe fn sendto(
        fd: c_int,
        buf: *const c_void,
        size: size_t,
        flags: c_int,
        to: *const sockaddr,
        len: socklen_t,
    ) -> ssize_t {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            let to = kernel.copy_in(span(to.cast(), len as usize), "sendto");
            let to = crate::queue::addr_of(&to);
            kernel.socket_call(fd, flags, |kernel, desc| {
                kernel.transmit(desc, span(buf, size), to, "sendto")
            })
        };
        match with(run) {
            Some(res) => answer(res),
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::sendto(fd, buf, size, flags, to, len) },
        }
    }

    pub(crate) unsafe fn recvfrom(
        fd: c_int,
        buf: *mut c_void,
        size: size_t,
        flags: c_int,
        name: *mut sockaddr,
        len: *mut socklen_t,
    ) -> ssize_t {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            kernel.socket_call(fd, flags, |kernel, desc| {
                let got = kernel.receive(desc, span(buf, size), "recvfrom");
                let from = got.from.map(sockaddr).unwrap_or_default();
                if got.res >= 0 {
                    kernel.copy_out(name as usize, &from, "recvfrom");
                    let filled: u32 = if got.from.is_some() { 16 } else { 0 };
                    kernel.copy_out(len as usize, &filled.to_ne_bytes(), "recvfrom");
                }
                got.res
            })
        };
        match with(run) {
            Some(res) => answer(res),
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::recvfrom(fd, buf, size, flags, name, len) },
        }
    }

    pub(crate) unsafe fn sendmsg(fd: c_int, header: *const msghdr, flags: c_int) -> ssize_t {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            // SAFETY: the caller passes a header and one iovec that outlive the call.
            let (head, data) = unsafe { (*header, *(*header).msg_iov) };
            let to = match head.msg_name.is_null() {
                true => None,
                false => {
                    let name = span(head.msg_name, head.msg_namelen as usize);
                    crate::queue::addr_of(&kernel.copy_in(name, "sendmsg"))
                }
            };
            kernel.socket_call(fd, flags, |kernel, desc| {
                kernel.touch(span(head.msg_control, head.msg_controllen), "sendmsg");
                kernel.transmit(desc, span(data.iov_base, data.iov_len), to, "sendmsg")
            })
        };
        match with(run) {
            Some(res) => answer(res),
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::sendmsg(fd, header, flags) },
        }
    }

    pub(crate) unsafe fn accept4(
        fd: c_int,
        name: *mut sockaddr,
        len: *mut socklen_t,
        flags: c_int,
    ) -> c_int {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            // The flags are for the new socket.
            kernel.socket_call(fd, 0, |kernel, desc| {
                match kernel.accept(desc, flags & SOCK_NONBLOCK != 0) {
                    Ok((new, stream)) => {
                        if !name.is_null() {
                            let peer = sockaddr(kernel.streams[stream as usize].peer);
                            kernel.copy_out(name as usize, &peer, "accept4");
                            kernel.copy_out(len as usize, &16u32.to_ne_bytes(), "accept4");
                        }
                        new
                    }
                    Err(errno) => errno,
                }
            })
        };
        match with(run) {
            Some(res) => answer(res) as c_int,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::accept4(fd, name, len, flags) },
        }
    }

    pub(crate) unsafe fn splice(
        from: c_int,
        from_at: *mut loff_t,
        to: c_int,
        to_at: *mut loff_t,
        len: size_t,
        flags: c_uint,
    ) -> ssize_t {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            // SAFETY: null or an offset that outlives the call.
            let at = match from_at.is_null() {
                true => -1,
                false => unsafe { *from_at },
            };
            let res = kernel.call(to, |kernel, target| match kernel.desc_of(from) {
                Some(source) => kernel.splice(source, at, target, len as u32),
                None => -EBADF,
            });
            // The flag keeps only the pipe from blocking, see splice(2).
            for fd in [from, to] {
                let socket = matches!(kernel.object_of(fd), Some(Object::Stream(_)));
                kernel.may_block(fd, flags & SPLICE_F_NONBLOCK != 0 && !socket, res);
            }
            res
        };
        match with(run) {
            Some(res) => answer(res),
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::splice(from, from_at, to, to_at, len, flags) },
        }
    }

    /// Returns the error itself, as the real one does.
    pub(crate) unsafe fn posix_fadvise64(
        fd: c_int,
        at: off64_t,
        len: off64_t,
        how: c_int,
    ) -> c_int {
        match with(|kernel| kernel.object_of(fd)) {
            Some(Some(_)) => 0,
            Some(None) => EBADF,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::posix_fadvise64(fd, at, len, how) },
        }
    }

    /// The crate only asks whether there is a peer.
    pub(crate) unsafe fn getpeername(fd: c_int, to: *mut sockaddr, len: *mut socklen_t) -> c_int {
        match with(|kernel| kernel.peer_of(fd)) {
            Some(peer) => answer(peer.map_or_else(|errno| -errno, |_| 0)) as c_int,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::getpeername(fd, to, len) },
        }
    }

    pub(crate) unsafe fn getsockopt(
        fd: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        len: *mut socklen_t,
    ) -> c_int {
        match with(|kernel| kernel.socket_error(fd)) {
            Some(Ok(error)) => {
                // SAFETY: the crate asks for `SO_ERROR` only, an int.
                unsafe { *value.cast::<c_int>() = error };
                0
            }
            Some(Err(errno)) => answer(-errno) as c_int,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::getsockopt(fd, level, name, value, len) },
        }
    }

    pub(crate) unsafe fn poll(fds: *mut pollfd, count: nfds_t, timeout: c_int) -> c_int {
        let run = |kernel: &mut crate::sim::kernel::Kernel| {
            // SAFETY: the crate polls one descriptor that outlives the call.
            let one = unsafe { &mut *fds };
            one.revents = kernel.poll_now(one.fd, u32::from(one.events as u16)) as i16;
            i32::from(one.revents != 0)
        };
        match with(run) {
            Some(res) => res,
            // SAFETY: the caller's promise.
            None => unsafe { ::libc::poll(fds, count, timeout) },
        }
    }

    pub(crate) unsafe fn fstat64(fd: c_int, out: *mut stat64) -> c_int {
        let kind = match with(|kernel| kernel.object_of(fd)) {
            // SAFETY: the caller's promise.
            None => return unsafe { ::libc::fstat64(fd, out) },
            Some(None) => return answer(-EBADF) as c_int,
            Some(Some(object)) => match object {
                Object::Stream(_) | Object::Listener(_) | Object::Dgram(_) => S_IFSOCK,
                Object::PipeRead(_) | Object::PipeWrite(_) => S_IFIFO,
                Object::File { .. } => S_IFREG,
                Object::Dir => S_IFDIR,
                _ => 0,
            },
        };
        // SAFETY: room for one, all zeros is a value.
        unsafe {
            out.write(core::mem::zeroed());
            (*out).st_mode = kind | 0o600;
        }
        0
    }
}

impl Kernel {
    /// The error a stream has pending, which taking clears.
    pub(super) fn stream_error(&mut self, desc: u32) -> i32 {
        match self.object(desc) {
            Object::Stream(index) => core::mem::take(&mut self.streams[index as usize].error),
            _ => 0,
        }
    }

    /// `getpeername(2)`. A connection that failed, was reset or still runs has no peer, see
    /// `inet_getname`.
    pub(super) fn peer_of(&mut self, fd: RawFd) -> Result<std::net::SocketAddr, i32> {
        self.races();
        match self.object_of(fd) {
            Some(Object::Stream(index)) => match &self.streams[index as usize] {
                stream if stream.dead || stream.phase != super::sock::Phase::Open => {
                    Err(libc::ENOTCONN)
                }
                stream => Ok(stream.peer),
            },
            Some(Object::Listener(_) | Object::Dgram(_)) => Err(libc::ENOTCONN),
            Some(_) => Err(libc::ENOTSOCK),
            None => Err(libc::EBADF),
        }
    }

    /// `SO_ERROR`, which clears it.
    pub(super) fn socket_error(&mut self, fd: RawFd) -> Result<i32, i32> {
        self.races();
        match self.object_of(fd) {
            Some(Object::Stream(_)) => {
                let desc = self.desc_of(fd).ok_or(libc::EBADF)?;
                Ok(self.stream_error(desc))
            }
            Some(Object::Listener(_) | Object::Dgram(_)) => Ok(0),
            Some(_) => Err(libc::ENOTSOCK),
            None => Err(libc::EBADF),
        }
    }

    fn pread(&mut self, desc: u32, at: i64, into: Span) -> i32 {
        match self.object(desc) {
            Object::File { .. } | Object::Dir => self.read(desc, at, into, "pread"),
            _ => -libc::ESPIPE,
        }
    }

    fn pwrite(&mut self, desc: u32, at: i64, from: Span) -> i32 {
        match self.object(desc) {
            Object::File { .. } | Object::Dir => self.write(desc, at, from, "pwrite"),
            _ => -libc::ESPIPE,
        }
    }

    fn duplicate(&mut self, fd: RawFd) -> i32 {
        match self.desc_of(fd) {
            Some(desc) => self.install(desc, Owner::Crate),
            None => -libc::EBADF,
        }
    }
}

/// `rustix` with the crate's calls replaced.
pub(crate) mod rx {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

    use ::rustix::io::Errno;

    use crate::sim::kernel::{Kernel, Object, Owner};
    use crate::sim::with;

    fn errno(res: i32) -> Errno {
        Errno::from_raw_os_error(-res)
    }

    /// A new number of the fake kernel.
    fn fresh(res: i32) -> Result<OwnedFd, Errno> {
        match res < 0 {
            true => Err(errno(res)),
            // SAFETY: just opened, closed through the fake kernel too.
            false => Ok(unsafe { OwnedFd::from_raw_fd(res) }),
        }
    }

    fn opened(object: Object) -> impl FnOnce(&mut Kernel) -> i32 {
        move |kernel| kernel.open(object, true, Owner::Crate)
    }

    pub(crate) mod event {
        pub(crate) use ::rustix::event::*;

        use super::*;

        pub(crate) fn eventfd(count: u32, flags: EventfdFlags) -> Result<OwnedFd, Errno> {
            match with(opened(Object::Event)) {
                Some(res) => fresh(res),
                None => ::rustix::event::eventfd(count, flags),
            }
        }

        pub(crate) mod epoll {
            pub(crate) use ::rustix::event::epoll::*;

            use core::mem::MaybeUninit;

            use ::rustix::time::Timespec;

            use super::*;

            /// The events filled and the room left, as `Buffer::Output` of a slice.
            type Filled<'room> = (&'room mut [Event], &'room mut [MaybeUninit<Event>]);

            pub(crate) fn create(flags: CreateFlags) -> Result<OwnedFd, Errno> {
                match with(opened(Object::Epoll)) {
                    Some(res) => fresh(res),
                    None => ::rustix::event::epoll::create(flags),
                }
            }

            pub(crate) fn add(
                epoll: impl AsFd,
                source: impl AsFd,
                data: EventData,
                flags: EventFlags,
            ) -> Result<(), Errno> {
                let (set, fd) = (epoll.as_fd().as_raw_fd(), source.as_fd().as_raw_fd());
                let run = |kernel: &mut Kernel| {
                    kernel.epoll_ctl(set, libc::EPOLL_CTL_ADD, fd, flags.bits(), data.u64())
                };
                match with(run) {
                    Some(0) => Ok(()),
                    Some(res) => Err(errno(res)),
                    None => ::rustix::event::epoll::add(epoll, source, data, flags),
                }
            }

            pub(crate) fn wait<'room>(
                epoll: impl AsFd,
                room: &'room mut [MaybeUninit<Event>],
                timeout: Option<&Timespec>,
            ) -> Result<Filled<'room>, Errno> {
                let set = epoll.as_fd().as_raw_fd();
                // What `rustix` says of one too long for `epoll_wait` over libc.
                let most = i32::MAX as i64 / 1000;
                if timeout.is_some_and(|spec| spec.tv_sec > most) && crate::sim::active() {
                    return Err(Errno::INVAL);
                }
                let run = |kernel: &mut Kernel| {
                    let nanos =
                        |spec: &Timespec| spec.tv_sec as u64 * 1_000_000_000 + spec.tv_nsec as u64;
                    let until = timeout.map(|spec| kernel.now.saturating_add(nanos(spec)));
                    kernel.epoll_wait(set, room.len(), until)
                };
                let events = match with(run) {
                    Some(events) => events.map_err(errno)?,
                    None => return ::rustix::event::epoll::wait(epoll, room, timeout),
                };
                for (slot, (flags, data)) in room.iter_mut().zip(&events) {
                    slot.write(Event {
                        flags: EventFlags::from_bits_retain(*flags),
                        data: EventData::new_u64(*data),
                    });
                }
                let (filled, left) = room.split_at_mut(events.len());
                // SAFETY: the loop above wrote as many as there are events.
                Ok((unsafe { filled.assume_init_mut() }, left))
            }
        }
    }

    pub(crate) mod time {
        pub(crate) use ::rustix::time::*;

        use super::*;

        pub(crate) fn timerfd_create(
            clock: TimerfdClockId,
            flags: TimerfdFlags,
        ) -> Result<OwnedFd, Errno> {
            match with(opened(Object::Timer)) {
                Some(res) => fresh(res),
                None => ::rustix::time::timerfd_create(clock, flags),
            }
        }

        pub(crate) fn timerfd_settime(
            fd: impl AsFd,
            flags: TimerfdTimerFlags,
            spec: &Itimerspec,
        ) -> Result<Itimerspec, Errno> {
            let number = fd.as_fd().as_raw_fd();
            let after = spec.it_value.tv_sec as u64 * 1_000_000_000 + spec.it_value.tv_nsec as u64;
            let run = |kernel: &mut Kernel| match kernel.desc_of(number) {
                Some(desc) => {
                    let due = if after == 0 { 0 } else { kernel.now + after };
                    kernel.descs[desc as usize].word = due;
                    true
                }
                None => false,
            };
            match with(run) {
                Some(true) => Ok(Itimerspec {
                    it_interval: spec.it_interval,
                    it_value: spec.it_value,
                }),
                Some(false) => Err(Errno::BADF),
                None => ::rustix::time::timerfd_settime(fd, flags, spec),
            }
        }
    }

    pub(crate) mod io {
        pub(crate) use ::rustix::io::*;

        use super::super::span;
        use super::*;

        pub(crate) fn read(fd: impl AsFd, room: &mut [u8]) -> Result<usize> {
            let number = fd.as_fd().as_raw_fd();
            let into = span(room.as_ptr().cast(), room.len());
            match with(|kernel| {
                kernel.call(number, |kernel, desc| kernel.read(desc, -1, into, "read"))
            }) {
                Some(res) if res < 0 => Err(errno(res)),
                Some(res) => Ok(res as usize),
                None => ::rustix::io::read(fd, room),
            }
        }

        pub(crate) fn write(fd: impl AsFd, bytes: &[u8]) -> Result<usize> {
            let number = fd.as_fd().as_raw_fd();
            let from = span(bytes.as_ptr().cast(), bytes.len());
            match with(|kernel| {
                kernel.call(number, |kernel, desc| kernel.write(desc, -1, from, "write"))
            }) {
                Some(res) if res < 0 => Err(errno(res)),
                Some(res) => Ok(res as usize),
                None => ::rustix::io::write(fd, bytes),
            }
        }

        pub(crate) fn fcntl_dupfd_cloexec(fd: impl AsFd, min: i32) -> Result<OwnedFd> {
            let number = fd.as_fd().as_raw_fd();
            match with(|kernel| kernel.duplicate(number)) {
                Some(res) => fresh(res),
                None => ::rustix::io::fcntl_dupfd_cloexec(fd, min),
            }
        }
    }

    pub(crate) mod pipe {
        pub(crate) use ::rustix::pipe::*;

        use super::*;

        pub(crate) fn pipe_with(flags: PipeFlags) -> Result<(OwnedFd, OwnedFd), Errno> {
            let nonblock = flags.contains(PipeFlags::NONBLOCK);
            let run = |kernel: &mut Kernel| {
                let pipe = kernel.add_pipe(false, false);
                let reader = kernel.open(Object::PipeRead(pipe), nonblock, Owner::Crate);
                let writer = kernel.open(Object::PipeWrite(pipe), nonblock, Owner::Crate);
                (reader, writer)
            };
            match with(run) {
                Some((reader, writer)) => Ok((fresh(reader)?, fresh(writer)?)),
                None => ::rustix::pipe::pipe_with(flags),
            }
        }
    }

    pub(crate) mod fs {
        pub(crate) use ::rustix::fs::*;

        use super::*;

        pub(crate) fn statx(
            dir: impl AsFd,
            path: impl ::rustix::path::Arg,
            flags: AtFlags,
            mask: StatxFlags,
        ) -> Result<Statx, Errno> {
            let number = dir.as_fd().as_raw_fd();
            let run = |kernel: &mut Kernel| match kernel.object_of(number) {
                Some(Object::File { node, .. }) => Some(kernel.stat_node(Some(node))),
                Some(_) => Some(kernel.stat_node(None)),
                None => None,
            };
            match with(run) {
                // SAFETY: both are the kernel's `struct statx`, plain integers.
                Some(Some(stat)) => {
                    Ok(unsafe { core::ptr::read_unaligned((&raw const stat).cast::<Statx>()) })
                }
                Some(None) => Err(Errno::BADF),
                None => ::rustix::fs::statx(dir, path, flags, mask),
            }
        }
    }

    pub(crate) mod net {
        pub(crate) use ::rustix::net::*;

        use std::net::SocketAddr;

        use ::rustix::net::addr::SocketAddrArg;

        use super::*;
        use crate::sim::sock::Phase;

        /// Where the program's own sockets live.
        const HERE: ([u8; 4], u16) = ([10, 0, 0, 1], 80);

        pub(crate) fn socket_with(
            family: AddressFamily,
            kind: SocketType,
            flags: SocketFlags,
            protocol: Option<Protocol>,
        ) -> Result<OwnedFd, Errno> {
            let run = |kernel: &mut Kernel| {
                let object = match kind == SocketType::DGRAM {
                    true => Object::Dgram(kernel.add_dgram(None)),
                    false => Object::Stream(kernel.add_stream(Phase::Idle)),
                };
                kernel.open(object, flags.contains(SocketFlags::NONBLOCK), Owner::Crate)
            };
            match with(run) {
                Some(res) => fresh(res),
                None => ::rustix::net::socket_with(family, kind, flags, protocol),
            }
        }

        pub(crate) fn bind(fd: impl AsFd, addr: &impl SocketAddrArg) -> Result<(), Errno> {
            match with(|_| ()) {
                Some(()) => Ok(()),
                None => ::rustix::net::bind(fd, addr),
            }
        }

        pub(crate) fn listen(fd: impl AsFd, backlog: i32) -> Result<(), Errno> {
            let number = fd.as_fd().as_raw_fd();
            let run = |kernel: &mut Kernel| {
                let listener = kernel.add_listener();
                if let Some(desc) = kernel.desc_of(number) {
                    kernel.descs[desc as usize].object = Object::Listener(listener);
                }
            };
            match with(run) {
                Some(()) => Ok(()),
                None => ::rustix::net::listen(fd, backlog),
            }
        }

        pub(crate) fn connect(fd: impl AsFd, addr: &impl SocketAddrArg) -> Result<(), Errno> {
            let number = fd.as_fd().as_raw_fd();
            let run = |kernel: &mut Kernel| {
                let to = SocketAddr::try_from(addr.as_any()).unwrap_or(HERE.into());
                match kernel.desc_of(number) {
                    Some(desc) => kernel.connect(desc, to),
                    None => -libc::EBADF,
                }
            };
            match with(run) {
                Some(0) => Ok(()),
                Some(res) => Err(errno(res)),
                None => ::rustix::net::connect(fd, addr),
            }
        }

        pub(crate) fn getsockname(fd: impl AsFd) -> Result<SocketAddrAny, Errno> {
            match with(|_| ()) {
                Some(()) => Ok(SocketAddr::from(HERE).into()),
                None => ::rustix::net::getsockname(fd),
            }
        }

        pub(crate) fn getpeername(fd: impl AsFd) -> Result<Option<SocketAddrAny>, Errno> {
            let number = fd.as_fd().as_raw_fd();
            match with(|kernel| kernel.peer_of(number)) {
                Some(Ok(peer)) => Ok(Some(peer.into())),
                Some(Err(errno)) => Err(Errno::from_raw_os_error(errno)),
                None => ::rustix::net::getpeername(fd),
            }
        }

        pub(crate) mod sockopt {
            pub(crate) use ::rustix::net::sockopt::*;

            use super::*;

            pub(crate) fn set_socket_reuseaddr(fd: impl AsFd, on: bool) -> Result<(), Errno> {
                match with(|_| ()) {
                    Some(()) => Ok(()),
                    None => ::rustix::net::sockopt::set_socket_reuseaddr(fd, on),
                }
            }

            pub(crate) fn socket_error(fd: impl AsFd) -> Result<Result<(), Errno>, Errno> {
                let number = fd.as_fd().as_raw_fd();
                match with(|kernel| kernel.socket_error(number)) {
                    Some(Ok(0)) => Ok(Ok(())),
                    Some(Ok(error)) => Ok(Err(Errno::from_raw_os_error(error))),
                    Some(Err(error)) => Err(Errno::from_raw_os_error(error)),
                    None => ::rustix::net::sockopt::socket_error(fd),
                }
            }

            pub(crate) fn socket_type(fd: impl AsFd) -> Result<SocketType, Errno> {
                let number = fd.as_fd().as_raw_fd();
                match with(|kernel| kernel.object_of(number)) {
                    Some(Some(Object::Dgram(_))) => Ok(SocketType::DGRAM),
                    Some(Some(_)) => Ok(SocketType::STREAM),
                    Some(None) => Err(Errno::BADF),
                    None => ::rustix::net::sockopt::socket_type(fd),
                }
            }
        }
    }
}

// What `std` and the unchanged parts of the crate call by symbol. Each goes to the kernel by
// `syscall(2)` when no simulation runs on the thread.

/// # Safety
///
/// As `close(2)`.
#[unsafe(no_mangle)]
unsafe extern "C" fn close(fd: libc::c_int) -> libc::c_int {
    match with_no_unwind(|kernel| kernel.close(fd)) {
        Some(res) => answer(res) as libc::c_int,
        // SAFETY: the caller's promise.
        None => unsafe { libc::syscall(libc::SYS_close, fd) as libc::c_int },
    }
}

/// Takes its third argument always, which costs nothing where it is not read.
///
/// # Safety
///
/// As `fcntl(2)`.
#[unsafe(no_mangle)]
unsafe extern "C" fn fcntl(fd: libc::c_int, op: libc::c_int, arg: libc::c_long) -> libc::c_int {
    let run = |kernel: &mut Kernel| {
        let Some(desc) = kernel.desc_of(fd) else {
            // The standard library asks before a close, and ends the process at `EBADF`.
            if op == libc::F_GETFD {
                kernel.fail(format!("fd {fd} is owned and not open"));
                return 0;
            }
            return -libc::EBADF;
        };
        let desc = &mut kernel.descs[desc as usize];
        match op {
            libc::F_GETFL if desc.nonblock => libc::O_NONBLOCK,
            libc::F_SETFL => {
                desc.nonblock = arg as i32 & libc::O_NONBLOCK != 0;
                0
            }
            _ => 0,
        }
    };
    match with_no_unwind(run) {
        Some(res) => answer(res) as libc::c_int,
        // SAFETY: the caller's promise.
        None => unsafe { libc::syscall(libc::SYS_fcntl, fd, op, arg) as libc::c_int },
    }
}

/// # Safety
///
/// As `clock_gettime(2)`.
#[unsafe(no_mangle)]
unsafe extern "C" fn clock_gettime(
    clock: libc::clockid_t,
    out: *mut libc::timespec,
) -> libc::c_int {
    let run = |kernel: &mut Kernel| {
        // Time never stands still between two looks, so no loop on it is endless.
        let step = match kernel.strikes(Knob::drift) {
            true => u64::from(kernel.rng.below(200_000)),
            false => 200,
        };
        kernel.pass(step);
        kernel.now
    };
    let Some(now) = with_no_unwind(run) else {
        // SAFETY: the caller's promise.
        return unsafe { libc::syscall(libc::SYS_clock_gettime, clock, out) as libc::c_int };
    };
    // SAFETY: the caller passes room for one.
    unsafe {
        out.write(libc::timespec {
            tv_sec: 1_000 + (now / 1_000_000_000) as libc::time_t,
            tv_nsec: (now % 1_000_000_000) as libc::c_long,
        });
    }
    0
}

/// # Safety
///
/// As `clock_nanosleep(2)`.
#[unsafe(no_mangle)]
unsafe extern "C" fn clock_nanosleep(
    clock: libc::clockid_t,
    flags: libc::c_int,
    wait: *const libc::timespec,
    left: *mut libc::timespec,
) -> libc::c_int {
    // SAFETY: the caller passes a timespec.
    let spec = unsafe { *wait };
    let nanos = Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32).as_nanos() as u64;
    if with_no_unwind(|kernel| kernel.pass(nanos)).is_some() {
        return 0;
    }
    // SAFETY: the caller's promise.
    let res = unsafe { libc::syscall(libc::SYS_clock_nanosleep, clock, flags, wait, left) };
    // This one returns the error and leaves errno alone.
    match res {
        0 => 0,
        // SAFETY: the calling thread's own errno.
        _ => unsafe { *libc::__errno_location() },
    }
}

/// # Safety
///
/// As `nanosleep(2)`.
#[unsafe(no_mangle)]
unsafe extern "C" fn nanosleep(
    wait: *const libc::timespec,
    left: *mut libc::timespec,
) -> libc::c_int {
    // SAFETY: the caller's promise.
    match unsafe { clock_nanosleep(libc::CLOCK_MONOTONIC, 0, wait, left) } {
        0 => 0,
        error => answer(-error) as libc::c_int,
    }
}

/// The system allocator, which asks the fake kernel before memory goes.
struct Watched;

fn freed(at: *mut u8, len: usize) {
    if super::active() {
        with_no_unwind(|kernel| {
            kernel.freed(Span {
                at: at as usize,
                len,
            });
        });
    }
}

// SAFETY: the system allocator behind a look at the range.
unsafe impl std::alloc::GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's promise, here and below.
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: std::alloc::Layout) {
        freed(at, layout.size());
        unsafe { std::alloc::System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        freed(at, layout.size());
        unsafe { std::alloc::System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static WATCHED: Watched = Watched;
