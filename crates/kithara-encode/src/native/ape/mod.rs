mod encode;
#[cfg(windows)]
mod utf16;
#[cfg(not(windows))]
mod utf32;

pub(crate) use encode::encode;
#[cfg(windows)]
use utf16::{WideChar, wide_path};
#[cfg(not(windows))]
use utf32::{WideChar, wide_path};
