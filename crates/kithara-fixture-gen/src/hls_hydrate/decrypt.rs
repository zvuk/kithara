use std::collections::{BTreeMap, BTreeSet};

use hls_m3u8::{Decryptable, MasterPlaylist, MediaPlaylist, types::ByteRange};
use kithara_drm::{DecryptContext, aes128_cbc_process_chunk};
use url::Url;

use super::{
    Cipher, HydrateError, PlaylistOps, collect_key_routes, collect_plain_ciphers,
    playlist::{active_aes128_key, active_segment_cipher, resolve_map_cipher},
    playlist_urls, render_media_playlist,
};
use crate::{
    context::BuildContext,
    hls_manifest::{Manifest, Resource},
    transfer::RedactedUrl,
};

struct LoadedDrmBundle {
    master: MasterPlaylist<'static>,
    master_content_type: String,
    master_route: String,
    playlists: Vec<(Url, MediaPlaylist<'static>)>,
    resources: Vec<Resource>,
}

struct PreparedMedia {
    content_type: String,
    ext: String,
    plain: Vec<u8>,
    route: String,
}

pub(super) fn decrypt_bytes(
    url: &Url,
    bytes: &[u8],
    keys: &BTreeMap<Url, [u8; 16]>,
    (key_url, iv): &Cipher,
) -> Result<Vec<u8>, HydrateError> {
    if bytes.is_empty() {
        return Err(HydrateError::Decrypt {
            url: RedactedUrl::new(url),
            reason: "empty AES-128 ciphertext".to_owned(),
        });
    }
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

fn validate_drm_part(
    media: &BTreeMap<&Url, &[u8]>,
    keys: &BTreeMap<Url, [u8; 16]>,
    url: &Url,
    range: Option<ByteRange>,
    cipher: &Cipher,
) -> Result<(), HydrateError> {
    let bytes = media.get(url).ok_or_else(|| HydrateError::Decrypt {
        url: RedactedUrl::new(url),
        reason: "downloaded media resource missing".to_owned(),
    })?;
    let encrypted = match range {
        Some(range) => bytes
            .get(range.start().unwrap_or(0)..range.end())
            .ok_or_else(|| HydrateError::Decrypt {
                url: RedactedUrl::new(url),
                reason: "encrypted byte range exceeds downloaded media".to_owned(),
            })?,
        None => bytes,
    };
    let _ = decrypt_bytes(url, encrypted, keys, cipher)?;
    Ok(())
}

pub(super) fn validate_drm_media(
    playlists: &[(Url, MediaPlaylist<'static>)],
    keys: &BTreeMap<Url, [u8; 16]>,
    media: &[(Url, Vec<u8>)],
) -> Result<(), HydrateError> {
    let media = media
        .iter()
        .map(|(url, bytes)| (url, bytes.as_slice()))
        .collect();
    for (base, playlist) in playlists {
        for segment in playlist.segments.values() {
            if let Some(map) = &segment.map
                && let Some(key) = active_aes128_key(map.keys(), base, None)?
            {
                let url = PlaylistOps::resolve(base, map.uri())?;
                let cipher = resolve_map_cipher(key, base, &url)?;
                validate_drm_part(&media, keys, &url, map.range(), &cipher)?;
            }
            if let Some(cipher) = active_segment_cipher(segment, base)? {
                let url = PlaylistOps::resolve(base, segment.uri())?;
                validate_drm_part(
                    &media,
                    keys,
                    &url,
                    segment.byte_range.map(|range| *range),
                    &cipher,
                )?;
            }
        }
    }
    Ok(())
}

fn bundle_resource<'a>(
    by_route: &BTreeMap<&'a str, &'a Resource>,
    route_key: &str,
) -> Result<&'a Resource, HydrateError> {
    by_route
        .get(route_key)
        .copied()
        .ok_or_else(|| HydrateError::MissingResource {
            route: route_key.to_owned(),
        })
}

fn load_drm_keys(
    context: &BuildContext<'_>,
    by_route: &BTreeMap<&str, &Resource>,
    ciphers: &BTreeMap<Url, Cipher>,
) -> Result<BTreeMap<Url, [u8; 16]>, HydrateError> {
    let mut keys = BTreeMap::new();
    for (key_url, _) in ciphers.values() {
        if keys.contains_key(key_url) {
            continue;
        }
        let resource = bundle_resource(by_route, key_url.path())?;
        let raw = context.read(&resource.file)?;
        let key = <[u8; 16]>::try_from(raw.as_slice()).map_err(|_| HydrateError::KeyLength {
            url: RedactedUrl::new(key_url),
            actual: raw.len(),
        })?;
        keys.insert(key_url.clone(), key);
    }
    Ok(keys)
}

fn parse_drm_manifest(drm_manifest_bytes: &[u8]) -> Result<Manifest, HydrateError> {
    let drm_text =
        std::str::from_utf8(drm_manifest_bytes).map_err(|source| HydrateError::Utf8 {
            source,
            url: RedactedUrl::label("bundle://manifest.toml"),
        })?;
    Ok(toml::from_str(drm_text)?)
}

fn load_drm_playlists(
    context: &BuildContext<'_>,
    origin: &Url,
    drm_manifest_bytes: &[u8],
) -> Result<LoadedDrmBundle, HydrateError> {
    let drm = parse_drm_manifest(drm_manifest_bytes)?;
    let by_route: BTreeMap<&str, &Resource> = drm
        .resources
        .iter()
        .map(|resource| (resource.route.as_str(), resource))
        .collect();
    let master_res = bundle_resource(&by_route, &drm.master)?;
    let master_content_type = master_res.content_type.clone();
    let master_url = PlaylistOps::resolve(origin, &drm.master)?;
    let master_bytes = context.read(&master_res.file)?;
    let master = PlaylistOps::parse_playlist(
        &master_bytes,
        &master_url,
        |text| MasterPlaylist::try_from(text).map(MasterPlaylist::into_owned),
        |url, source| HydrateError::Master { url, source },
    )?;
    let variant_urls = playlist_urls(&master, &master_url)?;
    let mut playlists = Vec::with_capacity(variant_urls.len());
    for variant_url in variant_urls {
        let resource = bundle_resource(&by_route, variant_url.path())?;
        let bytes = context.read(&resource.file)?;
        let playlist = PlaylistOps::parse_playlist(
            &bytes,
            &variant_url,
            |text| text.parse::<MediaPlaylist>().map(MediaPlaylist::into_owned),
            |url, source| HydrateError::MediaPlaylist { url, source },
        )?;
        playlists.push((variant_url, playlist));
    }
    Ok(LoadedDrmBundle {
        master,
        master_content_type,
        master_route: drm.master,
        playlists,
        resources: drm.resources,
    })
}

fn collect_excluded_routes(
    drm_master: &str,
    master: &MasterPlaylist<'_>,
    master_url: &Url,
    playlists: &[(Url, MediaPlaylist<'static>)],
) -> Result<BTreeSet<String>, HydrateError> {
    let mut excluded = collect_key_routes(master, master_url, playlists)?;
    excluded.insert(drm_master.to_owned());
    for (variant_url, _) in playlists {
        excluded.insert(variant_url.path().to_owned());
    }
    Ok(excluded)
}

fn prepare_plain_media(
    context: &BuildContext<'_>,
    origin: &Url,
    resources: &[Resource],
    excluded_routes: &BTreeSet<String>,
    ciphers: &BTreeMap<Url, Cipher>,
    keys: &BTreeMap<Url, [u8; 16]>,
) -> Result<Vec<PreparedMedia>, HydrateError> {
    let mut prepared = Vec::new();
    for resource in resources {
        if excluded_routes.contains(resource.route.as_str()) {
            continue;
        }
        let media_url = PlaylistOps::resolve(origin, &resource.route)?;
        let raw = context.read(&resource.file)?;
        let plain = match ciphers.get(&media_url) {
            Some(cipher) => decrypt_bytes(&media_url, &raw, keys, cipher)?,
            None => raw,
        };
        let ext = resource
            .route
            .rsplit_once('.')
            .map_or("bin", |(_, suffix)| suffix)
            .to_owned();
        prepared.push(PreparedMedia {
            content_type: resource.content_type.clone(),
            ext,
            plain,
            route: resource.route.clone(),
        });
    }
    Ok(prepared)
}

fn write_plain_bundle(
    context: &BuildContext<'_>,
    mut bundle: LoadedDrmBundle,
    prepared_media: Vec<PreparedMedia>,
) -> Result<Vec<u8>, HydrateError> {
    let mut manifest_resources =
        Vec::with_capacity(prepared_media.len() + bundle.playlists.len() + 1);
    for media in prepared_media {
        let file = context.store_content(&media.route, &media.ext, &media.plain)?;
        manifest_resources.push(Resource {
            content_type: media.content_type,
            file,
            route: media.route,
        });
    }
    for (variant_url, playlist) in &bundle.playlists {
        let body = render_media_playlist(playlist, None)?;
        let route_key = variant_url.path().to_owned();
        manifest_resources.push(Resource {
            content_type: "application/vnd.apple.mpegurl".to_owned(),
            file: context.store_content(&route_key, "m3u8", body.as_bytes())?,
            route: route_key,
        });
    }
    bundle.master.session_keys.clear();
    let master_body = bundle.master.to_string();
    manifest_resources.push(Resource {
        content_type: bundle.master_content_type,
        file: context.store_content(&bundle.master_route, "m3u8", master_body.as_bytes())?,
        route: bundle.master_route.clone(),
    });
    manifest_resources.sort_by(|left, right| left.route.cmp(&right.route));
    Ok(toml::to_string(&Manifest {
        master: bundle.master_route,
        resources: manifest_resources,
    })?
    .into_bytes())
}

/// Derives an unencrypted HLS bundle from an already-hydrated DRM bundle
/// without issuing network requests.
pub(crate) fn decrypt_bundle(
    context: &BuildContext<'_>,
    drm_manifest_bytes: &[u8],
) -> Result<Vec<u8>, HydrateError> {
    let origin = Url::parse("https://bundle.local").map_err(|source| HydrateError::Decrypt {
        url: RedactedUrl::label("bundle://local"),
        reason: source.to_string(),
    })?;
    let bundle = load_drm_playlists(context, &origin, drm_manifest_bytes)?;
    let by_route: BTreeMap<&str, &Resource> = bundle
        .resources
        .iter()
        .map(|resource| (resource.route.as_str(), resource))
        .collect();
    let ciphers = collect_plain_ciphers(&bundle.playlists)?;
    let keys = load_drm_keys(context, &by_route, &ciphers)?;
    let master_url = PlaylistOps::resolve(&origin, &bundle.master_route)?;
    let excluded = collect_excluded_routes(
        &bundle.master_route,
        &bundle.master,
        &master_url,
        &bundle.playlists,
    )?;
    let prepared = prepare_plain_media(
        context,
        &origin,
        &bundle.resources,
        &excluded,
        &ciphers,
        &keys,
    )?;
    write_plain_bundle(context, bundle, prepared)
}
