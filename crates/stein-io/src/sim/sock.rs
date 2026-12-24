//! Sockets and pipes of the fake kernel, and the peers behind them.
//!
//! A peer sends bytes that follow from the stream and the position, so any byte that
//! reaches the program tells where it belongs. What the program sends is kept whole.

use std::collections::VecDeque;
use std::net::SocketAddr;

use super::kernel::{Desc, Kernel, Object, Owner, Span, note};
use super::mix::Knob;
use super::rng::scramble;

/// How far a stream socket is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Idle,
    Connecting,
    Open,
}

/// A connected stream socket. Its other end is the world.
pub(super) struct Stream {
    pub(super) peer: SocketAddr,
    pub(super) phase: Phase,
    pub(super) room: u32,
    /// Bytes the peer sent, and how many of them the program took.
    pub(super) arrived: u64,
    pub(super) taken: u64,
    /// The peer sends no more.
    pub(super) fin: bool,
    /// An error the next call reports, as `SO_ERROR` does.
    pub(super) error: i32,
    /// The connect failed.
    pub(super) refused: bool,
    /// Reset or refused, nothing moves any more.
    pub(super) dead: bool,
    /// Every byte the program sent, and how many the peer read.
    pub(super) wire: Vec<u8>,
    pub(super) read: usize,
    /// A send found no room, so room makes an edge. TCP's `SOCK_NOSPACE`.
    pub(super) wants_room: bool,
}

/// Connections the world made and nobody accepted yet.
pub(super) struct Listener {
    pub(super) waiting: VecDeque<u32>,
    pub(super) made: u32,
}

/// One datagram for the program.
#[derive(Clone, Copy, Debug)]
pub(super) struct Packet {
    pub(super) serial: u32,
    pub(super) len: u32,
}

pub(super) struct Dgram {
    pub(super) waiting: VecDeque<Packet>,
    /// Taken by the program's receives and not yet matched by the ledger.
    pub(super) taken: Vec<Packet>,
    pub(super) made: u32,
    pub(super) peer: Option<SocketAddr>,
    /// Datagrams the program sent, the first `read` gone from the buffer.
    pub(super) wire: Vec<(Vec<u8>, SocketAddr)>,
    pub(super) read: usize,
}

/// Datagrams a socket's send buffer holds.
const DGRAM_ROOM: usize = 4;
/// Datagrams and connections that wait at most.
const BACKLOG: usize = 3;
/// Connections one listener gets in a schedule.
const MOST_CONNECTIONS: u32 = 24;

pub(super) struct Pipe {
    pub(super) bytes: VecDeque<u8>,
    pub(super) room: usize,
    /// Whether the far end is open.
    pub(super) readable_end: bool,
    pub(super) writable_end: bool,
    /// The world writes it, as a peer does a stream.
    pub(super) fed: bool,
    /// The world reads it.
    pub(super) drained: bool,
    pub(super) arrived: u64,
    pub(super) taken: u64,
}

/// Which stream a byte belongs to, sockets and pipes kept apart.
pub(super) const fn pipe_source(pipe: u32) -> u32 {
    pipe | 1 << 31
}

/// Bytes `[at, at + len)` a peer sends on `source`.
pub(super) fn pattern(source: u32, at: u64, len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len + 8);
    let mut word_at = at / 8;
    while bytes.len() < len + (at % 8) as usize {
        let word = scramble((u64::from(source) << 32) ^ word_at);
        bytes.extend_from_slice(&word.to_le_bytes());
        word_at += 1;
    }
    bytes.drain(..(at % 8) as usize);
    bytes.truncate(len);
    bytes
}

/// The payload of datagram `serial` to socket `dgram`.
pub(super) fn packet_bytes(dgram: u32, packet: Packet) -> Vec<u8> {
    let source = scramble(u64::from(dgram) << 32 | u64::from(packet.serial)) as u32;
    pattern(source, 0, packet.len as usize)
}

/// Where the world's peer number `index` lives.
pub(super) fn peer_of(index: u32) -> SocketAddr {
    SocketAddr::from((
        [10, 1, (index >> 8) as u8, index as u8],
        4000 + index as u16,
    ))
}

/// Where datagram `serial` to a socket comes from.
pub(super) fn sender_of(packet: Packet) -> SocketAddr {
    SocketAddr::from(([10, 2, 0, packet.serial as u8], 9000 + packet.serial as u16))
}

/// A `sockaddr_in`. The fake world has no other family.
pub(super) fn sockaddr(addr: SocketAddr) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    if let SocketAddr::V4(inet) = addr {
        bytes[..2].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
        bytes[2..4].copy_from_slice(&inet.port().to_be_bytes());
        bytes[4..8].copy_from_slice(&inet.ip().octets());
    }
    bytes
}

/// What a receive came back with.
pub(super) struct Received {
    pub(super) res: i32,
    pub(super) from: Option<SocketAddr>,
    /// `MSG_TRUNC` for a datagram cut short.
    pub(super) flags: u32,
}

impl Received {
    fn plain(res: i32) -> Received {
        Received {
            res,
            from: None,
            flags: 0,
        }
    }
}

impl Stream {
    pub(super) fn waiting(&self) -> u64 {
        self.arrived - self.taken
    }

    pub(super) fn free(&self) -> usize {
        self.room as usize - (self.wire.len() - self.read)
    }

    /// `poll` says writable from a third of the buffer up, a send moves bytes before that.
    pub(super) fn writable(&self) -> bool {
        self.free() * 3 >= self.room as usize
    }

    pub(super) fn ended(&self) -> bool {
        self.fin || self.dead
    }
}

impl Kernel {
    pub(super) fn add_stream(&mut self, phase: Phase) -> u32 {
        let index = self.streams.len() as u32;
        let room = self.rng.between(24, self.mix.get(Knob::sock_room).max(24));
        self.streams.push(Stream {
            peer: peer_of(index),
            phase,
            room,
            arrived: 0,
            taken: 0,
            fin: false,
            error: 0,
            refused: false,
            dead: false,
            wire: Vec::new(),
            read: 0,
            wants_room: false,
        });
        index
    }

    pub(super) fn add_listener(&mut self) -> u32 {
        self.listeners.push(Listener {
            waiting: VecDeque::new(),
            made: 0,
        });
        self.listeners.len() as u32 - 1
    }

    pub(super) fn add_dgram(&mut self, peer: Option<SocketAddr>) -> u32 {
        self.dgrams.push(Dgram {
            waiting: VecDeque::new(),
            taken: Vec::new(),
            made: 0,
            peer,
            wire: Vec::new(),
            read: 0,
        });
        self.dgrams.len() as u32 - 1
    }

    /// A pipe whose ends the program holds, or one with an end in the world.
    pub(super) fn add_pipe(&mut self, fed: bool, drained: bool) -> u32 {
        self.pipes.push(Pipe {
            bytes: VecDeque::new(),
            room: 4096,
            readable_end: true,
            writable_end: true,
            fed,
            drained,
            arrived: 0,
            taken: 0,
        });
        self.pipes.len() as u32 - 1
    }

    // What the program does.

    /// A receive that does not wait. `EAGAIN` for nothing there.
    pub(super) fn receive(&mut self, desc: u32, into: Span, what: &str) -> Received {
        self.taken_unread(what);
        match self.object(desc) {
            Object::Stream(index) => Received::plain(self.receive_stream(index, into, what)),
            Object::Dgram(index) => self.receive_packet(index, into, what),
            _ => Received::plain(-libc::ENOTSOCK),
        }
    }

    /// A readiness queue that goes has cancelled its operations, so it makes no call that
    /// takes bytes nobody will read. The socket may outlive it.
    fn taken_unread(&mut self, what: &str) {
        if self.dropping && self.backing == super::mix::Backing::Epoll {
            self.fail(format!("a drop calls {what} for nobody"));
        }
    }

    fn receive_stream(&mut self, index: u32, into: Span, what: &str) -> i32 {
        let stream = &mut self.streams[index as usize];
        let count = stream.waiting().min(into.len as u64) as usize;
        if count == 0 {
            return match core::mem::take(&mut stream.error) {
                0 if stream.ended() => 0,
                0 => -libc::EAGAIN,
                error => -error,
            };
        }
        let at = stream.taken;
        stream.taken += count as u64;
        let mut bytes = pattern(index, at, count);
        if self.strikes(Knob::corrupt) {
            bytes[0] ^= 1;
        }
        self.copy_out(into.at, &bytes, what);
        count as i32
    }

    fn receive_packet(&mut self, index: u32, into: Span, what: &str) -> Received {
        let dgram = &mut self.dgrams[index as usize];
        let Some(packet) = dgram.waiting.pop_front() else {
            return Received::plain(-libc::EAGAIN);
        };
        let count = into.len.min(packet.len as usize);
        dgram.taken.push(packet);
        let bytes = packet_bytes(index, packet);
        self.copy_out(into.at, &bytes[..count], what);
        let cut = count < packet.len as usize;
        Received {
            res: count as i32,
            from: Some(sender_of(packet)),
            flags: if cut { libc::MSG_TRUNC as u32 } else { 0 },
        }
    }

    /// A send that does not wait.
    pub(super) fn transmit(
        &mut self,
        desc: u32,
        from: Span,
        to: Option<SocketAddr>,
        what: &str,
    ) -> i32 {
        let bytes = self.copy_in(from, what);
        match self.object(desc) {
            Object::Stream(index) => self.transmit_stream(index, &bytes),
            Object::Dgram(index) => {
                let dgram = &mut self.dgrams[index as usize];
                let Some(to) = to.or(dgram.peer) else {
                    return -libc::EDESTADDRREQ;
                };
                if dgram.wire.len() - dgram.read >= DGRAM_ROOM {
                    return -libc::EAGAIN;
                }
                dgram.wire.push((bytes, to));
                from.len as i32
            }
            _ => -libc::ENOTSOCK,
        }
    }

    pub(super) fn transmit_stream(&mut self, index: u32, bytes: &[u8]) -> i32 {
        let stream = &mut self.streams[index as usize];
        if stream.dead {
            return match core::mem::take(&mut stream.error) {
                0 => -libc::EPIPE,
                error => -error,
            };
        }
        if stream.phase != Phase::Open {
            stream.wants_room = true;
            return -libc::EAGAIN;
        }
        let count = stream.free().min(bytes.len());
        stream.wants_room |= count < bytes.len();
        if count == 0 && !bytes.is_empty() {
            return -libc::EAGAIN;
        }
        stream.wire.extend_from_slice(&bytes[..count]);
        count as i32
    }

    /// Take a waiting connection. Returns its number and stream.
    pub(super) fn accept(&mut self, desc: u32, nonblock: bool) -> Result<(i32, u32), i32> {
        let Object::Listener(index) = self.object(desc) else {
            return Err(-libc::ENOTSOCK);
        };
        self.taken_unread("accept");
        if self.listeners[index as usize].waiting.is_empty() {
            return Err(-libc::EAGAIN);
        }
        if self.strikes(Knob::io_error) {
            // The connection is gone before it was taken, or the table is full.
            if self.rng.chance(500) {
                return Err(-libc::EMFILE);
            }
            self.listeners[index as usize].waiting.pop_front();
            return Err(-libc::ECONNABORTED);
        }
        let waiting = &mut self.listeners[index as usize].waiting;
        let stream = waiting.pop_front().ok_or(-libc::EAGAIN)?;
        let fd = self.open(Object::Stream(stream), nonblock, Owner::Crate);
        Ok((fd, stream))
    }

    /// `connect(2)` without waiting.
    pub(super) fn connect(&mut self, desc: u32, to: SocketAddr) -> i32 {
        let index = match self.object(desc) {
            Object::Stream(index) => index,
            Object::Dgram(index) => {
                self.dgrams[index as usize].peer = Some(to);
                return 0;
            }
            _ => return -libc::ENOTSOCK,
        };
        match self.streams[index as usize].phase {
            Phase::Connecting => return -libc::EALREADY,
            // Asked again, a connect that failed says why, or that it was aborted when
            // another call took the reason, as `inet_stream_connect` does.
            Phase::Open if self.streams[index as usize].refused => {
                return match core::mem::take(&mut self.streams[index as usize].error) {
                    0 => -libc::ECONNABORTED,
                    error => -error,
                };
            }
            Phase::Open => return -libc::EISCONN,
            Phase::Idle => {}
        }
        self.streams[index as usize].peer = to;
        self.streams[index as usize].phase = Phase::Connecting;
        if !self.roll(Knob::instant) {
            return -libc::EINPROGRESS;
        }
        self.settle_connect(index);
        // The answer wakes whoever polls the socket, though this call has it already.
        self.wake(Object::Stream(index));
        // On loopback the refusal is there before the call returns, but it does not look.
        if self.streams[index as usize].refused && self.rng.chance(500) {
            return -libc::EINPROGRESS;
        }
        -core::mem::take(&mut self.streams[index as usize].error)
    }

    fn settle_connect(&mut self, index: u32) {
        let refused = self.strikes(Knob::refuse);
        let stream = &mut self.streams[index as usize];
        stream.phase = Phase::Open;
        if refused {
            (stream.dead, stream.error) = (true, libc::ECONNREFUSED);
            stream.refused = true;
        }
    }

    pub(super) fn read_pipe(&mut self, index: u32, into: Span, what: &str) -> i32 {
        let pipe = &mut self.pipes[index as usize];
        let count = pipe.bytes.len().min(into.len);
        if count == 0 {
            return if pipe.writable_end { -libc::EAGAIN } else { 0 };
        }
        let bytes: Vec<u8> = pipe.bytes.drain(..count).collect();
        pipe.taken += count as u64;
        self.copy_out(into.at, &bytes, what);
        self.wake(Object::PipeWrite(index));
        count as i32
    }

    pub(super) fn write_pipe(&mut self, index: u32, bytes: &[u8]) -> i32 {
        let pipe = &mut self.pipes[index as usize];
        if !pipe.readable_end {
            return -libc::EPIPE;
        }
        let count = (pipe.room - pipe.bytes.len()).min(bytes.len());
        // Up to PIPE_BUF a write is whole or nothing, see pipe(7).
        if count == 0 || (count < bytes.len() && bytes.len() <= libc::PIPE_BUF) {
            return -libc::EAGAIN;
        }
        pipe.bytes.extend(&bytes[..count]);
        self.wake(Object::PipeRead(index));
        count as i32
    }

    // What the world does.

    /// One thing happens out there, if something can. True when it did.
    pub(super) fn world_moves(&mut self) -> bool {
        let live = |desc: &Desc| desc.refs > 0;
        let count = self.descs.iter().filter(|desc| live(desc)).count() as u32;
        let skip = self.rng.below(count) as usize;
        let objects = self.descs.iter().filter(|desc| live(desc));
        let order: Vec<Object> = objects.map(|desc| desc.object).collect();
        let (first, last) = order.split_at(skip.min(order.len()));
        last.iter().chain(first).any(|object| match *object {
            Object::Stream(index) => self.peer_moves(index),
            Object::Listener(index) => self.connection_arrives(index),
            Object::Dgram(index) => self.packet_moves(index),
            Object::PipeRead(index) => self.pipe_fed(index),
            Object::PipeWrite(index) => self.pipe_drained(index),
            _ => false,
        })
    }

    fn peer_moves(&mut self, index: u32) -> bool {
        let stream = &self.streams[index as usize];
        if stream.dead || stream.phase == Phase::Idle {
            return false;
        }
        if stream.phase == Phase::Connecting {
            self.settle_connect(index);
            note!(self, "   ~ stream {index} connect settles");
            self.wake(Object::Stream(index));
            return true;
        }
        if self.roll(Knob::reset) {
            let stream = &mut self.streams[index as usize];
            (stream.dead, stream.error) = (true, libc::ECONNRESET);
            note!(self, "   ~ stream {index} reset");
            self.wake(Object::Stream(index));
            return true;
        }
        match self.rng.chance(500) {
            true => self.peer_sends(index) || self.peer_reads(index),
            false => self.peer_reads(index) || self.peer_sends(index),
        }
    }

    fn peer_sends(&mut self, index: u32) -> bool {
        let stream = &self.streams[index as usize];
        let room = u64::from(stream.room) - stream.waiting().min(u64::from(stream.room));
        if stream.fin {
            return false;
        }
        if self.roll(Knob::fin) {
            self.streams[index as usize].fin = true;
            note!(self, "   ~ stream {index} ends");
        } else if room > 0 {
            let count = self.rng.between(1, room as u32);
            self.streams[index as usize].arrived += u64::from(count);
            note!(self, "   ~ stream {index} gets {count} bytes");
        } else {
            return false;
        }
        self.wake(Object::Stream(index));
        true
    }

    fn peer_reads(&mut self, index: u32) -> bool {
        let stream = &self.streams[index as usize];
        let unread = stream.wire.len() - stream.read;
        if unread == 0 {
            return false;
        }
        let count = self.rng.between(1, unread as u32) as usize;
        let stream = &mut self.streams[index as usize];
        stream.read += count;
        note!(self, "   ~ stream {index} peer reads {count} bytes");
        if stream.wants_room && stream.writable() {
            stream.wants_room = false;
            self.wake(Object::Stream(index));
        }
        true
    }

    fn connection_arrives(&mut self, index: u32) -> bool {
        let listener = &self.listeners[index as usize];
        if listener.waiting.len() >= BACKLOG || listener.made >= MOST_CONNECTIONS {
            return false;
        }
        let stream = self.add_stream(Phase::Open);
        let listener = &mut self.listeners[index as usize];
        listener.waiting.push_back(stream);
        listener.made += 1;
        note!(self, "   ~ listener {index} gets stream {stream}");
        self.wake(Object::Listener(index));
        true
    }

    fn packet_moves(&mut self, index: u32) -> bool {
        let dgram = &mut self.dgrams[index as usize];
        if dgram.read < dgram.wire.len() && self.rng.chance(500) {
            dgram.read = dgram.wire.len();
            note!(self, "   ~ socket {index} sends its datagrams");
            self.wake(Object::Dgram(index));
            return true;
        }
        if dgram.waiting.len() >= BACKLOG {
            return false;
        }
        let empty = self.roll(Knob::empty);
        let len = if empty { 0 } else { self.rng.between(1, 200) };
        let dgram = &mut self.dgrams[index as usize];
        let serial = dgram.made;
        dgram.made += 1;
        dgram.waiting.push_back(Packet { serial, len });
        note!(self, "   ~ socket {index} gets datagram {serial} of {len}");
        self.wake(Object::Dgram(index));
        true
    }

    fn pipe_fed(&mut self, index: u32) -> bool {
        let pipe = &self.pipes[index as usize];
        if !pipe.fed || !pipe.writable_end || pipe.bytes.len() > 512 {
            return false;
        }
        if self.roll(Knob::fin) {
            self.pipes[index as usize].writable_end = false;
            note!(self, "   ~ pipe {index} ends");
        } else {
            let count = self.rng.between(1, 200) as usize;
            let pipe = &mut self.pipes[index as usize];
            pipe.bytes
                .extend(pattern(pipe_source(index), pipe.arrived, count));
            pipe.arrived += count as u64;
            note!(self, "   ~ pipe {index} gets {count} bytes");
        }
        self.wake(Object::PipeRead(index));
        true
    }

    fn pipe_drained(&mut self, index: u32) -> bool {
        let ends = self.roll(Knob::fin);
        let pipe = &mut self.pipes[index as usize];
        if pipe.drained && !pipe.readable_end {
            return false;
        }
        if pipe.drained && ends {
            pipe.readable_end = false;
            note!(self, "   ~ pipe {index} loses its reader");
            self.wake(Object::PipeWrite(index));
            return true;
        }
        let pipe = &mut self.pipes[index as usize];
        if !pipe.drained || pipe.bytes.is_empty() {
            return false;
        }
        pipe.bytes.clear();
        self.wake(Object::PipeWrite(index));
        true
    }
}
