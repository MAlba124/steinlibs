//! A multishot poll must not lose an edge that comes while its last delivery waits.

use super::*;
use std::os::unix::net::UnixStream;

fn check_a_poll_reports_an_edge_behind_a_queued_delivery(want: Want) {
    let mut ring = queue(want);
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("nonblocking");
    let poll = Op::Poll {
        fd: Fd::Raw(near.as_raw_fd()),
        events: (libc::POLLIN | libc::POLLOUT) as u32,
        multi: true,
    };
    ring.push(poll, 1).expect("poll");
    // Writable is delivered and waits, then bytes land before anyone takes it.
    ring.submit().expect("submit");
    far.write_all(b"hello").expect("write");
    ring.tick(Some(Duration::from_millis(10))).expect("tick");
    let mut seen = 0;
    let start = Instant::now();
    while seen & i32::from(libc::POLLIN) == 0 {
        assert!(
            start.elapsed() < LIMIT,
            "{want:?} never readable, {seen:#x}"
        );
        while let Some(done) = ring.pop() {
            assert!(done.more(), "{want:?} the poll ended");
            seen |= done.res;
        }
        ring.tick(Some(Duration::from_millis(5))).expect("tick");
    }
    assert_ne!(seen & i32::from(libc::POLLOUT), 0, "{want:?}");
}

#[test]
fn a_poll_reports_an_edge_behind_a_queued_delivery() {
    for want in WANTS {
        check_a_poll_reports_an_edge_behind_a_queued_delivery(*want);
    }
}

/// Urgent data on a socket that is not writable, which would wake the poll by chance. Only
/// for `epoll`, as the ring's own wait leaves urgent data out, see `io_poll_wake`.
#[test]
#[cfg(target_os = "linux")]
fn a_poll_for_urgent_data_ends() {
    let mut q = queue(Want::Epoll);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let to = listener.local_addr().expect("address");
    let near = std::net::TcpStream::connect(to).expect("connect");
    let (far, _) = listener.accept().expect("accept");
    near.set_nonblocking(true).expect("non blocking");
    let junk = vec![0u8; 1 << 20];
    let mut full = Instant::now();
    while full.elapsed() < Duration::from_millis(20) {
        if (&near).write(&junk).is_ok() {
            full = Instant::now();
        }
    }
    let fd = Fd::Raw(near.as_raw_fd());
    let events = libc::POLLPRI as u32;
    let multi = false;
    q.push(Op::Poll { fd, events, multi }, 1).expect("poll");
    q.tick(Some(Duration::from_millis(5))).expect("tick");
    assert!(q.pop().is_none(), "nothing urgent yet");
    rustix::net::send(&far, b"!", rustix::net::SendFlags::OOB).expect("send");
    let done = wait(&mut q, 1, &mut Vec::new());
    assert_eq!(done.result(), Ok(events));
}

/// A clone keeps the file that had the number before open and in the epoll set. Its urgent
/// data is no news of the file that has the number now.
#[test]
#[cfg(target_os = "linux")]
fn a_poll_is_not_told_of_the_last_file_of_its_number() {
    for want in WANTS {
        let mut q = queue(*want);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let to = listener.local_addr().expect("address");
        let near = std::net::TcpStream::connect(to).expect("connect");
        let (far, _) = listener.accept().expect("accept");
        let fd = Fd::Raw(near.as_raw_fd());
        let events = libc::POLLPRI as u32;
        let multi = false;
        let first = q.push(Op::Poll { fd, events, multi }, 1).expect("poll");
        q.tick(Some(Duration::ZERO)).expect("tick");
        assert!(q.cancel(first));
        wait(&mut q, 1, &mut Vec::new());
        let _clone = near.try_clone().expect("clone");
        let quiet = rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC);
        let quiet = quiet.expect("eventfd");
        // Takes the number over, as an open right after a close does.
        // SAFETY: both are open, and `near` names the eventfd from here.
        assert!(unsafe { libc::dup2(quiet.as_raw_fd(), near.as_raw_fd()) } >= 0);
        q.forget(near.as_raw_fd());
        q.push(Op::Poll { fd, events, multi }, 2).expect("poll");
        q.tick(Some(Duration::ZERO)).expect("tick");
        rustix::net::send(&far, b"!", rustix::net::SendFlags::OOB).expect("send");
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(50) {
            q.tick(Some(Duration::from_millis(5))).expect("tick");
            let told = q.pop().map(|cqe| cqe.result());
            assert!(told.is_none(), "{want:?} nothing urgent there and {told:?}");
        }
    }
}
