//! The provided ring keeps few buffers with the kernel, so little traffic touches little
//! memory, and more once the kernel finds it dry.

use std::os::unix::net::UnixStream;

use super::*;

const SIZE: usize = 64;
/// Half of 256 buffers go to the ring.
const RING: usize = 128;

fn receiving(io: &mut Io) -> UnixStream {
    let (near, far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let fd = io.own(near.into());
    io.recv(fd, true).expect("recv");
    far
}

/// Counts and idle buffers agree, and the ring is as full as it promises.
fn sound(io: &Io) {
    #[cfg(sim)]
    assert_eq!(io.unsound(), None);
    let held = RING - usize::from(io.ring_free) - usize::from(io.bufs.idle());
    let free = io.available();
    assert_eq!(free, io.bufs.count() - held);
}

#[test]
fn a_message_at_a_time_cycles_through_few_buffers() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 2 * RING, size = SIZE);
        assert_eq!(io.provided_buffers(), RING);
        let mut far = receiving(&mut io);
        let mut used = std::collections::BTreeSet::new();
        for round in 0..1000 {
            far.write_all(b"x").expect("write");
            let got = pump(&mut io).expect("bytes").buf.expect("buffer");
            used.insert(got.id.index());
            assert!(io.release(got));
            sound(&io);
            assert!(used.len() <= usize::from(RING_START), "{back:?} {round}");
        }
        assert_eq!(io.ring_goal, RING_START, "{back:?} grew for nothing");
        assert_eq!(io.available(), 2 * RING);
    }
}

/// A buffer the caller keeps is made up for from the idle ones, never from the kernel's.
#[test]
fn buffers_the_caller_keeps_do_not_starve_the_ring() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 2 * RING, size = SIZE);
        let mut far = receiving(&mut io);
        let mut kept = Vec::new();
        for _ in 0..RING {
            far.write_all(b"x").expect("write");
            kept.push(pump(&mut io).expect("bytes").buf.expect("buffer"));
            sound(&io);
        }
        assert_eq!((io.ring_free, io.bufs.idle()), (0, 0), "{back:?}");
        assert_eq!(io.ring_goal, RING_START, "{back:?} grew with buffers left");
        for buf in kept {
            assert!(io.release(buf));
            sound(&io);
        }
        assert_eq!(io.available(), 2 * RING);
        far.write_all(b"again").expect("write");
        let got = pump(&mut io).expect("bytes").buf.expect("buffer");
        assert_eq!(io.filled(&got), b"again", "{back:?}");
    }
}

#[test]
fn a_burst_past_the_goal_grows_it_and_arrives_whole() {
    for back in backends() {
        driver!(io, back, ops = 8, bufs = 2 * RING, size = SIZE);
        let mut far = receiving(&mut io);
        let sent: Vec<u8> = (0..RING * SIZE).map(|at| (at / 7) as u8).collect();
        far.write_all(&sent).expect("write");
        let (mut got, mut kept) = (Vec::new(), Vec::new());
        while got.len() < sent.len() {
            let done = pump(&mut io).expect("bytes");
            assert!(done.result.expect("no error") > 0);
            let buf = done.buf.expect("buffer");
            got.extend_from_slice(io.filled(&buf));
            kept.push(buf);
            sound(&io);
        }
        assert!(got == sent, "{back:?} bytes lost or out of order");
        assert!(io.ring_goal > RING_START, "{back:?} never grew");
        assert!(usize::from(io.ring_goal) <= RING);
        for buf in kept {
            assert!(io.release(buf));
        }
        sound(&io);
        assert_eq!(io.available(), 2 * RING, "{back:?} lost a buffer");
    }
}

/// Every receive the dry ring ended reports it, and the goal doubles once for all of them.
#[test]
fn receives_that_run_dry_together_grow_the_ring_once() {
    const SOCKETS: usize = 40;
    for back in backends() {
        driver!(io, back, ops = 64, bufs = 2 * RING, size = SIZE);
        let mut peers: Vec<UnixStream> = (0..SOCKETS).map(|_| receiving(&mut io)).collect();
        io.flush().expect("flush");
        for far in &mut peers {
            far.write_all(b"x").expect("write");
        }
        let start = Instant::now();
        while !io.ring_dry && start.elapsed() < LIMIT {
            io.tick(Some(Duration::from_millis(20))).expect("tick");
        }
        assert!(io.ring_dry, "{back:?} never dry");
        io.flush().expect("flush");
        assert_eq!(io.ring_goal, 2 * RING_START, "{back:?}");
        let kept: Vec<Buf> = (0..SOCKETS)
            .map(|_| pump(&mut io).expect("bytes").buf.expect("buffer"))
            .collect();
        for buf in kept {
            assert!(io.release(buf));
        }
        sound(&io);
        assert_eq!(io.available(), 2 * RING);
    }
}

/// Whoever waits on the descriptor alone gets all of a burst past the goal. On a readiness
/// backend the flush itself runs the ring dry, and no edge follows for what is left.
#[test]
fn a_burst_past_the_goal_never_sleeps_on_the_descriptor() {
    use rustix::event::{PollFd, PollFlags, poll};
    const MESSAGES: usize = 100;
    for back in backends() {
        for keep in [false, true] {
            driver!(io, back, ops = 8, bufs = 2 * RING, size = SIZE);
            let mut far = receiving(&mut io);
            io.flush().expect("flush");
            far.write_all(&[7; MESSAGES * SIZE]).expect("write");
            let (mut got, mut kept) = (0, Vec::new());
            loop {
                io.flush().expect("flush");
                while let Some(done) = io.next_completion() {
                    got += done.result.expect("no error") as usize;
                    kept.extend(done.buf);
                    if !keep {
                        assert!(io.release(kept.pop().expect("buffer")));
                    }
                }
                if got == MESSAGES * SIZE {
                    break;
                }
                let fd = io.as_fd();
                let mut fds = [PollFd::new(&fd, PollFlags::IN)];
                let woken = poll(&mut fds, Some(&span(Duration::from_secs(2))));
                assert_eq!(woken, Ok(1), "{back:?} slept with {got} bytes, keep {keep}");
                io.tick(Some(Duration::ZERO)).expect("tick");
            }
            sound(&io);
        }
    }
}
