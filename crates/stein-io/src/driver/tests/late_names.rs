//! A ring worker looks some descriptors up itself, a path's directory and both ends of a
//! splice, long after the submit. Closing the number before would let the op meet whatever
//! took it, so the close waits for the op.

use super::*;
use rustix::fs::{Mode, OFlags};

fn rings() -> Vec<Io> {
    let single = Io::single_issuer(Storage::new(16, 16), 1024).ok();
    let shared = Io::with_backend(Storage::new(16, 16), 1024, Backend::Uring).ok();
    let made = [single, shared].into_iter().flatten();
    made.filter(|io| io.backend() == Backend::Uring).collect()
}

/// Closes `fds` right behind the submit of an op that names them. Their files must stay open
/// until the op ended, and close then.
fn check(io: &mut Io, what: &str, fds: &[RawFd]) {
    io.flush().expect("flush");
    let files: Vec<_> = fds
        .iter()
        .map(|fd| {
            let file = rustix::fs::fstat(io.fd(*fd).expect("owned")).expect("stat");
            (*fd, (file.st_dev, file.st_ino))
        })
        .collect();
    for fd in fds {
        assert!(io.close(*fd));
    }
    // A close in the batch would run here.
    io.flush().expect("flush");
    for (fd, file) in files {
        // SAFETY: only asked what it names, if anything.
        let number = unsafe { BorrowedFd::borrow_raw(fd) };
        let now = rustix::fs::fstat(number).map(|now| (now.st_dev, now.st_ino));
        assert_eq!(now, Ok(file), "{what} may still look {fd} up");
    }
    let start = Instant::now();
    while !io.parked.is_empty() || io.q.in_flight() > 0 {
        assert!(start.elapsed() < LIMIT, "{what} holds its close for good");
        io.tick(Some(Duration::from_millis(5))).expect("tick");
    }
}

#[test]
fn a_close_waits_for_an_op_that_looks_its_number_up_late() {
    for mut io in rings() {
        let root = std::env::temp_dir().join(format!("stein-io-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::write(root.join("f"), b"x").expect("file");
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let dir = |io: &mut Io| io.own(rustix::fs::open(&root, flags, Mode::empty()).expect("dir"));

        let one = dir(&mut io);
        io.stat_fd(one).expect("stat");
        check(&mut io, "a stat", &[one]);
        let one = dir(&mut io);
        io.mkdir(one, b"made", Mode::RWXU).expect("mkdir");
        check(&mut io, "a mkdir", &[one]);
        let one = dir(&mut io);
        let made = io.open_with(one, b"f", OFlags::RDONLY, Mode::empty());
        made.expect("open");
        check(&mut io, "an open", &[one]);
        let (one, two) = (dir(&mut io), dir(&mut io));
        io.rename(one, b"f", two, b"g").expect("rename");
        check(&mut io, "a rename", &[one, two]);
        let one = dir(&mut io);
        io.unlink(one, b"g", false).expect("unlink");
        check(&mut io, "an unlink", &[one]);

        let (from, from_far) = io.pipe().expect("pipe");
        let (_to_far, to) = io.pipe().expect("pipe");
        rustix::io::write(io.fd(from_far).expect("end"), b"x").expect("write");
        io.splice(from, POSITION, to, 1).expect("splice");
        check(&mut io, "a splice", &[from, to]);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// A mailbox keeps the ring alive past a drop that did not drain, so a chain in it may go on
/// and look its numbers up.
#[test]
fn a_drop_that_did_not_drain_leaves_the_files_of_a_chain_open() {
    for mut io in rings() {
        let _ring = io.mailbox().expect("mailbox");
        let (gate, _gate_far) = io.pipe().expect("pipe");
        let (named, _named_far) = io.pipe().expect("pipe");
        let stat = |fd: RawFd| {
            // SAFETY: only asked what it names, if anything.
            let number = unsafe { BorrowedFd::borrow_raw(fd) };
            rustix::fs::fstat(number).map(|file| (file.st_dev, file.st_ino))
        };
        let file = stat(named);
        io.chain();
        io.ready(gate, false).expect("head");
        io.read_stream(named).expect("member");
        io.flush().expect("flush");
        io.drain = Duration::ZERO;
        drop(io);
        assert_eq!(stat(named), file, "closed under a member of a chain");
    }
}
