//! Server-turn helpers that avoid io-wq punts and extra syscalls.
//! Kernel 7.1 (`examples/punt.rs`) always punts statx to a worker. Cached open, read and close run inline.

use super::*;

impl Io {
    /// Stat the fd an in-flight open returns, as a plain call once it lands. No punt.
    /// Completes in the same tick as the open. Open failure propagates, cancel gives `ECANCELED`.
    /// One stat per open, asked before its descriptor is closed, as it names the number.
    /// Buffers shorter than [`crate::file::META_LEN`] are [`IoError::TooLong`].
    pub fn stat_opened(&mut self, open: OpId) -> Result<OpId, IoError> {
        self.call(|io| io.stat_opened_in(open))
    }

    fn stat_opened_in(&mut self, open: OpId) -> Result<OpId, IoError> {
        let Some(open_state) = self.ops.open_for_stat(open) else {
            return Err(IoError::NotOpening);
        };
        let max = self.bufs.size() as usize;
        let len = crate::file::META_LEN as usize;
        if max < len {
            return Err(IoError::TooLong { len, max });
        }
        let bid = self.bufs.take_lent().map_err(|_| IoError::BuffersFull)?;
        let Some(stat_id) = self.ops.insert_waiting_stat(bid) else {
            self.free_buf(bid);
            return Err(IoError::OpsFull);
        };
        self.ops.attach_stat(open, stat_id);
        let OpenForStat::Landed(fd) = open_state else {
            return Ok(stat_id);
        };
        // Open already landed, its result is queued. A posted value may have the same bits.
        let landed =
            |comp: &&Completion| comp.op == open && matches!(comp.kind, Kind::Open | Kind::Open2);
        let failed = self.done.iter().find(landed);
        match failed.and_then(|comp| comp.result.err()) {
            Some(err) => self.retire(stat_id, Err(err), None),
            None => self.stat_fd_now(stat_id, fd, bid),
        }
        Ok(stat_id)
    }

    /// Answer the stat waiting on an open, if still waiting.
    pub(super) fn stat_landed(&mut self, stat_id: OpId, result: Result<RawFd, Errno>) {
        let Some(&SlotState::WaitingStat { bid }) = self.ops.get(stat_id) else {
            return;
        };
        match result {
            Ok(fd) => self.stat_fd_now(stat_id, fd, bid),
            Err(err) => self.retire(stat_id, Err(err), None),
        }
    }

    /// The queue owns the fd from here and never closes it again, nor cancels the close,
    /// see [`Queue::close`]. A refused push hands it back. Ring fds never come here, see
    /// [`Io::close`].
    pub(super) fn close_in_batch(&mut self, fd: RawFd, file: OwnedFd) -> Result<(), OwnedFd> {
        let closed = self.q.close(file, CLOSING | u64::from(fd as u32));
        closed.map(drop).map_err(|refused| refused.fd)
    }

    /// Whether a non-waiting [`Io::tick`] could find work, checked without a syscall.
    /// Always true on epoll or a ring without the deferred-work flag.
    pub fn pending(&mut self) -> bool {
        if !self.done.is_empty() {
            return true;
        }
        if (self.wake_rearm || self.mail_rearm) && self.q.room() > 0 {
            return true;
        }
        if self.has_ready_parked_close() {
            return true;
        }
        // Bufferless receives rearm on tick once a buffer of their kind frees.
        let mut waiting = self.ops.first_rearm();
        if (self.bufs.is_empty() && self.ring_free == 0) || self.q.room() == 0 {
            waiting = None;
        }
        while let Some(id) = waiting {
            if self.can_rearm(id) {
                return true;
            }
            waiting = self.ops.next_rearm(id);
        }
        self.q.pending()
    }

    /// A receive waiting for a buffer finds one. A multishot one on the provided ring
    /// needs a ring buffer, any other a free list one.
    pub(super) fn can_rearm(&self, id: OpId) -> bool {
        let Some(SlotState::WaitingRearm { op, .. }) = self.ops.get(id) else {
            return false;
        };
        let multi = op.kind == Kind::RecvMsg || (op.kind == Kind::Recv && op.multishot);
        if multi && self.group.is_some() {
            self.ring_free > 0
        } else {
            !self.bufs.is_empty()
        }
    }
}
