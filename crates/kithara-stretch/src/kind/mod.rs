mod encoding;
mod operations;
/// UI label = the variant name (`Signalsmith` / `Bungee`), through `Debug`, so
/// the selector needs no per-variant `cfg` arm.
#[cfg(test)]
mod tests;
mod value;

pub use value::{BackendCapabilities, StretchKind};
