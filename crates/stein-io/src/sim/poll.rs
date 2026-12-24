//! Readiness of the fake kernel, `poll(2)`, `epoll(7)` and the waits of a ring.
//!
//! An edge is a wake of the object, new bytes say, not a change of its state. A wait looks
//! at each woken descriptor again and reports what holds then, as `ep_send_events` does, so
//! an edge spent on nothing is not reported.

use std::os::fd::RawFd;

use super::kernel::{Kernel, Object, note};
use super::mix::Knob;
use super::sock::Phase;

const IN: u32 = libc::POLLIN as u32;
const OUT: u32 = libc::POLLOUT as u32;
const ERR: u32 = libc::POLLERR as u32;
const HUP: u32 = libc::POLLHUP as u32;
const RDHUP: u32 = libc::POLLRDHUP as u32;
/// Reported whether asked for or not.
pub(super) const ALWAYS: u32 = ERR | HUP;
const EDGE: u32 = libc::EPOLLET as u32;

/// A descriptor in an epoll set, keyed by number and open file as in the kernel.
#[derive(Clone, Copy)]
pub(super) struct Interest {
    pub(super) epoll: u32,
    pub(super) desc: u32,
    pub(super) fd: RawFd,
    pub(super) events: u32,
    pub(super) data: u64,
    /// On the ready list since this edge, zero for not on it.
    pub(super) since: u32,
}

impl Kernel {
    /// What `poll` says of an open file now.
    pub(super) fn readiness(&mut self, desc: u32) -> u32 {
        let when = |hit: bool, bits: u32| if hit { bits } else { 0 };
        match self.object(desc) {
            Object::Stream(index) => {
                let stream = &mut self.streams[index as usize];
                if stream.dead {
                    return IN | OUT | HUP | RDHUP | when(stream.error != 0, ERR);
                }
                match stream.phase {
                    Phase::Idle => return OUT | HUP,
                    Phase::Connecting => return 0,
                    Phase::Open => {}
                }
                stream.wants_room |= !stream.writable();
                when(stream.waiting() > 0 || stream.fin, IN)
                    | when(stream.fin, RDHUP)
                    | when(stream.writable(), OUT)
            }
            Object::Listener(index) => when(!self.listeners[index as usize].waiting.is_empty(), IN),
            Object::Dgram(index) => {
                let dgram = &self.dgrams[index as usize];
                when(!dgram.waiting.is_empty(), IN) | when(dgram.read == dgram.wire.len(), OUT)
            }
            Object::PipeRead(index) => {
                let pipe = &self.pipes[index as usize];
                when(!pipe.bytes.is_empty(), IN) | when(!pipe.writable_end, HUP)
            }
            Object::PipeWrite(index) => {
                let pipe = &self.pipes[index as usize];
                let room = pipe.room - pipe.bytes.len() >= libc::PIPE_BUF;
                when(room, OUT) | when(!pipe.readable_end, ERR)
            }
            Object::File { .. } | Object::Dir => IN | OUT,
            Object::Event => OUT | when(self.descs[desc as usize].word > 0, IN),
            Object::Timer => {
                let due = self.descs[desc as usize].word;
                when(due != 0 && due <= self.now, IN)
            }
            Object::Epoll => when(self.epoll_has_news(desc), IN),
            Object::Ring(_) => 0,
        }
    }

    /// An epoll set polls readable while an entry on its ready list still is ready.
    fn epoll_has_news(&mut self, epoll: u32) -> bool {
        (0..self.interests.len()).any(|at| {
            let interest = self.interests[at];
            let listed = interest.epoll == epoll && interest.since != 0;
            listed && self.readiness(interest.desc) & (interest.events | ALWAYS) != 0
        })
    }

    /// The world does something while the crate is on its way into a call.
    pub(super) fn races(&mut self) {
        if self.strikes(Knob::race_call) && !self.dropping {
            self.world_moves();
        }
    }

    /// Something happened to an object, everyone who waits on it hears.
    pub(super) fn wake(&mut self, object: Object) {
        for desc in 0..self.descs.len() {
            if self.descs[desc].refs > 0 && self.descs[desc].object == object {
                self.wake_desc(desc as u32);
            }
        }
    }

    pub(super) fn wake_desc(&mut self, desc: u32) {
        for interest in &mut self.interests {
            if interest.desc == desc && interest.since == 0 {
                self.edges += 1;
                interest.since = self.edges;
            }
        }
        self.wake_requests(desc);
    }

    pub(super) fn epoll_ctl(
        &mut self,
        epoll: RawFd,
        op: i32,
        fd: RawFd,
        events: u32,
        data: u64,
    ) -> i32 {
        self.races();
        let (Some(epoll), Some(desc)) = (self.desc_of(epoll), self.desc_of(fd)) else {
            return -libc::EBADF;
        };
        if matches!(self.object(desc), Object::File { .. } | Object::Dir) {
            return -libc::EPERM;
        }
        let same = |old: &Interest| old.epoll == epoll && old.desc == desc && old.fd == fd;
        let found = self.interests.iter().position(same);
        note!(self, "   epoll_ctl({op}, {fd})");
        match (op, found) {
            (libc::EPOLL_CTL_ADD, Some(_)) => return -libc::EEXIST,
            (libc::EPOLL_CTL_ADD, None) => {
                // Its own timer goes in at the start, where a failure is just reported.
                if self.object(desc) != Object::Timer && self.strikes(Knob::no_watch) {
                    return -libc::ENOMEM;
                }
                self.interests.push(Interest {
                    epoll,
                    desc,
                    fd,
                    events,
                    data,
                    since: 0,
                });
            }
            (_, None) => return -libc::ENOENT,
            (libc::EPOLL_CTL_DEL, Some(at)) => {
                self.interests.remove(at);
                return 0;
            }
            (_, Some(at)) => {
                (self.interests[at].events, self.interests[at].data) = (events, data);
            }
        }
        // An add or change reports what is ready already, see epoll(7).
        let ready = self.readiness(desc) & (events | ALWAYS) != 0;
        if let Some(at) = self.interests.iter().position(same)
            && ready
            && self.interests[at].since == 0
        {
            self.edges += 1;
            self.interests[at].since = self.edges;
        }
        0
    }

    /// The events of one `epoll_wait`, waiting until `until` for the first.
    pub(super) fn epoll_wait(
        &mut self,
        epoll: RawFd,
        most: usize,
        until: Option<u64>,
    ) -> Result<Vec<(u32, u64)>, i32> {
        let Some(epoll) = self.desc_of(epoll) else {
            return Err(-libc::EBADF);
        };
        loop {
            if self.strikes(Knob::spurious) {
                self.wake_anyone();
            }
            let events = self.collect(epoll, most);
            if !events.is_empty() {
                return Ok(events);
            }
            if until.is_none_or(|until| until > self.now) && self.strikes(Knob::eintr) {
                return Err(-libc::EINTR);
            }
            if !self.idle_wait(until) {
                if until.is_none() {
                    self.fail("epoll_wait would never return".into());
                }
                return Ok(Vec::new());
            }
        }
    }

    /// Whether a wait on the epoll set itself comes back at once.
    pub(super) fn set_readable(&mut self, epoll: RawFd) -> bool {
        let Some(epoll) = self.desc_of(epoll) else {
            return false;
        };
        (0..self.interests.len()).any(|at| {
            let interest = self.interests[at];
            interest.epoll == epoll
                && interest.since != 0
                && self.readiness(interest.desc) & (interest.events | ALWAYS) != 0
        })
    }

    /// An edge with no news, as a wake meant for another waiter gives.
    fn wake_anyone(&mut self) {
        let count = self.interests.len() as u32;
        if count > 0 {
            let desc = self.interests[self.rng.below(count) as usize].desc;
            self.wake_desc(desc);
        }
    }

    fn collect(&mut self, epoll: u32, most: usize) -> Vec<(u32, u64)> {
        let mut listed: Vec<(u32, usize)> = Vec::new();
        for (at, interest) in self.interests.iter().enumerate() {
            if interest.epoll == epoll && interest.since != 0 {
                listed.push((interest.since, at));
            }
        }
        listed.sort_unstable();
        let mut events = Vec::new();
        for (_, at) in listed {
            if events.len() >= most {
                break;
            }
            let interest = self.interests[at];
            let ready = self.readiness(interest.desc) & (interest.events | ALWAYS);
            if ready == 0 || interest.events & EDGE != 0 {
                self.interests[at].since = 0;
            }
            if ready != 0 {
                note!(self, "   event fd {} {ready:#x}", interest.fd);
                events.push((ready, interest.data));
            }
        }
        events
    }

    /// `poll(2)` on a ring or an epoll for reading, until `until`. A ring is readable with
    /// completions or, set up with `DEFER_TASKRUN`, task work to run, an epoll with a ready
    /// descriptor. On the other rings the wait itself runs task work.
    pub(super) fn wait_readable(&mut self, fd: RawFd, until: Option<u64>) -> bool {
        let Some(desc) = self.desc_of(fd) else {
            return false;
        };
        loop {
            let ready = match self.object(desc) {
                Object::Ring(ring) => self.ring_readable(ring),
                _ => (0..self.interests.len()).any(|at| {
                    let interest = self.interests[at];
                    interest.epoll == desc
                        && interest.since != 0
                        && self.readiness(interest.desc) & (interest.events | ALWAYS) != 0
                }),
            };
            if ready || !self.idle_wait(until) {
                note!(self, "   poll(own fd) says {ready}");
                return ready;
            }
        }
    }

    /// `poll(2)` of one descriptor, without waiting.
    pub(super) fn poll_now(&mut self, fd: RawFd, events: u32) -> u32 {
        self.races();
        match self.desc_of(fd) {
            Some(desc) => self.readiness(desc) & (events | ALWAYS),
            None => libc::POLLNVAL as u32,
        }
    }
}
