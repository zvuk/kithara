#![forbid(unsafe_code)]

extern crate self as kithara;

#[cfg(feature = "audio")]
pub mod audio {
    pub use kithara_audio::*;
}

#[cfg(feature = "analysis")]
pub mod analysis {
    pub use kithara_analysis::*;
}

#[cfg(feature = "waveform")]
pub mod waveform {
    pub use kithara_waveform::*;
}

#[cfg(feature = "beat")]
pub mod beat {
    pub use kithara_beat::*;
    pub use kithara_sync::Meter;
}

#[cfg(feature = "broadcast")]
pub mod broadcast {
    pub use kithara_broadcast::*;
}

#[cfg(feature = "bufpool")]
/// Typed buffer pools with one shared region budget.
///
/// ```
/// use kithara::bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
///
/// #[derive(Pool)]
/// struct Pools {
///     bytes: PoolSlot<u8>,
/// }
///
/// let pools = Pools::builder(OverallBudget(1024))
///     .bytes(PoolConfig::builder().max_buffers(32).build())
///     .build()
///     .unwrap();
/// assert_eq!(pools.get_with_len::<u8>(4).unwrap().len(), 4);
/// ```
pub mod bufpool {
    pub use kithara_bufpool::*;
}

#[cfg(feature = "blob")]
pub mod blob {
    pub use kithara_blob::*;
}

#[cfg(feature = "command")]
pub mod command {
    pub use kithara_command::*;
}

#[cfg(feature = "config")]
pub mod config {
    pub use kithara_config::*;
}

#[cfg(feature = "decode")]
pub mod decode {
    pub use kithara_decode::*;
}

#[cfg(feature = "dsp")]
pub mod dsp {
    pub use kithara_dsp::*;
}

#[cfg(feature = "effects")]
pub mod effects {
    pub use kithara_effects::*;
}

#[cfg(feature = "encode")]
pub mod encode {
    pub use kithara_encode::*;
}

#[cfg(feature = "output")]
pub mod output {
    pub use kithara_output::*;
}

#[cfg(feature = "record")]
pub mod record {
    pub use kithara_record::*;
}

#[cfg(feature = "events")]
pub mod events {
    pub use kithara_events::*;
}

#[cfg(feature = "host")]
pub mod host {
    pub use kithara_host::*;
}

#[cfg(feature = "key")]
pub mod key {
    pub use kithara_key::*;
}

#[cfg(feature = "platform")]
pub mod platform {
    pub use kithara_platform::*;
}

#[cfg(feature = "play")]
pub mod play {
    pub use kithara_play::*;
}

#[cfg(feature = "render")]
pub mod render {
    pub use kithara_render::*;
}

#[cfg(feature = "resampler")]
pub mod resampler {
    pub use kithara_resampler::*;
}

#[cfg(feature = "ring")]
pub mod ring {
    pub use kithara_ring::*;
}

#[cfg(feature = "sampler")]
pub use kithara_sampler as sampler;

#[cfg(feature = "signal")]
pub mod signal {
    pub use kithara_signal::*;
}

#[cfg(feature = "sync")]
pub mod sync {
    pub use kithara_sync::*;
}

#[cfg(feature = "queue")]
pub mod queue {
    pub use kithara_queue::*;
}

#[cfg(feature = "link")]
pub mod link {
    pub use kithara_link::*;
}

#[cfg(feature = "download")]
pub mod download {
    pub use kithara_download::*;
}

#[cfg(feature = "pack")]
pub mod pack {
    pub use kithara_pack::*;
}

#[cfg(feature = "stream")]
pub mod stream {
    pub use kithara_stream::*;
}

#[cfg(feature = "stretch")]
pub mod stretch {
    pub use kithara_stretch::*;
}

#[cfg(feature = "ui")]
pub mod ui {
    pub use kithara_ui::*;
}

#[cfg(feature = "usdt")]
pub mod usdt {
    pub use kithara_test_utils::probe::operation_id;
}

#[cfg(feature = "warp")]
pub mod warp {
    pub use kithara_warp::*;
}

#[cfg(feature = "worker")]
pub mod worker {
    pub use kithara_worker::*;
}

#[cfg(feature = "file")]
pub mod file {
    pub use kithara_file::*;
}

#[cfg(feature = "abr")]
pub mod abr {
    pub use kithara_abr::*;
}

#[cfg(feature = "drm")]
pub mod drm {
    pub use kithara_drm::*;
}

#[cfg(feature = "hls")]
pub mod hls {
    pub use kithara_hls::*;
}

#[cfg(feature = "assets")]
pub mod assets {
    pub use kithara_assets::*;
}

#[cfg(feature = "net")]
pub mod net {
    pub use kithara_net::*;
}

#[cfg(feature = "storage")]
pub mod storage {
    pub use kithara_storage::*;
}

pub use kithara_test_macros::{
    allow_block, mock, no_block, rtsan_forbid_blocking, test_utils_flash as flash,
};
#[cfg(feature = "test")]
pub use kithara_test_macros::{fixture, test};
#[cfg(feature = "warp")]
pub use kithara_warp::StretchKind;

#[cfg(feature = "mock")]
pub mod mock {
    #[cfg(feature = "audio")]
    pub use kithara_audio::mock::*;
    #[cfg(feature = "decode")]
    pub use kithara_decode::mock::*;
    #[cfg(feature = "play")]
    pub use kithara_play::mock::*;
    #[cfg(feature = "stream")]
    pub use kithara_stream::mock::*;
    #[cfg(feature = "beat")]
    pub use {
        kithara_beat::{BeatGridModel, BeatGridState},
        kithara_sync::Meter,
    };
}

#[cfg(all(doctest, feature = "queue"))]
#[doc = include_str!("../README.md")]
mod readme {}
