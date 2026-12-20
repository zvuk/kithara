use kithara::{
    abr::{AbrEvent, AbrMode},
    events::EventReceiver,
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
    },
};
use kithara_audio::{AudioEvent, DecoderEvent};
use kithara_hls::{DrmEvent, HlsEvent};

use super::pump::spawn_event_pump;
use crate::{
    consts,
    core::event_set::ItemBusEvent,
    item::{ItemView, deliver_event, native::settle_metadata, settle_failed},
    observer::ItemObserver,
    types::{FfiError, FfiItemEvent, FfiVariant},
};

/// Per-item state the event task owns: where events go, the item view they
/// settle, and what the bus has reported so far.
pub(crate) struct ItemTracker {
    duration_seconds: Option<f64>,
    observer: Arc<dyn ItemObserver>,
    state: Arc<Mutex<ItemView>>,
    variants: Vec<FfiVariant>,
}

impl ItemTracker {
    /// Milliseconds per second.
    const MS_PER_SECOND: f64 = 1000.0;

    /// 2^32 for splitting u64 into two u32 halves for lossless f64 conversion.
    const U32_MAX_PLUS_ONE: f64 = 4_294_967_296.0;

    /// Bit shift width for extracting the high 32 bits of a u64.
    const U64_HIGH_SHIFT: u32 = 32;

    pub(crate) fn new(observer: Arc<dyn ItemObserver>, state: Arc<Mutex<ItemView>>) -> Self {
        Self {
            duration_seconds: None,
            observer,
            state,
            variants: Vec::new(),
        }
    }

    /// Same contract as `AudioPlayerItem::deliver`: state settles before
    /// observers see the event.
    fn deliver(&self, event: FfiItemEvent) {
        deliver_event(&self.state, self.observer.as_ref(), event);
    }

    fn dispatch(&mut self, event: &ItemBusEvent) {
        if let ItemBusEvent::Hls(HlsEvent::PlaylistsLoaded {
            duration,
            has_protected_content,
            is_live,
        }) = event
        {
            let duration_seconds = duration.map(|d| d.as_secs_f64());
            settle_metadata(
                self.state.lock(),
                self.observer.as_ref(),
                &kithara::play::ResourceMetadata::builder()
                    .maybe_duration(*duration)
                    .has_protected_content(*has_protected_content)
                    .is_live(*is_live)
                    .metadata(kithara::decode::TrackMetadata::default())
                    .build(),
            );
            if let Some(seconds) = duration_seconds {
                self.duration_seconds = Some(seconds);
            }
            return;
        }

        if matches!(event, ItemBusEvent::Drm(DrmEvent::KeyAcquired { .. })) {
            self.state.lock().mark_protected_content();
        }

        if let Some(duration) = Self::duration_from_event(event)
            && self.duration_seconds.is_none_or(|current| {
                (current - duration).abs() > consts::DURATION_UPDATE_THRESHOLD
            })
        {
            self.duration_seconds = Some(duration);
            self.deliver(FfiItemEvent::DurationChanged { seconds: duration });
        }

        self.dispatch_variant_events(event);

        if let Ok(event) = FfiItemEvent::try_from(event) {
            self.deliver(event);
        }

        if let Ok(FfiError::ItemFailed { failure }) = FfiError::try_from(event) {
            settle_failed(&self.state, self.observer.as_ref(), failure);
        }
    }

    fn dispatch_variant_events(&mut self, event: &ItemBusEvent) {
        let observer = &self.observer;
        let variants = &mut self.variants;
        match event {
            ItemBusEvent::Abr(AbrEvent::VariantsRegistered {
                variants: v,
                initial,
            }) => {
                let ffi_variants: Vec<FfiVariant> = v
                    .iter()
                    .filter_map(|vi| {
                        let Ok(index) = u32::try_from(vi.variant_index.get()) else {
                            tracing::error!(
                                idx = vi.variant_index.get(),
                                "BUG: HLS variant index exceeds u32::MAX, dropped from FFI list"
                            );
                            return None;
                        };
                        Some(FfiVariant {
                            index,
                            bandwidth_bps: vi.bandwidth_bps.unwrap_or(0),
                            name: vi.name.clone(),
                        })
                    })
                    .collect();
                variants.clone_from(&ffi_variants);
                observer.on_event(FfiItemEvent::VariantsDiscovered {
                    variants: ffi_variants,
                });
                let Ok(initial_u32) = u32::try_from(initial.get()) else {
                    tracing::error!(
                        idx = initial.get(),
                        "BUG: initial HLS variant index exceeds u32::MAX, skipping initial VariantApplied"
                    );
                    return;
                };
                if let Some(initial) = variants.iter().find(|v| v.index == initial_u32) {
                    observer.on_event(FfiItemEvent::VariantApplied {
                        variant: initial.clone(),
                    });
                }
            }
            ItemBusEvent::Abr(AbrEvent::ModeChanged {
                mode: AbrMode::Manual(idx),
            }) => {
                let Ok(idx_u32) = u32::try_from(idx.get()) else {
                    tracing::error!(
                        idx = idx.get(),
                        "BUG: manual variant index exceeds u32::MAX, skipping VariantSelected"
                    );
                    return;
                };
                let variant = variants
                    .iter()
                    .find(|v| v.index == idx_u32)
                    .cloned()
                    .unwrap_or(FfiVariant {
                        index: idx_u32,
                        bandwidth_bps: 0,
                        name: None,
                    });
                observer.on_event(FfiItemEvent::VariantSelected { variant });
            }
            ItemBusEvent::Abr(AbrEvent::VariantApplied { to, .. }) => {
                let Ok(idx_u32) = u32::try_from(to.get()) else {
                    tracing::error!(
                        idx = to.get(),
                        "BUG: applied variant index exceeds u32::MAX, skipping VariantApplied"
                    );
                    return;
                };
                let variant = variants
                    .iter()
                    .find(|v| v.index == idx_u32)
                    .cloned()
                    .unwrap_or(FfiVariant {
                        index: idx_u32,
                        bandwidth_bps: 0,
                        name: None,
                    });
                observer.on_event(FfiItemEvent::VariantApplied { variant });
            }
            _ => {}
        }
    }

    fn duration_from_event(event: &ItemBusEvent) -> Option<f64> {
        match event {
            ItemBusEvent::Audio(AudioEvent::PlaybackProgress {
                total_ms: Some(total_ms),
                ..
            }) => Some(Self::u64_to_f64(*total_ms)? / Self::MS_PER_SECOND),
            ItemBusEvent::Decoder(DecoderEvent::DecoderChanged {
                duration: Some(duration),
                ..
            }) => Some(duration.as_secs_f64()),
            _ => None,
        }
    }

    fn u64_to_f64(value: u64) -> Option<f64> {
        let hi = u32::try_from(value >> Self::U64_HIGH_SHIFT).ok()?;
        let lo = u32::try_from(value & u64::from(u32::MAX)).ok()?;
        Some(f64::from(hi).mul_add(Self::U32_MAX_PLUS_ONE, f64::from(lo)))
    }
}

pub(crate) struct ItemEventBridge {
    cancel: CancelToken,
}

impl ItemEventBridge {
    /// Spawn a task that translates resource events into item callbacks
    /// and refreshes the shared [`ItemView`] cache backing the item's
    /// synchronous getters (`duration_sec`, `is_live_stream`, ...).
    pub(crate) fn spawn(
        rx: EventReceiver<ItemBusEvent>,
        mut tracker: ItemTracker,
        cancel: CancelToken,
    ) -> Self {
        spawn_event_pump(rx, cancel.clone(), move |event| tracker.dispatch(event));
        Self { cancel }
    }
}

impl Drop for ItemEventBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use kithara::{
        abr::{AbrEvent, AbrMode, AbrReason, VariantDuration, VariantIndex, VariantInfo},
        events::{EventBus, EventReceiver},
        net::NetError,
        platform::{
            CancelToken,
            sync::{Arc, Mutex},
            time::Duration,
        },
    };
    use kithara_audio::{AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent};
    use kithara_file::{FileError, FileEvent, FileIoError};
    use kithara_hls::{DrmEvent, HlsEvent, KeySource};

    use super::{ItemEventBridge, ItemTracker};
    use crate::{
        core::event_set::ItemBusEvent,
        item::{AudioPlayerItem, ItemView},
        native::bridge::tests::PumpLog,
        observer::ItemObserver,
        types::{FfiError, FfiItemConfig, FfiItemEvent, FfiSourceFailureKind, FfiVariant},
    };

    #[derive(Default)]
    struct CollectingItemObserver {
        events: Mutex<Vec<FfiItemEvent>>,
    }

    impl CollectingItemObserver {
        fn take_events(&self) -> Vec<FfiItemEvent> {
            std::mem::take(&mut *self.events.lock())
        }
    }

    impl ItemObserver for CollectingItemObserver {
        fn on_event(&self, event: FfiItemEvent) {
            self.events.lock().push(event);
        }
    }

    fn item_state() -> Arc<Mutex<ItemView>> {
        Arc::clone(
            &AudioPlayerItem::new(FfiItemConfig {
                beat_grid: None,
                abr_mode: None,
                audio_id: None,
                headers: None,
                uuid_i64: None,
                url: "https://example.com/quiet-intro.flac".to_string(),
                is_live_stream: false,
                preferred_peak_bitrate: 0.0,
                preferred_peak_bitrate_expensive: 0.0,
            })
            .state,
        )
    }

    fn dispatch_file_error(observer: &Arc<dyn ItemObserver>, state: &Arc<Mutex<ItemView>>) {
        ItemTracker::new(Arc::clone(observer), Arc::clone(state)).dispatch(&ItemBusEvent::File(
            FileEvent::Error {
                error: FileError::Io("boom".into()),
            },
        ));
    }

    fn variant(index: usize, bandwidth_bps: Option<u64>, name: Option<&str>) -> VariantInfo {
        VariantInfo {
            bandwidth_bps,
            codecs: None,
            container: None,
            name: name.map(str::to_owned),
            duration: VariantDuration::Unknown,
            variant_index: VariantIndex::new(index),
        }
    }

    fn dispatch_variant(
        observer: &Arc<dyn ItemObserver>,
        event: AbrEvent,
        variants: &mut Vec<FfiVariant>,
    ) {
        let mut tracker = ItemTracker::new(Arc::clone(observer), item_state());
        tracker.variants = std::mem::take(variants);
        tracker.dispatch_variant_events(&ItemBusEvent::Abr(event));
        *variants = tracker.variants;
    }

    #[kithara::test]
    fn file_error_maps_to_item_failed() {
        let event = ItemBusEvent::File(FileEvent::Error {
            error: FileError::Io("boom".into()),
        });
        let error = FfiError::try_from(&event).ok();
        assert!(matches!(
            error,
            Some(FfiError::ItemFailed { failure })
                if failure.kind == FfiSourceFailureKind::Other
                    && failure.detail == "io: boom"
        ));
    }

    /// A refused file fetch reaches FFI classified with `Retry-After` intact.
    /// The first settlement sets and keeps the typed kind.
    #[kithara::test]
    #[case::auth_expired(401, None, FfiSourceFailureKind::AuthExpired)]
    #[case::rate_limited(
        429,
        Some(30),
        FfiSourceFailureKind::RateLimited {
            retry_after_secs: Some(30)
        }
    )]
    fn a_refused_file_fetch_classifies_at_the_ffi_seam(
        #[case] status: u16,
        #[case] retry_after_secs: Option<u64>,
        #[case] expected: FfiSourceFailureKind,
    ) {
        let refusal = NetError::Status {
            status: std::num::NonZeroU16::new(status).expect("BUG: hard-coded status is non-zero"),
            url: None,
            body: Some("server rejected request".to_owned()),
            retry_after_secs,
        };
        let reason = refusal.to_string();
        let event = ItemBusEvent::File(FileEvent::Error {
            error: FileError::Io(FileIoError::net(reason.clone(), refusal)),
        });

        let error = FfiError::try_from(&event).ok();
        assert!(
            matches!(
                error,
                Some(FfiError::ItemFailed { failure })
                    if failure.kind == expected && failure.detail == format!("io: {reason}")
            ),
            "the item must report {expected:?} with the fetch reason"
        );
    }

    /// A 401/429 file refusal settles through the real fetch and bridge path.
    /// Item state classifies from the typed cause and keeps `Retry-After`.
    ///
    /// A decoy track takes automatic first-track attachment. Rate-limited
    /// wanted tracks retry instead of settling, so only an unwanted track
    /// settles the failure.
    #[cfg(all(
        not(target_arch = "wasm32"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    #[kithara::test(tokio, timeout(Long))]
    #[case::auth_expired(401, None, FfiSourceFailureKind::AuthExpired)]
    #[case::rate_limited(
        429,
        Some(30),
        FfiSourceFailureKind::RateLimited {
            retry_after_secs: Some(30)
        }
    )]
    async fn a_refused_hermetic_file_fetch_settles_the_item_classified(
        #[case] status: u16,
        #[case] retry_after_secs: Option<u64>,
        #[case] expected: FfiSourceFailureKind,
    ) {
        use axum::{
            Router,
            http::{StatusCode, header},
            response::IntoResponse,
            routing::get,
        };
        use kithara::{
            assets::{AssetStore, StorageBackend},
            download::{Downloader, DownloaderConfig},
            host::HostConfig,
            net::{HttpClient, NetOptions, RetryPolicy},
            platform::tokio::runtime::Handle,
            play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourcePrep, ResourceSrc},
            queue::{Queue, QueueConfig, QueueEvent, TrackSource, TrackStatus},
        };
        use kithara_integration_tests::{
            TestServerHelper,
            bufpool_ext::{TestPools, pools},
            offline::{OfflineQueue, QueueTicker, RENDER_PACE},
        };

        use crate::types::FfiSourceFailure;

        let server = TestServerHelper::new().await;
        let routes = Router::new().route(
            "/refused",
            get(move || async move {
                let mut response = (
                    StatusCode::from_u16(status).expect("BUG: hard-coded status is a valid code"),
                    "server rejected request",
                )
                    .into_response();
                if let Some(secs) = retry_after_secs {
                    response.headers_mut().insert(
                        header::RETRY_AFTER,
                        header::HeaderValue::from_str(&secs.to_string())
                            .expect("BUG: numeric hint is a valid header"),
                    );
                }
                response
            }),
        );
        let downloader = Downloader::new(
            DownloaderConfig::for_client(HttpClient::new_with_transport(
                NetOptions::builder()
                    .retry_policy(
                        RetryPolicy::builder()
                            .max_retries(0)
                            .base_delay(Duration::from_millis(1))
                            .max_delay(Duration::from_millis(5))
                            .build(),
                    )
                    .build(),
                server.modeled_transport(routes),
                CancelToken::never(),
            ))
            .runtime(Handle::current())
            .build(),
        );
        let url = server
            .base_url()
            .join("refused")
            .expect("join the refused route");

        // The real load: the file fetch runs through the downloader and the
        // loader settles the track with its classified failure.
        let region = pools();
        let bus = EventBus::new(64);
        // Subscribe before the load: the bus broadcasts without replay.
        let mut file_events = bus.subscribe::<FileEvent>();
        let store = AssetStore::builder(region.clone())
            .backend(StorageBackend::Memory)
            .build();
        let source: TrackSource<TestPools> = TrackSource::Config(Box::new(
            ResourceConfig::for_src(ResourceSrc::Url(url.clone()))
                .store(store.clone())
                .downloader(downloader.clone())
                .events(bus.clone())
                .build(),
        ));
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(
                PlayWorkerConfig::builder(region.clone()).build(),
            ))
            .build();
        let queue = Queue::new(
            QueueConfig::builder()
                .maybe_downloader(Some(downloader))
                .prep(prep)
                .store(
                    AssetStore::builder(region.clone())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build(),
        );
        let queue = OfflineQueue::paced(HostConfig::offline(region).build(), queue, RENDER_PACE)
            .await
            .expect("offline queue");
        let ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(10));
        let mut queue_events = queue.subscribe::<QueueEvent>();
        // The queue auto-attaches the first appended track, and a wanted
        // track refused on a cause a later ask can answer is re-asked
        // instead of settled - a rate limit is exactly such a cause. A decoy
        // takes the attachment so the refused load settles the way the
        // queue's own background-open contract test pins it.
        let decoy = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096()
            .path()
            .expect("WAV fixture");
        let decoy_source: TrackSource<TestPools> = TrackSource::Config(Box::new(
            ResourceConfig::for_src(ResourceSrc::Path(decoy))
                .store(store.clone())
                .build(),
        ));
        let _decoy = queue
            .run(move |q| q.append(decoy_source))
            .await
            .expect("append the decoy track");
        let id = queue
            .run(move |q| q.append(source))
            .await
            .expect("append the refused source");
        let status = loop {
            let envelope = queue_events.recv().await.expect("queue stays open");
            if let QueueEvent::TrackStatusChanged {
                id: changed,
                status,
            } = envelope.event
                && changed == id
                && matches!(status, TrackStatus::Failed(_) | TrackStatus::Loaded)
            {
                break status;
            }
        };
        drop(ticker);
        let TrackStatus::Failed(failure) = status else {
            panic!("a refused fetch must settle the track failed");
        };
        assert_eq!(
            FfiSourceFailureKind::from(failure.kind),
            expected,
            "the loader must classify the real fetch: {failure:?}"
        );

        // The real file error, as the fetch published it. The queue's settle
        // and the file bus carry the same failure on different tasks, so wait
        // for the publication instead of assuming its order.
        let error = loop {
            let envelope = file_events.recv().await.expect("the file bus stays open");
            if let FileEvent::Error { error } = envelope.event {
                break error;
            }
        };

        // The real item boundary: the bridge dispatch settles the item.
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(url.as_str()));
        let observer = Arc::new(CollectingItemObserver::default());
        let mut tracker = ItemTracker::new(
            Arc::clone(&observer) as Arc<dyn ItemObserver>,
            Arc::clone(&item.state),
        );
        tracker.dispatch(&ItemBusEvent::File(FileEvent::Error {
            error: error.clone(),
        }));

        let settled = item.state().failure;
        assert!(
            matches!(&settled, Some(FfiSourceFailure { kind, .. }) if *kind == expected),
            "the first FFI failure must classify: {settled:?}"
        );
        let events = observer.take_events();
        assert!(
            matches!(events.as_slice(), [
                FfiItemEvent::StatusChanged { .. },
                FfiItemEvent::Error { failure },
            ] if failure.kind == expected),
            "the item must announce its classified failure once: {events:?}"
        );
        let settled_hint = match &settled {
            Some(FfiSourceFailure {
                kind: FfiSourceFailureKind::RateLimited { retry_after_secs },
                ..
            }) => *retry_after_secs,
            _ => None,
        };
        assert_eq!(
            settled_hint, retry_after_secs,
            "the Retry-After hint must survive the real fetch into the kind"
        );

        // First settlement owns the pair and the retained state.
        tracker.dispatch(&ItemBusEvent::File(FileEvent::Error { error }));
        assert!(
            observer.take_events().is_empty(),
            "a settled item must not report its failure twice"
        );
        assert_eq!(
            item.state().failure,
            settled,
            "the item state must retain its first failure"
        );
    }

    /// The queue settles a failed track too, and reaches the same observer.
    /// Whichever source gets there first owns the pair; a protocol error
    /// arriving after it must not repeat what the item already reported.
    #[kithara::test]
    fn a_protocol_error_after_settlement_does_not_repeat_the_pair() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let state = item_state();
        assert!(
            state.lock().mark_failed(crate::types::FfiSourceFailure {
                kind: FfiSourceFailureKind::Other,
                detail: "test failure".to_owned(),
            }),
            "the item settles first"
        );

        dispatch_file_error(&observer, &state);

        assert!(
            observer_impl.take_events().is_empty(),
            "a settled item must report its terminal pair once"
        );
    }

    /// The synchronous `duration_sec` getter is what a client progress bar
    /// reads; it must follow the duration that committed playback reports.
    #[kithara::test]
    fn playback_progress_total_settles_the_item_duration() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let item = AudioPlayerItem::new(FfiItemConfig {
            beat_grid: None,
            abr_mode: None,
            audio_id: None,
            headers: None,
            uuid_i64: None,
            url: "https://example.com/track.mp3".to_string(),
            is_live_stream: false,
            preferred_peak_bitrate: 0.0,
            preferred_peak_bitrate_expensive: 0.0,
        });
        assert!(item.state.lock().mark_ready(), "the item becomes playable");
        let mut tracker = ItemTracker::new(observer, Arc::clone(&item.state));

        tracker.dispatch(&ItemBusEvent::Audio(AudioEvent::PlaybackProgress {
            position_ms: 1_161,
            total_ms: Some(102_817),
            buffered_ms: Some(30_000),
        }));

        assert!((item.duration_sec() - 102.817).abs() < 1e-9);
        assert!(observer_impl.take_events().iter().any(|event| matches!(
            event,
            FfiItemEvent::DurationChanged { seconds } if (seconds - 102.817).abs() < 1e-9
        )));
    }

    #[kithara::test]
    fn a_protocol_error_on_a_live_item_emits_the_pair() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let state = item_state();

        dispatch_file_error(&observer, &state);

        assert_eq!(observer_impl.take_events().len(), 2);
    }

    #[kithara::test]
    fn registered_variants_preserve_metadata_and_apply_initial() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let mut variants = Vec::new();

        dispatch_variant(
            &observer,
            AbrEvent::VariantsRegistered {
                variants: vec![
                    variant(0, Some(128_000), Some("low")),
                    variant(1, None, Some("high")),
                ],
                initial: VariantIndex::new(1),
            },
            &mut variants,
        );

        assert_eq!(variants.len(), 2);
        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [
                FfiItemEvent::VariantsDiscovered { variants },
                FfiItemEvent::VariantApplied { variant },
            ] if variants.len() == 2
                && variants[0].index == 0
                && variants[0].bandwidth_bps == 128_000
                && variants[0].name.as_deref() == Some("low")
                && variants[1].index == 1
                && variants[1].bandwidth_bps == 0
                && variants[1].name.as_deref() == Some("high")
                && variant.index == 1
                && variant.name.as_deref() == Some("high")
        ));

        dispatch_variant(
            &observer,
            AbrEvent::VariantsRegistered {
                variants: Vec::new(),
                initial: VariantIndex::new(9),
            },
            &mut variants,
        );
        assert!(variants.is_empty());
        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [FfiItemEvent::VariantsDiscovered { variants }] if variants.is_empty()
        ));
    }

    #[kithara::test]
    fn selected_and_applied_variants_use_known_metadata_or_fallback() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let mut variants = vec![FfiVariant {
            index: 1,
            bandwidth_bps: 256_000,
            name: Some("known".into()),
        }];

        for event in [
            AbrEvent::ModeChanged {
                mode: AbrMode::Manual(VariantIndex::new(1)),
            },
            AbrEvent::ModeChanged {
                mode: AbrMode::Manual(VariantIndex::new(2)),
            },
            AbrEvent::VariantApplied {
                from: VariantIndex::new(0),
                to: VariantIndex::new(1),
                reason: AbrReason::ManualOverride,
            },
            AbrEvent::VariantApplied {
                from: VariantIndex::new(1),
                to: VariantIndex::new(3),
                reason: AbrReason::UpSwitch,
            },
            AbrEvent::ModeChanged {
                mode: AbrMode::Auto(None),
            },
        ] {
            dispatch_variant(&observer, event, &mut variants);
        }

        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [
                FfiItemEvent::VariantSelected { variant: selected_known },
                FfiItemEvent::VariantSelected { variant: selected_fallback },
                FfiItemEvent::VariantApplied { variant: applied_known },
                FfiItemEvent::VariantApplied { variant: applied_fallback },
            ] if selected_known.index == 1
                && selected_known.bandwidth_bps == 256_000
                && selected_known.name.as_deref() == Some("known")
                && selected_fallback.index == 2
                && selected_fallback.bandwidth_bps == 0
                && selected_fallback.name.is_none()
                && applied_known.index == 1
                && applied_known.bandwidth_bps == 256_000
                && applied_known.name.as_deref() == Some("known")
                && applied_fallback.index == 3
                && applied_fallback.bandwidth_bps == 0
                && applied_fallback.name.is_none()
        ));
    }

    #[cfg(target_pointer_width = "64")]
    #[kithara::test]
    fn overflowing_variant_indices_are_filtered_or_skipped() {
        let overflow = usize::try_from(u64::from(u32::MAX) + 1)
            .expect("64-bit hosts can represent indices above u32::MAX");
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let mut variants = Vec::new();

        dispatch_variant(
            &observer,
            AbrEvent::VariantsRegistered {
                variants: vec![
                    variant(0, Some(128_000), Some("valid")),
                    variant(overflow, None, None),
                ],
                initial: VariantIndex::new(overflow),
            },
            &mut variants,
        );
        dispatch_variant(
            &observer,
            AbrEvent::ModeChanged {
                mode: AbrMode::Manual(VariantIndex::new(overflow)),
            },
            &mut variants,
        );
        dispatch_variant(
            &observer,
            AbrEvent::VariantApplied {
                from: VariantIndex::new(0),
                to: VariantIndex::new(overflow),
                reason: AbrReason::UpSwitch,
            },
            &mut variants,
        );

        assert_eq!(variants.len(), 1);
        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [FfiItemEvent::VariantsDiscovered { variants }]
                if variants.len() == 1 && variants[0].index == 0
        ));
    }

    /// Owned by the pump task alone, so its drop is that task's end.
    struct LoggedItemObserver(Arc<PumpLog<FfiItemEvent>>);

    impl ItemObserver for LoggedItemObserver {
        fn on_event(&self, event: FfiItemEvent) {
            self.0.record(event);
        }
    }

    impl Drop for LoggedItemObserver {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// One item-bus event the tracker forwards as a single observer event,
    /// carrying its own identity in the applied variant index.
    fn applied_variant(index: usize) -> ItemBusEvent {
        ItemBusEvent::Abr(AbrEvent::VariantApplied {
            from: VariantIndex::new(0),
            to: VariantIndex::new(index),
            reason: AbrReason::UpSwitch,
        })
    }

    /// Spawn the real item bridge on `rx`, with a tracker of its own whose
    /// observer records into `log` and reports the pump's end.
    fn pump_item(
        rx: EventReceiver<ItemBusEvent>,
        log: &Arc<PumpLog<FfiItemEvent>>,
        cancel: CancelToken,
    ) -> ItemEventBridge {
        let observer: Arc<dyn ItemObserver> = Arc::new(LoggedItemObserver(Arc::clone(log)));
        ItemEventBridge::spawn(rx, ItemTracker::new(observer, item_state()), cancel)
    }

    fn applied_indices(log: &PumpLog<FfiItemEvent>) -> Vec<u32> {
        log.take_events()
            .into_iter()
            .filter_map(|event| match event {
                FfiItemEvent::VariantApplied { variant } => Some(variant.index),
                _ => None,
            })
            .collect()
    }

    /// The item pump forwards every envelope to the tracker in order.
    /// Each member channel reaches the observer as sent.
    #[kithara::test]
    fn the_item_pump_dispatches_in_publication_order() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        let bridge = pump_item(bus.subscribe(), &log, CancelToken::root());

        for index in 0..3 {
            bus.publish(applied_variant(index));
        }
        log.wait_for_events(3);

        assert_eq!(applied_indices(&log), [0, 1, 2]);
        drop(bridge);
    }

    /// A burst past item bus capacity drops oldest envelopes. The pump
    /// continues past the lag gap and delivers kept envelopes in order.
    #[kithara::test]
    fn a_lagged_item_bus_still_reaches_the_retained_events() {
        const CAPACITY: usize = 2;

        let bus = EventBus::new(CAPACITY);
        let rx = bus.subscribe::<ItemBusEvent>();
        let log = Arc::new(PumpLog::default());
        for index in 0..=CAPACITY {
            bus.publish(applied_variant(index));
        }
        let bridge = pump_item(rx, &log, CancelToken::root());
        log.wait_for_events(2);

        assert_eq!(applied_indices(&log), [1, 2]);
        drop(bridge);
    }

    /// Cancelling the token ends the item pump: it releases the tracker, and
    /// nothing published afterwards reaches the observer.
    #[kithara::test]
    fn a_cancelled_item_pump_stops_dispatching() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        let cancel = CancelToken::root();
        let bridge = pump_item(bus.subscribe(), &log, cancel.clone());
        bus.publish(applied_variant(1));
        log.wait_for_events(1);

        cancel.cancel();
        log.wait_for_release();

        bus.publish(applied_variant(2));
        assert_eq!(applied_indices(&log), [1]);
        drop(bridge);
    }

    /// A closed item bus ends the pump and releases its tracker.
    #[kithara::test]
    fn a_closed_item_bus_ends_the_pump() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        let bridge = pump_item(bus.subscribe(), &log, CancelToken::root());

        drop(bus);

        log.wait_for_release();
        assert!(log.take_events().is_empty());
        drop(bridge);
    }

    struct CaptureLoadCallback {
        result: Mutex<Option<crate::types::FfiItemLoadResult>>,
    }

    impl CaptureLoadCallback {
        fn new() -> Self {
            Self {
                result: Mutex::new(None),
            }
        }

        fn take(&self) -> Option<crate::types::FfiItemLoadResult> {
            self.result.lock().take()
        }
    }

    impl crate::observer::ItemLoadCallback for CaptureLoadCallback {
        fn on_complete(&self, result: crate::types::FfiItemLoadResult) {
            *self.result.lock() = Some(result);
        }
    }

    #[kithara::test]
    fn playlists_loaded_settles_duration_protected_content_and_wakes_waiters() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let state = item_state();
        let waiter = Arc::new(CaptureLoadCallback::new());
        state
            .lock()
            .push_waiter(Arc::clone(&waiter) as Arc<dyn crate::observer::ItemLoadCallback>);

        ItemTracker::new(Arc::clone(&observer), Arc::clone(&state)).dispatch(&ItemBusEvent::Hls(
            HlsEvent::PlaylistsLoaded {
                duration: Some(Duration::from_secs(90)),
                has_protected_content: true,
                is_live: false,
            },
        ));

        assert_eq!(state.lock().duration(), Some(90.0));
        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [FfiItemEvent::DurationChanged { seconds }] if (*seconds - 90.0).abs() < f64::EPSILON
        ));
        let result = waiter.take().expect("PlaylistsLoaded wakes load() waiters");
        assert!(result.is_playable);
        assert!(result.has_protected_content);
    }

    #[kithara::test]
    fn playlists_loaded_preserves_already_resolved_track_tags() {
        let item = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.com/live.m3u8"));
        let state = Arc::clone(&item.state);
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let tags = crate::types::FfiTrackMetadata::from(&kithara::decode::TrackMetadata {
            title: Some("Resolved title".into()),
            artist: Some("Artist".into()),
            ..Default::default()
        });
        state.lock().absorb(&FfiItemEvent::TrackMetadataChanged {
            metadata: tags.clone(),
        });
        ItemTracker::new(observer, state).dispatch(&ItemBusEvent::Hls(HlsEvent::PlaylistsLoaded {
            duration: Some(Duration::from_secs(90)),
            has_protected_content: false,
            is_live: true,
        }));
        assert_eq!(item.state().metadata, tags);
        assert_eq!(item.state().duration_seconds, Some(90.0));
        assert!(
            !observer_impl
                .take_events()
                .iter()
                .any(|event| matches!(event, FfiItemEvent::TrackMetadataChanged { .. }))
        );
    }

    #[kithara::test]
    fn decoder_changed_updates_duration_and_wakes_waiters() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let state = item_state();
        let waiter = Arc::new(CaptureLoadCallback::new());
        state
            .lock()
            .push_waiter(Arc::clone(&waiter) as Arc<dyn crate::observer::ItemLoadCallback>);

        ItemTracker::new(Arc::clone(&observer), Arc::clone(&state)).dispatch(
            &ItemBusEvent::Decoder(DecoderEvent::DecoderChanged {
                backend: DecoderBackend::Symphonia,
                codec: None,
                container: None,
                sample_rate: 44_100,
                channels: 2,
                bit_depth: None,
                bitrate: None,
                cause: DecoderChangeCause::Initial,
                variant: None,
                base_offset: 0,
                duration: Some(Duration::from_secs(12)),
                gapless: None,
            }),
        );

        assert_eq!(state.lock().duration(), Some(12.0));
        assert!(
            observer_impl
                .take_events()
                .iter()
                .any(|e| matches!(e, FfiItemEvent::DurationChanged { seconds } if (*seconds - 12.0).abs() < f64::EPSILON))
        );
        let result = waiter
            .take()
            .expect("DecoderChanged with duration wakes load() waiters");
        assert!(result.is_playable);
    }

    #[kithara::test]
    fn drm_key_acquired_marks_protected_content() {
        let observer_impl = Arc::new(CollectingItemObserver::default());
        let observer: Arc<dyn ItemObserver> = observer_impl.clone();
        let state = item_state();

        ItemTracker::new(Arc::clone(&observer), Arc::clone(&state)).dispatch(&ItemBusEvent::Drm(
            DrmEvent::KeyAcquired {
                key_host: Some("keys.example.com".to_owned()),
                source: KeySource::Network,
                bytes: 16,
                latency_ms: Some(4),
            },
        ));

        let result = state.lock().load_result();
        assert!(result.has_protected_content);
    }
}
