use std::{num::NonZeroU32, path::PathBuf};

use bytes::Bytes;
use kithara_analysis::TrackAnalysis;
use kithara_assets::{AssetResource, AssetSource, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_file::File;
use kithara_net::Headers;
use kithara_platform::{CancelToken, sync::Arc, tokio::task};
use url::Url;

use super::{ArtifactDocument, ArtifactFetch, ArtifactLoadError, MAX_ARTIFACT_BYTES};
use crate::resource::ResourceConfig;

/// Wire format for a track analysis document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnalysisFormat {
    /// Binary v1 `TrackAnalysis` frame.
    Binary,
    /// JSON v1 `TrackAnalysis` document.
    Json,
}

/// Prepared analysis input for a track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnalysisSource {
    /// Local file path read with the declared format.
    File {
        path: PathBuf,
        format: AnalysisFormat,
    },
    /// Remote HTTP(S) URL fetched with explicit isolated headers.
    Url {
        url: Url,
        format: AnalysisFormat,
        headers: Option<Headers>,
    },
    /// Inline JSON v1 document text; performs no filesystem or network I/O.
    Json(Arc<str>),
    /// Inline binary v1 document bytes; performs no filesystem or network I/O.
    Binary(Bytes),
}

struct JsonAnalysisDocument(TrackAnalysis<Option<NonZeroU32>>);

impl ArtifactDocument for JsonAnalysisDocument {
    const KIND: &'static str = TrackAnalysis::KIND;

    fn decode(bytes: Vec<u8>) -> Result<Self, String> {
        decode_json_analysis(&bytes).map(Self)
    }
}

pub(super) fn analysis_store_key<S, B: Default>(
    config: &ResourceConfig<S, B>,
    url: &Url,
    format: AnalysisFormat,
) -> Result<ResourceKey, ArtifactLoadError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let mut normalized = url.clone();
    normalized.set_fragment(None);
    let source = AssetSource::Remote {
        discriminator: None,
        url: normalized.clone(),
    };
    let scope =
        config
            .store()
            .scope::<File<S>>(&source)
            .map_err(|error| ArtifactLoadError::Fetch {
                kind: TrackAnalysis::KIND,
                src: url.to_string(),
                reason: error.to_string(),
            })?;
    let resource = AssetResource::Named {
        namespace: match format {
            AnalysisFormat::Binary => "analysis-bin".to_owned(),
            AnalysisFormat::Json => "analysis-json".to_owned(),
        },
        name: normalized.as_str().to_owned(),
    };
    scope
        .key(&resource)
        .map_err(|error| ArtifactLoadError::Fetch {
            kind: TrackAnalysis::KIND,
            src: url.to_string(),
            reason: error.to_string(),
        })
}

impl<S, B: Default> ArtifactFetch<'_, S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Read and decode a track analysis document from `source` under `cancel`.
    ///
    /// Decodes strictly according to the declared format without fallback
    /// probing. URL sources use the track's asset store keyed by URL and
    /// format, send only the source's own headers, and never inherit audio
    /// credentials. Inline variants enforce [`MAX_ARTIFACT_BYTES`] before
    /// decoding and perform zero filesystem or network I/O.
    ///
    /// # Errors
    /// Returns cancelled, oversized, scheme, fetch, or decode errors.
    pub async fn read_analysis(
        &self,
        source: &AnalysisSource,
        cancel: &CancelToken,
    ) -> Result<TrackAnalysis<Option<NonZeroU32>>, ArtifactLoadError> {
        if cancel.is_cancelled() {
            return Err(ArtifactLoadError::Cancelled {
                kind: TrackAnalysis::KIND,
            });
        }
        match source {
            AnalysisSource::File { path, format } => {
                let bytes = super::fetch::read_file::<TrackAnalysis>(path.clone()).await?;
                decode_off_thread(bytes, *format, cancel).await
            }
            AnalysisSource::Url {
                url,
                format,
                headers,
            } => {
                let key = analysis_store_key(self.config(), url, *format)?;
                match format {
                    AnalysisFormat::Binary => self
                        .read_stored_key::<TrackAnalysis, _>(
                            key,
                            url,
                            headers.as_ref(),
                            cancel,
                            |_| Ok(()),
                        )
                        .await
                        .map(Into::into),
                    AnalysisFormat::Json => self
                        .read_stored_key::<JsonAnalysisDocument, _>(
                            key,
                            url,
                            headers.as_ref(),
                            cancel,
                            |_| Ok(()),
                        )
                        .await
                        .map(|document| document.0),
                }
            }
            AnalysisSource::Json(text) => {
                if text.len() > MAX_ARTIFACT_BYTES {
                    return Err(ArtifactLoadError::TooLarge {
                        kind: TrackAnalysis::KIND,
                        bytes: text.len() as u64,
                        limit: MAX_ARTIFACT_BYTES,
                    });
                }
                let text = Arc::clone(text);
                let decoded = task::spawn_blocking(move || {
                    decode_json_analysis(text.as_bytes()).map_err(|reason| {
                        ArtifactLoadError::Decode {
                            kind: TrackAnalysis::KIND,
                            reason,
                        }
                    })
                })
                .await
                .map_err(|_| ArtifactLoadError::Cancelled {
                    kind: TrackAnalysis::KIND,
                })??;
                if cancel.is_cancelled() {
                    return Err(ArtifactLoadError::Cancelled {
                        kind: TrackAnalysis::KIND,
                    });
                }
                Ok(decoded)
            }
            AnalysisSource::Binary(bytes) => {
                if bytes.len() > MAX_ARTIFACT_BYTES {
                    return Err(ArtifactLoadError::TooLarge {
                        kind: TrackAnalysis::KIND,
                        bytes: bytes.len() as u64,
                        limit: MAX_ARTIFACT_BYTES,
                    });
                }
                let bytes = bytes.clone();
                let decoded = task::spawn_blocking(move || {
                    TrackAnalysis::try_from(bytes.as_ref())
                        .map(Into::into)
                        .map_err(|error| ArtifactLoadError::Decode {
                            kind: TrackAnalysis::KIND,
                            reason: error.to_string(),
                        })
                })
                .await
                .map_err(|_| ArtifactLoadError::Cancelled {
                    kind: TrackAnalysis::KIND,
                })??;
                if cancel.is_cancelled() {
                    return Err(ArtifactLoadError::Cancelled {
                        kind: TrackAnalysis::KIND,
                    });
                }
                Ok(decoded)
            }
        }
    }
}

async fn decode_off_thread(
    bytes: Vec<u8>,
    format: AnalysisFormat,
    cancel: &CancelToken,
) -> Result<TrackAnalysis<Option<NonZeroU32>>, ArtifactLoadError> {
    if cancel.is_cancelled() {
        return Err(ArtifactLoadError::Cancelled {
            kind: TrackAnalysis::KIND,
        });
    }
    let decoded = task::spawn_blocking(move || match format {
        AnalysisFormat::Binary => TrackAnalysis::try_from(bytes.as_slice())
            .map(Into::into)
            .map_err(|error| ArtifactLoadError::Decode {
                kind: TrackAnalysis::KIND,
                reason: error.to_string(),
            }),
        AnalysisFormat::Json => {
            decode_json_analysis(&bytes).map_err(|reason| ArtifactLoadError::Decode {
                kind: TrackAnalysis::KIND,
                reason,
            })
        }
    })
    .await
    .map_err(|_| ArtifactLoadError::Cancelled {
        kind: TrackAnalysis::KIND,
    })??;
    if cancel.is_cancelled() {
        return Err(ArtifactLoadError::Cancelled {
            kind: TrackAnalysis::KIND,
        });
    }
    Ok(decoded)
}

fn decode_json_analysis(bytes: &[u8]) -> Result<TrackAnalysis<Option<NonZeroU32>>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    TrackAnalysis::from_json(text).map_err(|error| error.to_string())
}
