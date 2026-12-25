//! Bytes a half done operation moved are gone from the stream, so however it ends its
//! completion counts them.

use super::*;
use std::os::unix::net::UnixStream;

both!(a_forget_tells_what_a_receive_had);

fn a_forget_tells_what_a_receive_had(want: Want) {
    let mut q = queue(want);
    let (near, mut far) = UnixStream::pair().expect("pair");
    near.set_nonblocking(true).expect("non blocking");
    let mut room = [0u8; 8];
    let mem = mem(&mut room);
    let fd = Fd::Raw(near.as_raw_fd());
    q.push(Op::RecvAll { fd, mem }, 1).expect("recv");
    far.write_all(b"abc").expect("write");
    q.tick(Some(Duration::from_millis(5))).expect("tick");
    // Only readiness ends its operations here, the ring's goes on until the peer closes.
    q.forget(near.as_raw_fd());
    drop(far);
    let done = wait(&mut q, 1, &mut Vec::new());
    assert_eq!(done.result(), Ok(3), "{want:?}");
}
