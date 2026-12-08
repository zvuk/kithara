use kithara_dsp::{delay::DelayError, filter::FilterError};

/// Why the feedback comb could not process its planes.
#[derive(Debug, thiserror::Error)]
pub(super) enum CombError {
    #[error("the history refused the comb: {0}")]
    Delay(#[from] DelayError),
    #[error("the loop filter refused the planes: {0}")]
    Filter(#[from] FilterError),
}
