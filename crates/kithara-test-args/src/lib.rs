mod args;

pub use args::{TestArgs, TestFlags};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
