//! Bounded optional container tags, read before backend initialization.
mod artwork;
mod containers;
mod extract;
mod id3;
#[cfg(test)]
mod tests;

pub(crate) use extract::extract;
#[cfg(feature = "symphonia")]
pub(crate) use extract::options;
