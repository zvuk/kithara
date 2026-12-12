pub(crate) mod demuxer;
pub(crate) mod parsing;
pub(crate) mod reader;
mod sample;

pub(crate) use demuxer::Fmp4SegmentDemuxer;

#[cfg(all(
    test,
    any(feature = "symphonia", apple_backend, android_backend),
    not(target_arch = "wasm32")
))]
pub(crate) mod test_layout;

#[cfg(all(
    test,
    any(feature = "symphonia", apple_backend, android_backend),
    not(target_arch = "wasm32")
))]
mod tests;
