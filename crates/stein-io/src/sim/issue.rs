//! What each ring entry does when the kernel takes it and when it runs.

use std::net::SocketAddr;

use super::kernel::{Kernel, NONE, Object, Owner, Span};
use super::mix::Knob;
use super::ring::{BUFFER_SELECT, Entry, Outcome, Request, Stage, code, data_of, name_of};
use super::sock::sockaddr;

const IN: u32 = libc::POLLIN as u32;
const OUT: u32 = libc::POLLOUT as u32;
/// `IORING_ACCEPT_MULTISHOT` and `IORING_RECV_MULTISHOT` in `ioprio`.
const ACCEPT_MULTI: u16 = 1;
const RECV_MULTI: u16 = 2;
/// `struct io_uring_recvmsg_out`.
const OUT_HEAD: usize = 16;

/// An internet address the program names.
fn addr_in(kernel: &mut Kernel, at: usize, len: usize, what: &str) -> Option<SocketAddr> {
    if at == 0 {
        return None;
    }
    let bytes = kernel.copy_in(Span { at, len }, what);
    crate::queue::addr_of(&bytes)
}

impl Kernel {
    /// Copy in what the kernel reads at submission, and note what it keeps using.
    pub(super) fn prepare(&mut self, entry: Entry, chain: u32) -> Request {
        let mut request = Request {
            entry,
            chain,
            stage: Stage::Held,
            desc: NONE,
            source: NONE,
            uses: [data_of(&entry), Span::EMPTY, Span::EMPTY, Span::EMPTY],
            done: 0,
            paths: [Vec::new(), Vec::new()],
            number: 0,
            to: None,
            refused: 0,
            follows: false,
            ticket: 0,
            missed: 0,
        };
        let what = name_of(entry.opcode);
        match entry.opcode {
            code::SENDMSG | code::RECVMSG => self.prepare_message(&mut request),
            code::ACCEPT if entry.addr != 0 => {
                let word = Span {
                    at: entry.off as usize,
                    len: 4,
                };
                let len = self.copy_in(word, what);
                let len = u32::from_ne_bytes([len[0], len[1], len[2], len[3]]);
                request.uses[2] = Span {
                    at: entry.addr as usize,
                    len: len as usize,
                };
                request.uses[3] = word;
            }
            code::CONNECT => {
                request.to = addr_in(self, entry.addr as usize, entry.off as usize, what);
            }
            code::TIMEOUT => {
                let spec = Span {
                    at: entry.addr as usize,
                    len: 16,
                };
                let bytes = self.copy_in(spec, what);
                let (seconds, nanos) = bytes.split_at(8);
                let word = |half: &[u8]| u64::from_ne_bytes(half.try_into().unwrap_or([0; 8]));
                request.number = word(seconds)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(word(nanos));
            }
            code::OPENAT | code::OPENAT2 | code::UNLINKAT | code::MKDIRAT => {
                request.paths[0] = self.path_in(entry.addr as usize, what);
                // The name is copied in as the entry is taken, and an empty one is no name.
                if request.paths[0].iter().all(|byte| *byte == 0) {
                    request.refused = -libc::ENOENT;
                }
                request.number = u64::from(entry.op_flags);
                if entry.opcode == code::OPENAT2 {
                    // SAFETY: the entry names an `open_how` in the slot's side, flags first.
                    request.number = unsafe { *(entry.off as usize as *const u64) };
                }
            }
            code::STATX => {
                request.paths[0] = self.path_in(entry.addr as usize, what);
                request.uses[1] = Span {
                    at: entry.off as usize,
                    len: size_of::<libc::statx>(),
                };
            }
            code::RENAMEAT => {
                request.paths[0] = self.path_in(entry.addr as usize, what);
                request.paths[1] = self.path_in(entry.off as usize, what);
            }
            _ => {}
        }
        request
    }

    fn prepare_message(&mut self, request: &mut Request) {
        let entry = request.entry;
        let what = name_of(entry.opcode);
        let head = Span {
            at: entry.addr as usize,
            len: size_of::<libc::msghdr>(),
        };
        self.touch(head, what);
        // SAFETY: the entry names a header, in the slot's side.
        let header = unsafe { *(head.at as *const libc::msghdr) };
        let name = Span {
            at: header.msg_name as usize,
            len: header.msg_namelen as usize,
        };
        let control = Span {
            at: header.msg_control as usize,
            len: header.msg_controllen,
        };
        if entry.ioprio & RECV_MULTI != 0 && entry.opcode == code::RECVMSG {
            // Only the two lengths count, the buffers come from the ring.
            request.uses[2] = Span::EMPTY;
            request.number = (name.len as u64) << 32 | control.len as u64;
            return;
        }
        self.touch(
            Span {
                at: header.msg_iov as usize,
                len: 16,
            },
            what,
        );
        // SAFETY: one iovec, beside the header.
        let data = unsafe { *header.msg_iov };
        request.uses = [
            Span {
                at: data.iov_base as usize,
                len: data.iov_len,
            },
            head,
            name,
            control,
        ];
        if entry.opcode == code::SENDMSG {
            request.to = addr_in(self, name.at, name.len, what);
            self.touch(control, what);
        }
    }

    /// Try a request once. `worker` may block, so it gets no `Punt`.
    pub(super) fn perform(&mut self, ring: u32, at: usize, worker: bool) -> Outcome {
        let request = self.request(ring, at);
        let (entry, desc, number) = (request.entry, request.desc, request.number);
        let what = name_of(entry.opcode);
        match entry.opcode {
            code::NOP => Outcome::Done(0),
            code::TIMEOUT => {
                let due = self.now.saturating_add(number);
                self.request(ring, at).stage = Stage::Timer(due);
                self.expire_timeouts();
                // Neither ended nor armed on a descriptor, so nothing for the caller to do.
                Outcome::Parked
            }
            code::ASYNC_CANCEL => Outcome::Done(self.cancel(ring, entry.addr)),
            code::POLL_ADD => {
                let ready = self.readiness(desc) & (entry.op_flags | super::poll::ALWAYS);
                match (ready, entry.len & 1) {
                    (0, _) => Outcome::Wait(entry.op_flags),
                    (ready, 0) => Outcome::Done(ready as i32),
                    (ready, _) => Outcome::More(ready as i32),
                }
            }
            code::ACCEPT => self.perform_accept(ring, at, entry, desc),
            code::CONNECT => self.perform_connect(ring, at, desc),
            code::RECV | code::RECVMSG if entry.flags & BUFFER_SELECT != 0 => {
                self.perform_select(ring, entry, desc, number)
            }
            code::RECV | code::RECVMSG => self.perform_receive(ring, at, entry, desc),
            code::SEND | code::SENDMSG => self.perform_send(ring, at, entry, desc),
            code::URING_CMD => match self.object(desc) {
                Object::Stream(_) | Object::Listener(_) | Object::Dgram(_) => Outcome::Done(0),
                _ => Outcome::Done(-libc::EOPNOTSUPP),
            },
            code::MSG_RING => Outcome::Done(self.message(desc, entry.off, entry.len as i32)),
            code::CLOSE => self.perform_close(ring, at, entry, worker),
            code::SPLICE if !worker => Outcome::Punt,
            code::SPLICE => {
                let source = self.request(ring, at).source;
                let moved = self.splice(source, entry.addr as i64, desc, entry.len);
                match moved == -libc::EAGAIN {
                    true => Outcome::Punt,
                    false => Outcome::Done(moved),
                }
            }
            code::READ | code::WRITE | code::READ_FIXED | code::WRITE_FIXED => {
                self.perform_transfer(entry, desc, worker)
            }
            _ => self.perform_file(ring, at, worker, what),
        }
    }

    fn perform_accept(&mut self, ring: u32, at: usize, entry: Entry, desc: u32) -> Outcome {
        let nonblock = entry.op_flags & libc::SOCK_NONBLOCK as u32 != 0;
        let (fd, stream) = match self.accept(desc, nonblock) {
            Ok(got) => got,
            Err(errno) if errno == -libc::EAGAIN => return Outcome::Wait(IN),
            Err(errno) => return Outcome::Done(errno),
        };
        if entry.ioprio & ACCEPT_MULTI != 0 {
            return Outcome::More(fd);
        }
        let [_, _, name, word] = self.request(ring, at).uses;
        if name.len > 0 {
            let peer = sockaddr(self.streams[stream as usize].peer);
            self.copy_out(name.at, &peer, "accept");
            self.copy_out(word.at, &(peer.len() as u32).to_ne_bytes(), "accept");
        }
        Outcome::Done(fd)
    }

    /// Woken, it calls connect again as `io_connect` does, so a refusal whose reason another
    /// call took is `ECONNABORTED`.
    fn perform_connect(&mut self, ring: u32, at: usize, desc: u32) -> Outcome {
        let request = self.request(ring, at);
        // Begun by an earlier try, which `number` tells.
        let begun = core::mem::replace(&mut request.number, 1) != 0;
        let Some(to) = request.to else {
            return Outcome::Done(-libc::EAFNOSUPPORT);
        };
        if !begun {
            let res = self.connect(desc, to);
            if res != -libc::EINPROGRESS {
                return Outcome::Done(res);
            }
        }
        if self.readiness(desc) & OUT == 0 {
            return Outcome::Wait(OUT);
        }
        // Without a wait it ended before the poll, which finds that as it is armed.
        Outcome::Done(match self.connect(desc, to) {
            errno if errno == -libc::EISCONN => -self.stream_error(desc),
            errno => errno,
        })
    }

    fn perform_receive(&mut self, ring: u32, at: usize, entry: Entry, desc: u32) -> Outcome {
        let request = self.request(ring, at);
        let ([data, head, name, _], done) = (request.uses, request.done as usize);
        let whole = request.whole();
        let rest = Span {
            at: data.at + done,
            len: data.len - done,
        };
        let got = self.receive(desc, rest, name_of(entry.opcode));
        match got.res {
            errno if errno == -libc::EAGAIN => return Outcome::Wait(IN),
            errno if errno < 0 && done == 0 => return Outcome::Done(errno),
            // Bytes that moved before an error or the end are what counts.
            res if res <= 0 && whole => return Outcome::Done(done as i32),
            res if whole && done + (res as usize) < data.len => {
                self.request(ring, at).done += res as u32;
                return self.perform_receive(ring, at, entry, desc);
            }
            _ => {}
        }
        if let (Some(from), true) = (got.from, name.len > 0 && entry.opcode == code::RECVMSG) {
            let from = sockaddr(from);
            self.copy_out(name.at, &from, "recvmsg");
            // `msg_namelen` follows `msg_name`.
            self.copy_out(head.at + 8, &(from.len() as u32).to_ne_bytes(), "recvmsg");
        }
        Outcome::Done(done as i32 + got.res)
    }

    /// A receive into a buffer the kernel picks. Without one it ends, data or not.
    fn perform_select(&mut self, ring: u32, entry: Entry, desc: u32, lens: u64) -> Outcome {
        let (buffer, bid) = match self.provided(ring, entry.buf) {
            Ok(got) => got,
            Err(errno) => return Outcome::Done(errno),
        };
        let what = name_of(entry.opcode);
        let head = match entry.opcode {
            code::RECVMSG => OUT_HEAD + (lens >> 32) as usize + (lens as u32) as usize,
            _ => 0,
        };
        if buffer.len < head {
            return Outcome::Done(-libc::EFAULT);
        }
        let body = Span {
            at: buffer.at + head,
            len: buffer.len - head,
        };
        let got = self.receive(desc, body, what);
        match got.res {
            errno if errno == -libc::EAGAIN => return Outcome::Wait(IN),
            res if res < 0 || (res == 0 && head == 0) => return Outcome::Done(res),
            _ => {}
        }
        if head > 0 {
            let name = got.from.map(sockaddr).filter(|_| lens >> 32 != 0);
            let name_len = if name.is_some() { 16 } else { 0 };
            let words = [name_len, 0, got.res as u32, got.flags];
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
            self.copy_out(buffer.at, &bytes, what);
            if let Some(name) = name {
                self.copy_out(buffer.at + OUT_HEAD, &name, what);
            }
        }
        self.take_provided(ring, entry.buf);
        let res = head as i32 + got.res;
        match got.res == 0 || entry.ioprio & RECV_MULTI == 0 {
            true => Outcome::DoneWith(res, bid),
            false => Outcome::MoreWith(res, bid),
        }
    }

    fn perform_send(&mut self, ring: u32, at: usize, entry: Entry, desc: u32) -> Outcome {
        let request = self.request(ring, at);
        let (data, done, whole, to) = (
            request.uses[0],
            request.done as usize,
            request.whole(),
            request.to,
        );
        let rest = Span {
            at: data.at + done,
            len: data.len - done,
        };
        match self.transmit(desc, rest, to, name_of(entry.opcode)) {
            errno if errno == -libc::EAGAIN => Outcome::Wait(OUT),
            errno if errno < 0 && done > 0 => Outcome::Done(done as i32),
            res if res > 0 && whole && done + (res as usize) < data.len => {
                self.request(ring, at).done += res as u32;
                Outcome::Wait(OUT)
            }
            res if res < 0 => Outcome::Done(res),
            res => Outcome::Done(done as i32 + res),
        }
    }

    fn perform_close(&mut self, ring: u32, at: usize, entry: Entry, worker: bool) -> Outcome {
        if matches!(self.object_of(entry.fd), Some(Object::Ring(_))) {
            return Outcome::Done(-libc::EBADF);
        }
        if !worker && self.strikes(Knob::punt) {
            return Outcome::Punt;
        }
        // It holds the number itself from here, which is no reason to complain.
        self.request(ring, at).entry.opcode = code::NOP;
        let closed = self.close(entry.fd);
        // A flush error comes after the number is gone, see close(2).
        match closed == 0 && self.strikes(Knob::io_error) {
            true => Outcome::Done(-libc::EIO),
            false => Outcome::Done(closed),
        }
    }

    fn perform_transfer(&mut self, entry: Entry, desc: u32, worker: bool) -> Outcome {
        let nowait = entry.op_flags & libc::RWF_NOWAIT as u32 != 0;
        let object = self.object(desc);
        if matches!(object, Object::File { .. }) && !worker && self.strikes(Knob::punt) {
            return match nowait {
                true => {
                    self.saw("nowait eagain");
                    Outcome::Done(-libc::EAGAIN)
                }
                false => Outcome::Punt,
            };
        }
        let (at, what) = (entry.off as i64, name_of(entry.opcode));
        let reads = matches!(entry.opcode, code::READ | code::READ_FIXED);
        let res = match reads {
            true => self.read(desc, at, data_of(&entry), what),
            false => self.write(desc, at, data_of(&entry), what),
        };
        match (res == -libc::EAGAIN && !nowait, reads) {
            (true, true) => Outcome::Wait(IN),
            (true, false) => Outcome::Wait(OUT),
            _ => Outcome::Done(res),
        }
    }

    /// Calls on files and paths. An open that hits the cache runs inline, the rest goes to
    /// a worker.
    fn perform_file(&mut self, ring: u32, at: usize, worker: bool, what: &str) -> Outcome {
        let request = self.request(ring, at);
        let (entry, desc, number) = (request.entry, request.desc, request.number);
        let inline = matches!(entry.opcode, code::OPENAT | code::OPENAT2);
        if !worker && (!inline || self.strikes(Knob::punt)) {
            return Outcome::Punt;
        }
        let paths = core::mem::take(&mut self.request(ring, at).paths);
        let dir = entry.fd;
        if entry.opcode != code::RENAMEAT
            && desc == NONE
            && dir != libc::AT_FDCWD
            && self.desc_of(dir).is_none()
        {
            return Outcome::Done(-libc::EBADF);
        }
        Outcome::Done(match entry.opcode {
            code::OPENAT | code::OPENAT2 => self.open_path(&paths[0], number as i32),
            code::STATX => self.stat_into(dir, &paths[0], entry.off as usize, what),
            code::RENAMEAT => self.rename_path(&paths[0], &paths[1]),
            code::UNLINKAT => {
                let rmdir = entry.op_flags & libc::AT_REMOVEDIR as u32 != 0;
                self.unlink_path(&paths[0], rmdir)
            }
            code::MKDIRAT => self.make_dir(&paths[0]),
            code::FSYNC | code::SYNC_FILE_RANGE => self.sync(desc),
            code::FADVISE => 0,
            code::FALLOCATE => self.resize(desc, entry.off + entry.addr, false),
            code::FTRUNCATE => self.resize(desc, entry.off, true),
            other => {
                self.fail(format!("entry {other} is not modelled"));
                -libc::EINVAL
            }
        })
    }

    /// Give the program a number for an open file it made outside the crate.
    pub(super) fn give(&mut self, object: Object, nonblock: bool) -> i32 {
        self.open(object, nonblock, Owner::Program)
    }
}
