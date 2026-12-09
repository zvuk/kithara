use crate::BlobError;

/// A finite gated loudness summary and the measured intersample peak.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct LoudnessSummary {
    integrated_lufs: f32,
    true_peak_dbtp: f32,
    lra_lu: Option<f32>,
}

impl LoudnessSummary {
    /// Validate finite levels and an optional nonnegative loudness range.
    ///
    /// # Errors
    /// Returns corruption for nonfinite levels or an invalid loudness range.
    pub fn new(
        integrated_lufs: f32,
        true_peak_dbtp: f32,
        lra_lu: Option<f32>,
    ) -> Result<Self, BlobError> {
        if !integrated_lufs.is_finite()
            || !true_peak_dbtp.is_finite()
            || lra_lu.is_some_and(|range| !range.is_finite() || range < 0.0)
        {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            integrated_lufs,
            true_peak_dbtp,
            lra_lu,
        })
    }

    #[must_use]
    pub const fn integrated_lufs(self) -> f32 {
        self.integrated_lufs
    }

    #[must_use]
    pub const fn true_peak_dbtp(self) -> f32 {
        self.true_peak_dbtp
    }

    #[must_use]
    pub const fn lra_lu(self) -> Option<f32> {
        self.lra_lu
    }
}

/// Inclusive first and last active source frames at the stated RMS threshold.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ActiveBounds {
    first_sound_frame: u64,
    last_sound_frame: u64,
    threshold_dbfs: f32,
}

impl ActiveBounds {
    /// # Errors
    /// Returns corruption for reversed frames or a nonfinite threshold.
    pub fn new(
        first_sound_frame: u64,
        last_sound_frame: u64,
        threshold_dbfs: f32,
    ) -> Result<Self, BlobError> {
        if first_sound_frame > last_sound_frame || !threshold_dbfs.is_finite() {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            first_sound_frame,
            last_sound_frame,
            threshold_dbfs,
        })
    }

    #[must_use]
    pub const fn first_sound_frame(self) -> u64 {
        self.first_sound_frame
    }

    #[must_use]
    pub const fn last_sound_frame(self) -> u64 {
        self.last_sound_frame
    }

    #[must_use]
    pub const fn threshold_dbfs(self) -> f32 {
        self.threshold_dbfs
    }
}
