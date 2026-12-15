use std::num::NonZeroU64;

use kithara_platform::time::Duration;

/// The shape of input a reader needs before it can be constructed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReaderInput {
    /// Init-bearing container: the init header must be buffered before
    /// construction; media bytes are read later.
    InitOnly,
    /// Self-framing input: nothing is gated before construction.
    Incremental,
}

/// Bytes that must remain readable behind the reader's current position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReaderWarmup {
    /// No bytes behind the current position are required.
    None,
    /// Keep at most `max_bytes` readable behind the current position.
    ReadBehind {
        /// Maximum retained byte distance behind the current position.
        max_bytes: NonZeroU64,
    },
}

impl ReaderWarmup {
    /// Return the retained byte distance, or `None` when no warmup is needed.
    #[must_use]
    pub const fn max_bytes(self) -> Option<NonZeroU64> {
        match self {
            Self::None => None,
            Self::ReadBehind { max_bytes } => Some(max_bytes),
        }
    }
}

/// Byte-access requirements for one reader implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(get)]
pub struct ReaderProfile {
    #[field(get(copy))]
    read_ahead_bytes: NonZeroU64,
    #[field(get(copy))]
    input: ReaderInput,
    #[field(get(copy))]
    warmup: ReaderWarmup,
}

impl ReaderProfile {
    /// Create a reader profile from its construction, warmup, and read-ahead
    /// requirements.
    #[must_use]
    pub const fn new(
        input: ReaderInput,
        warmup: ReaderWarmup,
        read_ahead_bytes: NonZeroU64,
    ) -> Self {
        Self {
            read_ahead_bytes,
            input,
            warmup,
        }
    }
}

/// Playlist or container metadata resolved before playback starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(get)]
pub struct ResourceMetadata {
    #[field(get(copy))]
    duration: Option<Duration>,
    #[field(get(copy))]
    has_protected_content: bool,
    #[field(get(copy))]
    is_live: bool,
}

impl ResourceMetadata {
    /// Build resource metadata from probe facts.
    #[must_use]
    pub const fn new(
        duration: Option<Duration>,
        has_protected_content: bool,
        is_live: bool,
    ) -> Self {
        Self {
            duration,
            has_protected_content,
            is_live,
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn profile_exposes_reader_requirements() {
        let warmup_bytes = NonZeroU64::new(4_096).expect("non-zero warmup");
        let read_ahead_bytes = NonZeroU64::new(32 * 1_024).expect("non-zero read ahead");
        let profile = ReaderProfile::new(
            ReaderInput::InitOnly,
            ReaderWarmup::ReadBehind {
                max_bytes: warmup_bytes,
            },
            read_ahead_bytes,
        );

        assert_eq!(profile.input(), ReaderInput::InitOnly);
        assert_eq!(
            profile.warmup(),
            ReaderWarmup::ReadBehind {
                max_bytes: warmup_bytes,
            }
        );
        assert_eq!(profile.warmup().max_bytes(), Some(warmup_bytes));
        assert_eq!(profile.read_ahead_bytes(), read_ahead_bytes);
    }

    #[kithara::test]
    fn metadata_exposes_probed_properties() {
        let duration = Some(Duration::from_secs(12));
        let metadata = ResourceMetadata::new(duration, true, false);
        assert_eq!(metadata.duration(), duration);
        assert!(metadata.has_protected_content());
        assert!(!metadata.is_live());
    }
}
