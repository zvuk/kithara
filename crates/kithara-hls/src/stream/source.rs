#![forbid(unsafe_code)]

use std::ops::Range;

use delegate::delegate;
use kithara_assets::EvictionSubscription;
use kithara_bufpool::HasPool;
use kithara_download::PeerHandle;
use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::Duration};
use kithara_storage::WaitOutcome;
use kithara_stream::{
    Activity, ActivityWriter, BoxedEventSink, ByteMap, DeferredWake, MediaInfo, PlayheadRead,
    PlayheadWrite, ReadOutcome, Source, SourcePhase, SourceProbe, StreamResult,
};

use super::coord::{HlsCoord, HlsProbe};
use crate::{event::HlsEvents, peer::HlsPeer, reader::HlsReaderEventSink};

/// HLS source: thin façade over [`HlsCoord`].
///
/// Owns the per-track event bus and the bound peer handle / wake. Every `Source` trait method that
/// touches segments, byte ranges, or timeline state is forwarded to `HlsCoord` via `delegate!` —
/// coord is the single owner of the active-variant atomic, the cross-variant history, and the asset
/// store. `HlsSource` keeps only what coord legitimately should not know about: the
/// [`EventBus`](kithara_events::EventBus) (for [`HlsReaderEventSink`]) and the [`HlsPeer`] handle
/// (for teardown on drop and for the ABR handle the audio FSM consumes).
pub struct HlsSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    coord: Arc<HlsCoord<S>>,
    /// Deferred HLS event sink shared with the reader hooks and fence-ack path.
    /// [`HlsReaderEventSink`] in [`Source::take_reader_event_sink`] so
    /// the decoder's per-seek / per-chunk signals reach test subscribers
    /// as `HlsEvent::ReaderSeek` / `HlsEvent::ReadProgress`.
    emit: Arc<HlsEvents>,
    stream_scope: CancelScope,
    hls_peer: Option<Arc<HlsPeer<S>>>,
    /// Eviction-subscription guard. Dropping it deregisters this stream's
    /// eviction routing entry from the store (shared or private).
    invalidation_guard: Option<EvictionSubscription>,
    peer_handle: Option<PeerHandle>,
    /// Reader→peer wake handle. Cloned from the owning [`HlsPeer`] once it is
    /// bound via [`Self::set_hls_peer`], and returned by [`Source::peer_wake`]
    /// so the reader drivers (`Stream::probe_read` / `read` / `prime_seek_range`
    /// and the audio FSM) can arm or notify the peer themselves.
    peer_wake: Option<Arc<DeferredWake>>,
}

impl<S> HlsSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) const fn new(
        coord: Arc<HlsCoord<S>>,
        emit: Arc<HlsEvents>,
        stream_scope: CancelScope,
    ) -> Self {
        Self {
            coord,
            stream_scope,
            emit,
            hls_peer: None,
            peer_handle: None,
            peer_wake: None,
            invalidation_guard: None,
        }
    }

    pub(crate) fn set_hls_peer(&mut self, peer: Arc<HlsPeer<S>>) {
        self.peer_wake = Some(peer.reader_wake());
        self.hls_peer = Some(peer);
    }

    /// Pin the eviction-subscription deregistration guard to this
    /// source's lifetime.
    pub(crate) fn set_invalidation_guard(&mut self, guard: EvictionSubscription) {
        self.invalidation_guard = Some(guard);
    }

    pub(crate) fn set_peer_handle(&mut self, handle: PeerHandle) {
        self.peer_handle = Some(handle);
    }
}

impl<S> Drop for HlsSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.stream_scope.cancel();
        if let Some(ref peer) = self.hls_peer {
            peer.teardown();
        }
    }
}

impl<S> Source for HlsSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn cancel_token(&self) -> Option<CancelToken> {
        Some(self.stream_scope.token())
    }

    fn abr_handle(&self) -> Option<kithara_abr::AbrHandle> {
        self.peer_handle.as_ref().map(|h| h.abr().clone())
    }

    /// The reader consumed `n` bytes. `dispatch` anchors the look-ahead window
    /// on the live cursor, so consumption is what makes its decision stale —
    /// and therefore what must re-open it. `take_prefetch_resume` reports the
    /// cursor crossing the byte `dispatch` itself named when it turned a
    /// segment away, so the wake fires once per deferred segment rather than
    /// once per read. Without it the decision taken at the old cursor stands
    /// until the reader hits a missing range, and a bounded look-ahead never
    /// refills *ahead* of playback — it only refills after playback starved.
    ///
    /// Armed, not notified: `advance` runs on the forbid-blocking produce core
    /// (`Stream::probe_read`), so the cross-thread `notify_one` belongs to the
    /// scheduler shell, which flushes this same handle once per pass.
    fn advance(&self, n: u64) {
        self.coord.advance(n);
        if self.coord.take_prefetch_resume()
            && let Some(ref wake) = self.peer_wake
        {
            wake.arm();
        }
    }

    fn byte_map(&self) -> Option<Arc<dyn ByteMap>> {
        Some(Arc::clone(&self.coord) as Arc<dyn ByteMap>)
    }

    fn peer_wake(&self) -> Option<Arc<DeferredWake>> {
        self.peer_wake.clone()
    }

    fn probe(&self) -> Arc<dyn SourceProbe> {
        Arc::new(HlsProbe::new(Arc::clone(&self.coord)))
    }

    fn take_reader_event_sink(&mut self) -> Option<BoxedEventSink> {
        let sink = HlsReaderEventSink::new(Arc::clone(&self.emit), Arc::clone(&self.coord));
        Some(Box::new(sink))
    }

    fn variant_control(&self) -> Option<Arc<dyn kithara_stream::VariantControl>> {
        Some(Arc::clone(&self.coord) as Arc<dyn kithara_stream::VariantControl>)
    }

    delegate! {
        to self.coord {
            fn len(&self) -> Option<u64>;
            fn position(&self) -> u64;
            fn set_position(&self, pos: u64);
            fn phase_at(&self, range: Range<u64>) -> SourcePhase;
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome>;
            fn wait_range(
                &mut self,
                range: Range<u64>,
                timeout: Option<Duration>,
                cancel: Option<&kithara_stream::ReaderControl>,
            ) -> StreamResult<WaitOutcome>;
            fn activity(&self) -> Activity;
            fn take_activity_writer(&mut self) -> Option<ActivityWriter>;
            #[expr(Some($))]
            fn media_info(&self) -> Option<MediaInfo>;
            fn playhead_read(&self) -> Arc<dyn PlayheadRead>;
            fn playhead_write(&self) -> Arc<dyn PlayheadWrite>;
            fn set_worker_wake(&self, wake: Arc<dyn kithara_stream::WorkerWake>);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use kithara_abr::{Abr, AbrController, AbrMock, AbrMode, AbrSettings, AbrState, VariantIndex};
    use kithara_assets::{AssetResource, AssetSource, AssetStore, StorageBackend};
    use kithara_events::EventBus;
    use kithara_platform::{
        CancelToken,
        sync::{Mutex, ThreadGate},
        time::Duration as PlatformDuration,
    };
    use kithara_stream::{ActivityWriter, AudioCodec, ContainerFormat, PlayheadState};
    use kithara_test_utils::kithara;
    use unimock::{MockFn, Unimock, matching};

    use super::*;
    use crate::{
        config::HlsConfig,
        peer::HlsPeer,
        playlist::{PlaylistState, SegmentState, VariantState},
        segment::{MediaSegment, Segment, SegmentContent, SegmentSize, SegmentSlotState},
        signal::SizeSignal,
        stream::HlsCoordEnv,
        variant::{DispatchTokens, HlsVariant, PlanCtx, VariantParts},
    };

    type TestHlsCoord = HlsCoord<crate::test_pools::TestPools>;
    type TestHlsSource = HlsSource<crate::test_pools::TestPools>;
    type TestHlsVariant = HlsVariant<crate::test_pools::TestPools>;
    type TestPlanCtx = PlanCtx<crate::test_pools::TestPools>;

    /// One HLS track of equal-sized segments behind a real `HlsSource`, with the
    /// peer wake the source arms exposed so a test can observe it.
    struct Fixture {
        variant: Arc<TestHlsVariant>,
        wake: Arc<DeferredWake>,
        cancel: CancelToken,
        source: TestHlsSource,
        ctx: TestPlanCtx,
    }

    impl Fixture {
        const SEGMENT_BYTES: u64 = 100;
        const SEGMENT_COUNT: u32 = 4;

        fn coord(bus: &EventBus, ctx: &TestPlanCtx, cancel: CancelToken) -> Arc<TestHlsCoord> {
            let playlist = Self::playlist_state();
            let segments: Vec<Segment> = (0..Self::SEGMENT_COUNT)
                .map(|idx| {
                    Segment::Media(MediaSegment {
                        url: Self::segment_url(idx),
                        resource_id: ctx
                            .scope
                            .key(&AssetResource::Url(Self::segment_url(idx)))
                            .expect("segment key"),
                        state: SegmentSlotState::missing(),
                        size: SegmentSize::seed(Self::SEGMENT_BYTES),
                        content: SegmentContent::Plain,
                        decode_time: PlatformDuration::from_secs(u64::from(idx) * 2),
                        duration: PlatformDuration::from_secs(2),
                    })
                })
                .collect();
            let variant = VariantParts {
                segments,
                init: None,
                codec: playlist.variant_codec(0),
                container: playlist.variant_container(0),
            }
            .into_variant(0, ctx, crate::variant::PlaylistTail::Complete);
            let state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
            let peer: Arc<dyn Abr> = Arc::new(Unimock::new((
                AbrMock::cancel
                    .each_call(matching!())
                    .returns(cancel.clone()),
                AbrMock::state
                    .each_call(matching!())
                    .returns(Some(Arc::clone(&state))),
            )));
            let settings = AbrSettings::builder().cancel(cancel.clone()).build();
            let controller = AbrController::new(settings);
            let handle = controller.register(&peer);
            Arc::new(HlsCoord::new(
                HlsCoordEnv {
                    lane: ctx.lane.clone(),
                    cancel,
                    scope: ctx.scope.clone(),
                    config: Arc::clone(&ctx.config),
                    look_ahead_segments: ctx.look_ahead_segments,
                    emit: Arc::new(HlsEvents::new(bus.clone(), 8)),
                    signal: ctx.signal.clone(),
                },
                Arc::new(PlayheadState::new()),
                ActivityWriter::new(),
                handle,
                state,
                Arc::from(vec![variant]),
            ))
        }

        fn plan_ctx(bus: &EventBus, look_ahead_bytes: u64, cancel: &CancelToken) -> TestPlanCtx {
            let store = Arc::new(
                AssetStore::builder(crate::test_pools::pools())
                    .backend(StorageBackend::Memory)
                    .cancel(cancel.clone())
                    .build(),
            );
            PlanCtx {
                lane: kithara_platform::SerialLane::default(),
                bus: bus.clone(),
                scope: store
                    .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                        url: "https://example.com/master.m3u8"
                            .parse()
                            .expect("master url"),
                        discriminator: Some("source-test".to_owned()),
                    })
                    .expect("source asset scope"),
                look_ahead_segments: None,
                signal: SizeSignal::new(
                    Arc::new(kithara_platform::sync::CondvarGate::default()),
                    Arc::new(OnceLock::new()),
                ),
                config: Arc::new(
                    HlsConfig::for_url("https://example.com/master.m3u8".parse().expect("url"))
                        .downloader(crate::test_downloader::downloader(
                            kithara_platform::CancelToken::never(),
                        ))
                        .store((*store).clone())
                        .pools(crate::test_pools::pools())
                        .download_batch_size(8)
                        .look_ahead_bytes(look_ahead_bytes)
                        .build(),
                ),
            }
        }

        fn playlist_state() -> Arc<PlaylistState> {
            Arc::new(PlaylistState::new(vec![VariantState {
                has_end_list: true,
                codec: Some(AudioCodec::AacLc),
                container: Some(ContainerFormat::Fmp4),
                init_url: None,
                segments: (0..Self::SEGMENT_COUNT)
                    .map(|idx| SegmentState {
                        url: Self::segment_url(idx),
                        duration: PlatformDuration::from_secs(2),
                        byte_range_len: Some(Self::SEGMENT_BYTES),
                    })
                    .collect(),
            }]))
        }

        fn segment_url(idx: u32) -> url::Url {
            format!("https://example.com/seg{idx}.m4s")
                .parse()
                .expect("segment url")
        }

        fn with_look_ahead(look_ahead_bytes: u64) -> Self {
            let bus = EventBus::new(8);
            let cancel = CancelToken::never();
            let ctx = Self::plan_ctx(&bus, look_ahead_bytes, &cancel);
            let coord = Self::coord(&bus, &ctx, cancel.clone());
            let variant = coord.active();
            let mut source = HlsSource::new(
                Arc::clone(&coord),
                Arc::new(HlsEvents::new(bus, 8)),
                CancelScope::new(Some(cancel.clone())),
            );
            let peer = Arc::new(HlsPeer::new(
                coord.activity(),
                AbrMode::Auto(Some(VariantIndex::new(0))),
                cancel.clone(),
            ));
            let wake = peer.reader_wake();
            source.set_hls_peer(peer);
            Self {
                variant,
                wake,
                cancel,
                source,
                ctx,
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::{
            future::{Future, poll_fn},
            task::{Context, Poll, Wake, Waker},
        };

        use kithara_platform::{
            sync::{
                WaitGate,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::{self, Instant},
            tokio::task,
        };
        use kithara_test_utils::test::usdt;

        use super::*;

        struct RetainedPeerWake {
            reader_advanced: Arc<DeferredWake>,
            reader_gate: Arc<ThreadGate>,
            measuring: AtomicBool,
            forwarded: AtomicUsize,
        }

        impl Wake for RetainedPeerWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                if !self.measuring.load(Ordering::Acquire) {
                    return;
                }
                match self.forwarded.fetch_add(1, Ordering::SeqCst) {
                    0 => self.reader_advanced.notify_now(),
                    1 => self.reader_gate.signal(),
                    _ => {}
                }
            }
        }

        #[kithara::test(tokio, native, timeout(Duration::from_secs(10)))]
        async fn teardown_releases_an_uncollected_acquisition_outside_tokio() {
            let trace = usdt::scope();
            let fixture = Fixture::with_look_ahead(Fixture::SEGMENT_BYTES);
            let peer = Arc::clone(fixture.source.hls_peer.as_ref().expect("bound peer"));
            let (_eviction_tx, eviction_rx) =
                kithara_platform::tokio::sync::mpsc::unbounded_channel();
            peer.activate(Arc::clone(&fixture.source.coord), eviction_rx, None);

            let gate = Arc::new(ThreadGate::default());
            let since = gate.current();
            let (entered, running) = kithara_platform::tokio::sync::oneshot::channel();
            drop(fixture.ctx.lane.spawn({
                let gate = Arc::clone(&gate);
                move || {
                    entered.send(()).expect("lane entered");
                    assert!(gate.wait_timeout(since, Duration::from_secs(5)));
                }
            }));
            running.await.expect("lane is gated");
            let poller = std::thread::spawn(move || {
                assert!(kithara_platform::tokio::runtime::Handle::try_current().is_err());
                kithara_download::Peer::poll_next(
                    peer.as_ref(),
                    &mut Context::from_waker(Waker::noop()),
                    1,
                )
            });
            assert!(
                task::spawn_sync(move || poller.join())
                    .await
                    .expect("poller joined")
                    .expect("off-runtime acquisition queued")
                    .is_pending()
            );
            gate.signal();
            let acquired = fixture.ctx.lane.spawn(|| ());
            acquired.await.expect("acquisition finished");
            drop(trace);
            let key = fixture
                .ctx
                .scope
                .key(&AssetResource::Url(Fixture::segment_url(0)))
                .expect("segment key");
            assert_eq!(
                fixture
                    .ctx
                    .config
                    .store
                    .resource_state(&key)
                    .expect("state"),
                kithara_assets::AssetResourceState::Active,
                "the uncollected command retains its writer"
            );
            let kithara_assets::AcquisitionResult::Joined(reader) = fixture
                .ctx
                .config
                .store
                .acquire_resource(&key, None)
                .expect("join the acquired writer")
            else {
                panic!("the uncollected acquisition must retain its writer");
            };
            assert!(
                poll_fn(|cx| {
                    let mut released = std::pin::pin!(reader.writer_released());
                    Poll::Ready(released.as_mut().poll(cx))
                })
                .await
                .is_pending()
            );

            let closer = std::thread::spawn(move || {
                assert!(kithara_platform::tokio::runtime::Handle::try_current().is_err());
                drop(fixture.source);
            });
            task::spawn_sync(move || closer.join())
                .await
                .expect("reader joined")
                .expect("source teardown must not require a current runtime");
            fixture
                .ctx
                .lane
                .spawn(|| ())
                .await
                .expect("cleanup submitted");
            assert!(
                poll_fn(|cx| {
                    let mut released = std::pin::pin!(reader.writer_released());
                    Poll::Ready(released.as_mut().poll(cx))
                })
                .await
                .is_ready(),
                "teardown must release the uncollected writer"
            );
        }

        #[kithara::test(tokio, native)]
        async fn peer_publishes_committed_cache_even_without_dispatch_capacity() {
            let fixture = Fixture::with_look_ahead(Fixture::SEGMENT_BYTES * 4);
            let peer = Arc::clone(fixture.source.hls_peer.as_ref().expect("fixture peer"));
            let (_eviction_tx, eviction_rx) =
                kithara_platform::tokio::sync::mpsc::unbounded_channel();
            peer.activate(Arc::clone(&fixture.source.coord), eviction_rx, None);
            let Some(commands) =
                poll_fn(|cx| kithara_download::Peer::poll_next(peer.as_ref(), cx, 4)).await
            else {
                panic!("expected all four segment fetches");
            };
            assert_eq!(commands.len(), 4);
            let playhead = fixture.source.playhead_read();
            assert_eq!(playhead.cached(), PlatformDuration::ZERO);

            let mut cx = Context::from_waker(Waker::noop());
            for (index, mut command) in commands.into_iter().enumerate() {
                command.take_writer().expect("streaming writer")(&[7; 100]).expect("segment bytes");
                command.take_on_complete().expect("segment completion")(100, None, None);
                assert!(kithara_download::Peer::poll_next(peer.as_ref(), &mut cx, 0).is_pending());
                assert_eq!(
                    playhead.cached(),
                    PlatformDuration::from_secs((index as u64 + 1) * 2)
                );
            }

            fixture
                .source
                .coord
                .seek_time_anchor(PlatformDuration::from_secs(6))
                .expect("forward seek");
            assert!(kithara_download::Peer::poll_next(peer.as_ref(), &mut cx, 0).is_pending());
            assert_eq!(playhead.cached(), PlatformDuration::from_secs(8));
            fixture
                .source
                .coord
                .seek_time_anchor(PlatformDuration::ZERO)
                .expect("backward seek");
            assert!(kithara_download::Peer::poll_next(peer.as_ref(), &mut cx, 0).is_pending());
            assert_eq!(playhead.cached(), PlatformDuration::from_secs(8));
        }

        #[kithara::test(tokio, native, timeout(Duration::from_secs(5)))]
        async fn peer_activation_needs_no_background_executor() {
            let fixture = Fixture::with_look_ahead(Fixture::SEGMENT_BYTES);
            let peer = Arc::clone(fixture.source.hls_peer.as_ref().expect("fixture peer"));
            let coord = Arc::clone(&fixture.source.coord);
            let activating = Arc::clone(&peer);
            let (_eviction_tx, eviction_rx) =
                kithara_platform::tokio::sync::mpsc::unbounded_channel();
            std::thread::spawn(move || activating.activate(coord, eviction_rx, None))
                .join()
                .expect("peer activation must not require a thread-local executor");

            let observer = Arc::new(RetainedPeerWake {
                reader_advanced: Arc::clone(&fixture.wake),
                reader_gate: Arc::new(ThreadGate::default()),
                measuring: AtomicBool::new(false),
                forwarded: AtomicUsize::new(0),
            });
            let waker = Waker::from(Arc::clone(&observer));
            let opening_commands =
                poll_fn(|cx| kithara_download::Peer::poll_next(peer.as_ref(), cx, 3)).await;
            assert!(
                opening_commands
                    .as_ref()
                    .is_some_and(|cmds| !cmds.is_empty())
            );
            assert!(
                kithara_download::Peer::poll_next(
                    peer.as_ref(),
                    &mut Context::from_waker(&waker),
                    0
                )
                .is_pending()
            );

            observer.measuring.store(true, Ordering::Release);
            fixture.wake.arm();
            assert_eq!(observer.forwarded.load(Ordering::SeqCst), 0);
            assert!(fixture.wake.flush());
            assert_eq!(observer.forwarded.load(Ordering::SeqCst), 2);
            assert!(!fixture.wake.flush());
        }

        #[kithara::test(tokio, native, flash(true), timeout(Duration::from_secs(10)))]
        async fn retained_reader_wake_precedes_an_unrelated_deadline() {
            let fixture = Fixture::with_look_ahead(Fixture::SEGMENT_BYTES);
            let peer = Arc::clone(
                fixture
                    .source
                    .hls_peer
                    .as_ref()
                    .expect("the fixture binds a peer"),
            );
            let (_eviction_tx, eviction_rx) =
                kithara_platform::tokio::sync::mpsc::unbounded_channel();
            peer.activate(Arc::clone(&fixture.source.coord), eviction_rx, None);

            let gate = Arc::new(ThreadGate::default());
            let forwarded = Arc::new(RetainedPeerWake {
                reader_advanced: Arc::clone(&fixture.wake),
                reader_gate: Arc::clone(&gate),
                measuring: AtomicBool::new(false),
                forwarded: AtomicUsize::new(0),
            });
            let waker = Waker::from(Arc::clone(&forwarded));
            let opening_commands =
                poll_fn(|cx| kithara_download::Peer::poll_next(peer.as_ref(), cx, 3)).await;
            assert!(
                opening_commands
                    .as_ref()
                    .is_some_and(|cmds| !cmds.is_empty()),
                "the registered peer must retain its active fetch claims through measurement"
            );
            assert!(
                kithara_download::Peer::poll_next(
                    peer.as_ref(),
                    &mut Context::from_waker(&waker),
                    0
                )
                .is_pending()
            );
            assert_eq!(forwarded.forwarded.load(Ordering::SeqCst), 0);

            let mut distant_timer = std::pin::pin!(time::sleep(Duration::from_secs(30)));
            let initial = poll_fn(|cx| Poll::Ready(distant_timer.as_mut().poll(cx))).await;
            assert!(initial.is_pending(), "the distant timer must be armed");

            let reader_budget = Duration::from_secs(3);
            let since = gate.current();
            let reader_gate = Arc::clone(&gate);
            let started = Instant::now();
            let reader =
                task::spawn_blocking(move || reader_gate.wait_timeout(since, reader_budget));
            forwarded.measuring.store(true, Ordering::Release);
            fixture.wake.notify_now();

            let signaled = reader.await.expect("the waiting reader must complete");
            let elapsed = started.elapsed();
            assert!(
                signaled,
                "both retained wakes must reach the reader before its backstop"
            );
            assert_eq!(forwarded.forwarded.load(Ordering::SeqCst), 2);
            if kithara_platform::flash::ambient_snapshot() {
                assert_eq!(
                    elapsed,
                    Duration::ZERO,
                    "forwarding retained work must not wait for a clock advance"
                );
            } else {
                assert!(
                    elapsed < reader_budget,
                    "retained work must precede the reader backstop"
                );
            }
            let remaining = poll_fn(|cx| Poll::Ready(distant_timer.as_mut().poll(cx))).await;
            assert!(
                remaining.is_pending(),
                "retained work must not consume the distant timer"
            );

            let quiescent = Instant::now();
            let pause = Duration::from_millis(1);
            time::sleep(pause).await;
            if kithara_platform::flash::ambient_snapshot() {
                assert_eq!(
                    quiescent.elapsed(),
                    pause,
                    "the forwarder must release its credit once no permit remains"
                );
            }
            assert_eq!(forwarded.forwarded.load(Ordering::SeqCst), 2);
            let remaining = poll_fn(|cx| Poll::Ready(distant_timer.as_mut().poll(cx))).await;
            assert!(
                remaining.is_pending(),
                "quiescence must not consume the distant timer"
            );
            forwarded.measuring.store(false, Ordering::Release);
            drop(opening_commands);
        }
    }

    /// The look-ahead window is anchored on the reader cursor, so the reader
    /// consuming bytes is the only thing that can make it stale - and therefore
    /// the only thing that can make it advance. Both halves of that contract are
    /// asserted here: a segment the window turned away becomes dispatchable once
    /// the cursor moves past the first one, and the cursor move itself wakes the
    /// peer, so the re-dispatch needs no external event (no seek, no ABR tick, no
    /// stalled fetch, and above all no timer).
    #[kithara::test(tokio)]
    async fn reader_consumption_advances_the_prefetch_window() {
        // One and a half segments: wide enough for segments 0 and 1 from the
        // stream start, narrow enough that segment 2 stays outside the window
        // until the reader drains the first one.
        let look_ahead = Fixture::SEGMENT_BYTES + Fixture::SEGMENT_BYTES / 2;
        let fixture = Fixture::with_look_ahead(look_ahead);
        let lookahead = Mutex::default();

        fixture.variant.rebuild(&fixture.ctx, 0);
        let opening = fixture.variant.dispatch_from(
            &fixture.ctx,
            8,
            || fixture.source.position(),
            None,
            true,
            DispatchTokens {
                metadata: fixture.cancel.clone(),
                fetch: fixture.cancel.clone(),
                lookahead: &lookahead,
            },
        );
        assert_eq!(
            opening.len(),
            2,
            "the window holds segments 0 and 1; segment 2 starts beyond the cap"
        );
        assert!(
            !fixture.wake.flush(),
            "no reader progress yet: nothing may have woken the peer"
        );

        fixture.source.advance(Fixture::SEGMENT_BYTES);

        assert!(
            fixture.wake.flush(),
            "the reader consumed a segment: that progress must wake the peer on its own"
        );
        let after_consumption = fixture.variant.dispatch_from(
            &fixture.ctx,
            8,
            || fixture.source.position(),
            None,
            true,
            DispatchTokens {
                metadata: fixture.cancel.clone(),
                fetch: fixture.cancel.clone(),
                lookahead: &lookahead,
            },
        );
        assert_eq!(
            after_consumption.len(),
            1,
            "the window slid with the cursor and now reaches segment 2"
        );
        assert_eq!(after_consumption[0].url(), &Fixture::segment_url(2));
    }
}
