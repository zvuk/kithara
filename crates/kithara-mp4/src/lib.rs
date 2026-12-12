#![forbid(unsafe_code)]

mod cursor;
mod error;
mod header;
mod layout;
mod samples;

#[cfg(test)]
mod fixture;

pub use cursor::ReadAt;
pub use error::Mp4Error;
pub use header::{
    BoxHeader, BoxHeaderError, BoxHeaderParse, MAX_BOX_HEADER_BYTES, parse_box_header,
};
pub use layout::{Fmp4Layout, Fragment};
pub use samples::{Sample, read_samples};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
