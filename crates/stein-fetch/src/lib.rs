//! Fetching URLs.
//!
//! The crate where the sans-io pieces meet a kernel. Everything below does one
//! thing and knows nothing of the others:
//!
//! ```text
//! url --> dns --> tcp --> tls --> http --> gzip --> body
//!          stein-dns  stein-io  stein-tls  stein-http  stein-flate
//! ```
//!
//! All of it runs on one thread, driven by `stein_io`, so forty feeds in
//! flight is forty operation slots rather than forty threads.
pub mod engine;
pub mod error;
pub mod resolv;

pub use engine::{Config, Done, Fetch, JobId, Lookup, Phase, Response, Validators};
pub use error::FetchError;
