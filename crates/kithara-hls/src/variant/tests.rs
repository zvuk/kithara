use std::{
    assert_matches,
    num::{NonZeroU16, NonZeroU64, NonZeroUsize},
    sync::{Barrier, OnceLock, atomic::Ordering},
    thread,
};

use kithara_abr::{AbrMode, AbrReason, AbrState, VariantIndex};
use kithara_assets::{
    AcquisitionResult, AssetResource, AssetScope, AssetSource, AssetStore, StorageBackend,
    WriteSide,
};
use kithara_drm::DecryptContext;
use kithara_events::EventBus;
use kithara_net::NetError;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
    traits::FromWithParams,
};
use kithara_storage::WaitOutcome;
use kithara_stream::{
    AudioCodec, ByteMap as _, ContainerFormat, ReadOutcome, ReaderInput, ReaderProfile,
    ReaderWarmup, SourceError, SourcePhase, StreamError, VariantTransition, VariantTransitionId,
    net_refusal,
};
use kithara_test_utils::{kithara, test::usdt};
use url::Url;

use super::{DispatchTokens, SizeDemand, VariantParts, segment_placeholder_size};
use crate::{
    HlsEvent,
    config::HlsConfig,
    consts,
    playlist::{MediaPlaylist, ParsedMaster, PlaylistState, SegmentState, VariantState},
    segment::{
        Downloading, InitSegment, MediaSegment, PlannedFetch, Segment, SegmentContent, SegmentSize,
        SegmentSlotState,
    },
    signal::SizeSignal,
};

type FetchClaim<P> = crate::segment::FetchClaim<P, crate::test_pools::TestPools>;
type HlsSession = crate::stream::HlsSession<crate::test_pools::TestPools>;
type HlsVariant = super::HlsVariant<crate::test_pools::TestPools>;
type PlanCtx = super::PlanCtx<crate::test_pools::TestPools>;
type TestAssetScope = AssetScope<crate::test_pools::TestPools>;

pub(crate) fn test_ctx(prefetch_budget: usize) -> PlanCtx {
    ctx_over(
        &AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .cancel(CancelToken::never())
            .build(),
        "test",
        prefetch_budget,
    )
}

/// A memory store too small to retain any media: every commit evicts its own
/// bytes, the way a byte-capped cache drops the entry with the fewest hits.
fn evicting_ctx() -> PlanCtx {
    ctx_over(
        &AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .max_bytes(1)
            .cancel(CancelToken::never())
            .build(),
        "evicting",
        1,
    )
}

fn ctx_over(
    store: &AssetStore<crate::test_pools::TestPools>,
    discriminator: &str,
    prefetch_budget: usize,
) -> PlanCtx {
    PlanCtx {
        lane: kithara_platform::SerialLane::default(),
        bus: EventBus::new(8),
        scope: store
            .scope::<crate::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
                url: Url::parse("https://example.com/master.m3u8").expect("master url"),
                discriminator: Some(discriminator.to_owned()),
            })
            .expect("test asset scope"),
        look_ahead_segments: None,
        signal: SizeSignal::new(
            Arc::new(kithara_platform::sync::CondvarGate::default()),
            Arc::new(OnceLock::new()),
        ),
        config: Arc::new(
            HlsConfig::for_url(Url::parse("https://example.com/master.m3u8").expect("master url"))
                .downloader(crate::test_downloader::downloader(CancelToken::never()))
                .store(store.clone())
                .pools(crate::test_pools::pools())
                .download_batch_size(prefetch_budget)
                .build(),
        ),
    }
}

#[kithara::test(tokio)]
async fn variant_keeps_the_stream_config_instance() {
    let ctx = test_ctx(7);
    let variant = make_var(0, 0, &[100], &ctx);

    assert!(Arc::ptr_eq(&variant.config, &ctx.config));
    assert_eq!(variant.config.download_batch_size, 7);
}

fn make_init(size: u64, scope: &TestAssetScope) -> Option<Segment> {
    if size == 0 {
        return None;
    }
    let url: Url = "https://example.com/init.mp4".parse().expect("valid url");
    let resource_id = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("init key");
    Some(Segment::Init(InitSegment {
        url,
        resource_id,
        state: SegmentSlotState::missing(),
        size: SegmentSize::seed(size),
        content: SegmentContent::Plain,
    }))
}

pub(super) fn make_placeholder_init(size: u64, scope: &TestAssetScope) -> Segment {
    let url: Url = "https://example.com/init.mp4".parse().expect("valid url");
    let resource_id = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("init key");
    Segment::Init(InitSegment {
        url,
        resource_id,
        state: SegmentSlotState::missing(),
        size: SegmentSize::placeholder(size),
        content: SegmentContent::Plain,
    })
}

fn make_media_seg(idx: u32, size: SegmentSize, scope: &TestAssetScope) -> Segment {
    let url: Url = format!("https://example.com/seg{idx}.m4s")
        .parse()
        .expect("valid url");
    let resource_id = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("segment key");
    Segment::Media(MediaSegment {
        url,
        resource_id,
        size,
        state: SegmentSlotState::missing(),
        content: SegmentContent::Plain,
        decode_time: Duration::from_millis(u64::from(idx) * 2000),
        duration: Duration::from_secs(2),
    })
}

pub(crate) fn make_seg(idx: u32, size: u64, scope: &TestAssetScope) -> Segment {
    make_media_seg(idx, SegmentSize::seed(size), scope)
}

pub(super) fn make_placeholder_seg(idx: u32, size: u64, scope: &TestAssetScope) -> Segment {
    make_media_seg(idx, SegmentSize::placeholder(size), scope)
}

fn active_session(v: &Arc<HlsVariant>, ctx: &PlanCtx, position: u64) -> HlsSession {
    HlsSession::active(
        CancelToken::never(),
        ctx.signal.clone(),
        v.variant,
        Arc::clone(v),
        position,
    )
}

fn make_var(variant: usize, init_size: u64, media_sizes: &[u64], ctx: &PlanCtx) -> Arc<HlsVariant> {
    let init = make_init(init_size, &ctx.scope);
    let segments: Vec<Segment> = media_sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| {
            make_seg(
                u32::try_from(i).expect("segment index < u32::MAX"),
                size,
                &ctx.scope,
            )
        })
        .collect();
    VariantParts {
        init,
        segments,
        codec: None,
        container: None,
    }
    .into_variant(variant, ctx, PlaylistTail::Complete)
}

fn make_playlist_state(
    codec: Option<AudioCodec>,
    container: Option<ContainerFormat>,
    count: usize,
) -> Arc<PlaylistState> {
    let segments = (0..count)
        .map(|idx| {
            let url: Url = format!("https://example.com/media{idx}.m4s")
                .parse()
                .expect("valid url");
            SegmentState {
                url,
                duration: Duration::from_secs(2),
                byte_range_len: None,
            }
        })
        .collect();
    Arc::new(PlaylistState::new(vec![VariantState {
        has_end_list: true,
        codec,
        container,
        init_url: None,
        segments,
    }]))
}

#[kithara::test(tokio)]
async fn media_info_carries_playlist_container() {
    let ctx = test_ctx(1);
    let playlist_state =
        make_playlist_state(Some(AudioCodec::AacLc), Some(ContainerFormat::Fmp4), 1);
    let v = VariantParts {
        init: None,
        segments: vec![make_seg(0, 10, &ctx.scope)],
        codec: playlist_state.variant_codec(0),
        container: playlist_state.variant_container(0),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    let info = v.media_info();
    assert_eq!(info.codec, Some(AudioCodec::AacLc));
    assert_eq!(info.container, Some(ContainerFormat::Fmp4));
}

fn push_planned(v: &HlsVariant, seg: u32) {
    v.flow.queue.lock().push_back(PlannedFetch::Segment(seg));
}

fn queue_seg_indices(v: &HlsVariant) -> Vec<u32> {
    v.flow
        .queue
        .lock()
        .iter()
        .filter_map(|p| match p {
            PlannedFetch::Segment(seg) => Some(*seg),
            PlannedFetch::Init => None,
        })
        .collect()
}

/// Whether a seek is still unresolved — the reader has not yet landed on the
/// target it was aimed at.
fn seek_projection_is_live(v: &HlsVariant) -> bool {
    v.seek.alias.load().is_some() || v.seek.exact_seek.load().is_some()
}

fn queue_has_init(v: &HlsVariant) -> bool {
    v.flow
        .queue
        .lock()
        .iter()
        .any(|p| matches!(p, PlannedFetch::Init))
}

fn collect_events(events: &mut kithara_events::EventReceiver<HlsEvent>) -> Vec<HlsEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect()
}

#[kithara::test]
fn placeholder_size_uses_duration_as_route_geometry() {
    let size = segment_placeholder_size(Duration::from_secs(2), Some(64_000));

    assert_eq!(size, 8 * 1024);
    assert!(
        !SegmentSize::placeholder(size).is_exact(),
        "duration-derived route sizes must stay non-exact"
    );
}

#[kithara::test(tokio)]
async fn cache_complete_publishes_once_after_full_commit() {
    let ctx = test_ctx(3);
    let mut events = ctx.bus.subscribe();
    let v = VariantParts {
        init: make_init(8, &ctx.scope),
        segments: (0..2).map(|idx| make_seg(idx, 4, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    if let Some(init) = v.init() {
        let key = init.resource_id().clone();
        let AcquisitionResult::Pending(writer) =
            ctx.scope.store().acquire_resource(&key, None).unwrap()
        else {
            panic!("init must acquire as Pending");
        };
        writer.write_at(0, b"initinit").unwrap();
        writer.commit(Some(8)).unwrap();
        init.state().mark_loaded();
    }
    for segment in v.segments().iter() {
        let key = segment.resource_id().clone();
        let AcquisitionResult::Pending(writer) =
            ctx.scope.store().acquire_resource(&key, None).unwrap()
        else {
            panic!("segment must acquire as Pending");
        };
        writer.write_at(0, b"data").unwrap();
        writer.commit(Some(4)).unwrap();
        segment.state().mark_loaded();
    }

    ctx.bus
        .publish(v.take_cache_complete().expect("full cache"));
    assert!(v.take_cache_complete().is_none());

    let events = collect_events(&mut events);
    let cache_complete_count = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                HlsEvent::CacheComplete {
                    total_bytes: Some(16),
                }
            )
        })
        .count();
    assert_eq!(cache_complete_count, 1);
}

#[kithara::test(tokio)]
async fn range_ready_clamps_tail_seek_alias_to_eof() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..3).map(|idx| make_seg(idx, 10, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacHeV2),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    for segment in v.segments().iter() {
        let key = segment.resource_id().clone();
        let AcquisitionResult::Pending(writer) = ctx
            .scope
            .store()
            .acquire_resource(&key, None)
            .expect("acquire segment")
        else {
            panic!("segment resource must be pending");
        };
        let segment_len =
            usize::try_from(segment.len()).expect("test segment length must fit usize");
        let bytes = vec![0u8; segment_len];
        writer.write_at(0, &bytes).expect("write segment");
        writer
            .commit(Some(bytes.len() as u64))
            .expect("commit segment");
    }

    let anchor = v.segment_byte_offset(1).expect("segment 1 offset");
    v.set_seek_alias(anchor, 1);

    assert!(
        v.range_ready(&(anchor..anchor + 64)),
        "tail range that starts in a seek alias must clamp to ready EOF"
    );
}

#[kithara::test(tokio)]
async fn segment_aware_seek_alias_routes_tail_by_segment_index() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..4).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = 1_000;

    v.set_seek_alias(anchor, 2);

    assert_eq!(v.find_at_offset(anchor), Some((2, anchor, 100)));
    assert_eq!(v.find_at_offset(anchor + 99), Some((2, anchor, 100)));
    assert_eq!(v.find_at_offset(anchor + 100), Some((3, anchor + 100, 100)));
    assert_eq!(v.find_at_offset(anchor + 200), None);
}

#[kithara::test(tokio)]
async fn segment_aware_seek_descriptors_keep_the_readers_coordinates_after_prefix_growth() {
    let ctx = test_ctx(3);
    let variant = VariantParts {
        init: None,
        segments: (0..4)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = variant
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("seek anchor")
        .expect("segmented seek");
    variant.apply_resolved_size(SizeDemand::Segment(0), 200);

    let descriptor = variant.descriptor(2).expect("target segment");
    assert_eq!(
        descriptor.byte_range,
        anchor.byte_offset..anchor.byte_offset + 100
    );
    assert_eq!(
        variant.find_at_offset(descriptor.byte_range.start),
        Some((2, descriptor.byte_range.start, 100))
    );
    assert_eq!(
        variant.descriptor(3).expect("next segment").byte_range,
        anchor.byte_offset + 100..anchor.byte_offset + 200
    );
    assert_eq!(
        variant
            .descriptor_after_byte(anchor.byte_offset + 1)
            .expect("next descriptor")
            .byte_range,
        anchor.byte_offset + 100..anchor.byte_offset + 200
    );
    assert_eq!(
        variant
            .descriptor_at_time(Duration::from_secs(4))
            .expect("target time")
            .byte_range,
        descriptor.byte_range
    );
    assert_eq!(
        variant.segment_byte_offset(2),
        Some(200),
        "a prefix probe is deferred until the byte frame resets"
    );
    variant.reset_for_seek();
    assert_eq!(variant.segment_byte_offset(2), Some(300));
}

#[kithara::test(tokio)]
#[case::aac(AudioCodec::AacLc)]
#[case::flac(AudioCodec::Flac)]
async fn late_prefix_size_probe_keeps_preroll_reads_on_their_resource(#[case] codec: AudioCodec) {
    let ctx = test_ctx(3);
    let variant = VariantParts {
        init: None,
        segments: (0..3)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(codec),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    for idx in [1_u32, 2] {
        let key = variant.segments()[idx as usize].resource_id().clone();
        let AcquisitionResult::Pending(writer) = ctx
            .scope
            .store()
            .acquire_resource(&key, None)
            .expect("acquire segment")
        else {
            panic!("fresh segment must acquire a writer");
        };
        let value = u8::try_from(idx).expect("fixture value");
        writer.write_at(0, &[value; 100]).expect("write segment");
        drop(writer.commit(Some(100)).expect("commit segment"));
        settle_seg(&variant, &ctx, idx, 100);
    }
    let anchor = variant
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("seek anchor")
        .expect("target segment");
    assert_eq!(anchor.byte_offset, 200);
    let session = active_session(&variant, &ctx, anchor.byte_offset);
    assert!(variant.apply_resolved_size(SizeDemand::Segment(0), 200));

    let preroll = variant.descriptor(1).expect("preroll descriptor");
    session.seek_to_byte(preroll.byte_range.start);
    let mut bytes = [0_u8; 4];
    assert!(matches!(
        variant
            .read_at(session.position(), &mut bytes)
            .expect("preroll read"),
        ReadOutcome::Bytes(_)
    ));
    assert_eq!(bytes, [1; 4], "preroll bytes must not come from the target");
    variant.reset_for_seek();
    assert_eq!(variant.segment_byte_offset(1), Some(200));
}

#[kithara::test(tokio)]
#[case::byte_window(Some(150), None, 250)]
#[case::segment_window(None, Some(2), 300)]
async fn dispatch_windows_follow_seek_alias_after_prefix_growth(
    #[case] byte_window: Option<u64>,
    #[case] segment_window: Option<usize>,
    #[case] resume_byte: u64,
) {
    let mut ctx = test_ctx(5);
    Arc::get_mut(&mut ctx.config)
        .expect("unshared test config")
        .look_ahead_bytes = byte_window;
    ctx.look_ahead_segments = segment_window;
    let variant = VariantParts {
        init: None,
        segments: (0..5)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = variant
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("seek anchor")
        .expect("segmented seek");
    variant.apply_resolved_size(SizeDemand::Segment(0), 400);
    variant.rebuild(&ctx, 2);
    let session = active_session(&variant, &ctx, anchor.byte_offset);

    let commands = session.dispatch(&ctx, 5);
    let urls: Vec<_> = commands
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(urls, vec![segment_url(2), segment_url(3)]);
    assert!(!variant.take_prefetch_resume_at(resume_byte - 1));
    assert!(variant.take_prefetch_resume_at(resume_byte));
}

#[kithara::test(tokio)]
#[case::unchanged_cursor(false)]
#[case::advanced_during_dispatch(true)]
async fn default_byte_window_publishes_its_resume_threshold(#[case] advanced: bool) {
    use std::cell::Cell;

    use kithara_stream::{DeferredWake, mock::CountingWorkerWake};
    use kithara_test_utils::mock::CallCounter;

    let mut ctx = test_ctx(4);
    Arc::get_mut(&mut ctx.config)
        .expect("unshared test config")
        .look_ahead_bytes = advanced.then_some(consts::DEFAULT_LOOK_AHEAD_BYTES);
    let size = consts::DEFAULT_LOOK_AHEAD_BYTES + 100;
    let variant = VariantParts {
        init: None,
        segments: (0..3)
            .map(|idx| make_placeholder_seg(idx, size, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    variant.rebuild(&ctx, 0);
    let wakes = CallCounter::default();
    ctx.signal.set_peer_wake(
        Arc::new(DeferredWake::default()),
        Arc::new(CountingWorkerWake::new(wakes.clone())),
    );
    let sampled = Cell::new(false);
    let cancel = CancelToken::never();
    let lookahead = Mutex::default();
    let commands = variant.dispatch_from(
        &ctx,
        4,
        || {
            if sampled.replace(true) && advanced {
                100
            } else {
                0
            }
        },
        None,
        true,
        DispatchTokens {
            metadata: cancel.clone(),
            fetch: cancel,
            lookahead: &lookahead,
        },
    );
    assert_eq!(commands.len(), 1);
    assert_eq!(wakes.get(), usize::from(advanced));
    assert!(!variant.take_prefetch_resume_at(99));
    assert_eq!(variant.take_prefetch_resume_at(100), !advanced);
}

#[kithara::test(tokio)]
async fn segment_aware_byte_seek_retires_stale_time_alias() {
    let ctx = test_ctx(3);
    let variant = VariantParts {
        init: None,
        segments: (0..4)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = variant
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("time seek")
        .expect("segment anchor");
    let session = active_session(&variant, &ctx, anchor.byte_offset);
    variant.apply_resolved_size(SizeDemand::Segment(1), 200);
    let mut refreshed = variant.descriptor(2).expect("refreshed target segment");
    let natural_offset = variant
        .segment_byte_offset(2)
        .expect("refreshed natural segment offset");
    refreshed.byte_range =
        natural_offset..natural_offset + (refreshed.byte_range.end - refreshed.byte_range.start);
    assert_ne!(refreshed.byte_range.start, anchor.byte_offset);

    session.seek_to_byte(refreshed.byte_range.start);

    assert_eq!(
        session.find_at_offset(refreshed.byte_range.start),
        Some((2, refreshed.byte_range.start, 100)),
    );
    assert!(!seek_projection_is_live(&variant));
}

#[kithara::test(tokio)]
async fn position_starts_at_zero() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400], &ctx);
    let session = active_session(&v, &ctx, 0);
    assert_eq!(session.position(), 0);
}

#[kithara::test(tokio)]
async fn descriptor_at_byte_uses_the_find_at_offset_range() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400, 400, 400], &ctx);

    let descriptor = v.descriptor_at_byte(1_050).expect("segment 2 resolves");

    assert_eq!(descriptor.segment_index, 2);
    assert_eq!(
        descriptor.byte_range,
        1_000..1_400,
        "ByteMap descriptors must use the same coordinates as \
         find_at_offset/read_at/phase_at"
    );
}

#[kithara::test(tokio)]
async fn reset_to_full_range_uses_live_init_size() {
    let ctx = test_ctx(3);
    let v = make_var(0, 600, &[400, 400], &ctx);

    v.layout.apply_commit(|| {
        v.apply_loaded_size(PlannedFetch::Init, 588);
        v.init_size()
    });

    v.reset_to_full_range();

    assert_eq!(
        v.segment_byte_offset(0),
        Some(588),
        "full-range reset must use the committed live init length"
    );
}

#[kithara::test(tokio)]
async fn advance_increments_position() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400], &ctx);
    let session = active_session(&v, &ctx, 0);
    session.advance(64);
    assert_eq!(session.position(), 64);
    session.advance(36);
    assert_eq!(session.position(), 100);
}

#[kithara::test(tokio)]
async fn set_position_overrides_cursor() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400], &ctx);
    let session = active_session(&v, &ctx, 0);
    session.advance(50);
    session.set_position(1234);
    assert_eq!(session.position(), 1234);
}

#[kithara::test(tokio)]
async fn find_at_offset_inside_init_prefix_is_none() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400], &ctx);
    assert!(v.find_at_offset(0).is_none());
    assert!(v.find_at_offset(199).is_none());
}

#[kithara::test(tokio)]
async fn demand_segment_at_offset_inside_init_prefix_is_segment_zero() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400], &ctx);
    assert_eq!(v.demand_segment_at_offset(0), Some(0));
    assert_eq!(v.demand_segment_at_offset(199), Some(0));
}

#[kithara::test(tokio)]
async fn reader_warmup_starting_in_init_prefix_rebuilds_from_segment_zero() {
    let ctx = test_ctx(3);
    let v = make_var(0, 48, &[64, 64, 64], &ctx);
    let profile = ReaderProfile::new(
        ReaderInput::Incremental,
        ReaderWarmup::ReadBehind {
            max_bytes: NonZeroU64::new(100).expect("non-zero warmup"),
        },
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );

    v.prepare_reader(profile, Duration::from_secs(2))
        .expect("reader preparation");

    let queue: Vec<_> = v.flow.queue.lock().iter().copied().collect();
    assert_eq!(
        queue,
        vec![
            PlannedFetch::Init,
            PlannedFetch::Segment(0),
            PlannedFetch::Segment(1),
            PlannedFetch::Segment(2),
        ]
    );
}

#[kithara::test(tokio)]
async fn find_at_offset_at_init_size_returns_segment_zero() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400], &ctx);
    let (idx, byte_offset, _) = v.find_at_offset(200).expect("hit");
    assert_eq!(idx, 0);
    assert_eq!(byte_offset, 200);
}

#[kithara::test(tokio)]
async fn find_at_offset_mid_segment_binary_search() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[400, 400, 400, 400], &ctx);
    let (idx, _, _) = v.find_at_offset(550).expect("mid-segment");
    assert_eq!(idx, 1);
    let (idx, _, _) = v.find_at_offset(1199).expect("last byte of seg 2");
    assert_eq!(idx, 2);
    let (idx, _, _) = v.find_at_offset(1200).expect("first byte of seg 3");
    assert_eq!(idx, 3);
}

#[kithara::test(tokio)]
async fn find_at_offset_reflects_post_commit_size_shrink() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[400, 400, 400, 400], &ctx);

    let (idx, off, size) = v.find_at_offset(450).expect("seg 1 before shrink");
    assert_eq!((idx, off, size), (1, 400, 400));

    v.layout.apply_commit(|| {
        v.segments()[0].size().set_exact(384);
        v.init_size()
    });

    let (idx, off, size) = v.find_at_offset(390).expect("seg 1 after shrink");
    assert_eq!(
        (idx, off, size),
        (1, 384, 400),
        "shrinking seg 0 slides seg 1 down by the stripped delta"
    );
    assert!(
        v.find_at_offset(383).is_some_and(|(i, ..)| i == 0),
        "byte 384 is seg 1's new start, so 383 is the last byte of the shrunk seg 0"
    );
    assert!(
        v.find_at_offset(384).is_some_and(|(i, ..)| i == 1),
        "byte 384 belongs to seg 1 after the shrink"
    );
}

/// `total_bytes()` is a lock-free `AtomicU64` snapshot (RT produce-core read).
/// It must still track every write-lock mutation — a post-commit size shrink
/// republishes the cached total.
#[kithara::test(tokio)]
async fn total_bytes_lock_free_tracks_commit() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400, 400, 400], &ctx);
    assert_eq!(v.total_bytes(), 200 + 400 * 4, "init + 4 media segments");

    v.layout.apply_commit(|| {
        v.segments()[0].size().set_exact(384);
        v.init_size()
    });
    assert_eq!(
        v.total_bytes(),
        200 + 384 + 400 * 3,
        "lock-free total reflects the post-commit shrink of seg 0"
    );
}

/// The produce-core lookup takes only a shared read-lock on the Layout
/// frame, so it can never resize the offset table (resize needs the
/// exclusive lock). Verify repeated lookups stay self-consistent across
/// the whole virtual range.
#[kithara::test(tokio)]
async fn find_at_offset_is_stable_over_repeated_lookups() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[400, 400, 400, 400], &ctx);

    for byte in 0..1_600_u64 {
        let (idx, off, size) = v.find_at_offset(byte).expect("every media byte resolves");
        assert!(
            off <= byte && byte < off + size,
            "byte {byte} inside its segment"
        );
        assert_eq!(u64::from(idx), byte / 400, "400-byte segments map linearly");
    }
    assert!(
        v.find_at_offset(1_600).is_none(),
        "one past the last byte is EOF"
    );
}

#[kithara::test(tokio)]
async fn total_bytes_includes_init_and_segments() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400, 400, 400], &ctx);
    assert_eq!(v.total_bytes(), 200 + 400 * 4);
}

#[kithara::test(tokio)]
async fn init_byte_range_present_when_size_positive() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[], &ctx);
    assert_eq!(v.init_byte_range(), 0..200);
}

#[kithara::test(tokio)]
async fn init_byte_range_empty_when_size_zero() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[], &ctx);
    assert!(v.init_byte_range().is_empty());
}

/// `init_size == 0` (no `#EXT-X-MAP`, byte-range-embedded init, or a failed
/// separate init URL) is exactly a `None` init slot (old `VariantInit::NotApplicable`):
/// no separate init resource, no `about:blank` acquire, and `rebuild` never
/// enqueues `PlannedFetch::Init`.
#[kithara::test(tokio)]
async fn variant_init_not_applicable_no_acquire() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[400, 400], &ctx);
    assert!(
        v.init().is_none(),
        "init_size == 0 must construct as a None init slot (old NotApplicable)"
    );
    assert_eq!(v.init_size(), 0);
    assert!(
        v.init_resource().is_none(),
        "a None init slot carries no init resource"
    );
    v.rebuild(&ctx, 0);
    assert!(
        !queue_has_init(&v),
        "a None init slot must never enqueue PlannedFetch::Init"
    );
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 2, "only the two media segments dispatch");
    let seg0_url = v.segments()[0].url().clone();
    assert_eq!(
        cmds[0].url().clone(),
        seg0_url,
        "first cmd is seg 0, not an init"
    );
}

#[kithara::test(tokio)]
#[case::sized_cursor(200, false)]
#[case::sized_wait(200, true)]
#[case::unknown_size_cursor(0, false)]
#[case::unknown_size_wait(0, true)]
async fn metadata_only_head_dispatches_init_until_the_reader_demands_media(
    #[case] size: u64,
    #[case] parked_read: bool,
) {
    let ctx = test_ctx(3);
    let variant = VariantParts {
        init: Some(make_placeholder_init(size, &ctx.scope)),
        segments: vec![make_seg(0, 400, &ctx.scope), make_seg(1, 400, &ctx.scope)],
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    variant.rebuild(&ctx, 0);
    let session = HlsSession::inactive(
        CancelToken::never(),
        ctx.signal.clone(),
        0,
        Arc::clone(&variant),
        None,
    );
    let mut commands = session.dispatch_head(&ctx, 10);
    assert_eq!(commands.len(), 1, "metadata discovery requests only init");
    assert_eq!(commands[0].url(), variant.init().expect("init").url());
    assert!(
        session.dispatch_head(&ctx, 10).is_empty(),
        "in-flight init does not admit media"
    );
    let command = &mut commands[0];
    command.take_writer().expect("init writer")(&[9; 200]).expect("init body");
    command.take_on_complete().expect("init completion")(200, None, None);
    assert!(
        session.dispatch_head(&ctx, 10).is_empty(),
        "loaded init does not prefetch media"
    );
    if parked_read {
        assert!(matches!(
            variant.wait_range(200..201, Some(Duration::ZERO)),
            Err(StreamError::Source(SourceError::WaitBudgetExceeded))
        ));
        assert_eq!(session.position(), 0);
    } else {
        session.advance(200);
    }
    let media = session.dispatch_head(&ctx, 10);
    assert_eq!(media.len(), 1);
    assert_eq!(
        media[0].url(),
        variant.segments().segment(0).expect("segment zero").url()
    );
}

/// `init_size > 0` (fMP4 `#EXT-X-MAP` with a known size) is a present
/// `Some(Segment::Init)`: a real, separately-fetched init segment that is
/// enqueued first and acquired exactly as before.
#[kithara::test(tokio)]
async fn variant_init_pending_for_fmp4() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400], &ctx);
    let Some(entry @ Segment::Init(_)) = v.init() else {
        panic!("init_size > 0 must construct as Some(Segment::Init)");
    };
    assert_eq!(entry.size().get(), 200);
    assert_eq!(v.init_size(), 200);
    let init_url = entry.url().clone();
    assert!(
        v.init_resource().is_some(),
        "Pending init exposes its resource key"
    );
    v.rebuild(&ctx, 0);
    assert!(
        queue_has_init(&v),
        "Pending init must enqueue PlannedFetch::Init first"
    );
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 3, "init + two media segments dispatch");
    assert_eq!(cmds[0].url().clone(), init_url, "init dispatched first");
}

/// Frozen-discriminator guard: `init.size` only ever shrinks post-commit
/// (known/probed size -> committed `final_len`); it never crosses 0 -> positive.
/// So a present `Some(Segment::Init)` constructed with `init_size > 0` stays
/// present even after a commit shrink — the `Option<Segment>` discriminant is
/// equivalent to the old dynamic `init_size() > 0` check at every later read.
#[kithara::test(tokio)]
async fn variant_init_pending_stays_pending_after_commit_shrink() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400], &ctx);

    v.layout.apply_commit(|| {
        v.apply_loaded_size(PlannedFetch::Init, 160);
        v.init_size()
    });

    assert_eq!(v.init_size(), 160, "init size shrinks on commit");
    assert!(
        matches!(v.init(), Some(Segment::Init(_))),
        "a shrink (still > 0) keeps the init present — size never crosses to 0"
    );
    assert!(v.init_resource().is_some());
}

/// Regression: an `#EXT-X-MAP` init whose size is not yet known is still a real
/// init that must be fetched. Existence follows the EXT-X-MAP URL, not the byte
/// size. Misclassifying it as
/// a `None` init slot drops the init: `read_at(0)` then routes to the media
/// loop and serves segment 0's container where the demuxer expects `ftyp`
/// ("`re_mp4`: ftyp not found"), or the reader wedges ("no progress").
#[kithara::test(tokio)]
async fn init_with_url_but_unknown_size_is_pending() {
    let ctx = test_ctx(3);
    let url: Url = "https://example.com/init.mp4".parse().expect("valid url");
    let playlist = PlaylistState::new(vec![VariantState {
        has_end_list: true,
        codec: None,
        container: None,
        init_url: Some(url),
        segments: Vec::new(),
    }]);

    let init = HlsVariant::build_init_entry(&playlist, 0, None, &ctx).expect("init entry");

    assert!(
        matches!(init, Some(Segment::Init(_))),
        "EXT-X-MAP init with an unknown size must stay present \
         (existence follows the URL, not the byte size), got {init:?}"
    );
}

/// Regression for the `read_at` init-prefix guard. While an `#EXT-X-MAP` init
/// is declared but not yet sized (`init_size() == 0` — a failed/absent init
/// HEAD, or the window before the init commits), the offset table seeds
/// segment 0 at offset 0. A read at offset 0 must NOT serve that media — doing
/// so hands the demuxer segment 0's container where the init's `ftyp` belongs
/// ("`re_mp4`: ftyp not found"). The read is held pending until the init sizes
/// the prefix.
#[kithara::test(tokio)]
#[case::initial(false)]
#[case::retained(true)]
async fn read_at_zero_holds_pending_while_init_unsized(#[case] retained: bool) {
    let ctx = test_ctx(3);
    let init_url: Url = "https://example.com/init.mp4".parse().expect("valid url");
    let init = Some(Segment::Init(InitSegment {
        resource_id: ctx
            .scope
            .key(&AssetResource::Url(init_url.clone()))
            .expect("init key"),
        url: init_url,
        state: SegmentSlotState::missing(),
        size: SegmentSize::seed(0),
        content: SegmentContent::Plain,
    }));
    let v = VariantParts {
        init,
        segments: (0..if retained { 4 } else { 1 })
            .map(|index| make_seg(index, 1024, &ctx.scope))
            .collect(),
        codec: None,
        container: None,
    }
    .into_variant(
        0,
        &ctx,
        if retained {
            PlaylistTail::from(&live_manifest(0, 4, false))
        } else {
            PlaylistTail::Complete
        },
    );

    if retained {
        let mut media = live_manifest(0, 4, false);
        advance_live(&v, &ctx, &mut media, 2);
        assert_eq!(v.segments().first_segment(), 1);
    }
    assert_eq!(
        v.published_reader_segment(0),
        Some(v.segments().first_segment())
    );
    assert!(
        v.init_prefix_is_unsized(),
        "addressable unsized init must gate reads"
    );
    assert!(
        v.has_init() && v.init_size() == 0,
        "precondition: a declared but unsized init"
    );
    assert!(
        retained || v.find_at_offset(0).is_some(),
        "the trap: segment 0 is addressable at offset 0 while the init is unsized"
    );

    // Commit segment 0's bytes so an *unguarded* read_at(0) would serve them.
    let seg0_key = v.segments()[0].resource_id().clone();
    let AcquisitionResult::Pending(writer) = ctx
        .scope
        .store()
        .acquire_resource(&seg0_key, None)
        .expect("acquire segment 0")
    else {
        panic!("segment 0 resource must be pending");
    };
    // Commit a full 1024-byte segment (matching the size atom) so an unguarded
    // read_at(0) resolves a satisfiable range and returns the bytes — making
    // this a genuine red-without-the-guard regression, not a range-pending
    // artifact. The `RIFF` magic stands in for "segment 0's container, not the
    // init's `ftyp`".
    let mut media = vec![0u8; 1024];
    media[..4].copy_from_slice(b"RIFF");
    writer.write_at(0, &media).expect("write segment 0");
    writer
        .commit(Some(media.len() as u64))
        .expect("commit segment 0");

    let mut buf = [0u8; 64];
    let outcome = v.read_at(0, &mut buf).expect("read_at(0)");
    assert!(
        matches!(outcome, ReadOutcome::Pending(_)),
        "read_at(0) must hold pending while the init is unsized, not serve \
         segment 0's container; got {outcome:?}"
    );
    assert_ne!(
        &buf[..4],
        b"RIFF",
        "segment 0's container must not have been served at offset 0"
    );
}

#[kithara::test(tokio)]
async fn descriptor_at_time_clamps_to_last() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100, 100], &ctx);
    let d = v
        .descriptor_at_time(Duration::from_secs(2))
        .expect("descriptor");
    assert_eq!(d.segment_index, 1);
    let d = v
        .descriptor_at_time(Duration::from_secs(999))
        .expect("descriptor");
    assert_eq!(d.segment_index, 2);
}

#[kithara::test(tokio)]
#[case::unknown_size(0)]
#[case::sized(256)]
async fn failed_init_prevents_loaded_media_from_satisfying_the_read(#[case] init_size: u64) {
    let ctx = test_ctx(3);
    let init = if init_size == 0 {
        Some(make_placeholder_init(0, &ctx.scope))
    } else {
        make_init(init_size, &ctx.scope)
    };
    let v = VariantParts {
        init,
        segments: vec![make_seg(0, 64, &ctx.scope)],
        codec: None,
        container: None,
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    write_seg_bytes(&v, &ctx, 0, 64);
    settle_seg(&v, &ctx, 0, 64);
    assert!(v.segment_loaded(0));
    assert!(v.segment_contains(0, 0..64));
    let claim = v
        .init()
        .expect("declared init")
        .state()
        .try_claim(
            PlannedFetch::Init,
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("init claim");
    claim.into_failed(None);
    assert!(v.init_failed());

    let range = 0..16;
    let mut buf = [0xa5; 16];
    assert!(matches!(
        v.read_at(0, &mut buf).expect("read"),
        ReadOutcome::Pending(_)
    ));
    assert_eq!(buf, [0xa5; 16]);
    assert!(!v.range_ready(&range));
    assert!(matches!(
        v.wait_range(range.clone(), Some(Duration::ZERO)),
        Err(StreamError::Source(SourceError::SegmentUnavailable))
    ));
    assert!(matches!(
        v.poll_range(range),
        Err(StreamError::Source(SourceError::SegmentUnavailable))
    ));
}

/// A terminal fetch failure surfaces the typed cause it settled with: a
/// refused segment reports its HTTP status and `Retry-After` through the
/// reader, so the loader classifies the refusal instead of an untyped
/// absence.
#[kithara::test(tokio)]
async fn a_refused_segment_surfaces_its_typed_fetch_cause() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: Some(make_placeholder_init(0, &ctx.scope)),
        segments: vec![make_seg(0, 64, &ctx.scope)],
        codec: None,
        container: None,
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let claim = v
        .segments()
        .segment(0)
        .expect("segment")
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("segment claim");
    claim.into_failed(Some(NetError::Status {
        status: NonZeroU16::new(401).expect("non-zero HTTP status"),
        url: None,
        body: None,
        retry_after_secs: Some(30),
    }));

    let range = 0..16;
    let error = v
        .wait_range(range.clone(), Some(Duration::ZERO))
        .expect_err("the refused segment settles the wait");
    assert_eq!(net_refusal(&error), Some((401, Some(30))));
    let error = v.poll_range(range).expect_err("the refusal is not ready");
    assert_eq!(net_refusal(&error), Some((401, Some(30))));
}

#[kithara::test(tokio)]
async fn an_unsized_init_keeps_its_own_reader_demand() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: Some(make_placeholder_init(0, &ctx.scope)),
        segments: vec![make_seg(0, 64, &ctx.scope)],
        codec: None,
        container: None,
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    write_seg_bytes(&v, &ctx, 0, 64);
    settle_seg(&v, &ctx, 0, 64);
    assert!(v.segment_contains(0, 0..64));
    let init = v.init().expect("declared init");
    let _claim = init
        .state()
        .try_claim(
            PlannedFetch::Init,
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("init claim");

    assert_eq!(v.phase_at(0..16), SourcePhase::WaitingDemand);
    assert!(!init.state().is_reader_demanded());
    assert!(matches!(
        v.poll_range(0..16),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    assert!(!init.state().is_reader_demanded());
    assert!(matches!(
        v.wait_range(0..16, Some(Duration::ZERO)),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    assert!(init.state().is_reader_demanded());
}

#[kithara::test(tokio)]
async fn seek_point_at_time_returns_bounds_and_clamps() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100, 100], &ctx);
    let (idx, start, end) = v
        .seek_point_at_time(Duration::from_secs(3))
        .expect("seek point");
    assert_eq!(idx, 1);
    assert_eq!(start, Duration::from_secs(2));
    assert_eq!(end, Duration::from_secs(4));

    let (idx, start, end) = v
        .seek_point_at_time(Duration::from_secs(999))
        .expect("seek point clamps to last");
    assert_eq!(idx, 2);
    assert_eq!(start, Duration::from_secs(4));
    assert_eq!(end, Duration::from_secs(6));
}

#[kithara::test(tokio)]
async fn descriptor_after_byte_finds_next_segment() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100, 100], &ctx);
    assert!(v.descriptor(3).is_none());
    let d = v.descriptor_after_byte(50).expect("descriptor");
    assert_eq!(d.segment_index, 1);
    let d = v.descriptor_after_byte(100).expect("descriptor");
    assert_eq!(d.segment_index, 1);
}

#[kithara::test(tokio)]
async fn rebuild_refills_queue_without_touching_session_cancel() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100; 6], &ctx);
    push_planned(&v, 0);
    let token = CancelToken::root();
    let session = HlsSession::active(token.clone(), ctx.signal.clone(), 0, Arc::clone(&v), 0);
    assert!(!token.is_cancelled());
    v.rebuild(&ctx, 2);
    assert!(
        !token.is_cancelled(),
        "rebuild must not cancel its reader session"
    );
    assert_eq!(session.position(), 0);
    assert_eq!(queue_seg_indices(&v), vec![2, 3, 4, 5]);
}

#[kithara::test(tokio)]
async fn segment_aware_rebuild_at_time_prefetches_seek_preroll_segment() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    let target = v
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("target anchor")
        .expect("target segment")
        .segment_index
        .expect("target segment index");

    v.rebuild(&ctx, v.seek_readahead_start_segment(target));

    assert_eq!(target, 2, "time seek still lands on the target segment");
    assert_eq!(
        queue_seg_indices(&v),
        vec![1, 2, 3, 4],
        "segment-aware seek must fetch the codec pre-roll segment too"
    );
    assert_eq!(
        v.prefetch_anchor(),
        v.segment_byte_offset(1).expect("pre-roll segment offset")
    );
}

#[kithara::test(tokio)]
async fn segment_aware_seek_time_anchor_leaves_the_fetch_plan_to_the_peer() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    v.rebuild(&ctx, 0);
    let plan_before = queue_seg_indices(&v);

    let anchor = v
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("seek anchor")
        .expect("segment-aware anchor");

    assert_eq!(anchor.segment_index, Some(2));
    assert_eq!(
        anchor.byte_offset, 200,
        "decoder anchor remains the target segment boundary"
    );
    assert_eq!(
        queue_seg_indices(&v),
        plan_before,
        "the fetch plan is the peer's; anchor resolution must not touch it"
    );
    assert_eq!(v.prefetch_anchor(), 100);
}

#[kithara::test(tokio)]
async fn segment_aware_rebuild_with_decoder_probe_fetches_recreate_preroll_segment() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    v.rebuild_with_decoder_probe(&ctx, 2);

    assert!(queue_has_init(&v));
    assert_eq!(
        queue_seg_indices(&v),
        vec![0, 1, 2, 3, 4],
        "format-boundary decoder seek must fetch the codec pre-roll segment"
    );
}

#[kithara::test(tokio)]
async fn exact_size_rebuild_at_time_starts_at_target_segment() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    let target = v
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("target anchor")
        .expect("target segment")
        .segment_index
        .expect("target segment index");

    assert_eq!(target, 2);
    v.rebuild(&ctx, v.seek_readahead_start_segment(target));

    assert_eq!(queue_seg_indices(&v), vec![2, 3, 4]);
    assert_eq!(
        v.prefetch_anchor(),
        v.segment_byte_offset(2).expect("target segment offset")
    );
}

#[kithara::test(tokio)]
async fn exact_size_rebuild_with_decoder_probe_starts_tail_at_target_segment() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    v.rebuild_with_decoder_probe(&ctx, 2);

    assert!(queue_has_init(&v));
    assert_eq!(queue_seg_indices(&v), vec![0, 2, 3, 4]);
}

#[kithara::test(tokio)]
async fn incoming_reader_preparation_keeps_the_landing_fetch_anchor() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let profile = ReaderProfile::new(
        ReaderInput::Incremental,
        ReaderWarmup::None,
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );

    let preparation = v
        .prepare_reader(profile, Duration::from_secs(4))
        .expect("incoming reader preparation");

    assert_eq!(preparation.anchor().segment_index, Some(2));
    assert_eq!(preparation.anchor().byte_offset, 248);
    assert!(queue_has_init(&v));
    // The plan reaches one segment behind the landing even here, where byte
    // sizes are exact: a demuxer parks at the packet boundary at or before the
    // landing, and the landing is a segment start, so its first packet begins in
    // segment 1. Exactness of byte sizes says nothing about the packet grid.
    // Nothing else precedes the landing — no head-of-stream decoder probe.
    assert_eq!(queue_seg_indices(&v), vec![1, 2, 3, 4]);
    // Only the plan reaches back — the anchor the reader is opened at, and the
    // prefetch it drives, both stay on the landing.
    assert_eq!(v.prefetch_anchor(), 248);
}

#[kithara::test(tokio)]
async fn an_init_less_reader_plans_the_header_segment_behind_its_tail() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let profile = ReaderProfile::new(
        ReaderInput::InitOnly,
        ReaderWarmup::None,
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );

    let preparation = v
        .prepare_reader(profile, Duration::from_secs(4))
        .expect("incoming reader preparation");

    assert!(!v.reader_is_ready(&preparation).expect("readiness poll"));
    // Readiness waits on the header as well as the forward window, and without an
    // `EXT-X-MAP` the header is segment 0 — behind the tail, so only this plan can
    // owe it. Dropped, it is neither downloading nor planned, and the wait never ends.
    assert_eq!(queue_seg_indices(&v), vec![0, 1, 2, 3, 4]);
}

#[kithara::test(tokio)]
async fn a_map_bearing_reader_leaves_the_header_to_its_init_fetch() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let profile = ReaderProfile::new(
        ReaderInput::InitOnly,
        ReaderWarmup::None,
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );

    v.prepare_reader(profile, Duration::from_secs(4))
        .expect("incoming reader preparation");

    assert!(queue_has_init(&v));
    assert_eq!(queue_seg_indices(&v), vec![1, 2, 3, 4]);
}

#[kithara::test(tokio)]
async fn incoming_session_leads_with_the_landing_and_skips_everything_before_it() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..6).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(1, &ctx, PlaylistTail::Complete);
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    abr.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
    let claim = abr
        .claim_pending_decision(VariantIndex::new(0))
        .expect("incoming transition claim");
    let transition = VariantTransition::new(
        VariantTransitionId::new(claim.ticket()),
        VariantIndex::new(0),
        VariantIndex::new(1),
    );
    let profile = ReaderProfile::new(
        ReaderInput::Incremental,
        ReaderWarmup::None,
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );

    let session = HlsSession::incoming(
        CancelToken::never(),
        profile,
        ctx.signal,
        transition,
        Arc::clone(&v),
        Duration::from_secs(8),
    )
    .expect("incoming session");

    assert_eq!(session.position(), 0);
    assert!(!seek_projection_is_live(&v));
    assert!(queue_has_init(&v));
    // The landing's backoff, the landing, then forward — and nothing before
    // them. No head-of-stream decoder probe: this reader opens on the landing
    // anchor and seeks straight to it, so it never reads segment 0, and
    // fetching it only delays the segment readiness is waiting for.
    assert_eq!(queue_seg_indices(&v), vec![3, 4, 5]);
    assert!(
        queue_seg_indices(&v)
            .iter()
            .all(|segment| !(0..3).contains(segment))
    );
    assert_eq!(
        v.prefetch_anchor(),
        v.segment_byte_offset(4).expect("landing segment offset")
    );
}

#[kithara::test(tokio)]
async fn incoming_session_dispatches_only_the_decoder_construction_window() {
    let ctx = test_ctx(10);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..10).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(1, &ctx, PlaylistTail::Complete);
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    abr.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
    let claim = abr
        .claim_pending_decision(VariantIndex::new(0))
        .expect("incoming transition claim");
    let transition = VariantTransition::new(
        VariantTransitionId::new(claim.ticket()),
        VariantIndex::new(0),
        VariantIndex::new(1),
    );
    let profile = ReaderProfile::new(
        ReaderInput::Incremental,
        ReaderWarmup::None,
        NonZeroU64::new(64).expect("non-zero read ahead"),
    );
    let session = HlsSession::incoming(
        CancelToken::never(),
        profile,
        ctx.signal.clone(),
        transition,
        Arc::clone(&v),
        Duration::from_secs(8),
    )
    .expect("incoming session");

    let mut commands = session.dispatch_constructing(&ctx, 10);

    assert_eq!(
        commands.len(),
        3,
        "init, the landing backoff, and the landing"
    );
    assert_eq!(queue_seg_indices(&v), vec![5, 6, 7, 8, 9]);
    assert!(session.dispatch_constructing(&ctx, 10).is_empty());

    // The cap belongs to construction, not to the session. Once the reader is
    // transferred the decoder primes through it, and a session still pinned to
    // the window it was *built* from stops serving those reads: its staged span
    // freezes and the outgoing frontier it is chasing walks away for good.
    let mut after_transfer = session.dispatch(&ctx, 10);
    assert_eq!(after_transfer.len(), 5, "the rest of the variant");
    assert!(queue_seg_indices(&v).is_empty());

    let anchor = kithara_stream::ByteMap::anchor_at_time(&session, Duration::from_secs(12))
        .expect("profiled seek")
        .expect("seek anchor");
    assert_eq!(anchor.segment_index, Some(6));
    assert_eq!(session.position(), anchor.byte_offset);
    assert!(commands.iter().chain(&after_transfer).all(|command| {
        !command
            .cancel()
            .expect("profiled fetch cancellation")
            .is_cancelled()
    }));
    let command = commands
        .iter_mut()
        .chain(&mut after_transfer)
        .find(|command| command.url() == v.segments()[6].url())
        .expect("the original target fetch");
    let mut writer = command.take_writer().expect("original body writer");
    writer(&[9; 100]).expect("post-seek body delivery");
    command.take_on_complete().expect("original completion")(100, None, None);
    assert!(v.segments()[6].state().is_loaded());
    let mut bytes = [0; 8];
    assert!(matches!(
        v.read_at(anchor.byte_offset, &mut bytes)
            .expect("cached target"),
        ReadOutcome::Bytes(_)
    ));
    assert_eq!(bytes, [9; 8]);
}

/// Init-only construction waits for its header; media read-ahead remains part
/// of the fetch plan and is consumed after the reader is transferred.
#[kithara::test(tokio)]
async fn incoming_session_is_ready_once_its_construction_fetches_land() {
    let ctx = test_ctx(10);
    let v = VariantParts {
        init: make_init(48, &ctx.scope),
        segments: (0..10)
            .map(|idx| make_seg(idx, 64 * 1_024, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Flac),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(1, &ctx, PlaylistTail::Complete);
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    abr.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
    let claim = abr
        .claim_pending_decision(VariantIndex::new(0))
        .expect("incoming transition claim");
    let transition = VariantTransition::new(
        VariantTransitionId::new(claim.ticket()),
        VariantIndex::new(0),
        VariantIndex::new(1),
    );
    let profile = ReaderProfile::new(
        ReaderInput::InitOnly,
        ReaderWarmup::None,
        NonZeroU64::new(32 * 1_024).expect("non-zero read ahead"),
    );
    let session = HlsSession::incoming(
        CancelToken::never(),
        profile,
        ctx.signal.clone(),
        transition,
        Arc::clone(&v),
        Duration::from_secs(8),
    )
    .expect("incoming session");

    assert!(
        !session.is_ready().expect("readiness before any bytes"),
        "a cold session cannot be readable"
    );

    let mut commands = session.dispatch_constructing(&ctx, 10);
    assert_eq!(commands.len(), 3, "init, landing backoff, and landing");
    assert_eq!(queue_seg_indices(&v), vec![5, 6, 7, 8, 9]);
    assert_eq!(v.prefetch_anchor(), 48 + 4 * 64 * 1_024);
    assert!(
        !session
            .is_ready()
            .expect("readiness while header is missing")
    );

    let init = commands
        .iter_mut()
        .find(|command| command.url() == v.init().expect("declared init").url())
        .expect("construction init fetch");
    init.take_writer().expect("init writer")(&[7; 48]).expect("init bytes");
    init.take_on_complete().expect("init completion")(48, None, None);
    assert!(v.init().expect("declared init").state().is_loaded());
    assert!(
        v.segments()
            .iter()
            .all(|segment| !segment.state().is_loaded())
    );
    assert!(!v.segment_contains(4, 0..32 * 1_024));

    assert!(
        session.is_ready().expect("readiness after init bytes"),
        "InitOnly construction must not wait for its planned media read-ahead"
    );
}

#[kithara::test(tokio)]
async fn dispatch_emits_init_first_then_segments_under_budget() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400, 400, 400], &ctx);
    let init_url = v.init().expect("init is present").url().clone();
    let seg0_url = v.segments()[0].url().clone();
    let seg1_url = v.segments()[1].url().clone();
    let seg2_url = v.segments()[2].url().clone();
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 4);
    assert_eq!(cmds[0].url().clone(), init_url, "init dispatched first");
    assert_eq!(cmds[1].url().clone(), seg0_url);
    assert_eq!(cmds[2].url().clone(), seg1_url);
    assert_eq!(cmds[3].url().clone(), seg2_url);
    for cmd in &cmds {
        assert!(cmd.cancel().is_some(), "every cmd carries a cancel token");
    }
}

#[kithara::test(tokio)]
async fn dispatch_respects_budget() {
    let ctx = test_ctx(5);
    let v = make_var(0, 0, &[100; 10], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 3);
    assert_eq!(cmds.len(), 3);
    assert_eq!(queue_seg_indices(&v), vec![3, 4, 5, 6, 7, 8, 9]);
}

#[kithara::test(tokio)]
async fn dispatch_respects_segment_lookahead_cap() {
    let mut ctx = test_ctx(10);
    ctx.look_ahead_segments = Some(2);
    let v = make_var(0, 0, &[100; 6], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);

    let cmds = session.dispatch(&ctx, 10);

    assert_eq!(cmds.len(), 2);
    assert_eq!(queue_seg_indices(&v), vec![2, 3, 4, 5]);
}

#[kithara::test(tokio)]
async fn dispatch_skips_non_missing_segments() {
    let ctx = test_ctx(5);
    let v = make_var(0, 0, &[100, 100, 100], &ctx);
    v.segments()[1].state().mark_loaded();
    v.flow.queue.lock().clear();
    for seg in 0..3_u32 {
        push_planned(&v, seg);
    }
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 2);
    assert!(v.segments()[1].state().is_loaded());
}

#[kithara::test(tokio)]
async fn dispatch_requeues_orphaned_downloading_segment() {
    // Root C seek-rebuild race: a seek re-queues the target segment while an
    // old (now-orphaned) prefetch still holds it `Downloading`. `dispatch`
    // pops the segment then fails `try_claim` (slot is Downloading) — it must
    // NOT silently drop the popped-but-unclaimed segment. Once the orphaned
    // fetch settles back to `Missing`, a later dispatch must re-fetch it, else
    // the reader blocked on that segment hangs forever (`recv_outcome_blocking`
    // 5s watchdog). Pinned by `player_worker_hls_then_unavailable_mp3_then_mp3_recovery`.
    let ctx = test_ctx(5);
    let v = make_var(0, 0, &[100, 100, 100], &ctx);

    // seg 1 is mid-flight under an orphaned claim (Missing -> Downloading).
    let orphan = v.segments()[1]
        .state()
        .try_claim(
            PlannedFetch::Segment(1),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("seg 1 must be claimable");

    v.flow.queue.lock().clear();
    for seg in 0..3_u32 {
        push_planned(&v, seg);
    }
    let session = active_session(&v, &ctx, 0);

    // First dispatch: seg 0 + seg 2 emit; seg 1 is Downloading -> claim fails.
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(
        cmds.len(),
        2,
        "seg 0 and seg 2 dispatch; seg 1 is in-flight"
    );

    // The orphaned fetch settles back to Missing (cancel before commit) — the
    // unsettled `DownloadClaim` Drop reverts the slot to Missing.
    drop(orphan);
    assert!(
        !v.segments()[1].state().is_loaded(),
        "orphaned claim drop reverts seg 1 to Missing"
    );

    // A later dispatch (reader re-aim / next poll) MUST re-fetch seg 1. Before
    // the fix the segment was popped+dropped from the queue and lost, so this
    // returned 0 and the reader hung.
    let cmds2 = session.dispatch(&ctx, 10);
    assert_eq!(
        cmds2.len(),
        1,
        "seg 1 (orphaned -> Missing) must be re-dispatched, not lost from the queue"
    );
}

#[kithara::test(tokio)]
async fn a_dropped_claim_returns_its_fetch_to_the_plan() {
    // The Drop safety net reverts the slot to Missing, but dispatch popped
    // the plan entry when it sent the fetch: without a requeue the segment
    // is never asked for again and the reader hangs on a gap nobody owns.
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let claim = v.segments()[0]
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("segment claim");
    assert!(!v.flow.queue.planned(PlannedFetch::Segment(0)));

    drop(claim);

    assert!(v.flow.queue.planned(PlannedFetch::Segment(0)));
}

#[kithara::test(tokio)]
async fn a_seek_supersedes_claims_from_the_previous_plan() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..5).map(|idx| make_seg(idx, 100, &ctx.scope)).collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let claim = v.segments()[0]
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("prefix segment claim");
    for segment in &v.segments()[1..] {
        segment.state().mark_loaded();
    }

    let target = v
        .prepare_seek_time_anchor(Duration::from_secs(4))
        .expect("target anchor")
        .expect("target segment")
        .segment_index
        .expect("target segment index");
    v.rebuild(&ctx, v.seek_readahead_start_segment(target));
    drop(claim);

    assert_eq!(target, 2);
    assert!(
        queue_seg_indices(&v).is_empty(),
        "a fully cached seek must neither rebuild the plan nor resurrect its old prefix"
    );
}

#[kithara::test(tokio)]
async fn a_noop_rebuild_disowns_a_cancelled_fetch() {
    // A rebuild that changes nothing (the queue already matches the plan)
    // still claims plan ownership: the fetch the triggering rearm cancelled
    // settles into a superseded plan and stays off it, instead of
    // re-entering as the new queue head.
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    v.segments()[1].state().mark_loaded();
    let claim = v.segments()[0]
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("segment claim");
    v.rebuild(&ctx, 1);

    drop(claim);

    assert!(!v.flow.queue.planned(PlannedFetch::Segment(0)));
}

#[kithara::test(tokio)]
async fn phase_at_reports_waiting_demand_for_claimed_segment() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let claim = v.segments()[0]
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(&v),
            ctx.signal.clone(),
        )
        .expect("segment claim");

    assert_eq!(v.phase_at(0..16), SourcePhase::WaitingDemand);

    claim.into_missing();
    assert_eq!(v.phase_at(0..16), SourcePhase::Waiting);
}

#[kithara::test(tokio)]
async fn phase_at_reports_waiting_demand_for_queued_segment() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);

    push_planned(&v, 0);

    assert_eq!(v.phase_at(0..16), SourcePhase::WaitingDemand);
}

fn claim_segment_zero(v: &Arc<HlsVariant>, ctx: &PlanCtx) -> FetchClaim<Downloading> {
    v.segments()[0]
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            v.flow.queue.revision(),
            Arc::downgrade(v),
            ctx.signal.clone(),
        )
        .expect("segment claim")
}

#[kithara::test(tokio)]
async fn a_parked_wait_files_demand_on_the_claimed_segment() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let _claim = claim_segment_zero(&v, &ctx);
    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "an in-flight fetch nobody waits on must not be escalated"
    );

    assert!(v.wait_range(0..16, None).is_err(), "the range is not ready");

    assert!(
        v.segments()[0].state().is_reader_demanded(),
        "the wait parking on the claimed segment must escalate its fetch"
    );
}

#[kithara::test(tokio)]
async fn a_phase_query_leaves_demand_unfiled() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let _claim = claim_segment_zero(&v, &ctx);

    assert_eq!(v.phase_at(0..16), SourcePhase::WaitingDemand);

    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "a phase query observes the slot; only a parked wait escalates it"
    );
}

#[kithara::test(tokio)]
async fn a_settled_slot_answers_no_demand() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let claim = claim_segment_zero(&v, &ctx);
    assert!(v.wait_range(0..16, None).is_err(), "the range is not ready");

    claim.into_missing();

    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "a settled slot has no in-flight fetch left to escalate"
    );

    let _claim = claim_segment_zero(&v, &ctx);

    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "the settle must clear the filing: a fresh claim starts unescalated"
    );
}

#[kithara::test(tokio)]
async fn a_readiness_poll_leaves_demand_unfiled() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[64 * 1_024, 64 * 1_024], &ctx);
    let profile = ReaderProfile::new(
        ReaderInput::Incremental,
        ReaderWarmup::None,
        NonZeroU64::new(32 * 1_024).expect("non-zero read ahead"),
    );
    let preparation = v
        .prepare_reader(profile, Duration::ZERO)
        .expect("reader preparation");
    let claim = claim_segment_zero(&v, &ctx);

    assert!(
        v.reader_is_ready(&preparation).expect("readiness poll"),
        "Incremental construction must not wait for any input bytes"
    );

    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "a readiness poll is not a read; only a parked wait escalates the fetch"
    );

    let mut bytes = [0xa5; 16];
    assert!(matches!(
        v.read_at(0, &mut bytes).expect("deferred media read"),
        ReadOutcome::Pending(_)
    ));
    assert_eq!(bytes, [0xa5; 16]);
    assert!(matches!(
        v.wait_range(0..16, Some(Duration::ZERO)),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    assert!(v.segments()[0].state().is_reader_demanded());

    write_seg_bytes(&v, &ctx, 0, 64 * 1_024);
    claim.into_loaded(64 * 1_024);
    assert!(matches!(
        v.wait_range(0..16, Some(Duration::ZERO)),
        Ok(WaitOutcome::Ready)
    ));
    assert!(matches!(
        v.read_at(0, &mut bytes).expect("landed media read"),
        ReadOutcome::Bytes(count) if count.get() == bytes.len()
    ));
    assert_eq!(
        bytes,
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    );
}

#[kithara::test(tokio)]
async fn a_planned_segment_is_owed_not_escalated() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    push_planned(&v, 0);
    assert!(v.wait_range(0..16, None).is_err(), "the range is not ready");

    let _claim = claim_segment_zero(&v, &ctx);

    assert!(
        !v.segments()[0].state().is_reader_demanded(),
        "a wait parked before the claim must not carry into the fresh fetch: the owed dispatch stamps it High at emit"
    );
}

/// Register an exact-seek demand on `EXACT_SEEK_LANDING`, then report the URL
/// of every fetch one plan emits. The fetch queue is left empty on purpose:
/// with no body planned, the only thing a dispatch can emit is a size probe,
/// so the returned list *is* the probe list. `sizes_known` seeds the segments
/// exact, standing for a variant whose lengths the machine already learned.
fn exact_seek_probe_urls(
    codec: Option<AudioCodec>,
    container: Option<ContainerFormat>,
    sizes_known: bool,
) -> Vec<Url> {
    /// Segments in the fixture an exact-seek dispatch is measured on. The
    /// landing sits short of the last one so "the prefix through the landing"
    /// and "every segment" are different answers.
    const EXACT_SEEK_SEGMENTS: u32 = 5;

    const EXACT_SEEK_SEGMENT_BYTES: u64 = 256;
    const EXACT_SEEK_INIT_BYTES: u64 = 64;

    let ctx = test_ctx(10);
    let segments: Vec<Segment> = (0..EXACT_SEEK_SEGMENTS)
        .map(|idx| {
            if sizes_known {
                make_seg(idx, EXACT_SEEK_SEGMENT_BYTES, &ctx.scope)
            } else {
                make_placeholder_seg(idx, EXACT_SEEK_SEGMENT_BYTES, &ctx.scope)
            }
        })
        .collect();
    let init = if sizes_known {
        make_init(EXACT_SEEK_INIT_BYTES, &ctx.scope)
    } else {
        Some(make_placeholder_init(EXACT_SEEK_INIT_BYTES, &ctx.scope))
    };
    let v = VariantParts {
        codec,
        container,
        init,
        segments,
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = EXACT_SEEK_SEGMENT_BYTES * u64::from(consts::EXACT_SEEK_LANDING);
    v.set_prefetch_anchor(anchor);
    v.layout.with_metadata_update(|| {
        v.set_exact_seek_demand_locked(anchor, consts::EXACT_SEEK_LANDING);
    });
    v.complete_exact_seek_if_ready();
    let session = active_session(&v, &ctx, anchor);

    session
        .dispatch(&ctx, 10)
        .iter()
        .map(|cmd| cmd.url().clone())
        .collect()
}

fn segment_url(idx: u32) -> Url {
    format!("https://example.com/seg{idx}.m4s")
        .parse()
        .expect("valid url")
}

fn init_url() -> Url {
    "https://example.com/init.mp4".parse().expect("valid url")
}

/// A file-like container reaches a seek target by adding byte lengths up, so
/// it must learn the ones it does not know — the init and the segments before
/// the landing, and none past it.
#[kithara::test(tokio)]
async fn an_exact_seek_probes_the_unknown_prefix_and_nothing_else() {
    let probed = exact_seek_probe_urls(Some(AudioCodec::Pcm), Some(ContainerFormat::Wav), false);

    assert_eq!(
        probed,
        vec![
            init_url(),
            segment_url(0),
            segment_url(1),
            segment_url(consts::EXACT_SEEK_LANDING),
        ]
    );
}

/// A length already known is not worth a request. This is the run the stress
/// lane keeps hitting: a warm-up that committed every body leaves the seek
/// nothing to ask, and that silence is the contract, not a lost race.
#[kithara::test(tokio)]
async fn an_exact_seek_over_known_sizes_probes_nothing() {
    let probed = exact_seek_probe_urls(Some(AudioCodec::Pcm), Some(ContainerFormat::Wav), true);

    assert!(probed.is_empty(), "nothing left to learn: {probed:?}");
}

/// A container whose ranges are addressed by segment index never needs a byte
/// length, so the same seek raises no demand at all.
#[kithara::test(tokio)]
async fn an_exact_seek_on_a_segment_addressed_container_probes_nothing() {
    let probed = exact_seek_probe_urls(Some(AudioCodec::Flac), Some(ContainerFormat::Fmp4), false);

    assert!(probed.is_empty(), "fMP4 resolves by index: {probed:?}");
}

#[kithara::test(tokio)]
#[case::known_init(true)]
#[case::unknown_init(false)]
async fn exact_byte_seek_inside_init_does_not_wait_for_media_sizes(#[case] init_known: bool) {
    let ctx = test_ctx(10);
    let variant = VariantParts {
        init: if init_known {
            make_init(44, &ctx.scope)
        } else {
            Some(make_placeholder_init(64, &ctx.scope))
        },
        segments: (0..3)
            .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    variant.register_session_seek(0, true);
    assert_eq!(
        variant.exact_byte_metadata_phase(),
        if init_known {
            None
        } else {
            Some(SourcePhase::WaitingDemand)
        }
    );
    let session = active_session(&variant, &ctx, 0);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(probed, if init_known { vec![] } else { vec![init_url()] });
    variant.apply_resolved_size(SizeDemand::Init, 44);
    assert_eq!(variant.exact_byte_metadata_phase(), None);
    assert!(
        variant
            .segments()
            .iter()
            .all(|segment| !segment.size().is_exact())
    );
}

fn wav_placeholder_variant(ctx: &PlanCtx) -> Arc<HlsVariant> {
    VariantParts {
        init: None,
        segments: (0..3)
            .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, ctx, PlaylistTail::Complete)
}

#[kithara::test(tokio)]
async fn exact_byte_seek_to_first_segment_start_without_init_probes_nothing() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);

    variant.register_session_seek(0, true);

    assert_eq!(variant.exact_byte_metadata_phase(), None);
    let session = active_session(&variant, &ctx, 0);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert!(
        probed.is_empty(),
        "segment 0 start needs no size probe: {probed:?}"
    );
    assert!(
        variant
            .segments()
            .iter()
            .all(|segment| !segment.size().is_exact())
    );
}

#[kithara::test(tokio)]
async fn exact_byte_seek_mid_segment_probes_containing_segment() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);

    variant.register_session_seek(100, true);

    assert_eq!(
        variant.exact_byte_metadata_phase(),
        Some(SourcePhase::WaitingDemand)
    );
    let session = active_session(&variant, &ctx, 100);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(probed, vec![segment_url(0)]);

    variant.apply_resolved_size(SizeDemand::Segment(0), 200);
    assert_eq!(variant.exact_byte_metadata_phase(), None);
}

#[kithara::test(tokio)]
async fn exact_byte_seek_to_segment_start_after_exact_prefix_probes_nothing() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);
    variant.apply_resolved_size(SizeDemand::Segment(0), 200);

    variant.register_session_seek(200, true);

    assert_eq!(variant.exact_byte_metadata_phase(), None);
    let session = active_session(&variant, &ctx, 200);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert!(
        probed.is_empty(),
        "segment 1 start needs no size probe: {probed:?}"
    );
    assert!(
        variant
            .segments()
            .segment(1)
            .is_some_and(|segment| !segment.size().is_exact())
    );
}

#[kithara::test(tokio)]
async fn exact_byte_seek_to_segment_start_with_unknown_prefix_probes_only_preceding_segments() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);

    variant.register_session_seek(256, true);

    assert_eq!(
        variant.exact_byte_metadata_phase(),
        Some(SourcePhase::WaitingDemand)
    );
    let session = active_session(&variant, &ctx, 256);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(probed, vec![segment_url(0)]);

    variant.apply_resolved_size(SizeDemand::Segment(0), 256);
    assert_eq!(variant.exact_byte_metadata_phase(), None);
    assert!(
        variant
            .segments()
            .segment(1)
            .is_some_and(|segment| !segment.size().is_exact())
    );
}

#[kithara::test(tokio)]
async fn exact_byte_seek_to_segment_start_during_layout_publication_probes_nothing() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);

    let stored = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let publisher = publish_exact_size_while_paused(
        Arc::clone(&variant),
        SizeDemand::Segment(0),
        Arc::clone(&stored),
        Arc::clone(&resume),
    );
    stored.wait();

    variant.register_session_seek(0, true);
    let phase_during_publication = variant.exact_byte_metadata_phase();

    resume.wait();
    assert!(publisher.join().expect("size publisher"));

    assert_eq!(phase_during_publication, Some(SourcePhase::WaitingDemand));
    assert_eq!(variant.exact_byte_metadata_phase(), None);

    let session = active_session(&variant, &ctx, 0);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert!(
        probed.is_empty(),
        "segment 0 start during publication must probe nothing: {probed:?}"
    );
}

#[kithara::test(tokio)]
async fn exact_byte_seek_mid_segment_during_layout_publication_probes_only_target_prefix_after_publish()
 {
    let ctx = test_ctx(10);
    let variant = VariantParts {
        init: None,
        segments: (0..4)
            .map(|index| make_placeholder_seg(index, 256, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);

    let stored = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let publisher = publish_exact_size_while_paused(
        Arc::clone(&variant),
        SizeDemand::Segment(0),
        Arc::clone(&stored),
        Arc::clone(&resume),
    );
    stored.wait();

    variant.register_session_seek(150, true);

    resume.wait();
    assert!(publisher.join().expect("size publisher"));

    let session = active_session(&variant, &ctx, 150);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(probed, vec![segment_url(1)]);
}

#[kithara::test(tokio)]
async fn exact_byte_seek_into_present_plain_prefix_probes_nothing() {
    let ctx = test_ctx(10);
    let variant = wav_placeholder_variant(&ctx);

    let AcquisitionResult::Pending(writer) = variant
        .segments()
        .segment(0)
        .expect("segment 0")
        .resource(&ctx.scope)
        .acquire(&SegmentContent::Plain)
        .expect("acquire segment 0")
    else {
        panic!("fresh segment must acquire as Pending");
    };
    writer
        .write_at(0, &[0u8; 64])
        .expect("write streaming prefix");

    variant.register_session_seek(36, true);
    assert_eq!(variant.exact_byte_metadata_phase(), None);

    let session = active_session(&variant, &ctx, 36);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert!(
        probed.is_empty(),
        "present plain prefix needs no size probe: {probed:?}"
    );

    variant.register_session_seek(100, true);
    assert_eq!(
        variant.exact_byte_metadata_phase(),
        Some(SourcePhase::WaitingDemand)
    );
    let session = active_session(&variant, &ctx, 100);
    let probed: Vec<Url> = session
        .dispatch(&ctx, 10)
        .iter()
        .map(|command| command.url().clone())
        .collect();
    assert_eq!(probed, vec![segment_url(0)]);

    writer.abandon();
}

fn exact_seek_session() -> (Arc<HlsVariant>, HlsSession, u64) {
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..3)
        .map(|idx| make_placeholder_seg(idx, 256, &ctx.scope))
        .collect();
    let v = VariantParts {
        segments,
        init: None,
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let stale_anchor = 512;
    v.set_prefetch_anchor(stale_anchor);
    v.set_seek_alias(stale_anchor, 2);
    v.rebuild(&ctx, 2);
    v.layout
        .with_metadata_update(|| v.set_exact_seek_demand_locked(stale_anchor, 2));
    v.complete_exact_seek_if_ready();
    let session = HlsSession::active(
        CancelToken::never(),
        ctx.signal,
        0,
        Arc::clone(&v),
        stale_anchor,
    );
    (v, session, stale_anchor)
}

fn publish_exact_size_while_paused(
    variant: Arc<HlsVariant>,
    demand: SizeDemand,
    stored: Arc<Barrier>,
    resume: Arc<Barrier>,
) -> thread::JoinHandle<bool> {
    thread::spawn(move || {
        variant.apply_resolved_size_before_layout_publication(demand, 100, || {
            stored.wait();
            resume.wait();
        })
    })
}

#[kithara::test(tokio)]
async fn exact_seek_completion_corrects_the_session_cursor_before_first_read() {
    let (v, session, _stale_anchor) = exact_seek_session();

    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.apply_resolved_size(SizeDemand::Segment(1), 100);
    v.apply_resolved_size(SizeDemand::Segment(2), 100);

    assert_eq!(session.position(), 200);
}

#[kithara::test(tokio)]
async fn exact_seek_completion_invalidates_a_stale_session_read_snapshot() {
    let (v, session, stale_anchor) = exact_seek_session();
    let observed = session.position();
    assert_eq!(observed, stale_anchor);

    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.apply_resolved_size(SizeDemand::Segment(1), 100);
    v.apply_resolved_size(SizeDemand::Segment(2), 100);

    let wait = v.wait_range(observed..observed + 1, Some(Duration::ZERO));
    assert!(!matches!(wait, Ok(WaitOutcome::Eof)));

    let mut sample = [0_u8; 1];
    let outcome = v.read_at(observed, &mut sample).expect("stale alias read");
    assert!(!matches!(outcome, ReadOutcome::Eof));

    session.advance(1);
    assert_eq!(session.position(), 201);
}

#[kithara::test(tokio)]
async fn exact_seek_metadata_gate_publishes_the_resolved_alias_before_opening() {
    let (v, session, stale_anchor) = exact_seek_session();

    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.apply_resolved_size(SizeDemand::Segment(1), 100);
    assert!(v.apply_resolved_size_without_seek_completion(SizeDemand::Segment(2), 100));
    assert_eq!(session.position(), stale_anchor);

    assert_eq!(v.exact_seek_metadata_phase(), None);

    assert_eq!(session.position(), 200);
}

#[kithara::test(tokio)]
async fn exact_seek_projection_tracks_size_revisions_until_reader_moves() {
    let (v, session, _stale_anchor) = exact_seek_session();
    v.apply_resolved_size(SizeDemand::Segment(2), 100);
    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.apply_resolved_size(SizeDemand::Segment(1), 100);
    assert_eq!(session.position(), 200);

    v.layout.apply_commit(|| {
        v.apply_loaded_size(PlannedFetch::Segment(0), 150);
        v.init_route_size()
    });
    v.complete_exact_seek_if_ready();

    assert_eq!(v.exact_seek_metadata_phase(), None);
    assert_eq!(session.position(), 250);
}

#[kithara::test(tokio)]
async fn exact_seek_projection_retires_after_the_first_consumed_byte() {
    let (v, session, _stale_anchor) = exact_seek_session();
    v.apply_resolved_size(SizeDemand::Segment(2), 100);
    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.apply_resolved_size(SizeDemand::Segment(1), 100);
    assert_eq!(session.position(), 200);

    v.layout.apply_commit(|| {
        v.apply_loaded_size(PlannedFetch::Segment(0), 101);
        v.init_route_size()
    });
    v.complete_exact_seek_if_ready();
    assert_eq!(session.position(), 201);

    session.advance(1);

    assert_eq!(session.position(), 202);
    assert!(!seek_projection_is_live(&v));
}

#[kithara::test(tokio)]
async fn late_rebuild_at_time_does_not_reopen_consumed_exact_seek_projection() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        segments: (0..4)
            .map(|idx| make_placeholder_seg(idx, 256, &ctx.scope))
            .collect(),
        init: None,
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let stale_anchor = 512;
    v.set_prefetch_anchor(stale_anchor);
    v.set_seek_alias(stale_anchor, 2);
    v.layout
        .with_metadata_update(|| v.set_exact_seek_demand_locked(stale_anchor, 2));
    v.complete_exact_seek_if_ready();
    let session = HlsSession::active(
        CancelToken::never(),
        ctx.signal.clone(),
        0,
        Arc::clone(&v),
        stale_anchor,
    );
    for segment in 0..=2 {
        v.apply_resolved_size(SizeDemand::Segment(segment), 100);
    }
    assert_eq!(session.position(), 200);

    session.advance(1);
    assert_eq!(session.position(), 201);
    assert!(!seek_projection_is_live(&v));

    let target = v
        .seek_point_at_time(Duration::from_secs(4))
        .map(|(segment, _, _)| segment);
    assert_eq!(target, Some(2));
    v.rebuild(&ctx, target.expect("target segment"));
    assert_eq!(session.position(), 201);
    assert_eq!(v.exact_seek_metadata_phase(), None);
    assert!(!seek_projection_is_live(&v));
}

#[kithara::test(tokio)]
async fn exact_seek_gate_stays_closed_until_exact_layout_is_published() {
    let (v, session, stale_anchor) = exact_seek_session();
    v.apply_resolved_size(SizeDemand::Segment(2), 100);
    v.apply_resolved_size(SizeDemand::Segment(0), 100);

    let stored = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let publisher = publish_exact_size_while_paused(
        Arc::clone(&v),
        SizeDemand::Segment(1),
        Arc::clone(&stored),
        Arc::clone(&resume),
    );
    stored.wait();

    let phase_during_publication = v.exact_seek_metadata_phase();
    let position_during_publication = session.position();

    resume.wait();
    assert!(publisher.join().expect("size publisher"));

    assert_eq!(phase_during_publication, Some(SourcePhase::WaitingDemand));
    assert_eq!(position_during_publication, stale_anchor);
    assert_eq!(v.exact_seek_metadata_phase(), None);
    assert_eq!(session.position(), 200);
}

#[kithara::test(tokio)]
async fn exact_byte_gate_stays_closed_until_exact_layout_is_published() {
    let (v, _session, _stale_anchor) = exact_seek_session();
    let observed_byte = 400;
    v.clear_exact_seek();
    v.set_exact_byte_seek_demand(observed_byte);
    v.apply_resolved_size(SizeDemand::Segment(2), 100);
    v.apply_resolved_size(SizeDemand::Segment(0), 100);

    let stored = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let publisher = publish_exact_size_while_paused(
        Arc::clone(&v),
        SizeDemand::Segment(1),
        Arc::clone(&stored),
        Arc::clone(&resume),
    );
    stored.wait();

    let phase_during_publication = v.exact_byte_metadata_phase();

    resume.wait();
    assert!(publisher.join().expect("size publisher"));

    assert_eq!(phase_during_publication, Some(SourcePhase::WaitingDemand));
    assert_eq!(v.exact_byte_metadata_phase(), None);
}

#[kithara::test(tokio)]
async fn exact_init_gate_stays_closed_until_layout_is_published() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: Some(make_placeholder_init(256, &ctx.scope)),
        segments: vec![make_seg(0, 100, &ctx.scope)],
        codec: None,
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    v.apply_resolved_size(SizeDemand::Segment(0), 100);
    v.set_exact_byte_seek_demand(300);
    assert_eq!(
        v.exact_byte_metadata_phase(),
        Some(SourcePhase::WaitingDemand),
        "a non-exact init keeps the exact-byte gate closed"
    );

    let stored = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let publisher = publish_exact_size_while_paused(
        Arc::clone(&v),
        SizeDemand::Init,
        Arc::clone(&stored),
        Arc::clone(&resume),
    );
    stored.wait();

    let phase_during_publication = v.exact_byte_metadata_phase();

    resume.wait();
    assert!(publisher.join().expect("init size publisher"));

    assert_eq!(phase_during_publication, Some(SourcePhase::WaitingDemand));
    assert_eq!(v.exact_byte_metadata_phase(), None);
}

#[kithara::test(tokio)]
async fn eof_gate_rejects_a_torn_layout_publication() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..2)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let writer_started = Arc::new(Barrier::new(2));
    let writer_finished = Arc::new(Barrier::new(2));
    let publisher = {
        let v = Arc::clone(&v);
        let writer_started = Arc::clone(&writer_started);
        let writer_finished = Arc::clone(&writer_finished);
        thread::spawn(move || {
            writer_started.wait();
            v.layout.apply_commit(|| {
                for segment in v.segments().iter() {
                    segment.set_loaded_size(256);
                }
                v.init_route_size()
            });
            writer_finished.wait();
        })
    };

    let torn_eof = v.eof_at_before_ready_check(250, || {
        writer_started.wait();
        writer_finished.wait();
    });
    publisher.join().expect("layout publisher");

    assert!(!torn_eof);
    assert_ne!(v.phase_at(250..251), SourcePhase::Eof);
}

#[kithara::test(tokio)]
async fn ready_gate_rejects_a_torn_layout_publication() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..2)
            .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let writer_started = Arc::new(Barrier::new(2));
    let writer_finished = Arc::new(Barrier::new(2));
    let publisher = {
        let v = Arc::clone(&v);
        let writer_started = Arc::clone(&writer_started);
        let writer_finished = Arc::clone(&writer_finished);
        thread::spawn(move || {
            writer_started.wait();
            v.layout.apply_commit(|| {
                for segment in v.segments().iter() {
                    segment.set_loaded_size(256);
                }
                v.init_route_size()
            });
            writer_finished.wait();
        })
    };
    let range = 250..251;

    let torn_ready = v.range_ready_after_total(&range, || {
        writer_started.wait();
        writer_finished.wait();
    });
    publisher.join().expect("layout publisher");

    assert!(!torn_ready);
    assert_ne!(v.phase_at(range), SourcePhase::Ready);
}

#[kithara::test(tokio)]
async fn range_gate_rejects_eof_ready_cross_publication() {
    let ctx = test_ctx(3);
    let v = VariantParts {
        init: None,
        segments: (0..2)
            .map(|idx| make_placeholder_seg(idx, 256, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let writer_started = Arc::new(Barrier::new(2));
    let writer_finished = Arc::new(Barrier::new(2));
    let publisher = {
        let v = Arc::clone(&v);
        let writer_started = Arc::clone(&writer_started);
        let writer_finished = Arc::clone(&writer_finished);
        thread::spawn(move || {
            writer_started.wait();
            v.layout.apply_commit(|| {
                for segment in v.segments().iter() {
                    segment.set_loaded_size(100);
                }
                v.init_route_size()
            });
            writer_finished.wait();
        })
    };

    let phase = v.phase_at_after_eof(250..251, || {
        writer_started.wait();
        writer_finished.wait();
    });
    publisher.join().expect("layout publisher");

    assert_eq!(phase, SourcePhase::WaitingDemand);
}

#[kithara::test(tokio)]
async fn exact_session_seek_uses_the_session_cursor_to_detect_movement() {
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..10)
        .map(|idx| make_placeholder_seg(idx, 64, &ctx.scope))
        .collect();
    let v = VariantParts {
        segments,
        init: None,
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let stale_projection = 512;
    v.clear_exact_byte_seek();
    let session = HlsSession::active(
        CancelToken::never(),
        ctx.signal,
        0,
        Arc::clone(&v),
        stale_projection,
    );
    session.advance(1);

    session.seek_to_byte(stale_projection);

    assert_eq!(session.position(), stale_projection);
    assert_eq!(
        v.phase_at(stale_projection..stale_projection + 1),
        SourcePhase::WaitingDemand
    );
}

#[kithara::test(tokio)]
async fn raw_byte_seek_registers_lazy_exact_demand_only_after_cursor_moves() {
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..10)
        .map(|idx| make_placeholder_seg(idx, 64, &ctx.scope))
        .collect();
    let v = VariantParts {
        segments,
        init: None,
        codec: Some(AudioCodec::Pcm),
        container: Some(ContainerFormat::Wav),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let session = active_session(&v, &ctx, 0);

    session.seek_to_byte(0);
    assert!(
        session.dispatch(&ctx, 3).is_empty(),
        "a no-op seek to the current cursor must not issue startup size probes"
    );

    session.seek_to_byte(512);
    assert_eq!(v.phase_at(512..513), SourcePhase::WaitingDemand);
    let cmds = session.dispatch(&ctx, 3);
    assert_eq!(
        cmds.len(),
        3,
        "raw byte seek size probes must respect the dispatch budget"
    );
    assert_eq!(cmds[0].url().clone(), v.segments()[0].url().clone());
    assert_eq!(cmds[1].url().clone(), v.segments()[1].url().clone());
    assert_eq!(cmds[2].url().clone(), v.segments()[2].url().clone());
    session.seek_to_byte(576);
    for command in &cmds {
        assert!(
            !command
                .cancel()
                .expect("size probe cancellation")
                .is_cancelled(),
            "a seek must preserve in-flight exact size discovery"
        );
    }
    let cmds = session.dispatch(&ctx, 3);
    assert_eq!(cmds.len(), 3);
    assert_eq!(cmds[0].url().clone(), v.segments()[3].url().clone());
    assert_eq!(cmds[1].url().clone(), v.segments()[4].url().clone());
    assert_eq!(cmds[2].url().clone(), v.segments()[5].url().clone());
    session.abort();
    for command in &cmds {
        assert!(
            command
                .cancel()
                .expect("size probe cancellation")
                .is_cancelled(),
            "size discovery must still stop with its owning session"
        );
    }
}

#[kithara::test(tokio)]
async fn on_evict_returns_minus_one_for_init() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[100, 100, 100], &ctx);
    let init = v.init().expect("init is present");
    init.state().mark_loaded();
    v.segments()[1].state().mark_loaded();
    let key = init.resource_id().clone();
    let res = v.on_evict(&key);
    assert_eq!(res, Some(-1));
    assert!(!v.init().expect("init is present").state().is_loaded());
    assert!(
        v.segments()[1].state().is_loaded(),
        "init eviction must not touch segment states"
    );
}

#[kithara::test(tokio)]
async fn reader_demand_replans_a_prefix_outside_the_forward_window() {
    let ctx = test_ctx(3);
    let variant = make_var(0, 0, &[100; 6], &ctx);
    variant.rebuild(&ctx, 3);
    let session = active_session(&variant, &ctx, 12);

    assert!(matches!(
        session.wait_range(12..22, Some(Duration::ZERO), None),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    let commands = session.dispatch(&ctx, 1);
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].url(), variant.segments()[0].url());
}

#[kithara::test(tokio)]
async fn on_evict_returns_seg_idx_for_segment() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100], &ctx);
    v.segments()[1].state().mark_loaded();
    let key = v.segments()[1].resource_id().clone();
    let res = v.on_evict(&key);
    assert_eq!(res, Some(1));
    assert!(!v.segments()[1].state().is_loaded());
}

#[kithara::test(tokio)]
async fn on_evict_returns_none_for_foreign_asset() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100], &ctx);
    let foreign: Url = "https://other.example.com/x.m4s".parse().expect("url");
    let foreign_key = ctx
        .scope
        .key(&AssetResource::Url(foreign))
        .expect("foreign key");
    let res = v.on_evict(&foreign_key);
    assert_eq!(res, None);
}

#[kithara::test(tokio)]
async fn rebuild_fills_forward_window_from_seg() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100; 10], &ctx);
    v.rebuild(&ctx, 2);
    assert_eq!(queue_seg_indices(&v), vec![2, 3, 4, 5, 6, 7, 8, 9]);
}

#[kithara::test(tokio)]
#[case::forward(None)]
#[case::decoder_probe(Some(0))]
async fn rebuilding_a_pending_tail_retires_its_loaded_prefix(#[case] probe: Option<u32>) {
    let ctx = test_ctx(3);
    let variant = make_var(0, 0, &[100; 4], &ctx);
    for segment in variant.segments().iter().take(3) {
        assert!(segment.state().mark_loaded());
    }
    for segment in 0..4 {
        push_planned(&variant, segment);
    }

    variant.rebuild_queue(2, probe);

    let expected = if probe.is_some() {
        vec![0, 2, 3]
    } else {
        vec![2, 3]
    };
    assert_eq!(queue_seg_indices(&variant), expected);
    assert_eq!(
        variant.on_evict(variant.segments()[1].resource_id()),
        Some(1)
    );
    assert!(
        !variant.flow.queue.planned(PlannedFetch::Segment(1)),
        "eviction must not resurrect a prefix outside the current plan"
    );
}

#[kithara::test(tokio)]
async fn rebuild_retires_a_loaded_prefix_before_eviction() {
    let ctx = test_ctx(3);
    let variant = make_var(0, 0, &[100; 10], &ctx);
    for segment in variant.segments().iter() {
        segment.state().mark_loaded();
    }
    push_planned(&variant, 2);
    push_planned(&variant, 3);

    assert!(
        !variant.queue_matches_plan(8),
        "a loaded prefix still lies outside the new plan"
    );
    variant.rebuild(&ctx, 8);
    assert_eq!(queue_seg_indices(&variant), vec![8, 9]);
    assert_eq!(
        variant.on_evict(variant.segments()[2].resource_id()),
        Some(2)
    );
    assert!(!variant.flow.queue.planned(PlannedFetch::Segment(2)));
    assert!(
        active_session(&variant, &ctx, 800)
            .dispatch(&ctx, 3)
            .is_empty()
    );
}

/// A rebuild whose forward window is already cached must still drop the
/// fetches a previous epoch left *behind* the new target.
///
/// The cheap early return reasons from `fetch_plan_satisfied`, which only
/// inspects `[from_seg, num_segments)` — it never sees the prefix entries and
/// its "dispatch skips them" argument does not cover them, because nothing
/// says a segment behind the target is loaded. Returning early there keeps
/// dispatching prefix fetches after a seek has moved past them.
#[kithara::test(tokio)]
async fn rebuild_drops_prefix_fetches_when_forward_window_is_cached() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100; 10], &ctx);
    for segment in v.segments().iter().skip(8) {
        segment.state().mark_loaded();
    }
    push_planned(&v, 2);
    push_planned(&v, 3);

    v.rebuild(&ctx, 8);

    assert_eq!(queue_seg_indices(&v), vec![8, 9]);
}

#[kithara::test(tokio)]
async fn skeleton_types_instantiate() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[], &ctx);
    assert_eq!(v.segment_end(), 0);
}

#[kithara::test(tokio)]
async fn dispatch_drm_segment_routes_through_with_ctx() {
    let ctx = test_ctx(3);
    let init = make_init(0, &ctx.scope);
    let url: Url = "https://example.com/seg0.m4s".parse().expect("valid url");
    let resource_id = ctx
        .scope
        .key(&AssetResource::Url(url.clone()))
        .expect("segment key");
    let key = *b"0123456789abcdef";
    let seg = Segment::Media(MediaSegment {
        url,
        resource_id,
        state: SegmentSlotState::missing(),
        size: SegmentSize::seed(100),
        content: SegmentContent::Encrypted(DecryptContext::new(key, [0u8; 16])),
        decode_time: Duration::ZERO,
        duration: Duration::from_secs(2),
    });
    let v = VariantParts {
        init,
        codec: None,
        container: None,
        segments: vec![seg],
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    push_planned(&v, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 1);
    assert!(cmds[0].cancel().is_some());
    push_planned(&v, 0);
    assert!(
        session.dispatch(&ctx, 10).is_empty(),
        "claimed (in-flight) segment must not be re-dispatched"
    );
}

#[kithara::test(tokio)]
async fn dropped_fetch_cmd_reverts_segment_to_missing() {
    let ctx = test_ctx(5);
    let v = make_var(0, 0, &[100, 100], &ctx);
    push_planned(&v, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 1, "first dispatch claims and emits seg 0");
    // Drop the command without running its `on_complete`: the owned
    // download handle is dropped without a settle, so the Drop safety
    // net must revert the slot to Missing rather than strand it.
    drop(cmds);
    push_planned(&v, 0);
    assert_eq!(
        session.dispatch(&ctx, 10).len(),
        1,
        "dropped claim must revert the slot to Missing so it re-dispatches"
    );
}

#[kithara::test(tokio)]
async fn positions_of_two_sessions_are_independent_after_flip() {
    let ctx = test_ctx(3);
    let v_old = make_var(0, 0, &[400; 20], &ctx);
    let v_new = make_var(1, 0, &[800; 20], &ctx);
    let v_new_seg10_offset = v_new.segment_byte_offset(10).expect("seg 10");
    let old_session = active_session(&v_old, &ctx, 5000);
    let new_session = active_session(&v_new, &ctx, v_new_seg10_offset);
    assert_eq!(old_session.position(), 5000);
    assert_eq!(new_session.position(), v_new_seg10_offset);

    new_session.advance(123);
    assert_eq!(
        old_session.position(),
        5000,
        "advancing the new session must not touch the old session"
    );
    assert_eq!(new_session.position(), v_new_seg10_offset + 123);
}

#[kithara::test(tokio)]
async fn position_advances_are_strictly_monotonic() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100], &ctx);
    let session = active_session(&v, &ctx, 0);
    let mut expected = 0_u64;
    let mut observed = Vec::new();
    for n in [10_u64, 25, 7, 64, 1, 100] {
        session.advance(n);
        expected += n;
        observed.push(session.position());
        assert_eq!(session.position(), expected);
    }
    let mut sorted = observed.clone();
    sorted.sort_unstable();
    assert_eq!(observed, sorted);
}

#[kithara::test(tokio)]
async fn dispatch_cmd_cancel_shares_cancellation_with_session() {
    let ctx = test_ctx(5);
    let v = make_var(0, 0, &[100, 100], &ctx);
    let root = CancelToken::root();
    let session = HlsSession::active(root, ctx.signal.clone(), 0, Arc::clone(&v), 0);
    for seg in 0..2_u32 {
        push_planned(&v, seg);
    }
    let cmds = session.dispatch(&ctx, 10);
    for cmd in &cmds {
        let token = cmd.cancel().expect("cmd carries cancel");
        assert!(!token.is_cancelled());
    }
    session.abort();
    for cmd in &cmds {
        let token = cmd.cancel().expect("cmd carries cancel");
        assert!(
            token.is_cancelled(),
            "command cancellation must follow its reader session"
        );
    }
}

#[kithara::test(tokio)]
async fn session_flip_cancels_old_and_keeps_new_live() {
    let ctx = test_ctx(3);
    let v_old = make_var(0, 0, &[100; 20], &ctx);
    let v_new = make_var(1, 0, &[200; 20], &ctx);
    let old_token = CancelToken::root();
    let new_token = CancelToken::root();

    let from_seg = 7_u32;
    let v_new_seg7_offset = v_new.segment_byte_offset(from_seg).expect("seg 7");
    let old_session = HlsSession::active(old_token.clone(), ctx.signal.clone(), 0, v_old, 0);
    let new_session = HlsSession::active(
        new_token.clone(),
        ctx.signal.clone(),
        1,
        Arc::clone(&v_new),
        v_new_seg7_offset,
    );
    old_session.abort();
    v_new.rebuild(&ctx, from_seg);

    assert!(
        old_token.is_cancelled(),
        "aborting the old session cancels its token"
    );
    assert!(
        !new_token.is_cancelled(),
        "rebuilding the new variant must not touch its session token"
    );
    assert_eq!(new_session.position(), v_new_seg7_offset);
}

#[kithara::test(tokio)]
async fn dispatch_skips_loaded_segments_in_queue_without_burning_budget() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100; 20], &ctx);
    v.segments()[10].state().mark_loaded();

    v.rebuild(&ctx, 10);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 3);
    assert_eq!(cmds.len(), 3);
    let seg10_url = v.segments()[10].url().clone();
    assert!(
        cmds.iter().all(|c| c.url() != &seg10_url),
        "Loaded seg 10 must not be re-emitted"
    );
}

/// Non-blocking-pull contract: a not-ready range must make `wait_range`
/// return `WaitBudgetExceeded` *immediately* (no internal sleep). The backoff
/// between probes is the caller's responsibility (the worker scheduler park),
/// so the read path never blocks on a syscall. Waking the peer downloader is
/// the reader driver's job (`Stream::probe_read` / `read` / `prime_seek_range`,
/// per its on-core/off-core context), not this method's. The no-block watcher
/// rejects an actual sleep or park independently of scheduler preemption.
#[kithara::test(tokio)]
async fn wait_range_probes_without_sleeping() {
    let ctx = test_ctx(3);
    let v = make_var(0, 200, &[400], &ctx);

    let outcome = v.wait_range(0..1, Some(Duration::from_millis(10)));

    assert!(
        matches!(
            outcome,
            Err(StreamError::Source(SourceError::WaitBudgetExceeded))
        ),
        "not-ready range must signal WaitBudgetExceeded immediately, got {outcome:?}"
    );
}

/// The flush short-circuit remains reachable and immediate after the
/// non-blocking-pull conversion: a flushing seek state yields `Interrupted`
/// without spinning on the budget signal.
#[kithara::test(tokio)]
async fn wait_range_flush_short_circuits_without_sleeping() {
    let ctx = test_ctx(3);
    let variant = make_var(0, 200, &[400], &ctx);
    let session = active_session(&variant, &ctx, 0);
    session.abort();
    let started = Instant::now();
    let interrupted = session.wait_range(0..1, Some(Duration::from_millis(10)), None);
    let elapsed = Instant::now().saturating_duration_since(started);
    assert!(
        matches!(interrupted, Ok(WaitOutcome::Interrupted)),
        "retired source must interrupt the probe, got {interrupted:?}"
    );
    assert!(
        elapsed < Duration::from_millis(2),
        "retirement must not sleep; took {elapsed:?}"
    );
}

fn seg_idx_by_url(v: &HlsVariant, url: &Url) -> u32 {
    let idx = v
        .segments()
        .iter()
        .position(|seg| seg.url() == url)
        .expect("cmd url belongs to the variant");
    u32::try_from(idx).expect("segment index fits u32")
}

/// While a variant transition is building, the audible session may hold only
/// its owed window — the playing segment and the next. The look-ahead it
/// would otherwise queue is what starves the incoming construction. A latch
/// inside the playing segment adds nothing to that window.
#[kithara::test(tokio)]
async fn dispatch_owed_stops_after_the_next_segment() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);

    let cmds = session.dispatch_owed(&ctx, 10, Duration::ZERO);

    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![v.segments()[0].url().clone(), v.segments()[1].url().clone(),],
        "position 0 owes segment 0 and its successor, nothing further"
    );
}

/// The look-ahead caps are an option, the owed window is a debt: while a
/// transition builds, the outgoing must still fetch every segment up to the
/// latch even when the prefetch segment window is narrower — the splice
/// cannot land without those bytes.
#[kithara::test(tokio)]
async fn dispatch_owed_overrides_the_segment_lookahead_cap() {
    let mut ctx = test_ctx(10);
    ctx.look_ahead_segments = Some(2);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);

    let cmds = session.dispatch_owed(&ctx, 10, Duration::from_secs(5));

    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![
            v.segments()[0].url().clone(),
            v.segments()[1].url().clone(),
            v.segments()[2].url().clone(),
            v.segments()[3].url().clone(),
        ],
        "the owed debt runs to the latch through a narrower segment window"
    );
}

/// Same debt against the byte-sized prefetch window: bytes the splice still
/// needs dispatch even when they lie past `look_ahead_bytes`.
#[kithara::test(tokio)]
async fn dispatch_owed_overrides_the_byte_lookahead_cap() {
    let mut ctx = test_ctx(10);
    Arc::get_mut(&mut ctx.config)
        .expect("unshared test config")
        .look_ahead_bytes = Some(150);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);

    let cmds = session.dispatch_owed(&ctx, 10, Duration::from_secs(5));

    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![
            v.segments()[0].url().clone(),
            v.segments()[1].url().clone(),
            v.segments()[2].url().clone(),
            v.segments()[3].url().clone(),
        ],
        "the owed debt runs to the latch through a narrower byte window"
    );
}

/// The owed window follows the transition latch when the cut lies ahead of
/// the reader: the outgoing must decode every byte up to the cut, and a seek
/// can park its reads segments ahead of the byte cursor. Starving those
/// fetches parks the outgoing decoder forever, and the incoming prime waits
/// on its frontier just as long.
#[kithara::test(tokio)]
async fn dispatch_owed_reaches_the_transition_latch() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);

    // Reader at segment 0; the latch sits at 5s, inside segment 2.
    let cmds = session.dispatch_owed(&ctx, 10, Duration::from_secs(5));

    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![
            v.segments()[0].url().clone(),
            v.segments()[1].url().clone(),
            v.segments()[2].url().clone(),
            v.segments()[3].url().clone(),
        ],
        "the owed window runs through the latch segment and its successor"
    );
}

/// A parked read is owed no matter where the projection points: the outgoing
/// demuxer consumes past the projected byte cursor and waits on segments the
/// stale owed window refuses to dispatch, leaving the queue head one past the
/// cap forever (the `phase_continuity` livelock: `queue_head=27 cap=26`). The
/// range the reader waits on is what the splice still consumes, so the owed
/// window must run through it.
#[kithara::test(tokio)]
async fn dispatch_owed_covers_the_range_the_reader_waits_on() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    // The demuxer parked on bytes 300..500 (segments 3 and 4), past the owed
    // window of a reader projected at byte 0 with the latch inside segment 0.
    let parked = v.wait_range(300..500, Some(Duration::ZERO));
    assert!(
        matches!(
            parked,
            Err(StreamError::Source(SourceError::WaitBudgetExceeded))
        ),
        "the unloaded range must park the reader first: {parked:?}"
    );

    let cmds = session.dispatch_owed(&ctx, 10, Duration::ZERO);

    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![
            v.segments()[4].url().clone(),
            v.segments()[0].url().clone(),
            v.segments()[1].url().clone(),
            v.segments()[2].url().clone(),
            v.segments()[3].url().clone(),
        ],
        "the owed window runs through the segments the parked read waits on"
    );
}

#[kithara::test(tokio)]
async fn a_queued_reader_demand_uses_the_next_download_slot() {
    let ctx = test_ctx(1);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let revision = v.flow.queue.revision();
    let parked = v.wait_range(400..401, Some(Duration::ZERO));
    assert!(matches!(
        parked,
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));

    let commands = session.dispatch(&ctx, 1);

    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].url(), v.segments()[4].url());
    assert_eq!(v.flow.queue.revision(), revision);
    assert_eq!(
        v.flow.queue.lock().iter().copied().collect::<Vec<_>>(),
        vec![
            PlannedFetch::Segment(0),
            PlannedFetch::Segment(1),
            PlannedFetch::Segment(2),
            PlannedFetch::Segment(3),
            PlannedFetch::Segment(5),
        ],
        "reader demand moves ahead without duplicating it or discarding prefetch"
    );
}

#[kithara::test(tokio, native, hang_timeout_secs(1))]
#[case::init_start(0)]
#[case::init_tail(43)]
async fn an_init_prefix_reader_keeps_media_lookahead_cancellable(#[case] position: u64) {
    let ctx = test_ctx(4);
    let variant = make_var(0, 44, &[100; 3], &ctx);
    variant.rebuild(&ctx, 0);
    let session = active_session(&variant, &ctx, position);
    assert!(variant.init_descriptor_at(position).is_some());
    let mut commands = session.dispatch(&ctx, 4);
    assert_eq!(commands.len(), 4);
    let mut stale = commands.pop().expect("last media lookahead");
    assert_eq!(stale.url(), variant.segments()[2].url());
    for token in session.take_retired_lookahead(Duration::ZERO) {
        token.cancel();
    }
    assert!(
        stale.cancel().expect("lookahead token").is_cancelled(),
        "init bytes must not make later media fetches unretirable"
    );
    assert!(commands.iter().all(|command| {
        !command
            .cancel()
            .expect("init or owed media token")
            .is_cancelled()
    }));

    let waiting = session.wait_range(244..344, Some(Duration::ZERO), None);
    assert!(matches!(
        waiting,
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    stale
        .take_on_complete()
        .expect("cancelled fetch completion")(0, None, Some(&NetError::Cancelled));
    let mut next = session.dispatch_owed(&ctx, 4, Duration::ZERO);
    assert_eq!(next.len(), 1, "new reader debt survives stale completion");
    let command = next.first_mut().expect("owed successor");
    assert_eq!(command.url(), variant.segments()[2].url());
    assert!(!command.cancel().expect("successor token").is_cancelled());
    command.take_writer().expect("body writer")(&[9; 100]).expect("body delivery");
    command.take_on_complete().expect("fetch completion")(100, None, None);
    assert_eq!(
        session
            .wait_range(244..344, Some(Duration::ZERO), None)
            .expect("ready bytes"),
        WaitOutcome::Ready
    );
    let mut bytes = [0; 100];
    let read = variant.read_at(244, &mut bytes).expect("successor bytes");
    assert!(matches!(read, ReadOutcome::Bytes(length) if length.get() == 100));
    assert_eq!(bytes, [9; 100]);
    drop(stale);
}

/// A session seek retires the parked-read debt: the wait belonged to reads
/// the seek abandoned, and dragging it forward would hold look-ahead capacity
/// against the new position.
#[kithara::test(tokio)]
async fn a_session_seek_clears_the_parked_read_debt() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let _ = v.wait_range(300..500, Some(Duration::ZERO));

    session.seek_to_byte(100);
    let cmds = session.dispatch_owed(&ctx, 10, Duration::ZERO);

    // The plan itself is the peer rebuild's job; this session-level pass
    // still drains the queue from its head. The property is the cap: with
    // the wait retired it ends at the new position's owed window (segment 2),
    // not at the abandoned wait's segment 4.
    let got: Vec<Url> = cmds.iter().map(|cmd| cmd.url().clone()).collect();
    assert_eq!(
        got,
        vec![
            v.segments()[0].url().clone(),
            v.segments()[1].url().clone(),
            v.segments()[2].url().clone(),
        ],
        "a seek retires the old wait; the owed cap follows the new position"
    );
}

/// Retiring the look-ahead burns the tokens of fetches past the owed window,
/// so the downloader frees their slots instead of finishing bytes the latched
/// cut already declared dead.
#[kithara::test(tokio)]
async fn retire_lookahead_burns_fetches_beyond_the_owed_window() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 6, "precondition: every segment dispatches");

    for token in session.take_retired_lookahead(Duration::ZERO) {
        token.cancel();
    }

    for cmd in &cmds {
        let seg = seg_idx_by_url(&v, cmd.url());
        if seg <= 1 {
            continue;
        }
        assert!(
            cmd.cancel()
                .expect("segment cmd carries a cancel token")
                .is_cancelled(),
            "look-ahead fetch for segment {seg} must be retired"
        );
    }
}

/// The owed window survives a look-ahead retire: the reader is still
/// consuming those bytes and cancelling them would underrun the splice.
#[kithara::test(tokio)]
async fn retire_lookahead_spares_the_owed_window() {
    let ctx = test_ctx(8);
    let v = make_var(0, 0, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(cmds.len(), 6, "precondition: every segment dispatches");

    for token in session.take_retired_lookahead(Duration::ZERO) {
        token.cancel();
    }

    for cmd in &cmds {
        let seg = seg_idx_by_url(&v, cmd.url());
        if seg > 1 {
            continue;
        }
        assert!(
            !cmd.cancel()
                .expect("segment cmd carries a cancel token")
                .is_cancelled(),
            "owed fetch for segment {seg} must stay live"
        );
    }
}

/// A reader still inside the init prefix owes segment 0, so the prefetch
/// dispatched from there is look-ahead like any other: a transition retires it
/// instead of letting it hold downloader capacity the construction waits on.
#[kithara::test(tokio)]
async fn retire_lookahead_burns_prefetch_dispatched_from_the_init_prefix() {
    let ctx = test_ctx(8);
    let v = make_var(0, 48, &[100, 100, 100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let session = active_session(&v, &ctx, 0);
    let init_url = v.init().expect("declared init").url().clone();
    let cmds = session.dispatch(&ctx, 10);
    assert_eq!(
        cmds.len(),
        7,
        "precondition: the init and every segment dispatch"
    );

    for token in session.take_retired_lookahead(Duration::ZERO) {
        token.cancel();
    }

    for cmd in cmds.iter().filter(|cmd| *cmd.url() != init_url) {
        let seg = seg_idx_by_url(&v, cmd.url());
        let cancelled = cmd
            .cancel()
            .expect("segment cmd carries a cancel token")
            .is_cancelled();
        assert_eq!(
            cancelled,
            seg > 1,
            "segment {seg}: only fetches past segment 0 and its successor are retired"
        );
    }
}

#[kithara::test(tokio)]
async fn lookahead_registry_releases_completed_fetches_across_seeks() {
    let ctx = test_ctx(4);
    let variant = make_var(0, 0, &[100; 32], &ctx);
    let cancel = CancelToken::never();
    let lookahead = Mutex::default();
    let mut completed = 0;

    for segment in [0, 4, 8, 12, 16, 20, 24, 28, 0, 4] {
        variant.rebuild(&ctx, segment);
        let mut commands = variant.dispatch_from(
            &ctx,
            4,
            || u64::from(segment) * 100,
            None,
            true,
            DispatchTokens {
                metadata: cancel.clone(),
                fetch: cancel.clone(),
                lookahead: &lookahead,
            },
        );
        assert!(
            lookahead.lock().len() <= 2,
            "only the current batch's two lookahead fetches may remain registered"
        );
        for command in &mut commands {
            let mut writer = command.take_writer().expect("body writer");
            writer(&[9; 100]).expect("body delivery");
            command.take_on_complete().expect("fetch completion")(100, None, None);
            completed += 1;
        }
    }
    assert_eq!(
        completed, 32,
        "all segment bodies completed before seeking back"
    );
    assert!(lookahead.lock().is_empty());
}

#[kithara::test(tokio)]
async fn unchanged_pending_tail_is_not_rebuilt_across_cached_seeks() {
    let ctx = test_ctx(3);
    let variant = make_var(0, 0, &[100; 3], &ctx);
    variant.rebuild(&ctx, 0);
    let session = active_session(&variant, &ctx, 0);
    let mut commands = session.dispatch(&ctx, 3);
    assert_eq!(commands.len(), 3);
    for (index, command) in commands.iter_mut().enumerate() {
        command.take_writer().expect("body writer")(&[9; 100]).expect("body bytes");
        if index < 2 {
            command.take_on_complete().expect("completion")(100, None, None);
        }
    }
    assert!(!variant.segment_loaded(2));
    assert!(matches!(
        variant.wait_range(200..300, Some(Duration::ZERO)),
        Ok(WaitOutcome::Ready)
    ));
    let trace = usdt::scope();
    for from in [0, 1, 0, 1, 0] {
        let revision = variant.flow.queue.revision();
        variant.rebuild(&ctx, from);
        assert_ne!(variant.flow.queue.revision(), revision);
    }
    assert_eq!(
        trace.events_of("rebuild_queue").len(),
        2,
        "only the initial tail and one prefix retirement may materialize a plan"
    );
    let pending: Vec<_> = variant
        .flow
        .queue
        .lock()
        .iter()
        .copied()
        .filter(|planned| match *planned {
            PlannedFetch::Init => true,
            PlannedFetch::Segment(segment) => !variant.segment_loaded(segment),
        })
        .collect();
    assert_eq!(pending, [PlannedFetch::Segment(2)]);
    drop(commands);
    assert_eq!(
        session.dispatch(&ctx, 3).len(),
        1,
        "claim recovery remains planned"
    );
}

/// A recoverably failed fetch re-enters the plan in plan order, not at the
/// front: dispatch caps read the queue head, and a far look-ahead entry
/// parked there would wall off every nearer segment behind it.
#[kithara::test(tokio)]
async fn requeue_planned_reenters_in_plan_order() {
    let ctx = test_ctx(3);
    let v = make_var(0, 0, &[100, 100, 100, 100], &ctx);
    v.rebuild(&ctx, 0);
    let revision = {
        let mut queue = v.flow.queue.lock();
        let (_, revision) = queue.pop_front().expect("planned fetch");
        for _ in 0..2 {
            queue.pop_front();
        }
        revision
    };

    assert!(v.requeue_planned(PlannedFetch::Segment(0), revision));
    assert!(v.requeue_planned(PlannedFetch::Segment(2), revision));

    let queue: Vec<_> = v.flow.queue.lock().iter().copied().collect();
    assert_eq!(
        queue,
        vec![
            PlannedFetch::Segment(0),
            PlannedFetch::Segment(2),
            PlannedFetch::Segment(3),
        ],
        "requeued fetches must land between their plan-order neighbours"
    );
}

/// Near-end time seek on a segment-aware (fMP4) variant whose segments are
/// still placeholder-sized: the anchor byte is minted against the placeholder
/// frame, so a late prefix size commit would re-key every raw offset under it.
fn drifting_seek_session() -> (PlanCtx, Arc<HlsVariant>, HlsSession, u64) {
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..12)
        .map(|idx| make_placeholder_seg(idx, 100, &ctx.scope))
        .collect();
    let v = VariantParts {
        segments,
        init: None,
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    let anchor = v
        .prepare_seek_time_anchor(Duration::from_secs(21))
        .expect("seek point")
        .expect("anchor")
        .byte_offset;
    assert_eq!(anchor, 1000, "segment 10 anchor on the placeholder frame");
    let session = HlsSession::active(
        CancelToken::never(),
        ctx.signal.clone(),
        0,
        Arc::clone(&v),
        anchor,
    );
    (ctx, v, session, anchor)
}

/// Settle a segment through the production path (`into_loaded` →
/// `HlsVariant::apply_commit`), exactly like a fetch completing.
fn settle_seg(v: &Arc<HlsVariant>, ctx: &PlanCtx, idx: u32, len: u64) {
    let claim = v
        .segments()
        .segment(idx as usize)
        .expect("retained segment")
        .state()
        .try_claim(
            PlannedFetch::Segment(idx),
            v.flow.queue.revision(),
            Arc::downgrade(v),
            ctx.signal.clone(),
        )
        .expect("segment claim");
    claim.into_loaded(len);
}

#[kithara::test(tokio)]
async fn post_seek_prefix_settle_does_not_move_the_frame() {
    let (ctx, v, session, anchor) = drifting_seek_session();

    // A stale in-flight prefix fetch (planned before the seek — a rebuild
    // never cancels in-flight work) settles after the anchor was minted.
    settle_seg(&v, &ctx, 1, 600);
    session.advance(64);

    assert_eq!(
        v.segment_byte_offset(10),
        Some(anchor),
        "a settle behind the seek tail must not re-key the byte space under \
         the anchor the reader lives in"
    );
    let resolved = v.find_at_offset(anchor + 64).map(|(idx, ..)| idx);
    assert_eq!(
        resolved,
        Some(10),
        "the post-seek cursor keeps naming the seek target, not a prefix \
         segment slid under it"
    );
}

#[kithara::test(tokio)]
async fn eof_mints_at_the_anchored_frame_end_despite_a_late_prefix_settle() {
    let (ctx, v, session, anchor) = drifting_seek_session();

    // The planned tail (readahead 9, target 10, last 11) settles exact...
    for idx in 9..12 {
        settle_seg(&v, &ctx, idx, 100);
    }
    // ...while a stale prefix settle lands behind the seek tail.
    settle_seg(&v, &ctx, 1, 600);
    session.advance(200);

    let end = anchor + 200;
    let mut buf = [0_u8; 1];
    assert!(
        matches!(
            v.read_at(end, &mut buf).expect("end read"),
            ReadOutcome::Eof
        ),
        "the byte after the last tail segment is the stream end on the \
         anchored frame; the parked prefix size must not push it out"
    );
    assert!(
        matches!(
            v.wait_range(end..end + 1, Some(Duration::ZERO)),
            Ok(WaitOutcome::Eof)
        ),
        "wait at the anchored frame end must report EOF, not park on a \
         phantom gap opened by the parked prefix size"
    );
}

#[kithara::test(tokio)]
async fn post_seek_readahead_settle_preserves_the_consumed_target_cursor() {
    let (ctx, variant, session, anchor) = drifting_seek_session();
    settle_seg(&variant, &ctx, 10, 100);
    session.advance(64);
    settle_seg(&variant, &ctx, 9, 600);

    assert_eq!(session.position(), anchor + 64);
    assert_eq!(
        variant
            .find_at_offset(session.position())
            .map(|(index, ..)| index),
        Some(10),
        "a late preroll commit must not reinterpret consumed target bytes as prefix bytes"
    );
    settle_seg(&variant, &ctx, 11, 100);
    session.advance(136);
    assert_eq!(variant.total_bytes(), anchor + 200);
    assert!(matches!(
        variant
            .read_at(session.position(), &mut [0_u8; 1])
            .expect("tail read"),
        ReadOutcome::Eof
    ));
}

#[kithara::test(tokio)]
async fn the_next_space_re_mint_applies_the_deferred_prefix_settle() {
    let (ctx, v, _session, _anchor) = drifting_seek_session();

    settle_seg(&v, &ctx, 1, 600);
    assert_eq!(
        v.segment_byte_offset(2),
        Some(200),
        "the real size stays parked while the seek tail is active"
    );

    v.reset_for_seek();

    assert_eq!(
        v.segment_byte_offset(2),
        Some(700),
        "the space re-mint publishes the parked real size with the fresh frame"
    );
}

/// Settle the init through the production path, like `settle_seg`.
fn settle_init(v: &Arc<HlsVariant>, ctx: &PlanCtx, len: u64) {
    let claim = v
        .resources
        .init
        .as_ref()
        .expect("init slot")
        .state()
        .try_claim(
            PlannedFetch::Init,
            v.flow.queue.revision(),
            Arc::downgrade(v),
            ctx.signal.clone(),
        )
        .expect("init claim");
    claim.into_loaded(len);
}

#[kithara::test(tokio)]
async fn an_init_settle_lands_immediately_while_a_seek_tail_is_live() {
    // Init reads gate on the size being exact, so the freeze must never
    // park an init settle: a parked init starves the demuxer probe of an
    // ABR pending variant, which deadlocks before activation could drain
    // it. The byte-space shift it causes is the accepted cost.
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..12).map(|idx| make_seg(idx, 100, &ctx.scope)).collect();
    let v = VariantParts {
        segments,
        init: Some(make_placeholder_init(256, &ctx.scope)),
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    v.prepare_seek_time_anchor(Duration::from_secs(21))
        .expect("seek point")
        .expect("anchor");

    settle_init(&v, &ctx, 700);

    assert_eq!(
        v.segment_byte_offset(0),
        Some(700),
        "the init settle keys the frame immediately despite the live tail"
    );
    assert!(
        v.resources
            .init
            .as_ref()
            .expect("init slot")
            .size()
            .is_exact(),
        "the init size atom reads exact right after the settle"
    );
}

#[kithara::test(tokio)]
async fn an_exact_size_revision_parks_and_fails_the_skip_formula() {
    // Fully exact fMP4 track (canonical-complete layout) with a live seek
    // tail: a revision settle of an already-exact prefix size (DRM-style
    // plaintext length over a byterange seed) parks while the size atom
    // stays exact, so only the emptiness check in the skip formula can
    // force the re-mint that lands it.
    let ctx = test_ctx(3);
    let segments: Vec<Segment> = (0..12).map(|idx| make_seg(idx, 100, &ctx.scope)).collect();
    let v = VariantParts {
        segments,
        init: None,
        codec: Some(AudioCodec::AacLc),
        container: Some(ContainerFormat::Fmp4),
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    v.prepare_seek_time_anchor(Duration::from_secs(21))
        .expect("seek point")
        .expect("anchor");

    // Canonical table, nothing parked: the re-mint is skipped and the
    // stale tail stays live (and inert) behind it.
    v.reset_to_full_range();

    settle_seg(&v, &ctx, 1, 600);
    assert_eq!(
        v.segment_byte_offset(2),
        Some(200),
        "the revision parks behind the still-live tail"
    );
    assert!(
        !v.layout_seek_invariant(),
        "a parked size fails the skip formula even though the table still \
         reads canonical"
    );

    v.reset_for_seek();

    assert_eq!(
        v.segment_byte_offset(2),
        Some(700),
        "the forced re-mint lands the parked revision"
    );
}

#[kithara::test(tokio)]
async fn a_settle_after_the_space_re_mint_applies_immediately() {
    let (ctx, v, _session, _anchor) = drifting_seek_session();

    // The re-mint retires the seek tail together with the frozen space...
    v.reset_for_seek();
    // ...so a settle landing right after applies to the fresh frame instead
    // of parking behind a tail whose space is already gone.
    settle_seg(&v, &ctx, 1, 600);

    assert_eq!(
        v.segment_byte_offset(2),
        Some(700),
        "a settle after the re-mint keys the fresh frame immediately"
    );
}

fn write_seg_bytes(v: &Arc<HlsVariant>, ctx: &PlanCtx, idx: u32, len: u64) {
    let key = v
        .segments()
        .segment(idx as usize)
        .expect("retained segment")
        .resource_id()
        .clone();
    let AcquisitionResult::Pending(writer) = ctx
        .scope
        .store()
        .acquire_resource(&key, None)
        .expect("acquire segment")
    else {
        panic!("segment resource must be pending");
    };
    let bytes: Vec<u8> = (0..len).map(|b| b.to_le_bytes()[0]).collect();
    writer.write_at(0, &bytes).expect("write segment");
    writer.commit(Some(len)).expect("commit segment");
}

#[kithara::test(tokio)]
async fn reading_waits_for_available_segment_bytes_before_opening_storage() {
    let ctx = test_ctx(1);
    let v = VariantParts {
        init: None,
        segments: vec![make_placeholder_seg(0, 64, &ctx.scope)],
        codec: None,
        container: None,
    }
    .into_variant(0, &ctx, PlaylistTail::Complete);
    assert!(!v.segments()[0].size().is_exact());
    v.read_at(0, &mut [0; 8]).expect("read unsized segment");
    assert_eq!(v.resources.opens.load(Ordering::Relaxed), 0);
    v.segments()[0].size().set_exact(64);
    v.read_at(0, &mut [0; 8])
        .expect("read sized but absent segment");
    assert_eq!(v.resources.opens.load(Ordering::Relaxed), 0);

    let catalogue = v.segments();
    let key = catalogue[0].resource_id();
    let AcquisitionResult::Pending(writer) = ctx
        .scope
        .store()
        .acquire_resource(key, None)
        .expect("acquire segment")
    else {
        panic!("segment resource must be pending");
    };
    writer
        .write_at(0, &[0, 1, 2, 3, 4, 5, 6, 7])
        .expect("write available prefix");
    let mut bytes = [0; 8];
    assert!(matches!(
        v.read_at(0, &mut bytes).expect("prepared read"),
        ReadOutcome::Bytes(_)
    ));
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[kithara::test(tokio)]
async fn reading_across_segment_boundary_opens_each_resource_once() {
    let ctx = test_ctx(2);
    let v = make_var(0, 0, &[64, 64], &ctx);
    for index in 0..2 {
        write_seg_bytes(&v, &ctx, index, 64);
        settle_seg(&v, &ctx, index, 64);
    }
    let mut bytes = [0; 8];
    assert!(matches!(
        v.read_at(0, &mut bytes).expect("first read"),
        ReadOutcome::Bytes(_)
    ));
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
    let opens = v.resources.opens.load(Ordering::Relaxed);
    assert!(matches!(
        v.read_at(64, &mut bytes).expect("next segment"),
        ReadOutcome::Bytes(_)
    ));
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(v.resources.opens.load(Ordering::Relaxed), opens + 1);
}

/// A chunked run over one slot opens its resource once.
#[kithara::test(tokio)]
async fn reading_a_segment_in_chunks_opens_its_resource_once() {
    let ctx = test_ctx(1);
    let v = make_var(0, 0, &[64], &ctx);
    write_seg_bytes(&v, &ctx, 0, 64);
    settle_seg(&v, &ctx, 0, 64);

    let mut buf = [0_u8; 8];
    for offset in (0..64_u64).step_by(8) {
        let outcome = v.read_at(offset, &mut buf).expect("chunked segment read");
        assert!(
            matches!(outcome, ReadOutcome::Bytes(n) if n.get() == 8),
            "chunk at {offset} must serve 8 bytes, got {outcome:?}"
        );
        assert_eq!(
            u64::from(buf[0]),
            offset,
            "chunk at {offset} must serve that offset's bytes"
        );
    }

    assert_eq!(
        v.resources.opens.load(Ordering::Relaxed),
        1,
        "eight chunks over one segment must open its resource once"
    );
}

/// A `NotFound` while the fetch is in flight must not be held.
#[kithara::test(tokio)]
async fn a_read_before_the_bytes_land_does_not_stick() {
    let ctx = test_ctx(1);
    let v = make_var(0, 0, &[64], &ctx);
    settle_seg(&v, &ctx, 0, 64);

    let mut buf = [0_u8; 8];
    let outcome = v.read_at(0, &mut buf).expect("read before the bytes land");
    assert!(
        matches!(outcome, ReadOutcome::Pending(_)),
        "a slot with no bytes yet is pending, got {outcome:?}"
    );

    write_seg_bytes(&v, &ctx, 0, 64);

    let outcome = v.read_at(0, &mut buf).expect("read after the bytes land");
    assert!(
        matches!(outcome, ReadOutcome::Bytes(n) if n.get() == 8),
        "the same slot must serve once its bytes land, got {outcome:?}"
    );
}

/// Eviction takes the bytes away under the reader.
#[kithara::test(tokio)]
async fn an_evicted_slot_is_opened_again() {
    let ctx = test_ctx(1);
    let v = make_var(0, 0, &[64], &ctx);
    write_seg_bytes(&v, &ctx, 0, 64);
    settle_seg(&v, &ctx, 0, 64);

    let mut buf = [0_u8; 8];
    let outcome = v.read_at(0, &mut buf).expect("first read");
    assert!(
        matches!(outcome, ReadOutcome::Bytes(_)),
        "the slot serves before eviction, got {outcome:?}"
    );
    let before = v.resources.opens.load(Ordering::Relaxed);

    let key = v.segments()[0].resource_id().clone();
    assert_eq!(v.on_evict(&key), Some(0), "seg 0 belongs to this variant");
    let _outcome = v.read_at(0, &mut buf).expect("read after eviction");

    assert!(
        v.resources.opens.load(Ordering::Relaxed) > before,
        "a read after eviction must open the resource again"
    );
}

/// The peer drains evictions on its own thread, so the eviction a commit triggers
/// can reach the slot before that fetch settles; a loaded slot over dropped bytes
/// is skipped by dispatch, and a reader parked on it waits forever.
#[kithara::test(tokio)]
async fn an_eviction_that_overtakes_the_settle_keeps_the_segment_owed() {
    let ctx = evicting_ctx();
    let v = make_var(0, 0, &[64, 64], &ctx);
    let session = active_session(&v, &ctx, 0);
    let claim = claim_segment_zero(&v, &ctx);
    write_seg_bytes(&v, &ctx, 0, 64);
    assert!(
        !v.segments()[0].contains(&ctx.scope, 0..64),
        "precondition: the commit evicted its own bytes"
    );

    let key = v.segments()[0].resource_id().clone();
    assert_eq!(v.on_evict(&key), Some(0), "the peer drains the eviction");
    v.rebuild(&ctx, 0);
    claim.into_loaded(64);

    let refetch = session.dispatch(&ctx, 1);
    assert_eq!(
        refetch.first().map(|cmd| cmd.url().clone()),
        Some(v.segments()[0].url().clone()),
        "the evicted segment must be fetched again, not skipped as loaded"
    );
}

#[kithara::test(tokio)]
async fn a_fetch_deferred_on_a_live_writer_loads_once_it_commits() {
    use kithara_platform::{sync::WaitGate, tokio::task::spawn_sync};

    let ctx = test_ctx(1);
    let v = make_var(0, 0, &[64], &ctx);
    let root = CancelToken::root();
    let session = HlsSession::active(root, ctx.signal.clone(), 0, Arc::clone(&v), 0);
    let key = v.segments()[0].resource_id().clone();
    let AcquisitionResult::Pending(writer) = ctx
        .scope
        .store()
        .acquire_resource(&key, None)
        .expect("acquire segment")
    else {
        panic!("the other party must own the writer");
    };
    push_planned(&v, 0);

    assert!(session.dispatch(&ctx, 1).is_empty());
    assert!(v.segments()[0].state().is_downloading());

    let ready = ctx.signal.ready_gate();
    let since = ready.current();
    writer.write_at(0, &[7; 64]).expect("write segment");
    writer.commit(Some(64)).expect("commit segment");
    assert!(
        spawn_sync(move || ready.wait_timeout(since, Duration::from_secs(1)))
            .await
            .expect("shared writer readiness")
    );

    assert!(v.segments()[0].state().is_loaded());
    let mut bytes = [0; 64];
    assert!(matches!(v.read_at(0, &mut bytes), Ok(ReadOutcome::Bytes(count)) if count.get() == 64));
    assert_eq!(bytes, [7; 64]);
}

fn disk_ctx(root: &std::path::Path) -> PlanCtx {
    ctx_over(
        &AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk { root: root.into() })
            .cancel(CancelToken::never())
            .build(),
        "disk",
        1,
    )
}

/// A ready gate over a pending read is a loop with no exit.
#[kithara::test(tokio)]
async fn a_ready_gate_never_outruns_the_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");

    let path = {
        let ctx = disk_ctx(dir.path());
        let v = make_var(0, 0, &[64], &ctx);
        write_seg_bytes(&v, &ctx, 0, 64);
        let key = v.segments()[0].resource_id().clone();
        ctx.scope.store().checkpoint().expect("persist the index");
        dir.path()
            .join(ctx.scope.asset_root())
            .join(key.rel_path().expect("relative key"))
    };
    std::fs::remove_file(&path).expect("prune the cached bytes");

    let ctx = disk_ctx(dir.path());
    let v = make_var(0, 0, &[64], &ctx);
    settle_seg(&v, &ctx, 0, 64);

    let mut buf = [0_u8; 8];
    let read = v.read_at(0, &mut buf).expect("read");
    let gate = v.wait_range(0..8, Some(Duration::ZERO));

    assert!(
        !(matches!(gate, Ok(WaitOutcome::Ready)) && matches!(read, ReadOutcome::Pending(_))),
        "gate and read disagree, so the reader spins with no exit: \
         gate={gate:?} read={read:?}"
    );
}

/// The live index still names a file the store can no longer open. The wait
/// must stop claiming those bytes, and the slot must be fetched again.
#[kithara::test(tokio)]
#[case::settled(false)]
#[case::downloading(true)]
async fn a_missing_file_behind_a_live_index_is_refetched(#[case] downloading: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ctx = ctx_over(
        &AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .cache_capacity(NonZeroUsize::new(1).expect("cache holds one entry"))
            .cancel(CancelToken::never())
            .build(),
        "disk",
        1,
    );
    let v = make_var(0, 0, &[64], &ctx);
    write_seg_bytes(&v, &ctx, 0, 64);
    settle_seg(&v, &ctx, 0, 64);
    let key = v.segments()[0].resource_id().clone();
    // The disk cache is not volatile, so displacing the entry leaves the
    // availability index in place. Deleting the file then is the hole a
    // reader spins on: the index says present, `open` returns nothing.
    let other = ctx
        .scope
        .key(&AssetResource::Url(
            "https://example.com/displace-cache".parse().expect("url"),
        ))
        .expect("cache-displacement key");
    let AcquisitionResult::Pending(writer) = ctx
        .scope
        .store()
        .acquire_resource(&other, None)
        .expect("acquire displacement")
    else {
        panic!("displacement resource must be pending");
    };
    writer.write_at(0, &[1]).expect("write displacement");
    writer.commit(Some(1)).expect("commit displacement");
    let path = dir
        .path()
        .join(ctx.scope.asset_root())
        .join(key.rel_path().expect("relative key"));
    std::fs::remove_file(&path).expect("drop the file behind the index");
    assert!(
        v.segments()[0].contains(&ctx.scope, 0..1),
        "precondition: the index still vouches for the deleted file"
    );

    let claim = downloading.then(|| {
        v.segments()[0].state().mark_missing();
        claim_segment_zero(&v, &ctx)
    });

    let mut buf = [0_u8; 8];
    let read = v.read_at(0, &mut buf).expect("read");
    if let Some(claim) = claim {
        assert!(matches!(read, ReadOutcome::Pending(_)));
        assert!(
            v.segments()[0].contains(&ctx.scope, 0..1),
            "a read must preserve the active download's availability"
        );
        write_seg_bytes(&v, &ctx, 0, 64);
        claim.into_loaded(64);
        assert!(
            v.segments()[0].state().is_loaded(),
            "a read must not evict the active claim before it settles"
        );
        assert!(matches!(
            v.read_at(0, &mut buf).expect("read committed bytes"),
            ReadOutcome::Bytes(_)
        ));
        return;
    }
    let gate = v.wait_range(0..8, Some(Duration::ZERO));

    assert!(
        matches!(read, ReadOutcome::Pending(_)),
        "the missing file is not bytes, got {read:?}"
    );
    assert!(
        !matches!(gate, Ok(WaitOutcome::Ready)),
        "a vouched miss must not stay ready, or the reader spins: gate={gate:?}"
    );
    assert!(
        !v.segments()[0].contains(&ctx.scope, 0..1),
        "the stale availability entry must be dropped"
    );
    assert!(
        !v.segments()[0].state().is_loaded(),
        "the slot must return to missing so dispatch will fetch it"
    );
    assert_eq!(
        queue_seg_indices(&v),
        vec![0],
        "the lost segment must be back on the plan"
    );
}

/// A projection's local slot does not own another projection's shared download.
#[kithara::test(tokio)]
#[case::active_download(false, false)]
#[case::download_committed(true, false)]
#[case::download_committed_and_displaced(true, true)]
async fn a_failed_open_preserves_another_projections_download(
    #[case] committed: bool,
    #[case] displaced: bool,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cache_capacity(NonZeroUsize::new(1).expect("one cache entry"))
        .cancel(CancelToken::never())
        .build();
    let ctx = ctx_over(&store, "disk", 1);
    let original = make_var(0, 0, &[64], &ctx);
    write_seg_bytes(&original, &ctx, 0, 64);
    settle_seg(&original, &ctx, 0, 64);
    let projection = original
        .inactive_projection(&ctx)
        .expect("complete projection");
    let key = original.segments()[0].resource_id().clone();
    let other = ctx
        .scope
        .key(&AssetResource::Url(
            "https://example.com/displace-cache".parse().expect("url"),
        ))
        .expect("cache-displacement key");
    let AcquisitionResult::Pending(displace) =
        store.acquire_resource(&other, None).expect("displace")
    else {
        panic!("a fresh displacement resource needs a writer");
    };
    displace.write_at(0, &[1]).expect("write displacement");
    drop(displace.commit(Some(1)).expect("commit displacement"));
    let path = dir
        .path()
        .join(ctx.scope.asset_root())
        .join(key.rel_path().expect("relative key"));
    std::fs::remove_file(&path).expect("remove the old payload behind its voucher");
    let segments = original.segments();
    let segment = &segments[0];
    assert!(
        segment.contains(&ctx.scope, 0..1),
        "the old voucher remains"
    );
    assert!(
        segment
            .resource(&ctx.scope)
            .open()
            .expect("open missing file")
            .is_none()
    );

    let claim = claim_segment_zero(&projection, &ctx);
    assert!(
        !segment.state().is_downloading(),
        "the original has independent state"
    );
    assert!(projection.segments()[0].state().is_downloading());
    let AcquisitionResult::Pending(writer) =
        store.acquire_resource(&key, None).expect("redownload")
    else {
        panic!("the missing payload needs a writer");
    };
    writer.write_at(0, &[7; 64]).expect("write restored bytes");
    let writer = if committed {
        drop(writer.commit(Some(64)).expect("commit before invalidation"));
        None
    } else {
        Some(writer)
    };
    if displaced {
        drop(
            store
                .open_resource(&other, None)
                .expect("displace restored handle"),
        );
    }
    original
        .resources
        .reconcile_unopenable(segment, 0..8)
        .expect("reconcile failed open");
    assert!(
        segment.state().is_loaded(),
        "a competing owner must not evict this slot"
    );
    if let Some(writer) = writer {
        drop(writer.commit(Some(64)).expect("commit after invalidation"));
    }
    claim.into_loaded(64);
    assert_eq!(
        std::fs::read(path).expect("restored payload survives"),
        [7; 64]
    );
    assert!(
        store.contains_range(&key, 0..64),
        "restored availability survives"
    );
    for variant in [original, projection] {
        let mut bytes = [0; 8];
        assert!(matches!(
            variant.read_at(0, &mut bytes),
            Ok(ReadOutcome::Bytes(_))
        ));
        assert_eq!(bytes, [7; 8]);
    }
}

use crate::variant::PlaylistTail;

fn build_live_variant(
    ctx: &PlanCtx,
    master: &ParsedMaster,
    media: &MediaPlaylist,
) -> Arc<HlsVariant> {
    let state = Arc::new(PlaylistState::build(
        &master.variants,
        std::slice::from_ref(media),
    ));
    HlsVariant::try_build(&state)
        .ctx(ctx)
        .playlist(media)
        .decrypt_contexts(&vec![None; media.segments.len()])
        .init_decrypt_ctx(None)
        .variant_idx(0)
        .call()
        .expect("live variant")
}

fn refresh_live(variant: &HlsVariant, ctx: &PlanCtx, media: &MediaPlaylist, reader: u32) {
    variant
        .refresh_playlist(
            media,
            &live_master().variants[0],
            &vec![None; media.segments.len()],
            ctx,
            Some(reader),
        )
        .expect("refresh live window");
}

#[kithara::test(tokio)]
#[case::published_on_next_window(false, 1, false)]
#[case::expired_from_next_window(false, 5, false)]
#[case::finite_resource(true, 0, false)]
#[case::cache_eviction_keeps_publication_wait(false, 1, true)]
async fn live_media_404_waits_for_publication(
    #[case] finite: bool,
    #[case] next_first: usize,
    #[case] evicted: bool,
) {
    let ctx = test_ctx(5);
    let media = live_manifest(0, 5, finite);
    let variant = build_live_variant(&ctx, &live_master(), &media);
    variant.rebuild(&ctx, 0);
    let session = active_session(&variant, &ctx, 0);
    let mut commands = session.dispatch(&ctx, 5);
    assert_eq!(commands.len(), 5);
    let target = variant.segments()[4].clone();
    let range = variant.descriptor(4).expect("announced segment").byte_range;
    let mut pending = commands.pop().expect("publication frontier");
    assert_eq!(pending.url(), target.url());
    for mut command in commands {
        command.take_writer().expect("body writer")(&[9; 32]).expect("body");
        command.take_on_complete().expect("completion")(32, None, None);
    }
    let error = NetError::Status {
        status: NonZeroU16::new(404).expect("HTTP status"),
        url: Some(Box::new(target.url().clone())),
        body: None,
        retry_after_secs: None,
    };
    pending.take_on_complete().expect("404 completion")(0, None, Some(&error));
    assert_eq!(target.state().is_failed(), finite);
    assert!(
        session.dispatch(&ctx, 5).is_empty(),
        "no immediate request loop"
    );
    if finite {
        return;
    }
    assert!(matches!(
        variant.wait_range(range.clone(), Some(Duration::ZERO)),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    ));
    if evicted {
        assert_eq!(variant.on_evict(target.resource_id()), Some(4));
        variant.rebuild(&ctx, 0);
    }
    refresh_live(&variant, &ctx, &media, 0);
    assert!(
        session.dispatch(&ctx, 5).is_empty(),
        "the same publication does not rearm the slot"
    );
    assert!(!queue_seg_indices(&variant).contains(&4));
    refresh_live(&variant, &ctx, &live_manifest(next_first, 5, false), 0);
    if next_first > 4 {
        assert!(
            target.state().is_failed(),
            "expired unavailable media is terminal"
        );
        assert!(matches!(
            variant.wait_range(range, Some(Duration::ZERO)),
            Err(StreamError::Source(SourceError::SegmentUnavailable))
        ));
        return;
    }
    let mut commands = session.dispatch(&ctx, 5);
    let command = commands
        .iter_mut()
        .find(|command| command.url() == target.url())
        .expect("still-announced media is requested again");
    command.take_writer().expect("published body writer")(&[7; 32]).expect("published body");
    command.take_on_complete().expect("published completion")(32, None, None);
    assert_eq!(
        variant
            .wait_range(range, Some(Duration::ZERO))
            .expect("published media"),
        WaitOutcome::Ready
    );
}

#[kithara::test(tokio)]
async fn expired_live_404_stays_terminal() {
    let ctx = test_ctx(1);
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 1, false));
    variant.rebuild(&ctx, 0);
    let session = active_session(&variant, &ctx, 0);
    let mut command = session.dispatch(&ctx, 1).pop().expect("announced fetch");
    let target = variant.segments()[0].clone();
    refresh_live(&variant, &ctx, &live_manifest(1, 1, false), 0);
    let error = NetError::Status {
        status: NonZeroU16::new(404).expect("HTTP status"),
        url: Some(Box::new(target.url().clone())),
        body: None,
        retry_after_secs: None,
    };
    command.take_on_complete().expect("late 404")(0, None, Some(&error));
    assert!(
        target.state().is_failed(),
        "expired media cannot wait for publication"
    );
}

#[kithara::test(tokio)]
async fn failing_live_playlist_releases_unpublished_blocking_reader() {
    use kithara_platform::tokio::{sync::oneshot, task::spawn_sync};

    let ctx = test_ctx(1);
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 1, false));
    let target = variant.segments()[0].clone();
    let range = variant.descriptor(0).expect("announced segment").byte_range;
    target
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            variant.flow.queue.revision(),
            Arc::downgrade(&variant),
            ctx.signal.clone(),
        )
        .expect("fetch claim")
        .into_unpublished();
    let session = active_session(&variant, &ctx, range.start);
    let control = kithara_stream::ReaderControl::new(None);
    let pending_control = control.clone();
    let pending_range = range.clone();
    let (started, entered) = oneshot::channel();
    let pending = spawn_sync(move || {
        started.send(()).expect("announce reader");
        session.wait_range(pending_range, None, Some(&pending_control))
    });
    entered.await.expect("reader starts");
    kithara_test_utils::wait_until(Duration::from_secs(1), "reader parks", || {
        variant.flow.reader.wait_end() == Some(range.end)
    })
    .await
    .expect("blocked reader arms its range");
    variant.fail_live(&ctx);
    let failed = target.state().is_failed();
    if !failed {
        control.cancel();
    }
    let outcome = pending.await.expect("reader completes");
    assert!(failed, "playlist failure must settle unpublished media");
    assert_matches!(
        outcome,
        Err(StreamError::Source(SourceError::SegmentUnavailable))
    );
    assert_matches!(
        variant.wait_range(range, Some(Duration::ZERO)),
        Err(StreamError::Source(SourceError::SegmentUnavailable))
    );
}

#[kithara::test(tokio)]
async fn identical_backpressured_manifest_does_not_rearm_unpublished_media() {
    let mut ctx = test_ctx(5);
    Arc::get_mut(&mut ctx.config)
        .expect("owned config")
        .ephemeral_cache_max_media_window = 5;
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 5, false));
    let target = variant.segments()[4].clone();
    let unpublished = || {
        target
            .state()
            .try_claim(
                PlannedFetch::Segment(4),
                variant.flow.queue.revision(),
                Arc::downgrade(&variant),
                ctx.signal.clone(),
            )
            .expect("fetch claim")
            .into_unpublished()
    };
    unpublished();
    let next = live_manifest(1, 5, false);
    refresh_live(&variant, &ctx, &next, 0);
    assert!(
        !target.state().is_unpublished(),
        "new announcement rearms once"
    );
    assert_eq!(variant.segment_end(), 5);
    unpublished();
    refresh_live(&variant, &ctx, &next, 0);
    assert!(
        target.state().is_unpublished(),
        "identical blocked publication cannot retry"
    );
    refresh_live(&variant, &ctx, &next, 4);
    assert_eq!(
        variant.segment_end(),
        6,
        "reader progress admits the pending catalogue"
    );
    assert!(
        target.state().is_unpublished(),
        "admission is not a new announcement"
    );
    refresh_live(&variant, &ctx, &live_manifest(2, 5, false), 4);
    assert!(
        !target.state().is_unpublished(),
        "a newer announcement can retry"
    );
}

#[kithara::test(tokio)]
async fn backpressured_publication_reconciles_a_late_expired_404() {
    let mut ctx = test_ctx(5);
    Arc::get_mut(&mut ctx.config)
        .expect("owned config")
        .ephemeral_cache_max_media_window = 5;
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 5, false));
    let target = variant.segments()[0].clone();
    let claim = target
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            variant.flow.queue.revision(),
            Arc::downgrade(&variant),
            ctx.signal.clone(),
        )
        .expect("in-flight expired segment");
    refresh_live(&variant, &ctx, &live_manifest(1, 5, false), 0);
    assert_eq!(variant.segment_end(), 5);
    assert!(
        !variant.announces_live_media(0),
        "announcement advances before catalogue admission"
    );
    claim.into_unpublished();
    assert!(
        target.state().is_failed(),
        "late expired 404 cannot become unpublished"
    );
}

#[kithara::test(tokio)]
#[case::still_advertised(1, false)]
#[case::expired(5, true)]
async fn live_publication_reconciles_while_catalogue_is_backpressured(
    #[case] next_first: usize,
    #[case] expired: bool,
) {
    let mut ctx = test_ctx(5);
    Arc::get_mut(&mut ctx.config)
        .expect("owned config")
        .ephemeral_cache_max_media_window = 5;
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 5, false));
    let target = variant.segments()[4].clone();
    target
        .state()
        .try_claim(
            PlannedFetch::Segment(4),
            variant.flow.queue.revision(),
            Arc::downgrade(&variant),
            ctx.signal.clone(),
        )
        .expect("fetch claim")
        .into_unpublished();
    assert!(target.state().is_unpublished());

    refresh_live(&variant, &ctx, &live_manifest(next_first, 5, false), 0);
    assert_eq!(
        variant.segments().segment_end(),
        5,
        "reader blocks catalogue growth"
    );
    assert!(
        !target.state().is_unpublished(),
        "publication must unblock the held reader"
    );
    assert_eq!(target.state().is_failed(), expired);
    if !expired {
        assert!(
            queue_seg_indices(&variant).contains(&4),
            "published slot returns to the fetch plan"
        );
    }
}

#[kithara::test(tokio)]
#[case::closure_before_settle(true)]
#[case::closure_after_settle(false)]
async fn closing_playlist_between_404_check_and_settle_cannot_strand_media(
    #[case] close_first: bool,
) {
    let ctx = test_ctx(1);
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, 1, false));
    let target = variant.segments()[0].clone();
    let claim = target
        .state()
        .try_claim(
            PlannedFetch::Segment(0),
            variant.flow.queue.revision(),
            Arc::downgrade(&variant),
            ctx.signal.clone(),
        )
        .expect("in-flight fetch");
    assert!(
        variant.announces_live_media(0),
        "404 first observes an open playlist"
    );
    if close_first {
        refresh_live(&variant, &ctx, &live_manifest(0, 1, true), 0);
        assert!(!variant.announces_live_media(0));
        claim.into_unpublished();
    } else {
        claim.into_unpublished();
        assert!(target.state().is_unpublished());
        refresh_live(&variant, &ctx, &live_manifest(0, 1, true), 0);
    }
    assert!(
        target.state().is_failed(),
        "closing publication settles unavailable media"
    );
    assert!(!target.state().is_unpublished());
}

fn advance_live(variant: &Arc<HlsVariant>, ctx: &PlanCtx, media: &mut MediaPlaylist, reader: u32) {
    let mut next = media.segments.last().expect("live tail").clone();
    media.segments.remove(0);
    next.sequence += 1;
    next.uri = format!("next-{}", next.sequence);
    media.segments.push(next);
    refresh_live(variant, ctx, media, reader);
    let index = variant.segment_end() - 1;
    let len = variant.segment_size(index as usize).expect("media size");
    write_seg_bytes(variant, ctx, index, len);
    settle_seg(variant, ctx, index, len);
}

pub(crate) fn live_master() -> ParsedMaster {
    crate::parse_master_playlist(
        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n",
    )
    .expect("master")
}

pub(crate) fn live_manifest_body(first: usize, count: usize, complete: bool) -> String {
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
    );
    for index in first..first + count {
        body.push_str(&format!(
            "#EXTINF:1.0,\n#EXT-X-BYTERANGE:32@0\ns{index}.aac\n"
        ));
    }
    if complete {
        body.push_str("#EXT-X-ENDLIST\n");
    }
    body
}

pub(crate) fn live_manifest(first: usize, count: usize, complete: bool) -> MediaPlaylist {
    crate::parse_media_playlist(
        Url::parse("https://example.com/radio.m3u8").expect("URL"),
        live_manifest_body(first, count, complete).as_bytes(),
    )
    .expect("live manifest")
}

#[kithara::test(tokio)]
#[case::rolling(2, false, 120, false)]
#[case::window_boundary(60, false, 4, true)]
#[case::lagging(60, true, 4, false)]
async fn live_catalogue_retains_a_bounded_window(
    #[case] count: usize,
    #[case] lagging: bool,
    #[case] advances: usize,
    #[case] close_at_head: bool,
) {
    let ctx = test_ctx(3);
    let count_segments = u32::try_from(count).expect("window size");
    let variant = build_live_variant(&ctx, &live_master(), &live_manifest(0, count, false));
    variant.rebuild_with_decoder_probe(&ctx, count_segments - 1);
    assert!(queue_seg_indices(&variant).contains(&0));
    assert!(!variant.segment_loaded(0));
    let held = variant.segments();
    let first = Arc::downgrade(held.segment(0).expect("first segment"));
    for index in 1..advances {
        let global = u32::try_from(index).expect("fixture index");
        let media = live_manifest(index, count, false);
        let before = variant.segments();
        let offsets = (0..count_segments)
            .map(|segment| variant.segment_byte_offset(segment))
            .collect::<Vec<_>>();
        let total = variant.total_bytes();
        let mut queued = queue_seg_indices(&variant);
        let result = variant.refresh_playlist(
            &media,
            &live_master().variants[0],
            &vec![None; count],
            &ctx,
            Some(if lagging { 0 } else { global }),
        );
        if lagging {
            result.expect("a held reader backpressures live publication");
            let retained = variant.segments();
            assert_eq!(retained.segment_end(), before.segment_end());
            for ((before_index, before_segment), (index, segment)) in
                before.entries().zip(retained.entries())
            {
                assert_eq!(index, before_index);
                assert!(
                    Arc::ptr_eq(segment, before_segment),
                    "backpressure retains every media slot"
                );
            }
            assert_eq!(variant.total_bytes(), total);
            assert_eq!(
                (0..count_segments)
                    .map(|segment| variant.segment_byte_offset(segment))
                    .collect::<Vec<_>>(),
                offsets,
                "pending announcements cannot shift the held reader's byte coordinates"
            );
            assert_eq!(variant.segments().len(), count);
            assert_eq!(variant.segments().first_segment(), 0);
            variant
                .refresh_playlist(
                    &media,
                    &live_master().variants[0],
                    &vec![None; count],
                    &ctx,
                    Some(2),
                )
                .expect("publication continues when the reader advances");
            assert_eq!(variant.segment_end() as usize, count + index);
            assert!(variant.segments().len() <= count + 1);
            return;
        }
        result.expect("reader is within the window");
        let catalogue = variant.segments();
        assert_eq!(catalogue.len(), count + 1);
        assert_eq!(catalogue.first_segment(), global - 1);
        assert_eq!(catalogue.segment_end() as usize, index + count);
        let last = global + count_segments - 1;
        queued.retain(|segment| *segment >= catalogue.first_segment());
        queued.push(last);
        assert_eq!(queue_seg_indices(&variant), queued);
        assert_eq!(
            variant.segment_byte_offset(last),
            Some(u64::from(last) * 32)
        );
        assert_eq!(variant.known_segment_count(), None);
        let progress = variant.progress(index).expect("live timeline");
        assert_eq!(
            progress.reader_playback_time,
            Duration::from_secs(index as u64)
        );
        assert_eq!(
            progress.download_head_playback_time,
            Duration::from_secs(u64::from(global - 1))
        );
        assert_eq!(
            catalogue.boundary_time(index + count),
            Some(Duration::from_secs((index + count) as u64))
        );
        assert_eq!(catalogue.boundary_time(index + count + 1), None);
        if global > 1 {
            assert_eq!(catalogue.boundary_time(index - 2), None);
        }
    }
    drop(held);
    let closing_first = advances - usize::from(close_at_head);
    let reader = if close_at_head {
        variant.segments().first_segment()
    } else {
        u32::try_from(advances).expect("reader index")
    };
    refresh_live(
        &variant,
        &ctx,
        &live_manifest(closing_first, count, true),
        reader,
    );
    assert!(first.upgrade().is_none());
    let end = u32::try_from(closing_first + count).expect("window end");
    assert_eq!(variant.known_segment_count(), Some(end));
    assert_eq!(
        variant.duration_if_complete(),
        Some(Duration::from_secs(u64::from(end)))
    );
    assert_eq!(variant.stream_len(), Some(u64::from(end) * 32));
    let key = variant
        .segments()
        .segment(end as usize - 1)
        .expect("last segment")
        .resource_id()
        .clone();
    assert_eq!(
        variant.on_evict(&key),
        Some(i32::try_from(end - 1).expect("evicted index"))
    );
}

pub(crate) fn radio_parts(ctx: &PlanCtx, container: ContainerFormat, count: u32) -> VariantParts {
    VariantParts {
        init: (container == ContainerFormat::Fmp4).then(|| make_placeholder_init(64, &ctx.scope)),
        segments: (0..count)
            .map(|index| make_seg(index, 32, &ctx.scope))
            .collect(),
        codec: Some(AudioCodec::AacLc),
        container: Some(container),
    }
}

fn live_fixture(
    ctx: &PlanCtx,
    container: ContainerFormat,
    count: u32,
) -> (Arc<HlsVariant>, MediaPlaylist) {
    let media = live_manifest(0, count as usize, false);
    let variant =
        radio_parts(ctx, container, count).into_variant(1, ctx, PlaylistTail::from(&media));
    for index in 0..count {
        if index == 1 && container != ContainerFormat::Fmp4 {
            continue;
        }
        write_seg_bytes(&variant, ctx, index, 32);
        settle_seg(&variant, ctx, index, 32);
    }
    (variant, media)
}

#[kithara::test(tokio)]
async fn live_retirement_rebases_a_forward_fmp4_seek_alias() {
    let ctx = test_ctx(4);
    let (variant, mut media) = live_fixture(&ctx, ContainerFormat::Fmp4, 6);
    let frame = variant.segments();
    let revision = variant.flow.queue.revision();
    refresh_live(&variant, &ctx, &media, 0);
    assert!(Arc::ptr_eq(&frame, &variant.segments()));
    assert_eq!(revision, variant.flow.queue.revision());
    drop(frame);
    advance_live(&variant, &ctx, &mut media, 2);
    assert_eq!(variant.segments().first_segment(), 1);
    let anchor = 1_000;
    variant.set_seek_alias(anchor, 2);
    assert_eq!(variant.find_at_offset(anchor), Some((2, anchor, 32)));
    let tail = variant.descriptor(4).expect("seek tail");
    assert_eq!(tail.byte_range, anchor + 64..anchor + 96);
    for reader in 4..=6 {
        advance_live(&variant, &ctx, &mut media, reader);
        let byte = anchor + u64::from(reader - 2) * 32;
        assert_eq!(variant.segments().first_segment(), reader - 1);
        assert_matches!(
            variant.poll_range(64..65),
            Err(StreamError::Source(SourceError::SegmentUnavailable))
        );
        assert_matches!(
            variant.read_at(64, &mut [0; 1]),
            Err(StreamError::Source(SourceError::SegmentUnavailable))
        );
        let descriptor = variant
            .descriptor(reader as usize)
            .expect("retained descriptor");
        assert_eq!(descriptor.byte_range, byte..byte + 32);
        assert_eq!(variant.find_at_offset(byte), Some((reader, byte, 32)));
        assert_eq!(variant.find_at_offset(byte + 31), Some((reader, byte, 32)));
        let end = anchor + u64::from(variant.segment_end() - 2) * 32;
        assert_eq!(variant.find_at_offset(end), None);
        let descriptor = variant.descriptor_at_byte(byte).expect("byte descriptor");
        assert_eq!(descriptor.segment_index, reader);
        assert_eq!(variant.total_bytes(), end);
        assert_matches!(variant.poll_range(byte..byte + 32), Ok(WaitOutcome::Ready));
    }
    let end = variant.total_bytes();
    assert_matches!(
        variant.poll_range(end..end + 1),
        Err(StreamError::Source(SourceError::WaitBudgetExceeded))
    );
    variant.fail_live(&ctx);
    assert_matches!(
        variant.poll_range(end..end + 1),
        Err(StreamError::Source(SourceError::SegmentUnavailable))
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod alias_publication {
    use std::sync::atomic::AtomicU8;

    use tracing::{
        Dispatch, Event, Metadata, Subscriber,
        span::{Attributes, Id, Record},
        subscriber::NoSubscriber,
    };

    use super::*;

    struct PauseLookup {
        field: &'static str,
        state: AtomicU8,
        gate: Arc<Barrier>,
    }

    impl Subscriber for PauseLookup {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "kithara_hls_probe"
        }

        fn enter(&self, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            let fields = event.metadata().fields();
            if fields.field("found_seg").is_some() {
                self.state.fetch_max(1, Ordering::AcqRel);
            }
            if fields.field(self.field).is_some()
                && self
                    .state
                    .compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                self.gate.wait();
                self.gate.wait();
            }
        }

        fn exit(&self, _: &Id) {}

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            NoSubscriber::new().new_span(attrs)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
    }

    #[kithara::test(tokio)]
    #[case::read(false)]
    #[case::descriptor(true)]
    async fn lookup_rejects_retirement_between_alias_and_catalogue(#[case] descriptor: bool) {
        let ctx = test_ctx(4);
        let (variant, mut media) = live_fixture(&ctx, ContainerFormat::Fmp4, 6);
        variant.set_seek_alias(128, 2);
        variant.layout.apply_commit(|| {
            variant
                .segments()
                .segment(1)
                .expect("preroll")
                .set_loaded_size(64);
            variant.init_route_size()
        });
        assert_eq!(variant.find_at_offset(192), Some((4, 192, 32)));
        assert_eq!(variant.layout.find_at_offset(192), Some((3, 192, 32)));
        let gate = Arc::new(Barrier::new(2));
        let reader = {
            let variant = variant.clone();
            let gate = gate.clone();
            thread::spawn(move || {
                let dispatch = Dispatch::new(PauseLookup {
                    field: if descriptor { "idx" } else { "alias_segment" },
                    state: AtomicU8::new(u8::from(descriptor)),
                    gate,
                });
                let mut bytes = [0xa5];
                let pending = tracing::dispatcher::with_default(&dispatch, || {
                    if descriptor {
                        variant.descriptor(4).is_none()
                    } else {
                        matches!(
                            variant.read_at(192, &mut bytes).expect("read"),
                            ReadOutcome::Pending(_)
                        ) && bytes == [0xa5]
                    }
                });
                assert!(pending);
            })
        };
        gate.wait();
        advance_live(&variant, &ctx, &mut media, if descriptor { 2 } else { 4 });
        gate.wait();
        reader.join().expect("lookup reader");
        assert_eq!(variant.find_at_offset(192), Some((4, 192, 32)));
    }
}

#[kithara::test(tokio)]
#[case::adts(ContainerFormat::Adts)]
#[case::transport(ContainerFormat::MpegTs)]
#[case::fmp4(ContainerFormat::Fmp4)]
async fn live_incoming_session_opens_after_prefix_retirement(#[case] container: ContainerFormat) {
    let ctx = test_ctx(4);
    let (variant, mut refreshed) = live_fixture(&ctx, container, 6);
    advance_live(&variant, &ctx, &mut refreshed, 2);
    assert_eq!(variant.segments().first_segment(), 1);
    let from = VariantIndex::new(0);
    let to = VariantIndex::new(1);
    let abr = AbrState::new(AbrMode::Auto(Some(from)));
    abr.request_target(to, AbrReason::ManualOverride);
    let claim = abr.claim_pending_decision(from).expect("switch claim");
    let transition = VariantTransition::new(VariantTransitionId::new(claim.ticket()), from, to);
    let input = match container {
        ContainerFormat::Fmp4 => ReaderInput::InitOnly,
        _ => ReaderInput::Incremental,
    };
    let ahead = NonZeroU64::new(64).expect("read ahead");
    let profile = ReaderProfile::new(input, ReaderWarmup::None, ahead);
    let session = HlsSession::incoming(
        CancelToken::never(),
        profile,
        ctx.signal.clone(),
        transition,
        Arc::clone(&variant),
        Duration::from_secs(6),
    )
    .expect("incoming live variant");
    let header = variant.header_byte_range().expect("retained header");
    assert_eq!(session.position(), header.start);
    if container == ContainerFormat::Fmp4 {
        assert_eq!(header, 0..64);
        assert_eq!(variant.init_descriptor_at(0), Some(header));
        assert_eq!(variant.demand_segment_at_offset(0), Some(1));
    } else {
        assert_eq!(header, 32..64);
        assert_matches!(
            session.wait_range(header.start..header.start + 8, Some(Duration::ZERO), None),
            Err(StreamError::Source(SourceError::WaitBudgetExceeded))
        );
        let commands = session.dispatch_constructing(&ctx, 1);
        assert_eq!(commands.len(), 1);
        let catalogue = variant.segments();
        let first = catalogue.segment(1).expect("first retained segment");
        assert!(first.state().is_downloading());
        drop(commands);
        write_seg_bytes(&variant, &ctx, 1, 32);
        settle_seg(&variant, &ctx, 1, 32);
        assert_matches!(
            variant.poll_range(session.position()..session.position() + 8),
            Ok(WaitOutcome::Ready)
        );
        assert_matches!(
            variant.read_at(session.position(), &mut [0; 8]),
            Ok(ReadOutcome::Bytes(_))
        );
    }
    assert_eq!(variant.seek_readahead_start_segment(1), 1);
    let target = Duration::from_secs(2);
    variant.prepare_seek_time_anchor(target).expect("seek");
    let max_bytes = NonZeroU64::new(1024).expect("warmup");
    let behind = ReaderWarmup::ReadBehind { max_bytes };
    let warmup = ReaderProfile::new(ReaderInput::Incremental, behind, ahead);
    variant.prepare_reader(warmup, target).expect("warmup");
    variant.rebuild_with_decoder_probe(&ctx, 1);
    assert!(queue_seg_indices(&variant).iter().all(|index| *index >= 1));
}

#[kithara::test(tokio)]
#[case::grow(128)]
#[case::shrink(32)]
async fn init_resolution_after_retirement_keeps_media_outside_the_header(
    #[case] resolved_init: u64,
) {
    let ctx = test_ctx(4);
    let (variant, mut refreshed) = live_fixture(&ctx, ContainerFormat::Fmp4, 3);
    advance_live(&variant, &ctx, &mut refreshed, 2);
    assert_eq!(variant.segments().first_segment(), 1);
    assert_eq!(variant.segment_byte_offset(1), Some(96));
    assert!(variant.segment_contains(1, 0..8));
    settle_init(&variant, &ctx, resolved_init);
    let media_start = variant.segment_byte_offset(1).expect("retained media");
    assert_eq!(media_start, resolved_init + 32);
    assert!(media_start >= variant.init_byte_range().end);
    let mut bytes = [0; 8];
    assert_matches!(
        variant.read_at(media_start, &mut bytes),
        Ok(ReadOutcome::Bytes(_))
    );
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[kithara::test(tokio)]
#[case::repeated_uri(false)]
#[case::shared_resource_ranges(true)]
async fn live_refresh_matches_segment_identity(#[case] ranged: bool) {
    let ctx = test_ctx(4);
    let mut before = live_manifest(2, 3, false);
    let mut after = live_manifest(2, 5, false);
    for playlist in [&mut before, &mut after] {
        for segment in &mut playlist.segments {
            segment.uri = if ranged || segment.sequence % 2 == 0 {
                "shared.aac".into()
            } else {
                format!("s{}.aac", segment.sequence)
            };
            segment.byte_range =
                ranged.then_some(segment.sequence * 32..segment.sequence * 32 + 32);
        }
    }
    let variant = build_live_variant(&ctx, &live_master(), &before);
    refresh_live(&variant, &ctx, &after, 1);
    assert_eq!(variant.segment_end(), 5);
    assert_eq!(variant.duration_if_complete(), None);
}

#[kithara::test(tokio)]
async fn byte_map_distinguishes_publication_from_absence() {
    let ctx = test_ctx(2);
    let variant = make_var(0, 64, &[32], &ctx);
    variant.layout.with_metadata_update(|| {
        assert!(variant.poll_segment_at_byte(64).is_pending());
        assert!(variant.poll_segment_at_time(Duration::ZERO).is_pending());
    });
    assert_matches!(
        variant.poll_segment_at_byte(0),
        std::task::Poll::Ready(None)
    );
    assert!(variant.segment_at_byte(64).is_some());
}

#[kithara::test(tokio)]
async fn landed_reader_seek_keeps_metadata_across_publication() {
    use kithara_stream::{PrerollHint, ReaderEventSink, ReaderSeekSignal};

    use crate::event::HlsEvents;

    let ctx = test_ctx(2);
    let variant = make_var(0, 64, &[32], &ctx);
    variant.set_seek_alias(953_288, 0);
    let session = Arc::new(active_session(&variant, &ctx, 0));
    let mut events = ctx.bus.subscribe();
    let mut sink = crate::reader::HlsReaderEventSink::for_session(
        Arc::new(HlsEvents::new(ctx.bus.clone(), 8)),
        session,
    );
    assert!(variant.segment_at_byte(953_289).is_some());
    variant.layout.with_metadata_update(|| {
        assert!(variant.poll_segment_at_byte(953_289).is_pending());
        sink.on_seek(ReaderSeekSignal::Landed {
            landed_byte: Some(953_289),
            preroll: PrerollHint::NotNeeded,
        });
    });
    sink.flush();
    assert_matches!(
        events.try_recv().expect("landed seek").event,
        HlsEvent::ReaderSeek {
            variant: Some(0),
            segment_index: Some(0),
            byte_in_segment: Some(1),
            from_offset: 0,
            to_offset: 953_289,
        }
    );
}
