use thiserror::Error;

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ResamplerBuildError {
    #[error("resampler backend {backend} does not accept {domain:?} {bits}-bit PCM")]
    UnsupportedFormat {
        backend: &'static str,
        domain: kithara_sample::SampleDomain,
        bits: u16,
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

    #[error("resampler backend failed during {op}: {detail}")]
    Backend { op: &'static str, detail: String },
}
