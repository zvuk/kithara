//! Session-clock commands for a track's vinyl executor.

use kithara_command::{Protocol, Rejection, Seq};
use kithara_events::TrackId;
use kithara_platform::CancelToken;
use kithara_signal::{SegmentId, SessionFrame};
use kithara_sync::MIN_SPEED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZeroSpeedBehavior {
    DronePad,
    Silence,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScratchCommand {
    /// Signed platter speed. Positive motion also bypasses keylock.
    Platter { speed: f32, zero: ZeroSpeedBehavior },
    /// Nonnegative deck speed. Return to Warp at its speed floor.
    Wide { speed: f32, zero: ZeroSpeedBehavior },
    /// Move the center of the stationary analysis window.
    Scrub {
        cursor_frames: f64,
        zero: ZeroSpeedBehavior,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScratchRoute {
    Vinyl {
        speed: f32,
        zero: ZeroSpeedBehavior,
    },
    Scrub {
        cursor_frames: f64,
        zero: ZeroSpeedBehavior,
    },
    /// Anchor Warp at the current fractional cursor before the return fade.
    Warp {
        speed: f32,
    },
}

impl ScratchCommand {
    pub(super) fn route(self) -> Result<ScratchRoute, ScratchRefusal> {
        match self {
            Self::Scrub {
                cursor_frames,
                zero,
            } => {
                if !cursor_frames.is_finite() || cursor_frames < 0.0 {
                    return Err(ScratchRefusal::InvalidCursor);
                }
                Ok(ScratchRoute::Scrub {
                    cursor_frames,
                    zero,
                })
            }
            Self::Wide { speed, .. } if (MIN_SPEED..=4.0).contains(&speed) => {
                Ok(ScratchRoute::Warp { speed })
            }
            Self::Wide { speed, zero } if (0.0..MIN_SPEED).contains(&speed) => {
                Ok(ScratchRoute::Vinyl { speed, zero })
            }
            Self::Platter { speed, zero } if (-4.0..=4.0).contains(&speed) => {
                Ok(ScratchRoute::Vinyl { speed, zero })
            }
            _ => Err(ScratchRefusal::InvalidSpeed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScratchRefusal {
    #[error("scratch requires a resident audio window")]
    Uncached,
    #[error("scratch speed is outside the control range")]
    InvalidSpeed,
    #[error("scratch cursor is outside the source")]
    InvalidCursor,
    #[error("scratch transport expired")]
    Retired,
}

/// Check the segment and cancellation token before each render block.
/// Refuse an absent window before the first change to the sounding lane.
#[derive(Debug)]
pub struct ScratchRequest {
    pub item: TrackId,
    pub segment: SegmentId,
    pub route: ScratchRoute,
    pub cancel: CancelToken,
}

/// One inbox per track. An applied receipt carries the exact source cursor.
#[derive(Debug)]
pub enum ScratchProtocol {}

impl Protocol for ScratchProtocol {
    type Applied = f64;
    type Clock = SessionFrame;
    type Command = ScratchRequest;
    type Refusal = ScratchRefusal;
    type Target = std::convert::Infallible;

    fn frames_since(at: SessionFrame, start: SessionFrame) -> Option<u64> {
        at.frames_since(start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScratchApplied {
    pub at: SessionFrame,
    pub route: ScratchRoute,
    pub cursor_frames: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScratchSnapshot {
    pub answered: Option<Seq>,
    pub applied: Option<ScratchApplied>,
    pub pending: usize,
    pub rejected: Option<Rejection<ScratchRefusal>>,
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn vinyl_scratch_routes_signed_and_wide_controls() {
        for zero in [ZeroSpeedBehavior::DronePad, ZeroSpeedBehavior::Silence] {
            for speed in [-4.0, -0.01, 0.0, MIN_SPEED, 4.0] {
                assert_eq!(
                    ScratchCommand::Platter { speed, zero }.route(),
                    Ok(ScratchRoute::Vinyl { speed, zero })
                );
            }
            for speed in [0.0, MIN_SPEED / 2.0] {
                assert_eq!(
                    ScratchCommand::Wide { speed, zero }.route(),
                    Ok(ScratchRoute::Vinyl { speed, zero })
                );
            }
            for speed in [MIN_SPEED, 1.0, 4.0] {
                assert_eq!(
                    ScratchCommand::Wide { speed, zero }.route(),
                    Ok(ScratchRoute::Warp { speed })
                );
            }
            for speed in [f32::NAN, f32::INFINITY, -0.1, 4.1] {
                assert_eq!(
                    ScratchCommand::Wide { speed, zero }.route(),
                    Err(ScratchRefusal::InvalidSpeed)
                );
            }
            for cursor_frames in [f64::NAN, f64::INFINITY, -1.0] {
                assert_eq!(
                    ScratchCommand::Scrub {
                        cursor_frames,
                        zero
                    }
                    .route(),
                    Err(ScratchRefusal::InvalidCursor)
                );
            }
        }
    }
}
