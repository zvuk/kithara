use kithara_sync::Meter;
use serde::{Deserialize, Serialize};

use super::error::BeatGridError;
use crate::consts;

/// Whether the producer may still revise the grid it published.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BeatGridState {
    Provisional,
    Final,
}

/// One beat of the grid: where it falls and which beat it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridBeat {
    /// Media seconds from the start of the track.
    pub at: f64,
    /// The beat's own number, stable across revisions and across the gaps a
    /// sparse grid leaves. Never a position in [`RawBeatGrid::beats`].
    pub ordinal: i64,
}

/// A beat grid as it arrives over the wire: a document nobody has checked yet.
///
/// Reading a [`BeatGridModel`](super::BeatGridModel) goes through this, so no
/// deserialization reaches a validated grid without the checks.
/// JSON readers must correctly round floating-point numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct RawBeatGrid {
    pub state: BeatGridState,
    /// Media seconds the track is known to run for; `None` when unknown
    /// (encoded as `0.0` on the wire, since known durations must be positive).
    pub duration: Option<f64>,
    pub meter: Option<Meter>,
    pub model_id: String,
    pub beats: Vec<GridBeat>,
    pub bpm: f64,
    pub schema_version: u32,
    pub revision: u64,
}

pub(super) const fn check_beat_count(count: usize) -> Result<(), BeatGridError> {
    if count > consts::MAX_WIRE_BEATS {
        Err(BeatGridError::TooManyBeats { count })
    } else {
        Ok(())
    }
}

pub(super) fn check_wire_beats(beats: &[GridBeat]) -> Result<(), BeatGridError> {
    check_beat_count(beats.len())?;
    let mut previous = None;
    for &beat in beats {
        check_wire_beat(beat, previous)?;
        previous = Some(beat);
    }
    Ok(())
}

pub(super) fn check_wire_beat(
    beat: GridBeat,
    previous: Option<GridBeat>,
) -> Result<(), BeatGridError> {
    if !beat.at.is_finite() {
        return Err(BeatGridError::Time { seconds: beat.at });
    }
    if previous.is_some_and(|before| beat.ordinal <= before.ordinal || beat.at <= before.at) {
        return Err(BeatGridError::Order {
            ordinal: beat.ordinal,
            seconds: beat.at,
        });
    }
    Ok(())
}
