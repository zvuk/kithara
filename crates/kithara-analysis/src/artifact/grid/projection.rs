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
    fit::{self, Placement},
};
use crate::artifact::{
    meter::{CentralBarInput, SpanBoundaries, central_four, voted_bar},
    snapshot::{BeatEvidence, BeatSnapshot, BeatState},
    track::TrackAnalysis,
};

/// How far a marker may sit from a whole beat and still name that beat without
/// a second reading. Past a quarter beat the nearest ordinal is a guess, and a
/// guess is not an observation, so that marker is omitted from the grid.
pub const ORDINAL_TOLERANCE_BEATS: f64 = 0.25;

pub(crate) struct ProjectedBeat {
    pub(crate) grid: BeatGridModel,
    pub(crate) evidence: Option<BeatEvidence>,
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

    let measured_markers = measured_markers(snapshot, rate, duration, origin);
    let placement = fit::place(&measured_markers, bpm, duration);
    let boundaries = SpanBoundaries::new(snapshot.unanalysed(), snapshot.artifact().regions());
    let meter = bars(analysis, snapshot, &placement, &boundaries, (origin, rate));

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
    let (beats, extrapolated) = extrapolate_edges(&extrapolate_ctx);
    let evidence =
        (!extrapolated.is_empty()).then(|| BeatEvidence::from_extrapolated(extrapolated));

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
        beats,
    })?;

    Ok(ProjectedBeat { grid, evidence })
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
) -> Vec<(u64, GridBeat)> {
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
        .collect()
}

/// Resolves track meter from measured downbeats mapped onto measured placed beats.
fn bars(
    analysis: &TrackAnalysis,
    snapshot: &BeatSnapshot,
    placement: &Placement,
    boundaries: &SpanBoundaries,
    (origin, rate): (u64, f64),
) -> Option<Meter> {
    let artifact = snapshot.artifact();
    let placed_downbeats: Vec<(i64, f32)> = artifact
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

    let ordinals = placed_downbeats.iter().map(|&(ord, _)| ord);
    let (bar, phase) = voted_bar(ordinals)?;
    if bar == 4 {
        let input = CentralBarInput {
            measured: &placement.measured,
            stretches: &placement.stretches,
            downbeats: &placed_downbeats,
            boundaries,
            coverage: analysis.coverage(),
            origin,
            rate,
        };
        central_four(&input, phase)?;
    }

    let first = placement
        .measured
        .iter()
        .find(|(_, beat)| beat.ordinal.rem_euclid(bar) == phase)?;
    bar.to_u16()
        .and_then(NonZeroU16::new)
        .map(|beats_per_bar| Meter {
            beats_per_bar,
            origin_beat_ordinal: first.1.ordinal,
        })
}

/// A frame the timeline cannot represent becomes a position the contract
/// refuses, rather than one it silently rounds.
fn seconds(frame: u64, rate: f64) -> f64 {
    frame.to_f64().unwrap_or(f64::INFINITY) / rate
}
