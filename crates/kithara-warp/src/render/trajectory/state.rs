use kithara_signal::{Ratio, SourceSpan};
use kithara_sync::SpeedCurve;

#[derive(Clone)]
/// Canonical source-phase execution and projection for an accepted speed law.
pub struct SourceTrajectory {
    pub(super) curve: SpeedCurve,
    pub(super) origin_speed: Ratio,
    pub(super) speed_bounds: (f32, f32),
    pub(super) elapsed: u64,
    pub(super) position: Option<Phase>,
    pub(super) curve_origin: Option<(Ratio, u64)>,
}

/// Replacement origins use whole source frames and Q32 fractions, rounded to
/// nearest with exact half units toward the next frame. A running curve keeps
/// its exact integral until the next replacement.
#[derive(Clone, Copy)]
pub(super) enum Phase {
    Origin { frames: u64, fraction: u32 },
    Rendered(SourceSpan),
    Exact(Ratio),
}
