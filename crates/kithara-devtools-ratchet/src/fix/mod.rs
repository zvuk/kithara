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
