//! A nowait read fails where the ring's does. It never falls back to one that blocks.

use super::*;

fn nowait_read(ring: &mut Queue, fd: RawFd, at: u64) -> i32 {
    let mut room = [0u8; 64];
    // SAFETY: `room` lives until the completion below.
    let mem = unsafe { Mem::raw(room.as_mut_ptr(), room.len()) };
    let fd = Fd::Raw(fd);
    ring.push_nowait(Op::Read { fd, mem, at }, 1).expect("push");
    wait(ring, 1, &mut Vec::new()).res
}

#[test]
fn a_file_without_nowait_reads_refuses_them() {
    let file = std::fs::File::open("/proc/self/status").expect("proc");
    for want in WANTS {
        let mut ring = queue(*want);
        for at in [0, 5, POSITION] {
            let got = nowait_read(&mut ring, file.as_raw_fd(), at);
            assert_eq!(got, -libc::EOPNOTSUPP, "{want:?} at {at}");
        }
    }
}

/// An empty pipe, alone and behind a read that already waits on it.
#[test]
fn a_nowait_read_never_waits_on_a_pipe() {
    for want in WANTS {
        let mut ring = queue(*want);
        let (reader, writer) = crate::queue::fds::pipe(true).expect("pipe");
        assert_eq!(
            nowait_read(&mut ring, reader.as_raw_fd(), POSITION),
            -libc::EAGAIN,
            "{want:?} alone"
        );
        let mut room = [0u8; 8];
        let older = Op::Read {
            fd: Fd::Raw(reader.as_raw_fd()),
            // SAFETY: `room` lives until the older read completes below.
            mem: unsafe { Mem::raw(room.as_mut_ptr(), room.len()) },
            at: POSITION,
        };
        ring.push(older, 2).expect("older");
        ring.submit().expect("submit");
        assert_eq!(
            nowait_read(&mut ring, reader.as_raw_fd(), POSITION),
            -libc::EAGAIN,
            "{want:?} behind another"
        );
        rustix::io::write(&writer, b"late").expect("write");
        assert_eq!(wait(&mut ring, 2, &mut Vec::new()).res, 4, "{want:?}");
    }
}
