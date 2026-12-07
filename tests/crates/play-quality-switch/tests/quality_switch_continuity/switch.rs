use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    abr::{AbrHandle, AbrMode},
    assets::{AssetStore, StorageBackend},
    audio::{DecoderBackend as DecoderBackendKind, DecoderChangeCause, DecoderEvent},
    decode::DecoderBackend,
    effects::{Ceiling, LimiterConfig},
    events::{EventBus, EventReceiver},
    host::{HostConfig, HostSettings},
    platform::{
        time::{Duration, Instant, WallInstant, sleep},
        tokio::sync::broadcast::error::TryRecvError,
    },
    play::{ResourceConfig, ResourceSrc},
    signal::AudioSpec,
    stream::AudioCodec,
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    event::TestEvent,
    fixture_protocol::{
        GaplessEncoding, PackagedAudioRequest, PackagedAudioSource, PackagedAudioVariantOverride,
        PackagedSignal,
    },
    offline::{OfflinePlayer, OfflinePlayerOptions},
};
use num_traits::ToPrimitive;

use crate::bufpool_ext::{TestPools, pools};

pub(super) const SAMPLE_RATE: u32 = 44_100;
pub(super) const CHANNELS: u16 = 2;
pub(super) const BLOCK_FRAMES: usize = 512;
pub(super) const MAX_SWITCH_FRAMES: usize = 44_100;
pub(super) const SINE_HZ: f64 = 441.0;
const SEGMENT_SECS: f64 = 0.5;
const SEGMENTS_PER_VARIANT: usize = 16;
const VARIANT_COUNT: usize = 3;
// Each encoded variant can add one tail segment and has one init resource.
pub(super) const FIXTURE_RESOURCE_CAPACITY: usize = VARIANT_COUNT * (SEGMENTS_PER_VARIANT + 2);
pub(super) const REQUEST_AT_SECS: f64 = 0.5;
pub(super) const ACTIVE_SAMPLE_THRESHOLD: f32 = 1.0e-3;
pub(super) const ORACLE_RATIO: f32 = 3.0;
pub(super) const ORACLE_SLACK: f32 = 2.0e-3;
pub(super) const COCHLEA_WINDOW_MS: f64 = 20.0;

pub(super) const AAC_LOW: usize = 0;
pub(super) const AAC_HIGH: usize = 1;
pub(super) const FLAC: usize = 2;

pub(super) fn longest_silent_run(samples: &[f32]) -> usize {
    let mut current = 0usize;
    let mut longest = 0usize;
    for frame in samples.chunks_exact(usize::from(CHANNELS)) {
        if frame
            .iter()
            .all(|sample| sample.abs() <= ACTIVE_SAMPLE_THRESHOLD)
        {
            current = current.saturating_add(1);
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

/// Every ordered pair of the fixture's variants. A switch is characterised by
/// what changes across it — bitrate only, codec only, or both at once — so
/// covering a subset leaves the sharpest combinations (the two-step
/// `aac-low` <-> `flac`, which changes codec *and* jumps two quality steps)
/// untested.
pub(super) const TRANSITIONS: [Transition; 6] = [
    Transition::new("aac-low-to-aac-high", AAC_LOW, AAC_HIGH),
    Transition::new("aac-high-to-aac-low", AAC_HIGH, AAC_LOW),
    Transition::new("aac-to-flac", AAC_HIGH, FLAC),
    Transition::new("flac-to-aac", FLAC, AAC_HIGH),
    Transition::new("aac-low-to-flac", AAC_LOW, FLAC),
    Transition::new("flac-to-aac-low", FLAC, AAC_LOW),
];

#[derive(Clone, Copy, Debug)]
pub(super) struct Transition {
    pub(super) label: &'static str,
    pub(super) from: usize,
    pub(super) to: usize,
}

impl Transition {
    pub(super) const fn new(label: &'static str, from: usize, to: usize) -> Self {
        Self { label, from, to }
    }
}

/// How a render consumes the blocks it pulls from the player.
#[derive(Clone, Copy, Debug)]
enum Consumer {
    /// Paced at playback speed and never waiting on decode: an underrun is
    /// heard, as a device would hear it. The switch under test renders this way.
    RealTime,
    /// Waits on decode and never sleeps: a no-switch reference whose PCM, not
    /// its timing, is what the switch is compared against.
    Reference,
}

impl Consumer {
    async fn render(
        self,
        player: &mut OfflinePlayer,
        pacer: &mut Pacer,
        frames: usize,
    ) -> Vec<f32> {
        match self {
            Self::RealTime => render_paced(player, pacer, frames).await,
            Self::Reference => player.render(frames).await,
        }
    }
}

/// Playback clock of one consumer: when its next block is due. A block taken
/// on time is due one period after the previous one however long rendering it
/// took; a block taken late is due one period after it was taken, because a
/// device callback that missed its deadline is not followed by a burst of
/// callbacks making up for it.
#[derive(Debug, Default)]
pub(super) struct Pacer {
    due: Option<Instant>,
}

pub(super) struct PreparedPlayer {
    pub(super) player: OfflinePlayer,
    pub(super) abr: AbrHandle,
    pub(super) events: EventReceiver<TestEvent>,
    pub(super) pacer: Pacer,
    pub(super) capture_frame: i64,
}

impl PreparedPlayer {
    pub(super) async fn close(self) {
        let Self {
            player,
            abr,
            events,
            pacer: _,
            capture_frame: _,
        } = self;
        drop(abr);
        drop(events);
        player.close().await;
    }
}

#[derive(Debug)]
pub(super) struct SwitchRender {
    pub(super) samples: Vec<f32>,
    pub(super) capture_frame: i64,
    pub(super) applied_frame: usize,
    pub(super) target_decoder_frame: usize,
}

#[derive(Debug)]
pub(super) struct ControlRender {
    pub(super) samples: Vec<f32>,
    pub(super) capture_frame: i64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DecoderObservation {
    pub(super) frame_end: usize,
    pub(super) backend: DecoderBackendKind,
    pub(super) cause: DecoderChangeCause,
    pub(super) codec: Option<AudioCodec>,
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
    pub(super) variant: Option<u32>,
}

pub(super) fn fixture() -> HlsFixtureBuilder {
    fixture_with_signal(PackagedSignal::Sine { freq_hz: SINE_HZ })
}

pub(super) fn fixture_with_signal(signal: PackagedSignal) -> HlsFixtureBuilder {
    fixture_with_encoding(signal, GaplessEncoding::None)
}

pub(super) fn fixture_with_encoding(
    signal: PackagedSignal,
    gapless_encoding: GaplessEncoding,
) -> HlsFixtureBuilder {
    HlsFixtureBuilder::new()
        .variant_count(VARIANT_COUNT)
        .variant_bandwidths(vec![64_000, 256_000, 768_000])
        .segments_per_variant(SEGMENTS_PER_VARIANT)
        .segment_duration_secs(SEGMENT_SECS)
        .packaged_audio(PackagedAudioRequest {
            codec: AudioCodec::AacLc,
            gapless_encoding,
            bit_rate: Some(64_000),
            encoder_delay: None,
            start_frame: None,
            timescale: Some(SAMPLE_RATE),
            trailing_delay: None,
            source: PackagedAudioSource::Signal(signal),
            variant_overrides: vec![
                PackagedAudioVariantOverride {
                    bit_rate: Some(256_000),
                    variant: AAC_HIGH,
                    ..Default::default()
                },
                PackagedAudioVariantOverride {
                    bit_rate: Some(768_000),
                    codec: Some(AudioCodec::Flac),
                    variant: FLAC,
                    ..Default::default()
                },
            ],
            channels: CHANNELS,
            sample_rate: SAMPLE_RATE,
        })
}

fn variant_codec(variant: usize) -> AudioCodec {
    if variant == FLAC {
        AudioCodec::Flac
    } else {
        AudioCodec::AacLc
    }
}

fn decoder_backend_kind(backend: DecoderBackend) -> DecoderBackendKind {
    match backend {
        #[cfg(not(target_os = "android"))]
        DecoderBackend::Symphonia => DecoderBackendKind::Symphonia,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        DecoderBackend::Apple => DecoderBackendKind::Apple,
        #[cfg(target_os = "android")]
        DecoderBackend::Android => DecoderBackendKind::Android,
        _ => panic!("unsupported decoder backend in native quality-switch test: {backend:?}"),
    }
}

pub(super) fn source_frame(position: f64, label: &str) -> i64 {
    let exact = position * f64::from(SAMPLE_RATE);
    let frame = exact
        .round()
        .to_u64()
        .expect("source frame fits an unsigned frame coordinate");
    let spec = AudioSpec::new(CHANNELS, NonZeroU32::new(SAMPLE_RATE).expect("sample rate"));
    assert_eq!(
        position,
        spec.duration_for(frame).expect("frame time").as_secs_f64(),
        "{label} capture position is not an integer source frame: position={position:.12}s, frame={exact:.9}",
    );
    i64::try_from(frame).expect("validated source frame fits signed frame coordinates")
}

/// Source frame every render captures at: the first whole render block at or
/// after [`REQUEST_AT_SECS`], so the capture sits on the block grid the warm-up
/// loop advances by.
fn capture_frame_target() -> i64 {
    let request = REQUEST_AT_SECS * f64::from(SAMPLE_RATE);
    let blocks = (request / BLOCK_FRAMES.to_f64().expect("render block fits f64")).ceil();
    let frames = blocks * BLOCK_FRAMES.to_f64().expect("render block fits f64");
    frames
        .to_i64()
        .expect("capture frame target fits the source frame index")
}

pub(super) fn observation_frames() -> usize {
    usize::try_from(SAMPLE_RATE)
        .expect("fixture sample rate fits usize")
        .saturating_mul(5)
        / 2
}

/// Audio the observation window must still hold after the target decoder
/// takes over, so a shorter window can never compare only pre-switch PCM.
pub(super) fn heard_after_switch_frames() -> usize {
    usize::try_from(SAMPLE_RATE).expect("fixture sample rate fits usize")
}

fn target_pcm_frames() -> usize {
    usize::try_from(SAMPLE_RATE).expect("fixture sample rate fits usize") / 4
}

pub(super) fn drain_decoder_events(
    events: &mut EventReceiver<TestEvent>,
    frame_end: usize,
) -> Vec<DecoderObservation> {
    drain_decoder_lifecycle(events, frame_end).changes
}

/// Decoder lifecycle events drained after one rendered block.
pub(super) struct DecoderLifecycle {
    pub(super) changes: Vec<DecoderObservation>,
    /// The decoder parked its playing generation for a pending variant transition.
    pub(super) held: bool,
}

pub(super) fn drain_decoder_lifecycle(
    events: &mut EventReceiver<TestEvent>,
    frame_end: usize,
) -> DecoderLifecycle {
    let mut decoder_events = Vec::new();
    let mut held = false;
    loop {
        let envelope = match events.try_recv() {
            Ok(envelope) => envelope,
            Err(TryRecvError::Empty) => break,
            Err(error) => {
                panic!("decoder event stream became unreliable at frame {frame_end}: {error}")
            }
        };
        match envelope.event {
            TestEvent::Decoder(DecoderEvent::DecoderChanged {
                backend,
                cause,
                codec,
                sample_rate,
                channels,
                variant,
                ..
            }) => decoder_events.push(DecoderObservation {
                frame_end,
                backend,
                cause,
                codec,
                sample_rate,
                channels,
                variant,
            }),
            TestEvent::Decoder(DecoderEvent::TransitionHold { .. }) => held = true,
            _ => {}
        }
    }
    DecoderLifecycle {
        changes: decoder_events,
        held,
    }
}

pub(super) fn assert_initial_decoder(
    decoder_events: &[DecoderObservation],
    initial_variant: usize,
    backend: DecoderBackend,
    label: &str,
) {
    let expected_variant = u32::try_from(initial_variant).expect("fixture variant fits u32");
    assert_eq!(
        decoder_events.len(),
        1,
        "{label} must observe exactly one initial decoder lifecycle event: {decoder_events:?}",
    );
    let event = decoder_events[0];
    assert_eq!(
        event.backend,
        decoder_backend_kind(backend),
        "{label} backend"
    );
    assert_eq!(event.cause, DecoderChangeCause::Initial, "{label} cause");
    assert_eq!(
        event.codec,
        Some(variant_codec(initial_variant)),
        "{label} codec",
    );
    assert_eq!(event.sample_rate, SAMPLE_RATE, "{label} sample rate");
    assert_eq!(event.channels, CHANNELS, "{label} channels");
    assert_eq!(event.variant, Some(expected_variant), "{label} variant");
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn prepare_player(
    master_url: &url::Url,
    initial_variant: usize,
    backend: DecoderBackend,
    label: &str,
    consumer: Consumer,
) -> PreparedPlayer {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let bus = EventBus::new(1_024);
    let mut events = bus.subscribe();
    let downloader = TestServerHelper::new().await.modeled_downloader();
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(FIXTURE_RESOURCE_CAPACITY).expect("fixture resources"))
        .build();
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
        ResourceSrc::parse(master_url.as_str()).expect("fixture master URL must be valid"),
    )
    .store(store)
    .downloader(downloader)
    .decoder(
        kithara::audio::AudioDecoderConfig::builder()
            .backend(backend)
            .build(),
    )
    .initial_abr_mode(AbrMode::manual(initial_variant))
    .events(bus)
    .build();
    // WHY: The fixture sine peaks at full scale, so its inter-sample reconstruction
    // can exceed a unity ceiling. Keep it below the limiter while measuring playback.
    let mut player = OfflinePlayer::with_options(
        OfflinePlayerOptions::builder()
            .block_on_underrun(matches!(consumer, Consumer::Reference))
            .build(),
        HostConfig::offline(pools())
            .settings(
                HostSettings::builder()
                    .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate is non-zero"))
                    .build(),
            )
            .limiter(LimiterConfig::builder().ceiling(Ceiling::MAX).build())
            .build(),
    )
    .await;
    player
        .set_volume(0.9)
        .await
        .expect("the player takes the volume");
    let id = player.load_config(config).await;
    player
        .render_until_current(
            id,
            BLOCK_FRAMES,
            WallInstant::now() + kithara_integration_tests::offline::LOCAL_LOAD_DEADLINE,
        )
        .await;
    let abr = player
        .player()
        .current_abr_handle()
        .unwrap_or_else(|| panic!("{label} HLS resource must expose an ABR handle"));

    // Render to a capture point fixed in *frames*, not to whichever frame the
    // warm-up happens to stop on. A cold start can hand back a short block, and
    // then the capture drifts off the block grid by however much the pipeline
    // owed — which turns "every render captures the same source frame" from a
    // property of the fixture into a property of the host's load. Every render
    // now asks for exactly the frames still missing, so it lands on
    // `capture_frame` whatever the pipeline did on the way there.
    let capture_frame = capture_frame_target();
    let mut pacer = Pacer::default();
    let deadline = WallInstant::now() + Duration::from_secs(15);
    let mut active_blocks = 0usize;
    let mut decoder_events = drain_decoder_events(&mut events, 0);
    loop {
        hang_tick!();
        let before = player.position();
        let rendered = source_frame(player.position(), label);
        let remaining = capture_frame.saturating_sub(rendered);
        let request = usize::try_from(remaining)
            .unwrap_or(BLOCK_FRAMES)
            .min(BLOCK_FRAMES);
        let block = consumer
            .render(&mut player, &mut pacer, request.max(1))
            .await;
        if player.position() > before {
            hang_reset!();
        }
        decoder_events.extend(drain_decoder_events(&mut events, 0));
        if block
            .iter()
            .any(|sample| sample.abs() > ACTIVE_SAMPLE_THRESHOLD)
        {
            active_blocks = active_blocks.saturating_add(1);
        } else {
            active_blocks = 0;
        }
        if abr.current_variant_index() == Some(initial_variant)
            && source_frame(player.position(), label) >= capture_frame
            && active_blocks >= 2
        {
            break;
        }
        assert!(
            WallInstant::now() <= deadline,
            "timed out preparing {label}: initial={initial_variant}, current={:?}, position={:.3}",
            abr.current_variant_index(),
            player.position(),
        );
    }

    assert_initial_decoder(&decoder_events, initial_variant, backend, label);
    assert_eq!(
        source_frame(player.position(), label),
        capture_frame,
        "{label} warm-up must stop exactly on the capture frame",
    );
    PreparedPlayer {
        player,
        abr,
        events,
        pacer,
        capture_frame,
    }
}

/// Consume one block and wait until the audio it ends on is due on the
/// modelled playback clock, as a device callback would: a slow render eats
/// into the block's period instead of stretching the playback.
///
/// The guard is what puts that advance on the same clock as everything else
/// this test observes. Fixture delays already burn virtual time
/// (`TestServerState::delay_response`), and the decode worker is a registered pacer, so the
/// clock only moves once the worker has parked. Without the guard this `sleep`
/// is a real `tokio` timer — the test macro rewrites time calls in the test
/// body, not in the helpers it calls — and the consumer then advances at host
/// speed against a producer advancing at virtual speed, and a loaded host can
/// drain the ring faster than the producer refills it, so the length of any
/// silence becomes a property of the machine rather than of the pipeline under
/// test.
///
/// A flashless build has no guard at all: the consumer and every producer run
/// on real time behind the lane ring the product ships, and a host that
/// deschedules them for longer than that lead starves whichever deck renders
/// next, switched or not. A continuity oracle
/// over such a capture therefore judges only the frames a variant transition
/// owns, which the product's own decoder events and deck snapshots bound.
#[kithara::flash(true)]
pub(super) async fn render_paced(
    player: &OfflinePlayer,
    pacer: &mut Pacer,
    frames: usize,
) -> Vec<f32> {
    let (taken, block) = player.render_timed(frames).await;
    let period = Duration::from_secs_f64(
        frames.to_f64().expect("block frame count fits f64") / f64::from(SAMPLE_RATE),
    );
    let due = pacer.due.map_or(taken, |due| due.max(taken)) + period;
    pacer.due = Some(due);
    sleep(due.saturating_duration_since(Instant::now())).await;
    block
}

#[kithara::test(tokio, native)]
async fn unpaced_render_preserves_empty_and_multi_callback_requests() {
    let player = OfflinePlayer::new(HostConfig::offline(pools()).build()).await;
    assert!(player.render(0).await.is_empty());
    let frames = BLOCK_FRAMES * 2;
    assert_eq!(
        player.render(frames).await.len(),
        frames * usize::from(CHANNELS)
    );
    player.close().await;
}

#[kithara::test(tokio, native)]
async fn a_queued_paced_render_keeps_a_full_callback_period() {
    let player = OfflinePlayer::new(
        HostConfig::offline(pools())
            .settings(
                HostSettings::builder()
                    .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate is non-zero"))
                    .build(),
            )
            .build(),
    )
    .await;
    let mut pacer = Pacer::default();
    let period = Duration::from_secs_f64(
        BLOCK_FRAMES.to_f64().expect("block frame count fits f64") / f64::from(SAMPLE_RATE),
    );
    let (entered, started) = kithara::platform::tokio::sync::oneshot::channel();
    let (release, blocked) = kithara::platform::sync::mpsc::channel();
    let (released, ()) = kithara::platform::tokio::join!(
        player.host().run(move || {
            entered.send(()).expect("render caller is waiting");
            blocked.recv().expect("caller releases the Host owner");
            Instant::now()
        }),
        async {
            started.await.expect("Host owner started its queued work");
            let mut render = std::pin::pin!(render_paced(&player, &mut pacer, BLOCK_FRAMES));
            std::future::poll_fn(|cx| {
                assert!(Future::poll(render.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            sleep(Duration::from_millis(100)).await;
            release.send(()).expect("Host owner is waiting");
            let output = render.await;
            assert_eq!(output.len(), BLOCK_FRAMES * usize::from(CHANNELS));
        },
    );
    player.close().await;
    assert!(
        pacer.due.expect("render sets its playback deadline") >= released + period,
        "owner queue latency must not consume the following callback period"
    );
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
pub(super) async fn render_switch(
    master_url: &url::Url,
    transition: Transition,
    backend: DecoderBackend,
) -> SwitchRender {
    let mut prepared = prepare_player(
        master_url,
        transition.from,
        backend,
        transition.label,
        Consumer::RealTime,
    )
    .await;
    prepared
        .abr
        .set_mode(AbrMode::manual(transition.to))
        .unwrap_or_else(|error| panic!("request {}: {error}", transition.label));

    let observation_frames = observation_frames();
    let mut samples = Vec::with_capacity(observation_frames * usize::from(CHANNELS));
    let mut applied_frame = None;
    let mut decoder_events = Vec::new();
    let mut position_jumps = Vec::new();
    let initial_underruns = prepared.player.metrics().underruns();
    while samples.len() / usize::from(CHANNELS) < observation_frames {
        hang_tick!();
        let before = prepared.player.position();
        let underruns_before = prepared.player.metrics().underruns();
        let rendered_frames = samples.len() / usize::from(CHANNELS);
        let remaining_frames = observation_frames.saturating_sub(rendered_frames);
        let render_frames = remaining_frames.min(BLOCK_FRAMES);
        samples.extend_from_slice(
            &render_paced(&prepared.player, &mut prepared.pacer, render_frames).await,
        );
        if prepared.player.position() > before {
            hang_reset!();
        }
        // A switch must not move the play head by anything but the frames it
        // played: one content timeline spans every variant of the stream.
        let advanced = source_frame(prepared.player.position(), transition.label)
            - source_frame(before, transition.label);
        let underruns_after = prepared.player.metrics().underruns();
        if underruns_after > underruns_before {
            println!(
                "QUALITY_SWITCH_UNDERRUN transition={} backend={backend:?} window_frame={rendered_frames} requested_frames={render_frames} advanced_frames={advanced} underruns_before={underruns_before} underruns_after={underruns_after}",
                transition.label,
            );
            if underruns_before == initial_underruns {
                println!(
                    "QUALITY_SWITCH_UNDERRUN_FLIGHT transition={} events={:?} probes={:?}",
                    transition.label,
                    kithara_test_utils::flight::tail(),
                    kithara_test_utils::flight::probes_tail(),
                );
            }
        }
        let render_limit = i64::try_from(render_frames).expect("render block fits i64");
        if !(0..=render_limit).contains(&advanced) {
            position_jumps.push((rendered_frames, advanced, render_frames));
        }
        let rendered_frames = samples.len() / usize::from(CHANNELS);
        decoder_events.extend(drain_decoder_events(&mut prepared.events, rendered_frames));
        if applied_frame.is_none() && prepared.abr.current_variant_index() == Some(transition.to) {
            applied_frame = Some(rendered_frames);
        }
    }
    assert_eq!(
        samples.len(),
        observation_frames * usize::from(CHANNELS),
        "{} fixed observation window length",
        transition.label,
    );

    assert!(
        position_jumps.is_empty(),
        "{} position advanced by other than the rendered frames (window frame, advanced, rendered): {position_jumps:?}",
        transition.label,
    );
    let applied_frame = applied_frame.unwrap_or_else(|| {
        panic!(
            "{} did not apply inside the observation window: current={:?}, frames={}",
            transition.label,
            prepared.abr.current_variant_index(),
            samples.len() / usize::from(CHANNELS),
        )
    });
    let expected_variant = u32::try_from(transition.to).expect("fixture variant fits u32");
    assert_eq!(
        decoder_events.len(),
        1,
        "{} must emit exactly one decoder lifecycle event after its variant request: {decoder_events:?}",
        transition.label,
    );
    let target_event = decoder_events[0];
    assert_eq!(
        target_event.backend,
        decoder_backend_kind(backend),
        "{} target backend",
        transition.label,
    );
    assert_eq!(
        target_event.cause,
        DecoderChangeCause::VariantSwitch,
        "{} switch cause",
        transition.label,
    );
    assert_eq!(
        target_event.codec,
        Some(variant_codec(transition.to)),
        "{} target codec",
        transition.label,
    );
    assert_eq!(
        target_event.sample_rate, SAMPLE_RATE,
        "{} target sample rate",
        transition.label,
    );
    assert_eq!(
        target_event.channels, CHANNELS,
        "{} target channels",
        transition.label,
    );
    assert_eq!(
        target_event.variant,
        Some(expected_variant),
        "{} target variant",
        transition.label,
    );
    let target_decoder_frame = target_event.frame_end;
    assert!(
        target_decoder_frame <= MAX_SWITCH_FRAMES,
        "{} switched too late to be heard: target_event_frame={target_decoder_frame}, window={observation_frames}",
        transition.label,
    );
    let active_after_target = samples
        .chunks_exact(usize::from(CHANNELS))
        .skip(target_decoder_frame.saturating_add(BLOCK_FRAMES))
        .filter(|frame| {
            frame
                .iter()
                .any(|sample| sample.abs() > ACTIVE_SAMPLE_THRESHOLD)
        })
        .count();
    let target_pcm_frames = target_pcm_frames();
    assert!(
        active_after_target >= target_pcm_frames,
        "{} target decoder did not deliver enough post-event PCM: active={active_after_target}, required={target_pcm_frames}, target_event_frame={target_decoder_frame}",
        transition.label,
    );
    let result = SwitchRender {
        samples,
        capture_frame: prepared.capture_frame,
        applied_frame,
        target_decoder_frame,
    };
    prepared.close().await;
    result
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
pub(super) async fn render_no_switch_control(
    master_url: &url::Url,
    initial_variant: usize,
    backend: DecoderBackend,
    label: &str,
) -> ControlRender {
    let mut prepared = prepare_player(
        master_url,
        initial_variant,
        backend,
        label,
        Consumer::Reference,
    )
    .await;
    prepared
        .abr
        .set_mode(AbrMode::manual(initial_variant))
        .unwrap_or_else(|error| panic!("request inert {label} control: {error}"));
    let underruns = prepared.player.metrics().underruns();
    let observation_frames = observation_frames();
    let mut samples = Vec::with_capacity(observation_frames * usize::from(CHANNELS));
    let mut decoder_events = Vec::new();
    while samples.len() / usize::from(CHANNELS) < observation_frames {
        hang_tick!();
        let before = prepared.player.position();
        let rendered_frames = samples.len() / usize::from(CHANNELS);
        let remaining_frames = observation_frames.saturating_sub(rendered_frames);
        let render_frames = remaining_frames.min(BLOCK_FRAMES);
        samples.extend_from_slice(
            &Consumer::Reference
                .render(&mut prepared.player, &mut prepared.pacer, render_frames)
                .await,
        );
        if prepared.player.position() > before {
            hang_reset!();
        }
        decoder_events.extend(drain_decoder_events(
            &mut prepared.events,
            samples.len() / usize::from(CHANNELS),
        ));
    }
    assert_eq!(
        samples.len(),
        observation_frames * usize::from(CHANNELS),
        "{label} fixed observation window length",
    );
    assert_eq!(
        prepared.abr.current_variant_index(),
        Some(initial_variant),
        "{label} negative control must remain on its initial variant",
    );
    assert!(
        decoder_events.is_empty(),
        "{label} no-switch control must not recreate its decoder after Initial: {decoder_events:?}",
    );
    assert_eq!(
        prepared.player.metrics().underruns(),
        underruns,
        "{label} reference capture must wait for decoded PCM instead of zero-filling",
    );
    let result = ControlRender {
        samples,
        capture_frame: prepared.capture_frame,
    };
    prepared.close().await;
    result
}

#[kithara::test]
#[case::frame_1024(1_024, 0.023_219_954)]
#[case::frame_2197(2_197, 0.049_818_594)]
#[case::frame_22891(22_891, 0.519_070_294)]
#[case::frame_44544(44_544, 1.010_068_027)]
#[case::frame_44545(44_545, 1.010_090_702)]
fn source_frame_preserves_the_public_nanosecond_position(
    #[case] frame: i64,
    #[case] position: f64,
) {
    assert_eq!(
        AudioSpec::new(CHANNELS, NonZeroU32::new(SAMPLE_RATE).expect("sample rate"))
            .duration_for(u64::try_from(frame).expect("fixture source frame fits u64"))
            .expect("frame time")
            .as_secs_f64(),
        position,
    );
    assert_eq!(source_frame(position, "quantised position"), frame);
}

#[kithara::test]
#[case::quarter_frame(2_197.25)]
#[case::half_frame(44_544.5)]
#[should_panic(expected = "capture position is not an integer source frame")]
fn source_frame_rejects_a_fractional_source_frame(#[case] frame: f64) {
    let position = Duration::from_secs_f64(frame / f64::from(SAMPLE_RATE)).as_secs_f64();
    source_frame(position, "fractional position");
}
