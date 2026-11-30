mod bench;
mod cli;
pub mod compare;
mod evidence;
mod gecko;
mod lanes;
mod list;
mod matrix;
mod profile;
mod report;
mod slow;
#[cfg(test)]
mod testing;
mod trace;

pub use cli::{PerfArgs, run};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
