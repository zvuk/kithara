#![deny(unsafe_code)]
//! Decoded-audio signal values and pure sample/time math.

mod approach;
mod buffer;
mod chunk;
mod coverage;
mod error;
mod fader;
mod frame_pair;
mod revision;
mod sample;
mod session;
mod source_span;
mod spec;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod time;
mod units;

pub use approach::ExponentialApproach;
pub use buffer::{
    FrameSamples, Interleaved, InterleavedStorage, InterleavedView, Planar, PlanarBuffer, PlanarRef,
    PlanarStorage, PlanarView, PlaneStorage,
};
pub use chunk::{
    AudioChunk, AudioChunkInfo, Chunk, SegmentId, SourceElapsed, SourceInverse, SourceSpan, SourceStep,
    SourceSteps,
};
pub use coverage::{FrameCoverage, FrameSpan};
pub use error::SignalError;
pub use fader::FaderValue;
pub use frame_pair::FramePair;
pub use kithara_sample::{
    BoundSpec, Bounded, Finite, FloatSample, FullScale, I24, IntOffset, IntSample, RatioBound,
    Sample, SampleDomain, SampleError, SampleMath, SamplePolicy, SampleRepr, SampleSlice,
    SampleSliceMut, SliceError, U24,
};
pub use revision::Revision;
pub use sample::sanitize_sample;
pub use session::{Bound, OutputContext, SessionEpoch, SessionFrame, TransportRevision};
pub use source_span::Ratio;
pub use spec::{AudioSpec, ChannelLayout, Speakers};
pub use time::{rescale_frame_ceil, rescale_frame_round};
pub use units::{Count, FrameCount, Frames, SampleCount, Samples};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
