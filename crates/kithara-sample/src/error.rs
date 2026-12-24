use thiserror::Error;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Error)]
pub enum SampleError {
    #[error("non-finite floating-point sample")]
    NonFinite,
    #[error("sample value outside policy range")]
    OutOfRange,
    #[error("invalid sample range policy bound")]
    InvalidPolicy,
    #[error("raw carrier violates sample representation invariant")]
    InvalidRawCarrier,
    #[error("checked sample arithmetic overflow")]
    ArithmeticOverflow,
    #[error("division by zero in sample arithmetic")]
    DivideByZero,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Error)]
pub enum SliceError {
    #[error("invalid sample range policy: {source}")]
    InvalidPolicy {
        #[source]
        source: SampleError,
    },
    #[error("invalid sample at index {index}: {source}")]
    InvalidElement {
        index: usize,
        #[source]
        source: SampleError,
    },
    #[error("slice length mismatch: destination has {dst}, source has {src}")]
    LengthMismatch { dst: usize, src: usize },
}
