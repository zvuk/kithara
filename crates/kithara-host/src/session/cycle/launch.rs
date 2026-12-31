use std::ops::Range;

use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{SessionBeat, TempoTrajectory};
use num_traits::cast::ToPrimitive;

use super::{
    consts::{MAX_BINDINGS, MAX_LEAD_FRAMES},
    event::{Binding, CycleReject, DestinationId},
};

/// Steps `resolve_launch` searches past the first candidate ordinal before it
/// reports [`CycleReject::Overflow`]. A finite window holds a grid point long
/// before this bound.
const SEARCH_LIMIT: u64 = 1_000_000;

/// A quantized launch resolved on the committed tempo map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedLaunch {
    /// The session beat the cycle starts from.
    pub beat: f64,
    /// The session frame of that beat.
    pub frame: SessionFrame,
    /// The k of origin + k * grid.
    pub ordinal: u64,
}

/// The window a launch frame MUST lie in. The owner delivers an edit `delivery`
/// frames after `now`, and a leaded dispatch runs `lead` frames before its
/// target. The window ends at the greatest frame.
#[must_use]
pub(crate) fn launch_window(
    now: SessionFrame,
    delivery: FrameCount,
    lead: u32,
) -> Range<SessionFrame> {
    let start = now + delivery + FrameCount::new(usize::from(lead));
    let end = SessionFrame::new(i64::MAX);
    start..end
}

/// Resolves the first grid point at or after the window start. `grid` `None`
/// is `origin` alone. A grid point is `origin + ordinal * grid` for ordinal
/// from zero. The frame comes from `TempoTrajectory::try_frame_at` only, so it
/// is bit-exact with `kithara_sync::entry`.
///
/// # Errors
/// Returns `CycleReject::NonFinite` for a non-finite origin, `CycleReject::Grid`
/// for a grid that is not finite and positive, `CycleReject::Overflow` when a
/// beat is not representable or the ordinal space runs out, and
/// `CycleReject::Window` when no grid point lies inside the window.
pub fn resolve_launch(
    trajectory: &TempoTrajectory,
    origin: f64,
    grid: Option<f64>,
    window: Range<SessionFrame>,
) -> Result<ResolvedLaunch, CycleReject> {
    if !origin.is_finite() {
        return Err(CycleReject::NonFinite);
    }
    let grid = match grid {
        None => 0.0,
        Some(grid) if grid.is_finite() && grid > 0.0 => grid,
        Some(_) => return Err(CycleReject::Grid),
    };
    let base = f64::from(trajectory.beat_at(window.start));
    let first = if grid > 0.0 {
        ((base - origin) / grid)
            .floor()
            .max(0.0)
            .to_u64()
            .unwrap_or(u64::MAX)
    } else {
        0
    };
    let mut ordinal = first.saturating_sub(1);
    loop {
        if ordinal.saturating_sub(first) >= SEARCH_LIMIT {
            return Err(CycleReject::Overflow);
        }
        let scale = ordinal.to_f64().ok_or(CycleReject::Overflow)?;
        let value = origin + scale * grid;
        let beat = SessionBeat::new(value).map_err(|_| CycleReject::NonFinite)?;
        let Some(frame) = trajectory.try_frame_at(beat) else {
            return Err(CycleReject::Overflow);
        };
        if frame < window.start {
            if grid == 0.0 {
                return Err(CycleReject::Window);
            }
            ordinal = ordinal.checked_add(1).ok_or(CycleReject::Overflow)?;
            continue;
        }
        if window.end <= frame {
            return Err(CycleReject::Window);
        }
        return Ok(ResolvedLaunch {
            beat: value,
            frame,
            ordinal,
        });
    }
}

/// Checks the bindings of one cycle against the declared bounds.
///
/// # Errors
/// Returns `CycleReject::Unbound` when there is no binding, `CycleReject::Bindings`
/// above `MAX_BINDINGS`, `CycleReject::DuplicateDestination` for a repeated
/// destination, and `CycleReject::Lead` for a lead above `MAX_LEAD_FRAMES`.
pub(crate) fn validate_bindings(bindings: &[Binding]) -> Result<(), CycleReject> {
    if bindings.is_empty() {
        return Err(CycleReject::Unbound);
    }
    if bindings.len() > MAX_BINDINGS {
        return Err(CycleReject::Bindings);
    }
    for (index, binding) in bindings.iter().enumerate() {
        if repeats_destination(&bindings[..index], binding.destination) {
            return Err(CycleReject::DuplicateDestination(binding.destination));
        }
        if binding.lead > MAX_LEAD_FRAMES {
            return Err(CycleReject::Lead(binding.destination));
        }
    }
    Ok(())
}

fn repeats_destination(bindings: &[Binding], destination: DestinationId) -> bool {
    bindings
        .iter()
        .any(|binding| binding.destination == destination)
}
