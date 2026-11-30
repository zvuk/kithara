use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

use hls_m3u8::{
    MasterPlaylist, MediaPlaylist, MediaSegment,
    tags::VariantStream,
    types::{DecryptionKey, EncryptionMethod},
};
use kithara_drm::{DecryptContext, aes128_cbc_process_chunk};
use kithara_platform::time::{Duration, Instant};
use rayon::prelude::*;
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{CONTENT_RANGE, HeaderMap, RANGE},
};
use thiserror::Error;
use url::Url;

use crate::{
    context::BuildContext,
    hls_manifest::{Manifest, Resource},
    store,
};

type Cipher = (Url, [u8; 16]);
type Part = (Url, Option<Cipher>);

type KeyProcessor = Box<dyn Fn(Vec<u8>) -> Result<Vec<u8>, String> + Send + Sync>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HydrateMode {
    Drm,
    Plain,
}

pub(crate) struct KeyPolicy {
    pub(crate) headers: HeaderMap,
    pub(crate) processor: KeyProcessor,
}

pub(crate) struct Options {
    pub(crate) refresh: &'static [&'static str],
    pub(crate) stall: Duration,
    pub(crate) timeout: Duration,
    pub(crate) headers: HeaderMap,
    pub(crate) key: Option<KeyPolicy>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Key,
    Media,
    Playlist,
}

impl Kind {
    fn content_type(self, url: &Url) -> &'static str {
        match (self, self.extension(url)) {
            (Self::Playlist, _) => "application/vnd.apple.mpegurl",
            (Self::Media, "aac") => "audio/aac",
            (Self::Media, "m4s" | "mp4" | "m4a") => "audio/mp4",
            (Self::Media, "ts") => "video/mp2t",
            (Self::Key | Self::Media, _) => "application/octet-stream",
        }
    }

    fn extension(self, url: &Url) -> &str {
        match self {
            Self::Key => "key",
            Self::Playlist => "m3u8",
            Self::Media => url
                .path_segments()
                .and_then(Iterator::last)
                .and_then(|name| name.rsplit_once('.').map(|(_, ext)| ext))
                .filter(|ext| !ext.is_empty())
                .unwrap_or("bin"),
        }
    }
}

#[derive(Clone, Debug, derive_more::Display)]
#[display("{_0}")]
pub(crate) struct RedactedUrl(String);

impl RedactedUrl {
    pub(crate) fn new(url: &Url) -> Self {
        Self(format!(
            "{}{}",
            url.origin().ascii_serialization(),
            url.path()
        ))
    }
}

#[derive(Debug, Error)]
pub(crate) enum HydrateError {
    #[error("request for {url} failed: {source}")]
    Request {
        url: RedactedUrl,
        #[source]
        source: reqwest::Error,
    },
    #[error("request for {url} returned HTTP {status}; refresh repository variable(s) {refresh}")]
    AuthStatus {
        url: RedactedUrl,
        status: StatusCode,
        refresh: String,
    },
    #[error("request for {url} returned HTTP {status}")]
    Status {
        url: RedactedUrl,
        status: StatusCode,
    },
    #[error("fixture hydration budget expired before {url}")]
    Timeout { url: RedactedUrl },
    #[error("invalid master playlist {url}")]
    Master {
        url: RedactedUrl,
        #[source]
        source: hls_m3u8::Error,
    },
    #[error("invalid media playlist {url}")]
    MediaPlaylist {
        url: RedactedUrl,
        #[source]
        source: hls_m3u8::Error,
    },
    #[error("playlist {url} is not UTF-8: {source}")]
    Utf8 {
        url: RedactedUrl,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("HLS fixture is not VOD: {url}")]
    NotVod { url: RedactedUrl },
    #[error("unsupported SAMPLE-AES encryption in {url}")]
    SampleAes { url: RedactedUrl },
    #[error("cannot resolve URI from {base}: {source}")]
    Resolve {
        base: RedactedUrl,
        #[source]
        source: url::ParseError,
    },
    #[error("one HLS URI was used as both {first:?} and {second:?}: {url}")]
    ConflictingKind {
        url: RedactedUrl,
        first: Kind,
        second: Kind,
    },
    #[error("{url}: answered {status} instead of resuming at byte {offset}")]
    Resume {
        url: RedactedUrl,
        offset: u64,
        status: StatusCode,
    },
    #[error("one HLS resource was referenced with conflicting ciphers: {url}")]
    ConflictingCipher { url: RedactedUrl },
    #[error("key processing failed for {url}: {reason}")]
    Key { url: RedactedUrl, reason: String },
    #[error("AES-128 key from {url} has {actual} bytes, expected 16")]
    KeyLength { url: RedactedUrl, actual: usize },
    #[error("master playlist {url} names no variant stream")]
    NoVariant { url: RedactedUrl },
    #[error("cannot decrypt {url}: {reason}")]
    Decrypt { url: RedactedUrl, reason: String },
    #[error("cannot build bounded HLS downloader: {0}")]
    Pool(#[from] rayon::ThreadPoolBuildError),
    #[error("cannot store HLS resource: {0}")]
    Store(#[from] std::io::Error),
    #[error("cannot encode HLS bundle manifest: {0}")]
    Manifest(#[from] toml::ser::Error),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline {
    end: Instant,
}

impl Deadline {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            end: Instant::now() + timeout,
        }
    }

    pub(crate) fn remaining(self, url: &Url) -> Result<Duration, HydrateError> {
        let remaining = self.end.saturating_duration_since(Instant::now());
        (!remaining.is_zero())
            .then_some(remaining)
            .ok_or_else(|| HydrateError::Timeout {
                url: RedactedUrl::new(url),
            })
    }
}

fn refresh_names(names: &[&str]) -> String {
    names.join(", ")
}

#[derive(Clone, Copy)]
struct FetchTarget<'a> {
    client: &'a Client,
    deadline: Deadline,
    headers: &'a HeaderMap,
    refresh: &'a [&'static str],
    stall: Duration,
}

impl<'a> FetchTarget<'a> {
    fn new(client: &'a Client, deadline: Deadline, options: &'a Options) -> Self {
        Self {
            client,
            deadline,
            headers: &options.headers,
            refresh: options.refresh,
            stall: options.stall,
        }
    }

    fn with_headers(self, headers: &'a HeaderMap) -> Self {
        Self { headers, ..self }
    }
}

fn build_client(url: &Url, stall: Duration) -> Result<Client, HydrateError> {
    Client::builder()
        .timeout(stall)
        .build()
        .map_err(|source| HydrateError::Request {
            url: RedactedUrl::new(url),
            source: source.without_url(),
        })
}

fn send_once(
    target: FetchTarget<'_>,
    url: &Url,
    offset: u64,
) -> Result<Option<Response>, HydrateError> {
    let remaining = target.deadline.remaining(url)?;
    let mut request = target
        .client
        .get(url.clone())
        .headers(target.headers.clone())
        .timeout(target.stall.min(remaining));
    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
    }
    let response = match request.send() {
        Ok(response) => response,
        Err(source) if source.is_timeout() => return Ok(None),
        Err(source) => {
            return Err(HydrateError::Request {
                url: RedactedUrl::new(url),
                source: source.without_url(),
            });
        }
    };
    let status = response.status();
    if !status.is_success() {
        return if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::IM_A_TEAPOT
        ) && !target.refresh.is_empty()
        {
            Err(HydrateError::AuthStatus {
                status,
                url: RedactedUrl::new(url),
                refresh: refresh_names(target.refresh),
            })
        } else {
            Err(HydrateError::Status {
                status,
                url: RedactedUrl::new(url),
            })
        };
    }
    if offset > 0 {
        let resumes_here = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|range| range.to_str().ok())
            .is_some_and(|range| range.starts_with(&format!("bytes {offset}-")));
        if status != StatusCode::PARTIAL_CONTENT || !resumes_here {
            return Err(HydrateError::Resume {
                url: RedactedUrl::new(url),
                offset,
                status,
            });
        }
    }
    Ok(Some(response))
}

fn fetch(target: FetchTarget<'_>, url: &Url, resumable: bool) -> Result<Vec<u8>, HydrateError> {
    let mut bytes = Vec::new();
    loop {
        let offset = if resumable { bytes.len() as u64 } else { 0 };
        let Some(mut response) = send_once(target, url, offset)? else {
            continue;
        };
        if resumable {
            if response.read_to_end(&mut bytes).is_ok() {
                return Ok(bytes);
            }
            continue;
        }
        return response
            .bytes()
            .map(Vec::from)
            .map_err(|source| HydrateError::Request {
                url: RedactedUrl::new(url),
                source: source.without_url(),
            });
    }
}

fn resolve(base: &Url, reference: &str) -> Result<Url, HydrateError> {
    base.join(reference)
        .map_err(|source| HydrateError::Resolve {
            source,
            base: RedactedUrl::new(base),
        })
}

fn insert_kind(
    resources: &mut BTreeMap<Url, Kind>,
    url: &Url,
    kind: Kind,
) -> Result<(), HydrateError> {
    if let Some(first) = resources.insert(url.clone(), kind)
        && first != kind
    {
        return Err(HydrateError::ConflictingKind {
            first,
            url: RedactedUrl::new(url),
            second: kind,
        });
    }
    Ok(())
}

fn record_cipher(
    ciphers: &mut BTreeMap<Url, Cipher>,
    url: &Url,
    cipher: &Cipher,
) -> Result<(), HydrateError> {
    if let Some(previous) = ciphers.get(url) {
        if previous != cipher {
            return Err(HydrateError::ConflictingCipher {
                url: RedactedUrl::new(url),
            });
        }
        return Ok(());
    }
    ciphers.insert(url.clone(), cipher.clone());
    Ok(())
}

fn route(url: &Url, kind: Kind) -> String {
    format!(
        "/hls/{}.{}",
        store::asset_id("route", url.as_str()),
        kind.extension(url)
    )
}

fn playlist_urls(master: &MasterPlaylist<'_>, base: &Url) -> Result<Vec<Url>, HydrateError> {
    let mut urls = BTreeSet::new();
    for stream in &master.variant_streams {
        let uri = match stream {
            VariantStream::ExtXIFrame { uri, .. } | VariantStream::ExtXStreamInf { uri, .. } => uri,
        };
        urls.insert(resolve(base, uri)?);
    }
    for media in &master.media {
        if let Some(uri) = media.uri() {
            urls.insert(resolve(base, uri)?);
        }
    }
    Ok(urls.into_iter().collect())
}

fn resolve_key(
    key: &DecryptionKey<'_>,
    base: &Url,
    sequence: usize,
) -> Result<Cipher, HydrateError> {
    let iv = match key.iv.to_slice() {
        Some(iv) => iv,
        None => u128::try_from(sequence)
            .map_err(|_| HydrateError::Decrypt {
                url: RedactedUrl::new(base),
                reason: "segment sequence number exceeds 128 bits".to_owned(),
            })?
            .to_be_bytes(),
    };
    Ok((resolve(base, key.uri())?, iv))
}

#[derive(Default)]
struct MediaScan {
    ciphers: BTreeMap<Url, Cipher>,
    resources: BTreeMap<Url, Kind>,
}

fn active_aes128_key<'a, 's>(
    segment: &'a MediaSegment<'s>,
    base: &Url,
    resources: &mut BTreeMap<Url, Kind>,
) -> Result<Option<&'a DecryptionKey<'s>>, HydrateError> {
    let mut active = None;
    for key in segment.keys.iter().filter_map(|key| key.as_ref()) {
        if key.method == EncryptionMethod::SampleAes {
            return Err(HydrateError::SampleAes {
                url: RedactedUrl::new(base),
            });
        }
        if key.method == EncryptionMethod::Aes128 {
            insert_kind(resources, &resolve(base, key.uri())?, Kind::Key)?;
            active = Some(key);
        }
    }
    Ok(active)
}

struct PlaylistCursor<'a> {
    base: &'a Url,
    scan: &'a mut MediaScan,
    seen_map: Option<Url>,
}

impl PlaylistCursor<'_> {
    fn visit_map(
        &mut self,
        map_uri: &str,
        active_key: Option<&DecryptionKey<'_>>,
    ) -> Result<(), HydrateError> {
        let map_url = resolve(self.base, map_uri)?;
        insert_kind(&mut self.scan.resources, &map_url, Kind::Media)?;
        if self.seen_map.as_ref() != Some(&map_url) {
            if let Some(key) = active_key {
                record_cipher(
                    &mut self.scan.ciphers,
                    &map_url,
                    &resolve_key(key, self.base, 0)?,
                )?;
            }
            self.seen_map = Some(map_url);
        }
        Ok(())
    }

    fn visit_segment(&mut self, segment: &MediaSegment<'_>) -> Result<(), HydrateError> {
        let media_url = resolve(self.base, segment.uri())?;
        insert_kind(&mut self.scan.resources, &media_url, Kind::Media)?;
        let active_key = active_aes128_key(segment, self.base, &mut self.scan.resources)?;
        if let Some(map) = &segment.map {
            self.visit_map(map.uri(), active_key)?;
        }
        if let Some(key) = active_key {
            record_cipher(
                &mut self.scan.ciphers,
                &media_url,
                &resolve_key(key, self.base, segment.number())?,
            )?;
        }
        Ok(())
    }
}

fn collect_media_resources(
    playlist: &MediaPlaylist<'_>,
    base: &Url,
    scan: &mut MediaScan,
) -> Result<(), HydrateError> {
    if !playlist.has_end_list {
        return Err(HydrateError::NotVod {
            url: RedactedUrl::new(base),
        });
    }
    let mut cursor = PlaylistCursor {
        base,
        scan,
        seen_map: None,
    };
    for segment in playlist.segments.values() {
        cursor.visit_segment(segment)?;
    }
    Ok(())
}

fn rewrite_media(
    playlist: &mut MediaPlaylist<'static>,
    base: &Url,
    mode: HydrateMode,
) -> Result<(), HydrateError> {
    for segment in playlist.segments.values_mut() {
        let media_url = resolve(base, segment.uri())?;
        segment.set_uri(route(&media_url, Kind::Media));
        if let Some(map) = &mut segment.map {
            let map_url = resolve(base, map.uri())?;
            map.set_uri(route(&map_url, Kind::Media));
        }
        match mode {
            HydrateMode::Drm => {
                for key in segment.keys.iter_mut().filter_map(|key| key.0.as_mut()) {
                    if key.method == EncryptionMethod::Aes128 {
                        let key_url = resolve(base, key.uri())?;
                        key.set_uri(route(&key_url, Kind::Key));
                    }
                }
            }
            HydrateMode::Plain => segment.keys.clear(),
        }
    }
    Ok(())
}

fn rewrite_master(
    master: &mut MasterPlaylist<'static>,
    base: &Url,
    mode: HydrateMode,
) -> Result<(), HydrateError> {
    for stream in &mut master.variant_streams {
        let uri = match stream {
            VariantStream::ExtXIFrame { uri, .. } | VariantStream::ExtXStreamInf { uri, .. } => uri,
        };
        let source = resolve(base, uri)?;
        *uri = Cow::Owned(route(&source, Kind::Playlist));
    }
    for media in &mut master.media {
        if let Some(uri) = media.uri() {
            let source = resolve(base, uri)?;
            media.set_uri(Some(route(&source, Kind::Playlist)));
        }
    }
    match mode {
        HydrateMode::Drm => {
            for session_key in &mut master.session_keys {
                if session_key.0.method == EncryptionMethod::SampleAes {
                    return Err(HydrateError::SampleAes {
                        url: RedactedUrl::new(base),
                    });
                }
                if session_key.0.method == EncryptionMethod::Aes128 {
                    let source = resolve(base, session_key.0.uri())?;
                    session_key.0.set_uri(route(&source, Kind::Key));
                }
            }
        }
        HydrateMode::Plain => master.session_keys.clear(),
    }
    Ok(())
}

fn decrypt_bytes(
    url: &Url,
    bytes: &[u8],
    keys: &BTreeMap<Url, [u8; 16]>,
    (key_url, iv): &Cipher,
) -> Result<Vec<u8>, HydrateError> {
    let key = keys
        .get(key_url)
        .copied()
        .ok_or_else(|| HydrateError::Decrypt {
            url: RedactedUrl::new(url),
            reason: "no 16-byte key".to_owned(),
        })?;
    let mut context = DecryptContext::new(key, *iv);
    let mut plain = vec![0; bytes.len()];
    let written =
        aes128_cbc_process_chunk(bytes, &mut plain, &mut context, true).map_err(|reason| {
            HydrateError::Decrypt {
                url: RedactedUrl::new(url),
                reason,
            }
        })?;
    plain.truncate(written);
    Ok(plain)
}

struct LoadedPlaylists {
    ciphers: BTreeMap<Url, Cipher>,
    master: MasterPlaylist<'static>,
    playlists: Vec<(Url, MediaPlaylist<'static>)>,
    resources: BTreeMap<Url, Kind>,
}

fn parse_playlist<T>(
    bytes: &[u8],
    url: &Url,
    parse: fn(&str) -> Result<T, hls_m3u8::Error>,
    wrap: fn(RedactedUrl, hls_m3u8::Error) -> HydrateError,
) -> Result<T, HydrateError> {
    let text = std::str::from_utf8(bytes).map_err(|source| HydrateError::Utf8 {
        source,
        url: RedactedUrl::new(url),
    })?;
    parse(text).map_err(|source| wrap(RedactedUrl::new(url), source))
}

fn load_playlists(
    target: FetchTarget<'_>,
    pool: &rayon::ThreadPool,
    master_url: &Url,
) -> Result<LoadedPlaylists, HydrateError> {
    let master_bytes = fetch(target, master_url, false)?;
    let master = parse_playlist(
        &master_bytes,
        master_url,
        |text| MasterPlaylist::try_from(text).map(MasterPlaylist::into_owned),
        |url, source| HydrateError::Master { url, source },
    )?;
    let urls = playlist_urls(&master, master_url)?;
    let playlist_bytes = pool.install(|| {
        urls.par_iter()
            .map(|url| fetch(target, url, false).map(|bytes| (url.clone(), bytes)))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut playlists = Vec::with_capacity(playlist_bytes.len());
    let mut scan = MediaScan::default();
    for (url, bytes) in playlist_bytes {
        let playlist = parse_playlist(
            &bytes,
            &url,
            |text| text.parse::<MediaPlaylist>().map(MediaPlaylist::into_owned),
            |url, source| HydrateError::MediaPlaylist { url, source },
        )?;
        collect_media_resources(&playlist, &url, &mut scan)?;
        insert_kind(&mut scan.resources, &url, Kind::Playlist)?;
        playlists.push((url, playlist));
    }
    for session_key in &master.session_keys {
        if session_key.0.method == EncryptionMethod::SampleAes {
            return Err(HydrateError::SampleAes {
                url: RedactedUrl::new(master_url),
            });
        }
        if session_key.0.method == EncryptionMethod::Aes128 {
            insert_kind(
                &mut scan.resources,
                &resolve(master_url, session_key.0.uri())?,
                Kind::Key,
            )?;
        }
    }
    Ok(LoadedPlaylists {
        ciphers: scan.ciphers,
        master,
        playlists,
        resources: scan.resources,
    })
}

fn download_keys(
    target: FetchTarget<'_>,
    resources: &BTreeMap<Url, Kind>,
    policy: Option<&KeyPolicy>,
) -> Result<BTreeMap<Url, [u8; 16]>, HydrateError> {
    resources
        .iter()
        .filter(|(_, kind)| **kind == Kind::Key)
        .map(|(url, _)| {
            let bytes = match policy {
                None => fetch(target, url, false)?,
                Some(policy) => {
                    let raw = fetch(target.with_headers(&policy.headers), url, false)?;
                    (policy.processor)(raw).map_err(|reason| HydrateError::Key {
                        reason,
                        url: RedactedUrl::new(url),
                    })?
                }
            };
            let key =
                <[u8; 16]>::try_from(bytes.as_slice()).map_err(|_| HydrateError::KeyLength {
                    url: RedactedUrl::new(url),
                    actual: bytes.len(),
                })?;
            Ok((url.clone(), key))
        })
        .collect()
}

fn store_hydrated(
    context: &BuildContext<'_>,
    mut loaded: LoadedPlaylists,
    keys: &BTreeMap<Url, [u8; 16]>,
    media: Vec<(Url, Vec<u8>)>,
    master_url: &Url,
    mode: HydrateMode,
) -> Result<Vec<u8>, HydrateError> {
    let mut manifest_resources = Vec::with_capacity(loaded.resources.len() + 1);
    if mode == HydrateMode::Drm {
        for (url, key) in keys {
            manifest_resources.push(Resource {
                content_type: Kind::Key.content_type(url).to_owned(),
                file: context.store(url.as_str(), Kind::Key.extension(url), key)?,
                route: route(url, Kind::Key),
            });
        }
    }
    for (url, bytes) in media {
        let stored = match (mode, loaded.ciphers.get(&url)) {
            (HydrateMode::Plain, Some(cipher)) => {
                Cow::Owned(decrypt_bytes(&url, &bytes, keys, cipher)?)
            }
            _ => Cow::Borrowed(bytes.as_slice()),
        };
        let ext = Kind::Media.extension(&url);
        manifest_resources.push(Resource {
            content_type: Kind::Media.content_type(&url).to_owned(),
            file: context.store(url.as_str(), ext, &stored)?,
            route: route(&url, Kind::Media),
        });
    }
    for (url, mut playlist) in loaded.playlists {
        rewrite_media(&mut playlist, &url, mode)?;
        let body = playlist.to_string();
        manifest_resources.push(Resource {
            content_type: Kind::Playlist.content_type(&url).to_owned(),
            file: context.store(url.as_str(), "m3u8", body.as_bytes())?,
            route: route(&url, Kind::Playlist),
        });
    }
    rewrite_master(&mut loaded.master, master_url, mode)?;
    let master_body = loaded.master.to_string();
    let master_route = "/hls/master.m3u8".to_owned();
    manifest_resources.push(Resource {
        content_type: Kind::Playlist.content_type(master_url).to_owned(),
        file: context.store(master_url.as_str(), "m3u8", master_body.as_bytes())?,
        route: master_route.clone(),
    });
    manifest_resources.sort_by(|left, right| left.route.cmp(&right.route));
    Ok(toml::to_string(&Manifest {
        master: master_route,
        resources: manifest_resources,
    })?
    .into_bytes())
}

pub(crate) fn hydrate(
    context: &BuildContext<'_>,
    master_url: &Url,
    options: &Options,
    mode: HydrateMode,
) -> Result<Vec<u8>, HydrateError> {
    const DOWNLOADS: usize = 4;

    let deadline = Deadline::new(options.timeout);
    let client = build_client(master_url, options.stall)?;
    let target = FetchTarget::new(&client, deadline, options);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(DOWNLOADS)
        .build()?;
    let loaded = load_playlists(target, &pool, master_url)?;
    let keys = download_keys(target, &loaded.resources, options.key.as_ref())?;
    let media_urls: Vec<_> = loaded
        .resources
        .iter()
        .filter(|(_, kind)| **kind == Kind::Media)
        .map(|(url, _)| url.clone())
        .collect();
    let media = pool.install(|| {
        media_urls
            .par_iter()
            .map(|url| fetch(target, url, true).map(|bytes| (url.clone(), bytes)))
            .collect::<Result<Vec<_>, _>>()
    })?;
    store_hydrated(context, loaded, &keys, media, master_url, mode)
}

fn parts(playlist: &MediaPlaylist<'_>, base: &Url) -> Result<Vec<Part>, HydrateError> {
    let mut parts = Vec::with_capacity(playlist.segments.num_elements() + 1);
    for (index, segment) in playlist.segments.values().enumerate() {
        let key = segment
            .keys
            .iter()
            .filter_map(|key| key.as_ref())
            .rfind(|key| key.method == EncryptionMethod::Aes128);
        let cipher = |number: usize| -> Result<Option<Cipher>, HydrateError> {
            key.map(|key| resolve_key(key, base, number)).transpose()
        };
        if index == 0
            && let Some(map) = &segment.map
        {
            parts.push((resolve(base, map.uri())?, cipher(0)?));
        }
        parts.push((resolve(base, segment.uri())?, cipher(segment.number())?));
    }

    Ok(parts)
}

/// The widest variant of a VOD as one file: its initialization section and
/// every segment in playlist order, each decrypted with the key and IV that
/// apply to it.
pub(crate) fn flatten(master_url: &Url, options: &Options) -> Result<Vec<u8>, HydrateError> {
    const DOWNLOADS: usize = 4;

    let deadline = Deadline::new(options.timeout);
    let client = build_client(master_url, options.stall)?;
    let target = FetchTarget::new(&client, deadline, options);
    let master_bytes = fetch(target, master_url, false)?;
    let master = parse_playlist(
        &master_bytes,
        master_url,
        |text| MasterPlaylist::try_from(text).map(MasterPlaylist::into_owned),
        |url, source| HydrateError::Master { url, source },
    )?;
    let widest = master
        .variant_streams
        .iter()
        .filter_map(|stream| match stream {
            VariantStream::ExtXStreamInf { uri, .. } => Some((stream.bandwidth(), uri)),
            VariantStream::ExtXIFrame { .. } => None,
        })
        .max_by_key(|(bandwidth, _)| *bandwidth)
        .ok_or_else(|| HydrateError::NoVariant {
            url: RedactedUrl::new(master_url),
        })?;
    let playlist_url = resolve(master_url, widest.1)?;
    let bytes = fetch(target, &playlist_url, false)?;
    let playlist = parse_playlist(
        &bytes,
        &playlist_url,
        |text| text.parse::<MediaPlaylist>().map(MediaPlaylist::into_owned),
        |url, source| HydrateError::MediaPlaylist { url, source },
    )?;
    let mut scan = MediaScan::default();
    collect_media_resources(&playlist, &playlist_url, &mut scan)?;

    let parts = parts(&playlist, &playlist_url)?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(DOWNLOADS)
        .build()?;
    let keys = download_keys(target, &scan.resources, options.key.as_ref())?;
    let decrypted = pool.install(|| {
        parts
            .par_iter()
            .map(|(url, cipher)| {
                let bytes = fetch(target, url, true)?;
                let Some(cipher) = cipher else {
                    return Ok(bytes);
                };
                decrypt_bytes(url, &bytes, &keys, cipher)
            })
            .collect::<Result<Vec<_>, HydrateError>>()
    })?;
    Ok(decrypted.concat())
}

#[cfg(all(test, feature = "library"))]
mod tests {
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::{Shutdown, SocketAddr, TcpListener, TcpStream},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use aes::Aes128;
    use cbc::{
        Encryptor,
        cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7},
    };
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;
    use reqwest::header::HeaderMap;
    use tempfile::TempDir;
    use tiny_http::{Response, Server, StatusCode as TinyStatus};
    use url::Url;

    use super::{HydrateError, HydrateMode, Options, flatten, hydrate};
    use crate::{
        context::BuildContext,
        hls_manifest::Manifest,
        remote_file::{RemoteFileError, fetch_verified},
    };

    #[kithara::test(native, flash(false))]
    fn flatten_decrypts_the_widest_variant_in_playlist_order() {
        // AES-128-CBC/PKCS7, key "0123456789abcdef": explicit IV 1 for
        // init and the first segment, then implicit sequence number 8.
        const INIT: &[u8] = &[
            0x48, 0xab, 0x79, 0x2e, 0x23, 0x31, 0xa7, 0x05, 0x0d, 0xbc, 0x55, 0xca, 0x73, 0x67,
            0x05, 0x0b,
        ];
        const ONE: &[u8] = &[
            0x36, 0x20, 0xcd, 0x73, 0xdc, 0x2c, 0xac, 0xe0, 0xe8, 0x81, 0xb1, 0xf2, 0xe2, 0xd5,
            0x7c, 0x63,
        ];
        const TWO: &[u8] = &[
            0xec, 0x84, 0xc1, 0x8b, 0xdb, 0x4d, 0xd0, 0x41, 0xef, 0x43, 0x55, 0xaa, 0xe7, 0x79,
            0xf1, 0xc4,
        ];
        let server = TestServer::new(HashMap::from([
            ("/master.m3u8", (200, b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nhigh.m3u8\n".as_slice())),
            ("/high.m3u8", (200, b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n".as_slice())),
            ("/key.bin", (200, b"0123456789abcdef".as_slice())),
            ("/init.mp4", (200, INIT)),
            ("/one.m4s", (200, ONE)),
            ("/two.m4s", (200, TWO)),
        ]), 6);
        let bytes = flatten(
            &server.url.join("master.m3u8").expect("master URL"),
            &options(),
        )
        .expect("flatten VOD");
        let counts = server.finish();
        assert_eq!(bytes, b"initonetwo");
        assert!(!counts.contains_key("/low.m3u8"));
        assert_eq!(counts.get("/key.bin"), Some(&1));
    }

    #[kithara::test(native, flash(false))]
    fn remote_file_rejects_truncation_corruption_and_missing_content() {
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let server = TestServer::new(
            HashMap::from([
                ("/valid", (200, b"abc".as_slice())),
                ("/short", (200, b"ab".as_slice())),
                ("/corrupt", (200, b"bad".as_slice())),
                ("/missing", (404, b"missing".as_slice())),
            ]),
            4,
        );
        let fetch = |path| {
            let url = server.url.join(path).expect("fixture URL");
            fetch_verified(
                &url,
                digest,
                3,
                Duration::from_secs(2),
                Duration::from_secs(2),
            )
        };
        assert_eq!(fetch("valid").expect("verified bytes"), b"abc");
        assert!(matches!(
            fetch("short"),
            Err(RemoteFileError::Length {
                expected: 3,
                received: 2,
                ..
            })
        ));
        assert!(matches!(
            fetch("corrupt"),
            Err(RemoteFileError::Digest { .. })
        ));
        assert!(matches!(fetch("missing"), Err(RemoteFileError::Fetch(_))));
        assert_eq!(server.finish().values().sum::<usize>(), 4);
    }

    /// A CDN edge can hold a response open and send nothing more: the download
    /// asks again for the bytes it lacks instead of waiting out its budget.
    #[kithara::test(native, flash(false))]
    fn remote_file_resumes_a_stalled_transfer_from_the_byte_it_reached() {
        let digest = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";
        let server = StallingServer::new(
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".as_slice(),
            b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\n\
              Content-Range: bytes 3-5/6\r\n\r\ndef"
                .as_slice(),
            ReplyMode::OnRange("range: bytes=3-"),
        );

        let bytes = fetch_verified(
            &server.url,
            digest,
            6,
            Duration::from_secs(10),
            Duration::from_millis(200),
        )
        .expect("resumed bytes");

        assert_eq!(bytes, b"abcdef");
        assert!(server.url.as_str().is_ascii() && server.url.as_str().len() <= 64);
        let asked_again = server.finish();
        assert!(!asked_again.is_empty(), "expected resumed range request");
        assert!(
            asked_again
                .iter()
                .all(|head| head.contains("range: bytes=3-")),
            "{asked_again:?}"
        );
    }

    /// An edge can also stay silent before it answers at all: the download
    /// asks again instead of failing on the first silent request.
    #[kithara::test(native, flash(false))]
    fn remote_file_asks_again_when_a_request_goes_unanswered() {
        let digest = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";
        let server = StallingServer::new(
            b"".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef".as_slice(),
            ReplyMode::AfterFirst,
        );

        let bytes = fetch_verified(
            &server.url,
            digest,
            6,
            Duration::from_secs(10),
            Duration::from_millis(200),
        )
        .expect("answered bytes");

        assert_eq!(bytes, b"abcdef");
        let asked_again = server.finish();
        assert!(
            asked_again
                .first()
                .is_some_and(|head| !head.contains("range:")),
            "{asked_again:?}"
        );
    }

    #[derive(Clone, Copy)]
    enum ReplyMode {
        AfterFirst,
        OnRange(&'static str),
    }

    /// A loopback edge that answers requests according to `ReplyMode`, and
    /// remembers what the later or range-matched ones asked for.
    ///
    /// An empty `first` leaves the request unanswered; a `first` that promises
    /// more body than it carries stalls the transfer part-way. Either way the
    /// download decides for itself how often to ask again, so the stub serves
    /// whatever arrives rather than a fixed number of connections: one that
    /// expected a connection the download never opened would wait with no end,
    /// and the test behind it would hang rather than fail.
    struct StallingServer {
        handle: Option<JoinHandle<Vec<String>>>,
        stop: Arc<AtomicBool>,
        address: SocketAddr,
        url: Url,
    }

    impl StallingServer {
        fn new(first: &'static [u8], rest: &'static [u8], mode: ReplyMode) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let address = listener.local_addr().expect("server address");
            let url = Url::parse(&format!("http://{address}/track")).expect("fixture URL");
            let stop = Arc::new(AtomicBool::new(false));
            let signal = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                let mut asked_again = Vec::new();
                // Served connections stay open: closing one reads as an edge
                // that hung up, and a hang-up is not the silence under test.
                let mut open = Vec::new();
                let mut served = 0usize;
                while let Ok((mut stream, _)) = listener.accept() {
                    if signal.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(head) = request_head(&mut stream) else {
                        // A request the download opened and then gave up on.
                        continue;
                    };
                    let lower = head.to_ascii_lowercase();
                    let asks_again = match mode {
                        ReplyMode::AfterFirst => served > 0,
                        ReplyMode::OnRange(needle) => lower.contains(needle),
                    };
                    let reply = if asks_again { rest } else { first };
                    served = served.saturating_add(1);
                    // A download that has already moved on leaves nothing to
                    // write to; it asks again, and that request is the one the
                    // transcript needs.
                    if stream.write_all(reply).is_ok() && asks_again {
                        asked_again.push(lower);
                    }
                    open.push(stream);
                }
                asked_again
            });
            Self {
                handle: Some(handle),
                stop,
                address,
                url,
            }
        }

        /// Stops the edge and returns the head of every request the download
        /// sent after the first.
        fn finish(mut self) -> Vec<String> {
            self.close()
        }

        fn close(&mut self) -> Vec<String> {
            let Some(handle) = self.handle.take() else {
                return Vec::new();
            };
            self.stop.store(true, Ordering::Release);
            // Wakes the blocking accept; this connection carries no request.
            drop(TcpStream::connect(self.address));
            handle.join().expect("server thread")
        }
    }

    impl Drop for StallingServer {
        fn drop(&mut self) {
            let _ = self.close();
        }
    }

    /// Reads one request head, or `None` when the connection carries none: a
    /// download can abandon a request it has given up on, and the knock that
    /// stops the edge carries nothing at all.
    fn request_head(stream: &mut TcpStream) -> Option<String> {
        /// Bounds the wait on one head. A loopback client sends a head in one
        /// write, so this only ends a wait on a connection the download opened
        /// and then abandoned, which would otherwise never end.
        const HEAD_WAIT: Duration = Duration::from_secs(10);

        stream.set_read_timeout(Some(HEAD_WAIT)).ok()?;
        let mut head = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = match stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            };
            head.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8(head).ok()
    }

    struct TestServer {
        handle: JoinHandle<HashMap<String, usize>>,
        url: Url,
    }

    impl TestServer {
        fn new(routes: HashMap<&'static str, (u16, &'static [u8])>, requests: usize) -> Self {
            let server = Server::http("127.0.0.1:0").expect("bind test server");
            let url =
                Url::parse(&format!("http://{}/", server.server_addr())).expect("test server URL");
            let handle = thread::spawn(move || {
                let mut counts = HashMap::new();
                for _ in 0..requests {
                    let Some(request) = server
                        .recv_timeout(Duration::from_secs(2))
                        .expect("receive request")
                    else {
                        break;
                    };
                    let path = request
                        .url()
                        .split('?')
                        .next()
                        .unwrap_or_else(|| request.url());
                    *counts.entry(path.to_owned()).or_insert(0) += 1;
                    let (status, body) = routes.get(path).copied().unwrap_or((404, b"missing"));
                    request
                        .respond(Response::from_data(body).with_status_code(TinyStatus(status)))
                        .expect("respond");
                }
                counts
            });
            Self { handle, url }
        }

        fn finish(self) -> HashMap<String, usize> {
            self.handle.join().expect("server thread")
        }
    }

    fn options() -> Options {
        Options {
            headers: HeaderMap::new(),
            key: None,
            refresh: &["TEST_TOKEN"],
            stall: Duration::from_millis(200),
            timeout: Duration::from_secs(2),
        }
    }

    fn encrypt_aes128_cbc(key: [u8; 16], iv: [u8; 16], plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain.len() + 16);
        out.extend_from_slice(plain);
        out.resize(plain.len() + 16, 0);
        Encryptor::<Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded::<Pkcs7>(&mut out, plain.len())
            .expect("one padding block reserved")
            .to_vec()
    }

    #[kithara::test(native, flash(false))]
    fn downloads_rewrites_and_deduplicates_a_complete_vod() {
        const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nv2.m3u8\n";
        const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-BYTERANGE:4@0\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";
        const V2: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
        let server = TestServer::new(
            HashMap::from([
                ("/master.m3u8", (200, MASTER)),
                ("/v1.m3u8", (200, V1)),
                ("/v2.m3u8", (200, V2)),
                ("/init.mp4", (200, b"init".as_slice())),
                ("/key.bin", (200, b"0123456789abcdef".as_slice())),
                ("/one.m4s", (200, b"one-full-resource".as_slice())),
                ("/two.m4s", (200, b"two".as_slice())),
            ]),
            7,
        );
        let master_url = server.url.join("master.m3u8").expect("master URL");
        let temp = TempDir::new().expect("temporary store");
        let context = BuildContext::new(temp.path(), "bundle");

        let bytes =
            hydrate(&context, &master_url, &options(), HydrateMode::Drm).expect("hydrate VOD");
        let manifest: Manifest =
            toml::from_str(std::str::from_utf8(&bytes).expect("manifest UTF-8"))
                .expect("manifest TOML");
        let counts = server.finish();

        assert_eq!(manifest.resources.len(), 7);
        assert_eq!(counts.get("/init.mp4"), Some(&1));
        assert_eq!(counts.get("/key.bin"), Some(&1));
        let playlists: Vec<_> = manifest
            .resources
            .iter()
            .filter(|resource| resource.content_type == "application/vnd.apple.mpegurl")
            .map(|resource| {
                std::fs::read_to_string(temp.path().join(&resource.file))
                    .expect("rewritten playlist")
            })
            .collect();
        assert!(
            playlists
                .iter()
                .all(|playlist| !playlist.contains("127.0.0.1"))
        );
        assert!(
            playlists
                .iter()
                .any(|playlist| playlist.contains("#EXT-X-BYTERANGE:4@0"))
        );
        assert!(
            playlists
                .iter()
                .all(|playlist| !playlist.contains("key.bin"))
        );
    }

    #[kithara::test(native, flash(false))]
    fn hydrate_plain_decrypts_init_and_segments_in_place_and_strips_keys() {
        const KEY: [u8; 16] = *b"0123456789abcdef";
        const EXPLICIT_IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
        const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";

        let init_enc: &'static [u8] =
            Box::leak(encrypt_aes128_cbc(KEY, EXPLICIT_IV, b"init").into_boxed_slice());
        let one_enc: &'static [u8] =
            Box::leak(encrypt_aes128_cbc(KEY, EXPLICIT_IV, b"one").into_boxed_slice());
        let two_enc: &'static [u8] =
            Box::leak(encrypt_aes128_cbc(KEY, 8_u128.to_be_bytes(), b"two").into_boxed_slice());

        let server = TestServer::new(
            HashMap::from([
                ("/master.m3u8", (200, MASTER)),
                ("/v1.m3u8", (200, V1)),
                ("/key.bin", (200, KEY.as_slice())),
                ("/init.mp4", (200, init_enc)),
                ("/one.m4s", (200, one_enc)),
                ("/two.m4s", (200, two_enc)),
            ]),
            12,
        );
        let master_url = server.url.join("master.m3u8").expect("master URL");
        let drm_dir = TempDir::new().expect("drm temp");
        let plain_dir = TempDir::new().expect("plain temp");

        let drm_bytes = hydrate(
            &BuildContext::new(drm_dir.path(), "drm"),
            &master_url,
            &options(),
            HydrateMode::Drm,
        )
        .expect("hydrate drm");
        let plain_bytes = hydrate(
            &BuildContext::new(plain_dir.path(), "plain"),
            &master_url,
            &options(),
            HydrateMode::Plain,
        )
        .expect("hydrate plain");
        drop(server.finish());

        let drm: Manifest =
            toml::from_str(std::str::from_utf8(&drm_bytes).expect("drm utf8")).expect("drm toml");
        let plain: Manifest =
            toml::from_str(std::str::from_utf8(&plain_bytes).expect("plain utf8"))
                .expect("plain toml");

        assert!(
            drm.resources
                .iter()
                .any(|resource| resource.file.ends_with(".key")),
            "DRM manifest must keep key file"
        );
        assert!(
            plain
                .resources
                .iter()
                .all(|resource| !resource.route.ends_with(".key")
                    && !resource.file.ends_with(".key")),
            "plain manifest must store no key files"
        );
        assert_eq!(plain.resources.len(), 5);

        for resource in plain
            .resources
            .iter()
            .filter(|resource| resource.content_type == "application/vnd.apple.mpegurl")
        {
            let text =
                std::fs::read_to_string(plain_dir.path().join(&resource.file)).expect("playlist");
            assert!(!text.contains("#EXT-X-KEY"), "{text}");
            assert!(!text.contains("#EXT-X-SESSION-KEY"), "{text}");
            assert!(!text.contains("key.bin"), "{text}");
        }

        let plain_mp4: Vec<_> = plain
            .resources
            .iter()
            .filter(|resource| resource.content_type == "audio/mp4")
            .map(|resource| {
                std::fs::read(plain_dir.path().join(&resource.file)).expect("plain mp4")
            })
            .collect();
        let drm_mp4: Vec<_> = drm
            .resources
            .iter()
            .filter(|resource| resource.content_type == "audio/mp4")
            .map(|resource| std::fs::read(drm_dir.path().join(&resource.file)).expect("drm mp4"))
            .collect();
        assert_eq!(plain_mp4.len(), 3);
        assert_eq!(drm_mp4.len(), 3);
        for (plain_item, drm_item) in plain_mp4.iter().zip(drm_mp4.iter()) {
            assert_ne!(plain_item, drm_item);
        }
        assert!(plain_mp4.contains(&b"init".to_vec()));
        assert!(plain_mp4.contains(&b"one".to_vec()));
        assert!(plain_mp4.contains(&b"two".to_vec()));
    }

    #[kithara::test(native, flash(false))]
    fn hydrate_resumes_stalled_media_segment_from_byte_offset() {
        const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
        const V1: &[u8] =
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n";

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let address = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut seg_requests = Vec::new();
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_signal.load(Ordering::Acquire) {
                    break;
                }
                let Some(head) = request_head(&mut stream) else {
                    continue;
                };
                let first_line = head.lines().next().unwrap_or("");
                let lower = head.to_ascii_lowercase();
                let response: Vec<u8> = if first_line.starts_with("GET /master.m3u8 ") {
                    let mut reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        MASTER.len()
                    )
                    .into_bytes();
                    reply.extend_from_slice(MASTER);
                    reply
                } else if first_line.starts_with("GET /v1.m3u8 ") {
                    let mut reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        V1.len()
                    )
                    .into_bytes();
                    reply.extend_from_slice(V1);
                    reply
                } else if first_line.starts_with("GET /seg.m4s ") {
                    seg_requests.push(lower.clone());
                    if lower.contains("range: bytes=3-") {
                        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef".to_vec()
                    } else {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc"
                            .to_vec()
                    }
                } else {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                };
                let _ = stream.write_all(&response);
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
            seg_requests
        });

        let master_url = Url::parse(&format!("http://{address}/master.m3u8")).expect("master URL");
        let temp = TempDir::new().expect("temporary store");
        let context = BuildContext::new(temp.path(), "resume");
        let manifest_bytes = hydrate(&context, &master_url, &options(), HydrateMode::Plain)
            .expect("resumed hydrate");
        stop.store(true, Ordering::Release);
        drop(TcpStream::connect(address));
        let seg_requests = handle.join().expect("server thread");

        let manifest: Manifest =
            toml::from_str(std::str::from_utf8(&manifest_bytes).expect("utf8")).expect("toml");
        assert_eq!(manifest.resources.len(), 3);
        let seg = manifest
            .resources
            .iter()
            .find(|resource| resource.content_type == "audio/mp4")
            .expect("segment resource");
        let bytes = std::fs::read(temp.path().join(&seg.file)).expect("read stored segment");
        assert_eq!(bytes, b"abcdef");
        assert!(
            seg_requests
                .iter()
                .any(|head| head.contains("range: bytes=3-"))
        );
    }

    #[kithara::test(native, flash(false))]
    fn auth_failure_names_the_variable_without_leaking_the_query() {
        let server = TestServer::new(
            HashMap::from([("/master.m3u8", (401, b"denied".as_slice()))]),
            1,
        );
        let master_url = server
            .url
            .join("master.m3u8?token=must-not-leak")
            .expect("master URL");
        let temp = TempDir::new().expect("temporary store");
        let context = BuildContext::new(temp.path(), "bundle");

        let error = hydrate(&context, &master_url, &options(), HydrateMode::Drm)
            .expect_err("401 must fail");
        let message = error.to_string();
        drop(server.finish());

        assert!(matches!(error, HydrateError::AuthStatus { .. }));
        assert!(message.contains("TEST_TOKEN"));
        assert!(!message.contains("must-not-leak"));
    }

    #[kithara::test(native, flash(false))]
    fn server_failure_does_not_blame_credentials() {
        let server = TestServer::new(
            HashMap::from([("/master.m3u8", (500, b"failed".as_slice()))]),
            1,
        );
        let master_url = server.url.join("master.m3u8").expect("master URL");
        let temp = TempDir::new().expect("temporary store");
        let context = BuildContext::new(temp.path(), "bundle");

        let error = hydrate(&context, &master_url, &options(), HydrateMode::Drm)
            .expect_err("500 must fail");
        let message = error.to_string();
        drop(server.finish());

        assert!(matches!(error, HydrateError::Status { .. }));
        assert!(!message.contains("TEST_TOKEN"));
        assert!(!message.contains("refresh"));
    }

    #[kithara::test(native, flash(false))]
    fn rejects_live_and_sample_aes_playlists() {
        for (playlist, expected) in [
            (
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\none.m4s\n".as_slice(),
                "not VOD",
            ),
            (
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n".as_slice(),
                "SAMPLE-AES",
            ),
        ] {
            let server = TestServer::new(
                HashMap::from([
                    (
                        "/master.m3u8",
                        (
                            200,
                            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nmedia.m3u8\n"
                                .as_slice(),
                        ),
                    ),
                    ("/media.m3u8", (200, playlist)),
                ]),
                2,
            );
            let master_url = server.url.join("master.m3u8").expect("master URL");
            let temp = TempDir::new().expect("temporary store");
            let context = BuildContext::new(temp.path(), "bundle");

            let error = hydrate(&context, &master_url, &options(), HydrateMode::Drm)
                .expect_err(expected);
            drop(server.finish());

            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
