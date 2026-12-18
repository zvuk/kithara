mod compression;
mod coverage;
pub use coverage::{CoverageRead, CoverageWrite};
mod frame;
mod read;
mod write;

pub use compression::{deflate, inflate};
pub use frame::{Blob, BlobError, MAX_PREALLOC, from_bytes, to_bytes, write_to};
pub use read::Reader;
pub use write::Writer;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
