use std::path::PathBuf;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use kithara_bufpool::HasPool;
use kithara_decode::DecodeError;
use kithara_download::{FetchCmd, InitialResponse, InitialResponseSlot};
use kithara_net::NetError;
use kithara_platform::{CancelScope, sync::Arc};
use url::Url;

use super::ResourceConfig;
use crate::{consts, peer::FetchPeer};

/// Source of an audio resource: either a URL or a local file path.
#[derive(Clone, Debug, derive_more::Display, derive_more::From, PartialEq, Eq)]
pub enum ResourceSrc {
    /// Remote resource accessed via URL (HTTP/HTTPS, or other schemes).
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
    /// Returns [`DecodeError::InvalidData`] when the input is not a valid source.
    pub fn parse<S: AsRef<str>>(input: S) -> Result<Self, DecodeError> {
        parse_src(input)
    }
}

pub(crate) fn parse_src<S: AsRef<str>>(input: S) -> Result<ResourceSrc, DecodeError> {
    let trimmed = input.as_ref().trim();
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        return Ok(ResourceSrc::Path(path));
    }

    match Url::parse(trimmed) {
        #[cfg(not(target_arch = "wasm32"))]
        Ok(url) if url.scheme() == "file" => {
            let path = url.to_file_path().map_err(|()| DecodeError::InvalidData {
                detail: "invalid file URL",
            })?;
            Ok(ResourceSrc::Path(path))
        }
        #[cfg(target_arch = "wasm32")]
        Ok(url) if url.scheme() == "file" => Err(DecodeError::InvalidData {
            detail: "file:// URL is not supported on wasm",
        }),
        Ok(url) => Ok(ResourceSrc::Url(url)),
        Err(_) => Err(DecodeError::InvalidData {
            detail: "invalid URL or file path (must be absolute)",
        }),
    }
}

/// Detected source type from input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceType {
    /// Remote progressive file (MP3, AAC, FLAC, WAV, etc.)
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
    /// Returns `DecodeError` if detection fails (currently never — kept for
    /// API symmetry with future format probes).
    pub fn detect(src: &ResourceSrc) -> Result<Self, DecodeError> {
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

pub(crate) enum ResolvedSource {
    File {
        src: ResourceSrc,
        response: Option<InitialResponseSlot>,
    },
    Hls {
        url: Url,
        playlist: Option<Bytes>,
    },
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

fn network_error(error: NetError) -> DecodeError {
    DecodeError::Io {
        source: std::io::Error::other(error),
    }
}

/// Inspect a bounded prefix, stopping as soon as the playlist marker is complete.
async fn read_prefix(response: &mut InitialResponse) -> Result<Bytes, DecodeError> {
    let mut prefix = BytesMut::with_capacity(consts::PROBE_PREFIX_BYTES);
    while prefix.len() < consts::PROBE_PREFIX_BYTES {
        let Some(chunk) = response.next().await else {
            break;
        };
        let chunk = chunk.map_err(network_error)?;
        let inspected = chunk.len().min(consts::PROBE_PREFIX_BYTES - prefix.len());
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
) -> Result<Bytes, DecodeError> {
    let mut bytes = BytesMut::from(prefix.as_ref());
    while let Some(chunk) = response.next().await {
        let chunk = chunk.map_err(network_error)?;
        if bytes.len().saturating_add(chunk.len()) > kithara_hls::config::MAX_INITIAL_PLAYLIST_BYTES
        {
            return Err(DecodeError::InvalidData {
                detail: "entry playlist exceeds byte limit",
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Bytes::copy_from_slice(playlist_start(&bytes)))
}

pub(crate) async fn resolve_source<S, B: Default + Send + Sync>(
    config: &mut ResourceConfig<S, B>,
) -> Result<ResolvedSource, DecodeError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if let Some(cancel) = config.cancel.clone() {
        kithara_platform::tokio::select! {
            biased;
            () = cancel.cancelled() => Err(network_error(NetError::Cancelled)),
            result = resolve_uncancelled(config) => result,
        }
    } else {
        resolve_uncancelled(config).await
    }
}

async fn resolve_uncancelled<S, B: Default + Send + Sync>(
    config: &mut ResourceConfig<S, B>,
) -> Result<ResolvedSource, DecodeError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let url = match SourceType::detect(&config.src)? {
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
    // Claim the canonical file writer before the first network await. A
    // concurrent File::create joins this session instead of opening a second GET.
    let (file_config, _) = config.build_file_stream_config(None);
    let reservation =
        kithara_file::File::<S>::reserve_remote(&file_config).map_err(DecodeError::backend)?;
    if !reservation
        .as_ref()
        .is_some_and(kithara_file::FileReservation::is_writer)
    {
        config.file_reservation = reservation;
        return Ok(ResolvedSource::File {
            src: ResourceSrc::Url(url),
            response: None,
        });
    }
    let downloader = config.downloader.as_ref().ok_or(DecodeError::InvalidData {
        detail: "a remote ResourceConfig requires a Downloader",
    })?;
    let scope = CancelScope::new(config.cancel.clone());
    let cancel = scope.token();
    let peer = downloader.register(
        Arc::new(FetchPeer {
            cancel: cancel.clone(),
        }),
        config.bus.clone(),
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
    let mut response = response.map_err(network_error)?;
    let effective_url = response.url.clone().unwrap_or_else(|| url.clone());
    if url.origin() != effective_url.origin() {
        config.headers = config.headers.as_ref().map(without_credentials);
    }
    let url = effective_url;
    let class = classify_headers(response.headers.get("content-type"));
    let prefix = if class == HeaderClass::InspectBody {
        read_prefix(&mut response).await?
    } else {
        Bytes::new()
    };
    if class == HeaderClass::Hls
        || (class == HeaderClass::InspectBody && playlist_start(&prefix).starts_with(b"#EXTM3U"))
    {
        let playlist = collect_playlist(response, prefix).await?;
        Ok(ResolvedSource::Hls {
            url,
            playlist: Some(playlist),
        })
    } else {
        response.prepend(prefix);
        config.file_reservation = reservation;
        Ok(ResolvedSource::File {
            src: ResourceSrc::Url(url),
            response: Some(response.into()),
        })
    }
}

#[cfg(test)]
#[path = "source_contract_tests.rs"]
mod contract_tests;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn credential_filter_is_case_insensitive_and_preserves_other_headers() {
        let mut headers = kithara_net::Headers::default();
        for name in ["aUtHoRiZaTiOn", "Proxy-AUTHORIZATION", "CoOkIe"] {
            headers.insert(name, "source-only");
        }
        headers.insert("x-request-id", "retained");
        let filtered = without_credentials(&headers);
        assert_eq!(filtered.iter().count(), 1);
        assert_eq!(filtered.get("x-request-id"), Some("retained"));
    }

    #[kithara::test]
    #[case(Some("Application/X-MpegURL; charset=utf-8"), HeaderClass::Hls)]
    #[case(Some(" audio/x-mpegurl "), HeaderClass::Hls)]
    #[case(Some("audio/mpeg"), HeaderClass::File)]
    #[case(Some("video/mp4"), HeaderClass::File)]
    #[case(Some("application/ogg"), HeaderClass::File)]
    #[case(Some("application/flac"), HeaderClass::File)]
    #[case(Some("text/plain; charset=utf-8"), HeaderClass::InspectBody)]
    #[case(Some("binary/octet-stream"), HeaderClass::InspectBody)]
    #[case(None, HeaderClass::InspectBody)]
    fn media_type_classification(#[case] mime: Option<&str>, #[case] expected: HeaderClass) {
        assert_eq!(classify_headers(mime), expected);
    }

    #[kithara::test]
    #[case(b"#EXTM3U".as_slice(), true)]
    #[case(b"\xef\xbb\xbf \r\n#EXTM3U".as_slice(), true)]
    #[case(b" \t\n#EXTM3U".as_slice(), true)]
    #[case(b"#EXT".as_slice(), false)]
    #[case(b"ID3".as_slice(), false)]
    fn playlist_marker_classification(#[case] bytes: &[u8], #[case] expected: bool) {
        assert_eq!(playlist_start(bytes).starts_with(b"#EXTM3U"), expected);
    }

    /// A drive letter parses as a URL scheme, so a Windows path read as a URL
    /// first became a host-less remote source that no layout can key.
    #[kithara::test]
    #[cfg(windows)]
    fn a_drive_letter_path_is_a_local_file() {
        assert_eq!(
            ResourceSrc::parse(r"C:\Music\song.mp3").expect("absolute Windows path"),
            ResourceSrc::Path(PathBuf::from(r"C:\Music\song.mp3"))
        );
    }

    fn source_tag(source: &SourceType) -> &'static str {
        match source {
            SourceType::LocalFile(_) => "local",
            SourceType::RemoteFile(_) => "remote",
            SourceType::HlsStream(_) => "hls",
        }
    }

    #[kithara::test]
    #[case(ResourceSrc::Path(PathBuf::from("/tmp/song.mp3")), "local")]
    #[case(
        ResourceSrc::Url(Url::parse("https://example.com/song.mp3").expect("BUG: valid URL")),
        "remote"
    )]
    fn detect_file_sources(#[case] src: ResourceSrc, #[case] expected: &str) {
        let detected = SourceType::detect(&src).expect("BUG: source must be detected");
        assert_eq!(source_tag(&detected), expected);
    }

    #[kithara::test]
    #[case("https://example.com/playlist.m3u8")]
    #[case("https://example.com/live/index.m3u8")]
    #[case("https://example.com/live/INDEX.M3U8?token=test")]
    fn detect_hls_url(#[case] url: &str) {
        let src = ResourceSrc::Url(Url::parse(url).expect("BUG: valid URL"));
        let detected = SourceType::detect(&src).expect("BUG: source must be detected");
        assert_eq!(source_tag(&detected), "hls");
    }

    #[kithara::test]
    fn detect_invalid_relative_path() {
        let src = ResourceSrc::Path(PathBuf::from("relative/path.mp3"));
        let result = SourceType::detect(&src);
        assert_eq!(
            source_tag(&result.expect("BUG: relative path must map to local")),
            "local"
        );
    }
}
