//! Socket ops, sockopts, cmsg send/recv, pipes, splice and linked chains.

use super::*;
use crate::msg;

/// Where a send or write stands after a completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sent {
    /// Over, with the count or the error.
    Ended(Result<u32, Errno>),
    /// This many bytes went, the rest has to be submitted.
    Short(u32),
}

/// Add `res` to what `op` sent before. One stopped after some bytes went ends with their
/// count, as the peer has them.
pub(super) fn sent_so_far(op: &Op, stopping: bool, res: i32) -> Sent {
    if res < 0 {
        let error = errno_of_res(res);
        let halted = stopping && matches!(error, Errno::CANCELED | Errno::INTR);
        return Sent::Ended(match halted && op.sent > 0 {
            true => Ok(op.sent),
            false => Err(error),
        });
    }
    let sent = op.sent.saturating_add(res as u32);
    match sent >= op.len || res == 0 || stopping {
        true => Sent::Ended(Ok(sent)),
        false => Sent::Short(sent),
    }
}

/// Next file write offset after `sent` bytes, keeping [`POSITION`] and rejecting overflow
/// or aliasing [`POSITION`].
pub(super) fn next_write_offset(offset: u64, sent: u32) -> Option<u64> {
    if offset == POSITION {
        return Some(POSITION);
    }
    offset
        .checked_add(u64::from(sent))
        .filter(|&next| next != POSITION)
}

impl Io {
    /// The socket is driver-owned and named by the completion's [`Completion::fd`], or by
    /// [`Io::op_fd`] while the connect is in flight.
    pub fn connect(&mut self, addr: SocketAddr) -> Result<OpId, IoError> {
        self.call(|io| io.connect_in(addr))
    }

    fn connect_in(&mut self, addr: SocketAddr) -> Result<OpId, IoError> {
        let (fd, started) = net::tcp_connect(addr).map_err(IoError::Kernel)?;
        self.start_connect(fd, started)
    }

    /// Unix stream connect, as [`Io::connect`].
    pub fn connect_unix(&mut self, to: net::UnixAddr<'_>) -> Result<OpId, IoError> {
        self.call(|io| io.connect_unix_in(to))
    }

    fn connect_unix_in(&mut self, to: net::UnixAddr<'_>) -> Result<OpId, IoError> {
        let (fd, started) = net::unix_connect(to).map_err(IoError::Kernel)?;
        self.start_connect(fd, started)
    }

    /// The socket is closed again if no op takes it, the caller never saw its number.
    fn start_connect(&mut self, fd: OwnedFd, started: net::Started) -> Result<OpId, IoError> {
        let raw_fd = fd.as_raw_fd();
        self.keep(raw_fd, fd);
        let id = match self.insert(Op::new(Kind::Connect, raw_fd)) {
            Ok(id) => id,
            Err(e) => {
                self.close(raw_fd);
                return Err(e);
            }
        };
        match started {
            // Settled in the syscall. No readiness event will come.
            net::Started::Done => self.retire(id, Ok(0), None),
            net::Started::Failed(e) => self.retire(id, Err(e), None),
            // In progress, poll for writable.
            net::Started::Pending => {
                let poll = queue::Op::Poll {
                    fd: raw(raw_fd),
                    events: libc::POLLOUT as u32,
                    multi: false,
                };
                if let Err(e) = self.submit(id, poll) {
                    self.close(raw_fd);
                    return Err(e);
                }
            }
        }
        Ok(id)
    }

    /// Synchronous, a UDP connect cannot block.
    pub fn connect_udp(&mut self, addr: SocketAddr) -> Result<RawFd, IoError> {
        let fd = net::udp_connect(addr).map_err(IoError::Kernel)?;
        Ok(self.own(fd))
    }

    /// Unconnected UDP socket for [`Io::recv_from`] and [`Io::send_to`].
    pub fn bind_udp(&mut self, addr: SocketAddr) -> Result<RawFd, IoError> {
        let fd = net::udp_bind(addr).map_err(IoError::Kernel)?;
        Ok(self.own(fd))
    }

    /// Synchronous bind and listen.
    pub fn listen(&mut self, addr: SocketAddr) -> Result<RawFd, IoError> {
        let fd = net::tcp_listen(addr).map_err(IoError::Kernel)?;
        Ok(self.own(fd))
    }

    /// Result is the new driver-owned fd, addr is the peer. `repeating` rearms per connection.
    pub fn accept(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        self.call(|io| io.accept_in(fd, repeating))
    }

    fn accept_in(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        let mut op = Op::new(Kind::Accept, fd);
        op.multishot = repeating;
        let id = self.insert(op)?;
        self.submit(
            id,
            queue::Op::Accept {
                fd: raw(fd),
                multi: false,
            },
        )?;
        Ok(id)
    }

    pub(super) fn done_accept(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        if cqe.res < 0 {
            return self.retire(id, Err(errno_of_res(cqe.res)), None);
        }
        // SAFETY: fresh from the kernel, nothing else has its number.
        let new = unsafe { OwnedFd::from_raw_fd(cqe.res) };
        let fd = new.as_raw_fd();
        let addr = cqe.addr.or_else(|| net::peer_addr(&new));
        self.keep(fd, new);
        if !op.multishot {
            return self.retire_with(id, Ok(fd as u32), None, addr);
        }
        self.deliver_more(id, op, Ok(fd as u32), None, addr);
        if self.stopped(id, stopping) {
            return;
        }
        // Single-shot accept, rearmed.
        let res = self.resubmit(
            id,
            queue::Op::Accept {
                fd: raw(op.fd),
                multi: false,
            },
        );
        self.resubmit_failed(id, op, res);
    }

    /// Driver supplies the buffer. `repeating` stays armed until end of stream, multishot on
    /// the buffer ring. An empty datagram does not end it.
    pub fn recv(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        self.call(|io| io.recv_in(fd, repeating))
    }

    fn recv_in(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        let mut op = Op::new(Kind::Recv, fd);
        op.multishot = repeating;
        let id = self.insert(op)?;
        self.arm_recv(id, fd, false)?;
        Ok(id)
    }

    /// Arm a receive, a re-arm on the driver's own behalf with `own`.
    pub(super) fn arm_recv(&mut self, id: OpId, fd: RawFd, own: bool) -> Result<(), IoError> {
        let repeating = matches!(
            self.ops.get(id),
            Some(SlotState::InFlight { op, .. }) if op.multishot
        );
        if let Some(group) = self.group.filter(|_| repeating) {
            // Kernel picks a ring buffer on arrival, idle sockets hold none.
            return self.push_op(id, queue::Op::RecvMulti { fd: raw(fd), group }, own);
        }
        let Ok(bid) = self.bufs.take_lent() else {
            // No buffer, rearm when one frees.
            self.park_for_rearm(id);
            return Ok(());
        };
        self.ops.set_arena_buf(id, bid);
        let mem = self.buffer(bid, 0, u32::MAX);
        let op = queue::Op::Recv { fd: raw(fd), mem };
        if own {
            return self.resubmit(id, op);
        }
        self.submit_hot(id, op)
    }

    pub(super) fn done_recv(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        let Some(bid) = self.ops.take_arena_buf(id) else {
            // Kernel picked from the ring.
            return self.done_selected(id, op, stopping, cqe);
        };
        if cqe.res < 0 {
            self.free_buf(bid);
            return self.retire(id, Err(errno_of_res(cqe.res)), None);
        }
        let count = cqe.res as u32;
        let buf = Some(self.landed(bid, count));
        if !op.multishot || self.at_end(&op, count) {
            return self.retire(id, Ok(count), buf);
        }
        self.deliver_more(id, op, Ok(count), buf, None);
        if self.stopped(id, stopping) {
            return;
        }
        let res = self.arm_recv(id, op.fd, true);
        self.resubmit_failed(id, op, res);
    }

    /// Receive on a kernel-picked ring buffer.
    fn done_selected(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        if cqe.res < 0 {
            return self.selected_failed(id, stopping, cqe);
        }
        let count = cqe.res as u32;
        let buf = self.hold(cqe.buffer(), count);
        if self.at_end(&op, count) {
            return self.retire(id, Ok(0), buf);
        }
        self.deliver_more(id, op, Ok(count), buf, None);
        if !cqe.more() && !self.stopped(id, stopping) {
            // Kernel ended the multishot, ring dry or an empty datagram. Rearm.
            let res = self.arm_recv(id, op.fd, true);
            self.resubmit_failed(id, op, res);
        }
    }

    /// Zero bytes end a repeating receive, unless they were an empty datagram.
    fn at_end(&self, op: &Op, count: u32) -> bool {
        count == 0 && !borrow(&self.owned, op.fd).is_some_and(net::is_datagram)
    }

    fn selected_failed(&mut self, id: OpId, stopping: bool, cqe: &Cqe) {
        let err = errno_of_res(cqe.res);
        // ENOBUFS ends the submission, not the connection. Rearm later.
        if err == Errno::NOBUFS {
            if self.stopped(id, stopping) {
                return;
            }
            self.ring_dry = true;
            return self.park_for_rearm(id);
        }
        if !cqe.more() {
            self.retire(id, Err(err), None);
        }
    }

    /// Claim a kernel-picked buffer.
    fn hold(&mut self, picked: Option<u16>, n: u32) -> Option<Buf> {
        let i = picked?;
        if !self.bufs.claim(i) {
            // Already loaned. Delivering would alias it.
            return None;
        }
        self.ring_took();
        Some(self.landed(i, n))
    }

    /// Return a ring buffer picked for a cancelled op. Never counted out, so not counted in.
    pub(super) fn offer_again(&mut self, flags: u32) {
        let Some(i) = Cqe {
            flags,
            ..Cqe::EMPTY
        }
        .buffer() else {
            return;
        };
        if !self.bufs.ring_at(i) || self.bufs.loaned_at(i) {
            return;
        }
        if let Some(g) = self.group {
            let m = self.buffer(i, 0, u32::MAX);
            let _ = self.q.provide(g, i, m);
        }
    }

    /// Driver owns and releases `buf` from here, caller must not, whatever this returns.
    /// An error frees it, but [`IoError::NotHeld`] when the caller does not hold it.
    /// Short writes are continued, so a count below `len` means [`Io::stop`] ended it early.
    /// A `len` past the buffer size is [`IoError::TooLong`].
    pub fn send(&mut self, fd: RawFd, buf: BufId, len: u32) -> Result<OpId, IoError> {
        self.call(|io| io.send_in(fd, buf, len))
    }

    fn send_in(&mut self, fd: RawFd, buf: BufId, len: u32) -> Result<OpId, IoError> {
        let buf = self.fits(buf, 0, len)?;
        let mut op = Op::new(Kind::Send, fd);
        op.len = len;
        let (id, bid) = self.insert_on(op, buf)?;
        let mem = self.buffer(bid, 0, op.len);
        self.submit_hot(id, queue::Op::Send { fd: raw(fd), mem })?;
        Ok(id)
    }

    pub(super) fn done_send(&mut self, id: OpId, op: Op, stopping: bool, res: i32) {
        let sent = match sent_so_far(&op, stopping, res) {
            Sent::Ended(result) => return self.retire(id, result, None),
            Sent::Short(sent) => sent,
        };
        let Some((bid, offset)) = self.ops.arena_buf(id) else {
            return;
        };
        // Short write, submit the rest under the same id.
        self.ops.set_sent(id, sent);
        let mem = self.buffer(bid, sent, op.len - sent);
        let fd = raw(op.fd);
        let rest = match op.kind {
            // Explicit offsets advance, POSITION stays.
            Kind::Write => {
                let Some(at) = next_write_offset(offset, sent) else {
                    return self.retire(id, Err(Errno::FBIG), None);
                };
                queue::Op::Write { fd, mem, at }
            }
            _ => queue::Op::Send { fd, mem },
        };
        let pushed = self.resubmit(id, rest);
        self.resubmit_failed(id, op, pushed);
    }

    /// Send `len` bytes of `data` from `at`, read where they lie, no copy into the arena and
    /// no buffer's size limit. The driver holds `data` until the last completion, or after a
    /// cancel until the kernel lets go. Short writes are continued, as for [`Io::send`]. Up
    /// to 4 GiB.
    pub fn send_shared(
        &mut self,
        fd: RawFd,
        data: Shared,
        at: usize,
        len: usize,
    ) -> Result<OpId, IoError> {
        self.call(|io| io.send_shared_in(fd, data, at, len))
    }

    fn send_shared_in(
        &mut self,
        fd: RawFd,
        data: Shared,
        at: usize,
        len: usize,
    ) -> Result<OpId, IoError> {
        // Read once, so every resubmit sends from the same memory.
        let bytes = (*data).as_ref();
        let whole = bytes.len();
        let start = at.min(whole);
        let send_len = len.min(whole - start).min(u32::MAX as usize) as u32;
        let ptr = bytes[start..start + send_len as usize].as_ptr();
        let mut op = Op::new(Kind::SendShared, fd);
        op.len = send_len;
        let held = Held { data, ptr };
        // SAFETY: `ptr` points to `send_len` valid bytes of `held.data`, which moves into
        // the slot (or `Quarantined` after cancel) and outlives every kernel read.
        let mem = unsafe { Mem::raw(held.ptr.cast_mut(), send_len as usize) };
        let id = self.insert_with(op, Payload::Shared(held))?;
        self.submit_hot(id, queue::Op::Send { fd: raw(fd), mem })?;
        Ok(id)
    }

    pub(super) fn done_send_shared(&mut self, id: OpId, op: Op, stopping: bool, res: i32) {
        let sent = match sent_so_far(&op, stopping, res) {
            Sent::Ended(result) => return self.retire(id, result, None),
            Sent::Short(sent) => sent,
        };
        // Short write, the rest under the same id from the same memory.
        let Some(mem) = self.ops.advance_send_shared(id, sent) else {
            return self.retire(id, Ok(sent), None);
        };
        let pushed = self.resubmit(
            id,
            queue::Op::Send {
                fd: raw(op.fd),
                mem,
            },
        );
        self.resubmit_failed(id, op, pushed);
    }

    /// [`Io::recv`] with the sender address. Repeating stays armed through empty datagrams.
    pub fn recv_from(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        self.call(|io| io.recv_from_in(fd, repeating))
    }

    fn recv_from_in(&mut self, fd: RawFd, repeating: bool) -> Result<OpId, IoError> {
        let mut op = Op::new(Kind::RecvFrom, fd);
        op.multishot = repeating;
        let id = self.insert(op)?;
        self.arm_recvfrom(id, fd, false)?;
        Ok(id)
    }

    pub(super) fn arm_recvfrom(&mut self, id: OpId, fd: RawFd, own: bool) -> Result<(), IoError> {
        let Ok(bid) = self.bufs.take_lent() else {
            self.park_for_rearm(id);
            return Ok(());
        };
        self.ops.set_arena_buf(id, bid);
        let mem = self.buffer(bid, 0, u32::MAX);
        self.push_op(id, queue::Op::RecvFrom { fd: raw(fd), mem }, own)
    }

    pub(super) fn done_recvfrom(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        if cqe.res < 0 {
            return self.retire(id, Err(errno_of_res(cqe.res)), None);
        }
        let Some(bid) = self.ops.take_arena_buf(id) else {
            return;
        };
        let buf = Some(self.landed(bid, cqe.res as u32));
        if !op.multishot {
            return self.retire_with(id, Ok(cqe.res as u32), buf, cqe.addr);
        }
        self.deliver_more(id, op, Ok(cqe.res as u32), buf, cqe.addr);
        if self.stopped(id, stopping) {
            return;
        }
        let res = self.arm_recvfrom(id, op.fd, true);
        self.resubmit_failed(id, op, res);
    }

    /// One datagram. Driver owns `buf` as for [`Io::send`].
    pub fn send_to(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        to: SocketAddr,
    ) -> Result<OpId, IoError> {
        self.call(|io| io.send_to_in(fd, buf, len, to))
    }

    fn send_to_in(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        to: SocketAddr,
    ) -> Result<OpId, IoError> {
        let buf = self.fits(buf, 0, len)?;
        let mut op = Op::new(Kind::SendTo, fd);
        op.len = len;
        let (id, bid) = self.insert_on(op, buf)?;
        let mem = self.buffer(bid, 0, op.len);
        self.submit(
            id,
            queue::Op::SendTo {
                fd: raw(fd),
                mem,
                to,
            },
        )?;
        Ok(id)
    }

    pub(super) fn done_connect(&mut self, id: OpId, op: Op, res: i32) {
        if res < 0 {
            return self.retire(id, Err(errno_of_res(res)), None);
        }
        // Refused connects are writable too.
        let r = match borrow(&self.owned, op.fd) {
            Some(sock) => net::connect_result(sock),
            None => Err(Errno::BADF),
        };
        self.retire(id, r.map(|()| 0), None);
    }

    /// Link the next submitted op to the one after. Repeat to extend.
    /// On failure (a short splice counts) the rest get `ECANCELED`. A batched [`Io::close`]
    /// after it runs once the chain ends, failed or not, one at the front only goes out before
    /// the next. A send linked to the next waits for all its bytes, so a short one on a stream
    /// fails the chain too. A write does not. One the kernel cuts short ends the chain, though
    /// the driver writes the rest and tells the whole count. On the ring it goes to the kernel
    /// in one submit, but one short of memory may cut it, and then the rest waits for nothing
    /// before the cut, see [`Queue::link`]. A repeating receive that runs out of buffers fails
    /// the next op, though the driver arms it again. A member the ring cannot take is refused
    /// and ends it. Epoll runs all in order and fails none, a linked send or write still goes
    /// whole. Ends at the first op not chained on, or at the next [`Io::flush`] or
    /// [`Io::tick`]. Ends too at a call that fails or queues no entry, a receive waiting for a
    /// buffer, a connect or post settled at once, a plain close, so no later op joins it. The
    /// driver's own entries, re-arms, the rest of short writes, cancels and wake polls, never
    /// join it and wait until it ends.
    pub fn chain(&mut self) {
        self.q.link();
    }

    /// `setsockopt(2)` from `buf`. Driver owns `buf` as for [`Io::send`]. Completes with
    /// `Ok(0)`.
    ///
    /// # Safety
    ///
    /// Each address in the option's value is good for all the kernel does with it, see
    /// [`queue::SockOpt::new`].
    pub unsafe fn set_sockopt(
        &mut self,
        fd: RawFd,
        level: i32,
        name: i32,
        buf: BufId,
        len: u32,
    ) -> Result<OpId, IoError> {
        // SAFETY: passed on to the caller.
        self.call(|io| unsafe { io.set_sockopt_in(fd, level, name, buf, len) })
    }

    /// # Safety
    ///
    /// As [`Io::set_sockopt`].
    unsafe fn set_sockopt_in(
        &mut self,
        fd: RawFd,
        level: i32,
        name: i32,
        buf: BufId,
        len: u32,
    ) -> Result<OpId, IoError> {
        let buf = self.fits(buf, 0, len)?;
        let (id, bid) = self.insert_on(Op::new(Kind::SetSockOpt, fd), buf)?;
        let value = self.buffer(bid, 0, len);
        let op = queue::Op::SetSockOpt {
            fd: raw(fd),
            // SAFETY: vouched for by the caller.
            opt: unsafe { queue::SockOpt::new(level as u32, name as u32, value) },
        };
        self.submit(id, op)?;
        Ok(id)
    }

    /// Receive exactly `len` bytes into a caller buffer at `at`. Short result means EOF.
    /// Filled length counts the prefix. Failure or cancel releases the buffer, an error
    /// here too, see [`Io::send`]. A range past the buffer size is [`IoError::TooLong`].
    pub fn recv_into(&mut self, fd: RawFd, buf: BufId, at: u32, len: u32) -> Result<OpId, IoError> {
        self.call(|io| io.recv_into_in(fd, buf, at, len))
    }

    fn recv_into_in(&mut self, fd: RawFd, buf: BufId, at: u32, len: u32) -> Result<OpId, IoError> {
        let buf = self.fits(buf, at, len)?;
        let mut op = Op::new(Kind::RecvInto, fd);
        op.sent = at;
        op.len = len;
        let (id, bid) = self.insert_on(op, buf)?;
        let mem = self.buffer(bid, at, len);
        self.submit(id, queue::Op::RecvAll { fd: raw(fd), mem })?;
        Ok(id)
    }

    pub(super) fn done_recv_into(&mut self, id: OpId, op: Op, res: i32) {
        if res < 0 {
            return self.retire(id, Err(errno_of_res(res)), None);
        }
        let Some(bid) = self.ops.take_arena_buf(id) else {
            return;
        };
        let buf = self.landed(bid, op.sent + res as u32);
        self.retire(id, Ok(res as u32), Some(buf));
    }

    /// `sendmsg(2)` with one cmsg of up to [`msg::CMSG_MAX`] bytes. Driver owns `buf` as
    /// for [`Io::send`].
    /// Short sends are not continued.
    pub fn send_msg(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        control: msg::Control<'_>,
    ) -> Result<OpId, IoError> {
        self.send_msg_with(fd, buf, len, control, None)
    }

    /// [`Io::send_msg`] to `to`, for an unconnected socket.
    pub fn send_msg_to(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        control: msg::Control<'_>,
        to: SocketAddr,
    ) -> Result<OpId, IoError> {
        self.send_msg_with(fd, buf, len, control, Some(to))
    }

    fn send_msg_with(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        control: msg::Control<'_>,
        to: Option<SocketAddr>,
    ) -> Result<OpId, IoError> {
        self.call(|io| io.send_msg_with_in(fd, buf, len, control, to))
    }

    fn send_msg_with_in(
        &mut self,
        fd: RawFd,
        buf: BufId,
        len: u32,
        control: msg::Control<'_>,
        to: Option<SocketAddr>,
    ) -> Result<OpId, IoError> {
        let too_long = IoError::ControlTooLong {
            len: control.data.len(),
            max: msg::CMSG_MAX,
        };
        let mut room = [0u8; msg::CONTROL_ROOM];
        let encoded = (control.data.len() <= msg::CMSG_MAX)
            .then(|| msg::encode(&mut room, control))
            .flatten();
        let Some(n) = encoded else {
            self.drop_handed(buf);
            return Err(too_long);
        };
        let buf = self.fits(buf, 0, len)?;
        let mut op = Op::new(Kind::SendMsg, fd);
        op.len = len;
        let (id, bid) = self.insert_on(op, buf)?;
        let mem = self.buffer(bid, 0, len);
        let send = queue::Op::SendMsg {
            fd: raw(fd),
            mem,
            control: Mem::EMPTY,
            to,
        };
        let chained = self.q.in_chain();
        let key = match self.q.push_control(send, &room[..n], id.to_user_data()) {
            Ok(key) => key,
            Err(err) => {
                self.abort_push(id);
                return Err(err);
            }
        };
        self.submitted(id, key, chained);
        Ok(id)
    }

    /// Multishot recvmsg with cmsg room. Buffers parse with [`Io::msg`], result is payload length.
    /// `Ok(0)` and errors are final, caller rearms (e.g. after `EKEYEXPIRED`). `ENOBUFS` rearms itself.
    /// Needs the provided ring, else [`IoError::NoBufRing`].
    pub fn recv_msg(&mut self, fd: RawFd) -> Result<OpId, IoError> {
        self.start_recvmsg(fd, false)
    }

    /// [`Io::recv_msg`] with the sender address, for an unconnected socket.
    /// Buffers parse with [`Io::msg_from`].
    pub fn recv_msg_from(&mut self, fd: RawFd) -> Result<OpId, IoError> {
        self.start_recvmsg(fd, true)
    }

    fn start_recvmsg(&mut self, fd: RawFd, named: bool) -> Result<OpId, IoError> {
        self.call(|io| io.start_recvmsg_in(fd, named))
    }

    fn start_recvmsg_in(&mut self, fd: RawFd, named: bool) -> Result<OpId, IoError> {
        if self.group.is_none() {
            return Err(IoError::NoBufRing);
        }
        let head = if named { msg::HEAD_NAMED } else { msg::HEAD };
        if self.bufs.size() as usize <= head {
            return Err(IoError::BadArena {
                bytes: head,
                buffer: self.bufs.size() as usize,
            });
        }
        let mut op = Op::new(Kind::RecvMsg, fd);
        op.multishot = true;
        op.aux = u32::from(named);
        let id = self.insert(op)?;
        self.arm_recvmsg(id, fd, false)?;
        Ok(id)
    }

    pub(super) fn arm_recvmsg(&mut self, id: OpId, fd: RawFd, own: bool) -> Result<(), IoError> {
        let Some(group) = self.group else {
            return Ok(());
        };
        let name = matches!(
            self.ops.get(id),
            Some(SlotState::InFlight { op, .. }) if op.aux == 1
        );
        let control = msg::CONTROL_ROOM as u32;
        let op = queue::Op::RecvMsgMulti {
            fd: raw(fd),
            group,
            name,
            control,
        };
        self.push_op(id, op, own)
    }

    /// Parse a [`Kind::RecvMsg`] buffer.
    pub fn msg(&self, b: &Buf) -> Option<msg::Msg<'_>> {
        msg::parse(self.bufs.filled(b))
    }

    /// Parse a buffer of [`Io::recv_msg_from`].
    pub fn msg_from(&self, b: &Buf) -> Option<msg::Msg<'_>> {
        msg::parse_named(self.bufs.filled(b))
    }

    pub(super) fn done_recvmsg(&mut self, id: OpId, op: Op, stopping: bool, cqe: &Cqe) {
        if cqe.res < 0 {
            return self.selected_failed(id, stopping, cqe);
        }
        let head = if op.aux == 1 {
            msg::HEAD_NAMED
        } else {
            msg::HEAD
        };
        let Some(buf) = self.hold(cqe.buffer(), cqe.res as u32) else {
            // No normal path gets here. Bytes that came are lost, which is no end of stream.
            let payload = (cqe.res as u32).saturating_sub(head as u32);
            if cqe.more() {
                self.deliver_more(id, op, Ok(payload), None, None);
                return;
            }
            let result = match (stopping, payload) {
                (true, _) => Err(Errno::CANCELED),
                (false, 0) => Ok(0),
                (false, _) => Err(Errno::IO),
            };
            self.retire(id, result, None);
            return;
        };
        let payload_len = msg::payload_len_at(self.bufs.filled(&buf), head).unwrap_or(0);
        if payload_len == 0 && !cqe.more() {
            // Empty and final, stream end.
            return self.retire(id, Ok(0), Some(buf));
        }
        self.deliver_more(id, op, Ok(payload_len), Some(buf), None);
        if !cqe.more() && !self.stopped(id, stopping) {
            let res = self.arm_recvmsg(id, op.fd, true);
            self.resubmit_failed(id, op, res);
        }
    }

    /// End an armed op without dropping in-flight completions, unlike [`Io::cancel`].
    /// True means exactly one final completion follows the deliveries already made,
    /// `ECANCELED` unless it ended on its own. A repeating op whose entry completed before
    /// the stop reached it delivers that and is not armed again. A send, write or
    /// [`Io::recv_into`] that moved some of its bytes ends with their count. On a ring an op
    /// waiting in an [`Io::chain`] ends only after the one before it did.
    pub fn stop(&mut self, id: OpId) -> bool {
        match self.ops.get(id) {
            Some(SlotState::WaitingRearm { .. }) => {
                // Waiting for a buffer, nothing in flight.
                self.retire(id, Err(Errno::CANCELED), None);
                true
            }
            Some(SlotState::InFlight { .. } | SlotState::InFlightShared { .. }) => {
                let Some(key) = self.ops.mark_stopping(id) else {
                    return false;
                };
                self.q.cancel(key);
                self.settle_now();
                true
            }
            _ => false,
        }
    }

    /// Poll for readable, or writable with `write`. Completes with `Ok(0)`.
    pub fn ready(&mut self, fd: RawFd, write: bool) -> Result<OpId, IoError> {
        self.call(|io| io.ready_in(fd, write))
    }

    fn ready_in(&mut self, fd: RawFd, write: bool) -> Result<OpId, IoError> {
        let mut op = Op::new(Kind::Ready, fd);
        op.aux = u32::from(write);
        let id = self.insert(op)?;
        let events = if write { libc::POLLOUT } else { libc::POLLIN } as u32;
        self.submit(
            id,
            queue::Op::Poll {
                fd: raw(fd),
                events,
                multi: false,
            },
        )?;
        Ok(id)
    }

    /// Synchronous. Returns driver-owned (read, write) ends. Blocking mode, ring splices wait on it.
    pub fn pipe(&mut self) -> Result<(RawFd, RawFd), IoError> {
        let (r, w) = queue::fds::pipe(false).map_err(IoError::Kernel)?;
        Ok((self.own(r), self.own(w)))
    }

    /// Splice up to `len` bytes, one end must be a pipe. `offset` in `from`, or [`POSITION`].
    /// Short counts are not continued, zero is EOF. Owned by `to`, closing either end cancels it.
    /// Full socket `to` returns short or `EAGAIN`. On epoll an empty `from` gives `EAGAIN`.
    /// `EOPNOTSUPP` on kqueue, Darwin has no splice.
    pub fn splice(
        &mut self,
        from: RawFd,
        offset: u64,
        to: RawFd,
        len: u32,
    ) -> Result<OpId, IoError> {
        self.call(|io| io.splice_in(from, offset, to, len))
    }

    fn splice_in(
        &mut self,
        from: RawFd,
        offset: u64,
        to: RawFd,
        len: u32,
    ) -> Result<OpId, IoError> {
        let mut op = Op::new(Kind::Splice, to);
        op.aux = from as u32;
        op.len = len;
        let id = self.insert(op)?;
        self.submit_late(
            id,
            queue::Op::Splice {
                from: raw(from),
                at: offset,
                to: raw(to),
                len,
            },
        )?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_so_far_handles_overflows_and_stopping() {
        let mut op = Op::new(Kind::SendShared, 3);
        op.len = u32::MAX;
        op.sent = u32::MAX - 4;

        assert_eq!(
            sent_so_far(&op, false, i32::MIN),
            Sent::Ended(Err(Errno::IO))
        );
        assert_eq!(sent_so_far(&op, false, -4096), Sent::Ended(Err(Errno::IO)));
        assert_eq!(sent_so_far(&op, false, -65537), Sent::Ended(Err(Errno::IO)));
        assert_eq!(sent_so_far(&op, false, 16), Sent::Ended(Ok(u32::MAX)));
        assert_eq!(sent_so_far(&op, false, 0), Sent::Ended(Ok(u32::MAX - 4)));
        assert_eq!(
            sent_so_far(&op, true, -Errno::CANCELED.raw_os_error()),
            Sent::Ended(Ok(u32::MAX - 4))
        );
        assert_eq!(sent_so_far(&op, false, 2), Sent::Short(u32::MAX - 2));
    }
}
