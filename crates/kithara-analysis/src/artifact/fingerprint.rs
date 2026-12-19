use bon::Builder;
use kithara_platform::sync::Arc;

/// What produced a snapshot, per artifact. The tags are separate so a change
/// to one analyzer's configuration cannot invalidate another's stored results.
#[derive(Builder, Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct AnalysisFingerprint {
    #[builder(into)]
    beat: Option<Arc<str>>,
    #[builder(into)]
    waveform: Option<Arc<str>>,
    #[builder(into)]
    key: Option<Arc<str>>,
    #[builder(into)]
    energy: Option<Arc<str>>,
    #[builder(into)]
    loudness: Option<Arc<str>>,
    #[builder(into)]
    local_peak_rms: Option<Arc<str>>,
    #[builder(into)]
    bounds: Option<Arc<str>>,
    #[builder(into)]
    weighted_loudness: Option<Arc<str>>,
}

impl AnalysisFingerprint {
    /// Beat backend, model, and artifact semantics.
    #[must_use]
    pub fn beat(&self) -> Option<&str> {
        self.beat.as_deref()
    }

    /// Active-window geometry and RMS threshold.
    #[must_use]
    pub fn bounds(&self) -> Option<&str> {
        self.bounds.as_deref()
    }

    /// Shared LR4 power window geometry and quantization.
    #[must_use]
    pub fn energy(&self) -> Option<&str> {
        self.energy.as_deref()
    }

    /// Key estimator configuration and state version.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// Local unweighted peak and RMS method, profile, and delay identity.
    #[must_use]
    pub fn local_peak_rms(&self) -> Option<&str> {
        self.local_peak_rms.as_deref()
    }

    /// Loudness weighting, gating and true-peak measurement law.
    #[must_use]
    pub fn loudness(&self) -> Option<&str> {
        self.loudness.as_deref()
    }

    /// Waveform analyzer configuration.
    #[must_use]
    pub fn waveform(&self) -> Option<&str> {
        self.waveform.as_deref()
    }

    /// K-weighting method, window cadence, and source-state identity.
    #[must_use]
    pub fn weighted_loudness(&self) -> Option<&str> {
        self.weighted_loudness.as_deref()
    }
}
