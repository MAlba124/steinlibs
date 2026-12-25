//! A splice to a full target that drains right after the call found it full. Its source is
//! full too, so nothing is empty and no `EAGAIN` is due.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn a_splice_from_a_full_pipe_is_not_told_it_is_empty() {
    let mut q = queue(Want::READINESS);
    // The queue's ends block, which it takes off and puts back around the call, so there is
    // more time to drain in.
    let (source, feed) = crate::queue::fds::pipe(false).expect("pipe");
    let (drain, target) = crate::queue::fds::pipe(false).expect("pipe");
    for end in [&feed, &drain] {
        rustix::fs::fcntl_setfl(end, OFlags::NONBLOCK).expect("non blocking");
    }
    let page = [1u8; 4096];
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut sink = vec![0u8; 65536];
            while !stop.load(Ordering::Relaxed) {
                let _ = rustix::io::read(&drain, &mut sink[..]);
            }
        });
        let (mut wrong, mut rounds) = (0, 0);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            while rustix::io::write(&feed, &page).is_ok() {}
            let splice = Op::Splice {
                from: Fd::Raw(source.as_raw_fd()),
                at: POSITION,
                to: Fd::Raw(target.as_raw_fd()),
                len: 4096,
            };
            q.push(splice, 1).expect("splice");
            rounds += 1;
            wrong += u32::from(wait(&mut q, 1, &mut Vec::new()).result() == Err(Errno::AGAIN));
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(wrong, 0, "of {rounds} splices");
    });
}
