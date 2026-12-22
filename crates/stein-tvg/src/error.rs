//! Everything decoding, encoding or drawing can refuse.

use core::fmt;
use stein_arena::ArenaError;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TvgError {
    /// The file ends inside the field starting at `at`.
    Truncated {
        at: usize,
    },
    BadMagic,
    BadVersion(u8),
    /// The coordinate range field holds the unused value 3.
    BadRange,
    /// Custom colours are defined outside the format, so they cannot be read.
    CustomColors,
    /// A width or height of 0 means 2^32 under the enhanced range, which a u32 cannot hold.
    SizeOverflow,
    /// A VarUInt longer than five bytes or wider than 32 bits.
    BadVarUInt {
        at: usize,
    },
    BadCommand {
        at: usize,
        byte: u8,
    },
    /// Style kind 3 is unused.
    BadStyle {
        at: usize,
    },
    BadColorIndex {
        at: usize,
        index: u32,
    },
    /// A rectangle with no area.
    BadRect {
        at: usize,
    },
    /// A table outgrew its reservation.
    Arena(ArenaError),
    /// A value that does not fit the document's coordinate range and scale.
    OutOfRange {
        value: f32,
    },
    /// Outline commands hold at most 64 elements, other counts at most 2^32.
    TooMany {
        count: usize,
    },
    /// A command indexes past the end of a table.
    BadIndex,
    /// The output slice is shorter than the size and stride need.
    OutputTooSmall {
        need: usize,
        have: usize,
    },
}

impl fmt::Display for TvgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { at } => write!(f, "truncated at byte {at}"),
            Self::BadMagic => write!(f, "not a TinyVG file"),
            Self::BadVersion(v) => write!(f, "unsupported version {v}"),
            Self::BadRange => write!(f, "unknown coordinate range"),
            Self::CustomColors => write!(f, "custom colour encoding"),
            Self::SizeOverflow => write!(f, "image size does not fit 32 bits"),
            Self::BadVarUInt { at } => write!(f, "bad VarUInt at byte {at}"),
            Self::BadCommand { at, byte } => write!(f, "unknown command {byte:#04x} at byte {at}"),
            Self::BadStyle { at } => write!(f, "unknown style kind at byte {at}"),
            Self::BadColorIndex { at, index } => {
                write!(f, "colour {index} out of the table at byte {at}")
            }
            Self::BadRect { at } => write!(f, "empty rectangle at byte {at}"),
            Self::Arena(e) => write!(f, "{e}"),
            Self::OutOfRange { value } => write!(f, "{value} does not fit the coordinate range"),
            Self::TooMany { count } => write!(f, "{count} elements is too many for the command"),
            Self::BadIndex => write!(f, "command indexes past a table"),
            Self::OutputTooSmall { need, have } => {
                write!(f, "output holds {have} bytes, {need} needed")
            }
        }
    }
}

impl std::error::Error for TvgError {}

impl From<ArenaError> for TvgError {
    fn from(e: ArenaError) -> Self {
        TvgError::Arena(e)
    }
}
