/// Type of discontinuity in a single channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ContinuityArtifactKind {
    /// A first or second difference exceeds its local bound.
    StepClick,
    /// An abrupt edge coincides with a change in the mean.
    DcJump,
    /// A run of digital silence separates two active windows.
    DigitalDropout,
}

/// One discontinuity and its flanking RMS levels in linear units.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContinuityArtifact {
    pub channel: usize,
    /// Edge width or length of the silent run.
    pub duration_ms: f64,
    pub frame: usize,
    pub kind: ContinuityArtifactKind,
    /// Peak difference, absolute mean shift, or peak amplitude in the silent run.
    pub magnitude: f64,
    pub rms_after: f64,
    pub rms_before: f64,
}

/// Discontinuities in capture order, then channel order.
#[derive(Debug, PartialEq)]
#[must_use]
#[non_exhaustive]
pub struct ContinuityReport {
    pub artifacts: Vec<ContinuityArtifact>,
}

impl ContinuityReport {
    /// # Panics
    /// Reports the label, count and first discontinuity if the capture has defects.
    #[track_caller]
    pub fn assert_clean(&self, label: &str) {
        if let Some(first) = self.artifacts.first() {
            panic!(
                "{label}: PCM continuity failure (count {}), first {first:?}",
                self.artifacts.len()
            );
        }
    }
}
