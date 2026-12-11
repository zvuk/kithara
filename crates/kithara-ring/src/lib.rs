#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

mod ring;
mod storage;

pub use ring::{Ring, RingCons, RingHalves, RingProd, split};
pub use storage::OwnedSlice;
