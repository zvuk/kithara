use kithara_assets::{AcquisitionResult, AssetWriter, ReadSide, ResourceKey, WriteSide};
use kithara_bufpool::HasPool;
use kithara_config::ConfigOwner;
use kithara_net::Headers;

use super::{
    fetch::{
        End, Launch, content_start, content_total, contiguous_prefix, fetch_range, file_key,
        finish, note, owned, park, session, stopped, take_writer,
    },
    offline,
};
use crate::consts::OFFLINE_CHUNK_BYTES;

pub(super) async fn download<S>(launch: &mut Launch<S>) -> Result<End, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if stopped(launch) {
        return Ok(End::Stopped);
    }
    let resource = file_key(&launch.inner.store, &launch.identity.source)?;
    let session = session(launch);
    let known_total = launch.inner.store.final_len(&resource);
    let mut writer = take_writer(&launch.writer);
    if writer.is_none() {
        match launch
            .inner
            .store
            .acquire_resource(&resource, None)
            .map_err(|error| offline(&error))?
        {
            AcquisitionResult::Ready(reader) => {
                let bytes = reader
                    .len()
                    .ok_or_else(|| offline("cached offline file has no length"))?;
                return Ok(owned(finish(launch, bytes)?));
            }
            AcquisitionResult::Pending(pending) => writer = Some(pending),
            _ => return Err(offline("offline file is busy")),
        }
    }
    let Some(writer) = writer else {
        return Err(offline("offline file has no writer"));
    };

    transfer(launch, &resource, writer, known_total, &session.peer).await
}

async fn transfer<S>(
    launch: &mut Launch<S>,
    resource: &ResourceKey,
    writer: AssetWriter<S>,
    mut known_total: Option<u64>,
    peer: &kithara_download::PeerHandle,
) -> Result<End, crate::PlayError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    loop {
        if stopped(launch) {
            drop(writer);
            return Ok(End::Stopped);
        }
        let start = contiguous_prefix(&launch.inner.store, resource, known_total);
        if let Some(total) = known_total
            && start >= total
        {
            writer
                .commit(Some(total))
                .map_err(|error| offline(&error))?;
            return Ok(owned(finish(launch, total)?));
        }
        let end = fetch_end(launch, resource, start, known_total);
        let fetched = fetch_range(
            peer,
            &launch.inner.store.config().pools,
            &launch.cancel,
            &launch.identity.source,
            start,
            end,
        )
        .await;
        let (headers, body) = match fetched {
            Ok(Some(response)) => response,
            Ok(None) => {
                drop(writer);
                return Ok(End::Stopped);
            }
            Err(error) => {
                park(&launch.writer, writer);
                return Err(error);
            }
        };
        let offset = response_offset(&headers, &body, start, end, &mut known_total)?;
        if known_total.is_none() && (body.len() as u64) < OFFLINE_CHUNK_BYTES {
            known_total = Some(offset.saturating_add(body.len() as u64));
        }
        let reserved = offset.saturating_add(body.len() as u64);
        if !note(launch, reserved, known_total)? || stopped(launch) {
            drop(writer);
            return Ok(End::Stopped);
        }
        if let Err(error) = writer.write_at(offset, &body) {
            park(&launch.writer, writer);
            return Err(offline(&error));
        }
    }
}

fn response_offset(
    headers: &Headers,
    body: &[u8],
    start: u64,
    end: u64,
    known_total: &mut Option<u64>,
) -> Result<u64, crate::PlayError> {
    let offset = if headers.get("content-range").is_some() {
        let offset =
            content_start(headers).ok_or_else(|| offline("invalid offline Content-Range"))?;
        if offset != start || body.is_empty() || body.len() as u64 > end.saturating_sub(start) + 1 {
            return Err(offline("offline range response does not match the request"));
        }
        *known_total = content_total(headers).or(*known_total);
        offset
    } else {
        *known_total = Some(body.len() as u64);
        0
    };
    Ok(offset)
}

fn fetch_end<S>(
    launch: &Launch<S>,
    resource: &ResourceKey,
    start: u64,
    known_total: Option<u64>,
) -> u64
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let chunk_end = start.saturating_add(OFFLINE_CHUNK_BYTES - 1);
    let mut end = known_total.map_or(chunk_end, |total| chunk_end.min(total.saturating_sub(1)));
    if let Some(gap) = launch
        .inner
        .store
        .available_ranges(resource)
        .gaps(&(start..known_total.unwrap_or(u64::MAX)))
        .next()
    {
        end = end.min(gap.end.saturating_sub(1));
    }
    end
}
