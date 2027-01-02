use thiserror::Error;

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ResamplerBuildError {
    #[error("resampler scratch allocation failed: {0}")]
    Pool(#[from] kithara_bufpool::PoolError),

    #[error("resampler backend {backend} does not accept {domain:?} {bits}-bit PCM")]
    UnsupportedFormat {
        backend: &'static str,
        domain: kithara_sample::SampleDomain,
        bits: u16,
    },

    #[error(
        "resampler backend {backend} accepts {domain:?} {bits}-bit PCM without native precision"
    )]
    UnqualifiedPrecision {
        backend: &'static str,
        domain: kithara_sample::SampleDomain,
        bits: u16,
    },

    #[error("resampler backend {backend} reports {state:?} dither for {domain:?} {bits}-bit PCM")]
    HiddenDither {
        backend: &'static str,
        domain: kithara_sample::SampleDomain,
        bits: u16,
        state: crate::BackendDither,
    },

    #[error("invalid {resource} sample rate for resampler: {rate}")]
    InvalidSampleRate { resource: &'static str, rate: u32 },

    #[error("invalid resampler options: {detail}")]
    InvalidOptions { detail: &'static str },

    #[error("invalid {resource} ratio for resampler: {ratio}")]
    InvalidRatio { resource: &'static str, ratio: f64 },

    #[error("resampler backend {backend} does not support {mode} mode")]
    UnsupportedMode {
        backend: &'static str,
        mode: &'static str,
    },

    #[error("resampler backend {backend} construction failed: {detail}")]
    BackendBuild {
        backend: &'static str,
        detail: String,
    },
}

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ResamplerError {
    #[error("invalid resampler buffer: {detail}")]
    InvalidBuffer { detail: &'static str },

    #[error("resampler sample buffer allocation failed: {0}")]
    Pool(#[from] kithara_bufpool::PoolError),

    #[cfg(feature = "resample-glide")]
    #[error("ratio outside the configured Glide range: {0}")]
    InvalidRatio(f64),

    #[cfg(feature = "resample-glide")]
    #[error("glide anti-alias filter failed: {0}")]
    Filter(#[from] kithara_dsp::filter::FilterError),

    #[cfg(feature = "resample-glide")]
    #[error("glide interpolation failed: {0}")]
    Interpolation(#[from] kithara_dsp::interp::InterpError),

    #[cfg(feature = "resample-glide")]
    #[error("glide arithmetic failed: {0}")]
    Stateful(#[from] kithara_dsp::filter::StatefulError),

    #[cfg(feature = "resample-glide")]
    #[error("glide sample rejected: {0}")]
    Sample(#[from] kithara_sample::SampleError),

    #[error("resampler backend failed during {op}: {detail}")]
    Backend { op: &'static str, detail: String },
}
