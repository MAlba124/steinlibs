#![doc = include_str!("../README.md")]
#![forbid(clippy::disallowed_methods)]
#![warn(missing_docs)]

#[cfg(feature = "driver")]
pub mod buf;
#[cfg(feature = "driver")]
pub mod dir;
#[cfg(feature = "driver")]
pub mod driver;
pub mod error;
mod fd_table;
#[cfg(feature = "driver")]
pub mod file;
pub mod msg;
#[cfg(feature = "driver")]
pub mod net;
#[cfg(feature = "driver")]
pub mod op;
mod pinned;
pub mod queue;
#[cfg(all(test, sim))]
mod sim;
#[cfg(feature = "driver")]
pub mod whole;

#[cfg(feature = "driver")]
pub use buf::{Buf, BufId, Bufs};
#[cfg(feature = "driver")]
pub use driver::{Io, Mailbox, POSITION, Peer, Region, Shared, Storage, Waker};
pub use error::{IoError, PoolFull};
#[cfg(feature = "driver")]
pub use file::{FileMeta, encode as encode_meta, meta};
#[cfg(feature = "driver")]
pub use net::UnixAddr;
#[cfg(feature = "driver")]
pub use op::{Completion, Kind, Op, OpId};
/// Resolve flags for [`queue::Op::Open2`], `rustix`'s on Linux and the same values elsewhere.
pub use queue::ResolveFlags;
pub use queue::{Backend, CWD, RingFlags};
/// Flags and mode for [`queue::Op::Open`].
pub use rustix::fs::{Mode, OFlags};
/// The error of every operation result, `rustix`'s, re-exported so callers match the
/// version this crate builds with.
pub use rustix::io::Errno;
