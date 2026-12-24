use std::{any::Any, path::PathBuf};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use kithara_bufpool::HasPool;
use kithara_download::{FetchCmd, FetchPeer, InitialResponse, InitialResponseSlot};
use kithara_file::{FileConfig, FileIoError, FileReservation, FileSrc};
use kithara_net::NetError;
use kithara_platform::{CancelScope, sync::Arc, tokio::sync::watch};
use url::Url;

/// Maximum bytes inspected to classify an HTTP source.
pub const PROBE_PREFIX_BYTES: usize = 512;

/// Failure before decoder construction starts.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// Invalid source input or an oversized entry playlist.
    #[error("Invalid data: {detail}")]
    InvalidData { detail: &'static str },
    /// Source transport failed.
    #[error("IO error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
    /// The file owner could not reserve the source session.
    #[error("source reservation failed: {0}")]
    Reservation(#[source] kithara_stream::SourceError),
}

/// Source of an audio resource: either a URL or a local file path.
#[derive(Clone, Debug, derive_more::Display, derive_more::From, PartialEq, Eq)]
pub enum ResourceSrc {
    /// Remote resource accessed through URL (HTTP/HTTPS, or other schemes).
    #[display("{_0}")]
    Url(Url),
    /// Local file accessed directly from disk.
    #[display("{}", _0.display())]
    Path(PathBuf),
}

impl ResourceSrc {
    /// Parse a URL or absolute local path, normalizing `file://` URLs.
    ///
    /// # Errors
    ///
    /// Returns [`ResolveError::InvalidData`] when the input is not a valid source.
    pub fn parse<S: AsRef<str>>(input: S) -> Result<Self, ResolveError> {
        parse_src(input)
    }
}

fn parse_src<S: AsRef<str>>(input: S) -> Result<ResourceSrc, ResolveError> {
    let trimmed = input.as_ref().trim();
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        return Ok(ResourceSrc::Path(path));
    }

    match Url::parse(trimmed) {
        #[cfg(not(target_arch = "wasm32"))]
        Ok(url) if url.scheme() == "file" => {
            let path = url.to_file_path().map_err(|()| ResolveError::InvalidData {
                detail: "invalid file URL",
            })?;
            Ok(ResourceSrc::Path(path))
        }
        #[cfg(target_arch = "wasm32")]
        Ok(url) if url.scheme() == "file" => Err(ResolveError::InvalidData {
            detail: "file:// URL is not supported on wasm",
        }),
        Ok(url) => Ok(ResourceSrc::Url(url)),
        Err(_) => Err(ResolveError::InvalidData {
            detail: "invalid URL or file path (must be absolute)",
        }),
    }
}

/// Detected source type from input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceType {
    /// Remote progressive file (for example MP3, AAC, FLAC, or WAV).
    RemoteFile(Url),
    /// Local file on disk.
    LocalFile(PathBuf),
    /// HLS stream, known from its suffix or resolved HTTP response.
    HlsStream(Url),
}

impl SourceType {
    /// Detect source type from a `ResourceSrc`.
    ///
    /// - `ResourceSrc::Path` -> local file
    /// - URL ending with `.m3u8` -> HLS
    /// - Other URLs -> unresolved progressive candidate
    ///
    /// Playback resolves HTTP candidates from their initial response.
    ///
    /// # Errors
    ///
    /// Returns `ResolveError` to keep the signature of later format probes.
    /// Detection of a path or a URL never fails.
    pub fn detect(src: &ResourceSrc) -> Result<Self, ResolveError> {
        match src {
            ResourceSrc::Path(path) => Ok(Self::LocalFile(path.clone())),
            ResourceSrc::Url(url) => {
                if url.path().to_ascii_lowercase().ends_with(".m3u8") {
                    Ok(Self::HlsStream(url.clone()))
                } else {
                    Ok(Self::RemoteFile(url.clone()))
                }
            }
        }
    }
}

/// Resolved transport protocol of a resource load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceProtocol {
    /// Progressive local or remote file.
    File,
    /// HLS stream.
    Hls,
}

impl SourceProtocol {
    /// Protocol known synchronously before any network inspection.
    #[must_use]
    pub fn initial(src: &ResourceSrc) -> Option<Self> {
        match SourceType::detect(src).ok()? {
            SourceType::HlsStream(_) => Some(Self::Hls),
            SourceType::LocalFile(_) => Some(Self::File),
            SourceType::RemoteFile(url) => {
                (!matches!(url.scheme(), "http" | "https")).then_some(Self::File)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HeaderClass {
    Hls,
    File,
    InspectBody,
}

fn classify_headers(content_type: Option<&str>) -> HeaderClass {
    let mime = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "application/vnd.apple.mpegurl"
        | "application/x-mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl" => HeaderClass::Hls,
        "" | "text/plain" | "application/octet-stream" | "binary/octet-stream" => {
            HeaderClass::InspectBody
        }
        _ => HeaderClass::File,
    }
}

fn playlist_start(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start()
}

/// Source selected from its path, URL, or retained HTTP response.
pub enum ResolvedSource {
    File {
        src: ResourceSrc,
        response: Option<InitialResponseSlot>,
    },
    Hls {
        url: Url,
        playlist: Option<Bytes>,
    },
}

/// Result of source resolution, transferred once to the playback assembler.
pub struct SourceResolution<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Selected protocol and retained initial response.
    pub source: ResolvedSource,
    /// Request headers with cross-origin credentials removed.
    pub headers: Option<kithara_net::Headers>,
    /// File session claimed before the probe, when the result is a file.
    pub reservation: Option<FileReservation<S>>,
}

struct Resolution<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    file: FileConfig<S>,
    headers: Option<kithara_net::Headers>,
    file_reservation: Option<FileReservation<S>>,
}

fn without_credentials(headers: &kithara_net::Headers) -> kithara_net::Headers {
    let mut retained = kithara_net::Headers::default();
    for (name, value) in headers.iter() {
        if !["authorization", "proxy-authorization", "cookie"]
            .iter()
            .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
        {
            retained.insert(name, value);
        }
    }
    retained
}

fn network_error(error: NetError) -> ResolveError {
    ResolveError::Io {
        source: std::io::Error::other(error),
    }
}

/// Inspect a bounded prefix, stopping as soon as the playlist marker is complete.
async fn read_prefix(response: &mut InitialResponse) -> Result<Bytes, ResolveError> {
    let mut prefix = BytesMut::with_capacity(PROBE_PREFIX_BYTES);
    while prefix.len() < PROBE_PREFIX_BYTES {
        let Some(chunk) = response.next().await else {
            break;
        };
        let chunk = chunk.map_err(network_error)?;
        let inspected = chunk.len().min(PROBE_PREFIX_BYTES - prefix.len());
        prefix.extend_from_slice(&chunk[..inspected]);
        if inspected < chunk.len() {
            response.prepend(chunk.slice(inspected..));
        }
        if playlist_start(&prefix).starts_with(b"#EXTM3U") {
            break;
        }
    }
    Ok(prefix.freeze())
}

/// Collect the entry playlist and normalize the prefix accepted during classification.
async fn collect_playlist(
    mut response: InitialResponse,
    prefix: Bytes,
) -> Result<Bytes, ResolveError> {
    let mut bytes = BytesMut::from(prefix.as_ref());
    while let Some(chunk) = response.next().await {
        let chunk = chunk.map_err(network_error)?;
        if bytes.len().saturating_add(chunk.len()) > kithara_hls::config::MAX_INITIAL_PLAYLIST_BYTES
        {
            return Err(ResolveError::InvalidData {
                detail: "entry playlist exceeds byte limit",
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Bytes::copy_from_slice(playlist_start(&bytes)))
}

#[derive(Clone)]
enum Classification {
    File { url: Url },
    Hls { url: Url, playlist: Bytes },
    Error(FileIoError),
}

/// The feed a session publishes its classification on.
/// Only the resolver that created the session shares the token.
/// A successor can then tell a saved verdict from an unclassified session.
struct ClassificationFeed {
    resolver: Arc<()>,
    receiver: watch::Receiver<Option<Classification>>,
}

async fn await_classification(
    mut rx: watch::Receiver<Option<Classification>>,
) -> Option<Classification> {
    loop {
        if let Some(outcome) = rx.borrow_and_update().clone() {
            return Some(outcome);
        }
        if rx.changed().await.is_err() {
            return rx.borrow().clone();
        }
    }
}

fn strip_cross_origin_credentials<S>(config: &mut Resolution<S>, original: &Url, effective: &Url)
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if original.origin() != effective.origin() {
        config.headers = config.headers.as_ref().map(without_credentials);
    }
}

/// Resolve a source and transfer its retained response and file reservation.
/// Cancellation releases an unclassified writer before it wakes followers.
///
/// # Errors
/// Returns invalid source, transport, or file reservation failures.
pub async fn resolve_source<S>(file: FileConfig<S>) -> Result<SourceResolution<S>, ResolveError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let mut config = Resolution {
        headers: file.headers().clone(),
        file_reservation: None,
        file,
    };
    let source = resolve_cancellable(&mut config).await?;
    Ok(SourceResolution {
        source,
        headers: config.headers,
        reservation: config.file_reservation,
    })
}

async fn resolve_cancellable<S>(config: &mut Resolution<S>) -> Result<ResolvedSource, ResolveError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if let Some(cancel) = config.file.cancel().clone() {
        kithara_platform::tokio::select! {
            biased;
            () = cancel.cancelled() => Err(network_error(NetError::Cancelled)),
            result = resolve_uncancelled(config) => result,
        }
    } else {
        resolve_uncancelled(config).await
    }
}

/// Resolves the source when cancellation is not racing. The probe loop declares
/// `classification_tx` before `reservation` so cancellation drops `reservation`
/// (removing the failed slot) before waking followers.
///
/// A session an earlier resolver created carries its verdict, whoever holds
/// the writer role now. A session a queue prefetch left is already classified,
/// so its successor resumes the retained prefix instead of probing the URL
/// again. A session this call created has no verdict yet, and only its writer
/// can establish one.
async fn resolve_uncancelled<S>(config: &mut Resolution<S>) -> Result<ResolvedSource, ResolveError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let src = match config.file.src() {
        FileSrc::Local(path) => ResourceSrc::Path(path.clone()),
        FileSrc::Remote(url) => ResourceSrc::Url(url.clone()),
    };
    let url = match SourceType::detect(&src)? {
        SourceType::LocalFile(path) => {
            return Ok(ResolvedSource::File {
                src: ResourceSrc::Path(path),
                response: None,
            });
        }
        SourceType::HlsStream(url) => {
            return Ok(ResolvedSource::Hls {
                url,
                playlist: None,
            });
        }
        SourceType::RemoteFile(url) => url,
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(ResolvedSource::File {
            src: ResourceSrc::Url(url),
            response: None,
        });
    }
    loop {
        let (classification_tx, classification_rx) = watch::channel::<Option<Classification>>(None);
        let resolver = Arc::new(());
        let context: Arc<dyn Any + Send + Sync> = Arc::new(ClassificationFeed {
            resolver: Arc::clone(&resolver),
            receiver: classification_rx,
        });
        let reservation = kithara_file::File::<S>::reserve_remote(&config.file, Some(context))
            .map_err(ResolveError::Reservation)?;
        let verdict = reservation.as_ref().and_then(|reserved| {
            reserved
                .context()
                .and_then(|ctx| ctx.downcast::<ClassificationFeed>().ok())
                .filter(|feed| !Arc::ptr_eq(&feed.resolver, &resolver))
        });
        if let Some(feed) = verdict {
            match await_classification(feed.receiver.clone()).await {
                Some(Classification::Hls {
                    url: effective_url,
                    playlist,
                }) => {
                    drop(reservation);
                    strip_cross_origin_credentials(config, &url, &effective_url);
                    return Ok(ResolvedSource::Hls {
                        url: effective_url,
                        playlist: Some(playlist),
                    });
                }
                Some(Classification::File { url: effective_url }) => {
                    strip_cross_origin_credentials(config, &url, &effective_url);
                    config.file_reservation = reservation;
                    return Ok(ResolvedSource::File {
                        src: ResourceSrc::Url(effective_url),
                        response: None,
                    });
                }
                Some(Classification::Error(reason)) => {
                    drop(reservation);
                    return Err(reason.cause.map_or_else(
                        || ResolveError::Io {
                            source: std::io::Error::other(reason.message),
                        },
                        |net| network_error(*net),
                    ));
                }
                None => {
                    drop(reservation);
                    continue;
                }
            }
        }
        if !reservation.as_ref().is_some_and(FileReservation::is_writer) {
            config.file_reservation = reservation;
            return Ok(ResolvedSource::File {
                src: ResourceSrc::Url(url),
                response: None,
            });
        }
        return probe_writer(config, url, reservation, &classification_tx).await;
    }
}

async fn probe_writer<S>(
    config: &mut Resolution<S>,
    url: Url,
    reservation: Option<FileReservation<S>>,
    classification_tx: &watch::Sender<Option<Classification>>,
) -> Result<ResolvedSource, ResolveError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let Some(downloader) = config.file.downloader().as_ref() else {
        let error = ResolveError::InvalidData {
            detail: "a remote file source requires a Downloader",
        };
        return Err(fail_probe(reservation.as_ref(), classification_tx, error));
    };
    let scope = CancelScope::new(config.file.cancel().clone());
    let cancel = scope.token();
    let peer = downloader.register(
        Arc::new(FetchPeer {
            cancel: cancel.clone(),
        }),
        config.file.bus().clone(),
    );
    let response = peer
        .open(
            FetchCmd::get(url.clone())
                .retry_policy(kithara_net::RetryPolicy::builder().max_retries(0).build())
                .cancel(cancel)
                .maybe_headers(config.headers.clone())
                .build(),
        )
        .await;
    let mut response = match response {
        Ok(response) => response,
        Err(NetError::Cancelled) => return Err(network_error(NetError::Cancelled)),
        Err(error) => {
            return Err(fail_probe(
                reservation.as_ref(),
                classification_tx,
                network_error(error),
            ));
        }
    };
    let effective_url = response.url.clone().unwrap_or_else(|| url.clone());
    strip_cross_origin_credentials(config, &url, &effective_url);
    let class = classify_headers(response.headers.get("content-type"));
    let prefix = if class == HeaderClass::InspectBody {
        match read_prefix(&mut response).await {
            Ok(prefix) => prefix,
            Err(error) => {
                return Err(fail_probe(reservation.as_ref(), classification_tx, error));
            }
        }
    } else {
        Bytes::new()
    };
    if class == HeaderClass::Hls
        || (class == HeaderClass::InspectBody && playlist_start(&prefix).starts_with(b"#EXTM3U"))
    {
        let playlist = match collect_playlist(response, prefix).await {
            Ok(playlist) => playlist,
            Err(error) => {
                let _ = classification_tx.send(Some(Classification::Error(file_io_error(&error))));
                return Err(error);
            }
        };
        let _ = classification_tx.send(Some(Classification::Hls {
            url: effective_url.clone(),
            playlist: playlist.clone(),
        }));
        drop(reservation);
        return Ok(ResolvedSource::Hls {
            url: effective_url,
            playlist: Some(playlist),
        });
    }
    response.prepend(prefix);
    let _ = classification_tx.send(Some(Classification::File {
        url: effective_url.clone(),
    }));
    config.file_reservation = reservation;
    Ok(ResolvedSource::File {
        src: ResourceSrc::Url(effective_url),
        response: Some(response.into()),
    })
}

fn file_io_error(error: &ResolveError) -> FileIoError {
    match error {
        ResolveError::Io { source } => source
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<NetError>()),
        _ => None,
    }
    .map_or_else(
        || FileIoError::from(error.to_string()),
        |net| FileIoError::net(net.to_string(), net.clone()),
    )
}

/// Ends a probe that failed before it could classify the source.
/// The reserved file session records the failure as its first fetch would.
/// Every lease on the resource and the file bus carry the typed cause.
/// Followers then learn that the probe failed.
fn fail_probe<S>(
    reservation: Option<&FileReservation<S>>,
    classification_tx: &watch::Sender<Option<Classification>>,
    error: ResolveError,
) -> ResolveError
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let reason = file_io_error(&error);
    if let Some(reservation) = reservation {
        reservation.fail(reason.clone());
    }
    let _ = classification_tx.send(Some(Classification::Error(reason)));
    error
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
