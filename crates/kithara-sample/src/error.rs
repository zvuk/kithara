//! Error types for scalar sample admission, arithmetic, and slice validation.

use thiserror::Error;

/// Failure constructing, validating, or computing a scalar [`crate::Sample`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Error)]
pub enum SampleError {
    /// Floating-point operand or input was `NaN`, `+inf`, or `-inf`.
    #[error("non-finite floating-point sample")]
    NonFinite,
    /// Value fell outside the active range policy bounds.
    #[error("sample value outside policy range")]
    OutOfRange,
    /// Range policy bound was non-positive, non-finite, or exceeded `FullScale`.
    #[error("invalid sample range policy bound")]
    InvalidPolicy,
    /// Raw bit carrier violated representation invariants (for example `I24`/`U24` upper bits).
    #[error("raw carrier violates sample representation invariant")]
    InvalidRawCarrier,
    /// Checked arithmetic overflowed the representation or finite float range.
    #[error("checked sample arithmetic overflow")]
    ArithmeticOverflow,
    /// Checked floating-point division attempted to divide by zero.
    #[error("division by zero in sample arithmetic")]
    DivideByZero,
}

/// Failure admitting a raw slice or executing a block operation.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Error)]
pub enum SliceError {
    /// Range policy bound was invalid before any elements were admitted.
    #[error("invalid sample range policy: {source}")]
    InvalidPolicy {
        #[source]
        source: SampleError,
    },
    /// Element at `index` failed representation, policy, or arithmetic checks.
    #[error("invalid sample at index {index}: {source}")]
    InvalidElement {
        index: usize,
        #[source]
        source: SampleError,
    },
    /// Multi-slice block operation received slices of different lengths.
    #[error("slice length mismatch: destination has {dst}, source has {src}")]
    LengthMismatch { dst: usize, src: usize },
}
