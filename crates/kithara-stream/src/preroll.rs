#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrerollHint {
    /// Scheduler must make sure this byte is fetched before seek completes.
    Required(u64),
    /// Codec does not need priming (for example FLAC, PCM, or Symphonia AAC).
    #[default]
    NotNeeded,
    /// First segment / no prior data exists to prime from.
    FirstSegment,
}
