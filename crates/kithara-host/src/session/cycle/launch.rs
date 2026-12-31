use std::ops::Range;

use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{SessionBeat, TempoTrajectory};
use num_traits::{FromPrimitive, cast::ToPrimitive};

use super::{
    capacity::CycleLimits,
    event::{Binding, CycleReject},
};
use crate::consts::{CYCLE_LAUNCH_POINTS_PER_FRAME, CYCLE_MAX_BINDINGS};

/// A quantized launch resolved on the committed tempo map.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedLaunch {
    /// The session beat the cycle starts from.
    pub beat: f64,
    /// The session frame of that beat.
    pub frame: SessionFrame,
    /// The k of origin + k * grid.
    pub ordinal: u64,
}

/// The window a launch frame MUST lie in. The owner delivers an edit
/// `delivery` frames after `now`, and a leaded dispatch runs `lead` frames
/// before its target.
#[must_use]
pub(crate) fn launch_window(
    now: SessionFrame,
    delivery: FrameCount,
    lead: u32,
) -> Range<SessionFrame> {
    now + delivery + FrameCount::new(usize::try_from(lead).unwrap_or(usize::MAX))
        ..SessionFrame::new(i64::MAX)
}

/// The stride of a launch grid: `0.0` when `grid` is `None`, so the launch
/// is `origin` alone.
///
/// # Errors
/// Returns [`CycleReject::Grid`] for a grid that is not finite and positive.
fn stride(grid: Option<f64>) -> Result<f64, CycleReject> {
    match grid {
        None => Ok(0.0),
        Some(grid) if grid.is_finite() && grid > 0.0 => Ok(grid),
        Some(_) => Err(CycleReject::Grid),
    }
}

/// Resolves the first grid point at or after the window start. `grid` `None`
/// is `origin` alone. A grid point is `origin + ordinal * grid` for ordinal
/// from zero. The frame comes from `TempoTrajectory::try_frame_at` only, so it
/// is bit-exact with `kithara_sync::entry`.
///
/// # Errors
/// Returns the faults of [`stride`], `CycleReject::NonFinite` for a
/// non-finite origin, `CycleReject::Grid` for a grid too fine for its frame,
/// `CycleReject::Overflow` when a beat is not representable or the ordinal
/// space runs out, and `CycleReject::Window` when no grid point lies inside
/// the window.
pub fn resolve_launch(
    trajectory: &TempoTrajectory,
    origin: f64,
    grid: Option<f64>,
    window: Range<SessionFrame>,
) -> Result<ResolvedLaunch, CycleReject> {
    if !origin.is_finite() {
        return Err(CycleReject::NonFinite);
    }
    let stride = stride(grid)?;
    let start = window.start;
    let base = f64::from(trajectory.beat_at(start));
    let density = if stride > 0.0 {
        trajectory.anchor_at(start).beats_per_frame() / stride
    } else {
        0.0
    };
    if !(density <= CYCLE_LAUNCH_POINTS_PER_FRAME) {
        return Err(CycleReject::Grid);
    }
    let first = ((base - origin) / stride)
        .floor()
        .max(0.0)
        .to_u64()
        .unwrap_or(0);
    let back = density.ceil().to_u64().unwrap_or(0).saturating_add(1);
    let mut ordinal = first.saturating_sub(back);
    let stop = first.saturating_add(back).saturating_add(back);
    loop {
        let value = origin + f64::from_u64(ordinal).ok_or(CycleReject::Overflow)? * stride;
        let beat = SessionBeat::new(value).map_err(|_| CycleReject::NonFinite)?;
        let Some(frame) = trajectory.try_frame_at(beat) else {
            return Err(CycleReject::Overflow);
        };
        if frame >= start {
            return if frame < window.end {
                Ok(ResolvedLaunch {
                    beat: value,
                    frame,
                    ordinal,
                })
            } else {
                Err(CycleReject::Window)
            };
        }
        if stride == 0.0 || ordinal >= stop {
            return Err(CycleReject::Window);
        }
        ordinal = ordinal.checked_add(1).ok_or(CycleReject::Overflow)?;
    }
}

/// Checks the bindings of one cycle against the declared bounds: at least one
/// binding, no repeated destination, and no lead above `CycleLimits::MAX_LEAD`.
pub(crate) fn validate_bindings(bindings: &[Binding]) -> Result<(), CycleReject> {
    if bindings.is_empty() {
        return Err(CycleReject::Unbound);
    }
    if bindings.len() > CYCLE_MAX_BINDINGS {
        return Err(CycleReject::Bindings);
    }
    for (index, binding) in bindings.iter().enumerate() {
        if bindings[..index]
            .iter()
            .any(|held| held.destination == binding.destination)
        {
            return Err(CycleReject::DuplicateDestination(binding.destination));
        }
        if binding.lead > CycleLimits::MAX_LEAD {
            return Err(CycleReject::Lead(binding.destination));
        }
    }
    Ok(())
}

/// The frames a destination's lead takes, as a frame count.
pub(crate) fn lead_frames(lead: u32) -> FrameCount {
    FrameCount::new(usize::try_from(lead).unwrap_or(usize::MAX))
}
