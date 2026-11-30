//! The DEFLATE stream encoder.
//!
//! Resumable, unlike the decoder. Input arrives in slices of any size and
//! output leaves in slices of any size, and a call does what the two allow:
//!
//! ```text
//!  input --> window --> matches --> symbols of a block --> bits --> out
//!            scan                   items, body or raw
//! ```
//!
//! All of it lives in one [`Deflater`], a plain value of fixed size the
//! caller owns. It holds the window, the hash table and its chains, and
//! the symbols of the block being gathered. Nothing is allocated and
//! nothing is borrowed between calls.
//!
//! # What one call costs
//!
//! Input is taken into the window `lz::PULL` bytes at a time and only
//! when the search has run out of lookahead, so a call searches at most
//! its own input, one such piece and the lookahead, and writes at most
//! what `out` holds. A caller that wants short steps hands in short
//! slices. Closing a block, which builds its codes, is the one part that
//! is not divisible.
//!
//! # What the output depends on
//!
//! The bytes of the input, the level, the sizes of the state and where in
//! the input the flushes fall. Not how the input or the output was cut
//! into slices, and not what the state compressed before.
//!
//! # How much it can grow
//!
//! Every block goes out the cheapest of three ways by its real cost in
//! bits, and stored is always one of them, so [`Deflater::bound`] holds
//! for any input.

use crate::inflate::Step;

mod emit;
mod lz;
mod tree;

use emit::{Bits, Block};

/// The shortest and the longest match the format can express.
pub const MIN_MATCH: usize = 3;
pub const MAX_MATCH: usize = 258;

/// How hard to look for matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Level {
    /// One candidate per position and the first match is taken.
    Fastest,
    /// A short chain, a match held back one position.
    Fast,
    /// The settings of zlib's level 6.
    #[default]
    Default,
    /// The settings of zlib's level 9.
    High,
}

/// The knobs of a level, zlib's.
#[derive(Clone, Copy)]
struct Tune {
    /// Hold matches back a position, else take the first.
    held: bool,
    /// Hash four bytes and not three, which gives up most matches of three.
    four: bool,
    /// A held match this long quarters the chain.
    good: u16,
    /// A held match this long is not searched against. Without holding, a
    /// match up to this long has its positions entered.
    lazy: u16,
    /// A match this long ends the search.
    nice: u16,
    /// Candidates tried per position.
    chain: u16,
}

const fn tune(held: bool, four: bool, knobs: [u16; 4]) -> Tune {
    Tune {
        held,
        four,
        good: knobs[0],
        lazy: knobs[1],
        nice: knobs[2],
        chain: knobs[3],
    }
}

const TUNES: [Tune; 4] = [
    tune(false, true, [0, 8, 32, 1]),
    tune(true, false, [4, 4, 16, 16]),
    tune(true, false, [8, 16, 128, 128]),
    tune(true, false, [32, 258, 258, 4096]),
];

/// What a call is asked to bring to an end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Flush {
    /// Nothing. Output comes when blocks fill.
    #[default]
    None,
    /// Everything taken so far is written and the output ends on a byte
    /// boundary, with the empty stored block `00 00 ff ff`, so a decoder
    /// can produce all of it. The stream goes on.
    Sync,
    /// The stream ends with this input.
    Finish,
}

/// What a call did, and what it wants next.
///
/// [`Step::NeedInput`] means all input was taken and, for a flush, that the
/// flush is complete. [`Step::OutputFull`] means call again with room,
/// the rest of the input and the same flush. [`Step::Done`] means the
/// stream is finished, and input offered after that is not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    /// Bytes of input consumed.
    pub read: usize,
    /// Bytes of output produced. Up to eight bytes past them may have
    /// been scribbled on.
    pub written: usize,
    pub step: Step,
}

/// Where the machine is between calls.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Searching the window, gathering a block.
    Scan,
    /// Writing a block's header, or a marker.
    Items,
    /// Writing a block's symbols.
    Body,
    /// Copying a stored block's bytes.
    Raw,
    Done,
}

/// The scan's own numbers, indices into the window unless said otherwise.
#[derive(Clone, Copy)]
struct Lz {
    /// The absolute position of the window's first byte.
    base: u32,
    /// The next byte to search.
    s: usize,
    /// One past the last byte of input held.
    end: usize,
    /// Where the block being gathered starts.
    block: usize,
    /// Symbols gathered.
    nsym: usize,
    /// The byte before `s` is not a symbol yet, it waits on the match here.
    held: bool,
    /// The match found at the held byte.
    len: usize,
    dist: usize,
}

impl Lz {
    const fn new(base: u32) -> Lz {
        Lz {
            base,
            s: 0,
            end: 0,
            block: 0,
            nsym: 0,
            held: false,
            len: MIN_MATCH - 1,
            dist: 0,
        }
    }
}

/// A DEFLATE encoder and all its storage.
///
/// `W` is the window buffer, twice the history searched, a power of two
/// from 1 KiB to 64 KiB. `H` is the slots of the hash table, a power of
/// two. `C` is the chain table, half of `W`, or 1 for none, which leaves
/// one candidate per position at every level. `S` is the symbols a block
/// can hold. See the presets below.
pub struct Deflater<const W: usize, const H: usize, const C: usize, const S: usize> {
    win: [u8; W],
    head: [u32; H],
    prev: [u16; C],
    syms: [u32; S],
    lz: Lz,
    blk: Block,
    bits: Bits,
    /// The next byte of a stored block to copy.
    raw_at: usize,
    phase: Phase,
    level: Level,
    /// Nothing was taken since the last sync marker.
    synced: bool,
}

/// zlib's sizes with a wider hash table, 320 KiB.
pub type Large = Deflater<65536, 32768, 32768, 16384>;
/// The 32 KiB window in 224 KiB.
pub type Standard = Deflater<65536, 16384, 32768, 8192>;
/// An 8 KiB window in 56 KiB, for bodies that are small or many.
pub type Small = Deflater<16384, 4096, 8192, 2048>;
/// The 32 KiB window with no chains, 160 KiB. Every level searches one
/// candidate, so this is for [`Level::Fastest`].
pub type Single = Deflater<65536, 16384, 1, 8192>;

impl<const W: usize, const H: usize, const C: usize, const S: usize> Deflater<W, H, C, S> {
    const SIZES: () = assert!(
        W.is_power_of_two()
            && W >= 1024
            && W <= 65536
            && H.is_power_of_two()
            && H >= 2
            && (C == W / 2 || C == 1)
            && S >= 16
            && S <= 65536
    );

    /// The history a match can reach back into.
    pub const WINDOW: usize = W / 2;

    /// An encoder at the start of a stream. Const, so a pool of them can
    /// be a static.
    pub const fn new(level: Level) -> Self {
        let () = Self::SIZES;
        Deflater {
            win: [0; W],
            head: [0; H],
            prev: [0; C],
            syms: [0; S],
            lz: Lz::new(lz::START),
            blk: Block::new(),
            bits: Bits::new(),
            raw_at: 0,
            phase: Phase::Scan,
            level,
            synced: false,
        }
    }

    /// Start a new stream, whatever state the last one was left in. Clears
    /// the block's counts and no table.
    pub fn reset(&mut self, level: Level) {
        lz::fresh(self);
        self.blk.clear();
        self.bits = Bits::new();
        self.phase = Phase::Scan;
        self.level = level;
        self.synced = false;
    }

    pub fn level(&self) -> Level {
        self.level
    }

    /// The most output `len` bytes of input and `syncs` sync flushes can
    /// come to, the final block included.
    ///
    /// A block costs no more than stored would, its bytes and five more.
    /// One is closed when its symbols or its bytes reach their limit, so
    /// every so many bytes at most, and by each flush, where a sync adds
    /// its five byte marker.
    pub const fn bound(len: usize, syncs: usize) -> usize {
        let bytes = lz::block_max(W) - 1;
        let block = if S < bytes { S } else { bytes };
        len + 5 * (len / block + 1) + 10 * syncs
    }

    /// Compress from `input` into `out`. See [`Taken`] for what comes back
    /// and [`Flush`] for what `flush` asks.
    pub fn deflate(&mut self, input: &[u8], out: &mut [u8], flush: Flush) -> Taken {
        let (mut read, mut written) = (0, 0);
        let step = run(self, input, out, flush, (&mut read, &mut written));
        Taken {
            read,
            written,
            step,
        }
    }
}

/// Phase after phase until one needs something the call does not have.
fn run<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    input: &[u8],
    out: &mut [u8],
    flush: Flush,
    (read, at): (&mut usize, &mut usize),
) -> Step {
    loop {
        if !d.bits.drain(out, at) {
            return Step::OutputFull;
        }
        let step = match d.phase {
            Phase::Scan => scan(d, input, read, flush),
            Phase::Items => emit::items(d, out, at),
            Phase::Body => emit::body(d, out, at),
            Phase::Raw => emit::raw(d, out, at),
            Phase::Done => Some(Step::Done),
        };
        if let Some(step) = step {
            return step;
        }
    }
}

/// Search what the window holds, taking input as the lookahead runs out.
/// None once a block or a marker is ready to be written.
fn scan<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    input: &[u8],
    read: &mut usize,
    flush: Flush,
) -> Option<Step> {
    let t = TUNES[d.level as usize];
    loop {
        if !lz::has_room::<W, S>(&d.lz) {
            emit::build(d, false);
            return None;
        }
        let look = d.lz.end - d.lz.s;
        if look < lz::LOOKAHEAD && *read < input.len() {
            lz::pull(d, input, read);
            continue;
        }
        if look < lz::LOOKAHEAD && flush == Flush::None {
            return Some(Step::NeedInput);
        }
        if look == 0 {
            return close(d, flush);
        }
        // With a flush asked and the input all here, the last positions
        // are searched with what lookahead there is.
        let need = if look < lz::LOOKAHEAD {
            1
        } else {
            lz::LOOKAHEAD
        };
        if t.held {
            lz::lazy(d, need, t);
        } else {
            lz::greedy(d, need, t);
        }
    }
}

/// All input is searched and a flush was asked.
fn close<const W: usize, const H: usize, const C: usize, const S: usize>(
    d: &mut Deflater<W, H, C, S>,
    flush: Flush,
) -> Option<Step> {
    lz::settle(d);
    if flush == Flush::Finish {
        emit::build(d, true);
        return None;
    }
    if d.lz.nsym > 0 {
        emit::build(d, false);
        return None;
    }
    if d.synced {
        return Some(Step::NeedInput);
    }
    emit::mark(d);
    None
}

#[cfg(test)]
mod tests;
