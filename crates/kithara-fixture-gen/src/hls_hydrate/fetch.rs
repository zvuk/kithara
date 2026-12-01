use std::collections::BTreeMap;

use hls_m3u8::{MasterPlaylist, MediaPlaylist, tags::VariantStream, types::EncryptionMethod};
use rayon::prelude::*;
use reqwest::header::HeaderMap;
use url::Url;

use super::{
    HydrateError, KeyPolicy, Kind, Options, PlaylistOps, collect_drm_resources, decrypt_bytes,
    playlist_urls, render_media_playlist, route,
};
use crate::{
    context::BuildContext,
    hls_manifest::{Manifest, Resource},
    transfer::{
        Deadline, RedactedUrl, ResumePolicy, TransferClient, TransferRequest, build_client,
        download,
    },
};

#[derive(Clone, Copy)]
struct FetchClients<'a> {
    deadline: Deadline,
    key: &'a TransferClient,
    public: &'a TransferClient,
    refresh: &'static [&'static str],
}

fn fetch_anonymous(
    clients: FetchClients<'_>,
    url: &Url,
    resume: ResumePolicy,
) -> Result<Vec<u8>, HydrateError> {
    let headers = HeaderMap::new();
    let request = TransferRequest {
        client: clients.public,
        deadline: clients.deadline,
        headers: &headers,
        observer: None,
        refresh: clients.refresh,
        resume,
        url,
    };
    let (bytes, _) = download(&request)?;
    Ok(bytes)
}

fn key_url_allowed(url: &Url, allowed: &Url) -> bool {
    matches!(url.scheme(), "https" | "http")
        && url.scheme() == allowed.scheme()
        && url.host_str().is_some()
        && url.host_str() == allowed.host_str()
        && url.port_or_known_default().is_some()
        && url.port_or_known_default() == allowed.port_or_known_default()
        && url.username().is_empty()
        && url.password().is_none()
}

fn fetch_key(
    clients: FetchClients<'_>,
    url: &Url,
    policy: Option<&KeyPolicy>,
) -> Result<Vec<u8>, HydrateError> {
    let headers = match policy {
        Some(policy) => {
            if !key_url_allowed(url, &policy.allowed_origin) {
                return Err(HydrateError::KeyOrigin {
                    url: RedactedUrl::new(url),
                    expected: policy.allowed_origin.origin().ascii_serialization(),
                });
            }
            &policy.headers
        }
        None => &HeaderMap::new(),
    };
    let request = TransferRequest {
        client: clients.key,
        deadline: clients.deadline,
        headers,
        observer: None,
        refresh: clients.refresh,
        resume: ResumePolicy::None,
        url,
    };
    let (raw, _) = download(&request)?;
    match policy {
        Some(policy) => (policy.processor)(raw).map_err(|reason| HydrateError::Key {
            url: RedactedUrl::new(url),
            reason,
        }),
        None => Ok(raw),
    }
}

struct LoadedPlaylists {
    master: MasterPlaylist<'static>,
    playlists: Vec<(Url, MediaPlaylist<'static>)>,
    resources: BTreeMap<Url, Kind>,
}

fn load_playlists(
    clients: FetchClients<'_>,
    pool: &rayon::ThreadPool,
    master_url: &Url,
) -> Result<LoadedPlaylists, HydrateError> {
    let master_bytes = fetch_anonymous(clients, master_url, ResumePolicy::None)?;
    let master = PlaylistOps::parse_playlist(
        &master_bytes,
        master_url,
        |text| MasterPlaylist::try_from(text).map(MasterPlaylist::into_owned),
        |url, source| HydrateError::Master { url, source },
    )?;
    let urls = playlist_urls(&master, master_url)?;
    let playlist_bytes = pool.install(|| {
        urls.par_iter()
            .map(|url| {
                fetch_anonymous(clients, url, ResumePolicy::None).map(|bytes| (url.clone(), bytes))
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut playlists = Vec::with_capacity(playlist_bytes.len());
    let mut resources = BTreeMap::new();
    for (url, bytes) in playlist_bytes {
        let playlist = PlaylistOps::parse_playlist(
            &bytes,
            &url,
            |text| text.parse::<MediaPlaylist>().map(MediaPlaylist::into_owned),
            |url, source| HydrateError::MediaPlaylist { url, source },
        )?;
        collect_drm_resources(&playlist, &url, &mut resources)?;
        PlaylistOps::insert_kind(&mut resources, &url, Kind::Playlist)?;
        playlists.push((url, playlist));
    }
    for session_key in &master.session_keys {
        if session_key.0.method == EncryptionMethod::SampleAes {
            return Err(HydrateError::SampleAes {
                url: RedactedUrl::new(master_url),
            });
        }
        if session_key.0.method == EncryptionMethod::Aes128 {
            PlaylistOps::insert_kind(
                &mut resources,
                &PlaylistOps::resolve(master_url, session_key.0.uri())?,
                Kind::Key,
            )?;
        }
    }
    Ok(LoadedPlaylists {
        master,
        playlists,
        resources,
    })
}

fn download_keys(
    clients: FetchClients<'_>,
    resources: &BTreeMap<Url, Kind>,
    policy: Option<&KeyPolicy>,
) -> Result<BTreeMap<Url, [u8; 16]>, HydrateError> {
    resources
        .iter()
        .filter(|(_, kind)| **kind == Kind::Key)
        .map(|(url, _)| {
            let bytes = fetch_key(clients, url, policy)?;
            let key =
                <[u8; 16]>::try_from(bytes.as_slice()).map_err(|_| HydrateError::KeyLength {
                    url: RedactedUrl::new(url),
                    actual: bytes.len(),
                })?;
            Ok((url.clone(), key))
        })
        .collect()
}

fn store_drm_bundle(
    context: &BuildContext<'_>,
    mut loaded: LoadedPlaylists,
    keys: &BTreeMap<Url, [u8; 16]>,
    media: Vec<(Url, Vec<u8>)>,
    master_url: &Url,
) -> Result<Vec<u8>, HydrateError> {
    let mut manifest_resources = Vec::with_capacity(loaded.resources.len() + 1);
    for (url, key) in keys {
        manifest_resources.push(Resource {
            content_type: Kind::Key.content_type(url).to_owned(),
            file: context.store_content(url.as_str(), Kind::Key.extension(url), key)?,
            route: route(url, Kind::Key),
        });
    }
    for (url, bytes) in media {
        let ext = Kind::Media.extension(&url);
        manifest_resources.push(Resource {
            content_type: Kind::Media.content_type(&url).to_owned(),
            file: context.store_content(url.as_str(), ext, &bytes)?,
            route: route(&url, Kind::Media),
        });
    }
    for (url, playlist) in loaded.playlists {
        let body = render_media_playlist(&playlist, Some(&url))?;
        manifest_resources.push(Resource {
            content_type: Kind::Playlist.content_type(&url).to_owned(),
            file: context.store_content(url.as_str(), "m3u8", body.as_bytes())?,
            route: route(&url, Kind::Playlist),
        });
    }
    PlaylistOps::rewrite_master(&mut loaded.master, master_url)?;
    let master_body = loaded.master.to_string();
    let master_route = "/hls/master.m3u8".to_owned();
    manifest_resources.push(Resource {
        content_type: Kind::Playlist.content_type(master_url).to_owned(),
        file: context.store_content(master_url.as_str(), "m3u8", master_body.as_bytes())?,
        route: master_route.clone(),
    });
    manifest_resources.sort_by(|left, right| left.route.cmp(&right.route));
    Ok(toml::to_string(&Manifest {
        master: master_route,
        resources: manifest_resources,
    })?
    .into_bytes())
}

fn prepare_clients(
    master_url: &Url,
    options: &Options,
) -> Result<(TransferClient, TransferClient, Deadline), HydrateError> {
    let deadline = Deadline::new(options.timeout);
    let public = build_client(master_url, options.stall, true)?;
    let key = build_client(master_url, options.stall, false)?;
    Ok((public, key, deadline))
}

fn download_pool() -> Result<rayon::ThreadPool, HydrateError> {
    const DOWNLOADS: usize = 4;

    Ok(rayon::ThreadPoolBuilder::new()
        .num_threads(DOWNLOADS)
        .build()?)
}

pub(crate) fn hydrate(
    context: &BuildContext<'_>,
    master_url: &Url,
    options: &Options,
) -> Result<Vec<u8>, HydrateError> {
    let (public, key, deadline) = prepare_clients(master_url, options)?;
    let clients = FetchClients {
        deadline,
        key: &key,
        public: &public,
        refresh: options.refresh,
    };
    let pool = download_pool()?;
    let loaded = load_playlists(clients, &pool, master_url)?;
    let keys = download_keys(clients, &loaded.resources, options.key.as_ref())?;
    let media_urls: Vec<_> = loaded
        .resources
        .iter()
        .filter(|(_, kind)| **kind == Kind::Media)
        .map(|(url, _)| url.clone())
        .collect();
    let media = pool.install(|| {
        media_urls
            .par_iter()
            .map(|url| {
                fetch_anonymous(clients, url, ResumePolicy::Validated)
                    .map(|bytes| (url.clone(), bytes))
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    store_drm_bundle(context, loaded, &keys, media, master_url)
}

/// The widest variant of a VOD as one file: its initialization section and
/// every segment in playlist order, each decrypted with the key and IV that
/// apply to it.
pub(crate) fn flatten(master_url: &Url, options: &Options) -> Result<Vec<u8>, HydrateError> {
    let (public, key, deadline) = prepare_clients(master_url, options)?;
    let clients = FetchClients {
        deadline,
        key: &key,
        public: &public,
        refresh: options.refresh,
    };
    let master_bytes = fetch_anonymous(clients, master_url, ResumePolicy::None)?;
    let master = PlaylistOps::parse_playlist(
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
    let playlist_url = PlaylistOps::resolve(master_url, widest.1)?;
    let bytes = fetch_anonymous(clients, &playlist_url, ResumePolicy::None)?;
    let playlist = PlaylistOps::parse_playlist(
        &bytes,
        &playlist_url,
        |text| text.parse::<MediaPlaylist>().map(MediaPlaylist::into_owned),
        |url, source| HydrateError::MediaPlaylist { url, source },
    )?;
    let mut resources = BTreeMap::new();
    collect_drm_resources(&playlist, &playlist_url, &mut resources)?;
    let parts = PlaylistOps::parts(&playlist, &playlist_url)?;

    let pool = download_pool()?;
    let keys = download_keys(clients, &resources, options.key.as_ref())?;
    let decrypted = pool.install(|| {
        parts
            .par_iter()
            .map(|(url, cipher)| {
                let bytes = fetch_anonymous(clients, url, ResumePolicy::Validated)?;
                let Some(cipher) = cipher else {
                    return Ok(bytes);
                };
                decrypt_bytes(url, &bytes, &keys, cipher)
            })
            .collect::<Result<Vec<_>, HydrateError>>()
    })?;
    Ok(decrypted.concat())
}
