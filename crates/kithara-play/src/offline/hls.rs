use kithara_assets::{AssetResource, AssetScope};
use kithara_bufpool::HasPool;
use kithara_hls::{Hls, MediaPlaylist, VariantStream, parse_master_playlist, parse_media_playlist};
use url::Url;

use super::{
    fetch::{
        End, Launch, Session, finish, load_len, load_object, owned, progress, remote, session,
    },
    offline,
};

pub(super) async fn download<S>(launch: &mut Launch<S>) -> Result<End, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let scope = launch
        .inner
        .store
        .scope::<Hls<S>>(&remote(&launch.identity.source))
        .map_err(|error| offline(&error))?;
    let session = session(launch);
    let Some(media) = load_media(launch, &scope, &session).await? else {
        return Ok(End::Stopped);
    };
    if let Some(init) = media.init_segment.as_ref() {
        let url = resolve_url(&media.url, &init.uri)?;
        let key = scope
            .key(&AssetResource::Url(url.clone()))
            .map_err(|error| offline(&error))?;
        if load_len(launch, &session, &key, &url).await?.is_none() {
            return Ok(End::Stopped);
        }
    }
    for segment in &media.segments {
        let url = resolve_url(&media.url, &segment.uri)?;
        let key = scope
            .key(&AssetResource::Url(url.clone()))
            .map_err(|error| offline(&error))?;
        if load_len(launch, &session, &key, &url).await?.is_none() {
            return Ok(End::Stopped);
        }
    }
    Ok(owned(finish(launch, progress(launch))?))
}

fn select_variant<'a>(
    variants: &'a [VariantStream],
    wanted: Option<&str>,
) -> Result<(usize, &'a VariantStream), crate::PlayError> {
    let Some(wanted) = wanted else {
        return variants
            .first()
            .map(|variant| (0, variant))
            .ok_or_else(|| offline("master playlist has no variant"));
    };
    variants
        .iter()
        .enumerate()
        .find(|(_, variant)| variant_matches(variant, wanted))
        .ok_or_else(|| {
            offline(&format!(
                "offline variant {wanted} is not in the master playlist"
            ))
        })
}

fn variant_matches(variant: &VariantStream, wanted: &str) -> bool {
    variant.uri == wanted
        || variant.name.as_deref() == Some(wanted)
        || variant.uri.rsplit('/').next() == Some(wanted)
        || variant
            .bandwidth
            .is_some_and(|bandwidth| bandwidth.to_string() == wanted)
        || variant.id.0.to_string() == wanted
}

fn resolve_url(base: &Url, target: &str) -> Result<Url, crate::PlayError> {
    base.join(target).map_err(|error| offline(&error))
}

/// Persistent master reuse requires finished playlists for every advertised
/// variant, even though only the selected variant's payload is downloaded.
async fn load_media<S>(
    launch: &mut Launch<S>,
    scope: &AssetScope<S>,
    session: &Session,
) -> Result<Option<MediaPlaylist>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let playlist_key = scope
        .key(&AssetResource::Url(launch.identity.source.clone()))
        .map_err(|error| offline(&error))?;
    let Some(playlist) = load_object(
        launch,
        session,
        &playlist_key,
        &launch.identity.source.clone(),
    )
    .await?
    else {
        return Ok(None);
    };
    let source = launch.identity.source.clone();
    let media = match parse_master_playlist(&playlist) {
        Ok(master) if !master.variants.is_empty() => {
            let (selected, variant) =
                select_variant(&master.variants, launch.identity.key.variant.as_deref())?;
            let Some(media) = load_variant(launch, scope, session, &source, &variant.uri).await?
            else {
                return Ok(None);
            };
            for (index, other) in master.variants.iter().enumerate() {
                if index != selected
                    && load_variant(launch, scope, session, &source, &other.uri)
                        .await?
                        .is_none()
                {
                    return Ok(None);
                }
            }
            media
        }
        _ => {
            let media = parse_media_playlist(source, &playlist).map_err(|error| offline(&error))?;
            validate(&media)?;
            media
        }
    };
    Ok(Some(media))
}

async fn load_variant<S>(
    launch: &mut Launch<S>,
    scope: &AssetScope<S>,
    session: &Session,
    master_url: &Url,
    uri: &str,
) -> Result<Option<MediaPlaylist>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let url = resolve_url(master_url, uri)?;
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .map_err(|error| offline(&error))?;
    let Some(bytes) = load_object(launch, session, &key, &url).await? else {
        return Ok(None);
    };
    let media = parse_media_playlist(url, &bytes).map_err(|error| offline(&error))?;
    validate(&media)?;
    Ok(Some(media))
}

fn validate(media: &MediaPlaylist) -> Result<(), crate::PlayError> {
    if !media.has_end_list {
        return Err(offline(
            "offline HLS playlist is not a finished media playlist",
        ));
    }
    if media
        .init_segment
        .as_ref()
        .is_some_and(|init| init.key.is_some())
        || media.segments.iter().any(|segment| segment.key.is_some())
    {
        return Err(offline("encrypted HLS requires offline key processing"));
    }
    Ok(())
}
