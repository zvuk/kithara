//! Arithmetic shared by typed filter and delay owners.

mod error;
mod float;
mod integer;
mod sample;
mod shape;
#[cfg(test)]
mod tests;

pub use error::StatefulError;
pub use sample::{PreparedStorage, StatefulSample};
pub(crate) use shape::{channel_window_len, shape, validate_fraction};
