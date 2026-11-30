//! The DEFLATE stream decoder.
//!
//! One shot rather than resumable across calls. The caller hands over the
//! whole compressed body and the whole output buffer, and gets back how much
//! was produced.
//!
//! That is the right shape for an HTTP body: the compressed bytes have to be
//! buffered anyway before they can be checksummed, the output buffer is the
//! history window so it cannot be streamed out piecemeal, and a resumable
//! decoder would mean carrying the bit position, the block state and two
//! Huffman tables across calls to save a copy nobody was going to make.

use crate::huff::{MAX_BITS, MAX_SYMBOLS, Table};
use crate::lut::{self, DistLut, LitLut};
use crate::{ErrorKind, FlateError};

/// Output the fast loop keeps free past the write cursor, a longest match
/// plus the overshoot of a wide copy.
const OUT_SLACK: usize = 258 + 32;
/// Input the fast loop needs ahead of the cursor. Two eight byte refills a
/// step, so it never pads past the end and never needs the overrun check.
const IN_SLACK: usize = 16;

/// What a step of decoding wants next. Kept for a future streaming decoder and
/// for callers that want to distinguish a full buffer from a real failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    NeedInput,
    OutputFull,
    Done,
}

/// The order the dynamic header sends code length codes in, which is chosen so
/// the ones most likely to be zero come last and can be omitted.
pub(crate) const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// A cursor over the compressed bits, least significant first.
struct Bits<'a> {
    src: &'a [u8],
    at: usize,
    /// Bits already pulled out of `src` and not yet consumed.
    acc: u64,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(src: &'a [u8]) -> Bits<'a> {
        Bits {
            src,
            at: 0,
            acc: 0,
            n: 0,
        }
    }

    /// Pull bytes in until at least `want` bits are buffered. Past the end the
    /// accumulator is padded with zeroes, and `n` still grows, so a decode
    /// that runs off the end produces a symbol rather than looping. The caller
    /// checks [`Bits::overrun`] before trusting the result.
    #[inline]
    fn fill(&mut self, want: u32) {
        while self.n < want {
            let byte = self.src.get(self.at).copied().unwrap_or(0);
            self.at += 1;
            self.acc |= u64::from(byte) << self.n;
            self.n += 8;
        }
    }

    /// Whether any bit that was consumed came from past the end of the input.
    ///
    /// Peeking past the end is fine and unavoidable: a decode asks for fifteen
    /// bits of lookahead and the last code in a stream can be shorter than
    /// that. Consuming one is not, and the difference is exactly this. A looser
    /// check that allowed a few fabricated bytes would let a truncated stream
    /// decode several symbols worth of zeroes into plausible output and then
    /// report success.
    #[inline]
    fn overrun(&self) -> bool {
        self.used_bits() > self.src.len() * 8
    }

    /// Bits taken from the stream, which is the bytes claimed less whatever is
    /// still sitting in the accumulator. Derived rather than counted so a
    /// stored block jumping the cursor cannot leave it stale.
    #[inline]
    fn used_bits(&self) -> usize {
        self.at * 8 - self.n as usize
    }

    /// How far into the input the cursor really is, for error offsets.
    fn consumed(&self) -> usize {
        (self.used_bits() / 8).min(self.src.len())
    }

    #[inline]
    fn peek(&mut self, want: u32) -> u32 {
        self.fill(want);
        (self.acc & ((1u64 << want) - 1)) as u32
    }

    #[inline]
    fn drop(&mut self, count: u32) {
        self.acc >>= count;
        self.n -= count;
    }

    #[inline]
    fn take(&mut self, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let v = self.peek(count);
        self.drop(count);
        v
    }

    /// Discard the rest of the current byte, which a stored block requires.
    fn align(&mut self) {
        let extra = self.n % 8;
        self.drop(extra);
    }
}

/// Decode a DEFLATE stream from `src` into `out`, returning bytes produced.
pub fn inflate(src: &[u8], out: &mut [u8]) -> Result<usize, FlateError> {
    let mut d = Decoder {
        bits: Bits::new(src),
        out,
        written: 0,
    };
    d.run()?;
    Ok(d.written)
}

/// The two decode tables, built in place for each block rather than moved.
struct Tables {
    lit: LitLut,
    dist: DistLut,
}

struct Decoder<'a, 'o> {
    bits: Bits<'a>,
    out: &'o mut [u8],
    written: usize,
}

impl Decoder<'_, '_> {
    fn run(&mut self) -> Result<(), FlateError> {
        run(self)
    }

    fn one_block(&mut self, kind: u32, t: &mut Tables) -> Result<(), FlateError> {
        match kind {
            0 => self.stored(),
            1 => self.fixed(t),
            2 => self.dynamic(t),
            _ => Err(self.err(ErrorKind::BadBlock)),
        }
    }

    #[inline]
    fn err(&self, kind: ErrorKind) -> FlateError {
        FlateError::new(kind, self.bits.consumed())
    }

    #[inline]
    fn check_input(&self) -> Result<(), FlateError> {
        if self.bits.overrun() {
            return Err(self.err(ErrorKind::Truncated));
        }
        Ok(())
    }

    /// An uncompressed block: align, then a length and its complement, then
    /// the bytes. The complement is the format's own check that the header
    /// survived, so a mismatch is a corrupt stream rather than a short read.
    fn stored(&mut self) -> Result<(), FlateError> {
        self.bits.align();
        let len = self.bits.take(16) as usize;
        let nlen = self.bits.take(16) as usize;
        self.check_input()?;
        if len != (!nlen & 0xffff) {
            return Err(self.err(ErrorKind::BadStoredLength));
        }
        // The accumulator is byte aligned now, so whatever it still holds came
        // from bytes already claimed and has to be written before the rest.
        // After the fast loop it can hold more than the block, and what is
        // past the block stays there for the next header.
        let buffered = self.stored_from_acc(len);
        for _ in 0..buffered {
            let byte = (self.bits.acc & 0xff) as u8;
            self.bits.drop(8);
            self.push(byte)?;
        }
        let from = self.bits.at;
        let end = from + (len - buffered);
        let block = self
            .bits
            .src
            .get(from..end)
            .ok_or_else(|| self.err(ErrorKind::Truncated))?;
        if self.written + block.len() > self.out.len() {
            return Err(self.err(ErrorKind::OutputFull));
        }
        self.out[self.written..self.written + block.len()].copy_from_slice(block);
        self.written += block.len();
        self.bits.at = end;
        Ok(())
    }

    /// How much of a stored block was already sitting in the accumulator.
    fn stored_from_acc(&self, len: usize) -> usize {
        let buffered = (self.bits.n / 8) as usize;
        buffered.min(len)
    }

    fn fixed(&mut self, t: &mut Tables) -> Result<(), FlateError> {
        let mut lit = [0u8; MAX_SYMBOLS];
        for (i, slot) in lit.iter_mut().enumerate() {
            *slot = match i {
                0..=143 => 8,
                144..=255 => 9,
                256..=279 => 7,
                _ => 8,
            };
        }
        // Thirty two, not thirty. The format assigns five bit codes to all
        // thirty two distance symbols even though the last two are never
        // valid, and a table of only thirty is an incomplete prefix code that
        // the builder rightly refuses. Decoding one of the two spare symbols
        // is caught later, where the base table has no entry for it.
        let dist = [5u8; 32];
        t.lit.lit(&lit)?;
        t.dist.dist(&dist)?;
        self.block(&t.lit, &t.dist)
    }

    fn dynamic(&mut self, t: &mut Tables) -> Result<(), FlateError> {
        let hlit = self.bits.take(5) as usize + 257;
        let hdist = self.bits.take(5) as usize + 1;
        let hclen = self.bits.take(4) as usize + 4;
        self.check_input()?;

        let mut code_lengths = [0u8; 19];
        for i in 0..hclen {
            let at = *ORDER.get(i).unwrap_or(&0);
            code_lengths[at] = self.bits.take(3) as u8;
        }
        let codes = Table::build(&code_lengths)?;

        let mut lengths = [0u8; MAX_SYMBOLS + 32];
        self.read_lengths(&codes, &mut lengths, hlit + hdist)?;

        t.lit.lit(lengths.get(..hlit).unwrap_or(&[]))?;
        t.dist
            .dist(lengths.get(hlit..hlit + hdist).unwrap_or(&[]))?;
        self.block(&t.lit, &t.dist)
    }

    /// The literal and distance code lengths, run length encoded together.
    fn read_lengths(
        &mut self,
        codes: &Table,
        out: &mut [u8],
        want: usize,
    ) -> Result<(), FlateError> {
        let mut at = 0;
        while at < want {
            self.check_input()?;
            let sym = self.symbol(codes)?;
            at = self.length_code(sym, out, at)?;
        }
        Ok(())
    }

    /// One code length symbol, which is either a literal length or a repeat.
    fn length_code(&mut self, sym: u16, out: &mut [u8], at: usize) -> Result<usize, FlateError> {
        let (count, value) = match sym {
            0..=15 => (1, sym as u8),
            // Repeat the previous length 3 to 6 times.
            16 => {
                let prev = at
                    .checked_sub(1)
                    .and_then(|i| out.get(i).copied())
                    .ok_or_else(|| self.err(ErrorKind::BadCodeLengths))?;
                (3 + self.bits.take(2) as usize, prev)
            }
            17 => (3 + self.bits.take(3) as usize, 0),
            18 => (11 + self.bits.take(7) as usize, 0),
            _ => return Err(self.err(ErrorKind::BadSymbol)),
        };
        let end = at + count;
        let slots = out
            .get_mut(at..end)
            .ok_or_else(|| self.err(ErrorKind::BadCodeLengths))?;
        slots.fill(value);
        Ok(end)
    }

    #[inline]
    fn symbol(&mut self, t: &Table) -> Result<u16, FlateError> {
        let peek = self.bits.peek(MAX_BITS as u32);
        let d = t
            .decode(peek)
            .ok_or_else(|| self.err(ErrorKind::BadSymbol))?;
        self.bits.drop(d.bits);
        Ok(d.symbol)
    }

    /// The body of a compressed block. The fast loop while there is room on
    /// both sides, then symbol by symbol with every check.
    fn block(&mut self, lit: &LitLut, dist: &DistLut) -> Result<(), FlateError> {
        if fast(self, lit, dist)? {
            return Ok(());
        }
        while !self.careful(lit, dist)? {}
        Ok(())
    }

    /// One symbol with every check. True at the end of the block.
    fn careful(&mut self, lit: &LitLut, dist: &DistLut) -> Result<bool, FlateError> {
        self.check_input()?;
        let e = lit.get(u64::from(self.bits.peek(MAX_BITS as u32)));
        if lut::bits(e) == 0 {
            return Err(self.err(ErrorKind::BadSymbol));
        }
        self.bits.drop(lut::bits(e));
        match lut::kind(e) {
            lut::KIND_LIT => self.push(lut::value(e) as u8)?,
            lut::KIND_END => return Ok(true),
            _ => self.copy(e, dist)?,
        }
        Ok(false)
    }

    /// A back reference, the length from its entry and then a distance.
    fn copy(&mut self, e: u32, dist: &DistLut) -> Result<(), FlateError> {
        let len = lut::value(e) as usize + self.bits.take(lut::extra(e)) as usize;
        let d = dist.get(u64::from(self.bits.peek(MAX_BITS as u32)));
        if lut::bits(d) == 0 {
            return Err(self.err(ErrorKind::BadSymbol));
        }
        self.bits.drop(lut::bits(d));
        let distance = lut::value(d) as usize + self.bits.take(lut::extra(d)) as usize;
        self.check_input()?;
        if distance > self.written {
            return Err(self.err(ErrorKind::BadDistance));
        }
        if self.written + len > self.out.len() {
            return Err(self.err(ErrorKind::OutputFull));
        }
        copy_back(self.out, self.written, distance, len);
        self.written += len;
        Ok(())
    }

    #[inline]
    fn push(&mut self, byte: u8) -> Result<(), FlateError> {
        let Some(slot) = self.out.get_mut(self.written) else {
            return Err(self.err(ErrorKind::OutputFull));
        };
        *slot = byte;
        self.written += 1;
        Ok(())
    }
}

/// Block after block until the one marked final. A free function because the
/// lint counts the `impl` block, and this is a loop with a branch in it.
fn run(d: &mut Decoder<'_, '_>) -> Result<(), FlateError> {
    let mut t = Tables {
        lit: LitLut::new(),
        dist: DistLut::new(),
    };
    loop {
        let last = d.bits.take(1) == 1;
        let kind = d.bits.take(2);
        d.check_input()?;
        d.one_block(kind, &mut t)?;
        if last {
            return Ok(());
        }
    }
}

/// The fast loop's state in locals, so it lives in registers and not in the
/// decoder behind a pointer. Written back when the loop leaves.
struct Fast {
    acc: u64,
    n: u32,
    at: usize,
    w: usize,
}

impl Fast {
    /// Top up to 56 or more bits from the next eight bytes.
    #[inline(always)]
    fn refill(&mut self, src: &[u8]) {
        if let Some(word) = src.get(self.at..).and_then(|s| s.first_chunk::<8>()) {
            self.acc |= u64::from_le_bytes(*word) << self.n;
            self.at += ((63 - self.n) >> 3) as usize;
            self.n |= 56;
        }
    }

    #[inline(always)]
    fn drop(&mut self, count: u32) {
        self.acc >>= count;
        self.n -= count;
    }

    /// Drop the code an entry decoded. The shift takes the entry whole, its
    /// low six bits are the length, which saves a mask on the chain from one
    /// lookup to the next.
    #[inline(always)]
    fn consume(&mut self, e: u32) {
        self.acc = self.acc.wrapping_shr(e);
        self.n -= lut::bits(e);
    }
}

/// Decode symbols while at least [`IN_SLACK`] bytes of input and
/// [`OUT_SLACK`] bytes of output are left. True when the block ended here,
/// false when the careful loop has to finish it.
///
/// A refill leaves 56 bits. Two literals take at most 30, and a match takes
/// 20 for its length and 28 for its distance, with a refill between. Every
/// step starts refilled, and at most two refills of seven bytes each happen
/// before the next check, which [`IN_SLACK`] covers.
fn fast(d: &mut Decoder<'_, '_>, lit: &LitLut, dist: &DistLut) -> Result<bool, FlateError> {
    let mut f = Fast {
        acc: d.bits.acc,
        n: d.bits.n,
        at: d.bits.at,
        w: d.written,
    };
    let r = fast_loop(&mut f, d.bits.src, d.out, lit, dist);
    // A refill leaves copies of the next byte's bits above `n`, which the
    // careful loop would or into again at the wrong place.
    d.bits.acc = f.acc & ((1u64 << f.n) - 1);
    d.bits.n = f.n;
    d.bits.at = f.at;
    d.written = f.w;
    r.map_err(|k| d.err(k))
}

/// The next entry is looked up before the refill that follows it, from bits
/// already there, so the load of the table does not wait on the input.
#[inline(always)]
fn fast_loop(
    f: &mut Fast,
    src: &[u8],
    out: &mut [u8],
    lit: &LitLut,
    dist: &DistLut,
) -> Result<bool, ErrorKind> {
    if src.len() < IN_SLACK || out.len() < OUT_SLACK {
        return Ok(false);
    }
    let in_end = src.len() - IN_SLACK;
    let out_end = out.len() - OUT_SLACK;
    f.refill(src);
    let mut e = lit.get(f.acc);
    while f.at <= in_end && f.w <= out_end {
        if lut::kind(e) == lut::KIND_LIT && literals(f, src, out, lit, &mut e) {
            continue;
        }
        match lut::kind(e) {
            lut::KIND_LEN => {
                fast_copy(f, src, out, e, dist)?;
                e = lit.get(f.acc);
                f.refill(src);
            }
            lut::KIND_END => {
                f.drop(lut::bits(e));
                return Ok(true);
            }
            _ => return Err(ErrorKind::BadSymbol),
        }
    }
    Ok(false)
}

/// The literal in `e` and, when the next entry is one too, that one,
/// leaving the entry after them in `e`. True when two went out and the
/// buffer was refilled, false when `e` is now something else to handle
/// with the bits still buffered.
#[inline(always)]
fn literals(f: &mut Fast, src: &[u8], out: &mut [u8], lit: &LitLut, e: &mut u32) -> bool {
    f.consume(*e);
    out[f.w] = lut::value(*e) as u8;
    f.w += 1;
    *e = lit.get(f.acc);
    if lut::kind(*e) != lut::KIND_LIT {
        return false;
    }
    f.consume(*e);
    out[f.w] = lut::value(*e) as u8;
    f.w += 1;
    *e = lit.get(f.acc);
    f.refill(src);
    true
}

/// A match in the fast loop. Its length is buffered, the distance may need
/// the refill in between.
#[inline(always)]
fn fast_copy(
    f: &mut Fast,
    src: &[u8],
    out: &mut [u8],
    e: u32,
    dist: &DistLut,
) -> Result<(), ErrorKind> {
    let (n, x) = (lut::bits(e), lut::extra(e));
    let len = lut::value(e) as usize + ((f.acc >> n) & ((1u64 << x) - 1)) as usize;
    f.drop(n + x);
    f.refill(src);
    let de = dist.get(f.acc);
    let (dn, dx) = (lut::bits(de), lut::extra(de));
    if dn == 0 {
        return Err(ErrorKind::BadSymbol);
    }
    let distance = lut::value(de) as usize + ((f.acc >> dn) & ((1u64 << dx) - 1)) as usize;
    f.drop(dn + dx);
    if distance > f.w {
        return Err(ErrorKind::BadDistance);
    }
    copy_wide(out, f.w, distance, len);
    f.w += len;
    Ok(())
}

/// Copy a match that may write up to 16 bytes past its end, which the fast
/// loop keeps free and a later symbol overwrites. Whole 16 byte blocks when
/// the source is at least that far back, so no block reads bytes the copy
/// is still writing, else the exact copy.
#[inline(always)]
fn copy_wide(out: &mut [u8], at: usize, distance: usize, len: usize) {
    let win = match out.get_mut(at - distance..at + len + 16) {
        Some(win) if distance >= 16 => win,
        _ => return copy_back(out, at, distance, len),
    };
    let mut i = 0;
    while i < len {
        win.copy_within(i..i + 16, distance + i);
        i += 16;
    }
}

/// Copy `len` bytes from `distance` back, exactly.
///
/// A run can overlap itself, and that is not a bug to work around but the
/// format's way of expressing a repeat: a distance of one and a length of a
/// hundred means a hundred copies of the last byte. So a distance of one is
/// a fill, and a short distance copies what is already there, doubling, so
/// every copy reads bytes written before it began.
fn copy_back(out: &mut [u8], at: usize, distance: usize, len: usize) {
    let from = at - distance;
    if distance == 1 {
        let b = out[from];
        out[at..at + len].fill(b);
        return;
    }
    if distance >= len {
        out.copy_within(from..from + len, at);
        return;
    }
    let mut done = 0;
    while done < len {
        let n = (distance + done).min(len - done);
        out.copy_within(from..from + n, at + done);
        done += n;
    }
}

#[cfg(test)]
pub(crate) mod tests;
