//! Syscall-free pure tests intended for Miri and normal test runs under both
//! default features and `--no-default-features`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use core::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use stein_io::msg::{
    self, CMSG_ALIGN, CMSG_HDR, CONTROL_ROOM, Control, HEAD, HEAD_NAMED, NAME_ROOM, OUT_LEN,
};
use stein_io::queue::{self, Cqe, F_BUFFER, F_MORE, F_POSTED, Key, Mem, STATX_LEN, Statx};

fn write_sockaddr_v4(out: &mut [u8], ip: [u8; 4], port: u16) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    out[0..2].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
    #[cfg(target_vendor = "apple")]
    {
        out[0] = 16;
        out[1] = libc::AF_INET as u8;
    }
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&ip);
}

fn write_sockaddr_v6(out: &mut [u8], ip: [u8; 16], port: u16, flow: u32, scope: u32) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    out[0..2].copy_from_slice(&(libc::AF_INET6 as u16).to_ne_bytes());
    #[cfg(target_vendor = "apple")]
    {
        out[0] = 28;
        out[1] = libc::AF_INET6 as u8;
    }
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&flow.to_be_bytes());
    out[8..24].copy_from_slice(&ip);
    out[24..28].copy_from_slice(&scope.to_ne_bytes());
}

#[test]
fn queue_addr_of_ipv4_and_ipv6_aligned_and_unaligned() {
    let mut backing = [0u8; 64];
    let ip4 = [127, 0, 0, 1];
    let port4 = 8080;
    for offset in [0usize, 1, 2, 3, 5, 7] {
        backing.fill(0);
        let slice = &mut backing[offset..offset + 16];
        write_sockaddr_v4(slice, ip4, port4);
        assert_eq!(
            queue::addr_of(&slice[..8]),
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(ip4),
                port4
            )))
        );
        assert_eq!(
            queue::addr_of(slice),
            Some(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(ip4),
                port4
            )))
        );
    }

    let ip6 = [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let port6 = 443;
    let flow = 0x0012_3456;
    let scope = 7;
    for offset in [0usize, 1, 3, 5, 7] {
        backing.fill(0);
        let slice = &mut backing[offset..offset + 28];
        write_sockaddr_v6(slice, ip6, port6, flow, scope);
        assert_eq!(
            queue::addr_of(slice),
            Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(ip6),
                port6,
                flow,
                scope
            )))
        );
    }
}

#[test]
fn queue_addr_of_rejects_truncated_and_unknown_families() {
    assert_eq!(queue::addr_of(&[]), None);
    assert_eq!(queue::addr_of(&[0]), None);

    let mut buf4 = [0u8; 8];
    write_sockaddr_v4(&mut buf4, [10, 0, 0, 1], 53);
    for short in 0..8 {
        assert_eq!(queue::addr_of(&buf4[..short]), None);
    }

    let mut buf6 = [0u8; 28];
    write_sockaddr_v6(&mut buf6, [0; 16], 53, 0, 0);
    for short in 0..28 {
        assert_eq!(queue::addr_of(&buf6[..short]), None);
    }

    let mut unix = [0u8; 32];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unix[0..2].copy_from_slice(&(libc::AF_UNIX as u16).to_ne_bytes());
    #[cfg(target_vendor = "apple")]
    {
        unix[0] = 16;
        unix[1] = libc::AF_UNIX as u8;
    }
    assert_eq!(queue::addr_of(&unix), None);

    let unknown = [0xffu8; 32];
    assert_eq!(queue::addr_of(&unknown), None);
}

#[test]
fn queue_statx_of_aligned_unaligned_and_truncated() {
    let statx_size = size_of::<Statx>();
    assert!(statx_size <= STATX_LEN);

    for short in [0usize, 1, 16, statx_size - 1] {
        let buf = vec![0u8; short];
        assert!(queue::statx_of(&buf).is_none());
    }

    let mut backing = vec![0u8; STATX_LEN + 16];
    for offset in [0usize, 1, 2, 3, 5, 7] {
        backing.fill(0);
        let slice = &mut backing[offset..offset + STATX_LEN];
        slice[0..4].copy_from_slice(&queue::STATX_MASK.to_ne_bytes());
        slice[28..30].copy_from_slice(&0o100644u16.to_ne_bytes());
        slice[32..40].copy_from_slice(&0x1122_3344_5566_7788u64.to_ne_bytes());
        slice[40..48].copy_from_slice(&4096u64.to_ne_bytes());
        slice[112..120].copy_from_slice(&(-7i64).to_ne_bytes());
        slice[120..124].copy_from_slice(&500_000u32.to_ne_bytes());
        slice[144..152].copy_from_slice(&77u64.to_ne_bytes());

        let parsed = queue::statx_of(&slice[..statx_size]).expect("statx");
        assert_eq!(parsed.stx_mask, queue::STATX_MASK);
        assert_eq!(parsed.stx_mode, 0o100644);
        assert_eq!(parsed.stx_ino, 0x1122_3344_5566_7788);
        assert_eq!(parsed.stx_size, 4096);
        assert_eq!(parsed.stx_mtime.tv_sec, -7);
        assert_eq!(parsed.stx_mtime.tv_nsec, 500_000);
        assert_eq!(parsed.stx_mnt_id, 77);
    }
}

#[test]
fn queue_value_types_and_mem_provenance() {
    let mut storage = [10u8, 20, 30, 40, 50, 60, 70, 80];
    // SAFETY: slice stays alive across the Mem checks below.
    let mem = unsafe { Mem::raw(storage.as_mut_ptr(), storage.len()) };
    assert_eq!(mem.len(), 8);
    assert!(!mem.is_empty());
    assert_eq!(mem.fixed(), None);

    let sub = mem.part(2, 4);
    assert_eq!(sub.len(), 4);
    // SAFETY: sub points to storage[2..6] with valid provenance.
    let first_byte = unsafe { sub.ptr().read() };
    assert_eq!(first_byte, 30);

    let clamped = mem.part(100, 50);
    assert!(clamped.is_empty());
    assert!(Mem::EMPTY.is_empty());

    let key = Key((7u64 << 32) | 42u64);
    assert_eq!(key.slot(), 42);
    assert_eq!(key.generation(), 7);

    let mut cqe = Cqe::EMPTY;
    assert!(!cqe.more());
    assert_eq!(cqe.buffer(), None);
    assert!(!cqe.is_posted());
    assert_eq!(cqe.result(), Ok(0));

    cqe.res = 17;
    cqe.flags = F_MORE | F_BUFFER | (5u32 << 16) | F_POSTED;
    assert!(cqe.more());
    assert_eq!(cqe.buffer(), Some(5));
    assert!(cqe.is_posted());
    assert_eq!(cqe.result(), Ok(17));

    cqe.res = -libc::EAGAIN;
    assert_eq!(cqe.result(), Err(stein_io::Errno::AGAIN));

    cqe.res = i32::MIN;
    assert_eq!(cqe.result(), Err(stein_io::Errno::IO));

    assert_eq!(queue::ring_pages(0), 0);
    assert_eq!(queue::ring_pages(1), 1);
    assert_eq!(queue::ring_pages(256), 1);
    assert_eq!(queue::ring_pages(257), 2);
    assert_eq!(queue::ring_pages(usize::MAX), usize::MAX / 256 + 1);
}

#[test]
fn msg_encode_parse_and_controls_pure() {
    let mut room = [0u8; CONTROL_ROOM];
    let first_ctrl = Control {
        level: libc::SOL_SOCKET,
        kind: libc::SCM_RIGHTS,
        data: &[1, 2, 3, 4],
    };
    let second_ctrl = Control {
        level: libc::SOL_SOCKET,
        kind: 99,
        data: &[9, 8, 7],
    };
    let first_used = msg::encode(&mut room, first_ctrl).expect("encode first");
    assert_eq!(first_used % CMSG_ALIGN, 0);
    let second_used = msg::encode(&mut room[first_used..], second_ctrl).expect("encode second");
    let total_ctrl = first_used + second_used;

    assert_eq!(msg::first(&room[..total_ctrl]), Some(first_ctrl));
    let all: Vec<_> = msg::controls(&room[..total_ctrl]).collect();
    assert_eq!(all, vec![first_ctrl, second_ctrl]);

    // Too small to hold header or data.
    let mut tiny = [0u8; CMSG_HDR - 1];
    assert!(msg::encode(&mut tiny, first_ctrl).is_none());
    assert!(msg::first(&tiny).is_none());

    // Plain unnamed message with controls and payload.
    let payload = b"hello world";
    let mut packet = vec![0u8; HEAD + payload.len()];
    packet[4..8].copy_from_slice(&(total_ctrl as u32).to_ne_bytes());
    packet[8..12].copy_from_slice(&(payload.len() as u32).to_ne_bytes());
    packet[12..16].copy_from_slice(&0x12u32.to_ne_bytes());
    packet[OUT_LEN..OUT_LEN + total_ctrl].copy_from_slice(&room[..total_ctrl]);
    packet[HEAD..].copy_from_slice(payload);

    let parsed = msg::parse(&packet).expect("parse");
    assert_eq!(parsed.payload, payload);
    assert_eq!(parsed.control, Some(first_ctrl));
    assert_eq!(
        parsed.controls.collect::<Vec<_>>(),
        vec![first_ctrl, second_ctrl]
    );
    assert_eq!(parsed.from, None);
    assert_eq!(parsed.flags, 0x12);
    assert_eq!(msg::payload_len(&packet), Some(payload.len() as u32));

    // Named message with IPv4 sender at an unaligned outer offset.
    let mut named_backing = vec![0u8; HEAD_NAMED + 6 + 3];
    let named = &mut named_backing[3..];
    named[0..4].copy_from_slice(&16u32.to_ne_bytes());
    named[4..8].copy_from_slice(&(first_used as u32).to_ne_bytes());
    named[8..12].copy_from_slice(&999u32.to_ne_bytes());
    write_sockaddr_v4(
        &mut named[OUT_LEN..OUT_LEN + NAME_ROOM],
        [192, 0, 2, 1],
        9000,
    );
    named[OUT_LEN + NAME_ROOM..OUT_LEN + NAME_ROOM + first_used]
        .copy_from_slice(&room[..first_used]);
    named[HEAD_NAMED..].copy_from_slice(b"abcdef");

    let parsed_named = msg::parse_named(named).expect("parse named");
    assert_eq!(parsed_named.payload, b"abcdef");
    assert_eq!(
        parsed_named.from,
        Some(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(192, 0, 2, 1),
            9000
        )))
    );
    assert_eq!(parsed_named.control, Some(first_ctrl));

    let mut plain = [0xffu8; HEAD + 4];
    msg::write_plain(&mut plain, 4);
    assert_eq!(msg::payload_len_at(&plain, HEAD), Some(4));
    assert_eq!(msg::parse(&plain).expect("plain").payload, &[0xff; 4]);
    assert!(msg::parse(&plain[..HEAD - 1]).is_none());
}

#[cfg(feature = "driver")]
mod driver_pure {
    use rustix::fs::FileType;
    use rustix::net::{SocketAddrAny, SocketAddrUnix};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    use stein_io::dir::{self, PACK_HEAD};
    use stein_io::file::{self, FileMeta, META_LEN};
    use stein_io::net::{self, Started, UnixAddr};
    use stein_io::queue::{self, STATX_LEN};

    fn push_packed(out: &mut Vec<u8>, code: u8, name: &[u8]) {
        out.extend_from_slice(&(name.len() as u16).to_ne_bytes());
        out.push(code);
        out.extend_from_slice(name);
    }

    #[test]
    fn dir_entries_valid_all_types_and_unaligned() {
        let cases = [
            (0u8, FileType::Unknown, b"unknown".as_slice()),
            (1, FileType::Fifo, b"fifo"),
            (2, FileType::CharacterDevice, b"char"),
            (4, FileType::Directory, b"dir"),
            (6, FileType::BlockDevice, b"block"),
            (8, FileType::RegularFile, b"file"),
            (10, FileType::Symlink, b"link"),
            (12, FileType::Socket, b"sock"),
            (255, FileType::Unknown, b"mystery"),
            (3, FileType::Unknown, b"other"),
        ];
        let mut backing = vec![0xaa];
        for (code, _, name) in cases {
            push_packed(&mut backing, code, name);
        }
        let slice = &backing[1..];
        let parsed: Vec<(Vec<u8>, FileType)> = dir::entries(slice)
            .map(|entry| (entry.name.to_vec(), entry.kind))
            .collect();
        let expected: Vec<(Vec<u8>, FileType)> = cases
            .into_iter()
            .map(|(_, kind, name)| (name.to_vec(), kind))
            .collect();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn dir_entries_edge_cases_and_truncation() {
        assert!(dir::entries(&[]).next().is_none());
        assert!(dir::entries(&[1]).next().is_none());
        assert!(dir::entries(&[1, 0]).next().is_none());

        // Zero-length names must advance and not loop forever.
        let mut zeros = Vec::new();
        push_packed(&mut zeros, 8, b"");
        push_packed(&mut zeros, 4, b"ok");
        push_packed(&mut zeros, 0, b"");
        let parsed: Vec<(Vec<u8>, FileType)> = dir::entries(&zeros)
            .map(|entry| (entry.name.to_vec(), entry.kind))
            .collect();
        assert_eq!(
            parsed,
            vec![
                (Vec::new(), FileType::RegularFile),
                (b"ok".to_vec(), FileType::Directory),
                (Vec::new(), FileType::Unknown),
            ]
        );

        // Truncated name after a valid entry stops at the partial entry.
        let mut partial = Vec::new();
        push_packed(&mut partial, 8, b"first");
        partial.extend_from_slice(&10u16.to_ne_bytes());
        partial.push(4);
        partial.extend_from_slice(b"short");
        let mut iter = dir::entries(&partial);
        let first = iter.next().expect("first");
        assert_eq!(first.name, b"first");
        assert_eq!(first.kind, FileType::RegularFile);
        assert!(iter.next().is_none());
        assert!(iter.next().is_none());

        // Max u16 length truncated returns None cleanly.
        let mut huge_truncated = Vec::new();
        huge_truncated.extend_from_slice(&u16::MAX.to_ne_bytes());
        huge_truncated.push(8);
        huge_truncated.extend_from_slice(b"abc");
        assert!(dir::entries(&huge_truncated).next().is_none());

        // Full max u16 length parses cleanly.
        let max_len = usize::from(u16::MAX);
        let mut huge_full = Vec::with_capacity(PACK_HEAD + max_len);
        huge_full.extend_from_slice(&u16::MAX.to_ne_bytes());
        huge_full.push(8);
        huge_full.resize(PACK_HEAD + max_len, b'x');
        let mut huge_iter = dir::entries(&huge_full);
        let entry = huge_iter.next().expect("max entry");
        assert_eq!(entry.name.len(), max_len);
        assert_eq!(entry.kind, FileType::RegularFile);
        assert!(huge_iter.next().is_none());
    }

    #[test]
    fn file_meta_encode_serialize_and_unaligned_reads() {
        let mut sample = FileMeta::default();
        sample.mode = 0o100751;
        sample.size = u64::MAX - 7;
        sample.mtime_sec = -1_000_000;
        sample.mtime_nsec = 999_999_999;
        sample.ino = 0xfedc_ba98_7654_3210;
        sample.dev = 0x0102;
        sample.mnt_id = Some(4242);

        let mut backing = vec![0xbbu8; STATX_LEN + 16];
        for offset in [0usize, 1, 3, 7] {
            backing.fill(0xbb);
            let slice = &mut backing[offset..offset + STATX_LEN];
            file::encode(&sample, slice);
            assert_eq!(file::meta(slice), Some(sample));
            // Bytes past META_LEN are untouched by encode.
            assert!(slice[META_LEN as usize..].iter().all(|byte| *byte == 0xbb));

            // Round-trip through Statx via statx_of + from_statx + serialize.
            let statx = queue::statx_of(slice).expect("statx");
            assert_eq!(file::from_statx(&statx), sample);
            let mut copy = vec![0xccu8; META_LEN as usize + 5];
            file::serialize(&statx, &mut copy);
            assert_eq!(file::meta(&copy), Some(sample));
            assert_eq!(&copy[META_LEN as usize..], &[0xcc; 5]);
        }

        let mut no_mount = sample;
        no_mount.mnt_id = None;
        let mut compact = [0xffu8; META_LEN as usize];
        file::encode(&no_mount, &mut compact);
        assert_eq!(file::meta(&compact), Some(no_mount));

        for short in [0usize, 1, 28, META_LEN as usize - 1] {
            assert!(file::meta(&compact[..short]).is_none());
        }
    }

    #[test]
    fn file_meta_mode_helpers() {
        let checks = [
            (0o010600u16, FileType::Fifo, false, false, false),
            (0o020660, FileType::CharacterDevice, false, false, false),
            (0o040755, FileType::Directory, false, true, true),
            (0o060600, FileType::BlockDevice, false, false, false),
            (0o100644, FileType::RegularFile, true, false, false),
            (0o100001, FileType::RegularFile, true, false, true),
            (0o120777, FileType::Symlink, false, false, true),
            (0o140700, FileType::Socket, false, false, true),
        ];
        for (mode, kind, is_reg, is_dir, is_exec) in checks {
            let mut info = FileMeta::default();
            info.mode = mode;
            assert_eq!(info.file_type(), kind);
            assert_eq!(info.is_regular(), is_reg);
            assert_eq!(info.is_dir(), is_dir);
            assert_eq!(info.is_executable(), is_exec);
        }
    }

    #[test]
    fn net_pure_helpers() {
        assert_eq!(net::to_socket_addr(None), None);

        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        assert_eq!(net::to_socket_addr(Some(SocketAddrAny::from(v4))), Some(v4));

        let v6 = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 9090, 0, 0));
        assert_eq!(net::to_socket_addr(Some(SocketAddrAny::from(v6))), Some(v6));

        let unix = SocketAddrUnix::new(b"/tmp/stein-io-pure-test".as_slice()).expect("unix addr");
        assert_eq!(net::to_socket_addr(Some(SocketAddrAny::from(unix))), None);

        assert_eq!(UnixAddr::Path(b"/a"), UnixAddr::Path(b"/a"));
        assert_eq!(UnixAddr::Abstract(b"name"), UnixAddr::Abstract(b"name"));
        assert_eq!(Started::Pending, Started::Pending);
    }
}
