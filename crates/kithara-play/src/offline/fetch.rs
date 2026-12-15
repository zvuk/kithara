//! Progressive range fetches and HLS playlist/segment fetches.
//!
//! Each object is committed in the shared store under the same layout key
//! playback opens. A worker never calls `pin_offline`; admission owns insert,
//! and later writes go through [`super::Inner::publish`].

use futures::StreamExt;
use kithara_assets::{
    AcquisitionResult, AssetResource, AssetResourceState, AssetSource, AssetStore, AssetWriter,
    OfflinePinKey, OfflinePinRecord, OfflinePinState, ReadSide, ResourceKey, WriteSide,
};
use kithara_bufpool::{ByteBuffer, HasPool, PoolRegion};
use kithara_config::ConfigOwner;
use kithara_download::{FetchCmd, PeerHandle};
use kithara_file::File;
use kithara_hls::Hls;
use kithara_net::{Headers, RangeSpec};
use kithara_platform::{
    CancelToken, CancelWakerGuard,
    sync::{Arc, Mutex},
};
use url::Url;

use super::{Inner, offline};
use crate::peer::FetchPeer;

pub(super) type WriterSlot<S> = Arc<Mutex<Option<AssetWriter<S>>>>;

#[derive(Clone)]
pub(super) struct Identity {
    pub hls: bool,
    pub key: OfflinePinKey,
    pub asset_root: String,
    pub resources: Vec<String>,
    pub source: Url,
}

pub(super) struct Launch<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub inner: Arc<Inner<S>>,
    pub generation: u64,
    pub cancel: CancelToken,
    pub identity: Identity,
    pub record: OfflinePinRecord,
    pub writer: WriterSlot<S>,
}

pub(super) enum End {
    Done,
    Stopped,
}

pub(super) struct Session {
    pub(super) peer: PeerHandle,
    _bridge: CancelWakerGuard,
}

pub(super) fn identify<S>(
    store: &AssetStore<S>,
    source: &Url,
    variant: Option<String>,
) -> Result<Identity, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let hls = source.path().ends_with(".m3u8");
    let asset_root = if hls {
        root::<S, Hls<S>>(store, source)?
    } else {
        root::<S, File<S>>(store, source)?
    };
    let resources = if hls {
        Vec::new()
    } else {
        vec![rel_path(&file_key(store, source)?)?]
    };
    Ok(Identity {
        hls,
        key: OfflinePinKey {
            source_identity: asset_root.clone(),
            variant,
        },
        asset_root,
        resources,
        source: source.clone(),
    })
}

pub(super) async fn run<S>(mut launch: Launch<S>) -> Result<(), crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let outcome = if launch.identity.hls {
        super::hls::download(&mut launch).await
    } else {
        super::file::download(&mut launch).await
    };
    match outcome {
        Ok(End::Done | End::Stopped) => Ok(()),
        Err(error) => {
            launch.record.state = OfflinePinState::Failed {
                reason: error.to_string(),
            };
            if let Err(publish) = launch
                .inner
                .publish(launch.generation, launch.record.clone())
            {
                tracing::warn!(%publish, "offline failure was not recorded");
            }
            Err(error)
        }
    }
}

fn root<S, T>(store: &AssetStore<S>, url: &Url) -> Result<String, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
    T: 'static,
{
    let source = remote(url);
    let scope = store.scope::<T>(&source).map_err(|error| offline(&error))?;
    Ok(scope.asset_root().to_string())
}

pub(super) fn remote(url: &Url) -> AssetSource {
    AssetSource::Remote {
        url: url.clone(),
        discriminator: None,
    }
}

pub(super) fn file_key<S>(store: &AssetStore<S>, url: &Url) -> Result<ResourceKey, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    store
        .scope::<File<S>>(&remote(url))
        .map_err(|error| offline(&error))?
        .key(&AssetResource::Source {
            extension: source_extension(url),
        })
        .map_err(|error| offline(&error))
}

fn rel_path(key: &ResourceKey) -> Result<String, crate::PlayError> {
    key.rel_path()
        .map(ToString::to_string)
        .ok_or_else(|| offline("offline resource has no cache path"))
}

fn source_extension(url: &Url) -> String {
    url.path_segments()
        .and_then(Iterator::last)
        .and_then(|leaf| leaf.rsplit_once('.'))
        .filter(|(stem, _)| !stem.is_empty())
        .and_then(|(_, extension)| valid_extension(extension))
        .unwrap_or_else(|| "bin".to_string())
}

fn valid_extension(extension: &str) -> Option<String> {
    let extension = extension.strip_prefix('.').unwrap_or(extension);
    (!extension.is_empty()
        && extension.len() <= 16
        && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then(|| extension.to_ascii_lowercase())
}

pub(super) fn session<S>(launch: &Launch<S>) -> Session
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let peer = launch.inner.downloader.register(
        Arc::new(FetchPeer {
            cancel: launch.cancel.clone(),
        }),
        Some(launch.inner.event_bus.clone()),
    );
    let peer_cancel = peer.cancel();
    let bridge = launch.cancel.on_cancel(move || peer_cancel.cancel());
    Session {
        peer,
        _bridge: bridge,
    }
}

pub(super) fn stopped<S>(launch: &Launch<S>) -> bool
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    launch.cancel.is_cancelled() || !launch.inner.owns(launch.generation, &launch.identity.key)
}

pub(super) fn note<S>(
    launch: &mut Launch<S>,
    bytes: u64,
    total: Option<u64>,
) -> Result<bool, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    launch.record.state = OfflinePinState::Downloading { bytes, total };
    launch
        .inner
        .publish(launch.generation, launch.record.clone())
}

/// Checkpoint availability, which barriers the committed payloads, before the
/// pin is published as [`OfflinePinState::AvailableOffline`].
pub(super) fn finish<S>(launch: &mut Launch<S>, bytes: u64) -> Result<bool, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    launch
        .inner
        .store
        .checkpoint()
        .map_err(|error| offline(&error))?;
    launch.record.state = OfflinePinState::AvailableOffline { bytes };
    launch
        .inner
        .publish(launch.generation, launch.record.clone())
}

fn remember<S>(launch: &mut Launch<S>, key: &ResourceKey) -> Result<(), crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let path = rel_path(key)?;
    if !launch
        .record
        .required_resources
        .iter()
        .any(|item| item == &path)
    {
        launch.record.required_resources.push(path);
    }
    Ok(())
}

pub(super) async fn load_len<S>(
    launch: &mut Launch<S>,
    session: &Session,
    key: &ResourceKey,
    url: &Url,
) -> Result<Option<u64>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let Some(bytes) = load_object(launch, session, key, url).await? else {
        return Ok(None);
    };
    Ok(Some(bytes.len() as u64))
}

pub(super) async fn load_object<S>(
    launch: &mut Launch<S>,
    session: &Session,
    key: &ResourceKey,
    url: &Url,
) -> Result<Option<ByteBuffer>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if stopped(launch) {
        return Ok(None);
    }
    remember(launch, key)?;
    if let Some(bytes) = read_committed(&launch.inner.store, key)? {
        let reserved = progress(launch);
        if !note(launch, reserved, None)? {
            return Ok(None);
        }
        return Ok(Some(bytes));
    }
    let fetched = fetch_range(
        &session.peer,
        &launch.inner.store.config().pools,
        &launch.cancel,
        url,
        0,
        u64::MAX,
    )
    .await?;
    let Some((headers, body)) = fetched else {
        return Ok(None);
    };
    full_object(&headers, &body)?;
    if !note(
        launch,
        progress(launch).saturating_add(body.len() as u64),
        None,
    )? || stopped(launch)
    {
        return Ok(None);
    }
    store_fetched(launch, key, body)
}

fn store_fetched<S>(
    launch: &Launch<S>,
    key: &ResourceKey,
    body: ByteBuffer,
) -> Result<Option<ByteBuffer>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    match launch
        .inner
        .store
        .acquire_resource(key, None)
        .map_err(|error| offline(&error))?
    {
        AcquisitionResult::Ready(reader) => {
            read_all(&reader, &launch.inner.store.config().pools).map(Some)
        }
        AcquisitionResult::Pending(writer) => {
            writer.write_at(0, &body).map_err(|error| offline(&error))?;
            let len = body.len() as u64;
            writer.commit(Some(len)).map_err(|error| offline(&error))?;
            Ok(Some(body))
        }
        _ => Err(offline("offline resource is busy")),
    }
}

pub(super) fn contiguous_prefix<S>(
    store: &AssetStore<S>,
    key: &ResourceKey,
    total: Option<u64>,
) -> u64
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let ranges = store.available_ranges(key);
    let limit = total.unwrap_or(u64::MAX);
    ranges
        .gaps(&(0..limit))
        .next()
        .map_or(limit, |gap| gap.start)
}

pub(super) async fn fetch_range<S: HasPool<u8> + Send + Sync + 'static>(
    peer: &PeerHandle,
    pools: &PoolRegion<S>,
    cancel: &CancelToken,
    url: &Url,
    start: u64,
    end: u64,
) -> Result<Option<(Headers, ByteBuffer)>, crate::PlayError> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let end = if end == u64::MAX { None } else { Some(end) };
    let cmd = FetchCmd::get(url.clone())
        .range(RangeSpec::new(start, end))
        .cancel(cancel.clone())
        .build();
    let response = kithara_platform::tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(None),
        result = peer.execute(cmd) => result,
    };
    let response = match response {
        Ok(response) => response,
        Err(_) if cancel.is_cancelled() => return Ok(None),
        Err(error) => return Err(offline(&error)),
    };
    let headers = response.headers;
    let mut body = response.body;
    let mut bytes = pools.get::<u8>();
    loop {
        let chunk = kithara_platform::tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(None),
            chunk = body.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        bytes
            .try_extend_from_slice(&chunk.map_err(|error| offline(&error))?)
            .map_err(|error| offline(&error))?;
    }
    Ok(Some((headers, bytes)))
}

pub(super) fn content_total(headers: &Headers) -> Option<u64> {
    let header = headers.get("content-range")?;
    let total = header.split('/').nth(1)?;
    if total == "*" {
        return None;
    }
    total.trim().parse().ok()
}

pub(super) fn content_start(headers: &Headers) -> Option<u64> {
    let header = headers.get("content-range")?;
    let span = header.strip_prefix("bytes ")?.split('/').next()?;
    span.split('-').next()?.trim().parse().ok()
}

/// Require the open-ended object fetch to be that whole representation.
/// A 200 without `Content-Range` honors `Content-Length` when the header is present.
fn full_object(headers: &Headers, body: &[u8]) -> Result<(), crate::PlayError> {
    let len = body_len(body)?;
    if let Some(header) = headers.get("content-range") {
        bounded_object(header, len)?;
    }
    declared_length(headers, len)
}

fn bounded_object(header: &str, len: u64) -> Result<(), crate::PlayError> {
    let span = object_span(header)?;
    if span.start != 0 || span.total != len || span.end.checked_add(1) != Some(span.total) {
        return Err(offline("offline object is incomplete"));
    }
    Ok(())
}

fn declared_length(headers: &Headers, len: u64) -> Result<(), crate::PlayError> {
    let Some(raw) = headers.get("content-length") else {
        return Ok(());
    };
    let declared = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| offline("invalid offline Content-Length"))?;
    if declared != len {
        return Err(offline(
            "offline object length does not match Content-Length",
        ));
    }
    Ok(())
}

struct ByteSpan {
    start: u64,
    end: u64,
    total: u64,
}

fn object_span(header: &str) -> Result<ByteSpan, crate::PlayError> {
    let (unit, value) = header
        .trim()
        .split_once(' ')
        .ok_or_else(|| offline("invalid offline Content-Range"))?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return Err(offline("invalid offline Content-Range"));
    }
    let (interval, total) = value
        .split_once('/')
        .ok_or_else(|| offline("invalid offline Content-Range"))?;
    let (start, end) = interval
        .split_once('-')
        .ok_or_else(|| offline("invalid offline Content-Range"))?;
    Ok(ByteSpan {
        start: range_number(start)?,
        end: range_number(end)?,
        total: range_number(total)?,
    })
}

fn range_number(raw: &str) -> Result<u64, crate::PlayError> {
    raw.trim()
        .parse()
        .map_err(|_| offline("invalid offline Content-Range"))
}

fn body_len(body: &[u8]) -> Result<u64, crate::PlayError> {
    u64::try_from(body.len()).map_err(|_| offline("offline object is too large"))
}

fn read_committed<S>(
    store: &AssetStore<S>,
    key: &ResourceKey,
) -> Result<Option<ByteBuffer>, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let committed = matches!(
        store.resource_state(key).map_err(|error| offline(&error))?,
        AssetResourceState::Committed { final_len: Some(len) } if store.contains_range(key, 0..len)
    );
    if !committed {
        return Ok(None);
    }
    match store
        .acquire_resource(key, None)
        .map_err(|error| offline(&error))?
    {
        AcquisitionResult::Ready(reader) | AcquisitionResult::Joined(reader) => {
            read_all(&reader, &store.config().pools).map(Some)
        }
        _ => Ok(None),
    }
}

fn read_all<R: ReadSide, S: HasPool<u8> + Send + Sync + 'static>(
    reader: &R,
    pools: &PoolRegion<S>,
) -> Result<ByteBuffer, crate::PlayError> {
    let len = reader
        .len()
        .ok_or_else(|| offline("committed offline resource has no length"))?;
    let len = usize::try_from(len).map_err(|_| offline("offline resource is too large"))?;
    let mut buf = pools
        .get_with_len::<u8>(len)
        .map_err(|error| offline(&error))?;
    let mut offset = 0;
    while offset < buf.len() {
        let n = reader
            .read_at(offset as u64, &mut buf[offset..])
            .map_err(|error| offline(&error))?;
        if n == 0 {
            return Err(offline(
                "committed offline resource ended before its length",
            ));
        }
        offset += n;
    }
    buf.truncate(offset);
    Ok(buf)
}

pub(super) fn take_writer<S>(slot: &WriterSlot<S>) -> Option<AssetWriter<S>>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    slot.lock().take()
}

pub(super) fn park<S>(slot: &WriterSlot<S>, writer: AssetWriter<S>)
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    *slot.lock() = Some(writer);
}

pub(super) fn owned(still: bool) -> End {
    if still { End::Done } else { End::Stopped }
}

pub(super) fn noted_bytes(record: &OfflinePinRecord) -> u64 {
    match record.state {
        OfflinePinState::Downloading { bytes, .. }
        | OfflinePinState::AvailableOffline { bytes } => bytes,
        OfflinePinState::Failed { .. } => 0,
    }
}

pub(super) fn progress<S>(launch: &Launch<S>) -> u64
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    launch
        .inner
        .store
        .offline_pin(&launch.identity.key)
        .as_ref()
        .map_or(0, noted_bytes)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Headers, full_object};

    #[kithara::test]
    #[case::full_range(Some("bytes 0-3/4"), Some("4"), true)]
    #[case::mixed_case_unit(Some("Bytes 0-3/4"), Some("4"), true)]
    #[case::partial_range(Some("bytes 0-3/8"), Some("4"), false)]
    #[case::unknown_total(Some("bytes 0-3/*"), Some("4"), false)]
    #[case::truncated_body(None, Some("8"), false)]
    #[case::full_body(None, Some("4"), true)]
    fn full_objects_require_complete_representations(
        #[case] range: Option<&str>,
        #[case] length: Option<&str>,
        #[case] valid: bool,
    ) {
        let mut headers = Headers::default();
        if let Some(range) = range {
            headers.insert("content-range", range);
        }
        if let Some(length) = length {
            headers.insert("content-length", length);
        }
        assert_eq!(full_object(&headers, b"data").is_ok(), valid);
    }
}
