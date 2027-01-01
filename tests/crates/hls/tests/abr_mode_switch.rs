#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

use kithara::{
    abr::{AbrEvent, AbrHandle, AbrReason},
    assets::{AssetStore, StorageBackend},
    audio::{
        AudioConfig, AudioControl, AudioEvent, AudioRead, AudioSession, DecoderChangeCause,
        DecoderEvent, ReadOutcome,
    },
    decode::DecoderBackend,
    download::{DownloaderEvent, RequestId, RequestMethod},
    events::{Event, EventBus, EventReceiver, EventRecord, EventTap},
    hls::{AbrMode, Hls, HlsConfig, HlsEvent},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        time::{Duration, Instant, WallInstant},
        tokio::task::{spawn, spawn_blocking},
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    signal::SampleCount,
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream, StreamType},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, SegmentGateHandle, TestServerHelper, auto,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    fixture_protocol::{
        DelayRule, GaplessEncoding, PackagedAudioRequest, PackagedAudioSource,
        PackagedAudioVariantOverride, PackagedSignal,
    },
    hls_fixture::create_test_downloader,
    mixed_codec_ladder,
    mock::{LaneAudio, with_blocking_reads},
    reads::blocking_audio,
    waits::wait_for_event,
};
use kithara_test_fixtures::hls_fixtures::{hls_saw_6, hls_saw_8, hls_saw_15, hls_saw_30};
use kithara_test_utils::{pace, wait_until};
use num_traits::AsPrimitive;
use tracing::info;
use url::Url;

use crate::common::test_defaults::SawWav;

const D: SawWav = SawWav::DEFAULT;
const MANUAL_GATE_SEGMENT: usize = 5;
const RAPID_SEGMENTS: usize = 16;
const RAPID_SEGMENT_FRAMES: u64 = 27_648;
const RAPID_SIBLING: usize = 1;
const RAPID_FLAC: usize = 2;
const RAPID_JOINS: u64 = 2;
const RAPID_WARMUP_SAMPLES: u64 = 8_192;
const RAPID_WALL_BUDGET: Duration = Duration::from_secs(1);
const AAC_ENCODER_DELAY_FRAMES: u64 = 2_112;
const AAC_PACKET_FRAMES: u64 = 1_024;

fn fixture_cache_capacity(fixtures: &[&CreatedHls]) -> NonZeroUsize {
    let resources = fixtures
        .iter()
        .map(|fixture| {
            let spec = fixture.spec();
            // Include an init, a possible muxed tail, and the shared encryption key.
            spec.variant_count
                * (spec.segments_per_variant + 1 + usize::from(spec.packaged_audio.is_some()))
                + usize::from(spec.encryption.is_some())
        })
        .sum();
    NonZeroUsize::new(resources).expect("fixture resources")
}

#[kithara::fixture]
async fn retained_mixed() -> CreatedHls {
    serve(mixed_codec_ladder()).await
}

fn wav_ladder(data: (Vec<u8>, Vec<u8>), bandwidths: Vec<u64>) -> HlsFixtureBuilder {
    let (init, pcm) = data;
    let init = Arc::new(init);
    let pcm = Arc::new(pcm);
    let variant_count = bandwidths.len();
    HlsFixtureBuilder::new()
        .variant_count(variant_count)
        .segments_per_variant(pcm.len() / D.segment_size)
        .segment_size(D.segment_size)
        .segment_duration_secs(D.segment_duration_secs())
        .custom_data_per_variant(vec![pcm; variant_count])
        .init_data_per_variant(vec![init; variant_count])
        .codecs("wav".to_string())
        .variant_bandwidths(bandwidths)
}

async fn serve(ladder: HlsFixtureBuilder) -> CreatedHls {
    TestServerHelper::new()
        .await
        .create_hls(ladder)
        .await
        .expect("create HLS fixture")
}

#[kithara::fixture]
async fn stalled_boundary(hls_saw_30: (Vec<u8>, Vec<u8>)) -> (CreatedHls, SegmentGateHandle) {
    let helper = TestServerHelper::new().await;
    let hls = helper
        .create_hls(wav_ladder(hls_saw_30, vec![1_000_000, 5_000_000]).codecs("wav".to_string()))
        .await
        .expect("create HLS fixture");
    let gate = helper.register_segment_gate(hls.token(), 0, 5);
    (hls, gate)
}

#[kithara::fixture]
async fn shared_tracks(hls_saw_15: (Vec<u8>, Vec<u8>)) -> (CreatedHls, CreatedHls) {
    let (init, pcm) = hls_saw_15;
    let segments = pcm.len() / D.segment_size;
    let init = Arc::new(init);
    let pcm = Arc::new(pcm);
    let ladder = HlsFixtureBuilder::new()
        .variant_count(2)
        .segments_per_variant(segments)
        .segment_size(D.segment_size)
        .segment_duration_secs(D.segment_duration_secs())
        .custom_data_per_variant(vec![Arc::clone(&pcm); 2])
        .init_data_per_variant(vec![Arc::clone(&init); 2])
        .variant_bandwidths(vec![1_000_000, 3_000_000]);
    (serve(ladder.clone()).await, serve(ladder).await)
}

#[kithara::fixture]
async fn manual_ladder(hls_saw_30: (Vec<u8>, Vec<u8>)) -> (CreatedHls, SegmentGateHandle) {
    let helper = TestServerHelper::new().await;
    let hls = helper
        .create_hls(wav_ladder(
            hls_saw_30,
            vec![5_000_000, 1_000_000, 2_000_000],
        ))
        .await
        .expect("create HLS fixture");
    let gate = helper.register_segment_gate(hls.token(), 0, MANUAL_GATE_SEGMENT);
    (hls, gate)
}

#[kithara::fixture]
async fn manual_thirty_gated(hls_saw_30: (Vec<u8>, Vec<u8>)) -> (CreatedHls, SegmentGateHandle) {
    let helper = TestServerHelper::new().await;
    let hls = helper
        .create_hls(wav_ladder(hls_saw_30, vec![5_000_000, 1_000_000]))
        .await
        .expect("create HLS fixture");
    let gate = helper.register_segment_gate(hls.token(), 0, MANUAL_GATE_SEGMENT);
    (hls, gate)
}

#[kithara::fixture]
async fn manual_six(hls_saw_6: (Vec<u8>, Vec<u8>)) -> CreatedHls {
    serve(wav_ladder(hls_saw_6, vec![5_000_000, 1_000_000])).await
}

#[kithara::fixture]
async fn manual_eight(hls_saw_8: (Vec<u8>, Vec<u8>)) -> CreatedHls {
    serve(wav_ladder(hls_saw_8, vec![5_000_000, 1_000_000])).await
}

#[kithara::fixture]
async fn first_boundary(hls_saw_6: (Vec<u8>, Vec<u8>)) -> CreatedHls {
    // This case needs six-second playlist durations to cross the default ABR buffer gate.
    serve(wav_ladder(hls_saw_6, vec![256_000, 512_000, 1_024_000]).segment_duration_secs(6.0)).await
}

fn rapid_switch_ladder() -> HlsFixtureBuilder {
    HlsFixtureBuilder::new()
        .variant_count(3)
        .variant_bandwidths(vec![64_000, 256_000, 768_000])
        .segments_per_variant(RAPID_SEGMENTS)
        .segment_duration_secs(0.5)
        .packaged_audio(PackagedAudioRequest {
            codec: AudioCodec::AacLc,
            gapless_encoding: GaplessEncoding::None,
            bit_rate: Some(64_000),
            encoder_delay: None,
            start_frame: None,
            timescale: Some(44_100),
            trailing_delay: None,
            source: PackagedAudioSource::Signal(PackagedSignal::Sine { freq_hz: 441.0 }),
            variant_overrides: vec![
                PackagedAudioVariantOverride {
                    bit_rate: Some(256_000),
                    variant: RAPID_SIBLING,
                    ..Default::default()
                },
                PackagedAudioVariantOverride {
                    bit_rate: Some(768_000),
                    codec: Some(AudioCodec::Flac),
                    variant: RAPID_FLAC,
                    ..Default::default()
                },
            ],
            channels: 2,
            sample_rate: 44_100,
        })
        .push_delay_rule(DelayRule {
            variant: Some(RAPID_FLAC),
            segment_eq: None,
            segment_gte: None,
            delay_ms: 40,
        })
}

/// Record of a segment-level event.
///
/// Synthesised across `DownloaderEvent` (network fetches) and `HlsEvent`
/// (reader-side reads): `cached = true` means the reader read the
/// segment without a corresponding `RequestCompleted` (cache hit).
#[derive(Clone, Debug)]
struct SegmentRecord {
    variant: usize,
    segment_index: usize,
    cached: bool,
}

fn parse_segment_url(url: &str) -> Option<(usize, usize)> {
    let segs_marker = "/seg/v";
    let after = url.split(segs_marker).nth(1)?;
    let stem = after.split(".m4s").next()?;
    let mut parts = stem.split('_');
    let variant = parts.next()?.parse().ok()?;
    let segment = parts.next()?.parse().ok()?;
    Some((variant, segment))
}

/// Collect download/reader segment events from a bus.
///
/// Drains the bus PULL-side synchronously instead of spawning a task. A
/// spawned observer under flash pins the virtual clock: a bus event wakes
/// it mid `audio.read()` while the read holds the only thread. Its
/// `active_async` slot freezes the clock and deadlocks. Pull drains hold no
/// slot; the ring buffers events between drains.
struct EventCollector {
    /// Receiver held for pull draining (see [`Self::drain`]).
    rx: Mutex<EventReceiver<TestEvent>>,
    /// In-flight request->(variant, seg) map, carried across drains.
    request_map: Mutex<HashMap<RequestId, (usize, usize)>>,
    /// Network fetches that completed (URL->variant/seg parsed at enqueue).
    network_fetches: Mutex<HashSet<(usize, usize)>>,
    /// Reader-side reads (segment boundaries crossed in `read_at`).
    reader_segments: Mutex<Vec<(usize, usize)>>,
    applied_transitions: Mutex<Vec<(usize, AbrReason)>>,
    audio_trace: Mutex<Vec<String>>,
    event_tail: Mutex<Vec<String>>,
    switch_count: AtomicUsize,
    /// Events the broadcast ring overwrote before a drain reached them. A
    /// missing transition means one of two different bugs - never published,
    /// or published and lost - and only this counter tells them apart.
    dropped_events: AtomicUsize,
}

impl EventCollector {
    fn new(bus: &EventBus) -> Self {
        Self {
            rx: Mutex::new(bus.subscribe()),
            request_map: Mutex::new(HashMap::new()),
            network_fetches: Mutex::new(HashSet::new()),
            reader_segments: Mutex::new(Vec::new()),
            applied_transitions: Mutex::new(Vec::new()),
            audio_trace: Mutex::new(Vec::new()),
            event_tail: Mutex::new(Vec::new()),
            switch_count: AtomicUsize::new(0),
            dropped_events: AtomicUsize::new(0),
        }
    }

    fn applied_targets(&self) -> Vec<usize> {
        self.applied_transitions()
            .into_iter()
            .map(|(target, _)| target)
            .collect()
    }

    fn applied_transitions(&self) -> Vec<(usize, AbrReason)> {
        self.drain();
        self.applied_transitions.lock().clone()
    }

    fn audio_trace(&self) -> Vec<String> {
        self.drain();
        self.audio_trace.lock().clone()
    }

    /// Fold every event published since the last drain into the accumulators.
    /// `Lagged` keeps the drain going but is counted, because the events it
    /// names are gone; `Empty`/`Closed` end the drain. No `.await`, so it never
    /// pins the virtual clock.
    fn drain(&self) {
        self.drain_locked(self.rx.lock());
    }

    /// `drain`'s loop body; guard enters by parameter and drops on return.
    /// This avoids clippy's `significant_drop_tightening` warning inside the
    /// loop. Mirrors `kithara::platform::flash::system::wake::wait_set`.
    fn drain_locked(
        &self,
        mut rx: kithara::platform::sync::MutexGuard<'_, EventReceiver<TestEvent>>,
    ) {
        use kithara::platform::tokio::sync::broadcast::error::TryRecvError;
        loop {
            let ev = match rx.try_recv().map(|env| env.event) {
                Ok(ev) => ev,
                Err(TryRecvError::Lagged(lost)) => {
                    self.dropped_events.fetch_add(
                        usize::try_from(lost).unwrap_or(usize::MAX),
                        Ordering::Relaxed,
                    );
                    continue;
                }
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            };
            self.push_event_tail(format!("{ev:?}"));
            match &ev {
                TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                    request_id,
                    url,
                    method: RequestMethod::Get,
                    ..
                }) => {
                    if let Some(seg) = parse_segment_url(url.as_str()) {
                        self.request_map.lock().insert(*request_id, seg);
                    }
                }
                TestEvent::Downloader(DownloaderEvent::RequestCompleted { request_id, .. }) => {
                    if let Some(seg) = self.request_map.lock().remove(request_id) {
                        self.network_fetches.lock().insert(seg);
                    }
                }
                TestEvent::Downloader(
                    DownloaderEvent::RequestFailed { request_id, .. }
                    | DownloaderEvent::RequestCancelled { request_id, .. },
                ) => {
                    self.request_map.lock().remove(request_id);
                }
                TestEvent::Hls(HlsEvent::SegmentReadStart {
                    variant,
                    segment_index,
                    ..
                }) => {
                    self.reader_segments.lock().push((*variant, *segment_index));
                }
                TestEvent::Abr(AbrEvent::VariantApplied { to, reason, .. }) => {
                    info!(to = to.get(), ?reason, "VariantApplied");
                    self.applied_transitions.lock().push((to.get(), *reason));
                    self.switch_count.fetch_add(1, Ordering::Release);
                }
                TestEvent::Audio(AudioEvent::SeekLifecycle { stage, location }) => {
                    self.push_audio_trace(format!(
                        "SeekLifecycle({stage:?}, location={location:?})"
                    ));
                }
                TestEvent::Audio(AudioEvent::SeekComplete { position }) => {
                    self.push_audio_trace(format!("SeekComplete(position={position:?})"));
                }
                TestEvent::Audio(AudioEvent::DecoderReady {
                    base_offset,
                    variant,
                }) => {
                    self.push_audio_trace(format!(
                        "DecoderReady(base_offset={base_offset}, variant={variant:?})"
                    ));
                }
                TestEvent::Audio(AudioEvent::EndOfStream) => {
                    self.push_audio_trace("EndOfStream".to_owned());
                }
                _ => {}
            }
        }
    }

    /// How many events the ring dropped before this collector read them.
    fn dropped_events(&self) -> usize {
        self.drain();
        self.dropped_events.load(Ordering::Relaxed)
    }

    fn event_tail(&self) -> Vec<String> {
        self.drain();
        self.event_tail.lock().clone()
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(3))]
    async fn finish_read<A>(&self, (audio, total): (A, u64), bus: &EventBus) -> u64 {
        let mut rx = bus.subscribe();
        self.drain();
        let mut pending = self.request_map.lock().len();
        while pending > 0 {
            hang_tick!();
            kithara::platform::time::timeout(
                __hang_detector.remaining(),
                wait_for_event(
                    &mut rx,
                    "all collected segment GETs reaching a terminal downloader event",
                    |_| {
                        self.drain();
                        self.request_map.lock().len() < pending
                    },
                    Duration::from_secs(20),
                ),
            )
            .await
            .unwrap_or_else(|_| {
                hang_tick!();
                panic!(
                    "segment GET completion stopped: {:?}",
                    *self.request_map.lock()
                );
            })
            .unwrap_or_else(|error| {
                panic!(
                    "GETs must settle before dropping the stream owner: {error}; pending={:?}",
                    *self.request_map.lock()
                );
            });
            pending = self.request_map.lock().len();
            hang_reset!();
        }
        assert_eq!(
            self.dropped_events(),
            0,
            "final fetch snapshot must not lose events"
        );
        drop(audio);
        self.drain();
        total
    }

    fn push_audio_trace(&self, entry: String) {
        let mut trace = self.audio_trace.lock();
        if trace.len() < 64 {
            trace.push(entry);
        }
    }

    fn push_event_tail(&self, entry: String) {
        let mut tail = self.event_tail.lock();
        if tail.len() >= 64 {
            tail.remove(0);
        }
        tail.push(entry);
    }

    fn reader_reached_segment(&self, segment_index: usize) -> bool {
        self.drain();
        self.reader_segments
            .lock()
            .iter()
            .any(|(_, s)| *s >= segment_index)
    }

    fn reader_segments(&self) -> Vec<(usize, usize)> {
        self.drain();
        self.reader_segments.lock().clone()
    }

    /// Synthesised view mapping each `(variant, seg)` to network (completed
    /// GET) or cache (no Completed event). Returns one record per
    /// `SegmentReadStart`, deduped by first sighting.
    fn segments(&self) -> Vec<SegmentRecord> {
        self.drain();
        let net = self.network_fetches.lock().clone();
        let reads = self.reader_segments.lock().clone();
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        let mut out = Vec::new();
        for (v, s) in reads {
            if !seen.insert((v, s)) {
                continue;
            }
            out.push(SegmentRecord {
                variant: v,
                segment_index: s,
                cached: !net.contains(&(v, s)),
            });
        }
        for (v, s) in net {
            if seen.insert((v, s)) {
                out.push(SegmentRecord {
                    variant: v,
                    segment_index: s,
                    cached: false,
                });
            }
        }
        out
    }

    fn switch_count(&self) -> usize {
        self.drain();
        self.switch_count.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug)]
struct PhaseReadStats {
    samples: u64,
    pending: u64,
    saw_eof: bool,
}

#[kithara::test(tokio)]
async fn final_fetch_snapshot_waits_for_completion_before_owner_drop() {
    use std::{
        future::{Future, poll_fn},
        num::NonZeroU64,
        pin::pin,
        task::Poll,
    };

    use kithara::{
        download::{CancelReason, RequestPriority},
        net::NetError,
    };

    let bus = EventBus::new(32);
    let collector = EventCollector::new(&bus);
    let request_id = RequestId::new(NonZeroU64::new(1).expect("request id"));
    let unrelated_id = RequestId::new(NonZeroU64::new(2).expect("unrelated request id"));
    let failed_id = RequestId::new(NonZeroU64::new(3).expect("failed request id"));
    let cancelled_id = RequestId::new(NonZeroU64::new(4).expect("cancelled request id"));
    bus.publish(DownloaderEvent::RequestEnqueued {
        request_id,
        url: Url::parse("https://example.com/seg/v1_29.m4s").expect("segment url"),
        method: RequestMethod::Get,
        priority: RequestPriority::High,
    });
    bus.publish(HlsEvent::SegmentReadStart {
        variant: 1,
        segment_index: 29,
        byte_offset: 5_800_044,
    });
    assert!(collector.segments()[0].cached);
    assert_eq!(
        collector.request_map.lock().get(&request_id),
        Some(&(1, 29))
    );
    assert_eq!(collector.dropped_events(), 0);

    for (request_id, url) in [
        (failed_id, "https://example.com/seg/v0_28.m4s"),
        (cancelled_id, "https://example.com/seg/v0_27.m4s"),
    ] {
        bus.publish(DownloaderEvent::RequestEnqueued {
            request_id,
            url: Url::parse(url).expect("request url"),
            method: RequestMethod::Get,
            priority: RequestPriority::High,
        });
    }

    let owner = Arc::new(());
    let live_owner = Arc::downgrade(&owner);
    let mut finished = pin!(collector.finish_read((owner, 200_000), &bus));
    let pending =
        poll_fn(|context| Poll::Ready(finished.as_mut().poll(context).is_pending())).await;
    assert!(
        pending,
        "reader EOF must not finish an in-flight GET snapshot"
    );
    assert!(
        live_owner.upgrade().is_some(),
        "EOF must retain the fetch owner"
    );

    bus.publish(DownloaderEvent::RequestCompleted {
        request_id: unrelated_id,
        bytes_transferred: 1,
        duration: Duration::ZERO,
        bandwidth_bps: 0,
    });
    let pending =
        poll_fn(|context| Poll::Ready(finished.as_mut().poll(context).is_pending())).await;
    assert!(
        pending,
        "an unrelated completion must not release the owner"
    );
    assert!(live_owner.upgrade().is_some());

    bus.publish(DownloaderEvent::RequestCompleted {
        request_id,
        bytes_transferred: 200_000,
        duration: Duration::ZERO,
        bandwidth_bps: 0,
    });
    let pending =
        poll_fn(|context| Poll::Ready(finished.as_mut().poll(context).is_pending())).await;
    assert!(
        pending,
        "the final segment completion must not ignore other in-flight GETs"
    );
    assert!(live_owner.upgrade().is_some());

    bus.publish(DownloaderEvent::RequestFailed {
        request_id: failed_id,
        error: NetError::Timeout,
        retryable: true,
    });
    let pending =
        poll_fn(|context| Poll::Ready(finished.as_mut().poll(context).is_pending())).await;
    assert!(
        pending,
        "a queued GET must still hold the owner until its terminal event"
    );
    assert!(live_owner.upgrade().is_some());

    bus.publish(DownloaderEvent::RequestCancelled {
        request_id: cancelled_id,
        reason: CancelReason::BeforeStart,
        bytes_transferred: 0,
    });
    assert_eq!(finished.await, 200_000);
    assert!(
        live_owner.upgrade().is_none(),
        "completion must release the owner"
    );
    assert!(!collector.segments()[0].cached);
    assert_eq!(
        collector.segments().len(),
        1,
        "only completed GETs count as fetched"
    );
    assert_eq!(collector.dropped_events(), 0);
}

fn read_phase_until_samples<S: StreamType>(
    audio: &mut LaneAudio<Stream<S>, TestPools>,
    target_samples: u64,
    label: &str,
) -> PhaseReadStats {
    read_phase_until(audio, target_samples, label, || true)
}

fn read_to_eof<S: StreamType>(audio: &mut LaneAudio<Stream<S>, TestPools>) -> u64 {
    read_phase_until_samples(audio, u64::MAX, "read to EOF").samples
}

/// Pump until the sample target is met *and* `settled` holds.
///
/// A sample target alone cannot bound a phase observing a switch. On a
/// warm cache, reads finish faster than one fetch, ending the phase before
/// the switch issues a request. `settled` keeps the window open until the
/// event happens; the harness timeout catches missing switches. Once the
/// target is met, the phase waits at playback rate.
///
/// The incoming variant fetches over the network while the outgoing one is
/// cached, skewing unpaced races. In one failing run, the outgoing frontier
/// ran 87 s ahead in 1.5 s of wall time, pulling about fifty times
/// playback rate. No link is fifty times faster than itself, so the
/// assertion demanded something impossible. Pacing matches production; the
/// assertion stays unchanged.
#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
fn read_phase_until<S: StreamType>(
    audio: &mut LaneAudio<Stream<S>, TestPools>,
    target_samples: u64,
    label: &str,
    settled: impl Fn() -> bool,
) -> PhaseReadStats {
    let mut buf = vec![0f32; 4096 * 2];
    let mut stats = PhaseReadStats {
        samples: 0,
        pending: 0,
        saw_eof: false,
    };
    let mut consumed = Duration::ZERO;

    while stats.samples < target_samples || !settled() {
        hang_tick!();
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Frames {
                count, position, ..
            }) => {
                if stats.samples >= target_samples {
                    pace(position.saturating_sub(consumed));
                }
                consumed = position;
                hang_reset!();
                let n = count.get();
                for &sample in &buf[..n] {
                    assert!(
                        sample.is_finite(),
                        "{label}: non-finite sample after {} samples",
                        stats.samples
                    );
                }
                let n64 = u64::try_from(n)
                    .unwrap_or_else(|err| panic!("{label}: read count does not fit u64: {err}"));
                stats.samples += n64;
            }
            Ok(ReadOutcome::Pending { .. }) => {
                stats.pending += 1;
                hang_park!(|remaining: Duration| pace(remaining.min(Duration::from_micros(500))));
            }
            Ok(ReadOutcome::Eof { .. }) => {
                stats.saw_eof = true;
                break;
            }
            Err(err) => {
                panic!(
                    "{label}: decode error after {} samples and {} pending reads: {err}",
                    stats.samples, stats.pending
                );
            }
        }
    }

    stats
}

async fn read_until_samples_blocking<S>(
    mut audio: LaneAudio<Stream<S>, TestPools>,
    target_samples: u64,
    label: &str,
) -> (LaneAudio<Stream<S>, TestPools>, u64)
where
    S: StreamType + 'static,
    LaneAudio<Stream<S>, TestPools>: Send + 'static,
{
    audio = with_blocking_reads(audio);
    let read_label = label.to_owned();
    spawn_blocking(move || {
        let samples = read_phase_until(&mut audio, target_samples, &read_label, || true).samples;
        (audio, samples)
    })
    .await
    .unwrap_or_else(|err| panic!("{label}: spawn_blocking failed: {err}"))
}

#[derive(Clone, Copy, Debug)]
struct BlockingReadStep {
    samples: u64,
    saw_eof: bool,
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn read_one_chunk_blocking<S>(
    mut audio: LaneAudio<Stream<S>, TestPools>,
    label: &str,
) -> (LaneAudio<Stream<S>, TestPools>, BlockingReadStep)
where
    S: StreamType + 'static,
    LaneAudio<Stream<S>, TestPools>: Send + 'static,
{
    let read_label = label.to_owned();
    let join_label = read_label.clone();
    hang_tick!();
    let read = spawn_blocking(move || {
        let step = read_one_chunk(&mut audio, &read_label);
        (audio, step)
    });
    let result = kithara::platform::time::timeout(__hang_detector.remaining(), read)
        .await
        .unwrap_or_else(|_| {
            hang_tick!();
            panic!("{join_label}: blocking read did not join");
        })
        .unwrap_or_else(|err| panic!("{join_label}: spawn_blocking failed: {err}"));
    hang_reset!();
    result
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
fn read_one_chunk<S: StreamType>(
    audio: &mut LaneAudio<Stream<S>, TestPools>,
    read_label: &str,
) -> BlockingReadStep {
    let mut buf = vec![0f32; 4096];
    loop {
        hang_tick!();
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Pending { .. }) => {
                hang_park!(|remaining: Duration| pace(remaining.min(Duration::from_micros(500))));
            }
            Ok(ReadOutcome::Frames { count, .. }) => {
                hang_reset!();
                let n = count.get();
                for &sample in &buf[..n] {
                    hang_tick!();
                    assert!(sample.is_finite(), "{read_label}: non-finite sample");
                }
                return BlockingReadStep {
                    samples: n as u64,
                    saw_eof: false,
                };
            }
            Ok(ReadOutcome::Eof { .. }) => {
                hang_reset!();
                return BlockingReadStep {
                    samples: 0,
                    saw_eof: true,
                };
            }
            Err(err) => panic!("{read_label}: decode error: {err}"),
        }
    }
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn read_until_manual_applied<S>(
    mut audio: LaneAudio<Stream<S>, TestPools>,
    collector: &EventCollector,
    applied_before: usize,
    target: usize,
    label: &str,
    pace_playback: bool,
) -> (LaneAudio<Stream<S>, TestPools>, PhaseReadStats)
where
    S: StreamType + 'static,
    LaneAudio<Stream<S>, TestPools>: Send + 'static,
{
    let mut stats = PhaseReadStats {
        samples: 0,
        pending: 0,
        saw_eof: false,
    };
    while !collector.applied_transitions()[applied_before..]
        .contains(&(target, AbrReason::ManualOverride))
    {
        hang_tick!();
        let (next, step) = read_one_chunk_blocking(audio, label).await;
        audio = next;
        if pace_playback && step.samples > 0 {
            let spec = audio.spec();
            let count = usize::try_from(step.samples).expect("read count");
            let frames = spec.frame_count(SampleCount::new(count)).expect("frames");
            let duration = spec.duration_for(frames.get() as u64).expect("duration");
            let started = Instant::now();
            kithara::platform::time::sleep(duration).await;
            assert!(started.elapsed() >= duration, "PCM pacing");
        }
        stats.samples = stats.samples.saturating_add(step.samples);
        if step.samples > 0 {
            hang_reset!();
        }
        if step.saw_eof {
            stats.saw_eof = true;
            break;
        }
    }
    (audio, stats)
}

/// Wait until every v0 media segment has been network-fetched (the all-cached
/// precondition the bug repros against), polling the real download state.
///
/// `EventCollector::segments()` drains the bus on each call, so the net-fetch
/// count is the actual produced state (a `RequestCompleted` per segment), not a
/// clock snapshot. Funnels through the shared `wait_until` poll primitive so the
/// only timer tick lives in one audited place.
async fn wait_v0_fully_cached(collector: &EventCollector, segment_count: usize) {
    wait_until(Duration::from_secs(20), "v0_fully_cached", || {
        collector
            .segments()
            .iter()
            .filter(|s| s.variant == 0 && !s.cached)
            .count()
            >= segment_count
    })
    .await
    .expect("v0 never fully prefetched");
}

/// Shared VOD gated-manual setup opening a Manual(0) lane against the
/// thirty-segment ladder. Returns all owners callers must keep alive
/// (server, gate, worker, bus, collector, and loaded lane).
async fn open_gated_manual(
    manual_thirty_gated: (CreatedHls, SegmentGateHandle),
    backend: DecoderBackend,
) -> (
    CreatedHls,
    SegmentGateHandle,
    PlayWorker<TestPools>,
    EventBus,
    EventCollector,
    LaneAudio<Stream<Hls<TestPools>>, TestPools>,
) {
    let (server, gate) = manual_thirty_gated;
    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);

    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(fixture_cache_capacity(&[&server]))
        .build();
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .look_ahead_bytes(D.segment_size as u64 * (MANUAL_GATE_SEGMENT as u64 + 1))
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus.clone())
        .media_info(wav_info)
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(backend)
                .build(),
        )
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");
    (server, gate, worker, bus, collector, audio)
}

/// Requests Manual(1), releases the gated V0 segment, and reads until the
/// `VariantApplied(1, ManualOverride)` transition lands or EOF is reached.
/// Returns the lane, the read stats, and the `applied_before` snapshot so the
/// caller asserts the transition with its own diagnostics.
async fn switch_at_gate(
    audio: LaneAudio<Stream<Hls<TestPools>>, TestPools>,
    gate: &SegmentGateHandle,
    collector: &EventCollector,
    label: &str,
) -> (
    LaneAudio<Stream<Hls<TestPools>>, TestPools>,
    PhaseReadStats,
    usize,
) {
    let applied_before = collector.applied_transitions().len();
    audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle")
        .set_mode(AbrMode::manual(1))
        .expect("Manual(1) target must be valid");
    gate.release();
    let (audio, transition) =
        read_until_manual_applied(audio, collector, applied_before, 1, label, true).await;
    (audio, transition, applied_before)
}

/// VOD single-track: manual quality switch takes effect on future segments.
///
/// - V0 = 5 Mbps (segment 5 is gated before the manual command)
/// - V1 = 1 Mbps (fast)
/// - Start Manual(0) and prove V0 has reached the gated request
/// - Request Manual(1), release V0 and require `VariantApplied` before EOF
/// - Subsequent segments download as V1
/// - Cached V0 segments play out naturally (no re-fetch at V1)
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
#[case::platform_default(platform = all, DecoderBackend::default())]
#[case::software(DecoderBackend::Symphonia; cfg(not(any(android, target_os = "linux"))))]
async fn vod_manual_switch_affects_future_segments(
    #[future(awt)] manual_thirty_gated: (CreatedHls, SegmentGateHandle),
    #[case] backend: DecoderBackend,
) {
    let segment_count = 30;
    let (_server, gate, _worker, bus, collector, audio) =
        open_gated_manual(manual_thirty_gated, backend).await;

    let (audio, warmup_samples) =
        read_until_samples_blocking(audio, 8_192, "manual switch warmup").await;
    assert!(
        warmup_samples > 0,
        "V0 must produce audio before the command"
    );
    wait_until(Duration::from_secs(20), "V0 gated request", || {
        gate.requested() > 0
    })
    .await
    .expect("V0 must reach the gated segment before the command");
    assert_eq!(collector.switch_count(), 0, "V0 must remain pinned");
    assert!(
        collector
            .segments()
            .iter()
            .all(|segment| { segment.variant != 0 || segment.segment_index < segment_count - 1 }),
        "V0's tail must remain unfetched before the manual command"
    );
    let (audio, transition, applied_before) =
        switch_at_gate(audio, &gate, &collector, "manual switch transition").await;
    assert!(!transition.saw_eof, "manual switch must apply before EOF");
    assert!(
        collector.applied_transitions()[applied_before..].contains(&(1, AbrReason::ManualOverride)),
        "the requested manual switch must apply before EOF"
    );

    let total = collector
        .finish_read(blocking_audio(audio, read_to_eof).await, &bus)
        .await;

    let segments = collector.segments();
    let switches = collector.switch_count();

    let v0 = segments.iter().filter(|s| s.variant == 0).count();
    let v1 = segments.iter().filter(|s| s.variant == 1).count();
    let mut v0_net: Vec<usize> = segments
        .iter()
        .filter(|s| s.variant == 0 && !s.cached)
        .map(|s| s.segment_index)
        .collect();
    v0_net.sort_unstable();
    info!(
        switches,
        total_segments = segments.len(),
        v0,
        v1,
        ?v0_net,
        "VOD test result"
    );

    assert!(total > 0, "expected audio output");
    let targets = collector.applied_targets();
    let reader_segments = collector.reader_segments();
    let event_tail = collector.event_tail();
    assert!(
        switches > 0,
        "ABR must switch at least once. switch_count={switches}, \
         applied_targets={targets:?}, reader_segments={reader_segments:?}, \
         segments={segments:?}, last_events:\n{}",
        event_tail.join("\n")
    );

    let first_v0 = segments.iter().any(|s| s.variant == 0);
    let has_v1 = segments.iter().any(|s| s.variant == 1);
    assert!(first_v0, "should have V0 segments at start");
    assert!(has_v1, "should have V1 segments after downswitch");

    // "Affects future segments" is a directional contract on network fetches
    // (`!cached`): V1 owns the tail (fetches through the final segment) and V0
    // stops at an early prefix. We deliberately do NOT assert a clean,
    // overlap-free handover index: V0 and V1 are distinct per-variant
    // resources and V0's in-flight downloads keep committing concurrently with
    // the switch, so a 1-2 segment boundary overlap is inherent and harmless
    // (identical PCM, served from cache). Gross double-download (~2xN) is the
    // real regression, owned by `abr_switch_must_not_redownload_covered_segments`;
    // here we only check the handover direction.
    let last_seg = segment_count - 1;
    let net_v0: HashSet<usize> = segments
        .iter()
        .filter(|s| s.variant == 0 && !s.cached)
        .map(|s| s.segment_index)
        .collect();
    let net_v1: HashSet<usize> = segments
        .iter()
        .filter(|s| s.variant == 1 && !s.cached)
        .map(|s| s.segment_index)
        .collect();

    assert!(
        net_v1.contains(&last_seg),
        "downswitch must hand the tail to V1: it must fetch the final segment {last_seg}. net_v1 max={:?}",
        net_v1.iter().max()
    );
    let v0_max = net_v0.iter().max().copied().unwrap_or(0);
    let mut v0_fetched: Vec<usize> = net_v0.iter().copied().collect();
    v0_fetched.sort_unstable();
    assert!(
        v0_max < last_seg,
        "V0 must stop at an early prefix after downswitch, not reach the end. \
         v0_max={v0_max}, last={last_seg}, switch_count={switches}, \
         applied_targets={targets:?}, v0_network_segments={v0_fetched:?}, \
         reader_segments={reader_segments:?}"
    );
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5))]
async fn wait_for_stalled_event(
    events: &mut EventReceiver<TestEvent>,
    label: &str,
    predicate: impl FnMut(&TestEvent) -> bool,
) {
    hang_tick!();
    let result = kithara::platform::time::timeout(
        __hang_detector.remaining(),
        wait_for_event(events, label, predicate, Duration::from_secs(20)),
    )
    .await;
    let result = result.unwrap_or_else(|_| {
        hang_tick!();
        panic!("stalled event wait exhausted its liveness budget: {label}");
    });
    result.expect(label);
    hang_reset!();
}

/// Regression for escaping a stalled reader at a clean segment boundary.
///
/// V0's segment 5 body is withheld, so the reader parks at its start. Once the
/// downloader reports `LoadSlow`, the HLS peer marks V0 non-delivering and ABR
/// must publish an `EscapeStalled` switch to V1. V0 fits the initial
/// throughput estimate. Once V0 is excluded, V1 is the sole escape
/// candidate, so no pre-stall down-switch satisfies the test.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn stalled_boundary_escape_rescues_reader_blocked_on_slow_variant(
    #[future(awt)] stalled_boundary: (CreatedHls, SegmentGateHandle),
) {
    const STALLED_VARIANT: usize = 0;
    const RESCUE_VARIANT: usize = 1;
    const STALLED_SEGMENT: usize = 5;

    let segment_count = 30;
    let (server, gate) = stalled_boundary;

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);

    let mut rescue_rx = bus.subscribe();

    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(fixture_cache_capacity(&[&server]))
        .build();
    let hls_config = HlsConfig::for_url(url)
        .downloader(TestServerHelper::new().await.modeled_downloader())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(auto(0))
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus.clone())
        .media_info(wav_info)
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");

    let mut stalled_requests = HashSet::new();
    let mut saw_load_slow = false;
    wait_for_stalled_event(
        &mut rescue_rx,
        "LoadSlow for the gated V0 segment",
        |event| {
            match event {
                TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                    request_id, url, ..
                }) if parse_segment_url(url.as_str())
                    == Some((STALLED_VARIANT, STALLED_SEGMENT)) =>
                {
                    stalled_requests.insert(*request_id);
                }
                TestEvent::Downloader(DownloaderEvent::LoadSlow { request_id, .. })
                    if stalled_requests.contains(request_id) =>
                {
                    saw_load_slow = true;
                }
                _ => {}
            }
            saw_load_slow
        },
    )
    .await;
    assert!(
        gate.requested() > 0,
        "the gated V0 segment body must be parked before reading"
    );

    let read = spawn(blocking_audio(with_blocking_reads(audio), read_to_eof));
    let mut saw_escape = false;
    wait_for_stalled_event(
        &mut rescue_rx,
        "stalled-boundary EscapeStalled rescue",
        |event| {
            match event {
                TestEvent::Abr(AbrEvent::VariantApplied { from, to, reason })
                    if from.get() == STALLED_VARIANT
                        && to.get() == RESCUE_VARIANT
                        && *reason == AbrReason::EscapeStalled =>
                {
                    saw_escape = true;
                }
                _ => {}
            }
            saw_escape
        },
    )
    .await;
    gate.release();

    let total = collector.finish_read(read.await.expect("read"), &bus).await;

    let segments = collector.segments();
    let switches = collector.switch_count();
    let net_v1 = segments
        .iter()
        .filter(|s| s.variant == 1 && !s.cached)
        .count();
    let transitions = collector.applied_transitions();
    let reader_segments = collector.reader_segments();
    info!(switches, net_v1, total, "stalled escape test result");

    // The reader must finish the whole track through V1, not stall on V0's
    // undeliverable tail. A full WAV track is `segment_count * segment_size`
    // PCM bytes; require the bulk of it (the rescue can drop at most the
    // boundary segment to a short read, never the tail).
    let full_frames = (segment_count * D.segment_size) as u64 / u64::from(D.channels) / 2;
    assert!(
        total >= full_frames * 9 / 10,
        "reader must finish the track via V1 after the stalled escape; \
         got {total} frames, expected >= {} (90% of {full_frames})",
        full_frames * 9 / 10
    );
    assert!(
        transitions.contains(&(RESCUE_VARIANT, AbrReason::EscapeStalled)),
        "the stalled boundary must commit an EscapeStalled switch: {transitions:?}"
    );
    assert!(
        reader_segments.contains(&(STALLED_VARIANT, STALLED_SEGMENT - 1)),
        "the V0 reader must consume the segment immediately before the gate: {reader_segments:?}"
    );
    assert!(net_v1 > 0, "V1 must serve the tail after the rescue");
}

/// Multi-track shared ABR: quality persists across tracks, cache serves on replay.
///
/// 1. Track 1, Auto(Some(0)) plays V0 (1 Mbps); default
///    `initial_throughput_bps = Some(2 Mbps)` selects V0 under `1.33 Mbps`,
///    caching V0 segments.
/// 2. Switch to Manual(1) - V1 (3 Mbps).
/// 3. Track 2 with Manual(1) -> downloads V1 segments.
/// 4. Switch to Manual(0) for Track 1 replay -> future segments switch to V0.
/// 5. Replay Track 1 -> V0 segments served from cache (cached=true).
///
/// Variants are ordered `[V0=1 Mbps, V1=3 Mbps]` so the seed lands on V0.
/// Historically the test used `[3 Mbps, 1 Mbps]` and relied on the
/// pre-seed cold-start behaviour where `Auto(Some(0))` stayed on V0
/// only because `decide` returned `NoEstimate` until samples arrived.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Heavy),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn multi_track_shared_abr_with_cache(#[future(awt)] shared_tracks: (CreatedHls, CreatedHls)) {
    let (server1, server2) = shared_tracks;

    let url1 = server1.master_url();
    let url2 = server2.master_url();

    let pools = pools();
    let downloader = TestServerHelper::new().await.modeled_downloader();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(CancelToken::never())
            .build(),
    );
    let shared_store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(fixture_cache_capacity(&[&server1, &server2]))
        .build();
    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();

    info!("=== Step 1: Track 1 Auto ===");
    let bus1 = EventBus::new(8192);
    let collector1 = EventCollector::new(&bus1);

    let hls1 = HlsConfig::for_url(url1.clone())
        .downloader(downloader.clone())
        .store(shared_store.clone())
        .pools(pools.clone())
        .cancel(CancelToken::never())
        .events(bus1.clone())
        .initial_abr_mode(auto(0))
        .build();

    let config1 = AudioConfig::<Hls<TestPools>>::for_stream(hls1)
        .events(bus1.clone())
        .media_info(wav_info.clone())
        .build();
    let audio1 =
        kithara_integration_tests::mock::load_audio(&worker, (config1, TrackConfig::default()))
            .await
            .expect("track 1");

    let t1_samples = collector1
        .finish_read(
            blocking_audio(with_blocking_reads(audio1), read_to_eof).await,
            &bus1,
        )
        .await;

    let t1_segs = collector1.segments();
    eprintln!(
        "[T1] samples={t1_samples} segments={} variants={:?}",
        t1_segs.len(),
        t1_segs.iter().map(|s| s.variant).collect::<Vec<_>>()
    );
    assert!(t1_samples > 0, "Track 1 must produce samples");

    let t1_v0_count = t1_segs.iter().filter(|s| s.variant == 0).count();
    assert!(
        t1_v0_count > 0,
        "Track 1 Auto should download V0 segments, got none"
    );

    info!("=== Step 2: Manual(1) → Track 2 ===");

    let bus2 = EventBus::new(8192);
    let collector2 = EventCollector::new(&bus2);

    let hls2 = HlsConfig::for_url(url2)
        .downloader(downloader.clone())
        .store(shared_store.clone())
        .pools(pools.clone())
        .cancel(CancelToken::never())
        .events(bus2.clone())
        .initial_abr_mode(AbrMode::manual(1))
        .build();

    let config2 = AudioConfig::<Hls<TestPools>>::for_stream(hls2)
        .events(bus2.clone())
        .media_info(wav_info.clone())
        .build();
    let audio2 =
        kithara_integration_tests::mock::load_audio(&worker, (config2, TrackConfig::default()))
            .await
            .expect("track 2");

    let t2_samples = collector2
        .finish_read(
            blocking_audio(with_blocking_reads(audio2), read_to_eof).await,
            &bus2,
        )
        .await;

    let t2_segs = collector2.segments();
    eprintln!(
        "[T2] samples={t2_samples} segments={} variants={:?}",
        t2_segs.len(),
        t2_segs.iter().map(|s| s.variant).collect::<Vec<_>>()
    );
    assert!(t2_samples > 0, "Track 2 must produce samples");

    let t2_v1_count = t2_segs.iter().filter(|s| s.variant == 1).count();
    assert!(
        t2_v1_count > 0,
        "Track 2 with Manual(1) should download V1 segments. Got: {:?}",
        t2_segs.iter().map(|s| s.variant).collect::<Vec<_>>()
    );

    let bus3 = EventBus::new(8192);
    let collector3 = EventCollector::new(&bus3);

    let hls3 = HlsConfig::for_url(url1)
        .downloader(downloader)
        .store(shared_store)
        .pools(pools.clone())
        .cancel(CancelToken::never())
        .events(bus3.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();

    let config3 = AudioConfig::<Hls<TestPools>>::for_stream(hls3)
        .events(bus3.clone())
        .media_info(wav_info)
        .build();
    let audio3 =
        kithara_integration_tests::mock::load_audio(&worker, (config3, TrackConfig::default()))
            .await
            .expect("track 1 replay");

    let t3_samples = collector3
        .finish_read(
            blocking_audio(with_blocking_reads(audio3), read_to_eof).await,
            &bus3,
        )
        .await;

    let t3_segs = collector3.segments();
    assert!(t3_samples > 0, "Track 1 replay must produce samples");

    let t3_v0_cached = t3_segs
        .iter()
        .filter(|s| s.variant == 0 && s.cached)
        .count();
    assert!(
        t3_v0_cached > 0,
        "Replay should serve V0 segments from cache. Segments: {:?}",
        t3_segs
            .iter()
            .map(|s| format!(
                "v{}s{}({})",
                s.variant,
                s.segment_index,
                if s.cached { "cache" } else { "net" }
            ))
            .collect::<Vec<_>>()
    );
}

/// A mid-stream variant switch fetches the remaining tail without downloading
/// the covered prefix again. A gated V0 and explicit Manual(1) command make the
/// switch independent of throughput estimates and automatic ABR cooldowns.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
#[case::platform_default(platform = all, DecoderBackend::default())]
#[case::software(DecoderBackend::Symphonia; cfg(not(any(android, target_os = "linux"))))]
async fn abr_switch_must_not_redownload_covered_segments(
    #[future(awt)] manual_thirty_gated: (CreatedHls, SegmentGateHandle),
    #[case] backend: DecoderBackend,
) {
    let segment_count = 30;
    let (_server, gate, _worker, bus, collector, audio) =
        open_gated_manual(manual_thirty_gated, backend).await;

    let warmup_budget = D.segment_size as u64 / 2 * (MANUAL_GATE_SEGMENT as u64 - 1);
    let (audio, warmup_samples) =
        read_until_samples_blocking(audio, warmup_budget, "covered-prefix warmup").await;
    assert!(warmup_samples >= warmup_budget, "V0 must cover the prefix");
    wait_until(Duration::from_secs(20), "V0 gated request", || {
        gate.requested() > 0
    })
    .await
    .expect("V0 must reach the gated segment before the command");
    assert_eq!(collector.switch_count(), 0, "V0 must remain pinned");
    let (audio, transition, applied_before) =
        switch_at_gate(audio, &gate, &collector, "covered-prefix switch").await;
    assert!(!transition.saw_eof, "switch must apply before EOF");
    assert!(
        collector.applied_transitions()[applied_before..].contains(&(1, AbrReason::ManualOverride)),
        "the requested switch must apply before EOF"
    );

    let tail_samples = collector
        .finish_read(blocking_audio(audio, read_to_eof).await, &bus)
        .await;
    let total = transition.samples + tail_samples;
    assert!(total > 0, "expected audio after the switch command");

    let segments = collector.segments();

    let mut unique_fetches = HashSet::new();
    for s in segments.iter().filter(|s| !s.cached) {
        unique_fetches.insert((s.variant, s.segment_index));
    }

    let max_total_fetches = 2 * segment_count;
    assert!(
        unique_fetches.len() <= max_total_fetches,
        "ABR switch must not cause excessive re-downloads. \
         Unique net fetches: {}, max allowed: {max_total_fetches} \
         (segments in track: {segment_count})",
        unique_fetches.len(),
    );

    // Both of these reject the same set, so both report it. Which segments
    // each variant pulled is the whole of what the harness knows
    // here, and a message that keeps only the shape it wanted leaves a
    // failure that can be read as a switch that never happened, one that
    // happened too late, or a tail served from the store.
    let fetched = |variant| {
        let mut segments: Vec<_> = unique_fetches
            .iter()
            .filter(|(fetched_variant, _)| *fetched_variant == variant)
            .map(|(_, segment)| *segment)
            .collect();
        segments.sort_unstable();
        segments
    };
    // `segments()` calls a pair the reader saw with no completed GET
    // `cached`, so a fetch that was planned and then cancelled as stale
    // leaves the same record as one the store answered. Reporting both
    // sides separates them: a tail absent from either set means the reader
    // never reached it, and one that is only in the second means its body
    // arrived without a GET of its own ever completing.
    let read_without_fetch = |variant| {
        let mut indices: Vec<_> = segments
            .iter()
            .filter(|record| record.variant == variant && record.cached)
            .map(|record| record.segment_index)
            .collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    };
    let v0_segments = fetched(0);
    let v1_segments = fetched(1);
    let v1_without_fetch = read_without_fetch(1);
    assert!(
        !v1_segments.is_empty(),
        "ABR must switch to V1, but no V1 segment was fetched over the \
         network; V0 fetched {v0_segments:?} of {segment_count} segments, and \
         the switch applied after {} samples with {tail_samples} more read to \
         EOF",
        transition.samples,
    );
    assert!(
        v1_segments.contains(&(segment_count - 1)),
        "V1 must fetch the final segment {}, but fetched {v1_segments:?} and \
         read {v1_without_fetch:?} without a completed fetch, while V0 fetched \
         {v0_segments:?} of {segment_count} segments; the switch applied after \
         {} samples with {tail_samples} more read to EOF",
        segment_count - 1,
        transition.samples,
    );
    // Segment zero can be probed while opening V1, and the handover segment
    // can overlap. The completed media segments between them must stay on V0.
    for covered_segment in 1..MANUAL_GATE_SEGMENT - 2 {
        assert!(
            unique_fetches.contains(&(0, covered_segment)),
            "V0 must fetch covered segment {covered_segment}"
        );
        assert!(
            !unique_fetches.contains(&(1, covered_segment)),
            "V1 must not download covered segment {covered_segment}"
        );
    }
}

/// Phase L1: same-codec runtime Manual switch through `AbrHandle::set_mode`.
///
/// Closes the gap between the isolated `AbrState::commit_pending`-path tests
/// and the production GUI path. Confirms a mid-playback Manual switch
/// (not `with_initial_abr_mode`) lands at the next boundary, fires
/// `VariantApplied`, and serves later segments from the chosen variant.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing(
        "kithara_abr=debug,kithara_hls=debug,kithara_play=debug,kithara_audio=debug,suite_stress=info"
    )
)]
async fn runtime_manual_switch_via_handle_changes_playing_variant(
    #[future(awt)] manual_ladder: (CreatedHls, SegmentGateHandle),
) {
    let (server, setup_gate) = manual_ladder;

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = Arc::new(EventCollector::new(&bus));

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .look_ahead_bytes(D.segment_size as u64 * (MANUAL_GATE_SEGMENT as u64 + 1))
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .media_info(wav_info)
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");

    // Warm up a couple of segments so the reader is past the boundary
    // commit gate, then trigger a Manual switch through the handle. The
    // blocking `read` parks until the worker commits frames, so run it on
    // the blocking pool and wait on real decoded audio, not a wall clock.
    let (mut audio, total) =
        read_until_samples_blocking(audio, 8_192, "runtime manual warmup").await;
    assert!(total > 0, "warmup must yield audio before the Manual flip");

    assert_eq!(
        collector.switch_count(),
        0,
        "V0 must remain pinned before Manual(2)"
    );
    assert!(
        collector
            .segments()
            .iter()
            .all(|segment| { segment.variant != 0 || segment.segment_index < 29 }),
        "V0's tail must remain unfetched before Manual(2)"
    );
    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    let applied_before = collector.applied_transitions().len();
    let reader_before = collector.reader_segments().len();
    handle
        .set_mode(AbrMode::manual(2))
        .expect("Manual(2) target is in the variant list");
    setup_gate.release();

    let switch_seen = Arc::clone(&collector);
    let (mut audio, transition) = spawn_blocking(move || {
        let stats = read_phase_until(&mut audio, 0, "runtime manual transition", || {
            switch_seen.applied_transitions()[applied_before..]
                .contains(&(2, AbrReason::ManualOverride))
        });
        (audio, stats)
    })
    .await
    .expect("transition read");

    let transitions = collector.applied_transitions();
    let manual_applied = transitions[applied_before..].contains(&(2, AbrReason::ManualOverride));
    let (mut audio, post_promotion) = spawn_blocking(move || {
        let stats = read_phase_until_samples(&mut audio, 8_192, "runtime manual promoted audio");
        (audio, stats)
    })
    .await
    .expect("post-promotion read");
    let tail_total = spawn_blocking(move || read_to_eof(&mut audio))
        .await
        .expect("tail drain");

    let reader_segments = collector.reader_segments();
    let manual_reader_segments = &reader_segments[reader_before..];

    info!(
        ?transitions,
        ?reader_segments,
        ?transition,
        ?post_promotion,
        tail_total,
        "L1: runtime Manual switch result"
    );

    // A bare `saw_eof` says the switch never arrived but not why. The mode the
    // handle ended in separates "ABR refused the target" from "ABR took it and
    // the promotion never landed", and the drop count separates a promotion
    // that never published from one whose event the ring overwrote.
    assert!(
        !transition.saw_eof,
        "Manual(2) must promote before outgoing EOF: {transition:?}; \
         mode={:?}; transitions={transitions:?}; dropped_events={}; tail={:?}",
        handle.mode(),
        collector.dropped_events(),
        collector.event_tail(),
    );
    assert!(
        manual_applied,
        "Manual(2) must publish a new ManualOverride transition: {transitions:?}"
    );
    assert!(
        !post_promotion.saw_eof && post_promotion.samples >= 8_192,
        "promoted variant must produce a fresh audio budget: {post_promotion:?}"
    );
    assert!(
        manual_reader_segments
            .iter()
            .any(|(variant, _)| *variant == 2),
        "Manual(2) must read variant 2 after the command: {manual_reader_segments:?}"
    );
    assert!(
        tail_total > 0,
        "playback must continue from the promoted variant through EOF"
    );
}

/// Phase L2: cross-codec runtime Manual switch (AAC -> FLAC) through
/// `AbrHandle::set_mode`. Reproduces the production bug where clicking
/// Manual(3) (FLAC) caused a 10s hang before Phase K's `decode_next_chunk`
/// recovery and `apply_decision` split.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Heavy),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn runtime_cross_codec_manual_switch_no_hang(#[future(awt)] retained_mixed: CreatedHls) {
    let server = retained_mixed;
    let url = server.master_url();
    // The mixed-codec ladder: variants 0..2 are AAC (mp4a.40.2), variant 3
    // is FLAC. Manual(3) forces the cross-codec path.

    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    // EventCollector's segment URL parser is CreatedHls-specific; for
    // real-asset URLs we capture VariantApplied targets directly.
    let collector = EventCollector::new(&bus);

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(auto(0))
        .build();

    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");

    // Warmup: read until enough AAC samples are produced (state target, not a
    // wall-clock deadline). The outer test timeout is the only backstop.
    let (audio, pre_total) =
        read_until_samples_blocking(audio, 16_384, "cross-codec manual warmup").await;
    assert!(
        pre_total > 0,
        "warmup must produce AAC samples before the cross-codec flip"
    );

    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    let applied_before = collector.applied_transitions().len();
    handle
        .set_mode(AbrMode::manual(3))
        .expect("Manual(3) (FLAC variant) target must be valid");

    let (mut audio, transition) = read_until_manual_applied(
        audio,
        &collector,
        applied_before,
        3,
        "cross-codec manual transition",
        true,
    )
    .await;

    // Continue through EOF after observing the exact transition. If the
    // decoder hangs on `Pending(VariantChange)` without recovery, the
    // hang_watchdog or the test timeout will fail.
    let post_total = spawn_blocking(move || read_to_eof(&mut audio))
        .await
        .expect("read");

    let transitions = collector.applied_transitions();
    let saw_flac = transitions[applied_before..].contains(&(3, AbrReason::ManualOverride));

    info!(
        ?transitions,
        ?transition,
        pre_total,
        post_total,
        "L2: cross-codec Manual switch result"
    );

    assert!(
        !transition.saw_eof,
        "cross-codec Manual(3) must apply before EOF: {transition:?}"
    );
    assert!(
        saw_flac,
        "Manual(3) must publish VariantApplied with to=3 and ManualOverride, saw: {transitions:?}"
    );
    assert!(
        post_total > 0,
        "playback must continue after the cross-codec flip — \
         pre-K bug: hang_watchdog panic at 10s"
    );
}

/// Phase O.0 regression: production bug repro.
///
/// User reports: "clicking a new variant keeps playing the same one; no new
/// files appear in the cache". app.log confirms `GUI: set_mode accepted` fires but no
/// `commit_variant_switch` invocation follows.
///
/// Root cause hypothesis: if all segments of the current variant are
/// cached (prefetch covered it), `HlsPeer` parks in `Poll::Pending` waiting
/// for `reader_advanced`. The reader
/// notifies that handle only on seek (`audio.rs:606`), not on
/// `set_mode`. As a result `apply_boundary_crossing` never runs after a
/// Manual click, `peek_pending_decision` is never observed, and the
/// switch stays pending forever.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn runtime_manual_switch_works_when_all_segments_cached(
    #[future(awt)] manual_six: CreatedHls,
) {
    let segment_count: usize = 6;
    let server = manual_six;

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);

    // download_batch_size larger than total segments -> peer fetches the
    // full variant 0 then parks itself idle.
    //
    // The variant is pinned rather than left to `auto(0)`: the subject here is
    // the Manual click, and under Auto the controller reaches its own
    // down-switch off the initial bandwidth estimate before the click lands.
    // The player is then already on variant 1 and a Manual(1) click is a
    // correct no-op - the assertion below would be waiting for a switch the
    // user never asked for.
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .download_batch_size(segment_count * 2)
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    // Offline pull: park on ring underrun instead of spinning on Pending,
    // so the warmup loop needs no wall-clock deadline.
    let config = (
        AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
            .events(bus)
            .media_info(wav_info)
            .build(),
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create audio");

    // Tiny warmup read on the blocking pool so the current-thread runtime
    // remains free to drive the peer prefetch.
    let (audio, warmup_samples) =
        read_until_samples_blocking(audio, 8_192, "all-cached manual warmup").await;
    assert!(warmup_samples > 0, "warmup must produce some audio");

    // The downloader must finish prefetching every v0 segment - the
    // all-cached production state the bug reproduces against. Wait on the
    // real download state (one `RequestCompleted` per v0 segment) with a
    // virtual tick and a panicking watchdog; the prior trailing settle nap
    // was a no-op under flash (it collapsed once the system was quiescent)
    // and is unnecessary now the poll gates the precondition directly.
    wait_v0_fully_cached(&collector, segment_count).await;

    let v0_fetched = collector
        .segments()
        .iter()
        .filter(|s| s.variant == 0 && !s.cached)
        .count();
    assert!(
        v0_fetched >= segment_count,
        "all v0 segments must be cached before the Manual click — \
         saw {v0_fetched}/{segment_count}"
    );

    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    let applied_before = collector.applied_transitions().len();
    handle
        .set_mode(AbrMode::manual(1))
        .expect("Manual(1) target must be valid");

    let (_audio, transition) = read_until_manual_applied(
        audio,
        &collector,
        applied_before,
        1,
        "all-cached manual transition",
        true,
    )
    .await;

    let transitions = collector.applied_transitions();
    let manual_applied = transitions[applied_before..].contains(&(1, AbrReason::ManualOverride));
    info!(
        ?transitions,
        ?transition,
        v0_fetched,
        "O.0: all-cached Manual click result"
    );

    assert!(
        manual_applied,
        "Manual(1) after all-cached prefetch must fire a new ManualOverride \
         VariantApplied; saw {transitions:?}, transition={transition:?}"
    );
}

/// H1 regression (stress runs #6-#8): a Manual click dies silently if the
/// outgoing variant hits EOF before incoming primes. `AtEof` in
/// `progress_variant_transition` aborts the transition and nothing
/// re-derives the intent.
///
/// Deterministic shape: variant 1's init segment is withheld, so the
/// incoming session cannot construct while the unpaced drain runs the
/// fully-cached outgoing to its end. The gate is released only when the
/// pipeline itself reports `DecoderEvent::TransitionHold` - the signal
/// that the outgoing is parked for the pending switch. Today that event
/// never fires: the drain reaches EOF, the intent is aborted, the release
/// never happens, and the `VariantApplied` below never arrives.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn runtime_manual_switch_survives_outgoing_eof(#[future(awt)] manual_six: CreatedHls) {
    let segment_count: usize = 6;
    let server = manual_six;
    let init_gate = TestServerHelper::new()
        .await
        .register_init_gate(server.token(), 1);

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);
    // Subscribe before the bus is moved into the config so the hold event
    // cannot be missed between promote-side publish and watcher start.
    let mut hold_rx = bus.subscribe();

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .download_batch_size(segment_count * 2)
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = (
        AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
            .events(bus)
            .media_info(wav_info)
            .build(),
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create audio");

    let (audio, warmup_samples) =
        read_until_samples_blocking(audio, 8_192, "eof-race manual warmup").await;
    assert!(warmup_samples > 0, "warmup must produce some audio");

    wait_v0_fully_cached(&collector, segment_count).await;

    // Release the incoming's init only on the pipeline's own hold signal:
    // with the outgoing parked for the transition, the release timing can
    // no longer race the drain. Without the hold the wait times out at
    // quiescence and the gate stays closed - the deterministic red path.
    let gate = init_gate.clone();
    drop(spawn(async move {
        let held = wait_for_event(
            &mut hold_rx,
            "TransitionHold for Manual(1)",
            |ev| matches!(ev, TestEvent::Decoder(DecoderEvent::TransitionHold { .. })),
            Duration::from_secs(25),
        )
        .await;
        if held.is_ok() {
            gate.release();
        }
    }));

    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    let applied_before = collector.applied_transitions().len();
    handle
        .set_mode(AbrMode::manual(1))
        .expect("Manual(1) target must be valid");

    let (_audio, transition) = read_until_manual_applied(
        audio,
        &collector,
        applied_before,
        1,
        "eof-race manual transition",
        false,
    )
    .await;

    let transitions = collector.applied_transitions();
    let manual_applied = transitions[applied_before..].contains(&(1, AbrReason::ManualOverride));
    info!(
        ?transitions,
        ?transition,
        init_requested = init_gate.requested(),
        "H1: gated-incoming Manual click result"
    );

    assert!(
        manual_applied,
        "Manual(1) must survive the outgoing draining to EOF while variant 1 \
         is still constructing: the pending transition must hold the outgoing \
         (DecoderEvent::TransitionHold) instead of dying in the AtEof abort; \
         saw {transitions:?}, transition={transition:?}"
    );
}

/// MSW-3 regression: production bug from app.log (2026-05-17 15:26..15:27).
///
/// Sequence reproduced from the GUI smoke run:
/// 1. Cold start V0, play a bit, switch up to V3.
/// 2. Switch back to V0 - scheduler emits all remaining V0 segments, then
///    parks idle (peer fully cached).
/// 3. Seek somewhere (reader moves but no new fetches required - every
///    target segment is cached).
/// 4. `handle.set_mode(Manual(1))` - `GUI: set_mode accepted` logs, but
///    `commit_variant_switch` never fires. Every subsequent Manual click
///    is silently dropped - player keeps playing V0.
///
/// Existing `runtime_manual_switch_works_when_all_segments_cached` covers
/// bulk-cache + Manual but NOT the seek-in-the-middle case. The seek
/// re-runs the peer's `apply_seek_change` path which mutates state
/// without going through the ABR controller, masking the wake hook from
/// `on_mode_changed → tick`.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn runtime_manual_switch_works_after_cache_and_seek(#[future(awt)] manual_eight: CreatedHls) {
    let segment_count: usize = 8;
    let server = manual_eight;

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);

    // Manual(0) initial so Auto-decision does not fire an UpSwitch/
    // DownSwitch that races against the explicit Manual(1) below.
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .download_batch_size(segment_count * 2)
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    // Subscribe before the bus is moved into the config so the post-seek
    // `ReaderSeek` event is retained in the broadcast buffer for the
    // seek-settled wait below.
    let mut seek_rx = bus.subscribe();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .media_info(wav_info)
        .build();
    let config = (
        config,
        TrackConfig::builder()
            .audio_buffer_chunks(NonZeroUsize::new(4).expect("four buffer chunks"))
            .build(),
    );
    let audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create audio");

    // Tiny warmup on the blocking pool so the peer is pumping while
    // the current-thread runtime remains free to drive downloader tasks.
    let (mut audio, warmup_samples) =
        read_until_samples_blocking(audio, 8_192, "cache-and-seek manual warmup").await;
    assert!(warmup_samples > 0, "warmup must produce some audio");

    // Wait on the real prefetch state (one net fetch per v0 segment), not a
    // wall nap that collapses under flash and lets the assert below race the
    // download.
    wait_v0_fully_cached(&collector, segment_count).await;

    let v0_fetched = collector
        .segments()
        .iter()
        .filter(|s| s.variant == 0 && !s.cached)
        .count();
    assert!(
        v0_fetched >= segment_count,
        "all v0 segments must be cached before seek+Manual — \
         saw {v0_fetched}/{segment_count}"
    );

    // Seek into a cached region - this is the production trigger. The
    // peer's `apply_seek_change` resets the queue cursor, leaves the
    // peer parked (every target seg is cached), and (the bug) wipes
    // whatever invariant lets `on_mode_changed → tick → peer.wake()`
    // reach `apply_boundary_crossing → commit_variant_switch`.
    let half: f64 = (segment_count / 2).as_();
    let seek_target_secs = D.segment_duration_secs() * half;
    audio
        .seek(Duration::from_secs_f64(seek_target_secs))
        .expect("seek must succeed");

    // Wait on the real seek-applied signal - the reader byte cursor jump
    // (`HlsEvent::ReaderSeek`) - instead of a wall nap that collapses under
    // flash and lets `set_mode` fire before the peer has processed the seek
    // epoch bump (defeating the parked-after-seek repro precondition).
    wait_for_event(
        &mut seek_rx,
        "ReaderSeek after seek",
        |ev| matches!(ev, TestEvent::Hls(HlsEvent::ReaderSeek { .. })),
        Duration::from_secs(20),
    )
    .await
    .expect("ReaderSeek after seek");

    assert!(
        audio.decoded_frontier() < audio.duration().expect("finite WAV duration"),
        "the manual switch requires undecoded audio after the cached seek"
    );
    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    let applied_before = collector.applied_transitions().len();
    handle
        .set_mode(AbrMode::manual(1))
        .expect("Manual(1) target must be valid");

    let (_audio, transition) = read_until_manual_applied(
        audio,
        &collector,
        applied_before,
        1,
        "cache-and-seek manual transition",
        true,
    )
    .await;

    let transitions = collector.applied_transitions();
    let manual_applied = transitions[applied_before..].contains(&(1, AbrReason::ManualOverride));
    info!(
        ?transitions,
        ?transition,
        v0_fetched,
        seek_target_secs,
        "MSW-3: all-cached + seek + Manual click result"
    );

    assert!(
        manual_applied,
        "Manual(1) after all-cached prefetch + seek must fire VariantApplied \
         with ManualOverride, saw {transitions:?}, transition={transition:?}. Production regression: \
         after `audio.seek({seek_target_secs}s)` the peer parks and \
         subsequent `handle.set_mode(...)` no longer reaches \
         `commit_variant_switch` — observed in app.log 2026-05-17 \
         15:26:54..15:27:46 where six successive Manual clicks were \
         silently dropped after V1→V0 commit + bulk-cache + 3 seeks. \
         seek_target_secs={seek_target_secs}"
    );
}

/// Phase P.0' regression: production bug from app.log (2026-05-15).
///
/// Fast CDN delivery makes `record_bandwidth` report hundreds of Mbps. ABR
/// picks the highest variant (`up_hysteresis_ratio = 1.3`) and fires
/// `commit_variant_switch` on segment 1. Across codecs, sound drops and the
/// app crashes.
///
/// Default `AbrSettings` (`min_buffer_for_up_switch = 10s`) must gate
/// up-switches behind `AbrReason::BufferTooLowForUpSwitch` so boundary 1
/// emits no `VariantApplied`. Fixture: 3 same-codec AAC variants on
/// `CreatedHls` with no delay rules.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn auto_does_not_up_switch_on_first_boundary_with_defaults(
    #[future(awt)] first_boundary: CreatedHls,
) {
    let server = first_boundary;

    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = EventCollector::new(&bus);

    // Crucially: NO `with_settings(abr_fast())` - production defaults.
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(auto(0))
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .media_info(wav_info)
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");

    // Read until the reader itself enters segment 1. The read pump runs on the
    // blocking pool so it cannot park the current-thread runtime that drives
    // the HLS producer tasks.
    let mut audio = audio;
    let mut samples = 0u64;
    while !collector.reader_reached_segment(1) {
        let (next_audio, step) =
            read_one_chunk_blocking(audio, "auto defaults first-boundary read").await;
        audio = next_audio;
        samples += step.samples;
        assert!(
            !step.saw_eof,
            "test reached EOF before the reader crossed the first segment boundary"
        );
    }
    drop(audio);

    let switches = collector.switch_count();
    let segments = collector.segments();
    let v0_seen = segments.iter().filter(|s| s.variant == 0).count();
    info!(
        switches,
        v0_seen, samples, "P.0': auto-switch frequency under prod defaults"
    );

    assert!(
        samples > 0,
        "test must produce audio before evaluating ABR aggressiveness"
    );
    assert_eq!(
        switches, 0,
        "ABR Auto must not commit a variant switch within the first \
         two segments of playback under default settings — saw \
         {switches} VariantApplied event(s). Prod symptom: aggressive \
         cross-codec jump on the first boundary."
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchTrace {
    Request(usize),
    Applied(usize),
    Decoder(AudioCodec),
    SegmentGet(RequestId, usize, usize),
    SegmentDone(RequestId, usize),
}

fn switch_trace(rx: &mut EventReceiver<TestEvent>) -> Vec<(u64, SwitchTrace)> {
    use kithara::platform::tokio::sync::broadcast::error::TryRecvError;
    let mut trace = Vec::new();
    let mut requests: HashMap<RequestId, usize> = HashMap::new();
    loop {
        let envelope = match rx.try_recv() {
            Ok(envelope) => envelope,
            Err(TryRecvError::Lagged(lost)) => panic!("event ring lagged by {lost}"),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        };
        let sequence = envelope.meta.seq;
        let step = match envelope.event {
            TestEvent::Abr(AbrEvent::ModeChanged {
                mode: AbrMode::Manual(target),
            }) => SwitchTrace::Request(target.get()),
            TestEvent::Abr(AbrEvent::VariantApplied { to, .. }) => SwitchTrace::Applied(to.get()),
            TestEvent::Decoder(DecoderEvent::DecoderChanged {
                cause: DecoderChangeCause::VariantSwitch,
                codec: Some(codec),
                ..
            }) => SwitchTrace::Decoder(codec),
            TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                request_id,
                url,
                method: RequestMethod::Get,
                ..
            }) => {
                let Some((variant, segment)) = parse_segment_url(url.as_str()) else {
                    continue;
                };
                requests.insert(request_id, variant);
                SwitchTrace::SegmentGet(request_id, variant, segment)
            }
            TestEvent::Downloader(DownloaderEvent::RequestCompleted { request_id, .. }) => {
                let Some(variant) = requests.remove(&request_id) else {
                    continue;
                };
                SwitchTrace::SegmentDone(request_id, variant)
            }
            _ => continue,
        };
        trace.push((sequence, step));
    }
    trace
}

fn trace_sequence(trace: &[(u64, SwitchTrace)], step: SwitchTrace) -> u64 {
    trace
        .iter()
        .find(|(_, candidate)| *candidate == step)
        .map_or_else(
            || panic!("missing {step:?} in {trace:?}"),
            |(sequence, _)| *sequence,
        )
}

fn flac_landing(trace: &[(u64, SwitchTrace)]) -> Option<(u64, RequestId, usize)> {
    trace
        .iter()
        .filter_map(|(sequence, step)| match step {
            SwitchTrace::SegmentGet(request, RAPID_FLAC, segment) => {
                Some((*sequence, *request, *segment))
            }
            _ => None,
        })
        .min_by_key(|(sequence, _, _)| *sequence)
}

fn assert_rapid_switch_trace(trace: &[(u64, SwitchTrace)]) {
    let published = trace_sequence(trace, SwitchTrace::Applied(RAPID_FLAC));
    let sibling_request = trace_sequence(trace, SwitchTrace::Request(RAPID_SIBLING));
    let installed = trace_sequence(trace, SwitchTrace::Decoder(AudioCodec::Flac));
    let (landing, held, segment) = flac_landing(trace).expect("the FLAC switch fetches a segment");
    let fetched = trace_sequence(trace, SwitchTrace::SegmentDone(held, RAPID_FLAC));
    let lowest = trace
        .iter()
        .filter_map(|(_, step)| match step {
            SwitchTrace::SegmentGet(_, RAPID_FLAC, index) => Some(*index),
            _ => None,
        })
        .min();
    info!(landing, fetched, segment, "rapid switch landing");
    assert_eq!(
        Some(segment),
        lowest,
        "the first FLAC GET must start the fetched segment range: {trace:?}"
    );
    assert!(
        landing < fetched && landing < published,
        "the held FLAC GET must be requested before its completion and the \
         FLAC publication: {trace:?}"
    );
    assert!(
        published < sibling_request && sibling_request < installed,
        "the FLAC publication must precede the sibling request and the \
         request the FLAC decoder installation: {trace:?}"
    );
}

struct SiblingRequestTap {
    armed: Mutex<Option<AbrHandle>>,
    committed: Mutex<Vec<Option<usize>>>,
}

impl EventTap for SiblingRequestTap {
    fn record(&self, record: EventRecord) {
        if record.topic != AbrEvent::TOPIC || record.kind != "VariantApplied" {
            return;
        }
        let armed = self.armed.lock().take();
        let Some(handle) = armed else {
            return;
        };
        self.committed.lock().push(handle.current_variant_index());
        handle
            .set_mode(AbrMode::manual(RAPID_SIBLING))
            .expect("the AAC sibling is a ladder variant");
    }
}

#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Quick),
    hang_timeout_secs(1),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
async fn rapid_cross_codec_then_same_codec_switch_no_false_eof() {
    let started = WallInstant::now();
    let server = serve(rapid_switch_ladder()).await;
    let url = server.master_url();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let tap = Arc::new(SiblingRequestTap {
        armed: Mutex::new(None),
        committed: Mutex::new(Vec::new()),
    });
    let bus = EventBus::with_tap(8192, tap.clone());
    let collector = Arc::new(EventCollector::new(&bus));

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");

    let (mut audio, warmup) =
        read_until_samples_blocking(audio, RAPID_WARMUP_SAMPLES, "rapid switch warmup").await;
    let duration = audio.duration().expect("finite ladder duration");
    let spec = audio.spec();
    let frames_per_second = u64::from(spec.sample_rate.get());
    let channels = u64::from(spec.channels());
    let segments = u64::try_from(RAPID_SEGMENTS).expect("segments fit");
    let content_frames = RAPID_SEGMENT_FRAMES * segments;
    let padding_frames = AAC_ENCODER_DELAY_FRAMES
        + RAPID_JOINS * AAC_PACKET_FRAMES
        + segments * frames_per_second / 1_000;
    let phase_samples = RAPID_SEGMENT_FRAMES * channels / 2;
    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    assert_eq!(handle.current_variant_index(), Some(0));
    assert!(collector.applied_transitions().is_empty());

    let mut order = audio.event_bus().subscribe();
    *tap.armed.lock() = Some(handle.clone());
    handle
        .set_mode(AbrMode::manual(RAPID_FLAC))
        .expect("the FLAC variant is a ladder variant");
    let settled = Arc::clone(&collector);
    let (mut audio, cross) = spawn_blocking(move || {
        let stats = read_phase_until(&mut audio, phase_samples, "cross-codec transition", || {
            settled
                .applied_transitions()
                .contains(&(RAPID_FLAC, AbrReason::ManualOverride))
        });
        (audio, stats)
    })
    .await
    .expect("read");
    let settled = Arc::clone(&collector);
    let (mut audio, sibling) = spawn_blocking(move || {
        let stats = read_phase_until(&mut audio, phase_samples, "same-codec transition", || {
            settled
                .applied_transitions()
                .contains(&(RAPID_SIBLING, AbrReason::ManualOverride))
        });
        (audio, stats)
    })
    .await
    .expect("read");
    let (_audio, tail, end) = spawn_blocking(move || {
        let tail = read_to_eof(&mut audio);
        let end = audio.position();
        (audio, tail, end)
    })
    .await
    .expect("read");

    let decoded_frames = (warmup + cross.samples + sibling.samples + tail) / channels;
    let trace = switch_trace(&mut order);
    let content_end = Duration::from_nanos(content_frames * 1_000_000_000 / frames_per_second);
    let padding = Duration::from_nanos(padding_frames * 1_000_000_000 / frames_per_second);
    info!(
        warmup,
        ?cross,
        ?sibling,
        tail,
        ?end,
        ?duration,
        decoded_frames,
        content_frames,
        padding_frames,
        ?trace,
        "rapid switch result"
    );

    let committed = tap.committed.lock().clone();
    assert_eq!(committed, [Some(RAPID_FLAC)]);
    assert_eq!(
        collector.applied_transitions(),
        [
            (RAPID_FLAC, AbrReason::ManualOverride),
            (RAPID_SIBLING, AbrReason::ManualOverride)
        ]
    );
    assert_eq!(handle.current_variant_index(), Some(RAPID_SIBLING));
    assert!(!cross.saw_eof, "EOF before the FLAC switch applied");
    assert!(!sibling.saw_eof, "EOF before the sibling switch applied");
    assert_eq!(collector.dropped_events(), 0);
    assert_rapid_switch_trace(&trace);
    assert!(
        decoded_frames.abs_diff(content_frames) <= padding_frames,
        "the stream must decode to the ladder end: {decoded_frames} decoded, \
         {content_frames} content and {padding_frames} permitted frames"
    );
    assert!(
        end.abs_diff(content_end) <= padding,
        "the stream must end at the ladder end: {end:?} against {content_end:?}"
    );
    assert!(
        started.elapsed() <= RAPID_WALL_BUDGET,
        "the rapid switch must finish within one second"
    );
}

/// Production replay (app.log 2026-05-16): FLAC near EOF, seek to ~25%,
/// switch to lower-bitrate AAC, then premature `decoder_next_chunk_safe: Eof`.
///
/// 1. Auto(0) starts on the highest AAC variant.
/// 2. Play near track end with `OfflinePlayer` (real-time CPAL cadence).
/// 3. Backwards seek to ~25% of the track.
/// 4. `Manual(low_variant)` downswitches same-codec AAC without recreate.
/// 5. Continue rendering and assert sustained samples past `EndOfStream`.
///
/// Uses packaged AAC fmp4 with `DelayRule` on the high variant so reads land
/// mid-segment on lq clicks.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Heavy),
    hang_timeout_secs(15),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
#[case::sw(platform = not(android), DecoderBackend::Symphonia)]
#[case::android(platform = android, DecoderBackend::default())]
#[case::hw(platform = apple, DecoderBackend::Apple)]
async fn play_seek_back_then_same_codec_downswitch_no_premature_eof(
    #[case] backend: DecoderBackend,
    #[future(awt)] retained_mixed: CreatedHls,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

    let server = retained_mixed;
    let url = server.master_url();
    // The mixed-codec ladder: variants 0..2 AAC (mp4a.40.2), variant 3 FLAC.
    // The duration of every variant ≈ 220 s. We start on the top AAC (v=2)
    // so we can downswitch to the bottom one (v=0) for the same-codec
    // scenario.

    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);
    let collector = Arc::new(EventCollector::new(&bus));

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(2))
        .build();

    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(backend)
                .build(),
        )
        .build();
    let audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");
    let mut audio = with_blocking_reads(audio);

    // Reader cadence is driven by decoded sample targets, not wall-clock
    // deadlines. Slower scheduling can add `Pending` and delay the outer test
    // timeout, but it must not change which state transition wins.

    // Phase 1 - play near end. Track ≈ 220 s; pump 180 s of decoded
    // audio so the seek-back step targets a position well before the
    // current playback head.
    let (mut audio, phase1) = spawn_blocking(move || {
        let target_samples_phase1: u64 = 180 * 44_100;
        let stats = read_phase_until_samples(&mut audio, target_samples_phase1, "phase 1");
        (audio, stats)
    })
    .await
    .expect("phase 1 join");
    info!(?phase1, "phase 1 done");
    assert!(
        phase1.samples > 4 * 44_100,
        "phase 1 must produce at least a few seconds of audio, \
         stats={phase1:?}, audio_trace={:?}",
        collector.audio_trace()
    );

    // Phase 2 - seek backwards to ~25 % of the track (~55 s).
    audio
        .seek(Duration::from_secs(55))
        .expect("seek backwards must succeed");

    // Pump some samples so the post-seek decoder lands mid-segment
    // before the downswitch fires.
    let (mut audio, phase2) = spawn_blocking(move || {
        let stats = read_phase_until_samples(&mut audio, 2 * 44_100, "phase 2");
        (audio, stats)
    })
    .await
    .expect("phase 2 join");
    info!(?phase2, "phase 2 done");
    assert!(
        !phase2.saw_eof,
        "unexpected EOF during phase 2 post-seek read, stats={phase2:?}, \
         targets={:?}, audio_trace={:?}",
        collector.applied_targets(),
        collector.audio_trace()
    );

    // Phase 3 - same-codec downswitch shq (v=2, 270 kbps) -> slq
    // (v=0, 66 kbps). Both are mp4a.40.2, no cross-codec fence, no
    // decoder recreate.
    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    handle
        .set_mode(AbrMode::manual(0))
        .expect("Manual(0) (slq AAC) target valid");

    // Phase 4 - pump sustained playback post-switch. Bug repro: decoder
    // emits a false `decoder_next_chunk_safe: Eof` ~hundreds of KB after the
    // switch and `handle_decode_eof` surfaces it as terminal EOS.
    //
    // Bound by a SAMPLE TARGET, not a wall clock: after a seek to 55 s the
    // track still has ~165 s ahead, so a real-time-only loop would (under
    // flash, where parked reads collapse real time) read the whole tail and
    // hit a *legitimate* end-of-track EOF - indistinguishable from the bug.
    // Capping at `phase4_target` (≈ 11 s of audio) keeps us far short of the
    // true tail: any `Eof` before the cap is the premature/false EOS the
    // contract guards against, and is still recorded in `saw_eof`.
    //
    // The sample target alone does not bound this window either: the outgoing
    // variant is warm after phase 1, so those samples come out in less
    // wall-clock time than the incoming variant needs for a single fetch, and
    // the phase can close before the switch has issued one request. It runs
    // until the switch is seen as well.
    let phase4_target: u64 = 500_000;
    let switch_seen = Arc::clone(&collector);
    let phase4 = spawn_blocking(move || {
        read_phase_until(&mut audio, phase4_target, "phase 4", || {
            switch_seen.applied_targets().contains(&0)
        })
    })
    .await
    .expect("phase 4 join");

    let targets = collector.applied_targets();
    let audio_trace = collector.audio_trace();
    info!(
        ?targets,
        ?audio_trace,
        ?phase1,
        ?phase2,
        ?phase4,
        "repro result"
    );

    // `audio_trace` says nothing about the transition: its filter admits four
    // audio events, none of which the variant-transition path publishes. The
    // two that discriminate are the variant tags on segment reads - an entry
    // for the target variant means the incoming session was created and read,
    // so the transition started and failed to commit, while only source-variant
    // entries mean the incoming reader never opened - and the raw event tail,
    // which shows whether the intent reached the ABR state at all and whether a
    // decision was skipped while the seek held the lock.
    let reader_segments = collector.reader_segments();
    let event_tail = collector.event_tail();
    assert!(
        targets.contains(&0),
        "Manual(0) (slq AAC) must publish VariantApplied, saw: {targets:?}, \
         phase4={phase4:?}, reader_segments={reader_segments:?}, \
         event_tail={event_tail:?}, audio_trace={audio_trace:?}"
    );

    // Bug surfaces as samples_phase4 ≪ expected. 10 s @ 44.1 kHz
    // stereo ≈ 882 000 samples if playback continues. In prod
    // (app.log 2026-05-16 09:42:28) decoder produced ~95 K samples
    // after the switch then EOS; threshold above that exposes the
    // regression.
    assert!(
        !phase4.saw_eof,
        "phase 4 EOF after same-codec downswitch — false EOS bug \
         (app.log 2026-05-16 09:42:28). stats={phase4:?}, \
         targets={targets:?}, audio_trace={audio_trace:?}"
    );
    assert!(
        phase4.samples > 300_000,
        "phase 4 (post same-codec downswitch) must yield sustained \
         playback. stats={phase4:?}, targets={targets:?}, \
         audio_trace={audio_trace:?}"
    );
}

#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Heavy),
    hang_timeout_secs(5),
    tracing("kithara_abr=debug,kithara_hls=debug,kithara_audio=debug")
)]
#[case::sw_same_codec_aac_low_to_high(platform = not(android), DecoderBackend::Symphonia, 2usize)]
#[case::sw_same_codec_aac_low_to_high_android(platform = android, DecoderBackend::default(), 2usize)]
#[case::sw_cross_codec_aac_to_flac(platform = not(android), DecoderBackend::Symphonia, 3usize)]
#[case::sw_cross_codec_aac_to_flac_android(platform = android, DecoderBackend::default(), 3usize)]
#[case::hw_same_codec_aac_low_to_high(platform = apple, DecoderBackend::Apple, 2usize)]
#[case::hw_cross_codec_aac_to_flac(platform = apple, DecoderBackend::Apple, 3usize)]
async fn seek_backwards_after_manual_switch_to_uncached_variant_does_not_hang(
    #[case] backend: DecoderBackend,
    #[case] target_variant: usize,
    #[future(awt)] retained_mixed: CreatedHls,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

    let server = retained_mixed;
    let url = server.master_url();

    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let bus = EventBus::new(8192);

    let applied_targets: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let applied_bg = Arc::clone(&applied_targets);
    let mut applied_rx = bus.subscribe();
    spawn(async move {
        loop {
            match applied_rx.recv().await.map(|env| env.event) {
                Ok(TestEvent::Abr(AbrEvent::VariantApplied { to, .. })) => {
                    applied_bg.lock().push(to.get());
                }
                Ok(_) => {}
                Err(kithara::platform::tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    continue;
                }
                Err(kithara::platform::tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(fixture_cache_capacity(&[&server]))
                .build(),
        )
        .pools(pools.clone())
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .build();

    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(backend)
                .build(),
        )
        .build();
    let mut audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .expect("create audio");
    audio = with_blocking_reads(audio);

    let (mut audio, samples_phase1) = spawn_blocking(move || {
        let target_position = Duration::from_secs(50);
        let mut samples = 0u64;
        let mut buf = vec![0f32; 4096 * 2];
        let deadline = Instant::now() + Duration::from_secs(20);
        while audio.position() < target_position && Instant::now() < deadline {
            match audio.read(&mut buf) {
                Ok(ReadOutcome::Frames { count, .. }) => samples += count.get() as u64,
                Ok(ReadOutcome::Pending { .. }) => {}
                Ok(ReadOutcome::Eof { .. }) => break,
                Err(e) => panic!("phase 1 decode error: {e}"),
            }
        }
        (audio, samples)
    })
    .await
    .expect("phase 1 join");

    assert!(
        audio.position() >= Duration::from_secs(50),
        "backwards seek requires 50 seconds of pre-roll, actual={:?}",
        audio.position()
    );

    let handle = audio
        .abr_handle()
        .expect("HLS stream must expose AbrHandle");
    handle
        .set_mode(AbrMode::manual(target_variant))
        .expect("Manual target valid");

    audio
        .seek(Duration::from_secs(37))
        .expect("seek to 37 s must succeed");

    let (samples_phase4, saw_eof_phase4) = spawn_blocking(move || {
        let mut samples = 0u64;
        let mut saw_eof = false;
        let mut buf = vec![0f32; 4096 * 2];
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline && samples < 2 * 44_100 {
            match audio.read(&mut buf) {
                Ok(ReadOutcome::Frames { count, .. }) => samples += count.get() as u64,
                Ok(ReadOutcome::Pending { .. }) => {}
                Ok(ReadOutcome::Eof { .. }) => {
                    saw_eof = true;
                    break;
                }
                Err(e) => panic!("phase 4 decode error: {e}"),
            }
        }
        (samples, saw_eof)
    })
    .await
    .expect("phase 4 join");

    let targets = applied_targets.lock().clone();
    info!(
        ?backend,
        target_variant,
        samples_phase1,
        samples_phase4,
        saw_eof_phase4,
        ?targets,
        "seek_backwards_after_switch_to_uncached repro result"
    );

    assert!(
        !saw_eof_phase4,
        "unexpected EOF after backwards seek to 37 s and Manual({target_variant}), samples={samples_phase4}"
    );
    assert!(
        samples_phase4 > 0,
        "backwards seek to 37 s after Manual({target_variant}) must yield PCM, got {samples_phase4}"
    );
}
