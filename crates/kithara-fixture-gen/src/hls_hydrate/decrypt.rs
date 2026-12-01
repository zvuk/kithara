use std::collections::BTreeMap;

use hls_m3u8::{MasterPlaylist, MediaPlaylist};
use kithara_drm::{DecryptContext, aes128_cbc_process_chunk};
use url::Url;

use super::{
    Cipher, HydrateError, PlaylistOps, collect_plain_ciphers, playlist_urls, render_media_playlist,
};
use crate::{
    context::BuildContext,
    hls_manifest::{Manifest, Resource},
    transfer::RedactedUrl,
};

pub(super) fn decrypt_bytes(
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
    let drm_text =
        std::str::from_utf8(drm_manifest_bytes).map_err(|source| HydrateError::Utf8 {
            url: RedactedUrl::label("bundle://manifest.toml"),
            source,
        })?;
    let drm: Manifest = toml::from_str(drm_text)?;
    let by_route: BTreeMap<&str, &Resource> = drm
        .resources
        .iter()
        .map(|resource| (resource.route.as_str(), resource))
        .collect();

    let master_res = bundle_resource(&by_route, &drm.master)?;
    let master_url = PlaylistOps::resolve(&origin, &drm.master)?;
    let master_bytes = context.read(&master_res.file)?;
    let mut master = PlaylistOps::parse_playlist(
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

    let mut ciphers = BTreeMap::new();
    collect_plain_ciphers(&playlists, &mut ciphers)?;
    let keys = load_drm_keys(context, &by_route, &ciphers)?;

    let mut prepared_media = Vec::new();
    for resource in &drm.resources {
        if resource.content_type == "application/vnd.apple.mpegurl"
            || resource.route.ends_with(".key")
        {
            continue;
        }
        let media_url = PlaylistOps::resolve(&origin, &resource.route)?;
        let raw = context.read(&resource.file)?;
        let plain = match ciphers.get(&media_url) {
            Some(cipher) => decrypt_bytes(&media_url, &raw, &keys, cipher)?,
            None => raw,
        };
        let ext = resource
            .route
            .rsplit_once('.')
            .map_or("bin", |(_, suffix)| suffix);
        prepared_media.push((resource, ext, plain));
    }

    let mut manifest_resources = Vec::with_capacity(prepared_media.len() + playlists.len() + 1);
    for (resource, ext, plain) in prepared_media {
        manifest_resources.push(Resource {
            content_type: resource.content_type.clone(),
            file: context.store_content(&resource.route, ext, &plain)?,
            route: resource.route.clone(),
        });
    }
    for (variant_url, playlist) in &playlists {
        let body = render_media_playlist(playlist, None)?;
        let route_key = variant_url.path().to_owned();
        manifest_resources.push(Resource {
            content_type: "application/vnd.apple.mpegurl".to_owned(),
            file: context.store_content(&route_key, "m3u8", body.as_bytes())?,
            route: route_key,
        });
    }
    master.session_keys.clear();
    let master_body = master.to_string();
    manifest_resources.push(Resource {
        content_type: master_res.content_type.clone(),
        file: context.store_content(&drm.master, "m3u8", master_body.as_bytes())?,
        route: drm.master.clone(),
    });
    manifest_resources.sort_by(|left, right| left.route.cmp(&right.route));
    Ok(toml::to_string(&Manifest {
        master: drm.master,
        resources: manifest_resources,
    })?
    .into_bytes())
}
