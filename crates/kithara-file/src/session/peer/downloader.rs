use std::{
    io,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
};

use kithara_abr::Abr;
use kithara_assets::{AssetReader, ReadSide, ResourceLease, WriterEpoch, WriterHandle};
use kithara_bufpool::HasPool;
use kithara_download::{FetchCmd, Peer, RequestPriority, reject_html_response};
use kithara_net::{Headers, NetError, RangeSpec};
use kithara_platform::{
    CancelToken, CancelWakerGuard,
    sync::{Arc, Mutex, Notify, OnceLock, Weak},
    tokio,
};
use kithara_storage::ResourceStatus;

use super::response::{FetchCompletion, FetchWriter};
use crate::{config::FileConfigOwnerAccess, session::inner::FileInner};

/// Gap-driven downloader for one remote file session.
/// It emits at most one fetch and waits when finite demand is already present.
pub(crate) struct FilePeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    transfer: Arc<Transfer>,
    session_cancel: CancelToken,
    source_cancel: CancelToken,
    _session_cancel_wake: CancelWakerGuard,
    _source_cancel_wake: CancelWakerGuard,
    initial_fetch: Mutex<Option<super::initial::InitialFetch>>,
    initial_response: Mutex<Option<kithara_download::InitialResponseSlot>>,
    writer: Mutex<Option<WriterHandle<S>>>,
    inner: Weak<FileInner<S>>,
}

struct Transfer {
    current: Mutex<Option<Inflight>>,
    settled: Notify,
}

struct Inflight {
    cancel: CancelToken,
    end_exclusive: Option<u64>,
    replay: bool,
    start: u64,
}

struct WriterSnapshot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    cancel: CancelToken,
    epoch: WriterEpoch<S>,
    watermark: u64,
}

struct FetchPlan<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    cancel: CancelToken,
    end_exclusive: Option<u64>,
    epoch: WriterEpoch<S>,
    start: u64,
}

enum PeerAction<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    Done,
    Fetch(FetchPlan<S>),
    Pending,
}

impl<S> FilePeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Build the remote session's download peer.
    ///
    /// # Panics
    ///
    /// Panics if `inner` has no resource lease. Local and already-cached files
    /// do not create peers.
    pub(crate) fn new(inner: &Arc<FileInner<S>>, writer: Option<WriterHandle<S>>) -> Self {
        let Some(lease) = inner.resource_lease.as_ref() else {
            panic!("BUG: FilePeer requires a resource lease");
        };
        let session_cancel = lease.session_cancel();
        let source_cancel = inner.source.cancel.clone();
        let source_cancel_wake = wake_peer_on_cancel(&inner.source.cancel, inner);
        let session_cancel_wake = wake_peer_on_cancel(&session_cancel, inner);
        Self {
            transfer: Arc::new(Transfer {
                current: Mutex::new(None),
                settled: Notify::default(),
            }),
            initial_response: Mutex::new(inner.initial_response().clone()),
            initial_fetch: Mutex::new(None),
            session_cancel,
            source_cancel,
            _session_cancel_wake: session_cancel_wake,
            _source_cancel_wake: source_cancel_wake,
            inner: Arc::downgrade(inner),
            writer: Mutex::new(writer),
        }
    }

    /// A replacement fetch can start only after the peer wakes.
    /// The peer parks while a fetch runs, so a superseded fetch must wake it.
    fn build_fetch_cmd(&self, inner: &Arc<FileInner<S>>, plan: FetchPlan<S>) -> FetchCmd {
        let FetchPlan {
            cancel: writer_cancel,
            end_exclusive,
            epoch,
            start,
        } = plan;
        let url = inner.remote_url().clone();
        let headers = inner.headers().clone();
        let source_cancel = inner.source.cancel.clone();
        let fetch_cancel = writer_cancel.child();
        let cancel_from_source = fetch_cancel.clone();
        let source_cancel_guard = source_cancel.on_cancel(move || cancel_from_source.cancel());

        let fetch = Arc::new(FetchWriter {
            cancel: fetch_cancel.clone(),
            epoch,
            inner: Arc::downgrade(inner),
            mode: OnceLock::new(),
            offset: AtomicU64::new(start),
        });
        let writer_state = Arc::clone(&fetch);
        let writer = Box::new(move |chunk: &[u8]| -> io::Result<()> { writer_state.write(chunk) });
        let on_response = fetch.on_response(start, end_exclusive);

        *self.transfer.current.lock() = Some(Inflight {
            end_exclusive,
            start,
            replay: fetch.epoch.requires_full_write(),
            cancel: fetch_cancel.clone(),
        });

        let transfer = Arc::clone(&self.transfer);
        let on_complete = Box::new(
            move |_reported_total: u64, headers: Option<&Headers>, err: Option<&NetError>| {
                drop(source_cancel_guard);
                let written = fetch.offset.load(Ordering::Acquire).saturating_sub(start);
                let inner = fetch.inner.upgrade();
                if let Some(inner) = inner.as_ref() {
                    inner.complete_fetch(
                        &fetch.epoch,
                        FetchCompletion {
                            end_exclusive,
                            bytes_written: written,
                            error: err,
                            headers,
                            mode: fetch.mode.get().copied().unwrap_or_default(),
                            resume_from: start,
                        },
                    );
                }
                *transfer.current.lock() = None;
                transfer.settled.notify_one();
                if let Some(lease) = inner
                    .as_ref()
                    .and_then(|inner| inner.resource_lease.as_ref())
                {
                    lease.wake_peer();
                }
            },
        );

        FetchCmd::get(url)
            .cancel(fetch_cancel)
            .writer(writer)
            .validator(reject_html_response)
            .on_response(on_response)
            .maybe_range(fetch_range(start, end_exclusive))
            .maybe_headers(headers)
            .on_complete(on_complete)
            .build()
    }

    pub(crate) async fn cache(&self, inner: &Arc<FileInner<S>>) {
        loop {
            let settled = self.transfer.settled.notified();
            let cancelled = self.source_cancel.is_cancelled() || self.session_cancel.is_cancelled();
            if cancelled {
                if self.transfer.current.lock().is_none() {
                    self.drop_writer();
                    return;
                }
            } else if !matches!(inner.asset.reader.status(), ResourceStatus::Active) {
                return;
            }
            tokio::select! {
                () = settled => {}
                () = self.source_cancel.cancelled(), if !cancelled => {}
                () = self.session_cancel.cancelled(), if !cancelled => {}
            }
        }
    }

    fn drop_writer(&self) {
        let writer = self.writer.lock().take();
        if let Some(writer) = writer
            && let Some(inner) = self.inner.upgrade()
        {
            let offset = landed_frontier(&inner.asset.reader, 0, None);
            let _ = writer.epoch().leave(offset);
        }
        self.transfer.settled.notify_one();
    }

    fn next_action(&self, inner: &Arc<FileInner<S>>, lease: &ResourceLease<S>) -> PeerAction<S> {
        if inner.source.cancel.is_cancelled() || self.session_cancel.is_cancelled() {
            self.drop_writer();
            return PeerAction::Done;
        }
        if inner.observe_committed() {
            return PeerAction::Done;
        }
        if !matches!(inner.asset.reader.status(), ResourceStatus::Active) {
            return PeerAction::Done;
        }

        let Some(writer) = self.writer_snapshot(lease) else {
            return PeerAction::Pending;
        };
        if writer.epoch.requires_full_write() {
            return PeerAction::Fetch(FetchPlan {
                cancel: writer.cancel,
                epoch: writer.epoch,
                start: 0,
                end_exclusive: None,
            });
        }
        let total = inner.declared_total_bytes();
        let accepts_ranges = inner.accepts_ranges();
        let upper = total.map_or(writer.watermark, |total| total.min(writer.watermark));
        let gap = match total {
            None if !accepts_ranges && upper > 0 => 0..upper,
            _ => {
                let cursor = steering_cursor(inner, total);
                let Some(gap) = next_gap_from_cursor(&inner.asset.reader, cursor, upper) else {
                    if total.is_some_and(|total| inner.commit_if_complete(&writer.epoch, total)) {
                        return PeerAction::Done;
                    }
                    return PeerAction::Pending;
                };
                gap
            }
        };
        let end_exclusive = (total.is_some() || writer.watermark != u64::MAX).then_some(gap.end);
        PeerAction::Fetch(FetchPlan {
            end_exclusive,
            cancel: writer.cancel,
            epoch: writer.epoch,
            start: if accepts_ranges { gap.start } else { 0 },
        })
    }

    fn park_on_running_fetch(&self, inner: &Arc<FileInner<S>>) -> bool {
        let (cancel, end_exclusive, start) = {
            let current = self.transfer.current.lock();
            let Some(fetch) = current.as_ref() else {
                return false;
            };
            if fetch.replay {
                return true;
            }
            (fetch.cancel.clone(), fetch.end_exclusive, fetch.start)
        };
        let frontier = landed_frontier(&inner.asset.reader, start, end_exclusive);
        let overtaken =
            steering_cursor(inner, inner.declared_total_bytes()).is_some_and(|cursor| {
                !inner
                    .asset
                    .reader
                    .contains_range(cursor..cursor.saturating_add(1))
                    && (cursor < start
                        || cursor > frontier
                        || end_exclusive.is_some_and(|end| cursor >= end))
            });
        if overtaken {
            cancel.cancel();
        }
        true
    }

    /// Drain the original GET through the same writer and completion callbacks
    /// as scheduled range fetches. This needs no second network admission slot.
    /// A sibling writer releases the unused response so network capacity stays available.
    fn poll_initial(
        &self,
        cx: &mut Context<'_>,
        inner: &Arc<FileInner<S>>,
        lease: &ResourceLease<S>,
    ) -> bool {
        let mut active = self.initial_fetch.lock();
        if self.source_cancel.is_cancelled()
            || self.session_cancel.is_cancelled()
            || inner.observe_committed()
        {
            active.take();
            if let Some(slot) = self.initial_response.lock().take() {
                drop(slot.take());
            }
            return false;
        }
        if active.is_none() {
            let mut pending = self.initial_response.lock();
            let Some(slot) = pending.as_ref() else {
                return false;
            };
            let response = slot.take();
            pending.take();
            drop(pending);
            let Some(response) = response else {
                return false;
            };
            let Some(writer) = self.writer_snapshot(lease) else {
                drop(response);
                return false;
            };
            let replay = writer.epoch.requires_full_write();
            let cmd = self.build_fetch_cmd(
                inner,
                FetchPlan {
                    cancel: writer.cancel,
                    epoch: writer.epoch,
                    start: 0,
                    end_exclusive: None,
                },
            );
            *active = Some(super::initial::InitialFetch::new(response, cmd, replay));
        }
        self.park_on_running_fetch(inner);
        let watermark = self
            .writer
            .lock()
            .as_ref()
            .map_or(0, WriterHandle::max_watermark);
        let total = inner.declared_total_bytes();
        let completed = active
            .as_mut()
            .is_some_and(|fetch| fetch.poll(cx, watermark, total).is_ready());
        if completed {
            active.take();
        }
        !completed
    }

    /// Snapshot the current writer without dropping election state under File's lock.
    fn writer_snapshot(&self, lease: &ResourceLease<S>) -> Option<WriterSnapshot<S>> {
        let stale = {
            let mut writer = self.writer.lock();
            if writer.as_ref().is_some_and(|handle| !handle.is_current()) {
                writer.take()
            } else {
                None
            }
        };
        drop(stale);

        let needs_writer = self.writer.lock().is_none();
        let candidate = if needs_writer {
            lease.try_take_writer()
        } else {
            None
        };
        let rejected = candidate.and_then(|candidate| {
            let mut writer = self.writer.lock();
            let rejected = if writer.is_none() {
                *writer = Some(candidate);
                None
            } else {
                Some(candidate)
            };
            drop(writer);
            rejected
        });
        drop(rejected);

        let (snapshot, stale) = {
            let mut writer = self.writer.lock();
            match writer.as_ref() {
                Some(handle) if handle.is_current() => (
                    Some(WriterSnapshot {
                        cancel: handle.writer_cancel(),
                        epoch: handle.epoch(),
                        watermark: handle.max_watermark(),
                    }),
                    None,
                ),
                Some(_) => (None, writer.take()),
                None => (None, None),
            }
        };
        drop(stale);
        snapshot
    }
}

fn wake_peer_on_cancel<S>(cancel: &CancelToken, inner: &Arc<FileInner<S>>) -> CancelWakerGuard
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let weak = Arc::downgrade(inner);
    cancel.on_cancel(move || {
        if let Some(inner) = weak.upgrade()
            && let Some(lease) = inner.resource_lease.as_ref()
        {
            lease.wake_peer();
        }
    })
}

/// Where the peer fetches next. The reader cursor comes first.
/// After a seek, the listener waits on bytes under the cursor, and a range request fetches them.
/// Once nothing is missing ahead, the peer fills earlier gaps so the resource commits.
fn next_gap_from_cursor<S>(
    reader: &AssetReader<S>,
    cursor: Option<u64>,
    upper: u64,
) -> Option<Range<u64>>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    cursor
        .and_then(|cursor| reader.next_gap(cursor, upper))
        .or_else(|| reader.next_gap(0, upper))
}

fn landed_frontier<S>(reader: &AssetReader<S>, start: u64, end_exclusive: Option<u64>) -> u64
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let end = end_exclusive.unwrap_or(u64::MAX);
    reader.next_gap(start, end).map_or(end, |gap| gap.start)
}

/// The reader cursor, when it is allowed to steer fetching.
/// A range request needs the resource extent.
/// Before the first response gives the length, a cursor past the end can target missing bytes.
/// It would also replace the request that reports the real length.
/// A cursor outside a known extent has nothing to fetch; both leave the head fetch running.
/// If the origin does not serve byte ranges, the cursor waits for the sequential body.
fn steering_cursor<S>(inner: &FileInner<S>, total: Option<u64>) -> Option<u64>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    if !inner.accepts_ranges() {
        return None;
    }
    let total = total?;
    let cursor = inner.source.coord.position();
    (cursor < total).then_some(cursor)
}

fn fetch_range(start: u64, end_exclusive: Option<u64>) -> Option<RangeSpec> {
    end_exclusive.map_or_else(
        || (start > 0).then(|| RangeSpec::new(start, None)),
        |end| {
            end.checked_sub(1)
                .filter(|end| *end >= start)
                .map(|end| RangeSpec::new(start, Some(end)))
        },
    )
}

impl<S> Abr for FilePeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn cancel(&self) -> CancelToken {
        self.source_cancel.clone()
    }
}

impl<S> Peer for FilePeer<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn poll_next(&self, cx: &mut Context<'_>, budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        let Some(inner) = self.inner.upgrade() else {
            return Poll::Ready(None);
        };
        let Some(lease) = inner.resource_lease.as_ref() else {
            return Poll::Ready(None);
        };

        lease.register_peer_waker(cx.waker());
        if self.poll_initial(cx, &inner, lease) {
            return Poll::Pending;
        }
        if self.park_on_running_fetch(&inner) || budget == 0 {
            return Poll::Pending;
        }
        match self.next_action(&inner, lease) {
            PeerAction::Pending => Poll::Pending,
            PeerAction::Done => {
                lease.clear_peer_waker(cx.waker());
                Poll::Ready(None)
            }
            PeerAction::Fetch(plan) => {
                lease.clear_peer_waker(cx.waker());
                Poll::Ready(Some(vec![self.build_fetch_cmd(&inner, plan)]))
            }
        }
    }

    fn priority(&self) -> RequestPriority {
        if self
            .inner
            .upgrade()
            .is_some_and(|inner| inner.source.coord.activity().is_playing())
        {
            RequestPriority::High
        } else {
            RequestPriority::Low
        }
    }
}

#[cfg(test)]
mod tests {
    mod fixtures {
        use std::{sync::atomic::AtomicU64, task::Wake};

        use kithara_assets::{
            AcquisitionResult, AssetReader, AssetResource, AssetSource, AssetStore, ResourceKey,
            ResourceLease, StorageBackend, WriterHandle,
        };
        use kithara_events::EventBus;
        use kithara_platform::{CancelToken, sync::Arc};
        use kithara_stream::{PlayheadRead, PlayheadState, WorkerWake};
        use url::Url;

        use super::*;
        use crate::{
            File, FileConfig, FileSrc,
            coord::FileCoord,
            session::inner::FileSourceCtx,
            test_pools::{TestPools, pools},
        };

        type TestFile = File<TestPools>;
        type TestInner = FileInner<TestPools>;
        type TestLease = ResourceLease<TestPools>;
        type TestPeer = FilePeer<TestPools>;
        type TestReader = AssetReader<TestPools>;
        type TestStore = AssetStore<TestPools>;
        type TestWriterHandle = WriterHandle<TestPools>;

        pub(super) fn test_key(store: &TestStore) -> ResourceKey {
            let source = AssetSource::Remote {
                url: Url::parse("https://example.com/remote.dat").expect("test URL"),
                discriminator: Some("peer-test".to_string()),
            };
            let scope = store.scope::<TestFile>(&source).expect("test scope");
            scope
                .key(&AssetResource::Source {
                    extension: "dat".to_string(),
                })
                .expect("test resource key")
        }

        pub(super) fn make_coord() -> Arc<FileCoord> {
            Arc::new(FileCoord::new(Arc::new(PlayheadState::new())))
        }

        pub(super) fn attach_pending(
            store: &TestStore,
            key: &ResourceKey,
            coord: &Arc<FileCoord>,
            look_ahead: Option<u64>,
        ) -> (TestReader, TestLease, Option<TestWriterHandle>) {
            let AcquisitionResult::Pending(attachment) = coord
                .attach(store, key, look_ahead, None)
                .expect("attach pending resource")
            else {
                panic!("fresh session must be pending");
            };
            attachment.into()
        }

        pub(super) fn make_inner(
            reader: TestReader,
            lease: TestLease,
            coord: Arc<FileCoord>,
            bus: EventBus,
        ) -> Arc<TestInner> {
            make_inner_with_cancel(reader, lease, coord, bus, CancelToken::never())
        }

        pub(super) fn make_inner_with_cancel(
            reader: TestReader,
            lease: TestLease,
            coord: Arc<FileCoord>,
            bus: EventBus,
            cancel: CancelToken,
        ) -> Arc<TestInner> {
            let config = Arc::new(
                FileConfig::for_src(FileSrc::Remote(
                    Url::parse("http://127.0.0.1/test.mp3").expect("test url"),
                ))
                .store(
                    AssetStore::builder(pools())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .reader_event_capacity(16)
                .build(),
            );
            Arc::new(FileInner::new(
                config,
                FileSourceCtx { coord, cancel, bus },
                crate::session::inner::FileAssetCtx { reader },
                false,
                Some(lease),
            ))
        }

        pub(super) fn make_peer(
            inner: &Arc<TestInner>,
            writer: Option<TestWriterHandle>,
        ) -> TestPeer {
            FilePeer::new(inner, writer)
        }

        pub(super) fn completion(
            resume_from: u64,
            bytes_written: u64,
            end_exclusive: Option<u64>,
            error: Option<&NetError>,
        ) -> FetchCompletion<'_> {
            FetchCompletion {
                bytes_written,
                end_exclusive,
                error,
                headers: None,
                resume_from,
                mode: ResponseMode::Standard,
            }
        }

        #[derive(Default)]
        pub(super) struct CountingWake(AtomicU64);

        impl CountingWake {
            pub(super) fn count(&self) -> u64 {
                self.0.load(Ordering::Acquire)
            }
        }

        impl WorkerWake for CountingWake {
            fn defer(&self) {
                self.0.fetch_add(1, Ordering::Release);
            }

            fn wake(&self) {
                self.0.fetch_add(1, Ordering::Release);
            }
        }

        impl Wake for CountingWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Release);
            }
        }

        pub(super) fn fresh_session(
            look_ahead: Option<u64>,
        ) -> (TestStore, ResourceKey, Arc<TestInner>, TestWriterHandle) {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &coord, look_ahead);
            let writer = writer.expect("first consumer is writer");
            let inner = make_inner(reader, lease, coord, EventBus::new(16));
            (store, key, inner, writer)
        }

        pub(super) fn session_with_tail() -> (TestStore, ResourceKey, Arc<TestInner>, TestPeer) {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut partial = Headers::default();
            partial.insert("content-range", "bytes 3-3/4");
            partial.insert("content-length", "1");
            assert!(inner.capture_content_metadata(&partial, 3, None, &epoch));
            assert!(matches!(
                epoch.write_at(3, b"x", inner.declared_total_bytes()),
                WriterOutcome::Current(Ok(()))
            ));
            let peer = make_peer(&inner, Some(writer));
            (store, key, inner, peer)
        }

        pub(super) fn replay_full_body(
            inner: &Arc<TestInner>,
            peer: &TestPeer,
            playheads: &[Arc<dyn PlayheadRead>],
        ) {
            use kithara_stream::{ReadOutcome, Source, SourcePhase};

            const FULL_LEN: u64 = 4;

            let mut source =
                FileSource::with_inner(Arc::clone(inner), Arc::clone(&inner.source.coord));
            let reader = &inner.asset.reader;
            let mut bytes = *b"....";
            assert_eq!(reader.next_gap(0, FULL_LEN), Some(0..FULL_LEN));
            assert_eq!(reader.read_at(0, &mut bytes).expect("revoked bytes"), 0);
            assert!(matches!(
                source.read_at(0, &mut bytes),
                Ok(ReadOutcome::Pending(_))
            ));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(inner, lease) else {
                panic!("unverified bytes require a new full body");
            };
            assert_eq!(plan.start, 0);
            assert_eq!(plan.end_exclusive, None);
            let mut fetch = peer.build_fetch_cmd(inner, plan);
            let mut headers = Headers::default();
            headers.insert("content-length", "4");
            fetch.take_on_response().expect("headers")(&headers);
            let mut write = fetch.take_writer().expect("writer");
            write(b"a").expect("first byte");
            for playhead in playheads {
                assert_eq!(playhead.cached(), Duration::from_secs(1));
            }
            assert_eq!(source.phase_at(1..FULL_LEN), SourcePhase::Waiting);
            assert_eq!(
                reader.read_at(0, &mut bytes).expect("replacement prefix"),
                1
            );
            assert_eq!(bytes, *b"a...");
            bytes.fill(b'.');
            let ReadOutcome::Bytes(count) = source.read_at(0, &mut bytes).expect("follower read")
            else {
                panic!("replacement prefix must be readable");
            };
            assert_eq!(count.get(), 1);
            assert_eq!(bytes, *b"a...");
            assert!(matches!(
                source.read_at(1, &mut bytes),
                Ok(ReadOutcome::Pending(_))
            ));
            assert!(peer.park_on_running_fetch(inner));
            assert!(!fetch.cancel().expect("cancel token").is_cancelled());
            write(b"bcd").expect("remaining bytes");
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Active
            ));
            fetch.take_on_complete().expect("EOF")(FULL_LEN, Some(&headers), None);
        }

        pub(super) fn assert_ready_bytes(store: &TestStore, key: &ResourceKey, expected: &[u8]) {
            let AcquisitionResult::Ready(reader) = store
                .attach_pending_resource(key, Arc::new(AtomicU64::new(0)), None)
                .expect("reopen committed session")
            else {
                panic!("committed session must reopen ready");
            };
            let mut bytes = vec![0; expected.len()];
            let read = reader.read_at(0, &mut bytes).expect("read committed bytes");
            assert_eq!(read, expected.len());
            assert_eq!(bytes, expected);
        }
    }

    use std::{
        num::NonZeroU16,
        sync::atomic::{AtomicBool, AtomicU64},
        task::Waker,
    };
    #[cfg(not(target_arch = "wasm32"))]
    use std::{sync::Barrier, thread};

    use kithara_assets::{
        AcquisitionResult, AssetResourceState, AssetStore, ResourceLease, StorageBackend,
        WriterOutcome,
    };
    use kithara_download::Peer;
    use kithara_events::{Envelope, EventBus};
    use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::Duration};
    use kithara_stream::WorkerWake;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        FileError, FileEvent, FileIoError,
        session::{
            FileSource,
            peer::response::{ResponseMode, response_contract},
        },
        test_pools::pools,
    };

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::sync::Barrier;

        use kithara_platform::sync::Arc;
        use kithara_stream::WorkerWake;

        pub(super) struct BlockingWake {
            pub(super) entered: Arc<Barrier>,
            pub(super) release: Arc<Barrier>,
        }

        impl WorkerWake for BlockingWake {
            fn defer(&self) {}

            fn wake(&self) {
                self.entered.wait();
                self.release.wait();
            }
        }
    }

    mod completion {
        use super::*;

        struct CommitWake {
            reader: AssetReader<crate::test_pools::TestPools>,
            active: AtomicBool,
        }

        impl WorkerWake for CommitWake {
            fn defer(&self) {
                self.wake();
            }

            fn wake(&self) {
                if matches!(self.reader.status(), ResourceStatus::Active) {
                    self.active.store(true, Ordering::Release);
                }
            }
        }

        #[kithara::test]
        fn a_complete_body_commits_before_waking_the_reader() {
            let (_store, _key, inner, writer) = fresh_session(None);
            inner.source.coord.set_total_bytes(Some(4));
            let wake = Arc::new(CommitWake {
                reader: inner.asset.reader.clone(),
                active: AtomicBool::new(false),
            });
            inner.set_worker_wake(wake.clone());
            inner.arm_reader_waker();
            let fetch_cancel = writer.writer_cancel().child();
            let fetch = FetchWriter {
                cancel: fetch_cancel.clone(),
                epoch: writer.epoch(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(0),
            };
            fetch.write(b"done").expect("complete body");
            assert!(!wake.active.load(Ordering::Acquire));
            assert!(
                !fetch_cancel.is_cancelled(),
                "the fetch that wrote the last bytes must complete, not be cancelled"
            );
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Committed { final_len: Some(4) }
            ));
        }

        #[kithara::test]
        fn cancelled_full_invalid_response_relinquishes_without_file_error() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut events = inner.source.bus.subscribe::<FileEvent>();
            inner.source.coord.set_total_bytes(Some(4));
            assert!(matches!(
                epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.complete_fetch(
                &epoch,
                FetchCompletion {
                    mode: ResponseMode::Invalid,
                    ..completion(0, 4, None, Some(&NetError::Cancelled))
                },
            );

            assert!(!writer.is_current());
            assert!(events.try_recv().is_err());
            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Active
            ));
        }

        #[kithara::test]
        fn stale_writer_does_not_report_io_failure() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let fetch_cancel = writer.writer_cancel().child();
            assert!(matches!(epoch.relinquish(), WriterOutcome::Current(())));
            let writer = FetchWriter {
                cancel: fetch_cancel.clone(),
                epoch: epoch.clone(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(0),
            };

            let result = writer.write(b"stale");

            assert!(result.is_ok());
            assert!(fetch_cancel.is_cancelled());
            assert!(!inner.asset.reader.contains_range(0..1));
        }

        #[kithara::test]
        fn transient_after_full_advertised_body_commits() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            inner.source.coord.set_total_bytes(Some(4));
            assert!(matches!(
                epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(
                &epoch,
                completion(
                    0,
                    4,
                    None,
                    Some(&NetError::Network("tail reset".to_string())),
                ),
            );

            assert_ready_bytes(&store, &key, b"done");
        }

        #[kithara::test]
        fn cancellation_after_full_advertised_body_commits() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            inner.source.coord.set_total_bytes(Some(4));
            assert!(matches!(
                epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(&epoch, completion(0, 4, None, Some(&NetError::Cancelled)));

            assert_ready_bytes(&store, &key, b"done");
        }

        #[kithara::test]
        fn cancellation_after_incomplete_body_relinquishes_for_successor() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            inner.source.coord.set_total_bytes(Some(4));
            assert!(matches!(
                epoch.write_at(0, b"not", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(&epoch, completion(0, 3, None, Some(&NetError::Cancelled)));

            assert!(!writer.is_current());
            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Active
            ));
            let coord = make_coord();
            let (_reader, _lease, successor) = attach_pending(&store, &key, &coord, None);
            assert!(successor.is_some_and(|writer| writer.is_current()));
        }

        #[kithara::test]
        fn open_ended_resume_without_total_stays_active() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            assert!(matches!(
                epoch.write_at(0, b"old", None),
                WriterOutcome::Current(Ok(()))
            ));
            assert!(matches!(
                epoch.write_at(3, b"new", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(&epoch, completion(3, 3, None, None));

            assert!(writer.is_current());
            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Active
            ));
        }

        #[kithara::test(native, browser)]
        #[case::empty(None, b"")]
        #[case::nonempty(None, b"chunked body")]
        #[case::ignored_range_empty(Some(1), b"")]
        #[case::ignored_range_exact(Some(1), b"a")]
        #[case::ignored_range_long(Some(1), b"decoded body")]
        fn a_full_body_without_length_commits_at_clean_eof(
            #[case] bound: Option<u64>,
            #[case] bytes: &[u8],
        ) {
            let (store, key, inner, writer) = fresh_session(bound);
            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("uncached file must fetch");
            };
            assert_eq!(plan.start, 0);
            assert_eq!(plan.end_exclusive, bound);
            let mut fetch = peer.build_fetch_cmd(&inner, plan);
            let mut headers = Headers::default();
            if bound.is_none() {
                headers.insert("transfer-encoding", "chunked");
            }
            fetch.take_on_response().expect("response callback")(&headers);
            fetch.take_writer().expect("body writer")(bytes).expect("body write");
            assert_eq!(inner.declared_total_bytes(), None);
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Active
            ));
            fetch.take_on_complete().expect("completion callback")(
                bytes.len() as u64,
                Some(&headers),
                None,
            );
            assert_ready_bytes(&store, &key, bytes);
            assert!(matches!(peer.next_action(&inner, lease), PeerAction::Done));
        }

        #[kithara::test]
        #[case::known_length(Some("12"))]
        #[case::unknown_length(None)]
        fn a_416_after_an_ignored_range_cannot_commit_the_cached_prefix(
            #[case] length: Option<&str>,
        ) {
            let (store, key, inner, writer) = fresh_session(None);
            inner.source.coord.note_accepts_ranges();
            let epoch = writer.epoch();
            assert!(matches!(
                epoch.write_at(0, b"prefix", None),
                WriterOutcome::Current(Ok(()))
            ));
            inner.complete_fetch(&epoch, completion(0, 6, None, None));
            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("unknown body must get one continuation");
            };
            assert_eq!(plan.start, 6);
            assert_eq!(plan.end_exclusive, None);
            let mut fetch = peer.build_fetch_cmd(&inner, plan);
            let mut headers = Headers::default();
            if let Some(length) = length {
                headers.insert("content-length", length);
            }
            fetch.take_on_response().expect("response callback")(&headers);
            let error = NetError::Status {
                status: NonZeroU16::new(416).expect("nonzero status"),
                url: None,
                body: None,
                retry_after_secs: None,
            };
            fetch.take_on_complete().expect("completion callback")(0, Some(&headers), Some(&error));
            assert!(!epoch.is_current());
            assert_eq!(store.final_len(&key), None);
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
        }

        #[kithara::test]
        fn unknown_total_partial_bodies_wait_for_confirmed_eof() {
            let (store, key, inner, writer) = fresh_session(None);
            inner.source.coord.note_accepts_ranges();
            let epoch = writer.epoch();
            assert!(
                epoch
                    .write_at(0, b"prefix", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            inner.complete_fetch(&epoch, completion(0, 6, None, None));
            assert!(writer.is_current());
            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("unknown body must get one continuation");
            };
            assert_eq!(plan.start, 6);
            assert_eq!(plan.end_exclusive, None);
            assert!(
                epoch
                    .write_at(6, b"tail", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 6-9/*");
            headers.insert("content-length", "4");
            assert!(inner.capture_content_metadata(&headers, 6, None, &epoch));
            inner.complete_fetch(
                &epoch,
                FetchCompletion {
                    headers: Some(&headers),
                    ..completion(6, 4, None, None)
                },
            );
            assert!(epoch.is_current());
            assert_eq!(store.final_len(&key), None);
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Active
            ));
            headers.insert("content-range", "bytes 10-13/*");
            assert!(inner.capture_content_metadata(&headers, 10, None, &epoch));
            assert!(
                epoch
                    .write_at(10, b"more", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            inner.complete_fetch(
                &epoch,
                FetchCompletion {
                    headers: Some(&headers),
                    ..completion(10, 4, None, None)
                },
            );
            assert_eq!(store.final_len(&key), None);
            let error = NetError::Status {
                status: NonZeroU16::new(416).expect("nonzero status"),
                url: None,
                body: None,
                retry_after_secs: None,
            };
            inner.complete_fetch(&epoch, completion(14, 0, None, Some(&error)));
            assert_ready_bytes(&store, &key, b"prefixtailmore");
        }

        #[kithara::test]
        fn unknown_length_unexpected_drop_is_bounded_to_one_continuation() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            assert!(
                epoch
                    .write_at(0, b"prefix", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 0-15/*");
            headers.insert("content-length", "16");
            assert!(inner.capture_content_metadata(&headers, 0, None, &epoch));
            inner.complete_fetch(
                &epoch,
                FetchCompletion {
                    headers: Some(&headers),
                    ..completion(0, 6, None, None)
                },
            );
            assert!(epoch.is_current());
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("first unexpected drop must permit one continuation");
            };
            assert_eq!(plan.start, 6);
            assert_eq!(plan.end_exclusive, None);
            assert!(
                epoch
                    .write_at(6, b"tail", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            let mut next_headers = Headers::default();
            next_headers.insert("content-range", "bytes 6-15/*");
            next_headers.insert("content-length", "10");
            assert!(inner.capture_content_metadata(&next_headers, 6, None, &epoch));
            inner.complete_fetch(
                &epoch,
                FetchCompletion {
                    headers: Some(&next_headers),
                    ..completion(6, 4, None, None)
                },
            );
            assert!(!epoch.is_current());
            assert_eq!(store.final_len(&key), None);
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
            assert!(matches!(peer.next_action(&inner, lease), PeerAction::Done));
        }

        #[kithara::test]
        #[case::range_origin(true, 6)]
        #[case::unproven_origin(false, 0)]
        fn http_416_at_short_prefix_does_not_commit_when_lease_declared_len_is_known(
            #[case] serves_ranges: bool,
            #[case] expected_start: u64,
        ) {
            let (store, key, first, first_writer) = fresh_session(None);
            let first_epoch = first_writer.epoch();
            assert_eq!(first_epoch.declare_len(100).current(), Some(true));
            if serves_ranges {
                first
                    .resource_lease
                    .as_ref()
                    .expect("remote lease")
                    .note_serves_ranges();
            }
            assert!(
                first_epoch
                    .write_at(0, b"prefix", Some(100))
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            assert!(first_epoch.leave(6).current().is_some());
            drop((first_writer, first));

            let successor_coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &successor_coord, None);
            assert_eq!(successor_coord.total_bytes(), None);
            assert_eq!(lease.declared_len(), Some(100));
            let successor = make_inner(reader, lease, successor_coord, EventBus::new(16));
            let mut events = successor.source.bus.subscribe::<FileEvent>();
            let peer = make_peer(&successor, writer);
            let lease = successor.resource_lease.as_ref().expect("successor lease");
            let PeerAction::Fetch(plan) = peer.next_action(&successor, lease) else {
                panic!("successor must plan a bounded fetch");
            };
            assert_eq!(plan.start, expected_start);
            assert_eq!(plan.end_exclusive, Some(100));

            let error = NetError::Status {
                status: NonZeroU16::new(416).expect("nonzero status"),
                url: None,
                body: None,
                retry_after_secs: None,
            };
            successor.complete_fetch(
                &plan.epoch,
                completion(plan.start, 0, plan.end_exclusive, Some(&error)),
            );
            assert!(!plan.epoch.is_current());
            assert_eq!(store.final_len(&key), None);
            assert!(matches!(
                successor.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(Envelope {
                    event: FileEvent::Error {
                        error: FileError::Io(FileIoError { cause: Some(_), .. }),
                    },
                    ..
                })
            ));
        }

        #[kithara::test]
        fn an_exhausted_unknown_transfer_is_not_started_again() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            assert!(
                epoch
                    .write_at(0, b"prefix", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            let error = NetError::RetryExhausted {
                max_retries: 1,
                source: Box::new(NetError::Network("disconnected".into())),
            };
            inner.complete_fetch(&epoch, completion(0, 6, None, Some(&error)));
            assert!(!writer.is_current());
        }

        #[kithara::test]
        #[case(0, 0, false)]
        #[case(6, 0, true)]
        #[case(0, 6, true)]
        #[case(8, 0, false)]
        fn unsatisfiable_unknown_resume_seals_only_a_nonzero_prefix(
            #[case] offset: u64,
            #[case] written: u64,
            #[case] committed: bool,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            assert!(
                epoch
                    .write_at(0, b"prefix", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            let error = NetError::Status {
                status: NonZeroU16::new(416).expect("nonzero status"),
                url: None,
                body: None,
                retry_after_secs: None,
            };
            inner.complete_fetch(&epoch, completion(offset, written, None, Some(&error)));
            assert_eq!(
                matches!(
                    inner.asset.reader.status(),
                    ResourceStatus::Committed { .. }
                ),
                committed
            );
            if committed {
                assert_eq!(inner.asset.reader.len(), Some(offset + written));
            }
        }

        #[kithara::test]
        #[case::range_origin(None, true, 6, Some(RangeSpec::new(6, None)))]
        #[case::unproven_origin(None, false, 0, None)]
        #[case::known_range_origin(Some(12), true, 6, Some(RangeSpec::new(6, Some(11))))]
        #[case::known_unproven_origin(Some(12), false, 0, Some(RangeSpec::new(0, Some(11))))]
        fn a_left_prefix_is_the_successor_peers_first_request_offset(
            #[case] total: Option<u64>,
            #[case] serves_ranges: bool,
            #[case] expected_start: u64,
            #[case] expected_range: Option<RangeSpec>,
        ) {
            let (store, key, inner, writer) = fresh_session(None);
            if let Some(total) = total {
                assert_eq!(writer.epoch().declare_len(total).current(), Some(true));
            }
            assert!(
                writer
                    .epoch()
                    .write_at(0, b"prefix", None)
                    .current()
                    .is_some_and(|result| result.is_ok())
            );
            if serves_ranges {
                inner
                    .resource_lease
                    .as_ref()
                    .expect("remote lease")
                    .note_serves_ranges();
            }
            assert!(writer.epoch().leave(6).current().is_some());
            drop((writer, inner));
            let coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &coord, None);
            let inner = make_inner(reader, lease, coord, EventBus::default());
            assert_eq!(inner.source.coord.total_bytes(), None);
            assert!(!inner.source.coord.accepts_ranges());
            assert_eq!(inner.declared_total_bytes(), total);
            assert_eq!(inner.accepts_ranges(), serves_ranges);
            let peer = make_peer(&inner, writer);
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("successor must continue the prefix");
            };
            assert_eq!(plan.start, expected_start);
            assert_eq!(plan.end_exclusive, total);
            assert_eq!(fetch_range(plan.start, plan.end_exclusive), expected_range);
            if total.is_some() {
                let mut fetch = peer.build_fetch_cmd(&inner, plan);
                let mut headers = Headers::default();
                let body: &[u8] = if serves_ranges {
                    headers.insert("content-range", "bytes 6-11/12");
                    headers.insert("content-length", "6");
                    b"suffix"
                } else {
                    headers.insert("content-length", "12");
                    b"prefixsuffix"
                };
                fetch.take_on_response().expect("response callback")(&headers);
                fetch.take_writer().expect("writer callback")(body).expect("write body");
                fetch.take_on_complete().expect("completion callback")(
                    u64::try_from(body.len()).expect("test body length fits u64"),
                    Some(&headers),
                    None,
                );
                assert_ready_bytes(&store, &key, b"prefixsuffix");
            }
        }

        #[kithara::test]
        fn initial_zero_progress_transient_fails_session() {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut events = inner.source.bus.subscribe::<FileEvent>();

            inner.finalize_fetch(
                &epoch,
                completion(
                    0,
                    0,
                    None,
                    Some(&NetError::Network("connect reset".to_string())),
                ),
            );

            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Missing
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(Envelope {
                    event: FileEvent::Error { .. },
                    ..
                })
            ));
        }

        #[kithara::test]
        #[case::auth_expired(401, None)]
        #[case::rate_limited(429, Some(30))]
        fn a_refused_fetch_keeps_its_typed_network_cause(
            #[case] status: u16,
            #[case] retry_after_secs: Option<u64>,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut events = inner.source.bus.subscribe::<FileEvent>();
            let refusal = NetError::Status {
                status: NonZeroU16::new(status).expect("BUG: hard-coded status is non-zero"),
                url: None,
                body: Some("server rejected request".to_owned()),
                retry_after_secs,
            };

            inner.finalize_fetch(&epoch, completion(0, 0, None, Some(&refusal)));

            let Ok(Envelope {
                event: FileEvent::Error { error },
                ..
            }) = events.try_recv()
            else {
                panic!("a refused fetch must publish the file error");
            };
            let FileError::Io(io) = error else {
                panic!("a refused fetch settles as an I/O failure");
            };
            let cause = io
                .cause
                .as_deref()
                .expect("the typed network cause must survive the settle");
            assert!(
                matches!(
                    cause,
                    NetError::Status { status: actual, retry_after_secs: hint, .. }
                        if actual.get() == status && *hint == retry_after_secs
                ),
                "the cause must keep its status and Retry-After hint: {cause:?}"
            );
        }

        #[kithara::test]
        #[case::unknown_extent_without_demand(0, None)]
        #[case::known_extent_with_cached_demand(4, Some(8))]
        fn finite_watermark_already_present_stays_pending(
            #[case] watermark: u64,
            #[case] total: Option<u64>,
        ) {
            let (_store, _key, inner, writer) = fresh_session(Some(watermark));
            inner.source.coord.set_total_bytes(total);
            assert!(matches!(
                writer.epoch().write_at(0, b"data", None),
                WriterOutcome::Current(Ok(()))
            ));
            let peer = make_peer(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
        }

        #[kithara::test(native, timeout(Long))]
        fn inflight_clears_after_completion_settlement() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            inner.set_worker_wake(Arc::new(native::BlockingWake {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }));
            inner.arm_reader_waker();
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());
            let Poll::Ready(Some(mut fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("missing bytes must start a fetch");
            };
            let mut fetch = fetches.remove(0);
            let on_complete = fetch.take_on_complete().expect("completion callback");

            let completion = thread::spawn(move || {
                let error = NetError::Network("initial fetch failed".to_string());
                on_complete(0, None, Some(&error));
            });
            entered.wait();
            let inflight_during_settlement = peer.transfer.current.lock().is_some();
            release.wait();
            completion
                .join()
                .expect("completion callback must not panic");

            assert!(
                inflight_during_settlement,
                "a replacement fetch must not start before the prior callback settles"
            );
            assert!(peer.transfer.current.lock().is_none());
        }

        #[kithara::test(native, timeout(Long))]
        fn terminal_reader_wake_settles_file_before_worker_wake() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let epoch = writer.epoch();
            assert!(matches!(
                epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));
            inner.set_worker_wake(Arc::new(native::BlockingWake {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }));
            inner.arm_reader_waker();
            inner.source.coord.set_total_bytes(Some(4));
            let mut events = inner.source.bus.subscribe::<FileEvent>();

            let completion = thread::spawn(move || epoch.commit(Some(4)));
            entered.wait();
            let mut settled_before_wake = false;
            while let Ok(envelope) = events.try_recv() {
                settled_before_wake |=
                    matches!(envelope.event, FileEvent::CacheComplete { total_bytes: 4 });
            }
            release.wait();
            assert!(matches!(
                completion.join().expect("commit must not panic"),
                WriterOutcome::Current(Ok(()))
            ));

            assert!(
                settled_before_wake,
                "terminal reader wake must settle File state before waking the audio worker"
            );
        }

        #[kithara::test]
        fn repeated_committed_observation_does_not_self_wake() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let wake = Arc::new(CountingWake::default());
            inner.set_worker_wake(Arc::clone(&wake) as Arc<dyn WorkerWake>);
            let epoch = writer.epoch();
            assert!(matches!(
                epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));
            assert!(matches!(
                epoch.commit(Some(4)),
                WriterOutcome::Current(Ok(()))
            ));

            assert!(inner.observe_committed());
            let first_count = wake.count();
            assert!(inner.observe_committed());

            assert_eq!(wake.count(), first_count);
        }

        #[kithara::test]
        #[case::retry_exhausted(NetError::RetryExhausted {
            max_retries: 1,
            source: Box::new(NetError::Timeout),
        })]
        #[case::raw_timeout(NetError::Timeout)]
        fn playback_range_stall_budget_resets_on_progress_and_fails_when_spent(
            #[case] timeout: NetError,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut events = inner.source.bus.subscribe::<FileEvent>();
            inner.source.coord.set_total_bytes(Some(1024));
            inner.source.coord.note_accepts_ranges();
            inner
                .source
                .coord
                .playhead_write()
                .advance_partial(Duration::from_secs(1), None);
            assert!(matches!(
                epoch.write_at(0, &[0; 64], Some(1024)),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(&epoch, completion(64, 0, Some(1024), Some(&timeout)));
            assert!(epoch.is_current());
            assert!(events.try_recv().is_err());

            assert!(matches!(
                epoch.write_at(64, &[0; 32], Some(1024)),
                WriterOutcome::Current(Ok(()))
            ));
            inner.finalize_fetch(&epoch, completion(64, 32, Some(1024), Some(&timeout)));
            assert!(epoch.is_current());
            assert!(events.try_recv().is_err());

            inner.finalize_fetch(&epoch, completion(96, 0, Some(1024), Some(&timeout)));
            assert!(epoch.is_current());
            assert!(events.try_recv().is_err());

            inner.finalize_fetch(&epoch, completion(96, 0, Some(1024), Some(&timeout)));
            assert!(!epoch.is_current());
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(Envelope {
                    event: FileEvent::Error { .. },
                    ..
                })
            ));
        }
    }

    mod metadata {
        use super::*;

        #[kithara::test]
        fn joined_reader_knows_the_validated_extent_before_commit() {
            let (store, key, first, writer) = fresh_session(None);
            let mut headers = Headers::default();
            headers.insert("content-length", "12");
            assert!(first.capture_content_metadata(&headers, 0, None, &writer.epoch()));
            assert!(matches!(
                writer.epoch().write_at(0, b"head", None),
                WriterOutcome::Current(Ok(()))
            ));
            let coord = make_coord();
            let (reader, lease, joined_writer) = attach_pending(&store, &key, &coord, None);
            assert!(joined_writer.is_none());
            assert!(reader.contains_range(0..4));
            assert_eq!(reader.len(), None);
            assert!(matches!(reader.status(), ResourceStatus::Active));
            let joined = make_inner(reader, lease, coord, EventBus::new(16));
            assert_eq!(joined.known_len(), Some(12));
        }

        #[kithara::test]
        #[case::listed_bytes(&[("accept-ranges", "bytes")], true)]
        #[case::listed_among_units(&[("accept-ranges", "none, Bytes ")], true)]
        #[case::answered_range(&[("content-range", "bytes 0-11/12")], true)]
        #[case::refused(&[("accept-ranges", "none")], false)]
        #[case::unannounced(&[], false)]
        fn a_response_records_whether_its_origin_serves_ranges(
            #[case] extra: &[(&str, &str)],
            #[case] accepts: bool,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            let mut headers = Headers::default();
            headers.insert("content-length", "12");
            for (name, value) in extra {
                headers.insert(*name, *value);
            }

            assert!(inner.capture_content_metadata(&headers, 0, Some(12), &writer.epoch()));

            assert_eq!(inner.source.coord.accepts_ranges(), accepts);
        }

        #[kithara::test]
        fn remote_capture_metadata_publishes_opened() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let mut rx = inner.source.bus.subscribe();
            let mut headers = Headers::default();
            headers.insert("content-type", "audio/mpeg");
            headers.insert("content-length", "12");

            assert!(inner.capture_content_metadata(&headers, 0, None, &writer.epoch()));

            assert!(matches!(
                rx.try_recv(),
                Ok(Envelope {
                    event: FileEvent::TotalBytesResolved { .. },
                    ..
                })
            ));
            assert!(matches!(
                rx.try_recv(),
                Ok(Envelope {
                    event: FileEvent::Opened {
                        cached: false,
                        total_bytes: Some(12),
                        ..
                    },
                    ..
                })
            ));
        }

        #[kithara::test]
        fn conflicting_response_total_is_rejected_before_body() {
            let (_store, _key, inner, writer) = fresh_session(None);
            inner.source.coord.set_total_bytes(Some(100));
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 16-31/200");
            headers.insert("content-length", "16");

            assert!(!inner.capture_content_metadata(&headers, 16, Some(32), &writer.epoch()));
            assert_eq!(inner.source.coord.total_bytes(), Some(100));
            assert!(!inner.asset.reader.contains_range(0..1));
        }

        #[kithara::test]
        fn marking_complete_publishes_cache_complete_once() {
            let (_store, _key, inner, _writer) = fresh_session(None);
            let mut rx = inner.source.bus.subscribe();
            inner.source.coord.set_total_bytes(Some(12));

            inner.mark_complete();

            assert!(matches!(
                rx.try_recv(),
                Ok(Envelope {
                    event: FileEvent::CacheComplete { total_bytes: 12 },
                    ..
                })
            ));
            inner.mark_complete();
            assert!(rx.try_recv().is_err());
        }

        #[kithara::test]
        fn bounded_response_uses_content_range_total() {
            let mut headers = Headers::default();
            headers.insert("content-length", "16");
            headers.insert("content-range", "bytes 0-15/60");

            assert_eq!(response_contract(&headers, 0, Some(16)).total, Some(60));

            let mut length_only = Headers::default();
            length_only.insert("content-length", "16");
            assert_eq!(response_contract(&length_only, 32, Some(48)).total, None);
            assert_eq!(response_contract(&length_only, 32, None).total, None);
            assert!(response_contract(&length_only, 32, None).invalid);
        }

        #[kithara::test]
        fn range_ignored_at_zero_uses_full_length_and_commits() {
            let (store, key, inner, writer) = fresh_session(Some(16));
            let mut headers = Headers::default();
            headers.insert("content-length", "6");
            inner.capture_content_metadata(&headers, 0, Some(16), &writer.epoch());
            assert_eq!(inner.source.coord.total_bytes(), Some(6));
            let epoch = writer.epoch();
            assert!(matches!(
                epoch.write_at(0, b"all!!!", None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.finalize_fetch(&epoch, completion(0, 6, Some(16), None));

            assert_ready_bytes(&store, &key, b"all!!!");
        }

        #[kithara::test]
        fn resumed_response_without_content_range_fails_before_write() {
            const START: u64 = 3;
            const END: u64 = 19;

            let (store, key, inner, writer) = fresh_session(Some(16));
            let epoch = writer.epoch();
            let mut headers = Headers::default();
            headers.insert("content-length", "6");
            let contract = response_contract(&headers, START, Some(END));
            assert!(contract.invalid);
            let fetch_cancel = writer.writer_cancel().child();
            let writer = Arc::new(FetchWriter {
                cancel: fetch_cancel,
                epoch: epoch.clone(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(START),
            });
            writer.on_response(START, Some(END))(&headers);

            let result = writer.write(b"all!!!");

            assert!(result.is_err());
            assert!(!inner.asset.reader.contains_range(3..4));
            inner.fail_current_epoch(
                &epoch,
                FileIoError::from(
                    "bounded response did not identify the requested range at offset 3",
                ),
            );
            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Missing
            ));
        }

        #[kithara::test(native, browser)]
        #[case::exact(b"b", None, true)]
        #[case::short(b"", None, false)]
        #[case::long(b"bc", None, false)]
        #[case::timeout(b"b", Some(NetError::Timeout), false)]
        fn ignored_backfill_validates_the_full_body_before_commit(
            #[case] tail: &[u8],
            #[case] error: Option<NetError>,
            #[case] committed: bool,
        ) {
            let (store, key, inner, writer) = fresh_session(None);
            let epoch = writer.epoch();
            let mut partial = Headers::default();
            partial.insert("content-range", "bytes 1-1/2");
            partial.insert("content-length", "1");
            assert!(inner.capture_content_metadata(&partial, 1, None, &epoch));
            assert!(matches!(
                epoch.write_at(1, b"x", inner.declared_total_bytes()),
                WriterOutcome::Current(Ok(()))
            ));

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("missing prefix must fetch");
            };
            assert_eq!(plan.start, 0);
            assert_eq!(plan.end_exclusive, Some(1));
            let mut fetch = peer.build_fetch_cmd(&inner, plan);
            let headers = Headers::default();
            fetch.take_on_response().expect("response callback")(&headers);
            let mut write = fetch.take_writer().expect("body writer");
            write(b"a").expect("fill gap");
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Active
            ));
            let result = write(tail);
            assert_eq!(result.is_err(), tail.len() > 1);
            assert_eq!(store.final_len(&key), None);
            let failure = result
                .err()
                .map(|err| NetError::Decode(err.to_string()))
                .or(error);
            fetch.take_on_complete().expect("completion callback")(
                0,
                Some(&headers),
                failure.as_ref(),
            );
            if committed {
                assert_ready_bytes(&store, &key, b"ab");
            } else {
                assert_eq!(store.final_len(&key), None);
                assert!(matches!(
                    inner.asset.reader.status(),
                    ResourceStatus::Failed(_)
                ));
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum Handoff {
            SourceDrop,
            PeerDrop,
            Leave,
            Cancel,
        }

        #[kithara::test(native, browser)]
        #[case::source_drops(Handoff::SourceDrop)]
        #[case::peer_drops(Handoff::PeerDrop)]
        #[case::writer_leaves(Handoff::Leave)]
        #[case::fetch_cancelled(Handoff::Cancel)]
        fn a_follower_reads_only_the_replacement_after_handoff(#[case] handoff: Handoff) {
            const DURATION: Duration = Duration::from_secs(4);
            const PREFIX_LEN: u64 = 3;

            let (store, key, first, peer) = session_with_tail();
            let coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &coord, None);
            assert!(writer.is_none());
            let follower = make_inner(reader, lease, coord, EventBus::default());
            for inner in [&first, &follower] {
                inner
                    .source
                    .coord
                    .playhead_write()
                    .set_duration(Some(DURATION));
                inner.arm_reader_waker();
            }
            let mut playheads = vec![follower.source.coord.playhead_read()];
            if !matches!(handoff, Handoff::SourceDrop) {
                playheads.push(first.source.coord.playhead_read());
            }
            let successor = make_peer(&follower, writer);
            let lease = first.resource_lease.as_ref().expect("first lease");
            let PeerAction::Fetch(plan) = peer.next_action(&first, lease) else {
                panic!("missing prefix must fetch");
            };
            let mut fetch = peer.build_fetch_cmd(&first, plan);
            let headers = Headers::default();
            fetch.take_on_response().expect("headers")(&headers);
            fetch.take_writer().expect("body")(b"old").expect("prefix");
            assert!(follower.asset.reader.contains_range(0..4));
            assert!(store.contains_range(&key, 0..4));
            for playhead in &playheads {
                assert_eq!(playhead.cached(), DURATION);
            }
            match handoff {
                Handoff::SourceDrop => drop(first),
                Handoff::PeerDrop => drop(peer),
                Handoff::Leave => peer.drop_writer(),
                Handoff::Cancel => fetch.take_on_complete().expect("completion")(
                    0,
                    Some(&headers),
                    Some(&NetError::Cancelled),
                ),
            }
            assert!(!store.contains_range(&key, 0..1));
            assert!(!store.contains_range(&key, 3..4));
            assert_eq!(store.final_len(&key), None);
            for playhead in &playheads {
                assert_eq!(playhead.cached(), Duration::ZERO);
            }
            replay_full_body(&follower, &successor, &playheads);
            for playhead in &playheads {
                assert_eq!(playhead.cached(), DURATION);
            }
            if let Some(complete) = fetch.take_on_complete() {
                complete(PREFIX_LEN, Some(&headers), None);
            }
            assert_ready_bytes(&store, &key, b"abcd");
        }

        #[kithara::test(native, browser)]
        fn seek_during_a_partial_backfill_can_restart_without_another_seek_cancel() {
            const SEEK_TARGET: u64 = 2;

            let (store, key, inner, peer) = session_with_tail();
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("missing prefix must fetch");
            };
            let mut fetch = peer.build_fetch_cmd(&inner, plan);
            let headers = Headers::default();
            fetch.take_on_response().expect("headers")(&headers);
            fetch.take_writer().expect("writer")(b"p").expect("prefix");
            inner.source.coord.set_position(SEEK_TARGET);
            assert!(peer.park_on_running_fetch(&inner));
            assert!(fetch.cancel().expect("cancel token").is_cancelled());
            fetch.take_on_complete().expect("completion")(
                0,
                Some(&headers),
                Some(&NetError::Cancelled),
            );
            assert_eq!(store.final_len(&key), None);
            replay_full_body(&inner, &peer, &[]);
            assert_ready_bytes(&store, &key, b"abcd");
        }

        #[kithara::test(native, browser)]
        fn ignored_range_without_length_cannot_commit_a_failed_body() {
            let (store, key, inner, writer) = fresh_session(Some(1));
            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("remote lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("uncached file must fetch");
            };
            let mut fetch = peer.build_fetch_cmd(&inner, plan);
            let headers = Headers::default();
            fetch.take_on_response().expect("response callback")(&headers);
            fetch.take_writer().expect("body writer")(b"a").expect("body write");
            fetch.take_on_complete().expect("completion callback")(
                0,
                Some(&headers),
                Some(&NetError::Timeout),
            );
            assert_eq!(store.final_len(&key), None);
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
        }

        #[kithara::test]
        fn content_range_without_content_length_is_valid() {
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 0-15/60");

            let contract = response_contract(&headers, 0, Some(16));
            assert!(!contract.invalid);
            assert_eq!(contract.total, Some(60));
        }

        #[kithara::test]
        fn content_range_with_malformed_content_length_is_invalid() {
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 0-15/60");
            headers.insert("content-length", "invalid");
            let contract = response_contract(&headers, 0, Some(16));
            assert!(contract.invalid);
            assert_eq!(contract.total, None);
        }

        #[kithara::test]
        fn content_range_without_known_total_preserves_unknown_extent() {
            let mut headers = Headers::default();
            headers.insert("content-length", "8");
            headers.insert("content-range", "bytes 8-15/*");

            let contract = response_contract(&headers, 8, Some(16));
            assert!(!contract.invalid);
            assert_eq!(contract.total, None);
        }

        #[kithara::test]
        fn content_range_end_at_total_is_invalid() {
            let mut headers = Headers::default();
            headers.insert("content-range", "bytes 0-60/60");

            assert!(response_contract(&headers, 0, Some(61)).invalid);
        }

        #[kithara::test]
        fn content_range_must_match_requested_interval() {
            let mut wrong_start = Headers::default();
            wrong_start.insert("content-range", "bytes 1-15/60");
            assert!(response_contract(&wrong_start, 0, Some(16)).invalid);

            let mut past_end = Headers::default();
            past_end.insert("content-range", "bytes 0-16/60");
            assert!(response_contract(&past_end, 0, Some(16)).invalid);

            let mut wrong_length = Headers::default();
            wrong_length.insert("content-range", "bytes 0-15/60");
            wrong_length.insert("content-length", "15");
            assert!(response_contract(&wrong_length, 0, Some(16)).invalid);
        }
    }

    mod ownership {
        use super::*;

        #[kithara::test]
        #[case::fully_cached(4, None)]
        #[case::partially_cached(8, None)]
        #[case::bounded_fully_cached(4, Some(4))]
        #[case::bounded_partially_cached(8, Some(4))]
        fn a_successor_starts_at_the_gap_and_waits_for_demand(
            #[case] total: u64,
            #[case] look_ahead: Option<u64>,
        ) {
            let (store, key, first, first_writer) = fresh_session(look_ahead);
            first.source.coord.set_total_bytes(Some(total));
            first
                .resource_lease
                .as_ref()
                .expect("first lease")
                .note_serves_ranges();
            let first_epoch = first_writer.epoch();
            assert!(matches!(
                first_epoch.write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));
            let successor_coord = make_coord();
            let (reader, lease, writer) =
                attach_pending(&store, &key, &successor_coord, look_ahead);
            assert!(writer.is_none());
            assert!(reader.contains_range(0..4));
            assert_eq!(successor_coord.total_bytes(), None);
            let successor = make_inner(reader, lease, successor_coord, EventBus::new(16));
            drop(first_writer);
            let peer = make_peer(&successor, writer);
            let lease = successor.resource_lease.as_ref().expect("successor lease");
            if look_ahead.is_some() {
                assert!(matches!(
                    peer.next_action(&successor, lease),
                    PeerAction::Pending
                ));
                lease.request_until(total + 1);
            }
            let PeerAction::Fetch(plan) = peer.next_action(&successor, lease) else {
                panic!("successor must fetch only its first missing byte");
            };
            assert_eq!(plan.start, 4);
            assert_eq!(plan.end_exclusive, look_ahead.map(|_| total + 1));
            assert!(!first_epoch.is_current());
            if total == 4 {
                let error = NetError::Status {
                    status: NonZeroU16::new(416).expect("nonzero status"),
                    url: None,
                    body: None,
                    retry_after_secs: None,
                };
                successor.complete_fetch(
                    &plan.epoch,
                    completion(4, 0, plan.end_exclusive, Some(&error)),
                );
                assert_ready_bytes(&store, &key, b"done");
            } else {
                let mut headers = Headers::default();
                headers.insert("content-range", "bytes 4-7/8");
                headers.insert("content-length", "4");
                assert!(successor.capture_content_metadata(
                    &headers,
                    4,
                    plan.end_exclusive,
                    &plan.epoch
                ));
                assert!(matches!(
                    plan.epoch.write_at(4, b"tail", None),
                    WriterOutcome::Current(Ok(()))
                ));
                successor.complete_fetch(&plan.epoch, completion(4, 4, plan.end_exclusive, None));
                assert_ready_bytes(&store, &key, b"donetail");
            }
        }

        #[kithara::test]
        fn abr_cancel_observes_the_file_source_scope() {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &coord, Some(4));
            let source_cancel = CancelToken::never();
            let inner = make_inner_with_cancel(
                reader,
                lease,
                coord,
                EventBus::new(16),
                source_cancel.clone(),
            );
            let peer = make_peer(&inner, writer);
            let observed = Abr::cancel(&peer);

            assert!(!observed.is_cancelled());
            source_cancel.cancel();
            assert!(observed.is_cancelled());
        }

        #[kithara::test]
        fn cancelled_waiting_source_relinquishes_writer() {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let first_coord = make_coord();
            first_coord.set_total_bytes(Some(8));
            let (first_reader, first_lease, first_writer) =
                attach_pending(&store, &key, &first_coord, Some(4));
            let scope = CancelScope::new(None);
            let inner = make_inner_with_cancel(
                first_reader,
                first_lease,
                first_coord,
                EventBus::new(16),
                scope.token(),
            );
            let first_writer = first_writer.expect("first consumer is writer");
            assert!(matches!(
                first_writer.epoch().write_at(0, b"data", None),
                WriterOutcome::Current(Ok(()))
            ));
            let peer = make_peer(&inner, Some(first_writer));

            let follower_coord = make_coord();
            let (_reader, follower_lease, follower_writer) =
                attach_pending(&store, &key, &follower_coord, Some(4));
            assert!(follower_writer.is_none());
            let wake = Arc::new(CountingWake::default());
            let waker = Waker::from(Arc::clone(&wake));
            let mut cx = Context::from_waker(&waker);
            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));

            scope.cancel();
            assert_eq!(wake.count(), 1, "source cancellation must wake its peer");

            assert!(matches!(
                Peer::poll_next(&peer, &mut cx, 1),
                Poll::Ready(None)
            ));
            assert!(peer.writer.lock().is_none());
            assert!(follower_lease.try_take_writer().is_some());
        }

        #[kithara::test]
        fn cancelled_download_session_wakes_peer_and_prevents_reelection() {
            let store_scope = CancelScope::new(None);
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(store_scope.token())
                .build();
            let key = test_key(&store);
            let first_coord = make_coord();
            first_coord.set_total_bytes(Some(8));
            let (first_reader, first_lease, first_writer) =
                attach_pending(&store, &key, &first_coord, Some(4));
            let inner = make_inner(first_reader, first_lease, first_coord, EventBus::new(16));
            let first_writer = first_writer.expect("first consumer is writer");
            assert!(matches!(
                first_writer.epoch().write_at(0, b"data", None),
                WriterOutcome::Current(Ok(()))
            ));
            let peer = make_peer(&inner, Some(first_writer));

            let follower_coord = make_coord();
            let (_reader, follower_lease, follower_writer) =
                attach_pending(&store, &key, &follower_coord, Some(4));
            assert!(follower_writer.is_none());
            let wake = Arc::new(CountingWake::default());
            let waker = Waker::from(Arc::clone(&wake));
            let mut cx = Context::from_waker(&waker);
            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));

            store_scope.cancel();
            assert_eq!(wake.count(), 1, "session cancellation must wake its peer");

            assert!(matches!(
                Peer::poll_next(&peer, &mut cx, 1),
                Poll::Ready(None)
            ));
            assert!(peer.writer.lock().is_none());
            assert!(follower_lease.try_take_writer().is_none());
        }

        #[kithara::test]
        fn cancelled_active_session_does_not_start_another_fetch() {
            let store_scope = CancelScope::new(None);
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(store_scope.token())
                .build();
            let key = test_key(&store);
            let first_coord = make_coord();
            let (first_reader, first_lease, first_writer) =
                attach_pending(&store, &key, &first_coord, Some(4));
            let inner = make_inner(first_reader, first_lease, first_coord, EventBus::new(16));
            let first_writer = first_writer.expect("first consumer is writer");
            let epoch = first_writer.epoch();
            let peer = make_peer(&inner, Some(first_writer));

            let follower_coord = make_coord();
            let (_reader, follower_lease, follower_writer) =
                attach_pending(&store, &key, &follower_coord, Some(4));
            assert!(follower_writer.is_none());
            let mut cx = Context::from_waker(Waker::noop());
            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("missing bytes must start the first fetch");
            };
            drop(fetches);

            store_scope.cancel();
            inner.complete_fetch(
                &epoch,
                completion(0, 0, Some(4), Some(&NetError::Cancelled)),
            );
            *peer.transfer.current.lock() = None;

            assert!(matches!(
                Peer::poll_next(&peer, &mut cx, 1),
                Poll::Ready(None)
            ));
            assert!(peer.writer.lock().is_none());
            assert!(follower_lease.try_take_writer().is_none());
        }

        #[kithara::test]
        fn writer_drop_promotes_follower_with_same_partial_bytes() {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let first_coord = make_coord();
            let (first_reader, first_lease, first_writer) =
                attach_pending(&store, &key, &first_coord, None);
            let first_writer = first_writer.expect("first writer");
            let first_epoch = first_writer.epoch();
            assert!(matches!(
                first_epoch.write_at(0, b"old", None),
                WriterOutcome::Current(Ok(()))
            ));
            let _first_inner =
                make_inner(first_reader, first_lease, first_coord, EventBus::new(16));

            let follower_coord = make_coord();
            let (follower_reader, follower_lease, follower_writer) =
                attach_pending(&store, &key, &follower_coord, None);
            assert!(follower_writer.is_none());
            let follower = make_inner(
                follower_reader,
                follower_lease,
                Arc::clone(&follower_coord),
                EventBus::new(16),
            );

            drop(first_writer);
            let promoted = follower
                .resource_lease
                .as_ref()
                .and_then(ResourceLease::try_take_writer)
                .expect("follower promotion");
            let promoted_epoch = promoted.epoch();
            assert!(matches!(
                first_epoch.write_at(0, b"bad", None),
                WriterOutcome::Stale
            ));
            assert!(matches!(
                promoted_epoch.write_at(3, b"new", None),
                WriterOutcome::Current(Ok(()))
            ));
            follower_coord.set_total_bytes(Some(6));
            follower.finalize_fetch(&promoted_epoch, completion(3, 3, None, None));

            assert_ready_bytes(&store, &key, b"oldnew");
            drop(promoted);
        }

        #[kithara::test]
        fn late_cancelled_epoch_cannot_poison_successor() {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let first_coord = make_coord();
            let (first_reader, first_lease, first_writer) =
                attach_pending(&store, &key, &first_coord, None);
            let first_writer = first_writer.expect("first writer");
            let first_epoch = first_writer.epoch();
            assert!(matches!(
                first_epoch.write_at(0, b"old", None),
                WriterOutcome::Current(Ok(()))
            ));
            let first_bus = EventBus::new(16);
            let mut first_events = first_bus.subscribe::<FileEvent>();
            let first = make_inner(first_reader, first_lease, first_coord, first_bus);

            let successor_coord = make_coord();
            let (successor_reader, successor_lease, successor_writer) =
                attach_pending(&store, &key, &successor_coord, None);
            assert!(successor_writer.is_none());
            let successor_bus = EventBus::new(16);
            let mut successor_events = successor_bus.subscribe();
            let successor = make_inner(
                successor_reader,
                successor_lease,
                Arc::clone(&successor_coord),
                successor_bus,
            );

            first.finalize_fetch(
                &first_epoch,
                completion(0, 3, None, Some(&NetError::Cancelled)),
            );
            assert!(!first_writer.is_current());
            let successor_writer = successor
                .resource_lease
                .as_ref()
                .and_then(ResourceLease::try_take_writer)
                .expect("successor promotion");
            let successor_epoch = successor_writer.epoch();

            first.finalize_fetch(
                &first_epoch,
                completion(0, 3, None, Some(&NetError::Cancelled)),
            );
            assert!(first_events.try_recv().is_err());
            assert!(matches!(
                successor_epoch.write_at(3, b"new", None),
                WriterOutcome::Current(Ok(()))
            ));
            successor_coord.set_total_bytes(Some(6));
            successor.finalize_fetch(&successor_epoch, completion(3, 3, None, None));
            assert_ready_bytes(&store, &key, b"oldnew");

            while let Ok(event) = successor_events.try_recv() {
                assert!(!matches!(event.event, FileEvent::Error { .. }));
            }
            drop(successor_writer);
            drop(first_writer);
        }

        #[kithara::test]
        fn dropping_last_file_source_clears_active_session_synchronously() {
            let store = AssetStore::builder(pools())
                .backend(StorageBackend::Memory)
                .cancel(CancelToken::never())
                .build();
            let key = test_key(&store);
            let coord = make_coord();
            let (reader, lease, writer) = attach_pending(&store, &key, &coord, None);
            let inner = make_inner(reader, lease, Arc::clone(&coord), EventBus::new(16));
            let peer = make_peer(&inner, writer);
            inner.arm_reader_waker();
            let source = FileSource::with_inner(Arc::clone(&inner), coord);

            drop(inner);
            drop(source);

            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Missing
            ));
            assert!(peer.inner.upgrade().is_none());
            let successor_coord = make_coord();
            assert!(matches!(
                successor_coord.attach(&store, &key, None, None),
                Ok(AcquisitionResult::Pending(_))
            ));
        }
    }

    mod seek {
        use super::*;
        use crate::coord::FileCoord;

        fn serve_ranges(coord: &FileCoord) {
            const FILE_LEN: u64 = 4096;

            coord.set_total_bytes(Some(FILE_LEN));
            coord.note_accepts_ranges();
        }

        #[kithara::test]
        fn prefix_backfill_preserves_cached_playback_coverage() {
            use kithara_stream::Source;

            const TAIL_START: u64 = 3072;

            let (_store, _key, inner, writer) = fresh_session(None);
            inner.arm_reader_waker();
            serve_ranges(&inner.source.coord);
            inner
                .source
                .coord
                .playhead_write()
                .set_duration(Some(Duration::from_secs(4096)));
            let source =
                FileSource::with_inner(Arc::clone(&inner), Arc::clone(&inner.source.coord));
            source.set_position(TAIL_START);
            let fetch = FetchWriter {
                cancel: inner.source.cancel.child(),
                epoch: writer.epoch(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(TAIL_START),
            };
            fetch.write(&[0; 1024]).expect("tail lands");
            assert_eq!(source.playhead_read().cached(), Duration::from_secs(4096));
            fetch.offset.store(0, Ordering::Release);
            fetch.write(&[0; 128]).expect("prefix backfill lands");
            assert_eq!(source.playhead_read().cached(), Duration::from_secs(4096));
            source.set_position(1024);
            assert_eq!(source.playhead_read().cached(), Duration::from_secs(1024));
        }

        #[kithara::test(native, timeout(Long))]
        fn concurrent_seek_and_download_refresh_do_not_publish_stale_coverage() {
            use kithara_stream::Source;

            let (_store, _key, inner, writer) = fresh_session(None);
            inner.arm_reader_waker();
            serve_ranges(&inner.source.coord);
            inner
                .source
                .coord
                .playhead_write()
                .set_duration(Some(Duration::from_secs(4096)));
            let fetch = FetchWriter {
                cancel: inner.source.cancel.child(),
                epoch: writer.epoch(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(0),
            };
            fetch.write(&[0; 1024]).expect("prefix lands");
            fetch.offset.store(3072, Ordering::Release);
            fetch.write(&[0; 1024]).expect("tail lands");

            let source =
                FileSource::with_inner(Arc::clone(&inner), Arc::clone(&inner.source.coord));
            source.set_position(3072);
            assert_eq!(source.playhead_read().cached(), Duration::from_secs(4096));

            let captured = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let publisher = thread::spawn({
                let inner = Arc::clone(&inner);
                let captured = Arc::clone(&captured);
                let release = Arc::clone(&release);
                let mut pass = 0_u8;
                move || {
                    let len = inner.declared_total_bytes().expect("file length");
                    inner.source.coord.publish_cached(len, |cursor, total| {
                        let end = inner
                            .asset
                            .reader
                            .next_gap(cursor, total)
                            .map_or(total, |gap| gap.start);
                        if pass == 0 {
                            pass += 1;
                            assert_eq!(cursor, 3072);
                            assert_eq!(end, 4096);
                            captured.wait();
                            release.wait();
                        }
                        end
                    });
                }
            });

            captured.wait();
            source.set_position(0);
            release.wait();
            publisher.join().expect("publisher must finish cleanly");

            assert_eq!(
                source.playhead_read().cached(),
                Duration::from_secs(1024),
                "stale 3072..4096 sample must not overwrite the 0..1024 backward-seek span"
            );
        }

        #[kithara::test(native, timeout(Long))]
        fn concurrent_download_write_during_seek_refresh_is_not_lost() {
            use kithara_stream::Source;

            let (_store, _key, inner, writer) = fresh_session(None);
            inner.arm_reader_waker();
            serve_ranges(&inner.source.coord);
            inner
                .source
                .coord
                .playhead_write()
                .set_duration(Some(Duration::from_secs(4096)));
            let fetch = FetchWriter {
                cancel: inner.source.cancel.child(),
                epoch: writer.epoch(),
                inner: Arc::downgrade(&inner),
                mode: OnceLock::new(),
                offset: AtomicU64::new(0),
            };
            fetch.write(&[0; 1024]).expect("prefix lands");
            fetch.offset.store(3072, Ordering::Release);
            fetch.write(&[0; 1024]).expect("tail lands");

            let source =
                FileSource::with_inner(Arc::clone(&inner), Arc::clone(&inner.source.coord));
            source.set_position(0);
            assert_eq!(source.playhead_read().cached(), Duration::from_secs(1024));

            let captured = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let publisher = thread::spawn({
                let inner = Arc::clone(&inner);
                let captured = Arc::clone(&captured);
                let release = Arc::clone(&release);
                let mut pass = 0_u8;
                move || {
                    let len = inner.declared_total_bytes().expect("file length");
                    inner.source.coord.publish_cached(len, |cursor, total| {
                        let end = inner
                            .asset
                            .reader
                            .next_gap(cursor, total)
                            .map_or(total, |gap| gap.start);
                        if pass == 0 {
                            pass += 1;
                            assert_eq!(cursor, 0);
                            assert_eq!(end, 1024);
                            captured.wait();
                            release.wait();
                        }
                        end
                    });
                }
            });

            captured.wait();
            fetch.offset.store(1024, Ordering::Release);
            fetch.write(&[0; 2048]).expect("middle gap lands");
            release.wait();
            publisher.join().expect("publisher must finish cleanly");

            assert_eq!(
                source.playhead_read().cached(),
                Duration::from_secs(4096),
                "stale 0..1024 sample must not hide newly landed 1024..3072 bytes"
            );
        }

        #[kithara::test]
        #[case::backward(3072, 1024)]
        #[case::past_bounded_span(0, 3072)]
        fn an_uncached_seek_outside_the_fetch_cancels_it(#[case] start: u64, #[case] target: u64) {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            let peer = FilePeer::new(&inner, Some(writer));
            let cancel = inner.source.cancel.child();
            *peer.transfer.current.lock() = Some(Inflight {
                cancel: cancel.clone(),
                replay: false,
                start,
                end_exclusive: Some(start + 512),
            });
            inner.source.coord.set_position(target);
            assert!(peer.park_on_running_fetch(&inner));
            assert!(cancel.is_cancelled());
        }

        #[kithara::test]
        #[case::backward(1024)]
        #[case::same_cursor(3072)]
        fn uncached_read_demand_wakes_the_peer_without_a_new_watermark(#[case] target: u64) {
            use kithara_stream::Source;

            let (_store, _key, inner, _writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            inner.source.coord.set_read_pos(3072);
            let lease = inner.resource_lease.as_ref().expect("lease");
            lease.request_until(4096);
            let wake = Arc::new(CountingWake::default());
            lease.register_peer_waker(&Waker::from(Arc::clone(&wake)));
            let mut source =
                FileSource::with_inner(Arc::clone(&inner), Arc::clone(&inner.source.coord));
            source.set_position(target);
            assert!(
                source
                    .wait_range(target..target + 16, Some(Duration::ZERO), None)
                    .is_err()
            );
            assert!(wake.count() > 0);
            assert_eq!(inner.source.coord.read_pos(), target);
        }

        #[kithara::test(timeout(Long))]
        #[case::probe(Some(Duration::ZERO))]
        #[case::blocking(None)]
        fn a_readable_prefix_keeps_its_full_forward_demand(#[case] timeout: Option<Duration>) {
            use kithara_stream::{ReadOutcome, Source, WaitOutcome};

            let (_store, _key, inner, writer) = fresh_session(Some(0));
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(1000, b"abc", None),
                WriterOutcome::Current(Ok(()))
            ));
            let mut source =
                FileSource::with_inner(Arc::clone(&inner), Arc::clone(&inner.source.coord));
            source.set_position(1000);

            assert_eq!(
                source
                    .wait_range(1000..4096, timeout, None)
                    .expect("readable prefix"),
                WaitOutcome::Ready
            );
            assert_eq!(
                source.phase_at(1000..4096),
                kithara_stream::SourcePhase::Waiting
            );
            assert_eq!(inner.source.coord.read_pos(), 1000);
            let mut bytes = [0xaa; 4096 - 1000];
            let ReadOutcome::Bytes(count) = source.read_at(1000, &mut bytes).expect("prefix read")
            else {
                panic!("the prefix must be readable");
            };
            assert_eq!(count.get(), 3);
            assert_eq!(&bytes[..3], b"abc");
            assert!(bytes[3..].iter().all(|byte| *byte == 0xaa));

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("the requested tail must remain demanded");
            };
            assert_eq!(plan.start, 1003);
            assert_eq!(plan.end_exclusive, Some(4096));
        }

        #[kithara::test]
        fn a_forward_seek_fetches_from_the_new_cursor() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.source.coord.set_position(3072);

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("a resource missing bytes under the cursor must fetch");
            };

            assert_eq!(plan.start, 3072);
        }

        #[kithara::test]
        fn a_cursor_with_no_gap_ahead_backfills_the_skipped_span() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(3072, &[0u8; 1024], None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.source.coord.set_position(3072);

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("a resource missing its head must fetch");
            };

            assert_eq!(plan.start, 0);
        }

        #[kithara::test]
        fn a_seek_past_the_download_cursor_cancels_the_running_fetch() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing every byte must start a fetch");
            };
            let running = fetches[0]
                .cancel()
                .expect("a peer fetch carries its own cancel")
                .clone();

            inner.source.coord.set_position(3072);

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            assert!(running.is_cancelled());
        }

        #[kithara::test]
        fn a_seek_without_range_support_keeps_the_sequential_fetch() {
            let (_store, _key, inner, writer) = fresh_session(None);
            inner.source.coord.set_total_bytes(Some(4096));
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing every byte must start a fetch");
            };
            let running = fetches[0]
                .cancel()
                .expect("a peer fetch carries its own cancel")
                .clone();

            inner.source.coord.set_position(3072);

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            assert!(!running.is_cancelled());
        }

        #[kithara::test]
        #[case::range_origin(true, 3072)]
        #[case::unproven_origin(false, 0)]
        fn a_cursor_uses_ranges_only_after_support_is_confirmed(
            #[case] serves_ranges: bool,
            #[case] expected_start: u64,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            inner.source.coord.set_total_bytes(Some(4096));
            if serves_ranges {
                inner.source.coord.note_accepts_ranges();
            }
            assert!(matches!(
                writer.epoch().write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.source.coord.set_position(3072);

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("a resource missing bytes must fetch");
            };

            assert_eq!(plan.start, expected_start);
            assert_eq!(plan.end_exclusive, Some(4096));
        }

        #[kithara::test]
        fn a_settled_fetch_wakes_the_parked_peer() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            let peer = FilePeer::new(&inner, Some(writer));
            let wake = Arc::new(CountingWake::default());
            let waker = Waker::from(Arc::clone(&wake));
            let mut cx = Context::from_waker(&waker);

            let Poll::Ready(Some(mut fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing every byte must start a fetch");
            };
            let on_complete = fetches
                .remove(0)
                .take_on_complete()
                .expect("completion callback");

            inner.source.coord.set_position(3072);
            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            let parked = wake.count();

            on_complete(0, None, Some(&NetError::Cancelled));

            assert!(wake.count() > parked);
        }

        #[kithara::test]
        fn a_reader_consuming_landed_bytes_does_not_cancel_the_fetch() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            let epoch = writer.epoch();
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing every byte must start a fetch");
            };
            let running = fetches[0]
                .cancel()
                .expect("a peer fetch carries its own cancel")
                .clone();

            assert!(matches!(
                epoch.write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));
            inner.source.coord.set_position(256);

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            assert!(!running.is_cancelled());
        }

        #[kithara::test]
        fn a_writer_with_nothing_left_to_fetch_commits() {
            let (store, key, inner, writer) = fresh_session(None);
            inner.source.coord.set_total_bytes(Some(4));
            assert!(matches!(
                writer.epoch().write_at(0, b"done", None),
                WriterOutcome::Current(Ok(()))
            ));

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            assert!(matches!(peer.next_action(&inner, lease), PeerAction::Done));
            assert_ready_bytes(&store, &key, b"done");
        }

        #[kithara::test]
        fn a_plan_bounded_by_demand_does_not_commit_a_partial_resource() {
            let (store, key, inner, writer) = fresh_session(Some(512));
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            assert!(matches!(
                peer.next_action(&inner, lease),
                PeerAction::Pending
            ));
            assert!(matches!(
                store.resource_state(&key).expect("resource state"),
                AssetResourceState::Active
            ));
        }

        #[kithara::test]
        fn a_backfill_fetch_survives_a_cursor_ahead_of_it() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(3072, &[0u8; 1024], None),
                WriterOutcome::Current(Ok(()))
            ));
            inner.source.coord.set_position(3072);

            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing its head must fetch");
            };
            let backfill = fetches[0]
                .cancel()
                .expect("a peer fetch carries its own cancel")
                .clone();

            inner.source.coord.set_position(4096);

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            assert!(!backfill.is_cancelled());
        }

        #[kithara::test]
        #[case::range_capable(true, 512, Some(RangeSpec::new(512, None)))]
        #[case::without_ranges(false, 0, None)]
        fn unknown_length_interrupted_response_resumes_from_cached_frontier(
            #[case] accepts_ranges: bool,
            #[case] expected_start: u64,
            #[case] expected_range: Option<RangeSpec>,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(mut fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("initial fetch must start");
            };
            let mut initial = fetches.remove(0);
            let mut headers = Headers::default();
            if accepts_ranges {
                headers.insert("accept-ranges", "bytes");
            }
            initial.take_on_response().expect("on_response callback")(&headers);
            let mut write = initial.take_writer().expect("writer callback");
            write(&[7_u8; 512]).expect("write partial chunked body");
            initial.take_on_complete().expect("on_complete callback")(
                512,
                Some(&headers),
                Some(&NetError::Cancelled),
            );

            assert_eq!(inner.source.coord.total_bytes(), None);
            let lease = inner.resource_lease.as_ref().expect("session lease");
            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("interrupted chunked fetch must schedule recovery");
            };
            assert_eq!(plan.start, expected_start);
            assert_eq!(plan.end_exclusive, None);
            assert_eq!(fetch_range(plan.start, plan.end_exclusive), expected_range);
        }

        #[kithara::test]
        fn an_errored_unknown_length_drop_fails_instead_of_rescheduling() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(mut fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("initial fetch must start");
            };
            let mut initial = fetches.remove(0);
            let headers = Headers::default();
            initial.take_on_response().expect("on_response callback")(&headers);
            let mut write = initial.take_writer().expect("writer callback");
            write(&[7_u8; 512]).expect("write partial chunked body");
            initial.take_on_complete().expect("on_complete callback")(
                512,
                Some(&headers),
                Some(&NetError::Timeout),
            );

            let lease = inner.resource_lease.as_ref().expect("session lease");
            assert!(matches!(
                inner.asset.reader.status(),
                ResourceStatus::Failed(_)
            ));
            assert!(matches!(peer.next_action(&inner, lease), PeerAction::Done));
        }

        #[kithara::test]
        #[case::range_origin(true, 512)]
        #[case::unproven_origin(false, 0)]
        fn a_cursor_does_not_steer_before_the_extent_is_known(
            #[case] serves_ranges: bool,
            #[case] expected_start: u64,
        ) {
            let (_store, _key, inner, writer) = fresh_session(None);
            if serves_ranges {
                inner.source.coord.note_accepts_ranges();
            }
            assert!(matches!(
                writer.epoch().write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.source.coord.set_position(3072);

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("a resource of unknown extent must fetch");
            };

            assert_eq!(plan.start, expected_start);
        }

        #[kithara::test]
        fn a_cursor_past_the_known_extent_does_not_steer() {
            let (_store, _key, inner, writer) = fresh_session(None);
            serve_ranges(&inner.source.coord);
            assert!(matches!(
                writer.epoch().write_at(0, &[0u8; 512], None),
                WriterOutcome::Current(Ok(()))
            ));

            inner.source.coord.set_position(9000);

            let peer = make_peer(&inner, Some(writer));
            let lease = inner.resource_lease.as_ref().expect("session lease");

            let PeerAction::Fetch(plan) = peer.next_action(&inner, lease) else {
                panic!("a resource missing bytes must fetch");
            };

            assert_eq!(plan.start, 512);
        }

        #[kithara::test]
        fn a_fetch_of_unknown_extent_survives_a_seek() {
            let (_store, _key, inner, writer) = fresh_session(None);
            let peer = FilePeer::new(&inner, Some(writer));
            let mut cx = Context::from_waker(Waker::noop());

            let Poll::Ready(Some(fetches)) = Peer::poll_next(&peer, &mut cx, 1) else {
                panic!("a resource missing every byte must start a fetch");
            };
            let head = fetches[0]
                .cancel()
                .expect("a peer fetch carries its own cancel")
                .clone();

            inner.source.coord.set_position(3072);

            assert!(matches!(Peer::poll_next(&peer, &mut cx, 1), Poll::Pending));
            assert!(!head.is_cancelled());
        }
    }

    use fixtures::{
        CountingWake, assert_ready_bytes, attach_pending, completion, fresh_session, make_coord,
        make_inner, make_inner_with_cancel, make_peer, replay_full_body, session_with_tail,
        test_key,
    };
}
