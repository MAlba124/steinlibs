//! What the peers of the fake world and the program must agree on. Bytes delivered are the
//! bytes sent, in order, none lost and none twice.

use super::kernel::{Kernel, Object};
use super::rng::scramble;
use super::sock::{packet_bytes, pattern, pipe_source, sender_of};

/// How much of a send the peer has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sent {
    Exactly(u32),
    /// It failed on the way, or was dropped, so any part up to all of it.
    Perhaps,
}

#[derive(Clone, Copy, Default)]
struct Side {
    /// Bytes from the peer the program was handed.
    delivered: u64,
    /// A receive was dropped with what it had taken, so gaps are fine.
    gaps: bool,
    /// Bytes on the wire that belong to a finished send.
    settled: usize,
    /// A send ended without telling how far it came, so what follows is not checked.
    lost_track: bool,
}

#[derive(Default)]
pub(super) struct Ledger {
    streams: Vec<Side>,
    pipes: Vec<Side>,
    /// Sockets with gaps, by index.
    loose_dgrams: Vec<u32>,
    sends: u32,
}

/// Bytes of a send, the first told apart from all others so two sends never look like one.
pub(super) fn message(serial: u32, len: usize) -> Vec<u8> {
    let mut bytes = pattern(scramble(u64::from(serial)) as u32, 0, len);
    for byte in &mut bytes {
        *byte &= 0x7f;
    }
    if let Some(first) = bytes.first_mut() {
        *first = 0x80 | serial as u8 & 0x7f;
    }
    bytes
}

/// The end of the bytes that match the stream at `at`, and how many do.
fn run_at(source: u32, at: u64, bytes: &[u8]) -> Option<(u64, usize)> {
    let own = pattern(source, at, bytes.len());
    let same = own.iter().zip(bytes).take_while(|(own, byte)| own == byte);
    let count = same.count();
    (count > 0 || bytes.is_empty()).then_some((at + count as u64, count))
}

/// The end of `bytes` as runs of the stream in order, each as long as one can be.
fn runs(source: u32, from: u64, taken: u64, mut bytes: &[u8]) -> Option<(u64, usize)> {
    let mut at = from;
    while !bytes.is_empty() {
        let found = (at..taken).filter_map(|at| run_at(source, at, bytes));
        // The first of the longest.
        let (end, count) = found.rev().max_by_key(|(_, count)| *count)?;
        (at, bytes) = (end, &bytes[count..]);
    }
    (at <= taken).then_some((at, 0))
}

fn side_of(sides: &mut Vec<Side>, index: u32) -> &mut Side {
    if sides.len() <= index as usize {
        sides.resize(index as usize + 1, Side::default());
    }
    &mut sides[index as usize]
}

impl Ledger {
    /// A number for the next send, which its bytes follow from.
    pub(super) fn next_send(&mut self) -> u32 {
        self.sends += 1;
        self.sends
    }

    /// The program was handed `bytes` from a stream or a pipe the world feeds.
    pub(super) fn delivered(&mut self, kernel: &mut Kernel, object: Object, bytes: &[u8]) {
        let (side, source, taken) = match object {
            Object::Stream(index) => {
                let taken = kernel.streams[index as usize].taken;
                (side_of(&mut self.streams, index), index, taken)
            }
            Object::PipeRead(index) => {
                let pipe = &kernel.pipes[index as usize];
                if !pipe.fed {
                    return;
                }
                let side = side_of(&mut self.pipes, index);
                (side, pipe_source(index), pipe.taken)
            }
            _ => return,
        };
        let len = bytes.len() as u64;
        // Without gaps the bytes are the next ones. With gaps a dropped receive took some
        // before them, or between two parts of a receive that waits for all.
        let end = match (side.delivered + len <= taken, side.gaps) {
            (false, _) => None,
            (true, false) => {
                run_at(source, side.delivered, bytes).filter(|end| end.1 == bytes.len())
            }
            (true, true) => runs(source, side.delivered, taken, bytes),
        };
        match end {
            Some((end, _)) => side.delivered = end,
            None => {
                let at = side.delivered;
                kernel.fail(format!(
                    "{len} bytes delivered at {at} of {object:?} are not its own"
                ));
            }
        }
    }

    /// The program was handed a datagram, cut to its room.
    pub(super) fn packet(
        &mut self,
        kernel: &mut Kernel,
        index: u32,
        bytes: &[u8],
        from: Option<std::net::SocketAddr>,
    ) {
        let taken = &mut kernel.dgrams[index as usize].taken;
        let found = taken.iter().position(|packet| {
            let whole = packet_bytes(index, *packet);
            whole.starts_with(bytes)
                && (!bytes.is_empty() || whole.is_empty())
                && from.is_none_or(|from| from == sender_of(*packet))
        });
        match found {
            Some(at) => {
                taken.remove(at);
            }
            None => {
                let len = bytes.len();
                kernel.fail(format!(
                    "datagram of {len} bytes from {from:?} was never sent"
                ));
            }
        }
    }

    /// Known, a readiness operation that moved a part of its bytes and then gets no watch
    /// fails without telling of them. True when that may be what this error is.
    pub(super) fn forgot_part(ring: bool, errno: i32) -> bool {
        !ring && errno == libc::ENOMEM && !super::known()
    }

    /// A receive on it was dropped, with whatever it had taken.
    pub(super) fn dropped_receive(&mut self, object: Object) {
        match object {
            Object::Stream(index) => side_of(&mut self.streams, index).gaps = true,
            Object::PipeRead(index) => side_of(&mut self.pipes, index).gaps = true,
            Object::Dgram(index) => self.loose_dgrams.push(index),
            _ => {}
        }
    }

    /// Bytes on the wire no finished send told of, zero once that is unknown.
    pub(super) fn untold(&mut self, kernel: &Kernel, object: Object) -> usize {
        let Object::Stream(index) = object else {
            return 0;
        };
        let side = side_of(&mut self.streams, index);
        match side.lost_track {
            true => 0,
            false => kernel.streams[index as usize].wire.len() - side.settled,
        }
    }

    /// A send on a stream ended. Sends end in the order the program made them.
    pub(super) fn sent(
        &mut self,
        kernel: &mut Kernel,
        object: Object,
        serial: u32,
        len: u32,
        sent: Sent,
    ) {
        let Object::Stream(index) = object else {
            return;
        };
        let side = side_of(&mut self.streams, index);
        let count = match sent {
            _ if side.lost_track => return,
            Sent::Exactly(count) => count as usize,
            Sent::Perhaps => {
                side.lost_track = true;
                return;
            }
        };
        let wire = &kernel.streams[index as usize].wire[side.settled..];
        let expected = message(serial, len as usize);
        side.settled += count;
        if count > expected.len() || !wire.starts_with(&expected[..count.min(expected.len())]) {
            let had = wire.len();
            let text =
                format!("{count} bytes of send {serial} are not next of {had} on {object:?}");
            kernel.fail(text);
        }
    }

    /// Nothing is under way, so every byte taken was delivered and every byte on the wire
    /// belongs to a send that said so.
    pub(super) fn settled(&mut self, kernel: &mut Kernel) {
        self.streams.resize(kernel.streams.len(), Side::default());
        self.pipes.resize(kernel.pipes.len(), Side::default());
        for (index, side) in self.streams.iter().enumerate() {
            let stream = &kernel.streams[index];
            let (taken, wire) = (stream.taken, stream.wire.len());
            if !side.gaps && side.delivered != taken {
                let had = side.delivered;
                kernel.fail(format!(
                    "stream {index} gave {taken} bytes, {had} were delivered"
                ));
            }
            if !side.lost_track && side.settled != wire {
                let known = side.settled;
                kernel.fail(format!(
                    "stream {index} sent {wire} bytes, {known} were reported"
                ));
            }
        }
        for (index, side) in self.pipes.iter().enumerate() {
            let taken = kernel.pipes[index].taken;
            if kernel.pipes[index].fed && !side.gaps && side.delivered != taken {
                let had = side.delivered;
                kernel.fail(format!(
                    "pipe {index} gave {taken} bytes, {had} were delivered"
                ));
            }
        }
        for index in 0..kernel.dgrams.len() {
            let left = kernel.dgrams[index].taken.len();
            if left > 0 && !self.loose_dgrams.contains(&(index as u32)) {
                kernel.fail(format!("socket {index} lost {left} datagrams"));
            }
        }
    }
}
