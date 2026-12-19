mod audio;
mod segment;
mod typed;

pub use audio::{AudioChunk, AudioChunkInfo};
pub use segment::SegmentId;
pub use typed::Chunk;

pub use crate::source_span::{SourceElapsed, SourceInverse, SourceSpan, SourceStep, SourceSteps};

#[cfg(test)]
mod tests;
