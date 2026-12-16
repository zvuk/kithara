use std::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use bon::bon;
use kithara_assets::{AssetReader, AssetResource, ReadSide, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_events::EventBus;
use kithara_platform::{
    SerialLane,
    sync::{Arc, Mutex},
    time::Duration,
};
use kithara_storage::ResourceStatus;
use kithara_stream::{AudioCodec, ContainerFormat, StreamError, StreamResult};

use super::{
    PlaylistTail,
    flow::{
        cas_anchor::CasAnchorCell,
        plan_queue::PlanQueue,
        probe::SizeDemandState,
        seqlock::{AtomicOptU64, AtomicSeekAlias},
    },
    map::offsets::Layout,
    reader_runtime::ReaderRuntime,
};
use crate::{
    HlsError, HlsEvent, HlsResult,
    config::HlsConfig,
    consts,
    playlist::{MediaPlaylist, PlaylistState, state::SegmentState},
    segment::{MediaSegment, Segment, SegmentContent, SegmentSize, SegmentSlotState},
    signal::SizeSignal,
};

pub(crate) struct PlanCtx<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) scope: kithara_assets::AssetScope<S>,
    pub(crate) bus: EventBus,
    pub(crate) config: Arc<HlsConfig<S>>,
    /// Prepared window derived from the store's ephemeral cache capacity.
    pub(crate) look_ahead_segments: Option<usize>,
    pub(crate) signal: SizeSignal,
    /// The stream's blocking-pool lane.
    pub(crate) lane: SerialLane,
}

pub(crate) struct HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) config: Arc<HlsConfig<S>>,
    pub(super) cache_complete_emitted: AtomicBool,
    /// Coherent owner of the cross-variant byte-address-space coordinates
    /// (`byte_shift`, `served_from`, `served_until`, `init_seed`, the media
    /// offset table). A single lock guards all five so a reader never mixes
    /// the shift of one activation with the served bounds of the next.
    pub(super) layout: Layout,
    pub(super) flow: VariantFlow,
    pub(super) profile: VariantProfile,
    pub(super) seek: VariantSeek,
    pub(super) resources: VariantResources<S>,
    pub(super) variant: usize,
}

pub(super) struct VariantProfile {
    pub(super) bus: EventBus,
    /// Cached audio codec — pulled from `playlist_state` at construction
    /// time. The reader's hot path (`media_info`) reads this without
    /// taking the playlist's per-variant `RwLock`.
    pub(super) codec: Option<AudioCodec>,
    /// Cached container format — see [`Self::codec`].
    pub(super) container: Option<ContainerFormat>,
}

pub(super) struct VariantFlow {
    pub(super) prefetch_anchor: AtomicU64,
    /// Byte at which [`HlsVariant::dispatch`]'s last deferral expires: the
    /// cursor position that brings the front-of-queue segment inside the
    /// look-ahead window. `u64::MAX` means nothing is deferred. The reader
    /// reaching it is what re-opens the decision — see
    /// [`HlsVariant::take_prefetch_resume`].
    pub(super) prefetch_resume_at: AtomicU64,
    pub(super) queue: PlanQueue,
    /// Reader activity used to prioritize this variant's fetches.
    pub(super) reader: ReaderRuntime,
}

pub(super) struct VariantSeek {
    /// Lock-free, allocation-free exact-byte-seek demand, read and cleared on
    /// the produce-core metadata-phase gate
    /// ([`HlsVariant::exact_byte_metadata_phase`]). A single `AtomicU64` with a
    /// `u64::MAX` none sentinel.
    pub(super) exact_byte_seek: AtomicOptU64,
    /// Lock-free, allocation-free seek-alias snapshot. The produce-core read
    /// path ([`HlsVariant::seek_alias_at`], reached on every `find_at_offset`)
    /// and the steady-read-path clear (`advance`) touch only atomics; the base
    /// updates serialize through layout metadata publication; the exact anchor is published
    /// off-RT under a generation tag. See `flow/seqlock.rs`.
    pub(super) alias: AtomicSeekAlias,
    pub(super) segment_aware_tail: AtomicU32,
    /// Lock-free, allocation-free exact-seek demand, read on the produce-core
    /// metadata-phase gate ([`HlsVariant::exact_seek_metadata_phase`]). Body is
    /// MULTI-writer: the on-core seek path (`seek_time_anchor`) and profiled
    /// reader preparation both SET it with no shared lock, so the cell
    /// serializes writers with a CAS-acquired version and the RT reader bails
    /// to not-ready (never spins) on a write-in-flight. Off-RT completers
    /// CAS-consume the generation.
    pub(super) exact_seek: CasAnchorCell,
    /// `(segment_idx, size)` settles parked while a segment-aware seek
    /// tail is active: a media settle landing behind the tail must not
    /// re-key the byte space the post-seek reader lives in, so its size
    /// store is deferred here until a space re-mint actually runs
    /// ([`HlsVariant::reset_layout_to_full_range`] — its skip formula
    /// treats a non-empty park as "not a no-op", so a parked size cannot
    /// be stranded). Media-only by type: the init is never parked (its
    /// reads gate on an exact size, so parking it starves init consumers).
    /// Pushed and drained only inside the [`Layout`] write lock, so the
    /// freeze decision and the drain serialize with every frame
    /// publication.
    pub(super) deferred_prefix: Mutex<Vec<(u32, u64)>>,
    pub(super) size_demand: Mutex<SizeDemandState>,
}

pub(super) struct VariantResources<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Per-track asset store. The single source-of-truth clone: each vended
    /// [`ResourceHandle`] gets a cheap clone of it, and the fetch path
    /// acquires *writable* resources via the same clone in `PlanCtx::scope`.
    /// Vends a narrow `ResourceHandle` per segment/init (`segment_handle` /
    /// `init_handle`); the produce-core's disk read and acquire flow through
    /// that handle, and it is the home for the `WS5d` held-resource lease.
    pub(super) scope: kithara_assets::AssetScope<S>,
    held: HeldReaders<S>,
    /// Store opens the read path performed.
    #[cfg(test)]
    pub(super) opens: std::sync::atomic::AtomicUsize,
    /// Init slot: `Some(Segment::Init)` for a variant that advertises a
    /// separately fetched `#EXT-X-MAP` init, `None` otherwise. Its existence
    /// is keyed on the playlist `#EXT-X-MAP` URL, never on the known byte size
    /// — see [`Self::build_init_entry`].
    pub(super) init: Option<Segment>,
}

impl<S> VariantResources<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn new(scope: kithara_assets::AssetScope<S>, init: Option<Segment>) -> Self {
        Self {
            scope,
            init,
            held: HeldReaders {
                init: Mutex::default(),
                media: Mutex::default(),
            },
            #[cfg(test)]
            opens: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Copy `range` of `seg` into `dst`. `Ok(None)` means the bytes are not on
    /// disk yet.
    pub(super) fn read_at(
        &self,
        seg: &Segment,
        range: Range<u64>,
        dst: &mut [u8],
    ) -> StreamResult<Option<usize>> {
        if range.start < range.end && !seg.contains(&self.scope, range.start..range.start + 1) {
            return Ok(None);
        }
        let Some(reader) = self.reader(seg)? else {
            self.reconcile_unopenable(seg, range)?;
            return Ok(None);
        };
        reader
            .wait_range(range.clone())
            .map_err(|e| StreamError::Source(HlsError::from(e).into()))?;
        let n = reader
            .read_at(range.start, dst)
            .map_err(|e| StreamError::Source(HlsError::from(e).into()))?;
        Ok(Some(n))
    }

    /// The index named bytes the store can no longer open. Clear the voucher
    /// and return the slot to `Missing`, the same end state as an eviction.
    /// Leaving the voucher keeps the next wait `Ready`, and the reader spins
    /// on `Pending(Retry)`. An empty range never consulted the index. A live
    /// download still owns its resource and may not be openable until commit.
    pub(super) fn reconcile_unopenable(
        &self,
        seg: &Segment,
        range: Range<u64>,
    ) -> StreamResult<()> {
        if range.start >= range.end || seg.state().is_downloading() {
            return Ok(());
        }
        if self
            .scope
            .store()
            .invalidate_unopenable(seg.resource_id())
            .map_err(|error| StreamError::Source(HlsError::from(error).into()))?
        {
            self.release(seg.resource_id());
            seg.state().mark_evicted();
        }
        Ok(())
    }

    /// The slot's open resource, opened and held on first use.
    fn reader(&self, seg: &Segment) -> StreamResult<Option<AssetReader<S>>> {
        let mut held = match seg {
            Segment::Init(_) => self.held.init.lock(),
            Segment::Media(_) => self.held.media.lock(),
        };
        let key = seg.resource_id();
        if let Some(hit) = held.as_ref().filter(|h| h.key == *key && serves(&h.reader)) {
            return Ok(Some(hit.reader.clone()));
        }
        *held = None;

        #[cfg(test)]
        self.opens.fetch_add(1, Ordering::Relaxed);
        let Some(reader) = seg.resource(&self.scope).open()? else {
            return Ok(None);
        };
        *held = Some(Held {
            key: key.clone(),
            reader: reader.clone(),
        });
        drop(held);
        Ok(Some(reader))
    }

    /// Drop the held resource for `key`, so the next read opens it again.
    pub(super) fn release(&self, key: &ResourceKey) {
        for slot in [&self.held.init, &self.held.media] {
            let mut held = slot.lock();
            if held.as_ref().is_some_and(|h| h.key == *key) {
                *held = None;
            }
        }
    }
}

/// One slot for the init prefix and one for the media segment, which is what a
/// single [`read_at`](HlsVariant::read_at) walks. A held reader pins its asset,
/// so the count is bounded on purpose.
struct HeldReaders<S> {
    init: Mutex<Option<Held<S>>>,
    media: Mutex<Option<Held<S>>>,
}

struct Held<S> {
    reader: AssetReader<S>,
    key: ResourceKey,
}

fn serves<S>(reader: &AssetReader<S>) -> bool
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    !matches!(
        reader.status(),
        ResourceStatus::Failed(_) | ResourceStatus::Cancelled
    )
}

impl VariantFlow {
    fn new(num_segments: usize) -> Self {
        Self {
            prefetch_anchor: AtomicU64::new(0),
            prefetch_resume_at: AtomicU64::new(consts::NO_PREFETCH_DEFERRAL),
            queue: PlanQueue::new(num_segments.saturating_add(2), num_segments),
            reader: ReaderRuntime::new(),
        }
    }
}

impl VariantSeek {
    fn new(no_seek_tail: u32) -> Self {
        Self {
            alias: AtomicSeekAlias::new(),
            exact_seek: CasAnchorCell::new(),
            exact_byte_seek: AtomicOptU64::none(),
            segment_aware_tail: AtomicU32::new(no_seek_tail),
            size_demand: Mutex::default(),
            deferred_prefix: Mutex::default(),
        }
    }
}

/// Media payload + shared-dep snapshot that owns bare variant assembly.
/// Production builds this from parsed playlist metadata; tests build it
/// inline from synthesised fixtures.
pub(crate) struct VariantParts {
    pub(crate) codec: Option<AudioCodec>,
    pub(crate) container: Option<ContainerFormat>,
    pub(crate) init: Option<Segment>,
    pub(crate) segments: Vec<Segment>,
}

/// In-memory init prefix size: 0 when the variant carries no separately
/// fetched `#EXT-X-MAP` init (`None`), else the init `Segment`'s current
/// (possibly post-commit shrunk) size atom.
fn init_size_of(init: &Option<Segment>) -> u64 {
    init.as_ref().map_or(0, Segment::len)
}

/// Route-only non-exact media placeholder for playlists without byte ranges.
/// `EXTINF` keeps the virtual byte layout proportional to media time without
/// pretending to know payload length. Exactness gates still prevent
/// authoritative EOF and file-like seek math until body commit or a lazy
/// exact-size demand publishes the real length.
pub(super) fn segment_placeholder_size(duration: Duration, bandwidth_bps: Option<u64>) -> u64 {
    const MIN_BYTES: u64 = 4 * 1024;
    const MAX_PRECOMMIT_BYTES: u64 = 256 * 1024;
    const PLACEHOLDER_BYTES_PER_SEC: u128 = 4 * 1024;
    const NANOS_PER_SEC: u128 = 1_000_000_000;
    const BITS_PER_BYTE: u128 = 8;

    let duration_nanos = duration.as_nanos();
    if duration_nanos == 0 {
        return MIN_BYTES;
    }
    let duration_bytes = duration_nanos
        .saturating_mul(PLACEHOLDER_BYTES_PER_SEC)
        .div_ceil(NANOS_PER_SEC);
    let estimated_bytes = bandwidth_bps
        .filter(|bps| *bps > 0)
        .map_or(duration_bytes, |bps| {
            let bandwidth_bytes = u128::from(bps)
                .saturating_mul(duration_nanos)
                .div_ceil(BITS_PER_BYTE * NANOS_PER_SEC);
            duration_bytes.min(bandwidth_bytes)
        });
    u64::try_from(estimated_bytes)
        .unwrap_or(u64::MAX)
        .clamp(MIN_BYTES, MAX_PRECOMMIT_BYTES)
}

#[bon]
impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// A complete VOD reader projection. Its cursor, byte layout, seek state
    /// and fetch claims are private; committed asset bytes remain store-owned.
    pub(crate) fn inactive_projection(&self, ctx: &PlanCtx<S>) -> Option<Arc<Self>> {
        let frame = self.segments();
        if !frame.complete_from_zero() {
            return None;
        }
        let projection = VariantParts {
            codec: self.profile.codec,
            container: self.profile.container,
            init: self.resources.init.as_ref().map(Segment::reader_projection),
            segments: frame
                .iter()
                .map(|segment| segment.reader_projection())
                .collect(),
        }
        .into_variant(self.variant, ctx, PlaylistTail::Complete);
        projection.rebuild(ctx, 0);
        Some(projection)
    }

    #[builder]
    pub(crate) fn try_build<'a>(
        #[builder(start_fn)] playlist_state: &Arc<PlaylistState>,
        ctx: &'a PlanCtx<S>,
        playlist: &'a MediaPlaylist,
        decrypt_contexts: &'a [Option<DecryptContext>],
        #[builder(required)] init_decrypt_ctx: Option<DecryptContext>,
        variant_idx: usize,
    ) -> HlsResult<Arc<Self>> {
        let init =
            Self::build_init_entry(playlist_state.as_ref(), variant_idx, init_decrypt_ctx, ctx)?;
        let segments = Self::build_segment_entries(
            playlist_state.as_ref(),
            decrypt_contexts,
            variant_idx,
            ctx,
        )?;
        let codec = playlist_state.variant_codec(variant_idx);
        let container = playlist_state.variant_container(variant_idx);
        Ok(VariantParts {
            codec,
            container,
            init,
            segments,
        }
        .into_variant(variant_idx, ctx, PlaylistTail::from(playlist)))
    }
}

impl VariantParts {
    /// Bare assembly used by unit tests inside this module.
    #[must_use]
    pub(crate) fn into_variant<S>(
        self,
        variant: usize,
        ctx: &PlanCtx<S>,
        tail: PlaylistTail,
    ) -> Arc<HlsVariant<S>>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let Self {
            init,
            codec,
            container,
            segments,
        } = self;
        let init_size = init_size_of(&init);
        let segments: Arc<[Arc<Segment>]> = segments.into_iter().map(Arc::new).collect();
        let segment_count = segments.len();
        let layout = Layout::new(init_size, segments, tail);
        Arc::new(HlsVariant {
            config: Arc::clone(&ctx.config),
            variant,
            layout,
            flow: VariantFlow::new(segment_count),
            profile: VariantProfile {
                codec,
                container,
                bus: ctx.bus.clone(),
            },
            seek: VariantSeek::new(HlsVariant::<S>::NO_SEEK_TAIL),
            resources: VariantResources::new(ctx.scope.clone(), init),
            cache_complete_emitted: AtomicBool::new(false),
        })
    }
}

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) const NO_SEEK_TAIL: u32 = u32::MAX;

    pub(in crate::variant) fn build_media_entry(
        state: SegmentState,
        content: SegmentContent,
        decode_time: Duration,
        bandwidth_bps: Option<u64>,
        ctx: &PlanCtx<S>,
    ) -> HlsResult<Segment> {
        let size = state.byte_range_len.map_or_else(
            || SegmentSize::placeholder(segment_placeholder_size(state.duration, bandwidth_bps)),
            SegmentSize::seed,
        );
        Ok(Segment::Media(MediaSegment {
            resource_id: ctx.scope.key(&AssetResource::Url(state.url.clone()))?,
            url: state.url,
            state: SegmentSlotState::missing(),
            size,
            content,
            decode_time,
            duration: state.duration,
        }))
    }

    /// Builds per-segment metadata. `#EXT-X-BYTERANGE` supplies an exact
    /// media-segment length when present; all other playlists get a non-exact
    /// routeable placeholder until body commit or lazy probe publishes the
    /// final length.
    fn build_segment_entries(
        playlist_state: &PlaylistState,
        decrypt_contexts: &[Option<DecryptContext>],
        variant_idx: usize,
        ctx: &PlanCtx<S>,
    ) -> HlsResult<Vec<Segment>> {
        let Some(num) = playlist_state.num_segments(variant_idx) else {
            return Ok(Vec::new());
        };
        let bandwidth_bps = playlist_state.variant_bandwidth_bps(variant_idx);
        let mut decode_time = Duration::ZERO;
        let mut entries: Vec<Segment> = Vec::with_capacity(num);
        for seg_idx in 0..num {
            let Some(state) = playlist_state.segment(variant_idx, seg_idx) else {
                break;
            };
            let duration = state.duration;
            let content = SegmentContent::from(decrypt_contexts.get(seg_idx).cloned().flatten());
            entries.push(Self::build_media_entry(
                state,
                content,
                decode_time,
                bandwidth_bps,
                ctx,
            )?);
            decode_time = decode_time.saturating_add(duration);
        }
        Ok(entries)
    }

    pub(crate) fn event_bus(&self) -> EventBus {
        self.profile.bus.clone()
    }

    pub(crate) fn is_encrypted_segment(&self, segment_index: u32) -> bool {
        self.segments()
            .segment(segment_index as usize)
            .is_some_and(|segment| matches!(segment.content(), SegmentContent::Encrypted(_)))
    }

    pub(in crate::variant) fn segments(&self) -> arc_swap::Guard<Arc<super::map::offsets::Frame>> {
        self.layout.segments()
    }

    pub(crate) fn take_cache_complete(&self) -> Option<HlsEvent> {
        if self.cache_complete_emitted.load(Ordering::Acquire) {
            return None;
        }
        if !self.layout.is_complete() {
            return None;
        }
        if !self.fetch_plan_satisfied(0) {
            return None;
        }
        if self.cache_complete_emitted.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(HlsEvent::CacheComplete {
            total_bytes: self.authoritative_len(),
        })
    }

    pub(crate) fn variant_index_u32(&self) -> Option<u32> {
        u32::try_from(self.variant).ok()
    }
}
