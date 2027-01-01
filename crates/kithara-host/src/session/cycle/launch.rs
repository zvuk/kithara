use std::ops::Range;

use kithara_command::LevelInbox;
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{SessionBeat, TempoTrajectory};
use num_traits::{FromPrimitive, cast::ToPrimitive};

use super::{
    capacity::CycleLimits,
    command::decode,
    event::{Binding, CycleFault, CycleReject},
    frontier::Frontier,
    runtime::CycleRuntime,
};
use crate::{
    consts::{CYCLE_LAUNCH_POINTS_PER_FRAME, CYCLE_MAX_BINDINGS},
    rt::{AppliedSpans, Span},
    session::{queue::HostProtocol, transport::TransportProcessError},
};

/// A quantized launch resolved on the committed tempo map.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ResolvedLaunch {
    /// The session beat the cycle starts from.
    pub beat: f64,
    /// The session frame of that beat.
    pub frame: SessionFrame,
    /// The k of origin + k * grid.
    pub ordinal: u64,
}

/// A launch must leave time for owner delivery and the destination lead.
#[must_use]
pub(crate) fn launch_window(
    now: SessionFrame,
    delivery: FrameCount,
    lead: u32,
) -> Range<SessionFrame> {
    now + delivery + lead_frames(lead)..SessionFrame::new(i64::MAX)
}

fn stride(grid: Option<f64>) -> Result<f64, CycleReject> {
    match grid {
        None => Ok(0.0),
        Some(grid) if grid.is_finite() && grid > 0.0 => Ok(grid),
        Some(_) => Err(CycleReject::Grid),
    }
}

/// Resolves the first `origin + ordinal * grid` in the window for `ordinal >= 0`.
/// Without a grid, only `origin` qualifies. Frames use `TempoTrajectory::try_frame_at`.
///
/// # Errors
/// Returns [`CycleReject::Grid`] if the grid is nonpositive, non-finite or too fine.
/// A non-finite origin gives `NonFinite`. An unrepresentable beat or ordinal
/// gives `Overflow`. A window with no grid point gives `Window`.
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
    if density.is_nan() || density > CYCLE_LAUNCH_POINTS_PER_FRAME {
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

pub(crate) fn lead_frames(lead: u32) -> FrameCount {
    FrameCount::new(usize::try_from(lead).unwrap_or(usize::MAX))
}

impl CycleRuntime {
    pub(super) fn finish_launches(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
        frames: Range<SessionFrame>,
        epoch: SessionEpoch,
    ) {
        let Some(target) = self
            .pending_launches
            .iter()
            .map(|pending| pending.target)
            .max()
        else {
            return;
        };
        let Range { start, end } = frames;
        let bound = end.max(target + FrameCount::new(1));
        self.collect_applied(&spans.closed, spans.current, start);
        let mut ready = self.collect_pending(root, spans.current, bound, epoch);
        if ready.is_ok() {
            let accepted = self
                .pending_launches
                .iter()
                .filter(|pending| self.verify_launch(pending.origin, pending.target).is_ok());
            if let Some(target) = accepted.map(|pending| pending.target).max() {
                root.abort_undecided(target + FrameCount::new(1));
                self.collect_applied(&spans.closed, spans.current, start);
                ready = self.collect_pending(root, spans.current, bound, epoch);
            }
        }
        for index in 0..self.pending_launches.len() {
            let pending = self.pending_launches[index];
            let Some(due) = root.resume(pending.seq, start, pending.at) else {
                continue;
            };
            let valid = ready.and_then(|()| {
                let (header, _) = decode(due.commands()).ok_or(TransportProcessError::CycleEdit)?;
                self.verify_launch(header.origin, header.target)
            });
            match valid.and_then(|()| self.apply_due(&due, epoch)) {
                Ok(()) => due.apply(pending.revision),
                Err(error) => due.refuse(error),
            }
        }
        self.pending_launches.clear();
    }

    fn collect_pending(
        &mut self,
        root: &LevelInbox<'_, HostProtocol>,
        current: Span,
        bound: SessionFrame,
        epoch: SessionEpoch,
    ) -> Result<(), TransportProcessError> {
        Frontier::collect(root, current, bound, epoch, &mut self.laws).map_err(
            |fault| match fault {
                CycleFault::Capacity => TransportProcessError::CycleCapacity,
                _ => TransportProcessError::InvalidBeatRange,
            },
        )
    }

    fn verify_launch(
        &self,
        origin: f64,
        target: SessionFrame,
    ) -> Result<(), TransportProcessError> {
        if self.laws.is_empty() {
            return Err(TransportProcessError::InvalidBeatRange);
        }
        let frame = self
            .frame_at(origin)
            .map_err(|_| TransportProcessError::InvalidBeatRange)?;
        if frame != target {
            return Err(TransportProcessError::CycleStaleProjection);
        }
        Ok(())
    }
}
