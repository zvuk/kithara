use std::io::{Error, ErrorKind};

use kithara::analysis::{AnalysisOutcome, JsonFields};
use tracing::warn;

use crate::{RunError, analysis::OpenError, input::Track};

pub(crate) fn binary(
    track: &Track,
    result: &Result<AnalysisOutcome, OpenError>,
    fields: JsonFields,
    include_raw_beats: bool,
) -> Result<Option<Vec<u8>>, RunError> {
    match result {
        Ok(AnalysisOutcome::Complete(progress) | AnalysisOutcome::Incomplete(progress)) => {
            let mut bytes = Vec::new();
            progress
                .analysis()
                .write_with_fields(&mut bytes, fields, include_raw_beats)?;
            Ok(Some(bytes))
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
