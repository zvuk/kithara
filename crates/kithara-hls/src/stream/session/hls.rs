use std::{
    io::{self, Error, ErrorKind},
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::Poll,
};

use kithara_bufpool::HasPool;
use kithara_download::FetchCmd;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    time::Duration,
};
use kithara_storage::WaitOutcome;
use kithara_stream::{
    ByteMap, PendingReason, ReaderControl, ReaderProfile, SegmentDescriptor, SourceError,
    SourcePhase, SourceSeekAnchor, StreamError, StreamResult, VariantTransition,
};
use tracing::debug;

use super::cancel::SessionCancel;
use crate::{
    segment::PlannedFetch,
    signal::SizeSignal,
    variant::{HlsVariant, ResolvedSeekProjection, VariantReaderPreparation},
};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct HlsSession<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) variant: Arc<HlsVariant<S>>,
    active: AtomicBool,
    position: AtomicU64,
    #[field(get, vis = "pub(crate)", copy)]
    transition: Option<VariantTransition>,
    cancel: SessionCancel,
    readiness: SessionReadiness,
    signal: SizeSignal,
    #[field(get, vis = "pub(crate)")]
    variant_index: usize,
}

enum SessionReadiness {
    Active,
    Inactive {
        head_end: Option<Duration>,
    },
    Profiled {
        preparation: Mutex<VariantReaderPreparation>,
        profile: ReaderProfile,
    },
}

#[derive(Clone, Copy)]
pub(super) struct SessionPosition {
    projection: Option<ResolvedSeekProjection>,
    pub(super) byte: u64,
}

impl<S> HlsSession<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn activate(&self) {
        self.active.store(true, Ordering::Release);
    }

    pub(crate) fn active(
        cancel: CancelToken,
        signal: SizeSignal,
        variant_index: usize,
        variant: Arc<HlsVariant<S>>,
        position: u64,
    ) -> Self {
        Self {
            signal,
            variant,
            variant_index,
            active: AtomicBool::new(true),
            cancel: SessionCancel::new(cancel),
            position: AtomicU64::new(position),
            readiness: SessionReadiness::Active,
            transition: None,
        }
    }

    pub(crate) fn advance(&self, bytes: u64) {
        let position = self.projected_position();
        self.advance_from(position, bytes);
    }

    pub(super) fn advance_from(&self, position: SessionPosition, bytes: u64) {
        let next = position.byte.wrapping_add(bytes);
        self.position.store(next, Ordering::SeqCst);
        if bytes == 0 {
            return;
        }
        if let Some(projection) = position.projection {
            self.variant.retire_seek_projection(projection);
        } else {
            self.variant.retire_seek_projection_if_moved(next);
        }
    }

    pub(super) fn check_live(&self) -> io::Result<()> {
        if self.cancel.root.is_cancelled() {
            return Err(pending(PendingReason::SessionRetired));
        }
        Ok(())
    }

    /// Fetches for a session that owns a live reader.
    ///
    /// Bounded by that reader's own position and the peer's look-ahead, the
    /// same way the audible session is bounded.
    pub(crate) fn dispatch(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
    ) -> Vec<FetchCmd> {
        self.dispatch_capped(ctx, budget, None)
    }

    fn dispatch_capped(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
        construction_end: Option<PlannedFetch>,
    ) -> Vec<FetchCmd> {
        if self.cancel.is_cancelled() {
            return Vec::new();
        }
        self.variant.dispatch_from(
            ctx,
            budget,
            || self.projected_position().byte,
            construction_end,
            self.active.load(Ordering::Acquire),
            self.cancel.dispatch_tokens(),
        )
    }

    /// Fetches for an incoming session whose reader has not been handed to a
    /// decoder yet.
    ///
    /// Capped at the construction window, because until the transfer the
    /// session has no reader position to follow and would otherwise queue the
    /// whole variant against the audible one. The cap ends at the transfer:
    /// that window is sized to *build* a decoder, not to feed one, and a
    /// priming decoder that must stage seconds of audio starves behind it —
    /// its reads stop being served, the staged span stops growing, and the
    /// outgoing frontier it is chasing walks away for good.
    pub(crate) fn dispatch_constructing(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
    ) -> Vec<FetchCmd> {
        let cap = match &self.readiness {
            SessionReadiness::Active | SessionReadiness::Inactive { .. } => None,
            SessionReadiness::Profiled { preparation, .. } => Some(PlannedFetch::Segment(
                self.variant.construction_segment_end(&preparation.lock()),
            )),
        };
        self.dispatch_capped(ctx, budget, cap)
    }

    pub(crate) fn dispatch_head(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
    ) -> Vec<FetchCmd> {
        if matches!(
            self.readiness,
            SessionReadiness::Inactive { head_end: None }
        ) && self.variant.has_init()
            && (self.variant.init_size() == 0 || self.position() < self.variant.init_size())
        {
            return self.dispatch_capped(ctx, budget, Some(PlannedFetch::Init));
        }
        let segment = self
            .variant
            .demand_segment_at_offset(self.position())
            .unwrap_or(0);
        let end = match self.readiness {
            SessionReadiness::Inactive {
                head_end: Some(end),
            } => self
                .variant
                .segment_index_at_time(end.saturating_sub(Duration::from_nanos(1)))
                .map_or(segment, |head| head.max(segment)),
            _ => segment,
        };
        self.dispatch_capped(ctx, budget, Some(PlannedFetch::Segment(end)))
    }

    /// Fetches for the audible session while a variant transition is building.
    ///
    /// Capped at the owed window, so the outgoing look-ahead cannot hold
    /// downloader capacity the incoming construction is waiting on. Owed is
    /// everything the splice still consumes: the reader's own segment and the
    /// next, counting a cursor in the init prefix as segment 0; every segment
    /// up to a latched cut that lies further ahead, plus one for the frame
    /// that straddles it; and every segment of a range the reader is parked
    /// on — the demuxer consumes past the projected cursor, and a window sized
    /// to the projection alone leaves the queue head one past the cap forever.
    /// Only bytes past all of that are dead to the splice.
    pub(crate) fn dispatch_owed(
        &self,
        ctx: &crate::variant::PlanCtx<S>,
        budget: usize,
        latch: Duration,
    ) -> Vec<FetchCmd> {
        self.dispatch_capped(
            ctx,
            budget,
            self.owed_segment_end(latch).map(PlannedFetch::Segment),
        )
    }

    pub(crate) fn inactive(
        cancel: CancelToken,
        signal: SizeSignal,
        variant_index: usize,
        variant: Arc<HlsVariant<S>>,
        head_end: Option<Duration>,
    ) -> Self {
        let mut session = Self::active(cancel, signal, variant_index, variant, 0);
        *session.active.get_mut() = false;
        session.readiness = SessionReadiness::Inactive { head_end };
        session
    }

    pub(crate) fn incoming(
        cancel: CancelToken,
        profile: ReaderProfile,
        signal: SizeSignal,
        transition: VariantTransition,
        variant: Arc<HlsVariant<S>>,
        content_time: Duration,
    ) -> StreamResult<Self> {
        let preparation = variant.prepare_reader(profile, content_time)?;
        let position = variant.header_byte_range()?.start;
        Ok(Self {
            signal,
            variant,
            active: AtomicBool::new(false),
            cancel: SessionCancel::new(cancel),
            position: AtomicU64::new(position),
            readiness: SessionReadiness::Profiled {
                profile,
                preparation: Mutex::new(preparation),
            },
            transition: Some(transition),
            variant_index: transition.incoming_variant().get(),
        })
    }

    /// Pure query of the prepared construction window's readability.
    /// Never wake the peer under the transition lock: the peer state lock has the opposite order.
    /// The caller owes [`wake_peer_for_readiness`] after releasing the transition lock.
    pub(crate) fn is_ready(&self) -> StreamResult<bool> {
        match &self.readiness {
            SessionReadiness::Active | SessionReadiness::Inactive { .. } => Ok(true),
            SessionReadiness::Profiled { preparation, .. } => {
                self.variant.reader_is_ready(&preparation.lock())
            }
        }
    }

    pub(crate) fn new_reader_control(&self) -> ReaderControl {
        ReaderControl::new(Some(self.cancel.root.clone()))
    }

    fn owed_segment_end(&self, latch: Duration) -> Option<u32> {
        let read_end = self
            .variant
            .demand_segment_at_offset(self.projected_position().byte)
            .map(|seg_idx| seg_idx.saturating_add(1));
        let latch_end = self
            .variant
            .segment_index_at_time(latch)
            .map(|seg_idx| seg_idx.saturating_add(1));
        let wait_end = self
            .variant
            .read_wait_end()
            .and_then(|end| self.find_at_offset(end.saturating_sub(1)))
            .map(|(seg_idx, _, _)| seg_idx);
        [read_end, latch_end, wait_end].into_iter().flatten().max()
    }

    pub(crate) fn position(&self) -> u64 {
        self.projected_position().byte
    }

    fn prepare_at(&self, position: Duration) -> StreamResult<Option<SourceSeekAnchor>> {
        if self.cancel.is_cancelled() {
            return Err(StreamError::Source(SourceError::Cancelled));
        }
        let SessionReadiness::Profiled {
            preparation,
            profile,
        } = &self.readiness
        else {
            let anchor = self.seek_time_anchor(position)?;
            self.arm_peer();
            return Ok(anchor);
        };
        let next = self.variant.prepare_reader(*profile, position)?;
        let anchor = next.anchor();
        *preparation.lock() = next;
        self.set_position(anchor.byte_offset);
        self.arm_peer();
        Ok(Some(anchor))
    }

    pub(super) fn projected_position(&self) -> SessionPosition {
        let provisional = self.position.load(Ordering::SeqCst);
        let Some(projection) = self.variant.resolved_seek_projection(provisional) else {
            return SessionPosition {
                byte: provisional,
                projection: None,
            };
        };
        let exact = projection.exact_anchor();
        self.variant.set_prefetch_anchor(exact);
        SessionPosition {
            byte: exact,
            projection: Some(projection),
        }
    }

    pub(crate) fn seek_time_anchor(
        &self,
        position: Duration,
    ) -> StreamResult<Option<SourceSeekAnchor>> {
        let anchor = self.variant.prepare_seek_time_anchor(position)?;
        if let Some(anchor) = anchor {
            self.set_position(anchor.byte_offset);
        }
        Ok(anchor)
    }

    pub(crate) fn seek_to_byte(&self, position: u64) {
        let previous = self.position.swap(position, Ordering::SeqCst);
        let moved = previous != position;
        self.variant.register_session_seek(position, moved);
    }

    pub(crate) fn set_position(&self, position: u64) {
        self.position.store(position, Ordering::SeqCst);
    }

    /// Whether the reader's own consumption has made a deferred prefetch
    /// decision stale. The session owns the byte cursor, so it is the session
    /// that answers this; the variant only owns the threshold.
    pub(crate) fn take_prefetch_resume(&self) -> bool {
        self.variant
            .take_prefetch_resume_at(self.position.load(Ordering::SeqCst))
    }

    pub(crate) fn take_retired_lookahead(&self, latch: Duration) -> Vec<CancelToken> {
        self.cancel
            .take_retired_lookahead(self.owed_segment_end(latch))
    }

    pub(crate) fn variant(&self) -> Arc<HlsVariant<S>> {
        Arc::clone(&self.variant)
    }

    /// Demand-aware phase at the session's own read position. Names what the
    /// session's next byte is waiting on — `WaitingDemand` means a planned or
    /// in-flight fetch is servicing it, `Waiting` means nothing is.
    pub(crate) fn wait_phase(&self) -> SourcePhase {
        let byte = self.projected_position().byte;
        self.variant.phase_at(byte..byte.saturating_add(1))
    }

    /// Session-scoped wait: `Some(_)` is the
    /// wake-free RT probe, `None` the off-RT construction wait that parks on the
    /// readiness gate. The variant plans nothing by itself — the reader driver
    /// wakes the peer for the range — so the blocking probe notifies the peer
    /// before parking, the same consumer-wake shape `Stream::read` uses off-RT.
    pub(crate) fn wait_range(
        &self,
        range: Range<u64>,
        timeout: Option<Duration>,
        reader_cancel: Option<&ReaderControl>,
    ) -> StreamResult<WaitOutcome> {
        if self.cancel.root.is_cancelled() {
            return Ok(WaitOutcome::Interrupted);
        }
        match timeout {
            Some(_) => self.variant.wait_range(range, timeout),
            None => self
                .signal
                .wait_range_blocking(&self.cancel.root, reader_cancel, || {
                    if self.cancel.root.is_cancelled() {
                        return Ok(WaitOutcome::Interrupted);
                    }
                    let outcome = self.variant.wait_range(range.clone(), Some(Duration::ZERO));
                    if matches!(
                        outcome,
                        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
                    ) {
                        debug!(
                            target: "kithara_hls::wait",
                            variant = self.variant.variant_index_u32(),
                            start = range.start,
                            end = range.end,
                            phase = ?self.variant.phase_at(range.clone()),
                            "construction wait parked on an unready range"
                        );
                    }
                    outcome
                }),
        }
    }

    delegate::delegate! {
        to self.cancel {
            #[call(is_cancelled)]
            pub(crate) fn is_retired(&self) -> bool;
            pub(crate) fn abort(&self);
        }
        to self.signal {
            pub(crate) fn arm_peer(&self);
            /// Ask the peer to plan for a session that answered [`Self::is_ready`] with
            /// `false`. Call it only with no transition lock held.
            #[call(wake_peer)]
            pub(crate) fn wake_peer_for_readiness(&self);
        }
        to self.variant {
            pub(crate) fn find_at_offset(&self, byte: u64) -> Option<(u32, u64, u64)>;
            #[call(stream_len)]
            pub(crate) fn len(&self) -> Option<u64>;
            pub(crate) fn media_info(&self) -> kithara_stream::MediaInfo;
        }
    }
}

impl<S> ByteMap for HlsSession<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn anchor_at_time(&self, position: Duration) -> StreamResult<Option<SourceSeekAnchor>> {
        self.prepare_at(position)
    }

    delegate::delegate! {
        to self.variant {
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

pub(super) fn pending(reason: PendingReason) -> Error {
    Error::new(ErrorKind::Interrupted, reason)
}
