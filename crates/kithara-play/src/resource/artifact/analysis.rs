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

/// Decoded analysis snapshot preserving optional sample rate and JSON metadata.
pub(crate) type AnalysisSnapshot = TrackAnalysis<Option<NonZeroU32>>;

type AnalysisDecoder = fn(&[u8]) -> Result<AnalysisSnapshot, String>;
type AnalysisOwnedDecoder = fn(Vec<u8>) -> Result<AnalysisSnapshot, String>;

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
    /// Inline JSON v1 document text; does no filesystem or network I/O.
    Json(Arc<str>),
    /// Inline binary v1 document bytes; does no filesystem or network I/O.
    Binary(Bytes),
}

#[derive(Clone)]
pub(crate) struct ConfiguredAnalysis {
    pub(crate) source: AnalysisSource,
    decode: AnalysisDecoder,
    decode_owned: AnalysisOwnedDecoder,
}

impl ConfiguredAnalysis {
    pub(crate) fn new(source: AnalysisSource) -> Self {
        let (decode, decode_owned) = decoders_for(&source);
        Self {
            source,
            decode,
            decode_owned,
        }
    }
}

enum AnalysisBytes {
    Owned(Vec<u8>),
    Binary(Bytes),
    Json(Arc<str>),
}

impl AnalysisBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes.as_slice(),
            Self::Binary(bytes) => bytes.as_ref(),
            Self::Json(text) => text.as_bytes(),
        }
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
    let discriminator = match format {
        AnalysisFormat::Binary => "analysis-bin",
        AnalysisFormat::Json => "analysis-json",
    };
    let source = AssetSource::Remote {
        discriminator: Some(discriminator.to_owned()),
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
    scope
        .key(&AssetResource::Url(normalized))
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
    /// decoding and do zero filesystem or network I/O.
    ///
    /// # Errors
    /// Returns cancelled, oversized, scheme, fetch, or decode errors.
    pub async fn read_analysis(
        &self,
        source: &AnalysisSource,
        cancel: &CancelToken,
    ) -> Result<AnalysisSnapshot, ArtifactLoadError> {
        let (decode, decode_owned) = decoders_for(source);
        self.read_analysis_with(source, decode, decode_owned, cancel)
            .await
    }

    /// Read and decode the analysis source configured on this resource under
    /// `cancel`, returning `Ok(None)` when no analysis source is set.
    ///
    /// # Errors
    /// Returns cancelled, oversized, scheme, fetch, or decode errors.
    pub async fn read_configured_analysis(
        &self,
        cancel: &CancelToken,
    ) -> Result<Option<AnalysisSnapshot>, ArtifactLoadError> {
        let Some(configured) = self.config.analysis.as_ref() else {
            return Ok(None);
        };
        self.read_analysis_with(
            &configured.source,
            configured.decode,
            configured.decode_owned,
            cancel,
        )
        .await
        .map(Some)
    }

    async fn read_analysis_with(
        &self,
        source: &AnalysisSource,
        decode: AnalysisDecoder,
        decode_owned: AnalysisOwnedDecoder,
        cancel: &CancelToken,
    ) -> Result<AnalysisSnapshot, ArtifactLoadError> {
        if cancel.is_cancelled() {
            return Err(ArtifactLoadError::Cancelled {
                kind: TrackAnalysis::KIND,
            });
        }
        match source {
            AnalysisSource::File { path, .. } => {
                let bytes = super::fetch::read_file(path.clone(), TrackAnalysis::KIND).await?;
                decode_off_thread(AnalysisBytes::Owned(bytes), decode, cancel).await
            }
            AnalysisSource::Url {
                url,
                format,
                headers,
            } => {
                let key = analysis_store_key(self.config, url, *format)?;
                let spec = super::fetch::DecodeSpec {
                    kind: TrackAnalysis::KIND,
                    decode: decode_owned,
                };
                self.read_stored_key(key, url, headers.as_ref(), cancel, spec, accept_all)
                    .await
            }
            AnalysisSource::Json(text) => {
                check_inline_size(text.len())?;
                decode_off_thread(AnalysisBytes::Json(Arc::clone(text)), decode, cancel).await
            }
            AnalysisSource::Binary(bytes) => {
                check_inline_size(bytes.len())?;
                decode_off_thread(AnalysisBytes::Binary(bytes.clone()), decode, cancel).await
            }
        }
    }
}

fn accept_all(_: &AnalysisSnapshot) -> Result<(), String> {
    Ok(())
}

const fn check_inline_size(len: usize) -> Result<(), ArtifactLoadError> {
    if len > MAX_ARTIFACT_BYTES {
        return Err(ArtifactLoadError::TooLarge {
            kind: TrackAnalysis::KIND,
            bytes: len as u64,
            limit: MAX_ARTIFACT_BYTES,
        });
    }
    Ok(())
}

fn decoders_for(source: &AnalysisSource) -> (AnalysisDecoder, AnalysisOwnedDecoder) {
    match source {
        AnalysisSource::File {
            format: AnalysisFormat::Binary,
            ..
        }
        | AnalysisSource::Url {
            format: AnalysisFormat::Binary,
            ..
        }
        | AnalysisSource::Binary(_) => (decode_binary_analysis, decode_binary_owned),
        AnalysisSource::File {
            format: AnalysisFormat::Json,
            ..
        }
        | AnalysisSource::Url {
            format: AnalysisFormat::Json,
            ..
        }
        | AnalysisSource::Json(_) => (decode_json_analysis, decode_json_owned),
    }
}

async fn decode_off_thread(
    bytes: AnalysisBytes,
    decode: AnalysisDecoder,
    cancel: &CancelToken,
) -> Result<AnalysisSnapshot, ArtifactLoadError> {
    if cancel.is_cancelled() {
        return Err(ArtifactLoadError::Cancelled {
            kind: TrackAnalysis::KIND,
        });
    }
    let decoded = task::spawn_blocking(move || {
        decode(bytes.as_slice()).map_err(|reason| ArtifactLoadError::Decode {
            reason,
            kind: TrackAnalysis::KIND,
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

fn decode_binary_analysis(bytes: &[u8]) -> Result<AnalysisSnapshot, String> {
    TrackAnalysis::try_from(bytes)
        .map(Into::into)
        .map_err(|error| error.to_string())
}

fn decode_binary_owned(bytes: Vec<u8>) -> Result<AnalysisSnapshot, String> {
    decode_binary_analysis(&bytes)
}

fn decode_json_analysis(bytes: &[u8]) -> Result<AnalysisSnapshot, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    TrackAnalysis::from_json(text).map_err(|error| error.to_string())
}

fn decode_json_owned(bytes: Vec<u8>) -> Result<AnalysisSnapshot, String> {
    decode_json_analysis(&bytes)
}
