use super::Ceiling;

/// The ceiling and the switch a [`PeakLimiter`](super::PeakLimiter) holds from
/// a frame of a block on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LimiterControls {
    /// The frame of the block the controls apply from.
    pub from: usize,
    /// The ceiling from that frame on.
    pub ceiling: Ceiling,
    /// Whether the limiting is on from that frame on.
    pub enabled: bool,
}

/// The lowest gain a [`PeakLimiter`](super::PeakLimiter) applied since its
/// last report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LowestGain {
    /// The interval of the last report goes on.
    Continued(f32),
    /// The switch rested off after the last report, which ends that interval
    /// there: the lowest gain since.
    Restarted(f32),
}
