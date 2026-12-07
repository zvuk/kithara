mod graph;
mod modules;
mod resolve;

pub use graph::{DeclarationIndex, DeclarationKey};
pub use modules::known_attrs;

#[cfg(test)]
mod tests;
