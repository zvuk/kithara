#![forbid(unsafe_code)]

//! File streaming implementation for progressive HTTP downloads.

mod config;
mod coord;
mod error;
mod event;
mod reservation;
mod session;
mod stream;
pub use config::{FileConfig, FileConfigPatch, FileSrc};
pub use event::{FileError, FileEvent, FileIoError, FileReaderEvent, TotalBytesSource};
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
pub use reservation::FileReservation;
pub use stream::{File, source_extension};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
