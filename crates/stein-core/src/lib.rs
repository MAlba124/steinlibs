#![doc = include_str!("../README.md")]
#![no_std]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

// std only for the test harness.
#[cfg(test)]
extern crate std;

pub mod buf;
pub mod handle;
pub mod keyed;
