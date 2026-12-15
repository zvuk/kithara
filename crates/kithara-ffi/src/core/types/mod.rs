mod beat_grid;
pub use beat_grid::{
    FfiBeatGridFormat, FfiBeatGridSource, FfiSyncSnapshot, FfiSyncStatus, FfiTrackSync,
};
mod convert;
mod crossfade;
mod failure;
pub(crate) use convert::peak_bitrate_cap;
pub use crossfade::FfiCrossfadeGains;
pub use failure::{FfiSourceFailure, FfiSourceFailureKind};
mod records;

#[cfg(not(target_arch = "wasm32"))]
pub use records::FfiOutputLevels;
pub use records::{
    FfiAbrMode, FfiActionAtItemEnd, FfiAdvanceReason, FfiAudioCodecKind, FfiCancelReason,
    FfiContainerKind, FfiCrossfadeCurve, FfiCrossfadeLength, FfiCrossfadeSettings,
    FfiDecodeErrorClass, FfiDecodeErrorKind, FfiDecoderBackend, FfiDecoderChangeCause,
    FfiDuckingMode, FfiError, FfiEvictReason, FfiFrameDomain, FfiInterruptionKind, FfiItemConfig,
    FfiItemEvent, FfiItemLoadResult, FfiItemState, FfiItemStatus, FfiKeyFailureStage,
    FfiKeyOptions, FfiKeyRule, FfiKeySource, FfiPlaybackOrder, FfiPlaybackResamplerKind,
    FfiPlayerEvent, FfiPlayerSnapshot, FfiPlayerStatus, FfiRepeatMode, FfiResamplerKind,
    FfiRouteChangeReason, FfiStretchBackendKind, FfiTimeControlStatus, FfiTimeRange,
    FfiTotalBytesSource, FfiTrackFailureKind, FfiTrackMetadata, FfiTrackStatus, FfiTransition,
    FfiVariant, duration_to_seconds,
};
