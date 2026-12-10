mod audio;
mod segment;

pub use audio::{AudioChunk, AudioChunkInfo};
pub use segment::SegmentId;

pub use crate::source_span::{SourceElapsed, SourceInverse, SourceSpan, SourceStep, SourceSteps};

#[cfg(test)]
mod tests;
