use std::num::NonZeroU16;

use kithara_beat::{
    BeatGridError, BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION,
};
use kithara_signal::{AudioSpec, ChannelLayout, SignalError};
use kithara_sync::Meter;
use num_traits::cast::ToPrimitive;
use thiserror::Error;

use super::{
    extrapolate::{ExtrapolateCtx, extrapolate_edges},
    fit::{self, Placement, TempoLine},
    witness::{PeriodWitnessInput, confirm_period},
};
use crate::{
    artifact::{
        PeriodWitness,
        meter::{CentralBarInput, SpanBoundaries, central_four, voted_bar},
        snapshot::{BeatEvidence, BeatSnapshot, BeatState},
        track::TrackAnalysis,
    },
    consts,
};

/// How far a marker can sit from a whole beat and still name that beat without
/// a second reading. Past a quarter beat the nearest ordinal is a guess, and a
/// guess is not an observation, so that marker is omitted from the grid.
pub const ORDINAL_TOLERANCE_BEATS: f64 = 0.25;

pub(crate) struct ProjectedBeat {
    pub(crate) grid: BeatGridModel,
    pub(crate) evidence: BeatEvidence,
}

/// Why a pass states no grid a player could follow.
///
/// The pass keeps its own artifact either way: a grid it cannot state is not a
/// waveform it cannot publish.
#[derive(Clone, Copy, Debug, Error, PartialEq)]
#[non_exhaustive]
pub enum BeatGridUnavailable {
    #[error("the pass published no beat artifact")]
    NoBeats,
    #[error("the source states no original media clock")]
    MediaOrigin,
    #[error(transparent)]
    SourceClock(#[from] SignalError),
    #[error("source extent {end} precedes media zero {origin}")]
    MediaExtent { origin: u64, end: u64 },
    #[error(transparent)]
    Rejected(#[from] BeatGridError),
    #[error("the artifact carries {bpm} where a tempo would be")]
    Tempo { bpm: f64 },
}

pub(crate) fn project(analysis: &TrackAnalysis) -> Result<ProjectedBeat, BeatGridUnavailable> {
    project_inner(analysis, false)?.ok_or(BeatGridUnavailable::NoBeats)
}

pub(crate) fn project_bounded(analysis: &TrackAnalysis) -> Option<ProjectedBeat> {
    project_inner(analysis, true).ok().flatten()
}

fn project_inner(
    analysis: &TrackAnalysis,
    bounded: bool,
) -> Result<Option<ProjectedBeat>, BeatGridUnavailable> {
    let snapshot = analysis.beat().ok_or(BeatGridUnavailable::NoBeats)?;
    let bpm = snapshot.artifact().bpm();
    if !bpm.is_finite() || bpm <= 0.0 {
        return Err(BeatGridUnavailable::Tempo { bpm });
    }
    let spec = AudioSpec::new(ChannelLayout::unspecified(1), analysis.source_sample_rate());
    let origin = spec.frame_at(
        analysis
            .media_origin()
            .ok_or(BeatGridUnavailable::MediaOrigin)?,
    )?;
    let rate = f64::from(spec.sample_rate.get());
    let duration = analysis
        .extent()
        .map(|extent| {
            extent
                .checked_sub(origin)
                .map(|frames| seconds(frames, rate))
                .ok_or(BeatGridUnavailable::MediaExtent {
                    origin,
                    end: extent,
                })
        })
        .transpose()?;

    let max_markers = bounded.then_some(consts::ARCHIVE_WITNESS_MAX_MARKERS);
    let Some(measured_markers) = measured_markers(snapshot, rate, duration, origin, max_markers)
    else {
        return Ok(None);
    };
    let fit_budget = bounded.then_some(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS);
    let Some(mut placement) = fit::place(&measured_markers, bpm, duration, fit_budget) else {
        return Ok(None);
    };
    let boundaries = SpanBoundaries::new(snapshot.unanalysed(), snapshot.artifact().regions());
    let (meter, central_anchor) = bars(analysis, snapshot, &placement, &boundaries, (origin, rate));
    let witness_eligible = placement.archive_witness_eligible
        && measured_markers.len() <= consts::ARCHIVE_WITNESS_MAX_MARKERS;
    let period_witness = witness_eligible
        .then(|| {
            apply_period_witness(
                analysis,
                snapshot,
                &mut placement,
                central_anchor,
                &boundaries,
                (origin, rate, duration),
            )
        })
        .flatten();

    let extrapolate_ctx = ExtrapolateCtx {
        measured_markers: &measured_markers,
        placement: &placement,
        boundaries: &boundaries,
        coverage: analysis.coverage(),
        origin,
        extent: analysis.extent(),
        duration,
        rate,
    };
    let extrapolated_grid = extrapolate_edges(&extrapolate_ctx);
    let evidence = BeatEvidence::new(
        extrapolated_grid.extrapolated,
        period_witness,
        placement.anchor,
    )
    .with_inferred_seams(extrapolated_grid.inferred_seams);

    let grid = BeatGridModel::try_from(RawBeatGrid {
        duration,
        bpm: placement.bpm,
        meter,
        schema_version: SCHEMA_VERSION,
        model_id: analysis.token().as_str().to_owned(),
        revision: analysis.revision(),
        state: match snapshot.state() {
            BeatState::Final => BeatGridState::Final,
            BeatState::Provisional => BeatGridState::Provisional,
        },
        beats: extrapolated_grid.beats,
    })?;

    Ok(Some(ProjectedBeat { grid, evidence }))
}

/// Restates one published pass as the server-side grid contract.
///
/// This is the only place source frames become media seconds: the artifact
/// keeps frames, and the model has no sample rate to read them against.
impl TryFrom<&TrackAnalysis> for BeatGridModel {
    type Error = BeatGridUnavailable;

    fn try_from(analysis: &TrackAnalysis) -> Result<Self, Self::Error> {
        project(analysis).map(|projected| projected.grid)
    }
}

/// Keeps source-frame identity for strictly measured markers only (`confidence.is_some()`).
fn measured_markers(
    snapshot: &BeatSnapshot,
    rate: f64,
    duration: Option<f64>,
    origin: u64,
    max_markers: Option<usize>,
) -> Option<Vec<(u64, GridBeat)>> {
    let artifact = snapshot.artifact();
    artifact
        .beats()
        .iter()
        .zip(artifact.beat_confidence().iter())
        .filter_map(|(&frame, &confidence)| {
            confidence?;
            let frame_after_origin = frame.checked_sub(origin)?;
            let beat = GridBeat {
                at: seconds(frame_after_origin, rate),
                ordinal: 0,
            };
            Some((frame, beat))
        })
        .filter(|(_, beat)| !duration.is_some_and(|duration| beat.at > duration))
        .try_fold(Vec::new(), |mut out, item| {
            if max_markers.is_some_and(|limit| out.len() >= limit) {
                return None;
            }
            out.push(item);
            Some(out)
        })
}

/// Resolves track meter from measured downbeats mapped onto measured placed beats.
/// The artifact keeps the caller's downbeat order, so both selectors read the
/// downbeats by ordinal.
fn bars(
    analysis: &TrackAnalysis,
    snapshot: &BeatSnapshot,
    placement: &Placement,
    boundaries: &SpanBoundaries,
    (origin, rate): (u64, f64),
) -> (Option<Meter>, Option<i64>) {
    let artifact = snapshot.artifact();
    let mut placed_downbeats: Vec<(i64, f32)> = artifact
        .downbeats()
        .iter()
        .zip(artifact.downbeat_confidence().iter())
        .filter_map(|(frame, confidence)| {
            let conf = (*confidence)?;
            let idx = placement
                .measured
                .binary_search_by_key(frame, |(placed, _)| *placed)
                .ok()?;
            Some((placement.measured[idx].1.ordinal, conf))
        })
        .collect();
    placed_downbeats.sort_by_key(|&(ordinal, _)| ordinal);

    let ordinals = placed_downbeats.iter().map(|&(ord, _)| ord);
    let Some((bar, phase)) = voted_bar(ordinals) else {
        return (None, None);
    };
    let central_anchor = if bar == 4 {
        let input = CentralBarInput {
            measured: &placement.measured,
            stretches: &placement.stretches,
            downbeats: &placed_downbeats,
            boundaries,
            coverage: analysis.coverage(),
            origin,
            rate,
        };
        let Some(anchor) = central_four(&input, phase) else {
            return (None, None);
        };
        Some(anchor)
    } else {
        None
    };
    let Some(origin_beat_ordinal) = central_anchor.or_else(|| {
        placement
            .measured
            .iter()
            .find(|(_, beat)| beat.ordinal.rem_euclid(bar) == phase)
            .map(|(_, beat)| beat.ordinal)
    }) else {
        return (None, None);
    };
    let meter = bar
        .to_u16()
        .and_then(NonZeroU16::new)
        .map(|beats_per_bar| Meter {
            beats_per_bar,
            origin_beat_ordinal,
        });
    (meter, central_anchor)
}

fn retimed_at(ordinal: i64, pin_ord: i64, pin_at: f64, period: f64) -> Option<f64> {
    let delta = ordinal.checked_sub(pin_ord)?.to_f64()?;
    Some(TempoLine::round_nanos(pin_at + delta * period))
}

fn in_retime_bounds(
    (obs, new_at): (f64, f64),
    duration: Option<f64>,
    max_drift: f64,
    prev_at: Option<f64>,
) -> bool {
    new_at.is_finite()
        && new_at >= 0.0
        && duration.is_none_or(|d| new_at <= d)
        && (obs - new_at).abs() <= max_drift
        && prev_at.is_none_or(|prev| new_at > prev)
}

fn validate_retime(
    slice: &[(u64, GridBeat)],
    (pin_ord, pin_at): (i64, f64),
    new_period: f64,
    (origin, rate, duration): (u64, f64, Option<f64>),
) -> bool {
    const INLIER_KEEP_NUM: usize = 3;
    const INLIER_KEEP_DEN: usize = 4;

    let (mut old_inliers, mut retained_inliers) = (0_usize, 0_usize);
    let mut prev_at: Option<f64> = None;
    let max_drift = ORDINAL_TOLERANCE_BEATS * new_period;
    for &(frame, beat) in slice {
        let Some(obs) = frame.checked_sub(origin).and_then(|rel| rel.to_f64()) else {
            return false;
        };
        let obs = obs / rate;
        let Some(new_at) = retimed_at(beat.ordinal, pin_ord, pin_at, new_period) else {
            return false;
        };
        if !in_retime_bounds((obs, new_at), duration, max_drift, prev_at) {
            return false;
        }
        let was_inlier = (obs - beat.at).abs() <= consts::STEADY_TOLERANCE_SECONDS;
        let is_inlier = (obs - new_at).abs() <= consts::STEADY_TOLERANCE_SECONDS;
        old_inliers += usize::from(was_inlier);
        retained_inliers += usize::from(was_inlier && is_inlier);
        prev_at = Some(new_at);
    }
    retained_inliers * INLIER_KEEP_DEN >= old_inliers * INLIER_KEEP_NUM
}

fn apply_period_witness(
    analysis: &TrackAnalysis,
    snapshot: &BeatSnapshot,
    placement: &mut Placement,
    central_anchor: Option<i64>,
    boundaries: &SpanBoundaries,
    (origin, rate, duration): (u64, f64, Option<f64>),
) -> Option<PeriodWitness> {
    let observations = snapshot.observations()?;
    let [stretch] = placement.stretches.as_slice() else {
        return None;
    };
    let (range, nominal_period) = (stretch.range.clone(), stretch.line.period());
    let slice = &placement.measured[range.clone()];
    let pin = match central_anchor {
        Some(anchor) => slice.iter().find(|(_, b)| b.ordinal == anchor)?.1,
        None => slice.get(slice.len() / 2)?.1,
    };
    let (pin_ord, pin_at) = (pin.ordinal, pin.at);
    let witness = confirm_period(&PeriodWitnessInput {
        observations,
        stretch_beats: slice,
        nominal_period,
        origin,
        rate,
        coverage: analysis.coverage(),
        boundaries,
        search_budget: Some(consts::ARCHIVE_WITNESS_MAX_WITNESS_EVALS),
    })?;
    let new_period = witness.period_seconds();
    if !validate_retime(
        slice,
        (pin_ord, pin_at),
        new_period,
        (origin, rate, duration),
    ) {
        return None;
    }
    let stretch = placement.stretches.first_mut()?;
    let mut line = stretch.line;
    line.set_period(new_period);
    stretch.line = line.through(pin_ord, pin_at)?;
    let line = stretch.line;
    for (_, beat) in &mut placement.measured[range] {
        if let Some(new_at) = line.at(beat.ordinal) {
            beat.at = new_at;
        }
    }
    placement.bpm = consts::SECONDS_PER_MINUTE / new_period;
    Some(witness)
}

/// A frame the timeline cannot represent becomes a position the contract
/// refuses, rather than one it silently rounds.
fn seconds(frame: u64, rate: f64) -> f64 {
    frame.to_f64().unwrap_or(f64::INFINITY) / rate
}
