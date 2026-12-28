//! The driver keeps positions of an op in side tables. One that drifts would hand out
//! region bytes the kernel still writes, so random ops check them after every step.

use super::*;
use rustix::net::SocketType;

fn check_side_indices(io: &Io, label: &str) {
    for (pos, &slot) in io.span_slots.iter().enumerate() {
        let span = io.ops.slot_span(slot).expect("a slot without a span");
        assert_eq!(span.pos() as usize, pos, "{label} span position");
    }
    let mut live = 0;
    let mut waiting = 0;
    let mut cursor = 0;
    while let Some(id) = io.ops.next_live(cursor) {
        cursor = id.slot() + 1;
        live += 1;
        waiting += usize::from(matches!(
            io.ops.get(id),
            Some(SlotState::WaitingRearm { .. })
        ));
    }
    assert_eq!(live, io.in_flight(), "{label} live ops");
    let listed = std::iter::successors(io.ops.first_rearm(), |id| io.ops.next_rearm(*id));
    assert_eq!(listed.count(), waiting, "{label} waiting receives");

    let mut want = vec![(0u32, 0u32, 0u32); io.fd_counts.len()];
    io.ops.visit_fds(|slot, fd, chained| {
        if let Some(entry) = want.get_mut(fd as usize) {
            match chained {
                true => entry.1 += 1,
                false => {
                    entry.0 += 1;
                    entry.2 ^= slot;
                }
            }
        }
    });
    for (fd, counts) in io.fd_counts.iter().enumerate() {
        let got = (counts.live, counts.chained, counts.slots);
        assert_eq!(got, want[fd], "{label} fd {fd}");
    }
}

fn next(state: &mut u64, bound: usize) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state >> 8) as usize % bound
}

struct Rig {
    io: Io,
    region: Region,
    path: std::path::PathBuf,
    fds: Vec<RawFd>,
    ids: Vec<OpId>,
    held: Vec<BufId>,
    rng: u64,
}

impl Rig {
    fn refill_fds(&mut self) {
        while self.fds.len() < 8 {
            let (left, right) = crate::queue::fds::socketpair(SocketType::STREAM);
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(&self.path)
                .expect("open");
            for fd in [left, right, file.into()] {
                self.fds.push(self.io.own(fd));
            }
        }
    }

    fn harvest(&mut self) {
        while let Some(done) = self.io.next_completion() {
            if done.kind == Kind::Open && done.result.is_ok() {
                self.fds.push(done.fd);
            }
            if done.is_final() {
                self.ids.retain(|id| *id != done.op);
            }
            self.held.extend(done.buf.map(BufId::from));
        }
    }

    /// A new op, `None` where the step was something else or the op was refused.
    fn step(&mut self) -> Option<OpId> {
        let rng = &mut self.rng;
        let fd = self.fds[next(rng, self.fds.len())];
        let other = self.fds[next(rng, self.fds.len())];
        let at = next(rng, 8) * 4096;
        let coin = next(rng, 2) == 0;
        let io = &mut self.io;
        match next(rng, 17) {
            0 => io.recv(fd, true).ok(),
            1 => io.recv(fd, false).ok(),
            2 => io.read_mem(fd, 0, self.region, at, 4096).ok(),
            3 => io.write_mem(fd, 0, self.region, at, 4096).ok(),
            4 => io
                .send_shared(fd, Arc::new(vec![3u8; 300_000]), 0, 300_000)
                .ok(),
            5 => {
                let open = io.open(self.path.as_os_str().as_encoded_bytes()).ok()?;
                if coin {
                    self.ids.extend(io.stat_opened(open).ok());
                }
                Some(open)
            }
            6 => io.timeout(Duration::from_micros(300)).ok(),
            7 => io.alloc().ok().and_then(|buf| io.send(fd, buf, 4096).ok()),
            8 => io.ready(fd, coin).ok(),
            9 => io.splice(fd, POSITION, other, 100).ok(),
            10 => io.recv_from(fd, true).ok(),
            11 => io.read_at(fd, 0).ok(),
            12 if !self.ids.is_empty() => {
                let id = self.ids.swap_remove(next(rng, self.ids.len()));
                io.cancel(id);
                None
            }
            13 if !self.ids.is_empty() => {
                io.stop(self.ids[next(rng, self.ids.len())]);
                None
            }
            14 if coin => {
                let gone = self.fds.swap_remove(next(rng, self.fds.len()));
                io.close(gone);
                None
            }
            _ => {
                io.tick(Some(Duration::from_micros(200))).expect("tick");
                self.harvest();
                let keep = next(&mut self.rng, 6);
                while self.held.len() > keep {
                    let buf = self.held.pop().expect("held");
                    assert!(self.io.release(buf));
                }
                None
            }
        }
    }
}

const BUFS: usize = 16;

fn check_random_ops_keep_the_side_indices(back: Backend, seed: u64, chains: bool) {
    let label = format!("{back:?} seed {seed} chains {chains}");
    let name = format!("stein-indices-{}-{back:?}-{seed}", std::process::id());
    let path = std::env::temp_dir().join(name + if chains { "-chains" } else { "" });
    std::fs::write(&path, vec![7u8; 65536]).expect("file");
    driver!(io, back, ops = 24, bufs = BUFS, size = 4096);
    let region = io
        .add_region(vec![0u8; 65536].into_boxed_slice())
        .expect("region");
    let mut rig = Rig {
        io,
        region,
        path,
        fds: Vec::new(),
        ids: Vec::new(),
        held: Vec::new(),
        rng: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
    };
    for _ in 0..600 {
        rig.refill_fds();
        if chains && next(&mut rig.rng, 4) == 0 {
            rig.io.chain();
        }
        let made = rig.step();
        rig.ids.extend(made);
        check_side_indices(&rig.io, &label);
    }

    // Everything comes back once the descriptors are gone.
    let start = Instant::now();
    loop {
        for fd in core::mem::take(&mut rig.fds) {
            rig.io.close(fd);
        }
        for id in core::mem::take(&mut rig.ids) {
            rig.io.cancel(id);
        }
        for buf in core::mem::take(&mut rig.held) {
            assert!(rig.io.release(buf));
        }
        check_side_indices(&rig.io, &label);
        let io = &rig.io;
        let left = (io.in_flight(), io.ops.quarantined(), io.parked.len());
        if left == (0, 0, 0) && io.available() == BUFS && rig.fds.is_empty() {
            break;
        }
        assert!(
            start.elapsed() < LIMIT,
            "{label} left {left:?}, {} of {BUFS} buffers back",
            io.available()
        );
        rig.io.tick(Some(Duration::from_millis(5))).expect("tick");
        rig.harvest();
    }
    assert!(rig.io.span_slots.is_empty(), "{label}");
    let _ = std::fs::remove_file(&rig.path);
}

#[test]
fn random_ops_keep_the_side_indices() {
    for back in backends() {
        for seed in 1..=10 {
            check_random_ops_keep_the_side_indices(back, seed, false);
        }
    }
}

#[test]
fn random_chained_ops_keep_the_side_indices() {
    for back in backends() {
        for seed in 1..=10 {
            check_random_ops_keep_the_side_indices(back, seed, true);
        }
    }
}

/// Ops counted on a descriptor before its table entry exists are counted once it does.
#[test]
fn growing_the_descriptor_table_counts_what_is_in_flight() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 4, size = 64);
        let (left, _right) = crate::queue::fds::socketpair(SocketType::STREAM);
        let far = io.fd_counts.len() as RawFd;
        let Ok(high) = rustix::io::fcntl_dupfd_cloexec(&left, far) else {
            // The process may not hold a number that high.
            continue;
        };
        let fd = high.as_raw_fd();
        io.chain();
        let head = io.ready(fd, false).expect("head");
        let member = io.ready(fd, false).expect("member");
        assert_eq!(io.own(high), fd);
        let counts = io.fd_counts[fd as usize];
        // Only the ring chains, and only what follows the head waits to look its fd up.
        let chained = u32::from(back == Backend::Uring);
        assert_eq!((counts.live, counts.chained), (2, chained), "{back:?}");
        check_side_indices(&io, "grown");
        assert!(io.cancel(head));
        assert_eq!(io.only_op_on(fd), Some(member), "{back:?}");
    }
}

/// A close finds the one op on its descriptor by slot, whichever of several was left, and
/// ends it alone.
#[test]
fn a_close_ends_the_op_left_on_its_descriptor_and_no_other() {
    for back in backends() {
        for left in 0..3 {
            driver!(io, back, ops = 16, bufs = 4, size = 64);
            let (near, _near_peer) = crate::queue::fds::socketpair(SocketType::STREAM);
            let (other, _other_peer) = crate::queue::fds::socketpair(SocketType::STREAM);
            let (near, other) = (io.own(near), io.own(other));
            let mut on_near = Vec::new();
            let mut on_other = Vec::new();
            for _ in 0..3 {
                on_other.push(io.ready(other, false).expect("other"));
                on_near.push(io.ready(near, false).expect("near"));
            }
            assert_eq!(io.only_op_on(near), None, "{back:?} three are live");
            for (at, id) in on_near.iter().enumerate() {
                assert!(at == left || io.cancel(*id));
            }
            assert_eq!(io.only_op_on(near), Some(on_near[left]), "{back:?} {left}");
            check_side_indices(&io, "one left");
            assert!(io.close(near));
            assert!(
                !io.cancel(on_near[left]),
                "{back:?} {left} outlived the close"
            );
            assert_eq!(io.in_flight(), 3, "{back:?} {left}");
            assert!(on_other.iter().all(|id| io.cancel(*id)), "{back:?} {left}");
            check_side_indices(&io, "closed");
        }
    }
}

/// Four receives with bytes always waiting share one buffer. Each gets its turn.
#[test]
fn receives_waiting_for_a_buffer_are_served_in_turn() {
    for back in backends() {
        driver!(io, back, ops = 16, bufs = 1, size = 64);
        let mut peers = Vec::new();
        let mut names = Vec::new();
        for _ in 0..4 {
            let (left, right) = crate::queue::fds::socketpair(SocketType::DGRAM);
            for _ in 0..60 {
                let _ = rustix::net::send(&right, b"x", rustix::net::SendFlags::DONTWAIT);
            }
            let fd = io.own(left);
            io.recv(fd, true).expect("recv");
            names.push(fd);
            peers.push(right);
        }
        let mut got = [0usize; 4];
        for _ in 0..40 {
            let done = pump(&mut io).expect("a delivery");
            let at = names.iter().position(|fd| *fd == done.fd).expect("fd");
            assert_eq!(done.result, Ok(1), "{back:?}");
            got[at] += 1;
            io.release(done.buf.expect("buffer"));
        }
        // Off by one round at most, one may take the first buffer before it waits.
        let (least, most) = (got.iter().min(), got.iter().max());
        assert!(least >= Some(&9) && most <= Some(&12), "{back:?} {got:?}");
        drop(peers);
    }
}
