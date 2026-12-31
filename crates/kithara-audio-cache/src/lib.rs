//! Immutable pooled audio pages. Mutation and window retirement run off RT.
#![forbid(unsafe_code)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

mod cache;
mod contract;
mod disk;
mod reader;
mod timeline;
mod writer;

pub use cache::{
    AudioCache, ConversionLaw, ConversionPolicy, ConversionProvenance, PageKey, SamplePrepare,
};
pub use contract::{
    AudioCacheConfig, AudioProducer, CacheElement, CacheError, CacheWritePolicy,
    MaterializationKey, TrackScope,
};
pub use disk::{AudioDisk, DiskCodec, DiskRetentionPolicy, SpillStatus, WirePolicy, WireRepr};
pub use reader::{
    AudioCacheReader, MaterializedAudio, PageMiss, PageView, ReadOutcome, ReservedAudio,
};
pub use timeline::{PacketTimeline, ScanReuse};
pub use writer::{AudioCacheWriter, WriteStatus};
