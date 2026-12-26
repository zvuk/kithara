pub mod consts;
mod directory;
pub mod lock;

pub use consts::{FILE, HEARTBEAT};
pub use directory::{Eviction, Lease, Protocol, evict, hold};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
