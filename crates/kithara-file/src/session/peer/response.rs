use std::{
    error::Error as StdError,
    io,
    io::Error,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_assets::{ReadSide, WriterEpoch};
use kithara_bufpool::HasPool;
use kithara_download::OnResponseFn;
use kithara_events::EventBus;
use kithara_net::{Headers, NetError, Retryability};
use kithara_platform::{
    CancelToken,
    sync::{Arc, OnceLock, Weak},
};
use kithara_stream::MediaInfo;

use crate::{FileError, FileEvent, FileIoError, TotalBytesSource, session::inner::FileInner};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ResponseMode {
    #[default]
    Standard,
    UntilEof,
    Invalid,
}

pub(super) fn requires_eof(headers: &Headers) -> bool {
    headers.get("content-range").is_none() && headers.get("content-length").is_none()
}

pub(super) struct FetchWriter<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) mode: OnceLock<ResponseMode>,
    pub(super) offset: AtomicU64,
    pub(super) cancel: CancelToken,
    pub(super) inner: Weak<FileInner<S>>,
    pub(super) epoch: WriterEpoch<S>,
}

impl<S> FetchWriter<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) fn on_response(
        self: &Arc<Self>,
        start: u64,
        end_exclusive: Option<u64>,
    ) -> OnResponseFn {
        let writer = Arc::clone(self);
        Box::new(move |headers| {
            if !writer.epoch.is_current() {
                return;
            }
            let Some(inner) = writer.inner.upgrade() else {
                writer.cancel.cancel();
                return;
            };
            let replay = writer.epoch.requires_full_write();
            let mode = if (replay && (start != 0 || headers.get("content-range").is_some()))
                || !inner.capture_content_metadata(headers, start, end_exclusive, &writer.epoch)
            {
                ResponseMode::Invalid
            } else if replay || requires_eof(headers) {
                if !replay
                    && inner.declared_total_bytes().is_some()
                    && writer.epoch.require_full_write().current().is_none()
                {
                    writer.cancel.cancel();
                    return;
                }
                ResponseMode::UntilEof
            } else {
                ResponseMode::Standard
            };
            let _ = writer.mode.set(mode);
        })
    }

    pub(super) fn write(&self, chunk: &[u8]) -> io::Result<()> {
        let mode = self.mode.get().copied().unwrap_or_default();
        if mode == ResponseMode::Invalid {
            return Err(Error::other(
                "bounded response did not identify the requested range",
            ));
        }
        let chunk_len = u64::try_from(chunk.len()).map_err(|error| {
            Error::other(format!("file chunk length does not fit u64: {error}"))
        })?;
        let pos = self.offset.load(Ordering::Acquire);
        let end = pos
            .checked_add(chunk_len)
            .ok_or_else(|| Error::other("file download offset overflow"))?;
        let inner = self.inner.upgrade();
        let declared = inner
            .as_ref()
            .and_then(|inner| inner.declared_total_bytes());
        if mode == ResponseMode::UntilEof && declared.is_some_and(|total| end > total) {
            return Err(Error::other(
                "decoded body exceeds the declared file length",
            ));
        }
        let final_len = declared.filter(|_| mode != ResponseMode::UntilEof);
        match self.epoch.write_at(pos, chunk, final_len).current() {
            Some(Ok(())) => {
                self.offset.store(end, Ordering::Release);
                if let Some(inner) = inner {
                    inner.refresh_cached();
                }
                Ok(())
            }
            Some(Err(error)) => Err(Error::other(error)),
            None => {
                self.cancel.cancel();
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FetchCompletion<'a> {
    pub(super) end_exclusive: Option<u64>,
    pub(super) error: Option<&'a NetError>,
    pub(super) headers: Option<&'a Headers>,
    pub(super) mode: ResponseMode,
    pub(super) bytes_written: u64,
    pub(super) resume_from: u64,
}

impl<S> FileInner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Seed size, range support and media hints from a validated response.
    /// An ignored initial range uses the full length or the byte count at clean EOF.
    pub(super) fn capture_content_metadata(
        &self,
        headers: &Headers,
        resume_from: u64,
        end_exclusive: Option<u64>,
        epoch: &WriterEpoch<S>,
    ) -> bool {
        let contract = response_contract(headers, resume_from, end_exclusive);
        if contract.invalid {
            return false;
        }
        let previous_total = self.declared_total_bytes();
        if previous_total
            .zip(contract.total)
            .is_some_and(|(previous, current)| previous != current)
        {
            return false;
        }
        if let Some(total_bytes) = contract.total {
            if epoch.declare_len(total_bytes).current() != Some(true) {
                return false;
            }
            let coord_previous = self.source.coord.total_bytes();
            self.source.coord.set_total_bytes(Some(total_bytes));
            if coord_previous != Some(total_bytes) {
                self.publish_total_bytes_resolved(total_bytes, TotalBytesSource::ContentLength);
            }
        }
        if serves_byte_ranges(headers) {
            self.source.coord.note_accepts_ranges();
            if let Some(lease) = self.resource_lease.as_ref() {
                lease.note_serves_ranges();
            }
        }
        let info = headers.get("content-type").and_then(MediaInfo::parse_mime);
        if let Some(i) = info {
            let _ = self.content_type_info.set(i);
        }
        self.publish_opened(self.declared_total_bytes(), false, None);
        true
    }

    fn commit_fetch_if_complete(&self, epoch: &WriterEpoch<S>) -> bool {
        if !epoch.is_current() {
            return false;
        }
        let Some(final_len) = self.declared_total_bytes() else {
            return false;
        };
        self.commit_if_complete(epoch, final_len)
    }

    pub(super) fn complete_fetch(&self, epoch: &WriterEpoch<S>, completion: FetchCompletion<'_>) {
        if completion.mode == ResponseMode::Invalid
            && !matches!(completion.error, Some(NetError::Cancelled))
        {
            self.fail_current_epoch(
                epoch,
                FileIoError::from(format!(
                    "ranged response did not identify the requested interval at offset {}",
                    completion.resume_from
                )),
            );
            return;
        }
        if completion.mode == ResponseMode::UntilEof || epoch.requires_full_write() {
            self.complete_full_body(epoch, completion);
            return;
        }
        let known_total = self.declared_total_bytes();
        let written_offset = completion.resume_from.checked_add(completion.bytes_written);
        if completion.error.is_some_and(is_unsatisfiable)
            && written_offset
                .is_some_and(|offset| offset > 0 && known_total.is_none_or(|total| offset == total))
        {
            if !written_offset.is_some_and(|offset| self.commit_if_complete(epoch, offset)) {
                self.fail_current_epoch(
                    epoch,
                    "HTTP 416 did not confirm a contiguous prefix".into(),
                );
            }
            return;
        }
        self.finalize_fetch(epoch, completion);
    }

    fn complete_full_body(&self, epoch: &WriterEpoch<S>, completion: FetchCompletion<'_>) {
        match completion.error {
            Some(NetError::Cancelled) => {
                self.settle_cancelled_fetch(epoch);
            }
            Some(error) => {
                self.fail_current_epoch(epoch, FileIoError::net(error.to_string(), error.clone()));
            }
            None => {
                if !self.commit_if_complete(epoch, completion.bytes_written) {
                    self.fail_current_epoch(
                        epoch,
                        "decoded body does not match the file extent".into(),
                    );
                }
            }
        }
    }

    pub(super) fn fail_current_epoch(&self, epoch: &WriterEpoch<S>, reason: FileIoError) {
        fail_epoch(epoch, &self.source.bus, reason);
    }

    /// Settle a fetch against its writer epoch and current byte coverage.
    /// A timeout can leave a gap that the peer can request again.
    pub(super) fn finalize_fetch(&self, epoch: &WriterEpoch<S>, completion: FetchCompletion<'_>) {
        if completion.mode != ResponseMode::Invalid
            && matches!(completion.error, Some(NetError::Cancelled))
            && self.commit_fetch_if_complete(epoch)
        {
            return;
        }
        if completion.bytes_written > 0 && epoch.is_current() {
            self.reset_playback_stall_continuation();
        }
        if self.settle_fetch_error(epoch, completion) {
            return;
        }
        if self.declared_total_bytes().is_none() && completion.end_exclusive.is_none() {
            if completion.bytes_written == 0 {
                self.fail_current_epoch(
                    epoch,
                    "body EOF did not confirm the resource extent".into(),
                );
                return;
            }
            if !is_complete_unknown_range(completion) && !self.allow_unknown_drop_continuation() {
                self.fail_current_epoch(
                    epoch,
                    "unknown-length body truncated after continuation retry".into(),
                );
                return;
            }
        }
        let _ = self.commit_fetch_if_complete(epoch);
    }

    /// After playback starts, permit one stalled range continuation between writes.
    fn settle_fetch_error(&self, epoch: &WriterEpoch<S>, completion: FetchCompletion<'_>) -> bool {
        let Some(error) = completion.error else {
            return false;
        };
        if matches!(error, NetError::Cancelled) {
            self.settle_cancelled_fetch(epoch);
            return true;
        }
        let total = self.declared_total_bytes();
        let timeout = matches!(error.cause(), NetError::Timeout);
        if timeout && total.is_some() && self.can_continue_range_timeout(epoch, completion) {
            return false;
        }
        let unknown_exhausted = total.is_none() && completion.end_exclusive.is_none();
        let stalled = completion.bytes_written == 0 && (completion.resume_from == 0 || timeout);
        if unknown_exhausted || stalled || error.retryability() == Retryability::Fatal {
            self.fail_current_epoch(epoch, FileIoError::net(error.to_string(), error.clone()));
            return true;
        }
        false
    }

    fn settle_cancelled_fetch(&self, epoch: &WriterEpoch<S>) {
        if self.source.cancel.is_cancelled() {
            let offset = self
                .asset
                .reader
                .next_gap(0, u64::MAX)
                .map_or(0, |gap| gap.start);
            let _ = epoch.leave(offset);
        } else {
            let _ = epoch.relinquish();
        }
    }

    fn can_continue_range_timeout(
        &self,
        epoch: &WriterEpoch<S>,
        completion: FetchCompletion<'_>,
    ) -> bool {
        self.accepts_ranges()
            && (completion.bytes_written > 0
                || (completion.resume_from > 0
                    && !self.source.coord.playhead_read().position().is_zero()
                    && epoch.is_current()
                    && self.allow_playback_stall_continuation()))
    }
}

fn is_complete_unknown_range(completion: FetchCompletion<'_>) -> bool {
    let Some(headers) = completion.headers else {
        return false;
    };
    let Some(value) = headers.get("content-range") else {
        return false;
    };
    let Some((start, end, None)) = parse_content_range(value) else {
        return false;
    };
    let Some(span) = end.checked_sub(start).and_then(|span| span.checked_add(1)) else {
        return false;
    };
    start == completion.resume_from && completion.bytes_written == span
}

fn is_unsatisfiable(error: &NetError) -> bool {
    match error {
        NetError::Status { status, .. } => status.get() == 416,
        NetError::RetryExhausted { source, .. } => is_unsatisfiable(source),
        _ => false,
    }
}

/// Fails `epoch` with `reason` and, while that epoch is the current writer,
/// publishes the failure once on `bus`. The cause stays typed for every lease
/// sharing the resource, so each reader classifies the failure the same way.
pub(crate) fn fail_epoch<S>(epoch: &WriterEpoch<S>, bus: &EventBus, reason: FileIoError)
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let text = reason.message.clone();
    let cause = reason
        .cause
        .as_deref()
        .map(|net| Arc::new(net.clone()) as Arc<dyn StdError + Send + Sync>);
    if let Some(result) = epoch.fail_with_cause(text.clone(), cause).current() {
        let message = match result {
            Ok(()) => text,
            Err(cleanup) => format!("{text}; cleanup failed: {cleanup}"),
        };
        bus.publish(FileEvent::Error {
            error: FileError::Io(FileIoError {
                message,
                cause: reason.cause,
            }),
        });
    }
}

#[derive(Clone, Copy)]
pub(super) struct ResponseContract {
    pub(super) total: Option<u64>,
    pub(super) invalid: bool,
}

pub(super) fn response_contract(
    headers: &Headers,
    resume_from: u64,
    end_exclusive: Option<u64>,
) -> ResponseContract {
    let Ok(content_length) = headers
        .get("content-length")
        .map(str::parse::<u64>)
        .transpose()
    else {
        return ResponseContract {
            invalid: true,
            total: None,
        };
    };
    if let Some(value) = headers.get("content-range") {
        let Some((response_start, response_end, total)) = parse_content_range(value) else {
            return ResponseContract {
                invalid: true,
                total: None,
            };
        };
        let span = response_end
            .checked_sub(response_start)
            .and_then(|span| span.checked_add(1));
        let invalid = response_start != resume_from
            || total.is_some_and(|total| response_end >= total)
            || end_exclusive.is_some_and(|requested_end| response_end >= requested_end)
            || span.is_none()
            || content_length.is_some_and(|content_length| Some(content_length) != span);
        return ResponseContract {
            invalid,
            total: if invalid { None } else { total },
        };
    }

    ResponseContract {
        invalid: resume_from != 0,
        total: content_length.filter(|_| resume_from == 0),
    }
}

/// Whether a validated response shows the origin serves byte ranges: it
/// answered with a `Content-Range`, or it lists `bytes` in `Accept-Ranges`.
fn serves_byte_ranges(headers: &Headers) -> bool {
    headers.get("content-range").is_some()
        || headers.get("accept-ranges").is_some_and(|value| {
            value
                .split(',')
                .any(|unit| unit.trim().eq_ignore_ascii_case("bytes"))
        })
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, value) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().ok()?)
    };
    Some((start, end, total))
}
