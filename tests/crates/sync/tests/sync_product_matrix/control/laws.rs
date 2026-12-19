use std::num::NonZeroU32;

use kithara::{
    events::TrackId,
    play::{Settled, TrackStatus},
    signal::{ExponentialApproach, SessionFrame},
    sync::SpeedCurve,
};
use kithara::command::When;
use kithara_integration_tests::offline::linked::{LinkObservation, LinkReceiptOrigin, LinkSpeed};
use kithara::render::bridge::SlotMark;

/// A captured speed law paired with its actual applied Host frame.
pub(in super::super) struct AppliedCurve<'a> {
    pub(in super::super) command: &'a LinkSpeed,
    pub(in super::super) at: SessionFrame,
}

/// Resolve successful lane receipts on the consumed source segment.
pub(in super::super) fn applied_curves(
    observation: &LinkObservation,
    item: TrackId,
    mark: SlotMark,
    rate: NonZeroU32,
) -> Result<Vec<AppliedCurve<'_>>, String> {
    let mut curves = Vec::new();
    for command in observation
        .speeds
        .iter()
        .filter(|command| command.item == item)
    {
        if !matches!(command.before.status, TrackStatus::Playing { .. }) {
            continue;
        }
        let Some(before) = command.before.mark else {
            return Err(format!(
                "speed {:?} has no actual pre-command mark",
                command.seq
            ));
        };
        if before.lane.segment != mark.lane.segment {
            continue;
        }
        let slot = command
            .consumed
            .ok_or_else(|| format!("speed {:?} has no consumed source anchor", command.seq))?;
        let current = slot
            .mark
            .ok_or_else(|| format!("speed {:?} has no consumed source mark", command.seq))?;
        if command.sample_rate != Some(rate)
            || slot
                .source
                .filter(|info| info.segment == current.lane.segment)
                .and_then(|info| info.media_origin)
                .is_none()
            || before.lane_at(current.session) != Some(current.lane)
        {
            return Err(format!(
                "speed {:?} lost its consumed source/Host axis",
                command.seq
            ));
        }
        let receipts: Vec<_> = observation.placement_receipts.iter().filter_map(|(owner, origin, settled)| {
            (*owner == item && *origin == LinkReceiptOrigin::Lane && matches!(settled,
                Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } if *seq == command.seq)).then_some(settled)
        }).collect();
        match receipts.as_slice() {
            [Settled::Applied { at, .. }] => {
                if matches!(command.at, When::At(requested) if requested != *at) {
                    return Err(format!(
                        "speed {:?} requested {:?}, actually applied at {:?}",
                        command.seq, command.at, at
                    ));
                }
                curves.push(AppliedCurve { command, at: *at });
            }
            [Settled::Rejected { .. }] => {}
            [] if matches!(command.at, When::At(at) if at >= mark.session) => {}
            [] => {
                return Err(format!(
                    "speed {:?} has no actual Lane outcome",
                    command.seq
                ));
            }
            _ => {
                return Err(format!(
                    "speed {:?} has {} Lane outcomes",
                    command.seq,
                    receipts.len()
                ));
            }
        }
    }
    curves.sort_by_key(|curve| (curve.at, curve.command.seq));
    Ok(curves)
}

/// Retain the analytic pieces of the captured control law.
pub(in super::super) fn analytic_parts(
    curve: &SpeedCurve,
) -> Result<Vec<(u64, ExponentialApproach)>, String> {
    let constant = |speed: f32| {
        ExponentialApproach::new(f64::from(speed), f64::from(speed), 0.0)
            .ok_or_else(|| "executed curve has an invalid constant speed".to_owned())
    };
    match curve {
        SpeedCurve::Constant(speed) => Ok(vec![(0, constant(*speed)?)]),
        SpeedCurve::Approach(law) => Ok(vec![(0, *law)]),
        SpeedCurve::ApproachSteps(parts) => Ok(parts.to_vec()),
        SpeedCurve::Steps(parts) => parts
            .iter()
            .map(|(at, speed)| Ok((*at, constant(*speed)?)))
            .collect(),
        SpeedCurve::Ramp { .. } => {
            Err("SYNC emitted a curve outside its analytic law contract".to_owned())
        }
    }
}
