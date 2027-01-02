use std::{fmt::Display, fs::File, io::Read, path::PathBuf};

use kithara_assets::{
    AcquisitionResult, AssetReader, AssetResource, AssetWriter, ReadSide, ResourceKey, WriteSide,
};
use kithara_bufpool::HasPool;
use kithara_download::{FetchCmd, FetchPeer};
use kithara_net::{Headers, NetError};
use kithara_platform::{
    CancelScope, CancelToken,
    sync::Arc,
    tokio::{self, task},
};
use thiserror::Error;
use tracing::warn;
use url::Url;

use super::{ArtifactDocument, ArtifactRequest};
use crate::resource::{PlaybackResamplerBackend, ResourceConfig, ResourceSrc};

/// Largest document any artifact can arrive as. An analysis document or
/// cover summarizes a track instead of copying it. Anything past this is a
/// wrong URL, refused once declared or received bytes pass the cap.
pub const MAX_ARTIFACT_BYTES: usize = 8 * 1024 * 1024;

/// Why an artifact document never reached the track it was read for.
///
/// Every variant is terminal for that read: nothing is read in its place.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ArtifactLoadError {
    #[error("the {kind} artifact load was cancelled")]
    Cancelled { kind: &'static str },
    #[error("the {kind} artifact is not a document this build reads: {reason}")]
    Decode { kind: &'static str, reason: String },
    #[error("the {kind} artifact at {src} could not be read: {reason}")]
    Fetch {
        kind: &'static str,
        src: String,
        reason: String,
    },
    #[error("no downloader is configured to read the {kind} artifact at {url}")]
    NoDownloader { kind: &'static str, url: Url },
    #[error("the {kind} artifact is {bytes} bytes, past the {limit} a document may hold")]
    TooLarge {
        kind: &'static str,
        bytes: u64,
        limit: usize,
    },
    #[error("{scheme} is not a scheme a {kind} artifact is read from")]
    Scheme { kind: &'static str, scheme: String },
}

pub(super) enum DecodeFn<T> {
    Owned(fn(Vec<u8>) -> Result<T, String>),
    Borrowed(fn(&[u8]) -> Result<T, String>),
}

impl<T> Clone for DecodeFn<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for DecodeFn<T> {}

pub(super) struct DecodeSpec<T> {
    pub(super) kind: &'static str,
    pub(super) decode: DecodeFn<T>,
}

impl<T> Clone for DecodeSpec<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for DecodeSpec<T> {}

/// The I/O a track lends its artifact documents. Holds its shared
/// downloader, asset store, audio headers, and cancel token.
///
/// Built from a [`ResourceConfig`], so a document rides the same transport and
/// lands in the same store scope as the audio it belongs to.
pub struct ArtifactFetch<'a, S, B: Default = PlaybackResamplerBackend>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) config: &'a ResourceConfig<S, B>,
}

impl<'a, S, B: Default> ArtifactFetch<'a, S, B>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[must_use]
    pub const fn new(config: &'a ResourceConfig<S, B>) -> Self {
        Self { config }
    }

    /// Headers a track artifact sends to `url`. The audio source's credentials
    /// belong to the audio host. Artifacts from other hosts fetch plain, so no
    /// token can leak to a third host.
    pub(super) fn headers_for(&self, url: &Url) -> Option<Headers> {
        let ResourceSrc::Url(audio) = self.config.source() else {
            return None;
        };
        (audio.host_str() == url.host_str() && audio.scheme() == url.scheme())
            .then(|| self.config.headers.clone())
            .flatten()
    }

    /// Read one artifact document of the track from `src`, under the track's
    /// own token, so it ends with the load it was read beside.
    ///
    /// # Errors
    ///
    /// Returns why the document could not be read or did not parse.
    pub async fn load<T: ArtifactDocument>(
        &self,
        src: &ResourceSrc,
    ) -> Result<T, ArtifactLoadError> {
        let cancel = self.config.cancel();
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ArtifactLoadError::Cancelled { kind: T::KIND });
        }
        let bytes = match src {
            ResourceSrc::Path(path) => read_file(path.clone(), T::KIND).await?,
            ResourceSrc::Url(url) => {
                check_scheme(url, T::KIND)?;
                self.download(url, self.headers_for(url), cancel, T::KIND)
                    .await?
            }
        };
        decode_bytes(
            bytes,
            DecodeSpec {
                kind: T::KIND,
                decode: DecodeFn::Owned(T::decode),
            },
        )
    }

    /// Read the document `request` names, under `cancel`.
    ///
    /// A URL document uses the track's asset store, keyed by that URL in the
    /// track's own scope. A stored document is read without the network; one past
    /// [`MAX_ARTIFACT_BYTES`], or one that does not read, is removed so the next
    /// read downloads it. A missing one is downloaded with exactly the request's
    /// headers and stored only once it reads and `cancel` has not fired. A read
    /// that finds it already downloading waits, without a thread, until that
    /// download lets go, then tries again. A path is read from its file.
    ///
    /// # Errors
    /// Returns why the document could not be read, stored, or parsed.
    pub async fn read<T>(
        &self,
        request: &ArtifactRequest,
        cancel: &CancelToken,
    ) -> Result<T, ArtifactLoadError>
    where
        T: ArtifactDocument + Send + 'static,
    {
        self.read_checked(request, cancel, |_| Ok(())).await
    }

    /// Validates caller-specific document identity before committing a download.
    ///
    /// # Errors
    /// Returns read, decode or validation errors; rejected documents are not retained.
    pub(super) async fn read_checked<T, F>(
        &self,
        request: &ArtifactRequest,
        cancel: &CancelToken,
        check: F,
    ) -> Result<T, ArtifactLoadError>
    where
        T: ArtifactDocument + Send + 'static,
        F: FnOnce(&T) -> Result<(), String> + Send + 'static,
    {
        if cancel.is_cancelled() {
            return Err(ArtifactLoadError::Cancelled { kind: T::KIND });
        }
        match &request.src {
            ResourceSrc::Path(path) => checked(
                decode_bytes(
                    read_file(path.clone(), T::KIND).await?,
                    DecodeSpec {
                        kind: T::KIND,
                        decode: DecodeFn::Owned(T::decode),
                    },
                )?,
                T::KIND,
                Some(check),
            ),
            ResourceSrc::Url(url) => {
                self.read_stored(url, request.headers.as_ref(), cancel, check)
                    .await
            }
        }
    }

    async fn read_stored<T, F>(
        &self,
        url: &Url,
        headers: Option<&Headers>,
        cancel: &CancelToken,
        check: F,
    ) -> Result<T, ArtifactLoadError>
    where
        T: ArtifactDocument + Send + 'static,
        F: FnOnce(&T) -> Result<(), String> + Send + 'static,
    {
        check_scheme(url, T::KIND)?;
        let key = self
            .config
            .asset_key(&AssetResource::Url(url.clone()))
            .map_err(|error| fetch_failure(url, T::KIND, error))?;
        let spec = DecodeSpec {
            kind: T::KIND,
            decode: DecodeFn::Owned(T::decode),
        };
        self.read_stored_key(key, url, headers, cancel, spec, Some(check))
            .await
    }

    pub(super) async fn read_stored_key<T, F>(
        &self,
        key: ResourceKey,
        url: &Url,
        headers: Option<&Headers>,
        cancel: &CancelToken,
        spec: DecodeSpec<T>,
        check: Option<F>,
    ) -> Result<T, ArtifactLoadError>
    where
        T: Send + 'static,
        F: FnOnce(&T) -> Result<(), String> + Send + 'static,
    {
        let kind = spec.kind;
        check_scheme(url, kind)?;
        let store = self.config.store();
        loop {
            match store
                .acquire_resource(&key, None)
                .map_err(|error| fetch_failure(url, kind, error))?
            {
                AcquisitionResult::Ready(reader) => {
                    return self.take_stored(reader, &key, url, spec, check).await;
                }
                AcquisitionResult::Pending(writer) => {
                    return self.fill(writer, url, headers, cancel, spec, check).await;
                }
                AcquisitionResult::Joined(reader) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            return Err(ArtifactLoadError::Cancelled { kind });
                        }
                        () = reader.writer_released() => {}
                    }
                }
                _ => {
                    return Err(fetch_failure(
                        url,
                        kind,
                        "the store answered with an acquisition this build does not read",
                    ));
                }
            }
        }
    }

    async fn take_stored<T, F>(
        &self,
        reader: AssetReader<S>,
        key: &ResourceKey,
        url: &Url,
        spec: DecodeSpec<T>,
        check: Option<F>,
    ) -> Result<T, ArtifactLoadError>
    where
        T: Send + 'static,
        F: FnOnce(&T) -> Result<(), String> + Send + 'static,
    {
        let stored_url = url.clone();
        let kind = spec.kind;
        let read = task::spawn_blocking(move || stored_bytes(&reader, &stored_url, kind))
            .await
            .map_err(|_| ArtifactLoadError::Cancelled { kind })?;
        let rejected = match read.and_then(|bytes| decode_bytes(bytes, spec)) {
            Ok(document) => return checked(document, kind, check),
            Err(
                error @ (ArtifactLoadError::Decode { .. } | ArtifactLoadError::TooLarge { .. }),
            ) => error,
            Err(error) => return Err(error),
        };
        if let Err(error) = self.config.store().remove_resource(key) {
            warn!(%url, %error, "a stored document that does not read could not be removed");
        }
        Err(rejected)
    }

    async fn fill<T, F>(
        &self,
        writer: AssetWriter<S>,
        url: &Url,
        headers: Option<&Headers>,
        cancel: &CancelToken,
        spec: DecodeSpec<T>,
        check: Option<F>,
    ) -> Result<T, ArtifactLoadError>
    where
        T: Send + 'static,
        F: FnOnce(&T) -> Result<(), String> + Send + 'static,
    {
        let kind = spec.kind;
        let downloaded = self
            .download(url, headers.cloned(), Some(cancel), kind)
            .await;
        let (url, cancel) = (url.clone(), cancel.clone());
        task::spawn_blocking(move || settle(writer, downloaded, &url, &cancel, spec, check))
            .await
            .map_err(|_| ArtifactLoadError::Cancelled { kind })?
    }

    async fn download(
        &self,
        url: &Url,
        headers: Option<Headers>,
        cancel: Option<&CancelToken>,
        kind: &'static str,
    ) -> Result<Vec<u8>, ArtifactLoadError> {
        let downloader =
            self.config
                .downloader
                .as_ref()
                .ok_or_else(|| ArtifactLoadError::NoDownloader {
                    kind,
                    url: url.clone(),
                })?;
        let scope = CancelScope::new(cancel.cloned());
        let token = scope.token();
        let fetch = async {
            let handle = downloader.register(
                Arc::new(FetchPeer {
                    cancel: scope.token(),
                }),
                None,
            );
            let cmd = FetchCmd::get(url.clone())
                .cancel(scope.token())
                .maybe_headers(headers)
                .max_bytes(MAX_ARTIFACT_BYTES as u64)
                .build();
            let body = handle
                .execute(cmd)
                .await
                .map_err(|error| net_failure(url, kind, error))?
                .body;
            body.collect()
                .await
                .map(Vec::from)
                .map_err(|error| net_failure(url, kind, error))
        };
        tokio::select! {
            biased;
            () = token.cancelled() => Err(ArtifactLoadError::Cancelled { kind }),
            downloaded = fetch => downloaded,
        }
    }
}

fn stored_bytes<R>(reader: &R, url: &Url, kind: &'static str) -> Result<Vec<u8>, ArtifactLoadError>
where
    R: ReadSide,
{
    let len = reader
        .len()
        .ok_or_else(|| fetch_failure(url, kind, "the stored document has no length"))?;
    if len > MAX_ARTIFACT_BYTES as u64 {
        return Err(ArtifactLoadError::TooLarge {
            bytes: len,
            kind,
            limit: MAX_ARTIFACT_BYTES,
        });
    }
    let mut bytes = vec![0; usize::try_from(len).map_err(|error| fetch_failure(url, kind, error))?];
    let read = reader
        .read_at(0, &mut bytes)
        .map_err(|error| fetch_failure(url, kind, error))?;
    bytes.truncate(read);
    Ok(bytes)
}

fn settle<T, S, F>(
    writer: AssetWriter<S>,
    downloaded: Result<Vec<u8>, ArtifactLoadError>,
    url: &Url,
    cancel: &CancelToken,
    spec: DecodeSpec<T>,
    check: Option<F>,
) -> Result<T, ArtifactLoadError>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: FnOnce(&T) -> Result<(), String>,
{
    let kind = spec.kind;
    let bytes = match downloaded {
        Ok(bytes) => bytes,
        Err(error) => {
            writer.fail(error.to_string());
            return Err(error);
        }
    };
    let len = bytes.len() as u64;
    if let Err(error) = writer.write_at(0, &bytes) {
        writer.fail(error.to_string());
        return Err(fetch_failure(url, kind, error));
    }
    match decode_bytes(bytes, spec).and_then(|document| checked(document, kind, check)) {
        Ok(_) if cancel.is_cancelled() => {
            writer.fail("the read was cancelled".to_owned());
            Err(ArtifactLoadError::Cancelled { kind })
        }
        Ok(document) => {
            writer
                .commit(Some(len))
                .map_err(|error| fetch_failure(url, kind, error))?;
            Ok(document)
        }
        Err(error) => {
            writer.fail(error.to_string());
            Err(error)
        }
    }
}

fn decode_bytes<T>(bytes: Vec<u8>, spec: DecodeSpec<T>) -> Result<T, ArtifactLoadError> {
    let result = match spec.decode {
        DecodeFn::Owned(decode) => decode(bytes),
        DecodeFn::Borrowed(decode) => decode(&bytes),
    };
    result.map_err(|reason| ArtifactLoadError::Decode {
        reason,
        kind: spec.kind,
    })
}

fn checked<T, F: FnOnce(&T) -> Result<(), String>>(
    document: T,
    kind: &'static str,
    check: Option<F>,
) -> Result<T, ArtifactLoadError> {
    if let Some(check) = check {
        check(&document).map_err(|reason| ArtifactLoadError::Decode { reason, kind })?;
    }
    Ok(document)
}

fn check_scheme(url: &Url, kind: &'static str) -> Result<(), ArtifactLoadError> {
    if matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    Err(ArtifactLoadError::Scheme {
        kind,
        scheme: url.scheme().to_owned(),
    })
}

fn fetch_failure(url: &Url, kind: &'static str, reason: impl Display) -> ArtifactLoadError {
    ArtifactLoadError::Fetch {
        kind,
        src: url.to_string(),
        reason: reason.to_string(),
    }
}

fn net_failure(url: &Url, kind: &'static str, error: NetError) -> ArtifactLoadError {
    match error {
        NetError::Cancelled => ArtifactLoadError::Cancelled { kind },
        NetError::TooLarge { bytes, .. } => ArtifactLoadError::TooLarge {
            bytes,
            kind,
            limit: MAX_ARTIFACT_BYTES,
        },
        error => fetch_failure(url, kind, error),
    }
}

pub(super) async fn read_file(
    path: PathBuf,
    kind: &'static str,
) -> Result<Vec<u8>, ArtifactLoadError> {
    let display = path.display().to_string();
    let read = task::spawn_blocking(move || read_capped(&path))
        .await
        .map_err(|_| ArtifactLoadError::Cancelled { kind })?;
    match read {
        Ok(Capped::Bytes(bytes)) => Ok(bytes),
        Ok(Capped::TooLarge { bytes }) => Err(ArtifactLoadError::TooLarge {
            bytes,
            kind,
            limit: MAX_ARTIFACT_BYTES,
        }),
        Err(error) => Err(ArtifactLoadError::Fetch {
            kind,
            src: display,
            reason: error.to_string(),
        }),
    }
}

enum Capped {
    Bytes(Vec<u8>),
    TooLarge { bytes: u64 },
}

fn read_capped(path: &PathBuf) -> std::io::Result<Capped> {
    let file = File::open(path)?;
    let declared = file.metadata()?.len();
    if declared > MAX_ARTIFACT_BYTES as u64 {
        return Ok(Capped::TooLarge { bytes: declared });
    }
    let mut bytes = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
    file.take(MAX_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Ok(Capped::TooLarge {
            bytes: bytes.len() as u64,
        });
    }
    Ok(Capped::Bytes(bytes))
}
