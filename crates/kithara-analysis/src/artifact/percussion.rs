use kithara_platform::sync::Arc;
use num_traits::ToPrimitive;

use crate::consts;

/// One sparse physical percussion event on the source-frame axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PercussionEvent {
    frame: u64,
    kick_raw: u16,
    snare_raw: u16,
    accent_raw: u16,
}

impl PercussionEvent {
    /// Linear bar-level harmonic/energy accent strength (`0.0` when absent).
    #[must_use]
    pub fn accent(&self) -> f32 {
        Self::decode_f32(self.accent_raw)
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) const fn accent_raw(&self) -> u16 {
        self.accent_raw
    }

    fn decode_f32(raw: u16) -> f32 {
        const DB_BASE: f64 = 10.0;
        if raw == 0 {
            return 0.0;
        }
        let norm = f64::from(raw.saturating_sub(1)) / consts::PERCUSSION_RAW_MAX;
        let db = norm.mul_add(consts::PERCUSSION_DB_SPAN, consts::PERCUSSION_MIN_DB);
        DB_BASE
            .powf(db / consts::DB_AMPLITUDE_DIVISOR)
            .to_f32()
            .unwrap_or(0.0)
    }

    /// Encode a non-negative linear amplitude to a scale-preserving dB `u16` (`0` = absent).
    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) fn encode_amp(amp: f64) -> u16 {
        if !amp.is_finite() || amp <= 0.0 {
            return 0;
        }
        let db = consts::DB_AMPLITUDE_DIVISOR * amp.log10();
        let norm = ((db - consts::PERCUSSION_MIN_DB) / consts::PERCUSSION_DB_SPAN).clamp(0.0, 1.0);
        (norm * consts::PERCUSSION_RAW_MAX)
            .round()
            .to_u16()
            .unwrap_or(0)
            .saturating_add(1)
    }

    /// Source-frame position of the detected attack.
    #[must_use]
    pub const fn frame(&self) -> u64 {
        self.frame
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) const fn from_raw(
        frame: u64,
        kick_raw: u16,
        snare_raw: u16,
        accent_raw: u16,
    ) -> Self {
        Self {
            frame,
            kick_raw,
            snare_raw,
            accent_raw,
        }
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.kick_raw == 0 && self.snare_raw == 0 && self.accent_raw == 0
    }

    /// Linear kick impulse strength (`0.0` when absent).
    #[must_use]
    pub fn kick(&self) -> f32 {
        Self::decode_f32(self.kick_raw)
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) const fn kick_raw(&self) -> u16 {
        self.kick_raw
    }

    /// Linear snare/clap impulse strength (`0.0` when absent).
    #[must_use]
    pub fn snare(&self) -> f32 {
        Self::decode_f32(self.snare_raw)
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) const fn snare_raw(&self) -> u16 {
        self.snare_raw
    }
}

/// Immutable sparse multi-voice percussion observations produced by the shared kernel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PercussionObservations {
    events: Arc<[PercussionEvent]>,
    observed_frames: u64,
    available: bool,
}

impl PercussionObservations {
    /// Ordered sparse percussion events on the source-frame axis.
    #[must_use]
    pub fn events(&self) -> &[PercussionEvent] {
        &self.events
    }

    /// Whether the source sample rate and analyzer state supported observation.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.available
    }

    /// Whether zero percussion events were recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) fn new(events: Vec<PercussionEvent>, observed_frames: u64, available: bool) -> Self {
        Self {
            events: Arc::from(events),
            observed_frames,
            available,
        }
    }

    /// Total source frames observed by the kernel for this snapshot.
    #[must_use]
    pub const fn observed_frames(&self) -> u64 {
        self.observed_frames
    }

    #[cfg(feature = "analysis-beat")]
    #[must_use]
    pub(crate) fn unavailable(observed_frames: u64) -> Self {
        Self::new(Vec::new(), observed_frames, false)
    }
}
