use std::fmt::Write as _;

use hls_m3u8::{
    Decryptable, MediaPlaylist, RequiredVersion,
    tags::{ExtXKey, ExtXVersion},
    types::{DecryptionKey, EncryptionMethod, InitializationVector, ProtocolVersion},
};
use url::Url;

use super::{HydrateError, Kind, PlaylistOps, route};

fn normalize_keys(
    keys: &[&DecryptionKey<'_>],
    rewrite_base: Option<&Url>,
) -> Result<Vec<DecryptionKey<'static>>, HydrateError> {
    let Some(base) = rewrite_base else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for key in keys {
        if key.method != EncryptionMethod::Aes128 {
            continue;
        }
        let mut owned = (*key).clone().into_owned();
        if matches!(owned.iv, InitializationVector::Number(_)) {
            owned.iv = InitializationVector::Missing;
        }
        owned.set_uri(route(&PlaylistOps::resolve(base, owned.uri())?, Kind::Key));
        out.push(owned);
    }
    Ok(out)
}

fn write_key_transition(
    out: &mut String,
    active: &mut Vec<DecryptionKey<'static>>,
    target: Vec<DecryptionKey<'static>>,
) {
    if target == *active {
        return;
    }
    if target.is_empty() {
        let _ = writeln!(out, "{}", ExtXKey::empty());
        active.clear();
        return;
    }
    for key in &target {
        if !active.contains(key) {
            let _ = writeln!(out, "{}", ExtXKey::new(key.clone()));
        }
    }
    *active = target;
}

fn write_playlist_header(out: &mut String, playlist: &MediaPlaylist<'_>, version: ProtocolVersion) {
    let _ = writeln!(out, "#EXTM3U");
    if version != ProtocolVersion::V1 {
        let _ = writeln!(out, "{}", ExtXVersion::new(version));
    }
    let _ = writeln!(
        out,
        "#EXT-X-TARGETDURATION:{}",
        playlist.target_duration.as_secs()
    );
    if playlist.media_sequence != 0 {
        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", playlist.media_sequence);
    }
    if playlist.discontinuity_sequence != 0 {
        let _ = writeln!(
            out,
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}",
            playlist.discontinuity_sequence
        );
    }
    if let Some(value) = &playlist.playlist_type {
        let _ = writeln!(out, "{value}");
    }
    if playlist.has_i_frames_only {
        let _ = writeln!(out, "#EXT-X-I-FRAMES-ONLY");
    }
    if playlist.has_independent_segments {
        let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");
    }
    if let Some(value) = &playlist.start {
        let _ = writeln!(out, "{value}");
    }
}

pub(super) fn render_media_playlist(
    original: &MediaPlaylist<'static>,
    rewrite_base: Option<&Url>,
) -> Result<String, HydrateError> {
    let mut playlist = original.clone();
    if rewrite_base.is_none() {
        for segment in playlist.segments.values_mut() {
            segment.keys.clear();
        }
    }
    let version = playlist.required_version();
    let mut out = String::new();
    write_playlist_header(&mut out, &playlist, version);

    let mut active_keys = Vec::new();
    for segment in playlist.segments.values_mut() {
        if let Some(mut map) = segment.map.take() {
            let map_keys = normalize_keys(&map.keys(), rewrite_base)?;
            write_key_transition(&mut out, &mut active_keys, map_keys);
            if let Some(base) = rewrite_base {
                let map_url = PlaylistOps::resolve(base, map.uri())?;
                map.set_uri(route(&map_url, Kind::Media));
            }
            let _ = writeln!(out, "{map}");
        }
        let seg_keys = normalize_keys(&segment.keys(), rewrite_base)?;
        write_key_transition(&mut out, &mut active_keys, seg_keys);
        if let Some(base) = rewrite_base {
            let media_url = PlaylistOps::resolve(base, segment.uri())?;
            segment.set_uri(route(&media_url, Kind::Media));
        }
        segment.keys.clear();
        let _ = write!(out, "{segment}");
    }
    for value in &playlist.unknown {
        let _ = writeln!(out, "{value}");
    }
    if playlist.has_end_list {
        let _ = writeln!(out, "#EXT-X-ENDLIST");
    }
    Ok(out)
}
