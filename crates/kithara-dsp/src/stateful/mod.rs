//! Arithmetic shared by typed filter and delay owners.

mod error;
mod float;
mod integer;
mod sample;
mod shape;

#[cfg(test)]
mod tests;

pub use error::StatefulError;
pub use sample::StatefulSample;
pub(crate) use shape::shape;
