pub mod cargo;
pub mod common;
pub mod consts;
pub mod ctx;
pub mod io;
pub mod junit;
pub mod lease;
pub mod lock;
pub mod manifest;
pub mod sccache;
pub mod scope;
pub mod stages;
pub mod util;
pub mod verdict;

pub use ctx::Ctx;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
