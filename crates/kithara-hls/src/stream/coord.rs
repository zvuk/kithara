#![forbid(unsafe_code)]

use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
    task::Poll,
};

use delegate::delegate;
use kithara_abr::{AbrHandle, AbrState};
use kithara_assets::{AssetScope, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_platform::{
    CancelToken, SerialLane,
    sync::{Arc, Mutex},
    time::Duration,
};
use kithara_storage::WaitOutcome;
use kithara_stream::{
    Activity, ActivityWriter, ByteMap, CachedSpan, DeferredWake, MediaInfo, OpenedReader,
    PlayheadRead, PlayheadState, PlayheadWrite, ReadOutcome, ReaderProfile, SegmentDescriptor,
    SourcePhase, SourceProbe, SourceSeekAnchor, StreamError, StreamResult, VariantControl,
    VariantPromotion, VariantReaderPlan, VariantReaderTake, VariantTransition,
};
use kithara_test_utils::kithara;

use super::{
    session::{HlsSession, HlsSessionReader},
    transition::SessionSlots,
};
use crate::{
    HlsEvent, HlsFailure, OtherFailure,
    config::HlsConfig,
    event::HlsEvents,
    signal::SizeSignal,
    variant::{HlsVariant, PlanCtx},
};

/// Infrastructure handles shared with every [`HlsCoord`].
/// Holds the parent cancel token and per-track [`AssetStore`] for readers and variant `dispatch` closures.
pub(crate) struct HlsCoordEnv<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) emit: Arc<HlsEvents>,
    pub(crate) scope: AssetScope<S>,
    pub(crate) cancel: CancelToken,
    pub(crate) config: Arc<HlsConfig<S>>,
    pub(crate) look_ahead_segments: Option<usize>,
    pub(crate) signal: SizeSignal,
    pub(crate) lane: SerialLane,
}

/// Coordinator over fixed variants and one authoritative active reader session.
/// The optional incoming session stays private until exact audio promotion.
pub(crate) struct HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) abr: AbrHandle,
    pub(crate) emit: Arc<HlsEvents>,
    pub(crate) variants: Arc<[Arc<HlsVariant<S>>]>,
    pub(crate) scope: AssetScope<S>,
    pub(crate) cancel: CancelToken,
    pub(crate) config: Arc<HlsConfig<S>>,
    pub(crate) look_ahead_segments: Option<usize>,
    /// Blocking-pool lane for this stream's acquisition and settlement jobs.
    pub(crate) lane: SerialLane,
    pub(super) abr_state: Arc<AbrState>,
    /// One authoritative active session and at most one exact incoming session.
    pub(super) sessions: SessionSlots<S>,
    pub(super) inactive: super::inactive::InactiveSlot<S>,
    /// Backing playhead state - the coord owns the `Arc` directly and
    /// vends narrow trait-object handles from it.
    playhead: Arc<PlayheadState>,
    activity: Activity,
    activity_writer: Mutex<Option<ActivityWriter>>,
    signal: SizeSignal,
    /// Version of the inputs to the resident plans' next dispatch.
    dispatch_generation: AtomicU64,
}

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(
        env: HlsCoordEnv<S>,
        playhead: Arc<PlayheadState>,
        writer: ActivityWriter,
        abr: AbrHandle,
        abr_state: Arc<AbrState>,
        variants: Arc<[Arc<HlsVariant<S>>]>,
    ) -> Self {
        assert!(
            !variants.is_empty(),
            "HlsCoord constructed without variants — caller must supply at least one"
        );
        assert!(
            abr.current_variant_index().is_some(),
            "HlsCoord requires an AbrHandle with state — HlsPeer must construct AbrState"
        );
        let activity = writer.reader();
        let active_index = abr
            .current_variant_index()
            .expect("invariant: stateful ABR handle checked above");
        let active_variant = Arc::clone(
            variants
                .get(active_index)
                .expect("invariant: ABR current variant must exist in HLS variants"),
        );
        let active_session = Arc::new(HlsSession::active(
            env.cancel.child(),
            env.signal.clone(),
            active_index,
            Arc::clone(&active_variant),
            0,
        ));
        Self {
            playhead,
            activity,
            activity_writer: Mutex::new(Some(writer)),
            abr,
            abr_state,
            variants,
            cancel: env.cancel,
            scope: env.scope,
            config: env.config,
            look_ahead_segments: env.look_ahead_segments,
            emit: env.emit,
            sessions: SessionSlots::new(active_session),
            inactive: super::inactive::InactiveSlot::default(),
            signal: env.signal,
            lane: env.lane,
            dispatch_generation: AtomicU64::default(),
        }
    }

    pub(crate) fn activity(&self) -> Activity {
        self.activity.clone()
    }

    /// Rebuild resident readers from their own cursors after an eviction.
    pub(crate) fn broadcast_eviction(
        &self,
        ctx: &PlanCtx<S>,
        key: &ResourceKey,
        seg_at_reader: u32,
    ) {
        let active_idx = self.variant_index();
        let incoming = self.sessions.incoming_session();
        let incoming_idx = incoming.as_ref().map(|session| session.variant_index());
        let mut active_lost = false;
        let mut incoming_lost = false;
        for (variant_idx, variant) in self.variants.iter().enumerate() {
            let lost = variant.on_evict(key).is_some();
            active_lost |= lost && variant_idx == active_idx;
            incoming_lost |= lost && incoming_idx == Some(variant_idx);
        }
        if let Some(session) = self.inactive.current() {
            let variant = session.variant();
            if variant.on_evict(key).is_some()
                && let Some(segment) = variant.demand_segment_at_offset(session.position())
            {
                variant.rebuild(ctx, segment);
            }
        }
        if active_lost {
            self.active().rebuild(ctx, seg_at_reader);
        }
        if incoming_lost
            && incoming_idx != Some(active_idx)
            && let Some(session) = incoming
            && let Some(segment) = session
                .variant()
                .demand_segment_at_offset(session.position())
        {
            session.variant().rebuild(ctx, segment);
        }
    }

    /// Resolve the segment whose fetch queue owns the reader cursor.
    ///
    /// Wider than [`Self::find_at_offset`].
    /// A cursor in the active init prefix still needs the segment-0 decoder probe plan.
    pub(crate) fn demand_segment_at_offset(&self, byte_offset: u64) -> Option<u32> {
        self.active().demand_segment_at_offset(byte_offset)
    }

    pub(crate) fn dispatch_generation(&self) -> u64 {
        self.dispatch_generation.load(Ordering::Acquire)
    }

    pub(crate) fn dispatch_inputs_changed(&self) {
        self.dispatch_generation.fetch_add(1, Ordering::Release);
    }

    /// A failed live refresh settles as its typed transport failure.
    /// Refusals keep HTTP status and `Retry-After`; malformed playlists keep `UnsupportedMedia`.
    /// Anything else settles untyped rather than as media.
    fn live_refresh_failure(error: &crate::HlsError) -> HlsFailure {
        match error {
            crate::HlsError::Net(net) => HlsFailure::Other(OtherFailure::net(
                "live playlist refresh failed",
                net.clone(),
            )),
            crate::HlsError::PlaylistParse(_) => HlsFailure::Playlist(error.to_string()),
            _ => HlsFailure::Other(OtherFailure::from(error.to_string())),
        }
    }

    pub(crate) fn fail_live_refresh(&self, ctx: &PlanCtx<S>, error: &crate::HlsError) {
        self.emit.enqueue(HlsEvent::Error {
            error: Self::live_refresh_failure(error),
        });
        self.emit.flush();
        for variant in self.variants.iter() {
            variant.fail_live(ctx);
        }
    }

    /// Segment lookup in the audible variant's byte space. Returns `None`
    /// when no media segment of that variant claims the offset.
    pub(crate) fn find_at_offset(&self, byte_offset: u64) -> Option<(u32, u64, u64)> {
        self.active().find_at_offset(byte_offset)
    }

    /// Track-level phase. Master-cancel takes precedence (terminal
    /// `Cancelled`); otherwise the variant that serves
    /// `range.start` decides - mid-buffer boundary cross resolves to
    /// the right `range_ready` / `total_bytes` view.
    pub(crate) fn phase_at(&self, range: Range<u64>) -> SourcePhase {
        if self.cancel.is_cancelled() {
            return SourcePhase::Cancelled;
        }
        self.active().phase_at(range)
    }

    pub(crate) fn playhead_read(&self) -> Arc<dyn PlayheadRead> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadRead>
    }

    pub(crate) fn playhead_write(&self) -> Arc<dyn PlayheadWrite> {
        Arc::clone(&self.playhead) as Arc<dyn PlayheadWrite>
    }

    /// Retire the incoming session before seeking the active source.
    pub(crate) fn prepare_for_seek(&self) {
        self.cancel_incoming_for_seek();
        if !self.active().layout_seek_invariant() {
            self.reset_for_seek();
        }
        self.signal.fire();
    }

    /// Single wake-free readiness probe (the wake-free `HlsVariant::wait_range`
    /// behind the coord's fence/cancel short-circuits). Shared by the RT probe
    /// path and the off-RT blocking loop's per-iteration check.
    fn probe_range(
        &self,
        range: Range<u64>,
        timeout: Option<Duration>,
    ) -> StreamResult<WaitOutcome> {
        if self.cancel.is_cancelled() {
            return Err(StreamError::Source(crate::HlsError::Cancelled.into()));
        }
        self.active().wait_range(range, timeout)
    }

    pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome> {
        if self.cancel.is_cancelled() {
            return Err(StreamError::Source(crate::HlsError::Cancelled.into()));
        }
        self.active().read_at(offset, buf)
    }

    /// Reconcile the ABR escape flag against the live stall geometry.
    /// Edge-detected against [`AbrHandle::is_escaping`]; steady state is idempotent.
    /// On a rising edge, mark escape and return `true` so the caller ticks outside the HLS lock.
    /// Ticking inside would deadlock because `peer.progress()` re-locks it.
    /// On a falling edge (segment delivers or switch published), clear escape.
    pub(crate) fn reconcile_escape(&self, reader_seg: u32) -> bool {
        let stalled = self
            .active()
            .segment_stalled_at_boundary(reader_seg, self.position());
        let was = self.abr.is_escaping();
        if stalled && !was {
            self.abr.mark_escape();
            true
        } else {
            if !stalled && was {
                self.abr.clear_escape();
            }
            false
        }
    }

    /// Recompute and publish the active variant's contiguous cached timeline span
    /// to the playhead. The peer serializes publication off the audio thread.
    pub(crate) fn refresh_cached(&self) {
        let session = self.active_session();
        let variant = session.variant();
        let completion = variant.take_cache_complete();
        let cached = variant.cached_duration(session.position());
        self.playhead.set_cached(CachedSpan::Duration(cached));
        if let Some(completion) = completion {
            variant.event_bus().publish(completion);
        }
    }

    pub(crate) fn resident_reader_floor(&self, variant: usize, reader: u32) -> Option<u32> {
        let inactive = self.inactive.current();
        let head = inactive
            .filter(|session| session.variant_index() == variant)
            .and_then(|session| {
                session
                    .variant()
                    .published_reader_segment(session.position())
            });
        self.sessions
            .reader_floor(variant, reader)
            .into_iter()
            .chain(head)
            .min()
    }

    pub(crate) fn seek_time_anchor(
        &self,
        position: Duration,
    ) -> StreamResult<Option<SourceSeekAnchor>> {
        self.prepare_for_seek();
        let anchor = self.active_session().seek_time_anchor(position)?;
        self.signal().fire();
        self.signal().wake_peer();
        Ok(anchor)
    }

    /// Install the peer's `reader_advanced` wake so the `on_slow` hook can
    /// re-poll the peer when an in-flight fetch stalls past `soft_timeout`.
    /// Called once by `HlsPeer::activate`.
    pub(crate) fn set_peer_wake(
        &self,
        deferred: Arc<DeferredWake>,
        direct: Arc<dyn kithara_stream::WorkerWake>,
    ) {
        self.signal.set_peer_wake(deferred, direct);
    }

    /// Install the audio worker's data-arrival wake (idempotent - only the
    /// first set sticks). Called by `HlsSource::set_worker_wake` once the
    /// worker exists; downloader fetch closures read it lock-free thereafter.
    pub(crate) fn set_worker_wake(&self, wake: Arc<dyn kithara_stream::WorkerWake>) {
        self.signal.set_worker_wake(wake);
    }

    /// The unified reader-wake handle, handed to [`PlanCtx`] so variant fetch
    /// closures can [`SizeSignal::fire`] on segment write/commit/fail.
    pub(crate) fn signal(&self) -> SizeSignal {
        self.signal.clone()
    }

    pub(crate) fn take_activity_writer(&self) -> Option<ActivityWriter> {
        self.activity_writer.lock().take()
    }

    /// On the RT path this is a single wake-free probe that never parks. Off-RT it blocks on the
    /// readiness gate, event-driven, until the range resolves, a segment fails, or cancel fires.
    pub(crate) fn wait_range(
        &self,
        range: Range<u64>,
        timeout: Option<Duration>,
        reader_cancel: Option<&kithara_stream::ReaderControl>,
    ) -> StreamResult<WaitOutcome> {
        if timeout.is_some() {
            return self.probe_range(range, timeout);
        }
        let outcome = self
            .signal
            .wait_range_blocking(&self.cancel, reader_cancel, || {
                self.probe_range(range.clone(), Some(Duration::ZERO))
            })?;
        if self.cancel.is_cancelled() {
            return Err(StreamError::Source(crate::HlsError::Cancelled.into()));
        }
        Ok(outcome)
    }

    delegate! {
        to self.active_session() {
            #[call(variant)]
            pub(crate) fn active(&self) -> Arc<HlsVariant<S>>;
            pub(crate) fn advance(&self, n: u64);
            pub(crate) fn position(&self) -> u64;
            #[call(seek_to_byte)]
            pub(crate) fn set_position(&self, pos: u64);
            /// Variant index of the authoritative active source session.
            pub(crate) fn variant_index(&self) -> usize;
        }
        to self.active() {
            /// Total bytes are >0 - the value used by `Source::len` accessor.
            #[call(stream_len)]
            pub(crate) fn len(&self) -> Option<u64>;
            /// Active variant's media info. `HlsCoord` is constructed
            /// non-empty (asserted in [`Self::new`]) so this always succeeds;
            /// the `Source` trait's `Option<MediaInfo>` shape is restored at
            /// the [`HlsSource`](super::source::HlsSource) facade.
            pub(crate) fn media_info(&self) -> MediaInfo;
            /// Collapse the active variant to a fresh single-variant layout on
            /// seek, restoring the natural served range and byte shift.
            #[kithara::probe]
            pub(crate) fn reset_for_seek(&self);
        }
        to self.active().as_ref() {
            pub(crate) fn format_change_segment_range(&self) -> StreamResult<Range<u64>>;
        }
    }
}

pub(super) fn variant_switch_target_time(
    playhead_read: &dyn PlayheadRead,
    landing: Option<Duration>,
) -> Duration {
    landing.unwrap_or_else(|| playhead_read.position())
}

/// Narrow byte-space handle over the coord's phase, cursor, length, and layout.
/// The forbid-blocking audio core reads it lock-free; cloning clones the `Arc`.
pub(crate) struct HlsProbe<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    coord: Arc<HlsCoord<S>>,
}

impl<S> HlsProbe<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(coord: Arc<HlsCoord<S>>) -> Self {
        Self { coord }
    }
}

impl<S> SourceProbe for HlsProbe<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn byte_map(&self) -> Option<Arc<dyn ByteMap>> {
        Some(Arc::clone(&self.coord) as Arc<dyn ByteMap>)
    }

    fn phase(&self) -> SourcePhase {
        let pos = self.coord.position();
        self.coord.phase_at(pos..pos.saturating_add(1))
    }

    delegate! {
        to self.coord {
            fn phase_at(&self, range: Range<u64>) -> SourcePhase;
            fn position(&self) -> u64;
            fn set_position(&self, pos: u64);
            fn len(&self) -> Option<u64>;
        }
    }
}

/// `VariantControl` exposes the cross-variant fence/format-change surface
/// to the stream layer. The bodies are the coord's existing inherent
/// methods - non-adaptive sources vend `None` instead of implementing
/// these.
impl<S> VariantControl for HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn abort_variant(&self, transition: VariantTransition) -> bool {
        Self::abort_variant(self, transition)
    }

    fn bind_active_reader(&self, reader: OpenedReader) -> OpenedReader {
        HlsSessionReader::open(
            self.active_session(),
            reader.control(),
            reader.construction_gate(),
            Arc::clone(&self.emit),
        )
    }

    fn delay_candidates(&self) -> Option<Vec<MediaInfo>> {
        Some(
            self.variants
                .iter()
                .map(|variant| variant.media_info())
                .collect(),
        )
    }

    fn format_change_segment_range(&self) -> StreamResult<Range<u64>> {
        Self::format_change_segment_range(self)
    }

    fn open_inactive_reader(
        &self,
        variant: usize,
        cancel: CancelToken,
        head_end: Option<Duration>,
    ) -> StreamResult<Option<OpenedReader>> {
        self.open_delay_reader(variant, cancel, head_end)
    }

    fn plan_variant_reader(
        &self,
        landing: Option<Duration>,
    ) -> StreamResult<Option<VariantReaderPlan>> {
        Self::plan_variant_reader(self, landing)
    }

    fn prepare_variant_reader(
        &self,
        plan: VariantReaderPlan,
        profile: ReaderProfile,
    ) -> StreamResult<Option<VariantTransition>> {
        Self::prepare_planned_variant_reader(self, plan, profile)
    }

    fn promote_variant(&self, transition: VariantTransition) -> VariantPromotion {
        Self::promote_planned_variant(self, transition)
    }

    fn take_prepared_variant_reader(
        &self,
        transition: VariantTransition,
    ) -> StreamResult<VariantReaderTake> {
        Self::take_prepared_variant_reader(self, transition)
    }

    fn transition_demand_in_flight(&self, transition: VariantTransition) -> bool {
        self.sessions.transition_demand_in_flight(transition)
    }
}

impl<S> ByteMap for HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn anchor_at_time(&self, position: Duration) -> StreamResult<Option<SourceSeekAnchor>> {
        self.seek_time_anchor(position)
    }

    delegate::delegate! {
        to self.active() {
            fn init_segment_range(&self) -> Range<u64>;
            fn len(&self) -> Option<u64>;
            fn segment_count(&self) -> Option<u32>;
            fn segment_at_index(&self, index: u32) -> Option<SegmentDescriptor>;
            fn segment_after_byte(&self, byte: u64) -> Option<SegmentDescriptor>;
            fn segment_at_byte(&self, byte: u64) -> Option<SegmentDescriptor>;
            fn segment_at_time(&self, time: Duration) -> Option<SegmentDescriptor>;
            fn poll_segment_at_byte(&self, byte: u64) -> Poll<Option<SegmentDescriptor>>;
            fn poll_segment_at_time(&self, time: Duration) -> Poll<Option<SegmentDescriptor>>;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        io::{self, ErrorKind, Read, Seek, SeekFrom},
        num::NonZeroU64,
        sync::{
            OnceLock,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use kithara_abr::{
        Abr, AbrController, AbrMock, AbrMode, AbrReason, AbrSettings, AbrState, VariantIndex,
    };
    use kithara_assets::{
        AcquisitionResult, AssetResource, AssetSource, AssetStore, StorageBackend, WriteSide,
    };
    use kithara_download::RequestPriority;
    use kithara_events::EventBus;
    use kithara_platform::{
        CancelScope,
        sync::{Arc, Mutex, Notify, mpsc},
        time::timeout,
        tokio::{runtime::Handle, task::spawn_blocking_on},
    };
    use kithara_stream::{
        AudioCodec, ConstructionGate, ContainerFormat, NotReadyCause, OutgoingDisposition,
        PendingReason, PlayheadWrite, PrerollHint, ReaderControl, ReaderInput, ReaderSeekSignal,
        ReaderWarmup, SourceError, Stream, StreamType, WorkerWake, resolve_seek_target,
    };
    use unimock::{MockFn, Unimock, matching};

    use super::*;
    use crate::{
        config::HlsConfig,
        playlist::{PlaylistState, SegmentState, VariantState},
        segment::{
            InitSegment, MediaSegment, Segment, SegmentContent, SegmentSize, SegmentSlotState,
        },
        stream::source::HlsSource,
        variant::{PlanCtx, VariantParts},
    };

    type TestHlsCoord = HlsCoord<crate::test_pools::TestPools>;
    type TestHlsVariant = HlsVariant<crate::test_pools::TestPools>;
    type TestPlanCtx = PlanCtx<crate::test_pools::TestPools>;

    /// A failed live refresh classifies by its arrived failure.
    /// Refusals keep HTTP status and `Retry-After`; malformed playlists keep `UnsupportedMedia`.
    /// Anything else does not claim to be media.
    #[kithara::test]
    fn a_live_refresh_failure_keeps_the_typed_transport_cause() {
        let refused = crate::HlsError::Net(kithara_net::NetError::Status {
            status: std::num::NonZeroU16::new(429).expect("non-zero HTTP status"),
            url: None,
            body: None,
            retry_after_secs: Some(30),
        });
        let failure = TestHlsCoord::live_refresh_failure(&refused);
        let HlsFailure::Other(other) = &failure else {
            panic!("a refused refresh settles typed, got {failure:?}");
        };
        assert_eq!(other.message, "live playlist refresh failed");
        assert!(matches!(
            other.cause.as_deref(),
            Some(kithara_net::NetError::Status {
                retry_after_secs: Some(30),
                ..
            })
        ));

        let malformed = crate::HlsError::PlaylistParse("bad tag".to_owned());
        assert!(matches!(
            TestHlsCoord::live_refresh_failure(&malformed),
            HlsFailure::Playlist(_)
        ));

        let cancelled = crate::HlsError::Cancelled;
        assert!(matches!(
            TestHlsCoord::live_refresh_failure(&cancelled),
            HlsFailure::Other(other) if other.cause.is_none()
        ));
    }

    pub(crate) fn switch_coord() -> (Arc<TestHlsCoord>, EventBus, TestPlanCtx, Arc<AbrState>) {
        switch_coord_with_reason(AbrReason::ManualOverride)
    }

    #[kithara::test(tokio)]
    #[case::probe(Some(Duration::ZERO))]
    #[case::blocking(None)]
    async fn cancelled_source_wait_is_terminal(#[case] budget: Option<Duration>) {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        coord.cancel.cancel();
        let runtime = Handle::try_current().expect("reader test runtime");
        let result = spawn_blocking_on(&runtime, move || coord.wait_range(0..1, budget, None))
            .await
            .expect("cancelled source wait joins");
        assert!(
            matches!(result, Err(StreamError::Source(SourceError::Cancelled))),
            "source cancellation must stop the read, not request a retry: {result:?}"
        );
    }

    #[kithara::test(tokio)]
    async fn reader_cancellation_keeps_source_wait_interrupted() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let reader = ReaderControl::new(Some(coord.cancel.clone()));
        reader.cancel();
        let source_cancel = coord.cancel.clone();
        let runtime = Handle::try_current().expect("reader test runtime");
        let result = spawn_blocking_on(&runtime, move || {
            coord.wait_range(0..1, None, Some(&reader))
        })
        .await
        .expect("cancelled reader wait joins");
        assert!(matches!(result, Ok(WaitOutcome::Interrupted)), "{result:?}");
        assert!(!source_cancel.is_cancelled(), "the source remains live");
    }

    fn switch_coord_with_reason(
        reason: AbrReason,
    ) -> (Arc<TestHlsCoord>, EventBus, TestPlanCtx, Arc<AbrState>) {
        switch_coord_sized(reason, 1)
    }

    fn switch_coord_sized(
        reason: AbrReason,
        v0_segments: u32,
    ) -> (Arc<TestHlsCoord>, EventBus, TestPlanCtx, Arc<AbrState>) {
        let (coord, bus, ctx, abr_state, _slots) = switch_coord_slots(reason, v0_segments, 1);
        (coord, bus, ctx, abr_state)
    }

    /// Same fixture with a multi-segment alternate variant, so a rebuild of the
    /// incoming session's plan is visible in what it dispatches next.
    fn switch_coord_variants(
        reason: AbrReason,
        v0_segments: u32,
        v1_segments: u32,
    ) -> (Arc<TestHlsCoord>, EventBus, TestPlanCtx, Arc<AbrState>) {
        let (coord, bus, ctx, abr_state, _slots) =
            switch_coord_slots(reason, v0_segments, v1_segments);
        (coord, bus, ctx, abr_state)
    }

    /// Same fixture, plus the audible variant's segment slot states.
    /// Tests use them to put a slot in the slow-in-flight state for stalled-escape reconciliation.
    fn switch_coord_slots(
        reason: AbrReason,
        v0_segments: u32,
        v1_segments: u32,
    ) -> SwitchCoordSlots {
        switch_coord_with_backend(reason, v0_segments, v1_segments, StorageBackend::Memory)
    }

    fn switch_coord_with_backend(
        reason: AbrReason,
        v0_segments: u32,
        v1_segments: u32,
        backend: StorageBackend,
    ) -> SwitchCoordSlots {
        let bus = EventBus::new(8);
        let cancel = CancelToken::never();
        let store = Arc::new(
            AssetStore::builder(crate::test_pools::pools())
                .backend(backend)
                .cancel(cancel.clone())
                .build(),
        );
        let signal = SizeSignal::new(
            Arc::new(kithara_platform::sync::CondvarGate::default()),
            Arc::new(OnceLock::new()),
        );
        let ctx = PlanCtx {
            lane: SerialLane::default(),
            bus: bus.clone(),
            scope: store
                .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                    url: "https://example.com/master.m3u8"
                        .parse()
                        .expect("master url"),
                    discriminator: Some("coord-test".to_owned()),
                })
                .expect("coord asset scope"),
            look_ahead_segments: None,
            signal: signal.clone(),
            config: Arc::new(
                HlsConfig::for_url("https://example.com/master.m3u8".parse().expect("url"))
                    .downloader(crate::test_downloader::downloader(CancelToken::never()))
                    .store((*store).clone())
                    .pools(crate::test_pools::pools())
                    .download_batch_size(1)
                    .build(),
            ),
        };
        let v0_urls = segment_urls(0, v0_segments);
        let v1_urls = segment_urls(1, v1_segments);
        let v0_slots = missing_slots(v0_segments);
        let v1_slots = missing_slots(v1_segments);
        let playlist = Arc::new(PlaylistState::new(vec![
            variant_state(AudioCodec::AacLc, ContainerFormat::Fmp4, &v0_urls),
            variant_state(AudioCodec::Mp3, ContainerFormat::MpegAudio, &v1_urls),
        ]));
        let variants: Arc<[Arc<TestHlsVariant>]> = Arc::from(vec![
            VariantParts {
                init: None,
                segments: media_segments(&ctx, &v0_urls, &v0_slots),
                codec: playlist.variant_codec(0),
                container: playlist.variant_container(0),
            }
            .into_variant(0, &ctx, crate::variant::PlaylistTail::Complete),
            VariantParts {
                init: None,
                segments: media_segments(&ctx, &v1_urls, &v1_slots),
                codec: playlist.variant_codec(1),
                container: playlist.variant_container(1),
            }
            .into_variant(1, &ctx, crate::variant::PlaylistTail::Complete),
        ]);
        let abr_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
        let peer: Arc<dyn Abr> = Arc::new(Unimock::new((
            AbrMock::cancel
                .each_call(matching!())
                .returns(cancel.clone()),
            AbrMock::state
                .each_call(matching!())
                .returns(Some(Arc::clone(&abr_state))),
        )));
        let settings = AbrSettings::builder().cancel(cancel.clone()).build();
        let controller = AbrController::new(settings);
        let handle = controller.register(&peer);
        abr_state.request_target(VariantIndex::new(1), reason);
        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                lane: ctx.lane.clone(),
                cancel,
                signal,
                scope: ctx.scope.clone(),
                config: Arc::clone(&ctx.config),
                look_ahead_segments: ctx.look_ahead_segments,
                emit: Arc::new(HlsEvents::new(bus.clone(), 8)),
            },
            Arc::new(PlayheadState::new()),
            ActivityWriter::new(),
            handle,
            Arc::clone(&abr_state),
            variants,
        ));
        (coord, bus, ctx, abr_state, v0_slots)
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn segment_acquisition_runs_off_the_async_runtime_thread() {
        use std::future::poll_fn;

        use kithara_download::Peer;
        use kithara_platform::{thread, tokio::sync::mpsc::unbounded_channel};
        use kithara_test_utils::test::usdt;

        let runtime_thread = thread::current().id();
        let dir = tempfile::tempdir().expect("disk asset directory");
        let (coord, _, _, _, _) = switch_coord_with_backend(
            AbrReason::ManualOverride,
            1,
            1,
            StorageBackend::Disk {
                root: dir.path().into(),
            },
        );
        let activity = ActivityWriter::new();
        let peer = Arc::new(crate::peer::HlsPeer::new(
            activity.reader(),
            AbrMode::default(),
            coord.cancel.clone(),
        ));
        let (_evict, eviction_rx) = unbounded_channel();
        peer.activate(coord, eviction_rx, None);
        let _scope = usdt::scope();

        let commands = poll_fn(|cx| peer.poll_next(cx, 1))
            .await
            .expect("one segment command");
        assert_eq!(commands.len(), 1);
        let acquisitions = usdt::events_of("segment_resource_acquired");
        assert!(!acquisitions.is_empty(), "segment acquisition probe");
        assert!(
            acquisitions
                .iter()
                .any(|event| event.field("acquired") == Some(1))
        );
        for acquire in acquisitions {
            assert_ne!(
                acquire.thread, runtime_thread,
                "segment acquisition ran on the async runtime thread"
            );
        }
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn two_idle_hls_peers_do_not_rescan_on_shared_downloader_polls() {
        use axum::{Router, routing::get};
        use kithara_download::FetchCmd;
        use kithara_test_utils::{TestHttpServer, test::usdt};

        let server =
            TestHttpServer::new(Router::new().route("/wake", get(|| async { "wake" }))).await;
        let (first, _, ctx, _, first_slots) = switch_coord_slots(AbrReason::ManualOverride, 1, 1);
        let (second, second_slots) = native::sibling_coord(&first, &ctx);
        assert!(first_slots[0].mark_loaded());
        assert!(second_slots[0].mark_loaded());
        let downloader = first.config.downloader.clone();
        let scope = usdt::scope();
        let handles = [first, second]
            .map(|coord| downloader.register(native::activate_test_peer(coord), None));

        scope
            .wait_for(|events| {
                events
                    .iter()
                    .filter(|e| e.probe == "acquisition_collected")
                    .count()
                    >= 2
            })
            .await;
        for handle in &handles {
            handle
                .execute(FetchCmd::get(server.url("/wake")).build())
                .await
                .expect("unrelated registry work completed");
        }
        assert_eq!(
            scope.events_of("acquisition_queued").len(),
            2,
            "idle peers queued another acquisition"
        );
    }

    #[kithara::test(tokio, native, timeout(Long))]
    #[case::committed(true)]
    #[case::abandoned(false)]
    async fn shared_writer_release_reopens_idle_peer(#[case] committed: bool) {
        use std::{future::poll_fn, task::Poll};

        use kithara_download::Peer;
        use kithara_test_utils::test::usdt;

        let (first, _, ctx, _, _) = switch_coord_slots(AbrReason::ManualOverride, 1, 1);
        let (second, slots) = native::sibling_coord(&first, &ctx);
        let first = native::activate_test_peer(first);
        let second = native::activate_test_peer(second);
        let scope = usdt::scope();
        let mut command = poll_fn(|cx| first.poll_next(cx, 1))
            .await
            .expect("first peer owns the writer")
            .pop()
            .expect("segment command");
        poll_fn(|cx| {
            assert!(second.poll_next(cx, 1).is_pending());
            if scope.events_of("acquisition_collected").len() >= 2 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;

        command.take_writer().expect("segment writer")(&[0x5c; 8]).expect("segment bytes");
        let error = (!committed).then_some(kithara_net::NetError::Cancelled);
        command.take_on_complete().expect("first peer settlement")(8, None, error.as_ref());

        poll_fn(|cx| {
            let batch = second.poll_next(cx, 1);
            if committed {
                assert!(batch.is_pending());
                if slots[0].is_loaded() {
                    return Poll::Ready(());
                }
            } else if let Poll::Ready(Some(batch)) = batch {
                assert_eq!(batch.len(), 1);
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
        assert_eq!(scope.events_of("joined_writer_released").len(), 1);
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn completed_acquisition_releases_its_claim_off_runtime_on_teardown() {
        use std::task::{Context, Waker};

        use kithara_download::Peer;
        use kithara_test_utils::test::usdt;

        let (coord, _, _, _, slots) = switch_coord_slots(AbrReason::ManualOverride, 1, 1);
        let peer = native::activate_test_peer(Arc::clone(&coord));
        let (release, occupied) = native::occupy_lane(&coord.lane).await;
        let scope = usdt::scope();
        assert!(
            peer.poll_next(&mut Context::from_waker(Waker::noop()), 1)
                .is_pending()
        );
        release.send(()).expect("release blocking worker");
        occupied.await.expect("blocking worker released");
        coord
            .lane
            .spawn(|| {})
            .await
            .expect("acquisition result published");

        coord.cancel.cancel();
        assert!(
            peer.poll_next(&mut Context::from_waker(Waker::noop()), 1)
                .is_ready()
        );
        coord
            .lane
            .spawn(|| {})
            .await
            .expect("claim cleanup finished");

        assert!(
            !slots[0].is_downloading(),
            "completed acquisition stranded its claim"
        );
        let released = scope.events_of("segment_claim_released");
        drop(scope);
        assert_eq!(released.len(), 1);
        assert_ne!(
            released[0].thread,
            kithara_platform::thread::current().id(),
            "acquisition result dropped its writer on Tokio"
        );
    }

    #[kithara::test(
        tokio,
        native,
        timeout(Long),
        flash(false),
        ignore(flash, "can stall on a real blocking worker; runs in real-clock lane")
    )]
    #[case::capacity_exhausted(false)]
    #[case::track_cancelled(true)]
    async fn pending_acquisition_has_one_owner(#[case] cancel_track: bool) {
        use std::{
            future::poll_fn,
            task::{Context, Waker},
        };

        use kithara_download::Peer;
        use kithara_test_utils::test::usdt;

        let (coord, _, _, _, slots) = switch_coord_slots(AbrReason::ManualOverride, 1, 1);
        let peer = native::activate_test_peer(Arc::clone(&coord));
        let (release, occupied) = native::occupy_lane(&coord.lane).await;
        let _scope = usdt::scope();
        assert!(
            peer.poll_next(&mut Context::from_waker(Waker::noop()), 1)
                .is_pending()
        );

        if cancel_track {
            coord.cancel.cancel();
            peer.teardown();
        }
        release.send(()).expect("release blocking worker");
        occupied.await.expect("worker released");
        if cancel_track {
            coord
                .lane
                .spawn(|| {})
                .await
                .expect("acquisition queue drained");
            assert_eq!(usdt::count("dispatch_from"), 0, "teardown dispatched work");
            assert!(!slots[0].is_downloading(), "teardown left a claim");
        } else {
            let batch = poll_fn(|cx| peer.poll_next(cx, 0))
                .await
                .expect("the downloader owns the acquired batch");
            assert_eq!(batch.len(), 1);
        }
    }

    #[kithara::test(tokio, native, timeout(Long))]
    async fn settlement_is_observed_across_an_empty_acquisition() {
        use std::{
            future::poll_fn,
            task::{Context, Poll, Waker},
        };

        use kithara_download::Peer;
        use kithara_test_utils::test::usdt;

        let (coord, _, _, _, slots) = switch_coord_slots(AbrReason::ManualOverride, 1, 1);
        let peer = native::activate_test_peer(Arc::clone(&coord));
        let _scope = usdt::scope();
        let mut command = poll_fn(|cx| peer.poll_next(cx, 1))
            .await
            .expect("initial segment batch")
            .pop()
            .expect("segment command");
        command.take_writer().expect("segment writer")(&[0x5c; 8]).expect("segment bytes");
        let initial_dispatches = usdt::count("dispatch_from");
        let (release, occupied) = native::occupy_lane(&coord.lane).await;
        assert!(
            peer.poll_next(&mut Context::from_waker(Waker::noop()), 1)
                .is_pending()
        );

        release.send(()).expect("release blocking worker");
        occupied.await.expect("worker released");
        coord
            .lane
            .spawn(|| {})
            .await
            .expect("empty acquisition result published");
        command.take_on_complete().expect("segment settlement")(8, None, None);
        assert!(slots[0].is_loaded(), "settlement published the slot");

        poll_fn(|cx| {
            assert!(peer.poll_next(cx, 1).is_pending());
            // Two active-plan probes in the empty scan and at least one
            // in the rescan for the settlement that arrived meanwhile.
            if usdt::count("dispatch_from") >= initial_dispatches + 3 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// The switch fixture's coordinator, bus, plan context, ABR state, and the
    /// audible variant's segment slot states.
    type SwitchCoordSlots = (
        Arc<TestHlsCoord>,
        EventBus,
        TestPlanCtx,
        Arc<AbrState>,
        Vec<Arc<SegmentSlotState>>,
    );

    /// The media URLs of variant `variant`'s `count` segments.
    fn segment_urls(variant: usize, count: u32) -> Vec<url::Url> {
        (0..count)
            .map(|idx| {
                format!("https://example.com/v{variant}-seg{idx}.m4s")
                    .parse()
                    .expect("url")
            })
            .collect()
    }

    /// `count` segment slots, none of them fetched yet.
    fn missing_slots(count: u32) -> Vec<Arc<SegmentSlotState>> {
        (0..count).map(|_| SegmentSlotState::missing()).collect()
    }

    /// A playlist variant of two-second, 100-byte segments at `urls`.
    fn variant_state(
        codec: AudioCodec,
        container: ContainerFormat,
        urls: &[url::Url],
    ) -> VariantState {
        VariantState {
            has_end_list: true,
            codec: Some(codec),
            container: Some(container),
            init_url: None,
            segments: urls
                .iter()
                .map(|url| SegmentState {
                    url: url.clone(),
                    duration: Duration::from_secs(2),
                    byte_range_len: Some(100),
                })
                .collect(),
        }
    }

    /// The media segments at `urls`, each one on its slot in `slots`.
    fn media_segments(
        ctx: &TestPlanCtx,
        urls: &[url::Url],
        slots: &[Arc<SegmentSlotState>],
    ) -> Vec<Segment> {
        urls.iter()
            .zip(slots)
            .enumerate()
            .map(|(idx, (url, slot))| {
                Segment::Media(MediaSegment {
                    url: url.clone(),
                    resource_id: ctx
                        .scope
                        .key(&AssetResource::Url(url.clone()))
                        .expect("segment key"),
                    state: Arc::clone(slot),
                    size: SegmentSize::seed(100),
                    content: SegmentContent::Plain,
                    decode_time: Duration::from_secs(2) * u32::try_from(idx).expect("idx"),
                    duration: Duration::from_secs(2),
                })
            })
            .collect()
    }

    pub(in crate::stream) fn incremental_profile(read_ahead_bytes: u64) -> ReaderProfile {
        ReaderProfile::new(
            ReaderInput::Incremental,
            ReaderWarmup::None,
            NonZeroU64::new(read_ahead_bytes).expect("non-zero read ahead"),
        )
    }

    /// Mint an intent that supersedes the one already queued for variant 1.
    /// `request_target` keeps its ticket while the target stays unchanged.
    /// The intent must leave and return for its ticket identity to advance.
    fn renew_switch_intent(abr_state: &AbrState) {
        abr_state.request_target(VariantIndex::new(0), AbrReason::ManualOverride);
        abr_state.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
    }

    pub(in crate::stream) fn prepare_incoming(
        coord: &TestHlsCoord,
        profile: ReaderProfile,
    ) -> StreamResult<Option<VariantTransition>> {
        let Some(plan) = VariantControl::plan_variant_reader(coord, None)? else {
            return Ok(None);
        };
        VariantControl::prepare_variant_reader(coord, plan, profile)
    }

    fn take_ready_incremental_reader(
        coord: &TestHlsCoord,
        ctx: &TestPlanCtx,
        transition: VariantTransition,
    ) {
        let mut command = coord
            .dispatch_incoming(ctx, 1)
            .pop()
            .expect("incoming fetch");
        command.take_writer().expect("streaming writer")(&[1; 32]).expect("construction bytes");
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("take ready reader"),
            VariantReaderTake::Ready(_)
        ));
    }

    #[kithara::test]
    fn variant_switch_target_uses_active_seek_target() {
        let playhead = PlayheadState::new();
        playhead.set_position(Duration::from_secs(9));

        assert_eq!(
            variant_switch_target_time(&playhead, Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
    }

    #[kithara::test]
    fn variant_switch_target_ignores_completed_seek_target() {
        let playhead = PlayheadState::new();

        playhead.set_position(Duration::from_secs(9));

        assert_eq!(
            variant_switch_target_time(&playhead, None),
            Duration::from_secs(9)
        );
    }

    #[kithara::test]
    fn variant_switch_target_prefers_the_named_landing_over_the_playhead() {
        let playhead = PlayheadState::new();
        playhead.set_position(Duration::from_secs(9));

        assert_eq!(
            variant_switch_target_time(&playhead, Some(Duration::from_secs(12))),
            Duration::from_secs(12)
        );
    }

    #[kithara::test(tokio)]
    async fn exact_session_starts_with_one_resident() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();

        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(coord.variant_index(), 0);
    }

    #[kithara::test(tokio)]
    async fn variant_reader_plan_exposes_target_facts_before_session_creation() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();

        let plan = coord
            .plan_variant_reader(None)
            .expect("plan incoming")
            .expect("pending switch");

        assert_eq!(plan.transition().active_variant(), VariantIndex::new(0));
        assert_eq!(plan.transition().incoming_variant(), VariantIndex::new(1));
        assert_eq!(plan.media_info().codec, Some(AudioCodec::Mp3));
        assert_eq!(
            plan.media_info().container,
            Some(ContainerFormat::MpegAudio)
        );
        assert_eq!(plan.media_info().variant_index, Some(1));
        assert_eq!(plan.landing_time(), Duration::ZERO);
        assert_eq!(
            coord.sessions.resident_count(),
            1,
            "planning must not open the incoming session"
        );
    }

    #[kithara::test(tokio)]
    async fn escape_stalled_plan_and_prepare_abandon_the_exact_outgoing_ticket() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord_with_reason(AbrReason::EscapeStalled);
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan stalled escape")
            .expect("pending stalled escape");
        let planned = plan.transition();

        assert_eq!(
            planned.outgoing_disposition(),
            OutgoingDisposition::Abandoned
        );

        let prepared = coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare stalled escape")
            .expect("exact stalled escape");

        assert_eq!(prepared.id(), planned.id());
        assert_eq!(
            prepared.outgoing_disposition(),
            OutgoingDisposition::Abandoned
        );
        assert_eq!(prepared, planned);
        assert!(coord.abort_variant(prepared));
    }

    #[kithara::test(tokio)]
    #[case::ordinary(AbrReason::UpSwitch)]
    #[case::urgent(AbrReason::UrgentDownSwitch)]
    async fn non_stalled_switch_retains_the_outgoing_variant(#[case] reason: AbrReason) {
        let (coord, _bus, _ctx, _abr_state) = switch_coord_with_reason(reason);
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan non-stalled switch")
            .expect("pending non-stalled switch");
        let planned = plan.transition();

        assert_eq!(
            planned.outgoing_disposition(),
            OutgoingDisposition::Retained
        );

        let prepared = coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare non-stalled switch")
            .expect("exact non-stalled switch");

        assert_eq!(prepared, planned);
        assert_eq!(
            prepared.outgoing_disposition(),
            OutgoingDisposition::Retained
        );
        assert!(coord.abort_variant(prepared));
    }

    #[kithara::test(tokio)]
    async fn superseded_escape_ticket_cannot_abandon_a_newer_transition() {
        let (coord, _bus, _ctx, abr_state) = switch_coord_with_reason(AbrReason::EscapeStalled);
        let stale = coord
            .plan_variant_reader(None)
            .expect("plan stalled escape")
            .expect("pending stalled escape");
        assert_eq!(
            stale.transition().outgoing_disposition(),
            OutgoingDisposition::Abandoned
        );

        renew_switch_intent(&abr_state);
        let current = coord
            .plan_variant_reader(None)
            .expect("plan replacement switch")
            .expect("pending replacement switch");

        assert_ne!(stale.transition().id(), current.transition().id());
        assert_eq!(
            current.transition().outgoing_disposition(),
            OutgoingDisposition::Retained
        );
        assert_eq!(
            coord
                .prepare_planned_variant_reader(stale, incremental_profile(32))
                .expect("reject superseded escape"),
            None
        );
        let prepared = coord
            .prepare_planned_variant_reader(current, incremental_profile(32))
            .expect("prepare replacement switch")
            .expect("current replacement switch");
        assert_eq!(
            prepared.outgoing_disposition(),
            OutgoingDisposition::Retained
        );
        assert!(coord.abort_variant(prepared));
    }

    #[kithara::test(tokio)]
    async fn stale_variant_reader_plan_cannot_open_a_newer_intent() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let stale = coord
            .plan_variant_reader(None)
            .expect("plan first incoming")
            .expect("first pending switch");

        renew_switch_intent(&abr_state);
        let current = coord
            .plan_variant_reader(None)
            .expect("plan replacement incoming")
            .expect("replacement pending switch");

        assert_ne!(stale.transition().id(), current.transition().id());
        assert_eq!(
            coord
                .prepare_planned_variant_reader(stale, incremental_profile(32))
                .expect("reject stale plan"),
            None
        );
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(
            coord
                .prepare_planned_variant_reader(current.clone(), incremental_profile(32))
                .expect("prepare current plan"),
            Some(current.transition())
        );
        assert_eq!(coord.sessions.resident_count(), 2);
        assert!(coord.abort_variant(current.transition()));
    }

    #[kithara::test(tokio)]
    async fn promotion_distinguishes_deferred_from_stale_transition() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan incoming")
            .expect("pending switch");
        let transition = plan.transition();
        coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Deferred
        );
        assert_eq!(coord.variant_index(), 0);

        renew_switch_intent(&abr_state);
        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Stale
        );
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(0));
        assert!(coord.sessions.incoming_session().is_none());
    }

    #[kithara::test(tokio)]
    async fn incoming_session_does_not_publish_variant_or_cursor_before_promotion() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        coord.set_position(17);

        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        assert_eq!(coord.sessions.resident_count(), 2);

        assert_eq!(coord.variant_index(), 0);
        assert_eq!(coord.position(), 17);
        let VariantReaderTake::Ready(reader) = coord
            .take_prepared_variant_reader(transition)
            .expect("probe incoming")
        else {
            panic!("the exact Incremental reader must remain transferable without media");
        };
        assert_eq!(reader.transition(), transition);
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(coord.position(), 17);
        assert!(coord.abort_variant(transition));
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(0));
        assert_eq!(coord.position(), 17);
    }

    #[kithara::test(tokio)]
    async fn transition_demand_in_flight_names_a_planned_incoming_fetch() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        assert!(VariantControl::transition_demand_in_flight(
            coord.as_ref(),
            transition
        ));
    }

    #[kithara::test(tokio)]
    async fn transition_demand_in_flight_rejects_an_aborted_transition() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        assert!(coord.abort_variant(transition));

        assert!(!VariantControl::transition_demand_in_flight(
            coord.as_ref(),
            transition
        ));
    }

    #[kithara::test(tokio)]
    async fn transition_demand_in_flight_checks_full_init_only_header_when_partially_loaded() {
        let (coord, _bus, ctx, _abr_state) = switch_coord();
        let profile = ReaderProfile::new(
            ReaderInput::InitOnly,
            ReaderWarmup::None,
            NonZeroU64::new(32).expect("read-ahead bytes"),
        );
        let transition = prepare_incoming(&coord, profile)
            .expect("prepare incoming")
            .expect("pending switch");
        let mut commands = coord.dispatch_incoming(&ctx, 1);
        assert_eq!(commands.len(), 1);
        let mut command = commands.pop().expect("target fetch");
        let mut writer = command.take_writer().expect("streaming writer");
        writer(&[1; 7]).expect("partial header chunk");

        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("probe partial header"),
            VariantReaderTake::Preparing
        ));
        assert!(
            VariantControl::transition_demand_in_flight(coord.as_ref(), transition),
            "partially loaded InitOnly header must still report demand in flight"
        );

        writer(&[2; 93]).expect("remaining header bytes");
        command.take_on_complete().expect("completion handler")(100, None, None);
        assert!(
            !VariantControl::transition_demand_in_flight(coord.as_ref(), transition),
            "ready bytes do not represent a serviced source demand"
        );
        coord.abr.lock();
        for _ in 0..2 {
            assert!(matches!(
                coord
                    .take_prepared_variant_reader(transition)
                    .expect("locked reader"),
                VariantReaderTake::Deferred
            ));
            assert!(!VariantControl::transition_demand_in_flight(
                coord.as_ref(),
                transition
            ));
        }
        coord.abr.unlock();
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("ready reader"),
            VariantReaderTake::Ready(_)
        ));
        coord.abr.lock();
        for _ in 0..2 {
            assert_eq!(
                coord.promote_planned_variant(transition),
                VariantPromotion::Deferred
            );
            assert!(!VariantControl::transition_demand_in_flight(
                coord.as_ref(),
                transition
            ));
        }
        coord.abr.unlock();
    }

    #[kithara::test(tokio)]
    async fn incoming_readiness_tracks_required_bytes_not_delivery_chunks() {
        let (coord, _bus, ctx, abr_state) = switch_coord();
        coord.set_position(17);
        let profile = ReaderProfile::new(
            ReaderInput::InitOnly,
            ReaderWarmup::None,
            NonZeroU64::new(32).expect("read-ahead bytes"),
        );
        let transition = prepare_incoming(&coord, profile)
            .expect("prepare incoming")
            .expect("pending switch");
        let mut commands = coord.dispatch_incoming(&ctx, 1);
        assert_eq!(commands.len(), 1);
        let mut command = commands.pop().expect("target fetch");
        // With no separate init, the declared header covers the first media segment.
        assert_eq!(command.priority(), Some(RequestPriority::High));
        assert_eq!(command.url().as_str(), "https://example.com/v1-seg0.m4s");
        let mut writer = command.take_writer().expect("streaming writer");

        writer(&[1; 7]).expect("first delivery chunk");
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("probe partial incoming"),
            VariantReaderTake::Preparing
        ));

        writer(&[2; 25]).expect("second delivery chunk");
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("probe incomplete header after read-ahead bytes"),
            VariantReaderTake::Preparing
        ));
        writer(&[3; 68]).expect("remaining header bytes");
        command.take_on_complete().expect("completion handler")(100, None, None);
        let VariantReaderTake::Ready(reader) = coord
            .take_prepared_variant_reader(transition)
            .expect("take ready incoming")
        else {
            panic!("reader must become ready at the declared byte requirement");
        };
        assert_eq!(reader.transition(), transition);
        assert_eq!(reader.media_info().variant_index, Some(1));
        assert_eq!(reader.landing_time(), Duration::ZERO);
        let (plan, reader) = reader.split();
        assert_eq!(plan.transition(), transition);
        assert_eq!(plan.media_info().variant_index, Some(1));
        assert_eq!(plan.landing_time(), Duration::ZERO);
        let mut input = reader.into_inner();
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("take reader twice"),
            VariantReaderTake::Taken
        ));

        let mut first = [0_u8; 8];
        assert_eq!(input.read(&mut first).expect("read incoming"), first.len());
        assert_eq!(coord.position(), 17);
        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Promoted
        );
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(coord.variant_index(), 1);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(1));
        assert_eq!(coord.abr.current_variant_index(), Some(1));
        assert_eq!(coord.position(), first.len() as u64);

        let mut second = [0_u8; 8];
        assert_eq!(
            input.read(&mut second).expect("read promoted session"),
            second.len()
        );
        assert_eq!(coord.position(), (first.len() + second.len()) as u64);
    }

    #[kithara::test(tokio)]
    async fn incoming_reader_eviction_reaims_its_exact_segment() {
        let (coord, _bus, ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let mut command = coord
            .dispatch_incoming(&ctx, 1)
            .pop()
            .expect("initial incoming fetch");
        let mut writer = command.take_writer().expect("streaming writer");
        writer(&[1; 100]).expect("complete incoming segment");
        command.take_on_complete().expect("completion handler")(100, None, None);
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("take ready incoming"),
            VariantReaderTake::Ready(_)
        ));

        let key = ctx
            .scope
            .key(&AssetResource::Url(
                "https://example.com/v1-seg0.m4s".parse().expect("url"),
            ))
            .expect("incoming segment key");
        ctx.scope
            .store()
            .remove_resource(&key)
            .expect("evict incoming segment bytes");
        coord.broadcast_eviction(&ctx, &key, 0);

        let refetch = coord
            .dispatch_incoming(&ctx, 1)
            .pop()
            .expect("evicted incoming reader segment must be re-planned");
        assert_eq!(refetch.url().as_str(), "https://example.com/v1-seg0.m4s");
    }

    #[kithara::test(tokio)]
    async fn one_transition_rejects_a_different_reader_profile() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        let error = prepare_incoming(&coord, incremental_profile(64))
            .expect_err("profile mismatch must fail");
        assert!(matches!(
            error,
            StreamError::Source(SourceError::Io(ref error))
                if error.kind() == ErrorKind::InvalidInput
        ));
        let VariantReaderTake::Ready(reader) = coord
            .take_prepared_variant_reader(transition)
            .expect("original transition remains live")
        else {
            panic!("the exact Incremental reader must remain transferable without media");
        };
        assert_eq!(reader.transition(), transition);
        assert!(coord.abort_variant(transition));
    }

    #[kithara::test(tokio)]
    async fn stale_same_target_identity_cannot_disturb_newer_incoming() {
        let (coord, _bus, ctx, abr_state) = switch_coord();
        let stale = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare first incoming")
            .expect("first pending switch");
        let mut stale_command = coord
            .dispatch_incoming(&ctx, 1)
            .pop()
            .expect("first session fetch");
        let stale_cancel = stale_command
            .cancel()
            .expect("session fetch cancel")
            .clone();
        assert!(!stale_cancel.is_cancelled());

        renew_switch_intent(&abr_state);
        let current = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare replacement incoming")
            .expect("replacement pending switch");

        assert_ne!(stale.id(), current.id());
        assert!(stale_cancel.is_cancelled());
        stale_command.take_on_complete().expect("stale completion")(0, None, None);
        let current_command = coord
            .dispatch_incoming(&ctx, 1)
            .pop()
            .expect("replacement session fetch");
        let current_cancel = current_command
            .cancel()
            .expect("replacement fetch cancel")
            .clone();
        assert!(!current_cancel.is_cancelled());
        assert_eq!(
            coord.promote_planned_variant(stale),
            VariantPromotion::Stale
        );
        assert!(!coord.abort_variant(stale));
        assert!(!current_cancel.is_cancelled());
        let VariantReaderTake::Ready(reader) = coord
            .take_prepared_variant_reader(current)
            .expect("replacement remains live")
        else {
            panic!("the exact Incremental reader must remain transferable without media");
        };
        assert_eq!(reader.transition(), current);
        assert!(coord.abort_variant(current));
        assert!(current_cancel.is_cancelled());
    }

    /// Helpers of the peer tests whose callers are native-only.
    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use super::*;

        pub(super) fn sibling_coord(
            first: &Arc<TestHlsCoord>,
            ctx: &TestPlanCtx,
        ) -> (Arc<TestHlsCoord>, Vec<Arc<SegmentSlotState>>) {
            let signal = SizeSignal::new(
                Arc::new(kithara_platform::sync::CondvarGate::default()),
                Arc::new(OnceLock::new()),
            );
            let slots = [missing_slots(1), missing_slots(1)];
            let variants = [0, 1].map(|index| {
                VariantParts {
                    init: None,
                    segments: media_segments(ctx, &segment_urls(index, 1), &slots[index]),
                    codec: Some(AudioCodec::AacLc),
                    container: Some(ContainerFormat::Fmp4),
                }
                .into_variant(index, ctx, crate::variant::PlaylistTail::Complete)
            });
            let second = Arc::new(HlsCoord::new(
                HlsCoordEnv {
                    lane: SerialLane::default(),
                    cancel: first.cancel.child(),
                    signal,
                    scope: ctx.scope.clone(),
                    config: Arc::clone(&ctx.config),
                    look_ahead_segments: None,
                    emit: Arc::clone(&first.emit),
                },
                Arc::new(PlayheadState::new()),
                ActivityWriter::new(),
                first.abr.clone(),
                Arc::clone(&first.abr_state),
                variants.into(),
            ));
            (second, slots[0].clone())
        }

        pub(super) async fn occupy_lane(
            lane: &SerialLane,
        ) -> (std::sync::mpsc::Sender<()>, kithara_platform::LaneTask<()>) {
            let (entered, started) = kithara_platform::tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let worker = lane.spawn(move || {
                let _ = entered.send(());
                let _ = released.recv();
            });
            started.await.expect("lane occupied");
            (release, worker)
        }

        pub(super) fn activate_test_peer(
            coord: Arc<TestHlsCoord>,
        ) -> Arc<crate::peer::HlsPeer<crate::test_pools::TestPools>> {
            let peer = Arc::new(crate::peer::HlsPeer::new(
                coord.activity(),
                AbrMode::manual(0),
                coord.cancel.clone(),
            ));
            let (_evict, eviction_rx) = kithara_platform::tokio::sync::mpsc::unbounded_channel();
            peer.activate(coord, eviction_rx, None);
            peer
        }

        /// A peer parked on an unchanged dispatch generation re-plans only when it moves.
        /// So a transition changing served content must advance the generation.
        pub(super) fn dispatch_generation_after(
            coord: &Arc<TestHlsCoord>,
            act: impl FnOnce(),
        ) -> (u64, u64) {
            let _peer = activate_test_peer(Arc::clone(coord));
            let before = coord.dispatch_generation();
            act();
            (before, coord.dispatch_generation())
        }
    }

    #[kithara::test(tokio, native)]
    #[case::plan_absent(false, false)]
    #[case::prepare_absent(true, false)]
    #[case::plan_replaced(false, true)]
    #[case::prepare_replaced(true, true)]
    async fn discarding_an_incoming_reader_reopens_the_peer(
        #[case] preparing: bool,
        #[case] replaced: bool,
    ) {
        let (coord, _, _, abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("incoming transition");
        let plan = coord
            .plan_variant_reader(None)
            .expect("existing plan")
            .expect("incoming reader plan");
        assert_eq!(plan.transition(), transition);
        if replaced {
            renew_switch_intent(&abr_state);
        } else {
            abr_state.request_target(VariantIndex::new(0), AbrReason::ManualOverride);
        }
        let (before, after) = native::dispatch_generation_after(&coord, || {
            if preparing {
                assert!(
                    coord
                        .prepare_planned_variant_reader(plan, incremental_profile(32))
                        .expect("discard stale prepared reader")
                        .is_none()
                );
            } else {
                let result = coord.plan_variant_reader(None).expect("replan");
                assert_eq!(result.is_some(), replaced);
            }
        });
        assert!(!coord.has_incoming());
        assert_ne!(before, after, "discard left the peer parked");
    }

    #[kithara::test(tokio, native)]
    async fn discarding_an_incoming_reader_reopens_the_peer_on_failed_prepare() {
        let (coord, _, ctx, abr_state) = switch_coord();
        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("incoming transition");
        renew_switch_intent(&abr_state);
        let (other, _) = native::sibling_coord(&coord, &ctx);
        let plan = other
            .plan_variant_reader(None)
            .expect("replacement plan")
            .expect("replacement reader");
        let invalid = VariantReaderPlan::new(
            plan.transition(),
            MediaInfo::builder().container(ContainerFormat::Wav).build(),
            plan.landing_time(),
        );
        let (before, after) = native::dispatch_generation_after(&coord, || {
            assert!(
                coord
                    .prepare_planned_variant_reader(invalid, incremental_profile(32))
                    .is_err()
            );
        });
        assert!(!coord.has_incoming());
        assert_ne!(before, after, "failed preparation discarded without a wake");
    }

    #[kithara::test(tokio, native)]
    async fn aborting_the_incoming_variant_reopens_a_parked_peer() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        let (before, after) =
            native::dispatch_generation_after(&coord, || assert!(coord.abort_variant(transition)));

        assert_ne!(before, after, "abort left the peer parked");
    }

    #[kithara::test(tokio, native)]
    async fn taking_the_prepared_reader_reopens_a_parked_peer() {
        let (coord, _bus, ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let mut command = coord
            .dispatch_incoming(&ctx, 1)
            .pop()
            .expect("incoming fetch");
        command.take_writer().expect("streaming writer")(&[1; 32]).expect("construction bytes");

        let (before, after) = native::dispatch_generation_after(&coord, || {
            assert!(matches!(
                coord
                    .take_prepared_variant_reader(transition)
                    .expect("take ready reader"),
                VariantReaderTake::Ready(_)
            ));
        });

        assert_ne!(before, after, "taking the reader left the peer parked");
    }

    #[kithara::test(tokio, native)]
    async fn promoting_the_incoming_variant_reopens_a_parked_peer() {
        let (coord, _bus, ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        take_ready_incremental_reader(&coord, &ctx, transition);

        let (before, after) = native::dispatch_generation_after(&coord, || {
            assert_eq!(
                coord.promote_planned_variant(transition),
                VariantPromotion::Promoted
            );
        });

        assert_ne!(before, after, "promotion left the peer parked");
    }

    #[kithara::test(tokio, native)]
    async fn a_deferred_promotion_leaves_the_peer_parked() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        let (before, after) = native::dispatch_generation_after(&coord, || {
            assert_eq!(
                coord.promote_planned_variant(transition),
                VariantPromotion::Deferred
            );
        });

        assert_eq!(before, after, "a deferral changed nothing the peer serves");
    }

    #[kithara::test(tokio, native)]
    async fn seeking_to_a_time_reopens_a_parked_peer() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();

        let (before, after) = native::dispatch_generation_after(&coord, || {
            coord
                .seek_time_anchor(Duration::from_millis(100))
                .expect("seek inside the first segment");
        });

        assert_ne!(before, after, "a seek left the peer parked");
    }

    #[kithara::test(tokio)]
    async fn aborted_exact_intent_keeps_its_claim_without_switching() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        assert!(coord.abort_variant(transition));

        abr_state.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
        assert!(!coord.has_incoming());
        assert_eq!(coord.variant_index(), 0);
        assert!(coord.abr.claim_pending_decision().is_some());
    }

    #[kithara::test(tokio)]
    async fn a_locked_transition_keeps_its_incoming_and_defers_promotion() {
        let (coord, _bus, ctx, abr_state) = switch_coord();
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan incoming")
            .expect("pending switch");
        let transition = plan.transition();
        let landing_time = plan.landing_time();
        coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        coord.playhead_write().set_position(Duration::from_secs(9));
        take_ready_incremental_reader(&coord, &ctx, transition);

        coord.abr.lock();
        let locked = coord
            .plan_variant_reader(None)
            .expect("locked plan")
            .expect("locked incoming");
        assert_eq!(locked.landing_time(), landing_time);
        assert_eq!(
            coord
                .prepare_planned_variant_reader(locked, incremental_profile(32))
                .expect("locked preparation probe"),
            Some(transition)
        );
        assert!(coord.has_incoming());
        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Deferred
        );
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(0));
        assert_eq!(coord.sessions.resident_count(), 2);

        coord.abr.unlock();
        let ready = coord
            .plan_variant_reader(None)
            .expect("ready plan")
            .expect("ready incoming");
        assert_eq!(ready.landing_time(), landing_time);
        assert_eq!(
            coord
                .prepare_planned_variant_reader(ready, incremental_profile(32))
                .expect("unlocked preparation probe"),
            Some(transition)
        );
        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Promoted
        );
        assert_eq!(coord.variant_index(), 1);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(1));
        assert_eq!(coord.sessions.resident_count(), 1);
    }

    #[kithara::test(tokio)]
    async fn a_withdrawn_abr_request_drops_the_incoming_and_keeps_the_pair() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        assert!(abr_state.abort_pending(transition.id().abr_ticket()));

        assert_eq!(
            coord.plan_variant_reader(None).expect("withdrawn request"),
            None
        );
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(0));
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(coord.sessions.resident_count(), 1);
        assert!(coord.sessions.incoming_session().is_none());
    }

    #[kithara::test(tokio)]
    async fn locked_exact_intent_rejects_a_reader_profile_change() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        coord.abr.lock();

        let error = prepare_incoming(&coord, incremental_profile(64))
            .expect_err("one transition cannot change reader profile while locked");

        assert!(matches!(
            error,
            StreamError::Source(SourceError::Io(ref error))
                if error.kind() == ErrorKind::InvalidInput
        ));
        assert!(coord.has_incoming());
    }

    #[kithara::test(tokio)]
    async fn locked_exact_intent_rejects_a_different_reader_plan() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan incoming")
            .expect("pending switch");
        let transition = plan.transition();
        let media_info = plan.media_info().clone();
        coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        coord.abr.lock();

        let mismatched = VariantReaderPlan::new(transition, media_info, Duration::from_secs(1));
        let error = coord
            .prepare_planned_variant_reader(mismatched, incremental_profile(32))
            .expect_err("one transition cannot change reader plan while locked");

        assert!(matches!(
            error,
            StreamError::Source(SourceError::Io(ref error))
                if error.kind() == ErrorKind::InvalidInput
        ));
        assert!(coord.has_incoming());
    }

    #[kithara::test(tokio)]
    async fn locked_plan_drops_an_incoming_from_an_old_seek_epoch() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan incoming")
            .expect("pending switch");
        coord
            .prepare_planned_variant_reader(plan, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        coord.abr.lock();

        coord.prepare_for_seek();

        assert_eq!(
            coord.plan_variant_reader(None).expect("reject old epoch"),
            None
        );
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(abr_state.pending_target(), Some(VariantIndex::new(1)));
    }

    #[kithara::test(tokio)]
    async fn ready_stale_plan_drops_old_epoch_incoming_without_deleting_selection() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let claim = coord
            .abr
            .claim_pending_decision()
            .expect("selection remains pending");
        coord.prepare_for_seek();
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(abr_state.current_variant_index(), VariantIndex::new(0));
        assert!(matches!(
            coord
                .take_prepared_variant_reader(transition)
                .expect("retired reader"),
            VariantReaderTake::Stale
        ));
        assert_eq!(coord.sessions.resident_count(), 1);
        assert_eq!(coord.abr.claim_pending_decision(), Some(claim));
    }

    #[kithara::test(tokio)]
    async fn exact_session_mode_accepts_intent_created_before_coord() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let plan = coord
            .plan_variant_reader(None)
            .expect("plan pre-existing exact intent")
            .expect("fixture requested target before coord construction");

        assert_eq!(plan.transition().active_variant(), VariantIndex::new(0));
        assert_eq!(plan.transition().incoming_variant(), VariantIndex::new(1));
        assert_eq!(coord.variant_index(), 0);
    }

    #[kithara::test(tokio)]
    async fn terminal_exact_preparation_error_aborts_its_claim() {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        abr_state.set_mode(AbrMode::Auto(Some(VariantIndex::new(0))));
        abr_state.request_target(VariantIndex::new(9), AbrReason::UpSwitch);

        let error = prepare_incoming(&coord, incremental_profile(32))
            .expect_err("unknown target must fail");
        assert!(matches!(
            error,
            StreamError::Source(SourceError::VariantNotFound(_))
        ));
        assert!(coord.abr.claim_pending_decision().is_none());
        assert_eq!(coord.variant_index(), 0);
    }

    #[kithara::test(tokio)]
    async fn active_seek_anchor_updates_the_session_cursor() {
        let (coord, _bus, _ctx, _abr_state) = switch_coord();
        let deferred = Arc::new(DeferredWake::default());
        coord.set_peer_wake(
            Arc::clone(&deferred),
            Arc::new(CountingWake::default()) as Arc<dyn WorkerWake>,
        );
        coord.set_position(17);

        let anchor = ByteMap::anchor_at_time(coord.as_ref(), Duration::from_secs(1))
            .expect("resolve seek anchor")
            .expect("segmented source anchor");

        assert_eq!(anchor.byte_offset, 0);
        assert_eq!(coord.position(), anchor.byte_offset);

        let session = coord.active_session();
        coord.set_position(17);
        let fixed = HlsSessionReader::open(
            Arc::clone(&session),
            session.new_reader_control(),
            None,
            Arc::clone(&coord.emit),
        );
        deferred.flush();
        assert!(
            !deferred.flush(),
            "fixture wake is drained before the fixed anchor"
        );
        let fixed_anchor = fixed
            .byte_map()
            .expect("fixed active byte map")
            .anchor_at_time(Duration::from_secs(1))
            .expect("fixed active seek anchor")
            .expect("fixed active segmented anchor");
        assert_eq!(fixed_anchor.byte_offset, anchor.byte_offset);
        assert_eq!(coord.position(), fixed_anchor.byte_offset);
        assert!(
            deferred.flush(),
            "the fixed active anchor must arm its own peer"
        );
        assert!(!deferred.flush(), "the anchor wake is delivered once");
    }

    struct ReadEntered {
        entered: Notify,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl WorkerWake for ReadEntered {
        fn defer(&self) {
            self.entered.notify_one();
        }

        fn wake(&self) {
            let release = self.release.lock().take();
            if let Some(release) = release {
                self.entered.notify_one();
                let _ = release.recv();
            }
        }
    }

    struct ReaderStream;

    impl StreamType for ReaderStream {
        type Config = HlsSource<crate::test_pools::TestPools>;
        type Events = HlsEvent;
        type Source = Self::Config;

        async fn create(config: Self::Config) -> Result<Self::Source, SourceError> {
            Ok(config)
        }
    }

    struct TestReaderInput {
        stream: Stream<ReaderStream>,
        gate: ConstructionGate,
        control: ReaderControl,
    }

    impl Read for TestReaderInput {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.gate.is_armed() || self.control.is_blocking() {
                self.stream.read_with_control(bytes, Some(&self.control))
            } else {
                self.stream.probe_read(bytes)
            }
        }
    }

    impl Seek for TestReaderInput {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if self.gate.is_armed() || self.control.is_blocking() {
                self.stream.seek_with_control(pos, Some(&self.control))
            } else {
                let position = resolve_seek_target(pos, self.stream.position(), self.stream.len())?;
                self.stream.set_position(position);
                Ok(position)
            }
        }
    }

    async fn open_active_test_reader(coord: &Arc<TestHlsCoord>) -> OpenedReader {
        let source = HlsSource::new(
            Arc::clone(coord),
            Arc::clone(&coord.emit),
            CancelScope::new(Some(coord.cancel.clone())),
        );
        let mut stream = Stream::<ReaderStream>::new(source)
            .await
            .expect("real HLS source adapter");
        let len = stream.len();
        let map = stream.byte_map();
        let sink = stream.take_reader_event_sink();
        let gate = ConstructionGate::default();
        let control = ReaderControl::new(Some(coord.cancel.clone()));
        let input = TestReaderInput {
            stream,
            gate: gate.clone(),
            control: control.clone(),
        };
        let opened = OpenedReader::new(input, len, map, Some(gate), control, sink);
        coord.bind_active_reader(opened)
    }

    async fn assert_active_reader_stays_pinned() {
        use kithara_stream::ReaderEventSink as _;

        let (coord, bus, ctx, _abr) = switch_coord();
        coord.set_position(17);
        let mut events = bus.subscribe();
        let mut opened = open_active_test_reader(&coord).await;
        let retired_control = opened.control();
        let retired_map = opened.byte_map().expect("fixed outgoing byte map");
        let mut retired_sink = opened.take_event_sink().expect("fixed outgoing event sink");
        let mut active_sink =
            crate::reader::HlsReaderEventSink::new(Arc::clone(&coord.emit), Arc::clone(&coord));
        active_sink.on_seek(ReaderSeekSignal::Landed {
            landed_byte: Some(17),
            preroll: PrerollHint::NotNeeded,
        });
        let retired_gate = opened
            .construction_gate()
            .expect("outgoing construction gate");
        retired_gate.arm();
        let mut reader = opened.into_inner();
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let mut command = coord.dispatch_incoming(&ctx, 1).pop().expect("V1 fetch");
        command.take_writer().expect("V1 writer")(&[0x5c; 100]).expect("V1 bytes");
        command.take_on_complete().expect("V1 completion")(100, None, None);
        let VariantReaderTake::Ready(incoming) = coord
            .take_prepared_variant_reader(transition)
            .expect("transfer V1 reader")
        else {
            panic!("resident V1 bytes must yield its exact reader");
        };
        let (_plan, incoming) = incoming.split();
        let (release, released) = mpsc::channel::<()>();
        let entered = Arc::new(ReadEntered {
            entered: Notify::default(),
            release: Mutex::new(Some(released)),
        });
        coord.set_peer_wake(Arc::new(DeferredWake::default()), entered.clone());
        let (complete, completion) = mpsc::channel();
        let runtime = Handle::try_current().expect("reader test runtime");
        let owner = spawn_blocking_on(&runtime, move || {
            let mut bytes = [0xa5; 16];
            let result = reader.read(&mut bytes);
            let _ = complete.send((result, bytes));
        });
        let parked = timeout(Duration::from_secs(1), entered.entered.notified()).await;
        let before = completion.try_recv();
        let was_pending = matches!(before, Err(mpsc::TryRecvError::Empty));
        let promotion = coord.promote_planned_variant(transition);
        let promoted_position = coord.position();
        drop(release);
        let joined = owner.await;
        let (result, bytes) = before
            .or_else(|_| completion.try_recv())
            .expect("retired outgoing read must return");

        assert!(parked.is_ok());
        assert!(was_pending);
        assert!(joined.is_ok());
        assert_eq!(promotion, VariantPromotion::Promoted);
        assert_eq!(promoted_position, 0);
        assert_eq!(coord.variant_index(), 1);
        assert_eq!(coord.position(), promoted_position);
        assert_eq!(bytes, [0xa5; 16]);
        let error = result.expect_err("an outgoing read cannot consume the promoted session");
        assert_eq!(
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<PendingReason>()),
            Some(&PendingReason::SessionRetired)
        );
        assert_eq!(
            retired_map
                .segment_at_index(0)
                .expect("V0 descriptor")
                .variant_index,
            0
        );
        retired_sink.on_seek(ReaderSeekSignal::Landed {
            landed_byte: Some(17),
            preroll: PrerollHint::NotNeeded,
        });
        retired_sink.flush();
        let seeks = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                HlsEvent::ReaderSeek { variant, .. } => Some(variant),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(seeks, [Some(0), Some(0)]);
        retired_control.cancel();
        let cancelled = open_active_test_reader(&coord).await;
        let cancelled_control = cancelled.control();
        let cancelled_gate = cancelled.construction_gate().expect("first V1 gate");
        cancelled_gate.arm();
        cancelled_control.cancel();
        let mut cancelled = cancelled.into_inner();
        let error = cancelled
            .read(&mut [0; 16])
            .expect_err("generation cancellation reaches its input");
        assert_eq!(
            error
                .get_ref()
                .and_then(|error| error.downcast_ref::<PendingReason>()),
            Some(&PendingReason::SessionRetired)
        );
        assert_eq!(coord.position(), promoted_position);
        let reopened = open_active_test_reader(&coord).await;
        assert!(!reopened.control().is_cancelled());
        assert!(!reopened.construction_gate().expect("fresh gate").is_armed());
        assert!(cancelled_gate.is_armed());
        assert!(retired_gate.is_armed());
        assert_eq!(
            reopened
                .byte_map()
                .expect("V1 map")
                .segment_at_index(0)
                .expect("V1 descriptor")
                .variant_index,
            1
        );
        let mut reopened = reopened.into_inner();
        let mut bytes = [0; 16];
        assert_eq!(
            reopened.read(&mut bytes).expect("fresh reader serves V1"),
            16
        );
        assert_eq!(bytes, [0x5c; 16]);
        assert_eq!(coord.position(), promoted_position + 16);
        drop(incoming);
    }

    #[kithara::test(tokio)]
    async fn seek_aborts_the_exact_incoming_session() {
        for seek in [true, false] {
            let (coord, _bus, _ctx, _abr_state) = switch_coord();
            let transition = prepare_incoming(&coord, incremental_profile(32))
                .expect("prepare incoming")
                .expect("pending switch");
            let VariantReaderTake::Ready(opened) = coord
                .take_prepared_variant_reader(transition)
                .expect("transfer the incremental reader without media bytes")
            else {
                panic!("Incremental construction must not wait for media");
            };
            let (_, reader) = opened.split();
            let gate = reader
                .construction_gate()
                .expect("real HLS construction gate");
            gate.arm();
            let mut reader = reader.into_inner();
            let (release, released) = mpsc::channel::<()>();
            let entered = Arc::new(ReadEntered {
                entered: Notify::default(),
                release: Mutex::new(Some(released)),
            });
            coord.set_peer_wake(Arc::new(DeferredWake::default()), entered.clone());
            let (complete, completion) = mpsc::channel();
            let runtime = Handle::try_current().expect("reader test runtime");
            let owner = spawn_blocking_on(&runtime, move || {
                let mut bytes = [0xa5; 16];
                let result = reader.read(&mut bytes);
                let _ = complete.send((result, bytes));
            });
            let entered = timeout(Duration::from_secs(1), entered.entered.notified()).await;
            let before_abort = completion.try_recv();
            let exact_abort = if seek {
                coord.prepare_for_seek();
                None
            } else {
                Some(VariantControl::abort_variant(coord.as_ref(), transition))
            };
            drop(release);
            let joined = owner.await;
            gate.disarm();
            let was_pending = matches!(before_abort, Err(mpsc::TryRecvError::Empty));
            let (result, bytes) = before_abort
                .or_else(|_| completion.try_recv())
                .expect("aborted real construction read must return");

            assert!(
                entered.is_ok(),
                "real reader must reach its unavailable-range probe"
            );
            assert!(
                was_pending,
                "real construction read must remain pending before abort"
            );
            assert!(joined.is_ok());
            assert!(exact_abort.is_none_or(|aborted| aborted));
            let error = result.expect_err("cancelled construction read must not produce PCM bytes");
            assert!(matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<PendingReason>()),
                Some(
                    PendingReason::SessionRetired
                        | PendingReason::NotReady(NotReadyCause::WaitInterrupted)
                )
            ));
            assert_eq!(bytes, [0xa5; 16]);
            assert!(matches!(
                coord
                    .take_prepared_variant_reader(transition)
                    .expect("probe stale incoming"),
                VariantReaderTake::Stale
            ));
            assert_eq!(coord.variant_index(), 0);
        }
        assert_active_reader_stays_pinned().await;
    }

    #[kithara::test(tokio)]
    #[case::manual(false)]
    #[case::automatic(true)]
    async fn seek_replaces_the_session_without_deleting_the_selection(#[case] automatic: bool) {
        let (coord, _bus, _ctx, abr_state) = switch_coord();
        if automatic {
            abr_state.set_mode(AbrMode::Auto(Some(VariantIndex::new(0))));
            abr_state.request_target(VariantIndex::new(1), AbrReason::UpSwitch);
        }
        let claim = coord.abr.claim_pending_decision().expect("selection claim");
        let stale = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        let retired = coord.sessions.incoming_session().expect("prepared session");
        coord.prepare_for_seek();

        assert_eq!(coord.abr.claim_pending_decision(), Some(claim));
        let replacement = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare replacement")
            .expect("selection survives seek");
        assert_eq!(replacement.id().abr_ticket(), stale.id().abr_ticket());
        assert!(matches!(
            retired.wait_range(0..1, Some(Duration::ZERO), None),
            Ok(WaitOutcome::Interrupted)
        ));
        assert!(!Arc::ptr_eq(
            &retired,
            &coord
                .sessions
                .incoming_session()
                .expect("replacement session")
        ));
    }

    #[kithara::test(tokio)]
    async fn seek_epoch_rejects_taken_generation_and_preserves_its_selection() {
        let (coord, _bus, ctx, _abr_state) = switch_coord();
        let claim = coord
            .abr
            .claim_pending_decision()
            .expect("manual selection claim");
        let stale = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        take_ready_incremental_reader(&coord, &ctx, stale);

        let retired = coord.sessions.incoming_session().expect("prepared session");
        coord.prepare_for_seek();

        assert_eq!(
            coord.promote_planned_variant(stale),
            VariantPromotion::Stale
        );
        assert_eq!(coord.variant_index(), 0);
        assert_eq!(coord.abr.claim_pending_decision(), Some(claim));
        let replacement = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare replacement")
            .expect("manual selection survives epoch change");
        assert_eq!(replacement.id().abr_ticket(), stale.id().abr_ticket());
        assert!(matches!(
            retired.wait_range(0..1, Some(Duration::ZERO), None),
            Ok(WaitOutcome::Interrupted)
        ));
    }

    fn v0_seg_idx(cmd: &kithara_download::FetchCmd) -> u32 {
        cmd.url()
            .path()
            .trim_start_matches("/v0-seg")
            .trim_end_matches(".m4s")
            .parse()
            .expect("v0 segment url")
    }

    #[kithara::test(tokio)]
    async fn seek_preserves_active_fetches_until_their_bytes_commit() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        let mut commands = coord.dispatch_active(&ctx, 6);
        assert_eq!(commands.len(), 6);

        let anchor = coord
            .seek_time_anchor(Duration::from_secs(4))
            .expect("same-variant seek")
            .expect("seek anchor");
        assert_eq!(anchor.segment_index, Some(2));

        assert!(commands.iter().all(|command| {
            !command
                .cancel()
                .expect("session fetch has cancellation")
                .is_cancelled()
        }));
        assert!(!matches!(
            coord
                .active_session()
                .wait_range(0..1, Some(Duration::ZERO), None),
            Ok(WaitOutcome::Interrupted)
        ));
        let command = commands
            .iter_mut()
            .find(|command| v0_seg_idx(command) == 2)
            .expect("the original target fetch");
        let mut writer = command.take_writer().expect("original body writer");
        writer(&[7; 100]).expect("post-seek body delivery");
        command.take_on_complete().expect("original completion")(100, None, None);
        let mut bytes = [0; 8];
        assert!(matches!(
            coord
                .read_at(anchor.byte_offset, &mut bytes)
                .expect("cached target"),
            ReadOutcome::Bytes(_)
        ));
        assert_eq!(bytes, [7; 8]);
        coord.active_session().abort();
        assert!(commands.iter().all(|command| {
            command
                .cancel()
                .expect("session fetch has cancellation")
                .is_cancelled()
        }));
    }

    /// Installing the incoming slot retires the outgoing session's look-ahead.
    /// Those fetches hold capacity needed for construction and lie past the latched cut.
    /// Five in-flight prefetches stalled an urgent down-switch construction for seconds.
    #[kithara::test(tokio)]
    async fn prepare_retires_the_outgoing_lookahead() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        let cmds = coord.dispatch_active(&ctx, 10);
        assert_eq!(cmds.len(), 6, "precondition: the look-ahead is in flight");

        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        for cmd in &cmds {
            let seg = v0_seg_idx(cmd);
            if seg <= 1 {
                continue;
            }
            assert!(
                cmd.cancel()
                    .expect("segment cmd carries a cancel token")
                    .is_cancelled(),
                "outgoing look-ahead fetch for segment {seg} must be retired"
            );
        }
    }

    #[kithara::test(tokio)]
    async fn preparing_a_transition_keeps_fetches_the_reader_now_owes() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        let commands = coord.dispatch_active(&ctx, 6);
        assert_eq!(commands.len(), 6);

        coord.set_position(300);
        assert_eq!(coord.find_at_offset(300), Some((3, 300, 100)));
        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        for command in &commands {
            let segment = v0_seg_idx(command);
            if (3..=4).contains(&segment) {
                assert!(
                    !command.cancel().expect("fetch cancellation").is_cancelled(),
                    "segment {segment} became owed after its initial look-ahead dispatch"
                );
            }
        }
    }

    #[kithara::test(tokio)]
    async fn dispatch_started_before_prepare_retires_lookahead_before_publication() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        let session = coord.active_session();
        assert!(!coord.has_incoming());

        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");

        let commands = session.dispatch(&ctx, 6);
        assert_eq!(commands.len(), 6);
        coord.retire_outgoing_lookahead(&session);

        for command in &commands {
            let segment = v0_seg_idx(command);
            assert_eq!(
                command.cancel().expect("fetch cancellation").is_cancelled(),
                segment > 1,
                "publication must recheck a transition installed after dispatch began"
            );
        }
    }

    /// While the incoming slot exists, the audible session re-dispatches only its owed window.
    /// Refilling look-ahead on the next poll would starve construction again.
    #[kithara::test(tokio)]
    async fn dispatch_active_is_capped_while_a_transition_builds() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        let cmds = coord.dispatch_active(&ctx, 10);
        assert_eq!(cmds.len(), 6, "precondition: the look-ahead is in flight");
        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        drop(cmds);

        let refill = coord.dispatch_active(&ctx, 10);

        let beyond: Vec<u32> = refill
            .iter()
            .map(v0_seg_idx)
            .filter(|seg| *seg > 1)
            .collect();
        assert!(
            beyond.is_empty(),
            "capped dispatch re-emitted look-ahead segments {beyond:?}"
        );
    }

    /// Counting data-arrival wake - the observable end of a wake install.
    #[derive(Default)]
    struct CountingWake {
        woken: AtomicUsize,
    }

    impl CountingWake {
        fn count(&self) -> usize {
            self.woken.load(Ordering::Acquire)
        }
    }

    impl WorkerWake for CountingWake {
        fn defer(&self) {}

        fn wake(&self) {
            self.woken.fetch_add(1, Ordering::Release);
        }
    }

    /// Deliver every dispatched active-variant segment in full, so the layout
    /// carries exact sizes and the bytes are readable.
    fn deliver_active(coord: &TestHlsCoord, ctx: &TestPlanCtx, budget: usize) {
        for mut cmd in coord.dispatch_active(ctx, budget) {
            let mut writer = cmd.take_writer().expect("streaming writer");
            writer(&[7; 100]).expect("segment body");
            cmd.take_on_complete().expect("completion handler")(100, None, None);
        }
        coord.refresh_cached();
    }

    fn v0_segment_key(ctx: &TestPlanCtx, idx: u32) -> ResourceKey {
        ctx.scope
            .key(&AssetResource::Url(
                format!("https://example.com/v0-seg{idx}.m4s")
                    .parse()
                    .expect("url"),
            ))
            .expect("segment key")
    }

    #[kithara::test(tokio)]
    async fn find_at_offset_addresses_the_segment_that_owns_the_byte() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        assert_eq!(coord.find_at_offset(250), Some((2, 200, 100)));
    }

    #[kithara::test(tokio)]
    async fn find_at_offset_is_none_past_the_last_segment() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        assert_eq!(coord.find_at_offset(600), None);
    }

    #[kithara::test(tokio)]
    async fn demand_segment_at_offset_names_the_segment_that_owns_the_cursor() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        assert_eq!(coord.demand_segment_at_offset(250), Some(2));
    }

    #[kithara::test(tokio)]
    async fn demand_segment_at_offset_is_none_past_the_last_segment() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        assert_eq!(coord.demand_segment_at_offset(600), None);
    }

    #[kithara::test(tokio)]
    async fn byte_map_resolves_the_segment_holding_a_byte() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        let descriptor =
            ByteMap::segment_at_byte(coord.as_ref(), 250).expect("byte 250 is inside segment 2");

        assert_eq!(descriptor.segment_index, 2);
        assert_eq!(descriptor.byte_range, 200..300);
    }

    #[kithara::test(tokio)]
    async fn byte_map_resolves_the_segment_after_a_byte() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        let descriptor = ByteMap::segment_after_byte(coord.as_ref(), 50)
            .expect("segment 1 follows a byte inside segment 0");

        assert_eq!(descriptor.segment_index, 1);
        assert_eq!(descriptor.byte_range, 100..200);
    }

    #[kithara::test(tokio)]
    async fn byte_map_resolves_a_segment_by_index() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        let descriptor = ByteMap::segment_at_index(coord.as_ref(), 3).expect("segment 3 exists");

        assert_eq!(descriptor.byte_range, 300..400);
    }

    #[kithara::test(tokio)]
    async fn byte_map_resolves_a_segment_by_decode_time() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        let descriptor = ByteMap::segment_at_time(coord.as_ref(), Duration::from_secs(5))
            .expect("five seconds lands in segment 2");

        assert_eq!(descriptor.segment_index, 2);
        assert_eq!(descriptor.decode_time, Duration::from_secs(4));
    }

    #[kithara::test(tokio)]
    async fn phase_at_is_ready_once_the_segment_bytes_land() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 1);

        assert_eq!(coord.phase_at(0..1), SourcePhase::Ready);
    }

    #[kithara::test(tokio)]
    async fn probe_phase_reads_the_range_under_the_cursor() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 1);
        coord.set_position(0);
        let probe = HlsProbe::new(Arc::clone(&coord));

        assert_eq!(probe.phase(), SourcePhase::Ready);
    }

    #[kithara::test(tokio)]
    async fn probe_vends_the_coord_as_its_byte_map() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        let probe = HlsProbe::new(Arc::clone(&coord));

        let map = probe
            .byte_map()
            .expect("a segmented source vends a byte map");

        assert_eq!(
            map.segment_at_index(3).expect("segment 3").byte_range,
            300..400
        );
    }

    #[kithara::test(tokio)]
    async fn prepare_for_seek_wakes_a_reader_parked_on_the_pre_seek_range() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let signal = coord.signal();
        let before = signal.current();

        coord.prepare_for_seek();

        assert!(
            signal.current() > before,
            "a repositioned active variant must re-arm the readiness gate"
        );
    }

    #[kithara::test(tokio)]
    async fn reconcile_escape_marks_a_reader_stalled_at_a_clean_boundary() {
        let (coord, _bus, ctx, _abr, slots) = switch_coord_slots(AbrReason::ManualOverride, 6, 1);
        coord.variants[0].rebuild(&ctx, 0);
        let _in_flight = coord.dispatch_active(&ctx, 1);
        slots[0].mark_slow();
        coord.set_position(0);

        assert!(coord.reconcile_escape(0));
        assert!(coord.abr.is_escaping());
    }

    #[kithara::test(tokio)]
    async fn reconcile_escape_holds_the_mark_while_the_stall_persists() {
        let (coord, _bus, ctx, _abr, slots) = switch_coord_slots(AbrReason::ManualOverride, 6, 1);
        coord.variants[0].rebuild(&ctx, 0);
        let _in_flight = coord.dispatch_active(&ctx, 1);
        slots[0].mark_slow();
        coord.set_position(0);
        coord.abr.mark_escape();

        assert!(!coord.reconcile_escape(0), "the rising edge already passed");
        assert!(coord.abr.is_escaping());
    }

    #[kithara::test(tokio)]
    async fn reconcile_escape_clears_the_mark_once_the_stall_lifts() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.abr.mark_escape();

        assert!(!coord.reconcile_escape(0));
        assert!(!coord.abr.is_escaping());
    }

    #[kithara::test(tokio)]
    async fn reconcile_escape_leaves_a_delivering_reader_unmarked() {
        let (coord, _bus, _ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);

        assert!(!coord.reconcile_escape(0));
        assert!(!coord.abr.is_escaping());
    }

    #[kithara::test(tokio)]
    async fn seek_epoch_handle_reads_the_live_epoch() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let handle = coord.activity();
        let mut writer = coord.take_activity_writer().expect("sole activity writer");

        coord.prepare_for_seek();

        writer.set_playing(true);
        assert!(handle.is_playing(), "the chain publishes playback activity");
        assert!(coord.activity().is_playing());
    }

    #[kithara::test(tokio)]
    async fn set_worker_wake_installs_the_data_arrival_wake() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let wake = Arc::new(CountingWake::default());

        coord.set_worker_wake(Arc::clone(&wake) as Arc<dyn WorkerWake>);
        coord.signal().fire();

        assert_eq!(wake.count(), 1);
    }

    #[kithara::test(tokio)]
    async fn set_peer_wake_installs_the_direct_peer_poll_wake() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let direct = Arc::new(CountingWake::default());

        coord.set_peer_wake(
            Arc::new(DeferredWake::default()),
            Arc::clone(&direct) as Arc<dyn WorkerWake>,
        );
        coord.signal().wake_peer();

        assert_eq!(direct.count(), 1);
    }

    #[kithara::test(tokio)]
    async fn set_peer_wake_installs_the_deferred_peer_wake() {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        let deferred = Arc::new(DeferredWake::default());

        coord.set_peer_wake(
            Arc::clone(&deferred),
            Arc::new(CountingWake::default()) as Arc<dyn WorkerWake>,
        );
        coord.signal().arm_peer();

        assert!(deferred.flush(), "the armed peer wake must be deliverable");
    }

    #[kithara::test(tokio)]
    #[case::no_holder(false)]
    #[case::other_holder(true)]
    async fn prepare_for_seek_leaves_the_abr_lock_to_its_holder(#[case] other_holder: bool) {
        let (coord, _bus, _ctx, _abr) = switch_coord();
        if other_holder {
            coord.abr.lock();
            coord.prepare_for_seek();
            assert!(coord.abr.is_locked());
            coord.abr.unlock();
            assert!(!coord.abr.is_locked());
        } else {
            coord.prepare_for_seek();
            coord.prepare_for_seek();
            assert!(!coord.abr.is_locked());
            let plan = coord
                .plan_variant_reader(None)
                .expect("plan after seek")
                .expect("selection survives seek");
            assert_eq!(plan.transition().incoming_variant(), VariantIndex::new(1));
        }
    }

    #[kithara::test(tokio)]
    async fn eviction_rebuilds_the_active_reader_from_its_own_cursor() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 6);
        coord.variants[0].rebuild(&ctx, 2);
        let key = v0_segment_key(&ctx, 0);
        ctx.scope
            .store()
            .remove_resource(&key)
            .expect("evict the active segment bytes");

        coord.broadcast_eviction(&ctx, &key, 0);

        let planned: Vec<u32> = coord
            .dispatch_active(&ctx, 6)
            .iter()
            .map(v0_seg_idx)
            .collect();
        assert!(
            planned.contains(&0),
            "the evicted segment must be re-planned from the reader cursor: {planned:?}"
        );
    }

    #[kithara::test(tokio)]
    async fn eviction_elsewhere_leaves_the_active_reader_alone() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild(&ctx, 2);
        let foreign = ctx
            .scope
            .key(&AssetResource::Url(
                "https://example.com/v1-seg0.m4s".parse().expect("url"),
            ))
            .expect("incoming segment key");

        coord.broadcast_eviction(&ctx, &foreign, 0);

        let planned: Vec<u32> = coord
            .dispatch_active(&ctx, 6)
            .iter()
            .map(v0_seg_idx)
            .collect();
        assert!(
            !planned.contains(&0),
            "an eviction the active variant did not lose must not rewind its queue: {planned:?}"
        );
    }

    #[kithara::test(tokio)]
    async fn eviction_in_the_active_variant_leaves_the_incoming_plan_alone() {
        let (coord, _bus, ctx, _abr) = switch_coord_variants(AbrReason::ManualOverride, 2, 2);
        prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        // The incoming plan deliberately starts ahead of its own cursor: only a
        // rebuild aimed at that cursor would pull segment 0 back onto the front.
        coord.variants[1].rebuild(&ctx, 1);
        deliver_active(&coord, &ctx, 1);
        let key = v0_segment_key(&ctx, 0);
        ctx.scope
            .store()
            .remove_resource(&key)
            .expect("evict the active segment bytes");

        coord.broadcast_eviction(&ctx, &key, 0);

        let planned: Vec<String> = coord
            .dispatch_incoming(&ctx, 1)
            .iter()
            .map(|cmd| cmd.url().to_string())
            .collect();
        assert!(
            planned.is_empty(),
            "an eviction the incoming variant did not lose must not re-aim its plan at              the session cursor: {planned:?}"
        );
    }

    #[kithara::test(tokio)]
    async fn prepare_for_seek_remints_a_layout_frozen_behind_a_seek_tail() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        coord.variants[0].rebuild_with_decoder_probe(&ctx, 2);
        let mut command = coord
            .dispatch_active(&ctx, 1)
            .pop()
            .expect("the decoder probe fetches segment 0");
        let mut writer = command.take_writer().expect("streaming writer");
        writer(&[7; 64]).expect("short segment body");
        command.take_on_complete().expect("completion handler")(64, None, None);
        assert!(
            !coord.variants[0].layout_seek_invariant(),
            "the short size must park behind the seek tail"
        );

        coord.prepare_for_seek();

        assert_eq!(
            coord.find_at_offset(64),
            Some((1, 64, 100)),
            "the reset must land the parked size in the byte space"
        );
    }

    fn settle_command(mut cmd: kithara_download::FetchCmd) {
        let mut writer = cmd.take_writer().expect("streaming writer");
        writer(&[7; 100]).expect("segment body");
        cmd.take_on_complete().expect("completion handler")(100, None, None);
    }

    fn commit_store_bytes(ctx: &TestPlanCtx, key: &ResourceKey) {
        let AcquisitionResult::Pending(writer) = ctx
            .scope
            .store()
            .acquire_resource(key, None)
            .expect("acquire resource")
        else {
            panic!("expected pending resource");
        };
        writer.write_at(0, &[9; 100]).expect("write segment bytes");
        drop(writer.commit(Some(100)).expect("commit segment"));
    }

    fn single_variant_coord(
        v0_segments: u32,
        init_url: Option<url::Url>,
        precommit_segments: &[u32],
    ) -> (Arc<TestHlsCoord>, TestPlanCtx) {
        let bus = EventBus::new(8);
        let cancel = CancelToken::never();
        let store = Arc::new(
            AssetStore::builder(crate::test_pools::pools())
                .backend(StorageBackend::Memory)
                .cancel(cancel.clone())
                .build(),
        );
        let signal = SizeSignal::new(
            Arc::new(kithara_platform::sync::CondvarGate::default()),
            Arc::new(OnceLock::new()),
        );
        let ctx = PlanCtx {
            lane: SerialLane::default(),
            bus: bus.clone(),
            scope: store
                .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                    url: "https://example.com/master.m3u8"
                        .parse()
                        .expect("master url"),
                    discriminator: Some("cached-span-test".to_owned()),
                })
                .expect("coord asset scope"),
            look_ahead_segments: None,
            signal: signal.clone(),
            config: Arc::new(
                HlsConfig::for_url("https://example.com/master.m3u8".parse().expect("url"))
                    .downloader(crate::test_downloader::downloader(CancelToken::never()))
                    .store((*store).clone())
                    .pools(crate::test_pools::pools())
                    .download_batch_size(8)
                    .build(),
            ),
        };
        let urls = segment_urls(0, v0_segments);
        for &idx in precommit_segments {
            let key = ctx
                .scope
                .key(&AssetResource::Url(urls[idx as usize].clone()))
                .expect("precommit key");
            commit_store_bytes(&ctx, &key);
        }
        let init = init_url.map(|url| {
            let resource_id = ctx
                .scope
                .key(&AssetResource::Url(url.clone()))
                .expect("init key");
            Segment::Init(InitSegment {
                url,
                resource_id,
                state: SegmentSlotState::missing(),
                size: SegmentSize::seed(100),
                content: SegmentContent::Plain,
            })
        });
        let slots = missing_slots(v0_segments);
        let variant = VariantParts {
            init,
            segments: media_segments(&ctx, &urls, &slots),
            codec: Some(AudioCodec::AacLc),
            container: Some(ContainerFormat::Fmp4),
        }
        .into_variant(0, &ctx, crate::variant::PlaylistTail::Complete);
        let abr_state = Arc::new(AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0)))));
        let peer: Arc<dyn Abr> = Arc::new(Unimock::new((
            AbrMock::cancel
                .each_call(matching!())
                .returns(cancel.clone()),
            AbrMock::state
                .each_call(matching!())
                .returns(Some(Arc::clone(&abr_state))),
        )));
        let controller = AbrController::new(AbrSettings::builder().cancel(cancel.clone()).build());
        let handle = controller.register(&peer);
        let coord = Arc::new(HlsCoord::new(
            HlsCoordEnv {
                lane: ctx.lane.clone(),
                cancel,
                signal,
                scope: ctx.scope.clone(),
                config: Arc::clone(&ctx.config),
                look_ahead_segments: ctx.look_ahead_segments,
                emit: Arc::new(HlsEvents::new(bus, 8)),
            },
            Arc::new(PlayheadState::new()),
            ActivityWriter::new(),
            handle,
            abr_state,
            Arc::from(vec![variant]),
        ));
        coord.refresh_cached();
        (coord, ctx)
    }

    #[kithara::test(tokio)]
    async fn cache_complete_follows_active_cached_span_publication() {
        let (coord, bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 4);
        let mut events = bus.subscribe::<HlsEvent>();
        let playhead = coord.playhead_read();
        coord.variants[0].rebuild(&ctx, 0);
        for command in coord.dispatch_active(&ctx, 4) {
            settle_command(command);
        }

        assert_eq!(playhead.cached(), Duration::ZERO);
        assert!(
            events.try_recv().is_err(),
            "cache completion must wait for the reader-side projection"
        );

        coord.refresh_cached();

        assert_eq!(playhead.cached(), Duration::from_secs(8));
        assert!(matches!(
            events.try_recv().expect("cache completion").event,
            HlsEvent::CacheComplete { .. }
        ));
        coord.refresh_cached();
        assert!(events.try_recv().is_err(), "completion is published once");
    }

    #[kithara::test(tokio)]
    async fn playhead_cached_advances_monotonically_as_contiguous_segments_commit() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        let playhead = coord.playhead_read();
        assert_eq!(playhead.cached(), Duration::ZERO);

        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 1);
        assert_eq!(playhead.cached(), Duration::from_secs(2));

        deliver_active(&coord, &ctx, 2);
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(6));

        deliver_active(&coord, &ctx, 3);
        assert_eq!(playhead.cached(), Duration::from_secs(12));
    }

    #[kithara::test(tokio)]
    async fn playhead_cached_tracks_forward_seek_and_preserves_prefix_on_backward_seek() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 6);
        let playhead = coord.playhead_read();

        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 2);
        assert_eq!(playhead.cached(), Duration::from_secs(4));

        let _ = coord
            .seek_time_anchor(Duration::from_secs(8))
            .expect("seek forward");
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(4));

        coord.variants[0].rebuild(&ctx, 4);
        deliver_active(&coord, &ctx, 2);
        assert_eq!(playhead.cached(), Duration::from_secs(12));

        let _ = coord
            .seek_time_anchor(Duration::ZERO)
            .expect("seek backward with partial prefix");
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(4));

        coord.variants[0].rebuild(&ctx, 2);
        deliver_active(&coord, &ctx, 2);
        assert_eq!(playhead.cached(), Duration::from_secs(12));

        let _ = coord
            .seek_time_anchor(Duration::from_secs(8))
            .expect("seek forward on fully cached track");
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(12));

        let _ = coord
            .seek_time_anchor(Duration::ZERO)
            .expect("seek backward on fully cached track");
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(12));
    }

    #[kithara::test(tokio)]
    async fn playhead_cached_reflects_eviction_and_re_commit() {
        let (coord, _bus, ctx, _abr) = switch_coord_sized(AbrReason::ManualOverride, 4);
        let playhead = coord.playhead_read();

        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 4);
        assert_eq!(playhead.cached(), Duration::from_secs(8));

        let key = v0_segment_key(&ctx, 1);
        ctx.scope
            .store()
            .remove_resource(&key)
            .expect("evict segment 1");
        coord.broadcast_eviction(&ctx, &key, 0);
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(2));

        deliver_active(&coord, &ctx, 4);
        assert_eq!(playhead.cached(), Duration::from_secs(8));
    }

    #[kithara::test(tokio)]
    async fn playhead_cached_tracks_active_variant_across_abr_promotion() {
        let (coord, _bus, ctx, _abr) = switch_coord_variants(AbrReason::ManualOverride, 4, 4);
        let playhead = coord.playhead_read();

        coord.variants[0].rebuild(&ctx, 0);
        deliver_active(&coord, &ctx, 2);
        assert_eq!(playhead.cached(), Duration::from_secs(4));

        coord.playhead_write().set_position(Duration::from_secs(4));
        let transition = prepare_incoming(&coord, incremental_profile(32))
            .expect("prepare incoming")
            .expect("pending switch");
        let VariantReaderTake::Ready(opened) = coord
            .take_prepared_variant_reader(transition)
            .expect("take ready reader")
        else {
            panic!("expected ready incoming reader");
        };
        let (plan, reader) = opened.split();
        let _ = reader
            .byte_map()
            .expect("incoming byte map")
            .anchor_at_time(plan.landing_time())
            .expect("prime incoming session");
        let incoming_cmds = coord.dispatch_incoming(&ctx, 2);
        assert_eq!(
            incoming_cmds.len(),
            2,
            "expected incoming fetches covering tail and landing segment"
        );
        for cmd in incoming_cmds {
            settle_command(cmd);
        }
        assert_eq!(
            playhead.cached(),
            Duration::from_secs(4),
            "incoming variant commits must not move active playhead cached span before promotion"
        );

        assert_eq!(
            coord.promote_planned_variant(transition),
            VariantPromotion::Promoted
        );
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(6));

        deliver_active(&coord, &ctx, 1);
        assert_eq!(playhead.cached(), Duration::from_secs(8));

        coord.set_position(coord.len().expect("active variant length"));
        coord.refresh_cached();
        assert_eq!(
            playhead.cached(),
            Duration::from_secs(8),
            "reaching EOF on an ABR-switched variant without prefix 0 must not collapse cached span"
        );
    }

    #[kithara::test(tokio)]
    async fn cached_projection_includes_preexisting_store_resources() {
        let (coord, _ctx) = single_variant_coord(4, None, &[0, 1]);
        assert_eq!(coord.playhead_read().cached(), Duration::from_secs(4));
    }

    #[kithara::test(tokio)]
    async fn playhead_cached_gates_prefix_on_init_segment_when_present() {
        let init_url = "https://example.com/v0-init.mp4".parse().expect("init url");
        let (coord, ctx) = single_variant_coord(3, Some(init_url), &[]);
        let playhead = coord.playhead_read();
        assert_eq!(playhead.cached(), Duration::ZERO);

        coord.variants[0].rebuild(&ctx, 0);
        let mut cmds = coord.dispatch_active(&ctx, 3);
        assert_eq!(cmds.len(), 3, "expected init plus two media fetches");
        let init_cmd = cmds.remove(0);
        for media_cmd in cmds {
            settle_command(media_cmd);
        }
        assert_eq!(
            playhead.cached(),
            Duration::ZERO,
            "media segments without init must not publish cached prefix"
        );

        settle_command(init_cmd);
        coord.refresh_cached();
        assert_eq!(playhead.cached(), Duration::from_secs(4));
    }
}
