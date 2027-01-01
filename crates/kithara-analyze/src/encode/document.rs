use std::io::{Error, ErrorKind};

use kithara::analysis::{AnalysisOutcome, BeatGridModel, JsonFields, TrackAnalysis};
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
) -> Result<Vec<u8>, RunError> {
    match result {
        Ok(AnalysisOutcome::Complete(progress)) => {
            settled(track, progress.analysis(), "complete", fields)
        }
        Ok(AnalysisOutcome::Incomplete(progress)) => {
            settled(track, progress.analysis(), "incomplete", fields)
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
) -> Result<Vec<u8>, RunError> {
    let document = analysis.to_json(fields)?;
    let value: Value = serde_json::from_str(&document)?;
    let grid_unavailable = (fields.contains(JsonFields::GRID) && analysis.grid().is_none())
        .then(|| {
            BeatGridModel::try_from(analysis)
                .err()
                .map(|error| format!("{error}"))
        })
        .flatten();
    Ok(serde_json::to_vec(&Envelope {
        id: &track.id,
        src: &track.src,
        status,
        analysis: &value,
        grid_unavailable,
    })?)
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
    analysis: &'record Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid_unavailable: Option<String>,
}
