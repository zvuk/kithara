use kithara_sample::SampleError;

/// Refusal of a prepared stateful operation. Refusal commits no state or output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StatefulError {
    /// A plane, range or prepared block size does not match.
    #[error("invalid stateful block shape")]
    Shape,
    /// A coefficient, pole or delay lies outside its admitted range.
    #[error("invalid stateful parameter")]
    Parameters,
    /// Working arithmetic or the output policy rejected a sample.
    #[error("stateful sample rejected: {0}")]
    Sample(#[from] SampleError),
}
