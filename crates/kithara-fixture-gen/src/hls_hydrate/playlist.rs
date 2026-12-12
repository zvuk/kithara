use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use hls_m3u8::{
    Decryptable, MasterPlaylist, MediaPlaylist, MediaSegment,
    tags::{ExtXMap, VariantStream},
    types::{DecryptionKey, EncryptionMethod, InitializationVector},
};
use url::Url;

use super::{Cipher, HydrateError, Kind, Part, route};
use crate::transfer::RedactedUrl;

pub(super) struct PlaylistOps;

impl PlaylistOps {
    pub(super) fn insert_kind(
        resources: &mut BTreeMap<Url, Kind>,
        url: &Url,
        kind: Kind,
    ) -> Result<(), HydrateError> {
        if let Some(first) = resources.insert(url.clone(), kind)
            && first != kind
        {
            return Err(HydrateError::ConflictingKind {
                url: RedactedUrl::new(url),
                first,
                second: kind,
            });
        }
        Ok(())
    }

    pub(super) fn parse_playlist<T>(
        bytes: &[u8],
        url: &Url,
        parse: fn(&str) -> Result<T, hls_m3u8::Error>,
        wrap: fn(RedactedUrl, hls_m3u8::Error) -> HydrateError,
    ) -> Result<T, HydrateError> {
        let text = std::str::from_utf8(bytes).map_err(|source| HydrateError::Utf8 {
            url: RedactedUrl::new(url),
            source,
        })?;
        parse(text).map_err(|source| wrap(RedactedUrl::new(url), source))
    }

    pub(super) fn parts(
        playlist: &MediaPlaylist<'_>,
        base: &Url,
    ) -> Result<Vec<Part>, HydrateError> {
        let mut parts = Vec::with_capacity(playlist.segments.num_elements() + 1);
        let mut seen_map: Option<Url> = None;
        let mut map_ciphers = BTreeMap::new();
        for segment in playlist.segments.values() {
            let media_url = validate_media_segment(segment, base)?;
            if let Some(map_part) =
                check_segment_map(segment, base, &mut map_ciphers, &mut seen_map)?
            {
                parts.push(map_part);
            }
            let cipher = active_segment_cipher(segment, base)?;
            parts.push((media_url, cipher));
        }
        Ok(parts)
    }

    pub(super) fn resolve(base: &Url, reference: &str) -> Result<Url, HydrateError> {
        base.join(reference)
            .map_err(|source| HydrateError::Resolve {
                base: RedactedUrl::new(base),
                source,
            })
    }

    pub(super) fn rewrite_master(
        master: &mut MasterPlaylist<'static>,
        base: &Url,
    ) -> Result<(), HydrateError> {
        for stream in &mut master.variant_streams {
            let uri = match stream {
                VariantStream::ExtXIFrame { uri, .. }
                | VariantStream::ExtXStreamInf { uri, .. } => uri,
            };
            let source = Self::resolve(base, uri)?;
            *uri = Cow::Owned(route(&source, Kind::Playlist));
        }
        for media in &mut master.media {
            if let Some(uri) = media.uri() {
                let source = Self::resolve(base, uri)?;
                media.set_uri(Some(route(&source, Kind::Playlist)));
            }
        }
        for session_key in &mut master.session_keys {
            if session_key.0.method == EncryptionMethod::SampleAes {
                return Err(HydrateError::SampleAes {
                    url: RedactedUrl::new(base),
                });
            }
            if session_key.0.method == EncryptionMethod::Aes128 {
                let source = Self::resolve(base, session_key.0.uri())?;
                session_key.0.set_uri(route(&source, Kind::Key));
            }
        }
        Ok(())
    }
}

fn validate_media_segment(segment: &MediaSegment<'_>, base: &Url) -> Result<Url, HydrateError> {
    let media_url = PlaylistOps::resolve(base, segment.uri())?;
    if segment.byte_range.is_some() {
        return Err(HydrateError::UnsupportedPlainByteRange {
            url: RedactedUrl::new(&media_url),
        });
    }
    Ok(media_url)
}

fn resolve_map_usage(map: &ExtXMap<'_>, base: &Url) -> Result<(Url, Option<Cipher>), HydrateError> {
    let map_url = PlaylistOps::resolve(base, map.uri())?;
    if map.range().is_some() {
        return Err(HydrateError::UnsupportedPlainByteRange {
            url: RedactedUrl::new(&map_url),
        });
    }
    let cipher = active_aes128_key(map.keys(), base, None)?
        .map(|key| resolve_map_cipher(key, base, &map_url))
        .transpose()?;
    Ok((map_url, cipher))
}

fn check_segment_map(
    segment: &MediaSegment<'_>,
    base: &Url,
    map_ciphers: &mut BTreeMap<Url, Option<Cipher>>,
    seen_map: &mut Option<Url>,
) -> Result<Option<Part>, HydrateError> {
    let Some(map) = &segment.map else {
        return Ok(None);
    };
    let (map_url, cipher) = resolve_map_usage(map, base)?;
    record_cipher(map_ciphers, &map_url, cipher.clone())?;
    if seen_map.as_ref() == Some(&map_url) {
        return Ok(None);
    }
    *seen_map = Some(map_url.clone());
    Ok(Some((map_url, cipher)))
}

pub(super) fn active_segment_cipher(
    segment: &MediaSegment<'_>,
    base: &Url,
) -> Result<Option<Cipher>, HydrateError> {
    active_aes128_key(segment.keys(), base, None)?
        .map(|key| resolve_segment_cipher(key, base, segment.number()))
        .transpose()
}

fn record_cipher(
    ciphers: &mut BTreeMap<Url, Option<Cipher>>,
    url: &Url,
    cipher: Option<Cipher>,
) -> Result<(), HydrateError> {
    if let Some(previous) = ciphers.get(url) {
        if *previous != cipher {
            return Err(HydrateError::ConflictingCipher {
                url: RedactedUrl::new(url),
            });
        }
        return Ok(());
    }
    ciphers.insert(url.clone(), cipher);
    Ok(())
}

pub(super) fn resolve_map_cipher(
    key: &DecryptionKey<'_>,
    base: &Url,
    map_url: &Url,
) -> Result<Cipher, HydrateError> {
    let InitializationVector::Aes128(iv) = key.iv else {
        return Err(HydrateError::MissingMapIv {
            url: RedactedUrl::new(map_url),
        });
    };
    Ok((PlaylistOps::resolve(base, key.uri())?, iv))
}

fn resolve_segment_cipher(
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
    Ok((PlaylistOps::resolve(base, key.uri())?, iv))
}

pub(super) fn playlist_urls(
    master: &MasterPlaylist<'_>,
    base: &Url,
) -> Result<Vec<Url>, HydrateError> {
    let mut urls = BTreeSet::new();
    for stream in &master.variant_streams {
        let uri = match stream {
            VariantStream::ExtXIFrame { uri, .. } | VariantStream::ExtXStreamInf { uri, .. } => uri,
        };
        urls.insert(PlaylistOps::resolve(base, uri)?);
    }
    for media in &master.media {
        if let Some(uri) = media.uri() {
            urls.insert(PlaylistOps::resolve(base, uri)?);
        }
    }
    Ok(urls.into_iter().collect())
}

pub(super) fn active_aes128_key<'a, 's>(
    keys: Vec<&'a DecryptionKey<'s>>,
    base: &Url,
    mut resources: Option<&mut BTreeMap<Url, Kind>>,
) -> Result<Option<&'a DecryptionKey<'s>>, HydrateError> {
    let mut active = None;
    for key in keys {
        if key.method == EncryptionMethod::SampleAes {
            return Err(HydrateError::SampleAes {
                url: RedactedUrl::new(base),
            });
        }
        if key.method == EncryptionMethod::Aes128 {
            if let Some(map) = resources.as_deref_mut() {
                PlaylistOps::insert_kind(map, &PlaylistOps::resolve(base, key.uri())?, Kind::Key)?;
            }
            active = Some(key);
        }
    }
    Ok(active)
}

pub(super) fn collect_drm_resources(
    playlist: &MediaPlaylist<'_>,
    base: &Url,
    resources: &mut BTreeMap<Url, Kind>,
) -> Result<(), HydrateError> {
    if !playlist.has_end_list {
        return Err(HydrateError::NotVod {
            url: RedactedUrl::new(base),
        });
    }
    for segment in playlist.segments.values() {
        PlaylistOps::insert_kind(
            resources,
            &PlaylistOps::resolve(base, segment.uri())?,
            Kind::Media,
        )?;
        let _ = active_aes128_key(segment.keys(), base, Some(resources))?;
        if let Some(map) = &segment.map {
            PlaylistOps::insert_kind(
                resources,
                &PlaylistOps::resolve(base, map.uri())?,
                Kind::Media,
            )?;
            let _ = active_aes128_key(map.keys(), base, Some(resources))?;
        }
    }
    Ok(())
}

fn collect_playlist_plain_ciphers(
    base: &Url,
    playlist: &MediaPlaylist<'_>,
    ciphers: &mut BTreeMap<Url, Option<Cipher>>,
) -> Result<(), HydrateError> {
    if !playlist.has_end_list {
        return Err(HydrateError::NotVod {
            url: RedactedUrl::new(base),
        });
    }
    for segment in playlist.segments.values() {
        let media_url = validate_media_segment(segment, base)?;
        if let Some(map) = &segment.map {
            let (map_url, map_cipher) = resolve_map_usage(map, base)?;
            record_cipher(ciphers, &map_url, map_cipher)?;
        }
        let cipher = active_segment_cipher(segment, base)?;
        record_cipher(ciphers, &media_url, cipher)?;
    }
    Ok(())
}

pub(super) fn collect_plain_ciphers(
    playlists: &[(Url, MediaPlaylist<'static>)],
) -> Result<BTreeMap<Url, Cipher>, HydrateError> {
    let mut raw = BTreeMap::new();
    for (base, playlist) in playlists {
        collect_playlist_plain_ciphers(base, playlist, &mut raw)?;
    }
    Ok(raw
        .into_iter()
        .filter_map(|(url, cipher)| cipher.map(|value| (url, value)))
        .collect())
}

fn collect_keys_into(
    keys: &[&DecryptionKey<'_>],
    base: &Url,
    routes: &mut BTreeSet<String>,
) -> Result<(), HydrateError> {
    for key in keys {
        if key.method == EncryptionMethod::Aes128 {
            routes.insert(PlaylistOps::resolve(base, key.uri())?.path().to_owned());
        }
    }
    Ok(())
}

pub(super) fn collect_key_routes(
    master: &MasterPlaylist<'_>,
    master_url: &Url,
    playlists: &[(Url, MediaPlaylist<'static>)],
) -> Result<BTreeSet<String>, HydrateError> {
    let mut routes = BTreeSet::new();
    for session_key in &master.session_keys {
        if session_key.0.method == EncryptionMethod::Aes128 {
            routes.insert(
                PlaylistOps::resolve(master_url, session_key.0.uri())?
                    .path()
                    .to_owned(),
            );
        }
    }
    for (base, playlist) in playlists {
        for segment in playlist.segments.values() {
            collect_keys_into(&segment.keys(), base, &mut routes)?;
            if let Some(map) = &segment.map {
                collect_keys_into(&map.keys(), base, &mut routes)?;
            }
        }
    }
    Ok(routes)
}
