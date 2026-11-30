//! BitTorrent without sockets, clocks or threads.
//!
//! ```text
//! .torrent --> metainfo --> Swarm <-- peer bytes in
//!                            |
//!                            +--> bytes to send, per peer
//!                            +--> events: piece verified, upload wanted
//!                            +--> the next deadline
//! ```
//!
//! The shape is the one `stein-http` uses: hand the [`Swarm`] bytes a peer
//! sent and the time, take back bytes to send and events that happened. Every
//! test in this crate runs two or more swarms against each other in process,
//! which is also how a stalled download will be reproduced later.
//!
//! Memory comes from the caller. A swarm borrows its peer table, bitfields,
//! piece state and piece assembly buffers from a [`Storage`], so the ceiling
//! on peers and on pieces in flight is a decision the application makes once.
//! [`HeapStorage`] is that decision for an application with an allocator.
//!
//! What is here: the v1 metainfo, the wire protocol, rarest first picking
//! with endgame, request pipelining, choking with a fixed number of upload
//! slots, and SHA-1 verification. What is not, yet: trackers, DHT, the
//! extension protocol, encryption and uTP.

pub mod bits;
pub mod extension;
pub mod magnet;
pub mod metafetch;
pub mod metainfo;
pub mod pieces;
pub mod swarm;
pub mod wire;

pub use magnet::{Magnet, MagnetError};
pub use metafetch::{MetaError, MetaFetch};
pub use metainfo::{Metainfo, MetainfoError};
pub use swarm::{
    Config, Event, HeapStorage, Millis, Peer, PeerId, Reason, Storage, Swarm, SwarmError, Torrent,
    Transmit,
};
pub use wire::{Handshake, Message, WireError};

/// Blocks are requested in this size, which every client uses and most
/// refuse to exceed.
pub const BLOCK: u32 = 16 * 1024;
