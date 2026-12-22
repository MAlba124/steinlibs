//! TinyVG, the binary vector format at <https://tinyvg.tech>.
//!
//! ```text
//! bytes ──decode──► Doc (flat tables) ──Raster──► u8 mask or RGBA8
//!   ▲                 │
//!   └─────encode──────┘
//! ```
//!
//! A [`Doc`] is a set of tables on arena reservations: colours, commands and
//! the points, rectangles, path segments, nodes and node values the commands
//! index into. Decoding clears and refills them, so one `Doc` reused across
//! files allocates nothing after the first.
//!
//! [`Raster`] draws a `Doc` at any pixel size on the CPU. Fills are signed
//! area accumulation folded by the even-odd rule, lines are the exact
//! distance to a round capped capsule, so both are anti-aliased analytically
//! with no supersampling. A single colour icon is drawn as a coverage mask
//! and tinted where it is used, the way glyphs are. Anything else is drawn
//! as straight alpha RGBA.
//!
//! [`build`] makes a `Doc` in code, for a converter writing TinyVG at build
//! time.
//!
//! Where the spec text is loose, the reference SDK decides: arc centres and
//! radius fallback, the ellipse transform, how a node's line width carries
//! along a path. Two deliberate departures from that renderer: the lines of
//! one command are one shape, the union the spec describes, so a translucent
//! polyline does not darken at its joints, and gradients interpolate in
//! linear light as the spec says.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

pub mod build;
pub mod decode;
pub mod doc;
pub mod encode;
pub mod error;
mod flatten;
pub mod paint;
mod raster;

pub use decode::decode;
pub use doc::{
    ColorEncoding, Command, Doc, Gradient, Header, Kind, Node, Op, Point, Range, Rect, Segment,
    Style,
};
pub use encode::encode;
pub use error::TvgError;
pub use paint::Raster;

#[cfg(test)]
mod tests;
