//! Byte-level, comment-preserving source edit engine.
//!
//! `syn::parse_file` drops non-doc `//` and `/* */` comments, so fixers operate
//! on byte spans instead of AST round-trips. Invariant I1: any item deletion or
//! edit must expand its span to attached trivia or leave surrounding comments
//! intact without orphaning them.

pub mod block;
mod outcome;
pub mod rewriter;
#[cfg(test)]
mod tests;

pub use block::{
    BlockRange, ExpansionError, deletion_range, expand_blocks, leading_trivia_start, line_start,
};
pub use outcome::FixOutcome;
pub use rewriter::SourceRewriter;
