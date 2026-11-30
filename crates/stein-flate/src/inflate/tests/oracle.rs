//! The decoder as it was before the table rewrite, kept whole as the oracle
//! the differential tests compare against.

#![allow(dead_code)]

use crate::huff::{MAX_BITS, MAX_SYMBOLS, Table};
use crate::{ErrorKind, FlateError};

/// What a step of decoding wants next. Kept for a future streaming decoder and
/// for callers that want to distinguish a full buffer from a real failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    NeedInput,
    OutputFull,
    Done,
}

/// Length codes 257 to 285: the base length and how many extra bits follow.
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Distance codes 0 to 29.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// The order the dynamic header sends code length codes in, which is chosen so
/// the ones most likely to be zero come last and can be omitted.
const ORDER: [usize; 19] = [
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

struct Decoder<'a, 'o> {
    bits: Bits<'a>,
    out: &'o mut [u8],
    written: usize,
}

impl Decoder<'_, '_> {
    fn run(&mut self) -> Result<(), FlateError> {
        run(self)
    }

    fn one_block(&mut self, kind: u32) -> Result<(), FlateError> {
        match kind {
            0 => self.stored(),
            1 => self.fixed(),
            2 => self.dynamic(),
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
        while self.bits.n >= 8 && self.written < self.out.len() {
            let byte = (self.bits.acc & 0xff) as u8;
            self.bits.drop(8);
            self.push(byte)?;
        }
        let from = self.bits.at;
        let end = from + len.saturating_sub(self.stored_from_acc(len));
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

    fn fixed(&mut self) -> Result<(), FlateError> {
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
        let lit = Table::build(&lit)?;
        let dist = Table::build(&dist)?;
        self.block(&lit, &dist)
    }

    fn dynamic(&mut self) -> Result<(), FlateError> {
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

        let lit = Table::build(lengths.get(..hlit).unwrap_or(&[]))?;
        let dist = Table::build(lengths.get(hlit..hlit + hdist).unwrap_or(&[]))?;
        self.block(&lit, &dist)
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

    /// The body of a compressed block, literal by literal.
    fn block(&mut self, lit: &Table, dist: &Table) -> Result<(), FlateError> {
        loop {
            self.check_input()?;
            let sym = self.symbol(lit)?;
            match sym {
                0..=255 => self.push(sym as u8)?,
                256 => return Ok(()),
                _ => self.copy(sym, dist)?,
            }
        }
    }

    /// A back reference: a length symbol, then a distance.
    fn copy(&mut self, sym: u16, dist: &Table) -> Result<(), FlateError> {
        let i = (sym - 257) as usize;
        let base = *LEN_BASE
            .get(i)
            .ok_or_else(|| self.err(ErrorKind::BadSymbol))?;
        let extra = u32::from(LEN_EXTRA[i]);
        let len = base as usize + self.bits.take(extra) as usize;

        let dsym = self.symbol(dist)? as usize;
        let dbase = *DIST_BASE
            .get(dsym)
            .ok_or_else(|| self.err(ErrorKind::BadSymbol))?;
        let dextra = u32::from(DIST_EXTRA[dsym]);
        let distance = dbase as usize + self.bits.take(dextra) as usize;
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
    loop {
        let last = d.bits.take(1) == 1;
        let kind = d.bits.take(2);
        d.check_input()?;
        d.one_block(kind)?;
        if last {
            return Ok(());
        }
    }
}

/// Copy `len` bytes from `distance` back, one at a time.
///
/// Byte by byte on purpose. A run can overlap itself, and that is not a bug to
/// work around but the format's way of expressing a repeat: a distance of one
/// and a length of a hundred means a hundred copies of the last byte. A block
/// copy would read bytes this loop is still writing.
fn copy_back(out: &mut [u8], at: usize, distance: usize, len: usize) {
    for i in 0..len {
        let b = out[at - distance + i];
        out[at + i] = b;
    }
}
