pub mod baseline;
pub mod exclude;
pub mod fix;
pub mod imports;
pub mod parse;
pub mod report;
pub mod scan;
pub mod source_identity;
pub mod suppress;
pub mod verdict_cache;
pub mod violation;
pub mod walker;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(doctest)]
#[doc = include_str!("fix/README.md")]
mod fix_readme {}
