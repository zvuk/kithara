use kithara_command::{Protocol, Rejection, Seq};
use kithara_events::TrackId;
use kithara_platform::CancelToken;
use kithara_signal::{SegmentId, SessionFrame};
use kithara_sync::MIN_SPEED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ZeroSpeedBehavior {
    DronePad,
    Silence,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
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
#[non_exhaustive]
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

impl TryFrom<ScratchCommand> for ScratchRoute {
    type Error = ScratchRefusal;

    fn try_from(command: ScratchCommand) -> Result<Self, Self::Error> {
        const MAX_SPEED: f32 = 4.0;
        match command {
            ScratchCommand::Scrub {
                cursor_frames,
                zero,
            } => {
                if !cursor_frames.is_finite() || cursor_frames < 0.0 {
                    return Err(ScratchRefusal::InvalidCursor);
                }
                Ok(Self::Scrub {
                    cursor_frames,
                    zero,
                })
            }
            ScratchCommand::Wide { speed, .. } if (MIN_SPEED..=MAX_SPEED).contains(&speed) => {
                Ok(Self::Warp { speed })
            }
            ScratchCommand::Wide { speed, zero } if (0.0..MIN_SPEED).contains(&speed) => {
                Ok(Self::Vinyl { speed, zero })
            }
            ScratchCommand::Platter { speed, zero }
                if (-MAX_SPEED..=MAX_SPEED).contains(&speed) =>
            {
                Ok(Self::Vinyl { speed, zero })
            }
            _ => Err(ScratchRefusal::InvalidSpeed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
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
#[non_exhaustive]
pub struct ScratchRequest {
    pub item: TrackId,
    pub segment: SegmentId,
    pub route: ScratchRoute,
    pub cancel: CancelToken,
}

/// One inbox per track. An applied receipt carries the exact source cursor.
#[derive(Debug)]
#[non_exhaustive]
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
#[non_exhaustive]
pub struct ScratchApplied {
    pub at: SessionFrame,
    pub route: ScratchRoute,
    pub cursor_frames: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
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
        const MAX_SPEED: f32 = 4.0;
        for zero in [ZeroSpeedBehavior::DronePad, ZeroSpeedBehavior::Silence] {
            for speed in [-MAX_SPEED, -MIN_SPEED, 0.0, MIN_SPEED, MAX_SPEED] {
                assert_eq!(
                    ScratchRoute::try_from(ScratchCommand::Platter { speed, zero }),
                    Ok(ScratchRoute::Vinyl { speed, zero })
                );
            }
            for speed in [0.0, MIN_SPEED / 2.0] {
                assert_eq!(
                    ScratchRoute::try_from(ScratchCommand::Wide { speed, zero }),
                    Ok(ScratchRoute::Vinyl { speed, zero })
                );
            }
            for speed in [MIN_SPEED, 1.0, MAX_SPEED] {
                assert_eq!(
                    ScratchRoute::try_from(ScratchCommand::Wide { speed, zero }),
                    Ok(ScratchRoute::Warp { speed })
                );
            }
            for speed in [f32::NAN, f32::INFINITY, -MIN_SPEED, MAX_SPEED.next_up()] {
                assert_eq!(
                    ScratchRoute::try_from(ScratchCommand::Wide { speed, zero }),
                    Err(ScratchRefusal::InvalidSpeed)
                );
            }
            for cursor_frames in [f64::NAN, f64::INFINITY, -1.0] {
                assert_eq!(
                    ScratchRoute::try_from(ScratchCommand::Scrub {
                        cursor_frames,
                        zero
                    }),
                    Err(ScratchRefusal::InvalidCursor)
                );
            }
        }
    }
}
