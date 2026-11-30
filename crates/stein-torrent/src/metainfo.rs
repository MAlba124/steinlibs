//! The `.torrent` file, BEP 3, read in place.
//!
//! A [`Metainfo`] is a few numbers and slices over the file's bytes plus the
//! bencode node table, so it costs nothing to hold and the `info` dictionary
//! is hashed from the exact bytes on disk. File paths stay in the document
//! and are walked on demand, since a torrent of ten thousand files should not
//! cost ten thousand copies to open.

use core::fmt;

use stein_bencode::{BencodeError, Doc, Kind, Node, ROOT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetainfoError {
    Bencode(BencodeError),
    /// The root is not a dictionary.
    NotADict,
    /// No `info` dictionary.
    NoInfo,
    /// `info` without a `name` string.
    NoName,
    /// `piece length` missing, zero, or absurd.
    BadPieceLength,
    /// No `pieces` string, which a v2 only torrent lacks.
    NoPieces,
    /// `pieces` is not a whole number of SHA-1 digests.
    BadPieces,
    /// Neither `length` nor `files`, or a file entry without a length or a
    /// path.
    BadFiles,
    /// A length that is negative or sums past what fits.
    BadLength,
    /// The digest count does not match the total length.
    PieceCountMismatch,
    /// Nothing to download.
    Empty,
}

impl fmt::Display for MetainfoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bencode(e) => write!(f, "bencode: {e}"),
            Self::NotADict => f.write_str("root is not a dictionary"),
            Self::NoInfo => f.write_str("no info dictionary"),
            Self::NoName => f.write_str("info has no name"),
            Self::BadPieceLength => f.write_str("bad piece length"),
            Self::NoPieces => f.write_str("no v1 pieces, v2 only torrents are not supported"),
            Self::BadPieces => f.write_str("pieces is not a multiple of 20 bytes"),
            Self::BadFiles => f.write_str("neither length nor a usable files list"),
            Self::BadLength => f.write_str("a length is negative or too large"),
            Self::PieceCountMismatch => f.write_str("piece count does not match total length"),
            Self::Empty => f.write_str("torrent has no data"),
        }
    }
}

impl core::error::Error for MetainfoError {}

impl From<BencodeError> for MetainfoError {
    fn from(e: BencodeError) -> MetainfoError {
        MetainfoError::Bencode(e)
    }
}

/// Piece lengths above this are refused. The largest in the wild are 32
/// MiB; a gigabyte piece would make the assembly buffer a gigabyte.
pub const MAX_PIECE_LEN: u32 = 1 << 30;

#[derive(Clone, Copy)]
pub struct Metainfo<'a> {
    doc: Doc<'a>,
    info: u32,
    /// The `files` list, or `None` for a single file torrent.
    files: Option<u32>,
    announce_list: Option<u32>,
    pub name: &'a [u8],
    pub piece_len: u32,
    /// Twenty bytes per piece.
    pub pieces: &'a [u8],
    pub total_len: u64,
    pub info_hash: [u8; 20],
    /// The `info` dictionary as written, what [`Metainfo::info_hash`] is over.
    pub info_raw: &'a [u8],
    pub announce: Option<&'a [u8]>,
    pub private: bool,
}

/// How many nodes [`parse`] needs, to size the slice it takes.
pub fn count_nodes(src: &[u8]) -> Result<usize, MetainfoError> {
    Ok(stein_bencode::count(src)?)
}

pub fn parse<'a>(src: &'a [u8], nodes: &'a mut [Node]) -> Result<Metainfo<'a>, MetainfoError> {
    let doc = stein_bencode::parse(src, nodes)?;
    if doc.kind(ROOT) != Some(Kind::Dict) {
        return Err(MetainfoError::NotADict);
    }
    let info = doc
        .get_kind(ROOT, b"info", Kind::Dict)
        .ok_or(MetainfoError::NoInfo)?;
    let name = doc.get_bytes(info, b"name").ok_or(MetainfoError::NoName)?;
    let piece_len = doc
        .get_int(info, b"piece length")
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0 && v <= MAX_PIECE_LEN)
        .ok_or(MetainfoError::BadPieceLength)?;
    let pieces = doc
        .get_bytes(info, b"pieces")
        .ok_or(MetainfoError::NoPieces)?;
    if pieces.len() % 20 != 0 {
        return Err(MetainfoError::BadPieces);
    }
    let (files, total_len) = lengths(&doc, info)?;
    if total_len == 0 {
        return Err(MetainfoError::Empty);
    }
    let count = total_len.div_ceil(u64::from(piece_len));
    if count != (pieces.len() / 20) as u64 || count > u64::from(u32::MAX) {
        return Err(MetainfoError::PieceCountMismatch);
    }
    let info_raw = doc.raw(info);
    Ok(Metainfo {
        doc,
        info,
        files,
        announce_list: doc.get_kind(ROOT, b"announce-list", Kind::List),
        name,
        piece_len,
        pieces,
        total_len,
        info_hash: stein_hash::sha1(info_raw),
        info_raw,
        announce: doc.get_bytes(ROOT, b"announce"),
        private: doc.get_int(info, b"private") == Some(1),
    })
}

/// The `files` list and the total, or the single `length`.
fn lengths(doc: &Doc, info: u32) -> Result<(Option<u32>, u64), MetainfoError> {
    if let Some(len) = doc.get_int(info, b"length") {
        let len = u64::try_from(len).map_err(|_| MetainfoError::BadLength)?;
        return Ok((None, len));
    }
    let files = doc
        .get_kind(info, b"files", Kind::List)
        .ok_or(MetainfoError::BadFiles)?;
    let mut total = 0u64;
    for f in doc.children(files) {
        let len = file_len(doc, f)?;
        total = total.checked_add(len).ok_or(MetainfoError::BadLength)?;
    }
    Ok((Some(files), total))
}

fn file_len(doc: &Doc, f: u32) -> Result<u64, MetainfoError> {
    if doc.kind(f) != Some(Kind::Dict) || doc.get_kind(f, b"path", Kind::List).is_none() {
        return Err(MetainfoError::BadFiles);
    }
    let len = doc.get_int(f, b"length").ok_or(MetainfoError::BadFiles)?;
    u64::try_from(len).map_err(|_| MetainfoError::BadLength)
}

/// One file of the torrent, at `offset` in the piece stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File {
    pub length: u64,
    pub offset: u64,
    /// The `path` list node, or `u32::MAX` for a single file torrent whose
    /// only path is the name.
    path: u32,
}

impl<'a> Metainfo<'a> {
    pub fn doc(&self) -> &Doc<'a> {
        &self.doc
    }

    /// The `info` node, for keys this crate does not read.
    pub fn info(&self) -> u32 {
        self.info
    }

    pub fn piece_count(&self) -> u32 {
        (self.pieces.len() / 20) as u32
    }

    /// Bytes in piece `i`, which is only shorter for the last one.
    pub fn piece_size(&self, i: u32) -> u32 {
        piece_size(self.total_len, self.piece_len, i)
    }

    pub fn piece_hash(&self, i: u32) -> Option<&'a [u8; 20]> {
        let at = i as usize * 20;
        self.pieces.get(at..at + 20)?.try_into().ok()
    }

    pub fn is_multi_file(&self) -> bool {
        self.files.is_some()
    }

    pub fn files(&self) -> Files<'a> {
        Files {
            doc: self.doc,
            list: self.files.map(|l| self.doc.children(l)),
            single: Some(self.total_len),
            offset: 0,
        }
    }

    /// The path components of a file, top directory first. A single file
    /// torrent yields its name once.
    pub fn path(&self, f: File) -> Path<'a> {
        Path {
            doc: self.doc,
            list: (f.path != u32::MAX).then(|| self.doc.children(f.path)),
            name: (f.path == u32::MAX).then_some(self.name),
        }
    }

    /// Every tracker URL, `announce-list` tiers flattened in order, or the
    /// lone `announce`. Tier structure is dropped since the client tries
    /// them all anyway.
    pub fn trackers(&self) -> Trackers<'a> {
        Trackers {
            doc: self.doc,
            tiers: self.announce_list.map(|l| self.doc.children(l)),
            tier: None,
            announce: self
                .announce_list
                .is_none()
                .then_some(self.announce)
                .flatten(),
        }
    }
}

/// Bytes in piece `i` of a `total` byte torrent cut into `piece_len` pieces.
pub fn piece_size(total: u64, piece_len: u32, i: u32) -> u32 {
    let start = u64::from(i) * u64::from(piece_len);
    let left = total.saturating_sub(start);
    left.min(u64::from(piece_len)) as u32
}

pub struct Files<'a> {
    doc: Doc<'a>,
    list: Option<stein_bencode::Children<'a>>,
    single: Option<u64>,
    offset: u64,
}

impl Iterator for Files<'_> {
    type Item = File;

    fn next(&mut self) -> Option<File> {
        let Some(list) = self.list.as_mut() else {
            let length = self.single.take()?;
            return Some(File {
                length,
                offset: 0,
                path: u32::MAX,
            });
        };
        let f = list.next()?;
        // Validated at parse, so a miss here is a slot past the end.
        let length = self.doc.get_int(f, b"length").unwrap_or(0) as u64;
        let path = self.doc.get(f, b"path").unwrap_or(u32::MAX);
        let offset = self.offset;
        self.offset += length;
        Some(File {
            length,
            offset,
            path,
        })
    }
}

pub struct Path<'a> {
    doc: Doc<'a>,
    list: Option<stein_bencode::Children<'a>>,
    name: Option<&'a [u8]>,
}

impl<'a> Iterator for Path<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        match self.list.as_mut() {
            Some(list) => self.doc.bytes(list.next()?),
            None => self.name.take(),
        }
    }
}

pub struct Trackers<'a> {
    doc: Doc<'a>,
    tiers: Option<stein_bencode::Children<'a>>,
    tier: Option<stein_bencode::Children<'a>>,
    announce: Option<&'a [u8]>,
}

impl<'a> Iterator for Trackers<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if let Some(a) = self.announce.take() {
            return Some(a);
        }
        loop {
            if let Some(url) = self.tier.as_mut().and_then(|t| t.next()) {
                match self.doc.bytes(url) {
                    Some(b) => return Some(b),
                    None => continue,
                }
            }
            let next = self.tiers.as_mut()?.next()?;
            self.tier = Some(self.doc.children(next));
        }
    }
}

#[cfg(test)]
mod tests;
