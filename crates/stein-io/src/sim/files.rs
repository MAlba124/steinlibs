//! Files of the fake kernel, byte stores under flat names, and the calls that end at once.

use super::kernel::{Kernel, NONE, Object, Owner, Span};
use super::mix::Knob;

/// A file or directory. One without a name is unlinked and lives by its descriptors.
pub(super) struct Node {
    pub(super) name: Option<Vec<u8>>,
    pub(super) dir: bool,
    pub(super) bytes: Vec<u8>,
    /// Was cut or punched since, so a finished write need not still be there.
    pub(super) cut: bool,
    /// Holds messages an append put there.
    pub(super) appended: bool,
}

/// Largest file, a write past it is `ENOSPC`.
const MOST_BYTES: u64 = 1 << 16;

/// The byte every write of the program puts at `at` of `node`, never the zero of a hole.
pub(super) fn file_byte(node: u32, at: u64) -> u8 {
    let word = super::rng::scramble((u64::from(node) << 48) ^ (at / 8));
    word.to_le_bytes()[(at % 8) as usize] | 1
}

impl Kernel {
    pub(super) fn add_node(&mut self, name: &[u8], dir: bool, len: u32) -> u32 {
        let node = self.nodes.len() as u32;
        self.nodes.push(Node {
            name: Some(name.to_vec()),
            dir,
            bytes: (0..u64::from(len)).map(|at| file_byte(node, at)).collect(),
            cut: false,
            appended: false,
        });
        node
    }

    pub(super) fn find_node(&self, name: &[u8]) -> Option<u32> {
        let same = |node: &Node| node.name.as_deref() == Some(name);
        self.nodes.iter().position(same).map(|at| at as u32)
    }

    /// A path as the kernel copies it in.
    pub(super) fn path_in(&mut self, at: usize, what: &str) -> Vec<u8> {
        let mut len = 0;
        // SAFETY: the caller of the operation vouched for a NUL terminated path.
        while unsafe { *((at + len) as *const u8) } != 0 {
            len += 1;
        }
        self.copy_in(Span { at, len: len + 1 }, what);
        // SAFETY: read just above.
        unsafe { core::slice::from_raw_parts(at as *const u8, len) }.to_vec()
    }

    pub(super) fn open_path(&mut self, name: &[u8], flags: i32) -> i32 {
        if self.strikes(Knob::io_error) {
            return match self.rng.below(3) {
                0 => -libc::EMFILE,
                1 => -libc::EACCES,
                _ => -libc::ENFILE,
            };
        }
        let node = match self.find_node(name) {
            Some(_) if flags & libc::O_EXCL != 0 => return -libc::EEXIST,
            Some(node) => node,
            None if flags & libc::O_CREAT != 0 => self.add_node(name, false, 0),
            None => return -libc::ENOENT,
        };
        let writes = flags & libc::O_ACCMODE != libc::O_RDONLY;
        if self.nodes[node as usize].dir {
            if writes {
                return -libc::EISDIR;
            }
            return self.open(Object::Dir, false, Owner::Crate);
        }
        let append = flags & libc::O_APPEND != 0;
        self.open(Object::File { node, append }, false, Owner::Crate)
    }

    pub(super) fn rename_path(&mut self, from: &[u8], to: &[u8]) -> i32 {
        let Some(node) = self.find_node(from) else {
            return -libc::ENOENT;
        };
        if from == to {
            return 0;
        }
        if let Some(old) = self.find_node(to) {
            if self.nodes[old as usize].dir != self.nodes[node as usize].dir {
                return -libc::EISDIR;
            }
            self.nodes[old as usize].name = None;
        }
        self.nodes[node as usize].name = Some(to.to_vec());
        0
    }

    pub(super) fn unlink_path(&mut self, name: &[u8], rmdir: bool) -> i32 {
        match self.find_node(name) {
            None => -libc::ENOENT,
            Some(node) if self.nodes[node as usize].dir && !rmdir => -libc::EISDIR,
            Some(node) if !self.nodes[node as usize].dir && rmdir => -libc::ENOTDIR,
            Some(node) => {
                self.nodes[node as usize].name = None;
                0
            }
        }
    }

    pub(super) fn make_dir(&mut self, name: &[u8]) -> i32 {
        if self.find_node(name).is_some() {
            return -libc::EEXIST;
        }
        self.add_node(name, true, 0);
        0
    }

    /// A `struct statx` of a node, or of what a descriptor names.
    pub(super) fn stat_node(&self, node: Option<u32>) -> libc::statx {
        // SAFETY: integers, all zeros is a value.
        let mut out: libc::statx = unsafe { core::mem::zeroed() };
        out.stx_mask = crate::queue::STATX_MASK;
        out.stx_mode = libc::S_IFSOCK as u16 | 0o600;
        if let Some(index) = node {
            let node = &self.nodes[index as usize];
            let kind = if node.dir {
                libc::S_IFDIR
            } else {
                libc::S_IFREG
            };
            out.stx_mode = kind as u16 | 0o644;
            out.stx_size = node.bytes.len() as u64;
            out.stx_ino = u64::from(index) + 1;
        }
        out
    }

    /// `statx` into the program's memory.
    pub(super) fn stat_into(&mut self, dir: i32, name: &[u8], out: usize, what: &str) -> i32 {
        let node = if name.is_empty() {
            match self.object_of(dir) {
                Some(Object::File { node, .. }) => Some(node),
                Some(_) => None,
                None => return -libc::EBADF,
            }
        } else {
            match self.find_node(name) {
                Some(node) => Some(node),
                None => return -libc::ENOENT,
            }
        };
        let stat = self.stat_node(node);
        // SAFETY: a statx is plain integers without padding that matters.
        let bytes = unsafe {
            core::slice::from_raw_parts((&raw const stat).cast::<u8>(), size_of::<libc::statx>())
        };
        self.copy_out(out, bytes, what);
        0
    }

    /// Cut a transfer short, as a signal or a full disk may.
    fn shortened(&mut self, len: usize) -> usize {
        match len > 1 && self.strikes(Knob::short_io) {
            true => self.rng.between(1, len as u32 - 1) as usize,
            false => len,
        }
    }

    /// `read`, `pread` or a receive by another name. Never waits. `at` below zero is the
    /// position.
    pub(super) fn read(&mut self, desc: u32, at: i64, into: Span, what: &str) -> i32 {
        match self.object(desc) {
            Object::Stream(_) | Object::Dgram(_) if at > 0 => -libc::ESPIPE,
            Object::Stream(_) | Object::Dgram(_) => self.receive(desc, into, what).res,
            Object::PipeRead(pipe) => self.read_pipe(pipe, into, what),
            Object::Event => {
                let count = core::mem::take(&mut self.descs[desc as usize].word);
                if count == 0 {
                    return -libc::EAGAIN;
                }
                self.copy_out(into.at, &count.to_ne_bytes(), what);
                8
            }
            Object::Timer => {
                let due = self.descs[desc as usize].word;
                if due == 0 || due > self.now {
                    return -libc::EAGAIN;
                }
                self.descs[desc as usize].word = 0;
                self.copy_out(into.at, &1u64.to_ne_bytes(), what);
                8
            }
            Object::File { node, .. } => self.read_file(desc, node, at, into, what),
            Object::Dir => -libc::EISDIR,
            _ => -libc::EINVAL,
        }
    }

    fn read_file(&mut self, desc: u32, node: u32, at: i64, into: Span, what: &str) -> i32 {
        if self.strikes(Knob::io_error) {
            return -libc::EIO;
        }
        let position = self.descs[desc as usize].word;
        let start = u64::try_from(at).unwrap_or(position);
        let size = self.nodes[node as usize].bytes.len() as u64;
        let count = size.saturating_sub(start).min(into.len as u64) as usize;
        let count = self.shortened(count);
        let from = start.min(size) as usize;
        let bytes = self.nodes[node as usize].bytes[from..from + count].to_vec();
        self.copy_out(into.at, &bytes, what);
        if at < 0 {
            self.descs[desc as usize].word += count as u64;
        }
        count as i32
    }

    pub(super) fn write(&mut self, desc: u32, at: i64, from: Span, what: &str) -> i32 {
        match self.object(desc) {
            Object::Stream(_) | Object::Dgram(_) if at > 0 => -libc::ESPIPE,
            Object::Stream(_) | Object::Dgram(_) => self.transmit(desc, from, None, what),
            Object::PipeWrite(pipe) => {
                let bytes = self.copy_in(from, what);
                self.write_pipe(pipe, &bytes)
            }
            Object::Event => {
                let bytes = self.copy_in(from, what);
                let Some(add) = bytes.first_chunk::<8>() else {
                    return -libc::EINVAL;
                };
                self.descs[desc as usize].word += u64::from_ne_bytes(*add);
                self.wake_desc(desc);
                8
            }
            Object::File { node, .. } => {
                let bytes = self.copy_in(from, what);
                self.write_file(desc, node, at, &bytes)
            }
            _ => -libc::EINVAL,
        }
    }

    pub(super) fn write_file(&mut self, desc: u32, node: u32, at: i64, bytes: &[u8]) -> i32 {
        if self.strikes(Knob::io_error) {
            return -libc::EIO;
        }
        let size = self.nodes[node as usize].bytes.len();
        let start = match self.object(desc) {
            Object::File { append: true, .. } => size as u64,
            _ => u64::try_from(at).unwrap_or(self.descs[desc as usize].word),
        };
        if start + bytes.len() as u64 > MOST_BYTES {
            return -libc::ENOSPC;
        }
        let count = self.shortened(bytes.len());
        let (start, end) = (start as usize, start as usize + count);
        let appends = matches!(self.object(desc), Object::File { append: true, .. });
        self.nodes[node as usize].appended |= appends;
        let store = &mut self.nodes[node as usize].bytes;
        if store.len() < end {
            store.resize(end, 0);
        }
        store[start..end].copy_from_slice(&bytes[..count]);
        if at < 0 {
            self.descs[desc as usize].word = end as u64;
        }
        count as i32
    }

    /// `fallocate` or `ftruncate` to an exact length.
    pub(super) fn resize(&mut self, desc: u32, len: u64, exact: bool) -> i32 {
        let Object::File { node, .. } = self.object(desc) else {
            return -libc::EINVAL;
        };
        if len > MOST_BYTES {
            return -libc::EFBIG;
        }
        let node = &mut self.nodes[node as usize];
        let len = len as usize;
        if exact || node.bytes.len() < len {
            node.cut |= len < node.bytes.len();
            node.bytes.resize(len, 0);
        }
        0
    }

    /// `fsync` and its like.
    pub(super) fn sync(&mut self, desc: u32) -> i32 {
        match self.object(desc) {
            Object::File { .. } | Object::Dir if self.strikes(Knob::io_error) => -libc::EIO,
            Object::File { .. } | Object::Dir => 0,
            _ => -libc::EINVAL,
        }
    }

    /// Move bytes from a file, a pipe or a stream to one of them, a pipe on one side.
    pub(super) fn splice(&mut self, from: u32, at: i64, to: u32, len: u32) -> i32 {
        let (source, target) = (self.object(from), self.object(to));
        let piped = matches!(source, Object::PipeRead(_)) || matches!(target, Object::PipeWrite(_));
        if !piped || from == NONE || to == NONE {
            return -libc::EINVAL;
        }
        let room = match target {
            Object::PipeWrite(pipe) => {
                let pipe = &self.pipes[pipe as usize];
                if !pipe.readable_end {
                    return -libc::EPIPE;
                }
                // A pipe of one page has one slot, and a splice never adds to a page there.
                match pipe.bytes.is_empty() {
                    true => pipe.room,
                    false => 0,
                }
            }
            Object::Stream(stream) if self.streams[stream as usize].dead => return -libc::EPIPE,
            Object::Stream(stream) => {
                let stream = &mut self.streams[stream as usize];
                stream.wants_room |= stream.free() < len as usize;
                stream.free()
            }
            Object::File { .. } => len as usize,
            _ => return -libc::EINVAL,
        };
        let most = room.min(len as usize);
        if most == 0 {
            return -libc::EAGAIN;
        }
        let mut bytes = vec![0u8; most];
        let into = Span {
            at: bytes.as_mut_ptr() as usize,
            len: most,
        };
        let got = self.read(from, at, into, "splice");
        if got <= 0 {
            return got;
        }
        bytes.truncate(got as usize);
        match target {
            Object::PipeWrite(pipe) => self.write_pipe(pipe, &bytes),
            Object::Stream(stream) => self.transmit_stream(stream, &bytes),
            Object::File { node, .. } => self.write_file(to, node, -1, &bytes),
            _ => -libc::EINVAL,
        }
    }
}
