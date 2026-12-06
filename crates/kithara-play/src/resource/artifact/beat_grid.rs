use kithara_analysis::{AnalysisToken, TrackAnalysis};
use kithara_beat::BeatGridModel;
use kithara_bufpool::HasPool;
use kithara_platform::CancelToken;

use super::{
    ArtifactDocument, ArtifactFetch, ArtifactLoadError, ArtifactRequest, MAX_ARTIFACT_BYTES,
};

/// A prepared grid's declared document and identity, or its inline JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeatGridSource {
    /// A complete native analysis document for the caller's recording.
    Analysis {
        request: ArtifactRequest,
        token: AnalysisToken,
    },
    /// A document in the beat crate's JSON schema.
    Grid(ArtifactRequest),
    /// The JSON object itself; this variant performs no artifact I/O.
    Json(String),
}

struct GridDocument(BeatGridModel);

impl GridDocument {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes)
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

impl ArtifactDocument for GridDocument {
    const KIND: &'static str = "beat grid";

    fn decode(bytes: Vec<u8>) -> Result<Self, String> {
        Self::parse(&bytes)
    }
}

impl<S, B: Default> ArtifactFetch<'_, S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Reads only the declared format and returns its owner's checked geometry.
    ///
    /// # Errors
    /// Refuses cancelled, oversized, invalid, incomplete or foreign documents.
    pub async fn beat_grid(
        &self,
        source: &BeatGridSource,
        cancel: &CancelToken,
    ) -> Result<BeatGridModel, ArtifactLoadError> {
        if cancel.is_cancelled() {
            return Err(ArtifactLoadError::Cancelled {
                kind: GridDocument::KIND,
            });
        }
        match source {
            BeatGridSource::Analysis { request, token } => {
                let expected = token.clone();
                let analysis = self
                    .read_checked::<TrackAnalysis, _>(request, cancel, move |analysis| {
                        if analysis.token() != &expected {
                            return Err("the analysis belongs to another recording".to_owned());
                        }
                        if !analysis.is_complete() || analysis.media_origin().is_none() {
                            return Err(
                                "the analysis has no complete mapped media timeline".to_owned()
                            );
                        }
                        analysis
                            .grid()
                            .map(|_| ())
                            .ok_or_else(|| "the analysis contains no beat grid".to_owned())
                    })
                    .await?;
                analysis
                    .grid()
                    .cloned()
                    .ok_or_else(|| ArtifactLoadError::Decode {
                        kind: GridDocument::KIND,
                        reason: "the analysis contains no beat grid".to_owned(),
                    })
            }
            BeatGridSource::Grid(request) => self
                .read::<GridDocument>(request, cancel)
                .await
                .map(|document| document.0),
            BeatGridSource::Json(value) => {
                if value.len() > MAX_ARTIFACT_BYTES {
                    return Err(ArtifactLoadError::TooLarge {
                        kind: GridDocument::KIND,
                        bytes: value.len() as u64,
                        limit: MAX_ARTIFACT_BYTES,
                    });
                }
                GridDocument::parse(value.as_bytes())
                    .map(|document| document.0)
                    .map_err(|reason| ArtifactLoadError::Decode {
                        kind: GridDocument::KIND,
                        reason,
                    })
            }
        }
    }
}
