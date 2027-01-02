use std::{
    io::{Error, ErrorKind},
    ops::Range,
};

use kithara::{
    analysis::{AnalysisOutcome, BeatGridModel, JsonFields, RawBeatGrid, TrackAnalysis},
    decode::DecoderBackend,
};
use serde::Serialize;
use serde_json::Value;
use tracing::warn;

use crate::{RunError, analysis::OpenError, input::Track};

pub(crate) fn json_file(
    track: &Track,
    result: &Result<AnalysisOutcome, OpenError>,
    fields: JsonFields,
) -> Result<Option<Vec<u8>>, RunError> {
    match result {
        Ok(AnalysisOutcome::Complete(progress) | AnalysisOutcome::Incomplete(progress)) => {
            Ok(Some(progress.analysis().to_json(fields)?.into_bytes()))
        }
        Ok(AnalysisOutcome::Failed { error, .. }) => {
            warn!(id = %track.id, src = %track.src, status = "failed", cause = %error, "no analysis document");
            Ok(None)
        }
        Ok(AnalysisOutcome::Cancelled { .. }) => {
            warn!(id = %track.id, src = %track.src, status = "cancelled", "no analysis document");
            Ok(None)
        }
        Err(error) => {
            warn!(id = %track.id, src = %track.src, status = "failed", cause = %error, "no analysis document");
            Ok(None)
        }
        Ok(_) => Err(Error::new(ErrorKind::Unsupported, "unknown analysis outcome").into()),
    }
}

pub(crate) fn json_line(
    track: &Track,
    result: &Result<AnalysisOutcome, OpenError>,
    fields: JsonFields,
    backend: DecoderBackend,
) -> Result<Vec<u8>, RunError> {
    match result {
        Ok(AnalysisOutcome::Complete(progress)) => {
            settled(track, progress.analysis(), "complete", fields, backend)
        }
        Ok(AnalysisOutcome::Incomplete(progress)) => {
            settled(track, progress.analysis(), "incomplete", fields, backend)
        }
        Ok(AnalysisOutcome::Failed { error, .. }) => {
            failure(track, "failed", Some(error.to_string()))
        }
        Ok(AnalysisOutcome::Cancelled { .. }) => failure(track, "cancelled", None),
        Err(error) => failure(track, "failed", Some(error.to_string())),
        Ok(_) => Err(Error::new(ErrorKind::Unsupported, "unknown analysis outcome").into()),
    }
}

fn failure(
    track: &Track,
    status: &'static str,
    error: Option<String>,
) -> Result<Vec<u8>, RunError> {
    Ok(serde_json::to_vec(&Failure {
        id: &track.id,
        src: &track.src,
        status,
        error,
    })?)
}

fn settled(
    track: &Track,
    analysis: &TrackAnalysis,
    status: &'static str,
    fields: JsonFields,
    backend: DecoderBackend,
) -> Result<Vec<u8>, RunError> {
    let document = analysis.to_json(fields)?;
    let value: Value = serde_json::from_str(&document)?;
    let (grid, grid_unavailable, beat) = grid_fields(analysis, fields);
    let support = analysis.grid_support();
    Ok(serde_json::to_vec(&Envelope {
        id: &track.id,
        src: &track.src,
        status,
        tool_version: env!("CARGO_PKG_VERSION"),
        decoder_backend: backend.to_string(),
        fingerprint: envelope_fingerprint(analysis, fields),
        beat,
        grid,
        grid_unavailable,
        grid_support: Support {
            clean_spans: support.clean_spans().iter().map(range_pair).collect(),
            phase_drift_seconds: support.phase_drift_seconds(),
        },
        source: Source {
            extent_frames: analysis.extent(),
            media_origin_s: analysis.media_origin().map(|origin| origin.as_secs_f64()),
            sample_rate: analysis.source_sample_rate().get(),
        },
        coverage: analysis.coverage().iter().map(range_pair).collect(),
        missing: analysis.missing().iter().map(range_pair).collect(),
        analysis: &value,
    })?)
}

fn grid_fields(
    analysis: &TrackAnalysis,
    fields: JsonFields,
) -> (Option<RawBeatGrid>, Option<String>, Option<BeatSummary>) {
    if !fields.contains(JsonFields::GRID) {
        return (None, None, None);
    }
    let (grid, grid_unavailable) = match BeatGridModel::try_from(analysis) {
        Ok(grid) => (Some(RawBeatGrid::from(grid)), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let beat = analysis.beat().map(|snapshot| BeatSummary {
        bpm: snapshot.artifact().bpm(),
    });
    (grid, grid_unavailable, beat)
}

fn envelope_fingerprint(analysis: &TrackAnalysis, fields: JsonFields) -> Fingerprint<'_> {
    let fp = analysis.fingerprint();
    Fingerprint {
        beat: selected_tag(fields, JsonFields::GRID, fp.beat()),
        bounds: selected_tag(fields, JsonFields::BOUNDS, fp.bounds()),
        energy: selected_tag(fields, JsonFields::ENERGY, fp.energy()),
        key: selected_tag(fields, JsonFields::KEY, fp.key()),
        loudness: selected_tag(fields, JsonFields::LOUDNESS, fp.loudness()),
        waveform: selected_tag(fields, JsonFields::WAVEFORM, fp.waveform()),
    }
}

fn selected_tag(fields: JsonFields, flag: JsonFields, tag: Option<&str>) -> Option<&str> {
    if fields.contains(flag) { tag } else { None }
}

fn range_pair(range: &Range<u64>) -> [u64; 2] {
    [range.start, range.end]
}

#[derive(Serialize)]
struct Failure<'track> {
    id: &'track str,
    src: &'track str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct Envelope<'record> {
    id: &'record str,
    src: &'record str,
    status: &'static str,
    tool_version: &'static str,
    decoder_backend: String,
    fingerprint: Fingerprint<'record>,
    #[serde(skip_serializing_if = "Option::is_none")]
    beat: Option<BeatSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid: Option<RawBeatGrid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid_unavailable: Option<String>,
    grid_support: Support,
    source: Source,
    coverage: Vec<[u64; 2]>,
    missing: Vec<[u64; 2]>,
    analysis: &'record Value,
}

#[derive(Serialize)]
struct BeatSummary {
    bpm: f64,
}

#[derive(Serialize)]
struct Support {
    clean_spans: Vec<[u64; 2]>,
    phase_drift_seconds: Option<f64>,
}

#[derive(Serialize)]
struct Fingerprint<'analysis> {
    #[serde(skip_serializing_if = "Option::is_none")]
    beat: Option<&'analysis str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bounds: Option<&'analysis str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    energy: Option<&'analysis str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'analysis str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loudness: Option<&'analysis str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waveform: Option<&'analysis str>,
}

#[derive(Serialize)]
struct Source {
    extent_frames: Option<u64>,
    media_origin_s: Option<f64>,
    sample_rate: u32,
}
