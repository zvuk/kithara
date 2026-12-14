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
    validate(&media)?;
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
) -> Result<&'a VariantStream, crate::PlayError> {
    let Some(wanted) = wanted else {
        return variants
            .first()
            .ok_or_else(|| offline("master playlist has no variant"));
    };
    variants
        .iter()
        .find(|variant| variant_matches(variant, wanted))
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
    let media = match parse_master_playlist(&playlist) {
        Ok(master) if !master.variants.is_empty() => {
            let variant = select_variant(&master.variants, launch.identity.key.variant.as_deref())?;
            let media_url = resolve_url(&launch.identity.source, &variant.uri)?;
            let media_key = scope
                .key(&AssetResource::Url(media_url.clone()))
                .map_err(|error| offline(&error))?;
            let Some(bytes) = load_object(launch, session, &media_key, &media_url).await? else {
                return Ok(None);
            };
            parse_media_playlist(media_url, &bytes).map_err(|error| offline(&error))?
        }
        _ => parse_media_playlist(launch.identity.source.clone(), &playlist)
            .map_err(|error| offline(&error))?,
    };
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
