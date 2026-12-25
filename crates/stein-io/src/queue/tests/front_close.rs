//! The kernel cancels a whole chain when it refuses a member as it reads the entries, a path
//! that is empty or too long say. A close at its front must run all the same.

use super::*;
use std::os::unix::net::UnixStream;

both!(a_close_in_front_of_a_refused_member_runs);

fn a_close_in_front_of_a_refused_member_runs(want: Want) {
    let mut long = vec![b'a'; 5000];
    long.push(0);
    for mut path in [vec![0u8], long] {
        let mut q = queue(want);
        let (near, far) = UnixStream::pair().expect("pair");
        far.set_nonblocking(true).expect("non blocking");
        q.link();
        q.close(near.into(), 1).expect("close");
        let open = Op::Open {
            dir: CWD,
            path: mem(&mut path),
            flags: OFlags::RDONLY,
            mode: Mode::empty(),
        };
        q.push(open, 2).expect("open");
        let mut seen = Vec::new();
        assert_eq!(wait(&mut q, 1, &mut seen).result(), Ok(0), "{want:?}");
        assert!(wait(&mut q, 2, &mut seen).result().is_err(), "{want:?}");
        let end = (&far).read(&mut [0u8; 8]);
        assert_eq!(end.expect("the end"), 0, "{want:?} still open");
    }
}
