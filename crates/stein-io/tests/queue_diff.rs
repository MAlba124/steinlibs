//! Raw `Queue` differential and adversarial tests across `Uring` and `Epoll`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
use rustix::pipe::{PipeFlags, pipe_with};
use stein_io::msg::{self, CONTROL_ROOM, Control, HEAD, HEAD_NAMED, OUT_LEN};
use stein_io::queue::{
    Backend, Cqe, Fd, Group, Mem, Op, Owned, POSITION, Queue, REGIONS, Region, STATX_BASIC_STATS,
    STATX_LEN, STATX_MNT_ID, Setup, SockOpt, Statx, Want, ring_pages, statx_of,
};
use stein_io::{CWD, Errno, IoError, Mode, OFlags, ResolveFlags};

const LIMIT: Duration = Duration::from_secs(5);
const WANTS: [Want; 2] = [Want::Uring, Want::Epoll];
const UDP_SEGMENT: i32 = 103;
const UDP_GRO: i32 = 104;

static UNIQUE_ID: AtomicU64 = AtomicU64::new(1);

fn temp_path(label: &str) -> PathBuf {
    let seq = UNIQUE_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("stein-qdiff-{label}-{}-{seq}", std::process::id()))
}

fn c_path(path: &Path) -> Vec<u8> {
    let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn raw_mem(slice: &mut [u8]) -> Mem {
    // SAFETY: caller keeps slice alive until every operation using it completes.
    unsafe { Mem::raw(slice.as_mut_ptr(), slice.len()) }
}

/// An option whose value holds no address.
fn option(level: u32, name: u32, value: Mem) -> SockOpt {
    // SAFETY: the tests set plain integers.
    unsafe { SockOpt::new(level, name, value) }
}

fn make_queue(want: Want, ops: usize, pages: usize, fixed_buffers: u16) -> Option<Queue> {
    let mut setup = Setup::new(want);
    setup.fixed_buffers = fixed_buffers;
    let store = Owned::with_rings(ops, 256, pages);
    match Queue::new(store, setup) {
        Ok(queue) => {
            let expected = match want {
                Want::Uring => Backend::Uring,
                _ => Backend::Epoll,
            };
            assert_eq!(queue.backend(), expected);
            Some(queue)
        }
        Err(_) if want == Want::Uring => None,
        Err(refused) => panic!("failed to start {want:?}: {}", refused.error),
    }
}

fn wait_for(queue: &mut Queue, target_user: u64, stash: &mut Vec<Cqe>) -> Cqe {
    let started = Instant::now();
    loop {
        if let Some(pos) = stash.iter().position(|cqe| cqe.user == target_user) {
            return stash.remove(pos);
        }
        while let Some(cqe) = queue.pop() {
            stash.push(cqe);
        }
        if stash.iter().any(|cqe| cqe.user == target_user) {
            continue;
        }
        assert!(started.elapsed() < LIMIT, "op {target_user} timed out");
        queue.tick(Some(Duration::from_millis(10))).unwrap();
    }
}

fn run_one(queue: &mut Queue, op: Op, user: u64) -> Cqe {
    queue.push(op, user).unwrap();
    wait_for(queue, user, &mut Vec::new())
}

fn run_close(queue: &mut Queue, raw_fd: RawFd, user: u64) -> Cqe {
    // SAFETY: caller transfers sole ownership of raw_fd.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    queue.close(owned, user).unwrap();
    wait_for(queue, user, &mut Vec::new())
}

fn make_pipe(nonblock: bool) -> (OwnedFd, OwnedFd) {
    let flags = if nonblock {
        PipeFlags::CLOEXEC | PipeFlags::NONBLOCK
    } else {
        PipeFlags::CLOEXEC
    };
    pipe_with(flags).unwrap()
}

fn make_unix_pair(kind: SocketType, nonblock: bool) -> (OwnedFd, OwnedFd) {
    let flags = if nonblock {
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK
    } else {
        SocketFlags::CLOEXEC
    };
    socketpair(AddressFamily::UNIX, kind, flags, None).unwrap()
}

fn fill_socket_send_buf(sender: &OwnedFd) {
    let _ = rustix::net::sockopt::set_socket_send_buffer_size(sender, 4096);
    let junk = [0xAAu8; 4096];
    while rustix::io::write(sender, &junk).is_ok() {}
}

fn fill_pipe_then_block(pipe_tx: &OwnedFd) -> usize {
    rustix::fs::fcntl_setfl(pipe_tx, OFlags::NONBLOCK).unwrap();
    let fill_chunk = [0x55u8; 4096];
    let mut filled = 0usize;
    while let Ok(written) = rustix::io::write(pipe_tx, &fill_chunk) {
        filled += written;
    }
    rustix::fs::fcntl_setfl(pipe_tx, OFlags::empty()).unwrap();
    filled
}

fn read_u32_ne(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn setup_provided_ring(queue: &mut Queue, entries: u16, buf_len: usize) -> (Group, Vec<Vec<u8>>) {
    let group = queue.add_ring(entries).unwrap();
    let mut buffers = vec![vec![0u8; buf_len]; usize::from(entries)];
    for (idx, buf) in buffers.iter_mut().enumerate() {
        queue.provide(group, idx as u16, raw_mem(buf)).unwrap();
    }
    (group, buffers)
}

// ---------------------------------------------------------------------------
// 1. Memory registration, fixed buffers, StaleMem, RegionBusy, path_clear
// ---------------------------------------------------------------------------

#[test]
fn region_registration_bounds_and_fixed_rw_parity() {
    let file_path = temp_path("reg-rw");
    let mut results = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 32, 0, 2) else {
            continue;
        };
        let mut slabs: Vec<Vec<u8>> = (0..=REGIONS).map(|_| vec![0u8; 4096]).collect();
        let mut regions = Vec::new();
        for (idx, slab) in slabs.iter_mut().take(REGIONS).enumerate() {
            // SAFETY: slabs stay alive past queue drop below.
            let reg = unsafe { queue.register(slab.as_mut_ptr(), slab.len(), true) }.unwrap();
            let expect_fixed = want == Want::Uring && idx < 2;
            assert_eq!(queue.is_fixed(reg), expect_fixed, "{want:?} slot {idx}");
            regions.push(reg);
        }
        // 17th region must fail with RegionsFull.
        let extra = unsafe { queue.register(slabs[REGIONS].as_mut_ptr(), 4096, false) };
        assert!(matches!(extra, Err(IoError::RegionsFull)), "{want:?}");

        // Bounds checks on mem().
        let first_reg = regions[0];
        assert!(matches!(
            queue.mem(first_reg, 4090, 7),
            Err(IoError::OutOfRegion {
                at: 4090,
                len: 7,
                size: 4096
            })
        ));
        assert!(matches!(
            queue.mem(first_reg, usize::MAX, 1),
            Err(IoError::OutOfRegion { .. })
        ));
        assert!(matches!(
            queue.mem(Region(99), 0, 1),
            Err(IoError::OutOfRegion { size: 0, .. })
        ));

        // Write and read back using fixed registered Mem and Mem::part.
        let payload = b"fixed-buffer-differential-payload";
        slabs[0][128..128 + payload.len()].copy_from_slice(payload);
        let write_mem = queue.mem(first_reg, 128, payload.len()).unwrap();
        let read_mem = queue
            .mem(first_reg, 512, 64)
            .unwrap()
            .part(0, payload.len());
        assert_eq!(write_mem.fixed().is_some(), want == Want::Uring);
        assert_eq!(read_mem.fixed(), write_mem.fixed());

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&file_path)
            .unwrap();
        let file_fd = Fd::Raw(file.as_raw_fd());
        let wrote = run_one(
            &mut queue,
            Op::Write {
                fd: file_fd,
                mem: write_mem,
                at: 16,
            },
            1,
        )
        .result()
        .unwrap();
        let got = run_one(
            &mut queue,
            Op::Read {
                fd: file_fd,
                mem: read_mem,
                at: 16,
            },
            2,
        )
        .result()
        .unwrap();
        assert_eq!(wrote as usize, payload.len());
        assert_eq!(got as usize, payload.len());

        // Unregister frees both the region slot and the fixed slot on Uring.
        queue.unregister(first_reg).unwrap();
        // Second unregister is a no-op.
        queue.unregister(first_reg).unwrap();
        // StaleMem rejected even after re-registering a new region into the freed slot.
        let re_reg = unsafe { queue.register(slabs[REGIONS].as_mut_ptr(), 4096, true) }.unwrap();
        assert_eq!(re_reg, first_reg);
        assert_eq!(queue.is_fixed(re_reg), want == Want::Uring);
        let stale_push = queue.push(
            Op::Read {
                fd: file_fd,
                mem: read_mem,
                at: 0,
            },
            3,
        );
        assert!(matches!(stale_push, Err(IoError::StaleMem)), "{want:?}");
        assert_eq!(queue.in_flight(), 0);

        drop(queue);
        results.push(slabs[0][512..512 + payload.len()].to_vec());
    }
    let _ = std::fs::remove_file(&file_path);
    assert!(!results.is_empty());
    for slice in &results {
        assert_eq!(slice.as_slice(), b"fixed-buffer-differential-payload");
    }
}

fn check_region_busy_provided_group(want: Want, queue: &mut Queue, reg: Region) {
    let mut stat_out = [0u8; STATX_LEN];
    let (idle_a, _idle_b) = make_unix_pair(SocketType::STREAM, true);
    let group = queue.add_ring(4).unwrap();
    let prov_mem = queue.mem(reg, 256, 128).unwrap();
    queue.provide(group, 0, prov_mem).unwrap();
    assert!(
        matches!(
            queue.unregister(reg),
            Err(IoError::RegionBusy { at: 256, len: 128 })
        ),
        "{want:?}: provided buffer must keep region busy"
    );
    let overlap_prov = queue.mem(reg, 250, 10).unwrap();
    let blocked_prov = queue.push(
        Op::Statx {
            dir: CWD,
            path: overlap_prov,
            out: raw_mem(&mut stat_out),
            follow: true,
        },
        6,
    );
    assert!(
        matches!(blocked_prov, Err(IoError::RegionBusy { at: 250, len: 10 })),
        "{want:?}: path overlapping provided buffer must be refused"
    );

    let multi_key = queue
        .push(
            Op::RecvMulti {
                fd: Fd::Raw(idle_a.as_raw_fd()),
                group,
            },
            7,
        )
        .unwrap();
    queue.submit().unwrap();
    queue.remove_group(group).unwrap();
    assert!(
        matches!(queue.unregister(reg), Err(IoError::RegionBusy { .. })),
        "{want:?}: removed group with live op must keep region busy"
    );
    assert!(queue.cancel(multi_key));
    let _ = wait_for(queue, 7, &mut Vec::new());
    queue.unregister(reg).unwrap();
    assert!(matches!(
        queue.provide(group, 1, prov_mem),
        Err(IoError::StaleMem)
    ));
}

#[test]
fn region_busy_and_path_clear_adversarial_parity() {
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 32, 1, 2) else {
            continue;
        };
        let mut slab = vec![0u8; 4096];
        slab[0..10].copy_from_slice(b"/dev/null\0");
        slab[100..110].copy_from_slice(b"/dev/null\0");
        slab[250..260].copy_from_slice(b"/dev/null\0");
        // SAFETY: slab outlives queue.
        let reg = unsafe { queue.register(slab.as_mut_ptr(), slab.len(), true) }.unwrap();
        let (sock_a, sock_b) = make_unix_pair(SocketType::STREAM, true);
        let recv_mem = queue.mem(reg, 64, 64).unwrap();
        let recv_key = queue
            .push(
                Op::Recv {
                    fd: Fd::Raw(sock_a.as_raw_fd()),
                    mem: recv_mem,
                },
                1,
            )
            .unwrap();
        queue.submit().unwrap();
        assert!(matches!(
            queue.unregister(reg),
            Err(IoError::RegionBusy { at: 64, len: 64 })
        ));

        let mut stat_out = [0u8; STATX_LEN];
        let overlap_path = queue.mem(reg, 100, 10).unwrap();
        let blocked_stat = queue.push(
            Op::Statx {
                dir: CWD,
                path: overlap_path,
                out: raw_mem(&mut stat_out),
                follow: true,
            },
            2,
        );
        assert!(matches!(
            blocked_stat,
            Err(IoError::RegionBusy { at: 100, len: 10 })
        ));

        let clear_path = queue.mem(reg, 0, 10).unwrap();
        let ok_stat = run_one(
            &mut queue,
            Op::Statx {
                dir: CWD,
                path: clear_path,
                out: raw_mem(&mut stat_out),
                follow: true,
            },
            3,
        );
        assert_eq!(ok_stat.result(), Ok(0), "{want:?}");
        assert!(queue.cancel(recv_key));
        assert_eq!(
            wait_for(&mut queue, 1, &mut Vec::new()).result(),
            Err(Errno::CANCELED)
        );

        fill_socket_send_buf(&sock_b);
        let send_mem = queue.mem(reg, 100, 10).unwrap();
        let send_key = queue
            .push(
                Op::Send {
                    fd: Fd::Raw(sock_b.as_raw_fd()),
                    mem: send_mem,
                },
                4,
            )
            .unwrap();
        queue.submit().unwrap();
        assert!(matches!(
            queue.unregister(reg),
            Err(IoError::RegionBusy { at: 100, len: 10 })
        ));
        let read_only_ok = run_one(
            &mut queue,
            Op::Statx {
                dir: CWD,
                path: send_mem,
                out: raw_mem(&mut stat_out),
                follow: true,
            },
            5,
        );
        assert_eq!(read_only_ok.result(), Ok(0), "{want:?}");
        assert!(queue.cancel(send_key));
        let _ = wait_for(&mut queue, 4, &mut Vec::new());

        check_region_busy_provided_group(want, &mut queue, reg);
        drop(queue);
    }
}

#[test]
fn provided_buffer_stays_loaned_and_region_busy_until_reap_parity() {
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 1, 0) else {
            continue;
        };
        let mut slab = vec![0u8; 4096];
        // SAFETY: slab outlives queue.
        let reg = unsafe { queue.register(slab.as_mut_ptr(), slab.len(), false) }.unwrap();
        let group = queue.add_ring(4).unwrap();
        let buf_mem = queue.mem(reg, 0, 128).unwrap();
        queue.provide(group, 0, buf_mem).unwrap();

        let (sock_rx, sock_tx) = make_unix_pair(SocketType::STREAM, true);
        rustix::io::write(&sock_tx, b"ready-bytes").unwrap();
        let key = queue
            .push(
                Op::RecvMulti {
                    fd: Fd::Raw(sock_rx.as_raw_fd()),
                    group,
                },
                1,
            )
            .unwrap();
        queue.tick(Some(Duration::from_millis(20))).unwrap();
        assert!(
            queue.ready(),
            "{want:?}: completion should be queued before reap"
        );

        // Before reaping, bid 0 is still held and unregister must fail.
        assert!(
            matches!(queue.provide(group, 0, buf_mem), Err(IoError::Loaned(0))),
            "{want:?}: bid 0 must remain loaned until reaped"
        );
        assert!(
            matches!(
                queue.unregister(reg),
                Err(IoError::RegionBusy { at: 0, len: 128 })
            ),
            "{want:?}: region must stay busy while CQE holding bid 0 is unreaped"
        );

        let cqe = queue.pop().expect("expected queued RecvMulti CQE");
        assert_eq!(cqe.result(), Ok(11));
        assert_eq!(cqe.buffer(), Some(0));
        assert!(queue.cancel(key));
        let _ = wait_for(&mut queue, 1, &mut Vec::new());
        queue.unregister(reg).unwrap();
        drop(queue);
    }
}

// ---------------------------------------------------------------------------
// 2. push_punted and push_nowait parity
// ---------------------------------------------------------------------------

#[test]
fn push_punted_and_nowait_cached_file_parity() {
    let file_path = temp_path("punted-nowait");
    let data: Vec<u8> = (0..16384u32).map(|idx| ((idx * 31) % 251) as u8).collect();
    std::fs::write(&file_path, &data).unwrap();
    let file = std::fs::File::open(&file_path).unwrap();
    let file_fd = Fd::Raw(file.as_raw_fd());

    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 32, 0, 2) else {
            continue;
        };
        // Warm page cache.
        let mut warm = vec![0u8; data.len()];
        assert_eq!(
            run_one(
                &mut queue,
                Op::Read {
                    fd: file_fd,
                    mem: raw_mem(&mut warm),
                    at: 0
                },
                1
            )
            .result(),
            Ok(data.len() as u32)
        );

        // Standalone push_punted + push_nowait + linked chain.
        let mut punted_buf = vec![0u8; 2048];
        let mut nowait_buf = vec![0u8; 2048];
        let mut chain_a = vec![0u8; 512];
        let mut chain_b = vec![0u8; 512];

        queue
            .push_punted(
                Op::Read {
                    fd: file_fd,
                    mem: raw_mem(&mut punted_buf),
                    at: 4096,
                },
                10,
            )
            .unwrap();
        queue
            .push_nowait(
                Op::Read {
                    fd: file_fd,
                    mem: raw_mem(&mut nowait_buf),
                    at: 8192,
                },
                11,
            )
            .unwrap();
        queue.link();
        queue
            .push_punted(
                Op::Read {
                    fd: file_fd,
                    mem: raw_mem(&mut chain_a),
                    at: 0,
                },
                12,
            )
            .unwrap();
        queue
            .push_nowait(
                Op::Read {
                    fd: file_fd,
                    mem: raw_mem(&mut chain_b),
                    at: 512,
                },
                13,
            )
            .unwrap();

        let mut stash = Vec::new();
        assert_eq!(wait_for(&mut queue, 10, &mut stash).result(), Ok(2048));
        assert_eq!(wait_for(&mut queue, 11, &mut stash).result(), Ok(2048));
        assert_eq!(wait_for(&mut queue, 12, &mut stash).result(), Ok(512));
        assert_eq!(wait_for(&mut queue, 13, &mut stash).result(), Ok(512));
        per_backend.push((punted_buf, nowait_buf, chain_a, chain_b));
    }
    let _ = std::fs::remove_file(&file_path);
    for (punted_buf, nowait_buf, chain_a, chain_b) in &per_backend {
        assert_eq!(punted_buf.as_slice(), &data[4096..6144]);
        assert_eq!(nowait_buf.as_slice(), &data[8192..10240]);
        assert_eq!(chain_a.as_slice(), &data[0..512]);
        assert_eq!(chain_b.as_slice(), &data[512..1024]);
    }
}

#[test]
fn push_nowait_on_non_ready_pipe_and_socket_parity() {
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        // Non-ready pipe completes immediately with EAGAIN at POSITION and offset 0.
        let (pipe_rx, pipe_tx) = make_pipe(true);
        let mut pipe_buf = [0u8; 32];
        queue
            .push_nowait(
                Op::Read {
                    fd: Fd::Raw(pipe_rx.as_raw_fd()),
                    mem: raw_mem(&mut pipe_buf),
                    at: POSITION,
                },
                1,
            )
            .unwrap();
        assert_eq!(
            wait_for(&mut queue, 1, &mut Vec::new()).result(),
            Err(Errno::AGAIN),
            "{want:?}"
        );
        queue
            .push_nowait(
                Op::Read {
                    fd: Fd::Raw(pipe_rx.as_raw_fd()),
                    mem: raw_mem(&mut pipe_buf),
                    at: 0,
                },
                2,
            )
            .unwrap();
        assert_eq!(
            wait_for(&mut queue, 2, &mut Vec::new()).result(),
            Err(Errno::AGAIN),
            "{want:?}"
        );

        // Once bytes arrive, push_nowait reads them immediately.
        rustix::io::write(&pipe_tx, b"wake").unwrap();
        queue
            .push_nowait(
                Op::Read {
                    fd: Fd::Raw(pipe_rx.as_raw_fd()),
                    mem: raw_mem(&mut pipe_buf),
                    at: POSITION,
                },
                3,
            )
            .unwrap();
        assert_eq!(
            wait_for(&mut queue, 3, &mut Vec::new()).result(),
            Ok(4),
            "{want:?}"
        );
        assert_eq!(&pipe_buf[..4], b"wake");

        // Non-ready socket completes immediately with EAGAIN, then succeeds once written.
        let (sock_rx, sock_tx) = make_unix_pair(SocketType::STREAM, true);
        let mut sock_buf = [0u8; 32];
        queue
            .push_nowait(
                Op::Read {
                    fd: Fd::Raw(sock_rx.as_raw_fd()),
                    mem: raw_mem(&mut sock_buf),
                    at: POSITION,
                },
                4,
            )
            .unwrap();
        assert_eq!(
            wait_for(&mut queue, 4, &mut Vec::new()).result(),
            Err(Errno::AGAIN),
            "{want:?}"
        );
        rustix::io::write(&sock_tx, b"ping").unwrap();
        queue
            .push_nowait(
                Op::Read {
                    fd: Fd::Raw(sock_rx.as_raw_fd()),
                    mem: raw_mem(&mut sock_buf),
                    at: POSITION,
                },
                5,
            )
            .unwrap();
        assert_eq!(
            wait_for(&mut queue, 5, &mut Vec::new()).result(),
            Ok(4),
            "{want:?}"
        );
        assert_eq!(&sock_buf[..4], b"ping");
    }
}

// ---------------------------------------------------------------------------
// 3. Open2 + ResolveFlags and Statx parity
// ---------------------------------------------------------------------------

fn build_open2_fixture(root: &Path) -> PathBuf {
    let _ = std::fs::remove_dir_all(root);
    let jail = root.join("jail");
    std::fs::create_dir_all(jail.join("sub")).unwrap();
    std::fs::write(root.join("outside.txt"), b"outside-secret").unwrap();
    std::fs::write(jail.join("inside.txt"), b"inside-ok").unwrap();
    std::fs::write(jail.join("sub/nested.txt"), b"nested-ok").unwrap();
    std::os::unix::fs::symlink("inside.txt", jail.join("link_in")).unwrap();
    std::os::unix::fs::symlink("../outside.txt", jail.join("link_up")).unwrap();
    std::os::unix::fs::symlink(root.join("outside.txt"), jail.join("link_abs")).unwrap();
    std::os::unix::fs::symlink("/inside.txt", jail.join("link_root")).unwrap();
    jail
}

fn eval_open2_case(
    queue: &mut Queue,
    dir_fd: RawFd,
    rel_path: &[u8],
    resolve: ResolveFlags,
) -> Result<Vec<u8>, Errno> {
    let mut nul_path = rel_path.to_vec();
    nul_path.push(0);
    let open_res = run_one(
        queue,
        Op::Open2 {
            dir: dir_fd,
            path: raw_mem(&mut nul_path),
            flags: OFlags::RDONLY | OFlags::CLOEXEC,
            mode: Mode::empty(),
            resolve,
        },
        1,
    )
    .result();
    let opened_fd = open_res? as RawFd;
    let mut buf = [0u8; 64];
    let read_len = run_one(
        queue,
        Op::Read {
            fd: Fd::Raw(opened_fd),
            mem: raw_mem(&mut buf),
            at: 0,
        },
        2,
    )
    .result()
    .unwrap() as usize;
    assert_eq!(run_close(queue, opened_fd, 3).result(), Ok(0));
    Ok(buf[..read_len].to_vec())
}

#[test]
fn open2_resolve_flags_parity() {
    let root = temp_path("open2-diff");
    let jail = build_open2_fixture(&root);
    let jail_dir = std::fs::File::open(&jail).unwrap();
    let abs_outside = root.join("outside.txt");
    let abs_outside_bytes = abs_outside.as_os_str().as_encoded_bytes().to_vec();

    let cases: Vec<(&[u8], ResolveFlags)> = vec![
        (b"inside.txt", ResolveFlags::BENEATH),
        (b"sub/../inside.txt", ResolveFlags::BENEATH),
        (b"link_in", ResolveFlags::BENEATH),
        (b"../outside.txt", ResolveFlags::BENEATH),
        (&abs_outside_bytes, ResolveFlags::BENEATH),
        (b"link_up", ResolveFlags::BENEATH),
        (b"link_abs", ResolveFlags::BENEATH),
        (b"/inside.txt", ResolveFlags::IN_ROOT),
        (b"../inside.txt", ResolveFlags::IN_ROOT),
        (b"link_root", ResolveFlags::IN_ROOT),
        (b"sub/nested.txt", ResolveFlags::IN_ROOT),
        (b"inside.txt", ResolveFlags::NO_SYMLINKS),
        (b"link_in", ResolveFlags::NO_SYMLINKS),
        (b"link_up", ResolveFlags::NO_SYMLINKS),
        (b"inside.txt", ResolveFlags::NO_XDEV),
        (b"inside.txt", ResolveFlags::NO_MAGICLINKS),
        (b"missing.txt", ResolveFlags::BENEATH),
    ];

    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        let outcomes: Vec<_> = cases
            .iter()
            .map(|(rel, flags)| eval_open2_case(&mut queue, jail_dir.as_raw_fd(), rel, *flags))
            .collect();
        per_backend.push((want, outcomes));
    }
    let _ = std::fs::remove_dir_all(&root);

    // Check key expected outcomes and exact backend parity.
    for (want, outcomes) in &per_backend {
        assert_eq!(
            outcomes[0],
            Ok(b"inside-ok".to_vec()),
            "{want:?} BENEATH inside"
        );
        assert_eq!(outcomes[3], Err(Errno::XDEV), "{want:?} BENEATH ../outside");
        assert_eq!(
            outcomes[7],
            Ok(b"inside-ok".to_vec()),
            "{want:?} IN_ROOT /inside"
        );
        assert_eq!(
            outcomes[8],
            Ok(b"inside-ok".to_vec()),
            "{want:?} IN_ROOT ../inside"
        );
        assert_eq!(
            outcomes[9],
            Ok(b"inside-ok".to_vec()),
            "{want:?} IN_ROOT link_root"
        );
        assert_eq!(
            outcomes[12],
            Err(Errno::LOOP),
            "{want:?} NO_SYMLINKS link_in"
        );
        assert_eq!(
            outcomes[14],
            Ok(b"inside-ok".to_vec()),
            "{want:?} NO_XDEV inside"
        );
        assert_eq!(outcomes[16], Err(Errno::NOENT), "{want:?} BENEATH missing");
    }
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0].1, per_backend[1].1, "Open2 parity mismatch");
    }
}

fn statx_tuple(stx: Statx) -> (u32, u64, u16, u64, u32, u32, u32, u32, u32, i64, u32) {
    (
        stx.stx_mask & STATX_BASIC_STATS,
        stx.stx_size,
        stx.stx_mode,
        stx.stx_ino,
        stx.stx_nlink,
        stx.stx_uid,
        stx.stx_gid,
        stx.stx_dev_major,
        stx.stx_dev_minor,
        stx.stx_mtime.tv_sec,
        stx.stx_mtime.tv_nsec,
    )
}

fn run_statx(
    queue: &mut Queue,
    dir: RawFd,
    path: Mem,
    follow: bool,
    tag: u64,
) -> Result<Statx, Errno> {
    let mut out = [0u8; STATX_LEN];
    run_one(
        queue,
        Op::Statx {
            dir,
            path,
            out: raw_mem(&mut out),
            follow,
        },
        tag,
    )
    .result()?;
    Ok(statx_of(&out).unwrap())
}

#[test]
fn statx_decode_parity() {
    let root = temp_path("statx-diff");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let target = root.join("file.bin");
    let link = root.join("sym.bin");
    std::fs::write(&target, b"0123456789abcdef").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let target_file = std::fs::File::open(&target).unwrap();

    let mut target_c = c_path(&target);
    let mut link_c = c_path(&link);
    let mut missing_c = c_path(&root.join("nope"));

    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        let mut short_out = [0u8; STATX_LEN - 1];
        let short_err = queue.push(
            Op::Statx {
                dir: CWD,
                path: raw_mem(&mut target_c),
                out: raw_mem(&mut short_out),
                follow: true,
            },
            1,
        );
        assert!(matches!(
            short_err,
            Err(IoError::OutOfRegion { len: STATX_LEN, .. })
        ));
        assert!(statx_of(&short_out[..16]).is_none());

        let stx_file = run_statx(&mut queue, CWD, raw_mem(&mut target_c), false, 2).unwrap();
        let stx_empty =
            run_statx(&mut queue, target_file.as_raw_fd(), Mem::EMPTY, false, 3).unwrap();
        let stx_sym = run_statx(&mut queue, CWD, raw_mem(&mut link_c), false, 4).unwrap();
        let stx_follow = run_statx(&mut queue, CWD, raw_mem(&mut link_c), true, 5).unwrap();
        let missing_res = run_statx(&mut queue, CWD, raw_mem(&mut missing_c), true, 6);
        assert_eq!(missing_res.err(), Some(Errno::NOENT));

        assert_eq!(stx_file.stx_size, 16);
        assert_eq!(statx_tuple(stx_file), statx_tuple(stx_empty));
        assert_eq!(statx_tuple(stx_file), statx_tuple(stx_follow));
        assert_eq!(
            libc::mode_t::from(stx_sym.stx_mode) & libc::S_IFMT,
            libc::S_IFLNK
        );
        let mnt_id = (stx_file.stx_mask & STATX_MNT_ID != 0).then_some(stx_file.stx_mnt_id);
        per_backend.push((statx_tuple(stx_file), statx_tuple(stx_sym), mnt_id));
    }
    let _ = std::fs::remove_dir_all(&root);
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0], per_backend[1], "Statx parity mismatch");
    }
}

// ---------------------------------------------------------------------------
// 4. Splice parity (pipe-to-pipe and file-to-pipe)
// ---------------------------------------------------------------------------

fn splice_and_read(
    queue: &mut Queue,
    from: Fd,
    at: u64,
    pipe_tx: &OwnedFd,
    pipe_rx: &OwnedFd,
    len: u32,
    tag: u64,
) -> Vec<u8> {
    let moved = run_one(
        queue,
        Op::Splice {
            from,
            at,
            to: Fd::Raw(pipe_tx.as_raw_fd()),
            len,
        },
        tag,
    )
    .result()
    .unwrap();
    let mut out = vec![0u8; len as usize];
    let got = rustix::io::read(pipe_rx, &mut out).unwrap();
    assert_eq!(moved as usize, got);
    out.truncate(got);
    out
}

#[test]
fn splice_pipe_to_pipe_and_file_to_pipe_parity() {
    let file_path = temp_path("splice-diff");
    let file_data = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    std::fs::write(&file_path, file_data).unwrap();

    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        let (src_rx, src_tx) = make_pipe(true);
        let (dst_rx, dst_tx) = make_pipe(true);
        rustix::io::write(&src_tx, b"pipe-to-pipe-payload").unwrap();
        let pipe_bytes = splice_and_read(
            &mut queue,
            Fd::Raw(src_rx.as_raw_fd()),
            POSITION,
            &dst_tx,
            &dst_rx,
            64,
            1,
        );

        let bad_off = run_one(
            &mut queue,
            Op::Splice {
                from: Fd::Raw(src_rx.as_raw_fd()),
                at: 0,
                to: Fd::Raw(dst_tx.as_raw_fd()),
                len: 8,
            },
            2,
        )
        .result();
        assert_eq!(bad_off, Err(Errno::SPIPE), "{want:?}");

        let file = std::fs::File::open(&file_path).unwrap();
        let file_fd = Fd::Raw(file.as_raw_fd());
        let (fpipe_rx, fpipe_tx) = make_pipe(true);
        let slice_a = splice_and_read(&mut queue, file_fd, 10, &fpipe_tx, &fpipe_rx, 12, 3);
        let slice_b = splice_and_read(&mut queue, file_fd, POSITION, &fpipe_tx, &fpipe_rx, 10, 4);
        let slice_c = splice_and_read(&mut queue, file_fd, POSITION, &fpipe_tx, &fpipe_rx, 6, 5);

        let eof_res = run_one(
            &mut queue,
            Op::Splice {
                from: file_fd,
                at: file_data.len() as u64,
                to: Fd::Raw(fpipe_tx.as_raw_fd()),
                len: 16,
            },
            6,
        )
        .result();
        assert_eq!(eof_res, Ok(0), "{want:?}");
        per_backend.push((pipe_bytes, slice_a, slice_b, slice_c));
    }
    let _ = std::fs::remove_file(&file_path);

    for (pipe_bytes, slice_a, slice_b, slice_c) in &per_backend {
        assert_eq!(pipe_bytes.as_slice(), b"pipe-to-pipe-payload");
        assert_eq!(slice_a.as_slice(), b"ABCDEFGHIJKL");
        assert_eq!(slice_b.as_slice(), b"0123456789");
        assert_eq!(slice_c.as_slice(), b"ABCDEF");
    }
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0], per_backend[1]);
    }
}

#[test]
fn splice_backpressure_and_empty_nonblock_source_parity() {
    let file_path = temp_path("splice-bp");
    std::fs::write(&file_path, b"after-drain").unwrap();

    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        // Empty non-blocking source pipe yields EAGAIN on both Uring and Epoll.
        let (empty_rx, _empty_tx) = make_pipe(true);
        let (_out_rx, out_tx) = make_pipe(true);
        let empty_res = run_one(
            &mut queue,
            Op::Splice {
                from: Fd::Raw(empty_rx.as_raw_fd()),
                at: POSITION,
                to: Fd::Raw(out_tx.as_raw_fd()),
                len: 16,
            },
            1,
        )
        .result();
        assert_eq!(
            empty_res,
            Err(Errno::AGAIN),
            "{want:?}: empty nonblock pipe splice"
        );

        // Blocking full destination pipe waits until drained on both Uring and Epoll.
        let file = std::fs::File::open(&file_path).unwrap();
        let (dst_rx, dst_tx) = make_pipe(false);
        let filled = fill_pipe_then_block(&dst_tx);
        assert!(filled > 0);

        queue
            .push(
                Op::Splice {
                    from: Fd::Raw(file.as_raw_fd()),
                    at: 0,
                    to: Fd::Raw(dst_tx.as_raw_fd()),
                    len: 11,
                },
                2,
            )
            .unwrap();
        queue.tick(Some(Duration::from_millis(15))).unwrap();
        assert!(
            queue.pop().is_none(),
            "{want:?}: blocking full dest pipe should wait"
        );

        // Drain the pipe so splice can complete.
        let mut drain_buf = [0u8; 4096];
        let mut drained = 0usize;
        while drained < filled {
            let chunk = rustix::io::read(&dst_rx, &mut drain_buf).unwrap();
            drained += chunk;
        }
        assert_eq!(
            wait_for(&mut queue, 2, &mut Vec::new()).result(),
            Ok(11),
            "{want:?}"
        );
        let mut tail = [0u8; 16];
        let tail_len = rustix::io::read(&dst_rx, &mut tail).unwrap();
        assert_eq!(&tail[..tail_len], b"after-drain", "{want:?}");
    }
    let _ = std::fs::remove_file(&file_path);
}

// ---------------------------------------------------------------------------
// 5. SetSockOpt parity
// ---------------------------------------------------------------------------

fn getsockopt_i32(raw_fd: RawFd, level: i32, opt_name: i32) -> Result<i32, Errno> {
    let mut val: libc::c_int = 0;
    let mut val_len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid open socket fd and properly sized local out-parameters.
    let rc = unsafe {
        libc::getsockopt(
            raw_fd,
            level,
            opt_name,
            (&mut val as *mut libc::c_int).cast(),
            &mut val_len,
        )
    };
    if rc == 0 {
        Ok(val)
    } else {
        Err(Errno::from_raw_os_error(
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO),
        ))
    }
}

fn run_setsockopt(
    queue: &mut Queue,
    fd: RawFd,
    level: i32,
    name: i32,
    val: &mut [u8],
    tag: u64,
) -> Result<u32, Errno> {
    run_one(
        queue,
        Op::SetSockOpt {
            fd: Fd::Raw(fd),
            opt: option(level as u32, name as u32, raw_mem(val)),
        },
        tag,
    )
    .result()
}

fn run_setsockopt_for_backend(want: Want) -> Option<(Result<u32, Errno>, Result<u32, Errno>)> {
    let mut queue = make_queue(want, 16, 0, 0)?;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _server = listener.accept().unwrap();
    let tcp_fd = client.as_raw_fd();

    let mut one_bytes = 1i32.to_ne_bytes();
    let mut zero_bytes = 0i32.to_ne_bytes();
    assert_eq!(
        run_setsockopt(
            &mut queue,
            tcp_fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &mut one_bytes,
            1
        ),
        Ok(0)
    );
    assert_eq!(
        getsockopt_i32(tcp_fd, libc::IPPROTO_TCP, libc::TCP_NODELAY),
        Ok(1)
    );
    assert_eq!(
        run_setsockopt(
            &mut queue,
            tcp_fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            &mut zero_bytes,
            2
        ),
        Ok(0)
    );
    assert_eq!(
        getsockopt_i32(tcp_fd, libc::IPPROTO_TCP, libc::TCP_NODELAY),
        Ok(0)
    );

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_fd = udp.as_raw_fd();
    assert_eq!(
        run_setsockopt(
            &mut queue,
            udp_fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &mut one_bytes,
            3
        ),
        Ok(0)
    );
    assert_eq!(
        getsockopt_i32(udp_fd, libc::SOL_SOCKET, libc::SO_REUSEADDR),
        Ok(1)
    );

    let mut seg_bytes = 1200i32.to_ne_bytes();
    let res_gro = run_setsockopt(
        &mut queue,
        udp_fd,
        libc::SOL_UDP,
        UDP_GRO,
        &mut one_bytes,
        4,
    );
    let res_seg = run_setsockopt(
        &mut queue,
        udp_fd,
        libc::SOL_UDP,
        UDP_SEGMENT,
        &mut seg_bytes,
        5,
    );

    let mut short_val = [1u8; 1];
    assert_eq!(
        run_setsockopt(
            &mut queue,
            -1,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &mut one_bytes,
            6
        ),
        Err(Errno::BADF)
    );
    assert_eq!(
        run_setsockopt(
            &mut queue,
            udp_fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &mut short_val,
            7
        ),
        Err(Errno::INVAL)
    );
    Some((res_gro, res_seg))
}

#[test]
fn setsockopt_tcp_and_udp_parity() {
    let per_backend: Vec<_> = WANTS
        .into_iter()
        .filter_map(run_setsockopt_for_backend)
        .collect();
    if per_backend.len() == 2 {
        assert_eq!(
            per_backend[0], per_backend[1],
            "SetSockOpt UDP_GRO/UDP_SEGMENT mismatch"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. FutexWait parity and kernel behavior
// ---------------------------------------------------------------------------

fn check_futex_shape_validation() {
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, 0, 0) else {
            continue;
        };
        let mut aligned_buf = [0u32; 2];
        // SAFETY: offset 1 inside an 8-byte buffer is intentionally misaligned for u32.
        let unaligned_mem = unsafe { Mem::raw(aligned_buf.as_mut_ptr().cast::<u8>().add(1), 4) };
        let short_mem = unsafe { Mem::raw(aligned_buf.as_mut_ptr().cast::<u8>(), 3) };
        assert!(matches!(
            queue.push(
                Op::FutexWait {
                    word: unaligned_mem,
                    value: 0
                },
                1
            ),
            Err(IoError::OutOfRegion { len: 4, .. })
        ));
        assert!(matches!(
            queue.push(
                Op::FutexWait {
                    word: short_mem,
                    value: 0
                },
                2
            ),
            Err(IoError::OutOfRegion {
                len: 4,
                size: 3,
                ..
            })
        ));
        assert_eq!(queue.in_flight(), 0);
    }
}

#[test]
fn futex_wait_validation_cancel_wake_and_epoll_opnotsupp() {
    check_futex_shape_validation();

    let mut epoll_queue = make_queue(Want::Epoll, 16, 0, 0).unwrap();
    let mut epoll_word = [0u32; 1];
    let epoll_mem = unsafe { Mem::raw(epoll_word.as_mut_ptr().cast::<u8>(), 4) };
    assert_eq!(
        run_one(
            &mut epoll_queue,
            Op::FutexWait {
                word: epoll_mem,
                value: 0
            },
            1
        )
        .result(),
        Err(Errno::OPNOTSUPP)
    );

    let Some(mut uring_queue) = make_queue(Want::Uring, 16, 0, 0) else {
        return;
    };
    let word = Box::new(AtomicU32::new(7));
    // SAFETY: word outlives uring_queue.
    let word_mem = unsafe { Mem::raw(word.as_ptr().cast::<u8>(), 4) };
    let mismatch = run_one(
        &mut uring_queue,
        Op::FutexWait {
            word: word_mem,
            value: 99,
        },
        1,
    )
    .result();
    if matches!(mismatch, Err(Errno::OPNOTSUPP | Errno::INVAL)) {
        return;
    }
    assert_eq!(mismatch, Err(Errno::AGAIN));

    let cancel_key = uring_queue
        .push(
            Op::FutexWait {
                word: word_mem,
                value: 7,
            },
            2,
        )
        .unwrap();
    uring_queue.submit().unwrap();
    assert!(uring_queue.cancel(cancel_key));
    assert_eq!(
        wait_for(&mut uring_queue, 2, &mut Vec::new()).result(),
        Err(Errno::CANCELED)
    );

    uring_queue
        .push(
            Op::FutexWait {
                word: word_mem,
                value: 7,
            },
            3,
        )
        .unwrap();
    uring_queue.submit().unwrap();
    let word_addr = word.as_ptr() as usize;
    let waker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        let target = word_addr as *const AtomicU32;
        // SAFETY: word stays alive until after join below.
        unsafe { (*target).store(8, Ordering::SeqCst) };
        // SAFETY: private futex wake on valid aligned u32.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                word_addr,
                libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
                1,
            )
        };
    });
    assert_eq!(
        wait_for(&mut uring_queue, 3, &mut Vec::new()).result(),
        Ok(0)
    );
    waker.join().unwrap();
    drop(uring_queue);
    drop(word);
}

// ---------------------------------------------------------------------------
// 7. register_files + set_file + Fd::Fixed ops
// ---------------------------------------------------------------------------

#[test]
fn epoll_rejects_fixed_files_and_returns_ebadf() {
    let mut epoll_queue = make_queue(Want::Epoll, 16, 0, 0).unwrap();
    assert!(matches!(
        epoll_queue.register_files(4),
        Err(IoError::Unsupported)
    ));
    assert!(matches!(
        epoll_queue.set_file(0, -1),
        Err(IoError::Unsupported)
    ));
    let mut epoll_buf = [0u8; 16];
    let mut opt_one = 1i32.to_ne_bytes();
    let ops = [
        Op::Read {
            fd: Fd::Fixed(0),
            mem: raw_mem(&mut epoll_buf),
            at: 0,
        },
        Op::Read {
            fd: Fd::Fixed(0),
            mem: raw_mem(&mut epoll_buf),
            at: POSITION,
        },
        Op::Write {
            fd: Fd::Fixed(0),
            mem: raw_mem(&mut epoll_buf),
            at: 0,
        },
        Op::Recv {
            fd: Fd::Fixed(0),
            mem: raw_mem(&mut epoll_buf),
        },
        Op::SetSockOpt {
            fd: Fd::Fixed(0),
            opt: option(
                libc::SOL_SOCKET as u32,
                libc::SO_REUSEADDR as u32,
                raw_mem(&mut opt_one),
            ),
        },
    ];
    for (idx, op) in ops.into_iter().enumerate() {
        assert_eq!(
            run_one(&mut epoll_queue, op, idx as u64 + 1).result(),
            Err(Errno::BADF)
        );
    }
}

fn run_fixed_read(queue: &mut Queue, slot: u32, buf: &mut [u8], tag: u64) -> Result<u32, Errno> {
    run_one(
        queue,
        Op::Read {
            fd: Fd::Fixed(slot),
            mem: raw_mem(buf),
            at: 0,
        },
        tag,
    )
    .result()
}

#[test]
fn uring_register_files_and_fixed_fd_ops() {
    let Some(mut uring_queue) = make_queue(Want::Uring, 16, 0, 0) else {
        return;
    };
    let file_path = temp_path("fixed-fd");
    std::fs::write(&file_path, b"initial-data").unwrap();
    let mut uring_buf = [0u8; 32];
    let mut opt_one = 1i32.to_ne_bytes();
    assert_eq!(
        run_fixed_read(&mut uring_queue, 0, &mut uring_buf, 1),
        Err(Errno::BADF)
    );

    uring_queue.register_files(4).unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file_path)
        .unwrap();
    uring_queue.set_file(1, file.as_raw_fd()).unwrap();
    let file_owned: OwnedFd = file.into();
    assert_eq!(
        run_close(&mut uring_queue, file_owned.as_raw_fd(), 2).result(),
        Ok(0)
    );
    std::mem::forget(file_owned);

    let mut write_data = *b"fixed-write!";
    let write_res = run_one(
        &mut uring_queue,
        Op::Write {
            fd: Fd::Fixed(1),
            mem: raw_mem(&mut write_data),
            at: 0,
        },
        3,
    )
    .result();
    assert_eq!(write_res, Ok(12));
    assert_eq!(
        run_fixed_read(&mut uring_queue, 1, &mut uring_buf, 4),
        Ok(12)
    );
    assert_eq!(&uring_buf[..12], b"fixed-write!");

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    uring_queue.set_file(2, udp.as_raw_fd()).unwrap();
    let opt_res = run_one(
        &mut uring_queue,
        Op::SetSockOpt {
            fd: Fd::Fixed(2),
            opt: option(
                libc::SOL_SOCKET as u32,
                libc::SO_REUSEADDR as u32,
                raw_mem(&mut opt_one),
            ),
        },
        5,
    )
    .result();
    assert_eq!(opt_res, Ok(0));
    assert_eq!(
        getsockopt_i32(udp.as_raw_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR),
        Ok(1)
    );

    uring_queue.set_file(1, -1).unwrap();
    assert_eq!(
        run_fixed_read(&mut uring_queue, 1, &mut uring_buf, 6),
        Err(Errno::BADF)
    );
    assert_eq!(
        run_fixed_read(&mut uring_queue, 99, &mut uring_buf, 7),
        Err(Errno::BADF)
    );
    assert!(uring_queue.set_file(99, udp.as_raw_fd()).is_err());

    let (_pipe_rx, pipe_tx) = make_pipe(true);
    let splice_fixed = uring_queue.push(
        Op::Splice {
            from: Fd::Fixed(2),
            at: POSITION,
            to: Fd::Raw(pipe_tx.as_raw_fd()),
            len: 16,
        },
        8,
    );
    assert!(matches!(splice_fixed, Err(IoError::Unsupported)));
    let _ = std::fs::remove_file(&file_path);
}

// ---------------------------------------------------------------------------
// 8. into_store() reuse across Queue lifetimes
// ---------------------------------------------------------------------------

#[test]
fn into_store_reuse_resets_all_state_across_backends() {
    let mut store = Owned::with_rings(12, 64, 2);
    let mut slab = vec![0u8; 4096];
    let mut ring_bufs = [[0u8; 64]; 4];
    let mut stale_mem_from_prev: Option<Mem> = None;

    let sequence = [Want::Epoll, Want::Uring, Want::Epoll, Want::Uring];
    for (round, want) in sequence.into_iter().enumerate() {
        let mut setup = Setup::new(want);
        setup.fixed_buffers = 2;
        let mut queue = match Queue::new(store, setup) {
            Ok(queue) => queue,
            Err(refused) if want == Want::Uring => {
                store = refused.store;
                continue;
            }
            Err(refused) => panic!("round {round} {want:?}: {}", refused.error),
        };

        // Clean initial invariants on every reused store.
        assert_eq!(queue.in_flight(), 0, "round {round}");
        assert_eq!(queue.room(), 12, "round {round}");
        assert_eq!(queue.retired_slots(), 0, "round {round}");
        assert!(!queue.in_chain(), "round {round}");
        assert!(!queue.unsubmitted(), "round {round}");
        assert!(!queue.ready(), "round {round}");

        // Stale Mem from previous Queue lifetime must be rejected.
        let (sock_a, sock_b) = make_unix_pair(SocketType::STREAM, true);
        if let Some(old_mem) = stale_mem_from_prev {
            let err = queue.push(
                Op::Recv {
                    fd: Fd::Raw(sock_a.as_raw_fd()),
                    mem: old_mem,
                },
                999,
            );
            assert!(
                matches!(err, Err(IoError::StaleMem)),
                "round {round} {want:?}"
            );
        }

        // All 2 store ring pages must be available again.
        let group_a = queue.add_ring(4).unwrap();
        let group_b = queue.add_ring(4).unwrap();
        assert!(queue.add_ring(4).is_err(), "only 2 ring pages in store");
        for (idx, buf) in ring_bufs.iter_mut().enumerate() {
            queue.provide(group_a, idx as u16, raw_mem(buf)).unwrap();
        }
        queue.remove_group(group_b).unwrap();

        // Register a region, leave an op + timeout + multishot + open link chain flying on exit.
        // SAFETY: slab outlives queue.
        let reg = unsafe { queue.register(slab.as_mut_ptr(), slab.len(), true) }.unwrap();
        let recv_mem = queue.mem(reg, 0, 32).unwrap();
        stale_mem_from_prev = Some(recv_mem);

        // Run a real send/recv first to verify watches/slots are healthy.
        rustix::io::write(&sock_b, b"round-ok").unwrap();
        assert_eq!(
            run_one(
                &mut queue,
                Op::Recv {
                    fd: Fd::Raw(sock_a.as_raw_fd()),
                    mem: recv_mem
                },
                1
            )
            .result(),
            Ok(8)
        );
        assert_eq!(&slab[..8], b"round-ok");

        // Now leave pending ops and an open link chain so into_store() must quiesce everything.
        queue
            .push(
                Op::Recv {
                    fd: Fd::Raw(sock_a.as_raw_fd()),
                    mem: recv_mem,
                },
                2,
            )
            .unwrap();
        queue
            .push(
                Op::RecvMulti {
                    fd: Fd::Raw(sock_a.as_raw_fd()),
                    group: group_a,
                },
                3,
            )
            .unwrap();
        queue
            .push(
                Op::Timeout {
                    after: Duration::from_secs(60),
                },
                4,
            )
            .unwrap();
        queue.link();
        queue.push(Op::Nop, 5).unwrap();
        assert_eq!(queue.in_chain(), want == Want::Uring);

        store = queue
            .into_store()
            .expect("into_store should quiesce cleanly");
        assert_eq!(store.ops(), 12);
        assert_eq!(store.ring_pages(), 2);
    }
}

// ---------------------------------------------------------------------------
// 9. UDP SendMsg / RecvMsgMulti + msg::encode / first / controls parity
// ---------------------------------------------------------------------------

#[test]
fn udp_recvmsg_multi_named_and_unnamed_header_parity() {
    let mut named_headers = Vec::new();
    let mut unnamed_headers = Vec::new();

    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4) * 2, 0) else {
            continue;
        };
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let tx_addr = tx_sock.local_addr().unwrap();

        // Named RecvMsgMulti.
        let (group_named, bufs_named) = setup_provided_ring(&mut queue, 4, 512);
        let key_named = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group: group_named,
                    name: true,
                    control: CONTROL_ROOM as u32,
                },
                1,
            )
            .unwrap();
        queue.submit().unwrap();
        let mut payload = *b"named-udp";
        let mut stash = Vec::new();
        queue
            .push(
                Op::SendMsg {
                    fd: Fd::Raw(tx_sock.as_raw_fd()),
                    mem: raw_mem(&mut payload),
                    control: Mem::EMPTY,
                    to: Some(rx_addr),
                },
                2,
            )
            .unwrap();
        assert_eq!(wait_for(&mut queue, 2, &mut stash).result(), Ok(9));
        let cqe_named = wait_for(&mut queue, 1, &mut stash);
        assert!(cqe_named.more());
        let bid = cqe_named.buffer().unwrap() as usize;
        let raw_buf = &bufs_named[bid];
        let parsed = msg::parse_named(raw_buf).unwrap();
        assert_eq!(parsed.payload, b"named-udp");
        assert_eq!(parsed.from, Some(tx_addr));
        assert!(parsed.control.is_none());
        assert_eq!(cqe_named.res as usize, HEAD_NAMED + 9);
        named_headers.push((
            read_u32_ne(raw_buf, 0),
            read_u32_ne(raw_buf, 4),
            read_u32_ne(raw_buf, 8),
            read_u32_ne(raw_buf, 12),
        ));
        assert!(queue.cancel(key_named));
        let _ = wait_for(&mut queue, 1, &mut stash);

        // Unnamed RecvMsgMulti (name: false).
        let (group_unnamed, bufs_unnamed) = setup_provided_ring(&mut queue, 4, 512);
        let key_unnamed = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group: group_unnamed,
                    name: false,
                    control: CONTROL_ROOM as u32,
                },
                3,
            )
            .unwrap();
        queue.submit().unwrap();
        tx_sock.send_to(b"plain-udp", rx_addr).unwrap();
        let cqe_unnamed = wait_for(&mut queue, 3, &mut stash);
        assert!(cqe_unnamed.more());
        let bid_u = cqe_unnamed.buffer().unwrap() as usize;
        let raw_u = &bufs_unnamed[bid_u];
        let parsed_u = msg::parse(raw_u).unwrap();
        assert_eq!(parsed_u.payload, b"plain-udp");
        assert_eq!(parsed_u.from, None);
        assert_eq!(cqe_unnamed.res as usize, HEAD + 9);
        unnamed_headers.push((
            read_u32_ne(raw_u, 0),
            read_u32_ne(raw_u, 4),
            read_u32_ne(raw_u, 8),
            read_u32_ne(raw_u, 12),
        ));
        assert!(queue.cancel(key_unnamed));
        let _ = wait_for(&mut queue, 3, &mut stash);
    }

    if named_headers.len() == 2 {
        assert_eq!(
            named_headers[0], named_headers[1],
            "named recvmsg_out header mismatch"
        );
    }
    if unnamed_headers.len() == 2 {
        assert_eq!(
            unnamed_headers[0], unnamed_headers[1],
            "unnamed recvmsg_out header mismatch"
        );
    }
}

#[test]
fn udp_zero_length_datagram_recvmsg_multi_parity() {
    let mut zero_more_flags = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4), 0) else {
            continue;
        };
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();

        let (group, bufs) = setup_provided_ring(&mut queue, 4, 512);
        let key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group,
                    name: true,
                    control: CONTROL_ROOM as u32,
                },
                1,
            )
            .unwrap();
        queue.submit().unwrap();

        tx_sock.send_to(b"", rx_addr).unwrap();
        let first_cqe = wait_for(&mut queue, 1, &mut Vec::new());
        let bid = first_cqe.buffer().unwrap() as usize;
        let parsed = msg::parse_named(&bufs[bid]).unwrap();
        assert_eq!(parsed.payload, b"");
        assert_eq!(parsed.from, Some(tx_sock.local_addr().unwrap()));
        zero_more_flags.push((want, first_cqe.more()));

        if first_cqe.more() {
            // Confirm a second datagram still arrives on the same multishot op.
            tx_sock.send_to(b"after-zero", rx_addr).unwrap();
            let second_cqe = wait_for(&mut queue, 1, &mut Vec::new());
            let bid2 = second_cqe.buffer().unwrap() as usize;
            assert_eq!(
                msg::parse_named(&bufs[bid2]).unwrap().payload,
                b"after-zero"
            );
            assert!(queue.cancel(key));
            let _ = wait_for(&mut queue, 1, &mut Vec::new());
        }
    }
    if zero_more_flags.len() == 2 {
        assert_eq!(
            zero_more_flags[0].1, zero_more_flags[1].1,
            "zero-len UDP datagram F_MORE mismatch: {zero_more_flags:?}"
        );
    }
}

#[test]
fn udp_ipv4_pktinfo_and_ttl_multi_cmsg_parity() {
    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4), 0) else {
            continue;
        };
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();
        let tx_addr = tx_sock.local_addr().unwrap();

        let mut on_bytes = 1i32.to_ne_bytes();
        assert_eq!(
            run_one(
                &mut queue,
                Op::SetSockOpt {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    opt: option(
                        libc::IPPROTO_IP as u32,
                        libc::IP_PKTINFO as u32,
                        raw_mem(&mut on_bytes)
                    )
                },
                1,
            )
            .result(),
            Ok(0)
        );
        assert_eq!(
            run_one(
                &mut queue,
                Op::SetSockOpt {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    opt: option(
                        libc::IPPROTO_IP as u32,
                        libc::IP_RECVTTL as u32,
                        raw_mem(&mut on_bytes)
                    )
                },
                2,
            )
            .result(),
            Ok(0)
        );

        let (group, bufs) = setup_provided_ring(&mut queue, 4, 512);
        let recv_key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group,
                    name: true,
                    control: CONTROL_ROOM as u32,
                },
                3,
            )
            .unwrap();
        queue.submit().unwrap();

        tx_sock.send_to(b"pktinfo-ttl", rx_addr).unwrap();
        let cqe = wait_for(&mut queue, 3, &mut Vec::new());
        let bid = cqe.buffer().unwrap() as usize;
        let parsed = msg::parse_named(&bufs[bid]).unwrap();
        assert_eq!(parsed.payload, b"pktinfo-ttl");
        assert_eq!(parsed.from, Some(tx_addr));

        let cmsgs: Vec<(i32, i32, Vec<u8>)> = parsed
            .controls
            .map(|ctrl| (ctrl.level, ctrl.kind, ctrl.data.to_vec()))
            .collect();
        assert_eq!(
            cmsgs.len(),
            2,
            "{want:?}: expected IP_PKTINFO + IP_TTL, got {cmsgs:?}"
        );
        assert_eq!(
            parsed.control.map(|ctrl| (ctrl.level, ctrl.kind)),
            Some((cmsgs[0].0, cmsgs[0].1))
        );
        assert!(cmsgs.iter().any(|(lvl, kind, data)| {
            *lvl == libc::IPPROTO_IP
                && *kind == libc::IP_PKTINFO
                && data.len() == size_of::<libc::in_pktinfo>()
        }));
        assert!(cmsgs.iter().any(|(lvl, kind, data)| {
            *lvl == libc::IPPROTO_IP && *kind == libc::IP_TTL && data.len() == 4
        }));

        let summary: Vec<(i32, i32, usize)> = cmsgs
            .iter()
            .map(|(lvl, kind, data)| (*lvl, *kind, data.len()))
            .collect();
        per_backend.push(summary);
        assert!(queue.cancel(recv_key));
        let _ = wait_for(&mut queue, 3, &mut Vec::new());
    }
    if per_backend.len() == 2 {
        assert_eq!(
            per_backend[0], per_backend[1],
            "IP_PKTINFO + IP_TTL cmsg mismatch"
        );
    }
}

#[test]
fn udp_ipv6_recvpktinfo_parity() {
    let Ok(probe) = UdpSocket::bind("[::1]:0") else {
        return;
    };
    drop(probe);

    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4), 0) else {
            continue;
        };
        let rx_sock = UdpSocket::bind("[::1]:0").unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let tx_sock = UdpSocket::bind("[::1]:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();

        let mut on_bytes = 1i32.to_ne_bytes();
        assert_eq!(
            run_one(
                &mut queue,
                Op::SetSockOpt {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    opt: option(
                        libc::IPPROTO_IPV6 as u32,
                        libc::IPV6_RECVPKTINFO as u32,
                        raw_mem(&mut on_bytes)
                    )
                },
                1,
            )
            .result(),
            Ok(0)
        );

        let (group, bufs) = setup_provided_ring(&mut queue, 4, 512);
        let recv_key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group,
                    name: true,
                    control: CONTROL_ROOM as u32,
                },
                2,
            )
            .unwrap();
        queue.submit().unwrap();

        tx_sock.send_to(b"ipv6-pktinfo", rx_addr).unwrap();
        let cqe = wait_for(&mut queue, 2, &mut Vec::new());
        let bid = cqe.buffer().unwrap() as usize;
        let parsed = msg::parse_named(&bufs[bid]).unwrap();
        assert_eq!(parsed.payload, b"ipv6-pktinfo");
        assert_eq!(parsed.from, Some(tx_sock.local_addr().unwrap()));
        let ctrl = parsed.control.expect("expected IPV6_PKTINFO cmsg");
        assert_eq!(
            (ctrl.level, ctrl.kind),
            (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO)
        );
        assert_eq!(ctrl.data.len(), size_of::<libc::in6_pktinfo>());
        per_backend.push((ctrl.level, ctrl.kind, ctrl.data.len()));

        assert!(queue.cancel(recv_key));
        let _ = wait_for(&mut queue, 2, &mut Vec::new());
    }
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0], per_backend[1]);
    }
}

#[test]
fn udp_gso_gro_sendmsg_and_push_control_parity() {
    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4), 0) else {
            continue;
        };
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_addr = rx_sock.local_addr().unwrap();

        let mut on_bytes = 1i32.to_ne_bytes();
        let gro_res = run_one(
            &mut queue,
            Op::SetSockOpt {
                fd: Fd::Raw(rx_sock.as_raw_fd()),
                opt: option(libc::SOL_UDP as u32, UDP_GRO as u32, raw_mem(&mut on_bytes)),
            },
            1,
        )
        .result();
        if gro_res.is_err() {
            return;
        }

        let (group, bufs) = setup_provided_ring(&mut queue, 4, 1024);
        let recv_key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(rx_sock.as_raw_fd()),
                    group,
                    name: true,
                    control: CONTROL_ROOM as u32,
                },
                2,
            )
            .unwrap();
        queue.submit().unwrap();

        let mut out_data: Vec<u8> = (0..350u32).map(|idx| (idx % 251) as u8).collect();
        let mut ctrl_room = [0u8; CONTROL_ROOM];
        let seg_size = 120u16.to_ne_bytes();
        let ctrl_len = msg::encode(
            &mut ctrl_room,
            Control {
                level: libc::SOL_UDP,
                kind: UDP_SEGMENT,
                data: &seg_size,
            },
        )
        .unwrap();

        // First send using push_control (inline slot copy).
        queue
            .push_control(
                Op::SendMsg {
                    fd: Fd::Raw(tx_sock.as_raw_fd()),
                    mem: raw_mem(&mut out_data),
                    control: Mem::EMPTY,
                    to: Some(rx_addr),
                },
                &ctrl_room[..ctrl_len],
                3,
            )
            .unwrap();
        let mut stash = Vec::new();
        assert_eq!(wait_for(&mut queue, 3, &mut stash).result(), Ok(350));
        let cqe_a = wait_for(&mut queue, 2, &mut stash);
        let parsed_a = msg::parse_named(&bufs[cqe_a.buffer().unwrap() as usize]).unwrap();
        assert_eq!(parsed_a.payload, out_data.as_slice());
        let gro_cmsg_a = parsed_a.control.expect("expected UDP_GRO cmsg");
        assert_eq!(
            (gro_cmsg_a.level, gro_cmsg_a.kind),
            (libc::SOL_UDP, UDP_GRO)
        );
        let gro_sz_a = i32::from_ne_bytes(gro_cmsg_a.data[..4].try_into().unwrap());
        assert_eq!(gro_sz_a, 120);

        // Second send using explicit control Mem directly in Op::SendMsg.
        queue
            .push(
                Op::SendMsg {
                    fd: Fd::Raw(tx_sock.as_raw_fd()),
                    mem: raw_mem(&mut out_data),
                    control: raw_mem(&mut ctrl_room[..ctrl_len]),
                    to: Some(rx_addr),
                },
                4,
            )
            .unwrap();
        assert_eq!(wait_for(&mut queue, 4, &mut stash).result(), Ok(350));
        let cqe_b = wait_for(&mut queue, 2, &mut stash);
        let parsed_b = msg::parse_named(&bufs[cqe_b.buffer().unwrap() as usize]).unwrap();
        assert_eq!(parsed_b.payload, out_data.as_slice());
        let gro_cmsg_b = parsed_b
            .control
            .expect("expected UDP_GRO cmsg on explicit control");
        let gro_sz_b = i32::from_ne_bytes(gro_cmsg_b.data[..4].try_into().unwrap());
        assert_eq!(gro_sz_b, 120);

        per_backend.push((gro_sz_a, gro_sz_b));
        assert!(queue.cancel(recv_key));
        let _ = wait_for(&mut queue, 2, &mut stash);
    }
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0], per_backend[1]);
    }
}

#[test]
fn scm_rights_fd_passing_parity() {
    let mut per_backend = Vec::new();
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 16, ring_pages(4), 0) else {
            continue;
        };
        let (sock_tx, sock_rx) = make_unix_pair(SocketType::DGRAM, true);
        let (pipe_rx, pipe_tx) = make_pipe(true);
        rustix::io::write(&pipe_tx, b"passed-via-scm-rights").unwrap();

        let (group, bufs) = setup_provided_ring(&mut queue, 4, 512);
        let recv_key = queue
            .push(
                Op::RecvMsgMulti {
                    fd: Fd::Raw(sock_rx.as_raw_fd()),
                    group,
                    name: false,
                    control: CONTROL_ROOM as u32,
                },
                1,
            )
            .unwrap();
        queue.submit().unwrap();

        let fd_bytes = pipe_rx.as_raw_fd().to_ne_bytes();
        let mut ctrl_room = [0u8; CONTROL_ROOM];
        let ctrl_len = msg::encode(
            &mut ctrl_room,
            Control {
                level: libc::SOL_SOCKET,
                kind: libc::SCM_RIGHTS,
                data: &fd_bytes,
            },
        )
        .unwrap();
        let mut marker = *b"fd!";
        queue
            .push_control(
                Op::SendMsg {
                    fd: Fd::Raw(sock_tx.as_raw_fd()),
                    mem: raw_mem(&mut marker),
                    control: Mem::EMPTY,
                    to: None,
                },
                &ctrl_room[..ctrl_len],
                2,
            )
            .unwrap();

        let mut stash = Vec::new();
        assert_eq!(wait_for(&mut queue, 2, &mut stash).result(), Ok(3));
        let cqe = wait_for(&mut queue, 1, &mut stash);
        let parsed = msg::parse(&bufs[cqe.buffer().unwrap() as usize]).unwrap();
        assert_eq!(parsed.payload, b"fd!");
        let rights = parsed.control.expect("expected SCM_RIGHTS cmsg");
        assert_eq!(
            (rights.level, rights.kind),
            (libc::SOL_SOCKET, libc::SCM_RIGHTS)
        );
        let received_raw = RawFd::from_ne_bytes(rights.data[..4].try_into().unwrap());
        // SAFETY: kernel just passed ownership of received_raw via SCM_RIGHTS.
        let received_fd = unsafe { OwnedFd::from_raw_fd(received_raw) };

        let mut read_back = [0u8; 64];
        let got_len = rustix::io::read(&received_fd, &mut read_back).unwrap();
        per_backend.push(read_back[..got_len].to_vec());

        assert!(queue.cancel(recv_key));
        let _ = wait_for(&mut queue, 1, &mut stash);
    }
    for payload in &per_backend {
        assert_eq!(payload.as_slice(), b"passed-via-scm-rights");
    }
    if per_backend.len() == 2 {
        assert_eq!(per_backend[0], per_backend[1]);
    }
}

#[test]
fn msg_encode_first_controls_and_push_control_bounds() {
    // Encode two consecutive control messages and decode via msg::first and msg::controls.
    let mut room = [0u8; 128];
    let first_data = 42u32.to_ne_bytes();
    let second_data = [0x11u8, 0x22, 0x33, 0x44, 0x55];
    let used_a = msg::encode(
        &mut room,
        Control {
            level: libc::SOL_SOCKET,
            kind: 10,
            data: &first_data,
        },
    )
    .unwrap();
    let used_b = msg::encode(
        &mut room[used_a..],
        Control {
            level: libc::SOL_UDP,
            kind: 20,
            data: &second_data,
        },
    )
    .unwrap();
    let total = used_a + used_b;

    let head_ctrl = msg::first(&room[..total]).unwrap();
    assert_eq!(head_ctrl.level, libc::SOL_SOCKET);
    assert_eq!(head_ctrl.kind, 10);
    assert_eq!(head_ctrl.data, &first_data);

    let all: Vec<Control<'_>> = msg::controls(&room[..total]).collect();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], head_ctrl);
    assert_eq!(all[1].level, libc::SOL_UDP);
    assert_eq!(all[1].kind, 20);
    assert_eq!(all[1].data, &second_data);

    // Room too small for encode returns None.
    let mut tiny = [0u8; 8];
    assert!(
        msg::encode(
            &mut tiny,
            Control {
                level: 1,
                kind: 2,
                data: &first_data
            }
        )
        .is_none()
    );

    // Malformed/truncated control buffers stop cleanly without panicking.
    assert!(msg::first(&[]).is_none());
    assert!(msg::first(&[0u8; 4]).is_none());
    assert!(msg::first(&[0u8; 32]).is_none());
    assert_eq!(msg::controls(&room[..total - 5]).count(), 1);

    // push_control rejects control slices longer than CONTROL_ROOM on both backends.
    for want in WANTS {
        let Some(mut queue) = make_queue(want, 8, 0, 0) else {
            continue;
        };
        let oversized = [0u8; CONTROL_ROOM + 1];
        let err = queue.push_control(
            Op::SendMsg {
                fd: Fd::Raw(-1),
                mem: Mem::EMPTY,
                control: Mem::EMPTY,
                to: None,
            },
            &oversized,
            1,
        );
        assert!(matches!(
            err,
            Err(IoError::ControlTooLong { len, max }) if len == CONTROL_ROOM + 1 && max == CONTROL_ROOM
        ));
    }

    // Verify msg::parse clamps payload and rejects truncated headers.
    assert!(msg::parse(&[0u8; OUT_LEN - 1]).is_none());
    let mut plain = vec![0u8; HEAD + 4];
    msg::write_plain(&mut plain, 4);
    plain[HEAD..HEAD + 4].copy_from_slice(b"test");
    let parsed_plain = msg::parse(&plain).unwrap();
    assert_eq!(parsed_plain.payload, b"test");
    assert_eq!(parsed_plain.from, None);
    assert!(parsed_plain.control.is_none());
}
