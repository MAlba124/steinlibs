//! Local time without a libc: TZif bytes, POSIX TZ rules, civil dates and
//! strftime.
//!
//! ```text
//! /etc/localtime bytes --> Tz::parse --> tz.local(t) --> Local --> format
//! ```
//!
//! [`Tz`] reads a TZif file in place: the transition table stays in the
//! caller's bytes, big endian as written, and a lookup is a binary search
//! that decodes the few entries it touches. Current tzdata ships slim files
//! whose table stops decades ago and leaves every recent year to the POSIX
//! rule at the end, so both halves are read. Only the `Mm.w.d` rule form is
//! evaluated, which is what every zone with daylight saving uses today;
//! anything else counts as standard time.
//!
//! [`format()`] is strftime's common subset in English, written into the
//! caller's buffer.
//!
//! Reading the file and the clock is the caller's. `no_std`, no `alloc`,
//! no `unsafe`.

#![no_std]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

#[cfg(test)]
extern crate std;

pub mod civil;
pub mod format;
pub mod tz;

pub use civil::{Civil, days_from_civil};
pub use format::{Full, format};
pub use tz::{Local, Rule, Switch, Tz, TzError, Zone, parse_rule};
