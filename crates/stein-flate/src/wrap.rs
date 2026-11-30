//! The gzip and zlib containers, and their checksums.
//!
//! Every parser here takes a whole slice and reports how many bytes it used,
//! so a streaming caller can drive it the same way a one shot caller does.
//! Both checksums are resumable for the same reason: fold a chunk, carry the
//! returned value into the next call.

use crate::inflate::inflate;
use crate::{ErrorKind, FlateError};

/// Which container a body is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    /// Bare DEFLATE with no container.
    #[default]
    Raw,
    /// RFC 1950, an Adler-32 trailer.
    Zlib,
    /// RFC 1952, a CRC-32 and a length trailer.
    Gzip,
}

// Checksums.

/// What a fresh CRC-32 starts from. RFC 1952 seeds the shift register with
/// all ones and complements the result, and both of those live inside
/// [`crc32`], so from out here a new run starts at zero.
pub const CRC32_INIT: u32 = 0;

/// What a fresh Adler-32 starts from. The low half is a sum of bytes that
/// begins at one, so an empty stream checksums to one and not to zero.
pub const ADLER32_INIT: u32 = 1;

/// The gzip polynomial, bit reversed, because the register shifts right.
const CRC32_POLY: u32 = 0xEDB8_8320;

/// Folded at compile time. Table `k` advances a byte through `k` more zero
/// bytes, so sixteen lookups fold sixteen bytes with no chain between them.
/// 16 KiB of rodata with nothing to initialise.
const CRC32_TABLES: [[u32; 256]; 16] = crc32_tables();

const fn crc32_entry(n: u32) -> u32 {
    let mut c = n;
    let mut k = 0;
    while k < 8 {
        c = if c & 1 != 0 {
            CRC32_POLY ^ (c >> 1)
        } else {
            c >> 1
        };
        k += 1;
    }
    c
}

const fn crc32_tables() -> [[u32; 256]; 16] {
    let mut t = [[0u32; 256]; 16];
    let mut n = 0;
    while n < 256 {
        t[0][n] = crc32_entry(n as u32);
        n += 1;
    }
    let mut k = 1;
    while k < 16 {
        let mut n = 0;
        while n < 256 {
            let prev = t[k - 1][n];
            t[k][n] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            n += 1;
        }
        k += 1;
    }
    t
}

/// Fold `bytes` into a running CRC-32. Start from [`CRC32_INIT`].
pub fn crc32(seed: u32, bytes: &[u8]) -> u32 {
    let t = &CRC32_TABLES;
    let mut c = !seed;
    let (blocks, tail) = bytes.as_chunks::<16>();
    for b in blocks {
        let w = [
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]) ^ c,
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        ];
        c = 0;
        for (i, w) in w.into_iter().enumerate() {
            let k = 15 - 4 * i;
            c ^= t[k][(w & 0xff) as usize]
                ^ t[k - 1][((w >> 8) & 0xff) as usize]
                ^ t[k - 2][((w >> 16) & 0xff) as usize]
                ^ t[k - 3][(w >> 24) as usize];
        }
    }
    for &b in tail {
        c = (c >> 8) ^ t[0][((c ^ u32::from(b)) & 0xff) as usize];
    }
    !c
}

/// Adler-32's modulus, the largest prime below 2^16.
const ADLER_MOD: u32 = 65521;

/// How many bytes may be folded before the sums have to be reduced.
///
/// `b` grows by the running `a` on every byte, so over `n` bytes it gains up
/// to `a0 * n + 255 * n * (n + 1) / 2`, and 5552 is the largest `n` that
/// keeps that under 2^32 given a reduced `a0`. Reducing per byte is correct
/// but pays a division per byte. Never reducing wraps silently, and only
/// once an input passes roughly 4 KiB, which is past the size of every
/// hand written test, so the bug ships. It is a multiple of [`ADLER_BLOCK`].
const ADLER_CHUNK: usize = 5552;

/// Bytes folded per step, one column each.
const ADLER_BLOCK: usize = 16;

/// Fold `bytes` into a running Adler-32. Start from [`ADLER32_INIT`].
pub fn adler32(seed: u32, bytes: &[u8]) -> u32 {
    // Reduced on entry so the 5552 bound holds even for a hand made seed.
    let mut a = (seed & 0xffff) % ADLER_MOD;
    let mut b = (seed >> 16) % ADLER_MOD;
    for chunk in bytes.chunks(ADLER_CHUNK) {
        let (blocks, tail) = chunk.as_chunks::<ADLER_BLOCK>();
        let (sa, sb) = adler_columns(blocks);
        let n = (chunk.len() / ADLER_BLOCK * ADLER_BLOCK) as u64;
        let mut wide_b = u64::from(b) + n * u64::from(a) + ADLER_BLOCK as u64 * sb;
        let mut wide_a = u64::from(a);
        for (i, &c) in sa.iter().enumerate() {
            wide_a += u64::from(c);
            wide_b += (ADLER_BLOCK - i) as u64 * u64::from(c);
        }
        a = (wide_a % u64::from(ADLER_MOD)) as u32;
        b = (wide_b % u64::from(ADLER_MOD)) as u32;
        for &x in tail {
            a += u32::from(x);
            b += a;
        }
        a %= ADLER_MOD;
        b %= ADLER_MOD;
    }
    (b << 16) | a
}

/// Per column byte sums, and the sum over all columns of each column's sum
/// before every block. Byte `i` of block `k` of `n` enters `b` once per byte
/// after it, `16 * (n - 1 - k) + 16 - i` times, which the caller rebuilds
/// from the two. Only adds, so it compiles to vector code.
fn adler_columns(blocks: &[[u8; ADLER_BLOCK]]) -> ([u32; ADLER_BLOCK], u64) {
    let mut sa = [0u32; ADLER_BLOCK];
    let mut sb = [0u32; ADLER_BLOCK];
    for blk in blocks {
        for ((a, b), &x) in sa.iter_mut().zip(sb.iter_mut()).zip(blk) {
            *b += *a;
            *a += u32::from(x);
        }
    }
    (sa, sb.iter().map(|&x| u64::from(x)).sum())
}

// gzip, RFC 1952.

/// FLG bit 0, the payload is probably text. A hint, nothing more.
pub const FTEXT: u8 = 1;
/// FLG bit 1, a two byte CRC of the header follows the optional fields.
pub const FHCRC: u8 = 2;
/// FLG bit 2, a length prefixed extra field follows.
pub const FEXTRA: u8 = 4;
/// FLG bit 3, a NUL terminated original file name follows.
pub const FNAME: u8 = 8;
/// FLG bit 4, a NUL terminated comment follows.
pub const FCOMMENT: u8 = 16;

/// Bits 5, 6 and 7 are reserved. A decoder that meets them cannot know what
/// the writer meant by them, so the only safe answer is to refuse.
const GZIP_RESERVED: u8 = 0b1110_0000;

/// Magic, CM, FLG, MTIME, XFL and OS, before any optional field.
const GZIP_FIXED: usize = 10;

/// CRC-32 then ISIZE.
pub const GZIP_TRAILER: usize = 8;

/// The only compression method gzip and zlib ever defined.
const DEFLATE: u8 = 8;

/// A parsed gzip header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GzipHeader {
    /// Bytes the header occupied. The deflate payload starts here.
    pub len: usize,
    /// FLG, so a caller can tell which optional fields were present.
    pub flags: u8,
    /// Modification time in seconds since the epoch, zero when unset.
    pub mtime: u32,
    /// Compression hint. Informational only.
    pub xfl: u8,
    /// Filesystem the member came from. Informational only.
    pub os: u8,
}

/// Parse a gzip header and report how long it was, so a streaming caller can
/// hand everything after it to the deflate decoder.
pub fn gzip_header(src: &[u8]) -> Result<GzipHeader, FlateError> {
    let fixed = src
        .first_chunk::<GZIP_FIXED>()
        .ok_or_else(|| truncated(src))?;
    if fixed[0] != 0x1f || fixed[1] != 0x8b {
        return Err(FlateError::new(ErrorKind::BadHeader, 0));
    }
    if fixed[2] != DEFLATE {
        return Err(FlateError::new(ErrorKind::BadHeader, 2));
    }
    let flags = fixed[3];
    if flags & GZIP_RESERVED != 0 {
        return Err(FlateError::new(ErrorKind::BadHeader, 3));
    }
    let mut at = GZIP_FIXED;
    if flags & FEXTRA != 0 {
        at = skip_extra(src, at)?;
    }
    if flags & FNAME != 0 {
        at = skip_cstr(src, at)?;
    }
    if flags & FCOMMENT != 0 {
        at = skip_cstr(src, at)?;
    }
    if flags & FHCRC != 0 {
        // Skipped rather than verified. It covers only the header, which the
        // magic and the reserved bit check already screen, and the trailer
        // covers everything that matters.
        at = skip_fixed(src, at, 2)?;
    }
    Ok(GzipHeader {
        len: at,
        flags,
        mtime: u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]),
        xfl: fixed[8],
        os: fixed[9],
    })
}

/// Verify the gzip trailer sitting at `src[at..]`: CRC-32 then ISIZE, both
/// four bytes little endian. ISIZE is the uncompressed length modulo 2^32,
/// which is exactly what a truncating cast of `produced` gives.
pub fn gzip_trailer(src: &[u8], at: usize, crc: u32, produced: usize) -> Result<(), FlateError> {
    let tail = src
        .get(at..)
        .and_then(|s| s.first_chunk::<GZIP_TRAILER>())
        .ok_or_else(|| truncated(src))?;
    let want_crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
    if want_crc != crc {
        return Err(FlateError::new(ErrorKind::BadChecksum, at));
    }
    let want_len = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
    if want_len != produced as u32 {
        return Err(FlateError::new(ErrorKind::BadLength, at + 4));
    }
    Ok(())
}

/// Decode one gzip member into `out` and report the bytes written.
///
/// The deflate payload is taken to end eight bytes before `src` does, because
/// the decoder reports what it produced and not what it consumed. One member
/// per call, so a concatenation of members is not handled here.
pub fn gunzip(src: &[u8], out: &mut [u8]) -> Result<usize, FlateError> {
    let head = gzip_header(src)?;
    let end = body_end(src, head.len, GZIP_TRAILER)?;
    let payload = src.get(head.len..end).ok_or_else(|| truncated(src))?;
    let n = inflate(payload, out).map_err(|e| shift(e, head.len))?;
    let produced = out.get(..n).ok_or_else(|| output_full(end))?;
    gzip_trailer(src, end, crc32(CRC32_INIT, produced), n)?;
    Ok(n)
}

// zlib, RFC 1950.

/// The largest window DEFLATE can address is 32 KiB, which is CINFO 7.
const ZLIB_MAX_CINFO: u8 = 7;

/// FLG bit 5, a preset dictionary identifier follows the header.
const ZLIB_FDICT: u8 = 0x20;

/// CMF and FLG.
const ZLIB_FIXED: usize = 2;

/// A four byte Adler-32.
pub const ZLIB_TRAILER: usize = 4;

/// A parsed zlib header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZlibHeader {
    /// Bytes the header occupied. The deflate payload starts here.
    pub len: usize,
    /// Window size in bytes, a power of two and never above 32 KiB.
    pub window: usize,
    /// FLEVEL, a hint about how hard the encoder tried. Informational only.
    pub level: u8,
}

/// Parse a zlib header and report how long it was.
pub fn zlib_header(src: &[u8]) -> Result<ZlibHeader, FlateError> {
    let fixed = src
        .first_chunk::<ZLIB_FIXED>()
        .ok_or_else(|| truncated(src))?;
    let (cmf, flg) = (fixed[0], fixed[1]);
    if cmf & 0x0f != DEFLATE {
        return Err(FlateError::new(ErrorKind::BadHeader, 0));
    }
    let cinfo = cmf >> 4;
    if cinfo > ZLIB_MAX_CINFO {
        return Err(FlateError::new(ErrorKind::BadHeader, 0));
    }
    // The two bytes read big endian are a multiple of 31. It is the only
    // guard zlib has against a body that was never zlib to begin with.
    if ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
        return Err(FlateError::new(ErrorKind::BadHeader, 1));
    }
    if flg & ZLIB_FDICT != 0 {
        // The encoder primed its window with bytes we were never handed.
        // Refused, because decoding without them corrupts the output.
        return Err(FlateError::new(ErrorKind::BadHeader, 1));
    }
    Ok(ZlibHeader {
        len: ZLIB_FIXED,
        window: 1usize << (cinfo + 8),
        level: flg >> 6,
    })
}

/// Verify the zlib trailer at `src[at..]`: a four byte Adler-32, big endian.
///
/// gzip writes its trailer little endian and zlib writes this one big endian.
/// Sharing one helper between them is the classic way to get this backwards,
/// so the two stay separate and each spells its byte order out.
pub fn zlib_trailer(src: &[u8], at: usize, adler: u32) -> Result<(), FlateError> {
    let tail = src
        .get(at..)
        .and_then(|s| s.first_chunk::<ZLIB_TRAILER>())
        .ok_or_else(|| truncated(src))?;
    if u32::from_be_bytes(*tail) != adler {
        return Err(FlateError::new(ErrorKind::BadChecksum, at));
    }
    Ok(())
}

/// Decode a zlib stream into `out` and report the bytes written.
pub fn unzlib(src: &[u8], out: &mut [u8]) -> Result<usize, FlateError> {
    let head = zlib_header(src)?;
    let end = body_end(src, head.len, ZLIB_TRAILER)?;
    let payload = src.get(head.len..end).ok_or_else(|| truncated(src))?;
    let n = inflate(payload, out).map_err(|e| shift(e, head.len))?;
    let produced = out.get(..n).ok_or_else(|| output_full(end))?;
    zlib_trailer(src, end, adler32(ADLER32_INIT, produced))?;
    Ok(n)
}

// Dispatch.

/// Guess the container from the first two bytes.
///
/// HTTP is why this exists. `Content-Encoding: deflate` means zlib by the
/// letter of the spec, but a large share of servers send raw DEFLATE under
/// that name, so every shipping HTTP client sniffs and accepts both. Falling
/// back to [`Format::Raw`] is the behaviour that interoperates.
///
/// The guess is a guess. A non final stored DEFLATE block can start with two
/// bytes that pass zlib's `% 31` check, because the top five bits of its
/// first byte are padding nobody reads. Nothing short of decoding can settle
/// that, so zlib wins the tie and a wrong guess surfaces as a decode error
/// rather than as silently wrong output.
pub fn sniff(src: &[u8]) -> Format {
    let Some(head) = src.first_chunk::<2>() else {
        return Format::Raw;
    };
    if head[0] == 0x1f && head[1] == 0x8b {
        return Format::Gzip;
    }
    if looks_like_zlib(head[0], head[1]) {
        return Format::Zlib;
    }
    Format::Raw
}

fn looks_like_zlib(cmf: u8, flg: u8) -> bool {
    cmf & 0x0f == DEFLATE
        && cmf >> 4 <= ZLIB_MAX_CINFO
        && ((u16::from(cmf) << 8) | u16::from(flg)) % 31 == 0
}

/// Decode a body in whatever container [`sniff`] says it is in.
pub fn decode(src: &[u8], out: &mut [u8]) -> Result<usize, FlateError> {
    match sniff(src) {
        Format::Gzip => gunzip(src, out),
        Format::Zlib => unzlib(src, out),
        Format::Raw => inflate(src, out),
    }
}

// Shared bounds checking. Each of these exists so the parsers above stay one
// level of control flow deep.

#[inline]
fn truncated(src: &[u8]) -> FlateError {
    FlateError::new(ErrorKind::Truncated, src.len())
}

#[inline]
fn output_full(at: usize) -> FlateError {
    FlateError::new(ErrorKind::OutputFull, at)
}

/// Where the deflate payload stops, given a header length and a trailer size.
fn body_end(src: &[u8], head: usize, trailer: usize) -> Result<usize, FlateError> {
    let end = src
        .len()
        .checked_sub(trailer)
        .ok_or_else(|| truncated(src))?;
    if end < head {
        return Err(truncated(src));
    }
    Ok(end)
}

/// FEXTRA is a two byte little endian length then that many bytes.
fn skip_extra(src: &[u8], at: usize) -> Result<usize, FlateError> {
    let rest = src.get(at..).ok_or_else(|| truncated(src))?;
    let len = rest.first_chunk::<2>().ok_or_else(|| truncated(src))?;
    // Reading the chunk proved `at + 2` is in bounds, and the length is a
    // u16, so neither addition can wrap.
    skip_fixed(src, at + 2, usize::from(u16::from_le_bytes(*len)))
}

/// FNAME and FCOMMENT are NUL terminated, with no length to trust.
fn skip_cstr(src: &[u8], at: usize) -> Result<usize, FlateError> {
    let rest = src.get(at..).ok_or_else(|| truncated(src))?;
    let end = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| truncated(src))?;
    Ok(at + end + 1)
}

fn skip_fixed(src: &[u8], at: usize, n: usize) -> Result<usize, FlateError> {
    let end = at.checked_add(n).ok_or_else(|| truncated(src))?;
    if end > src.len() {
        return Err(truncated(src));
    }
    Ok(end)
}

/// Re-base a decoder error onto the container's input, so `at` stays an
/// offset into the slice the caller handed us.
fn shift(e: FlateError, by: usize) -> FlateError {
    FlateError::new(e.kind, (e.at as usize).saturating_add(by))
}

#[cfg(test)]
mod tests;
