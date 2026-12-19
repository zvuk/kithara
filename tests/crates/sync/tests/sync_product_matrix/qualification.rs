use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    effects::{
        DeckEffect,
        delay::{DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass},
        reverb::{Decay, ReverbConfig},
    },
    platform::{sync::Arc, tokio},
    play::{CrossfaderGain, DeckFxChange, DeckMixSettings, RouteKnob, TrackSettings, WarpControls},
    queue::QueueControl,
    warp::Pitch,
};
use kithara::command::When;
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    cochlea::{
        CochleaReport, continuity_failures, marked_synchronization_failures,
        synchronization_failures,
    },
    grid::Start,
    kithara,
    offline::{
        effect_reference::{capture_slot, pre_effect_reference},
        host::{FxSlot, TapProbe},
    },
    pcm_oracle::Audio,
    usdt_trace,
};
use kithara::render::bridge::DeckSnapshot;
use kithara_test_fixtures::{assets::signal_mp3_sine880_30s, signal::goertzel_magnitude};
use num_traits::ToPrimitive;

use super::{
    Audible, PreparedSources, ProductHarness, SEQUENTIAL_SYNC, SyncCase,
    cases::TempoRide,
    control::KeylockReference,
    harness::artifact,
    providers::{CROSS_STYLE_PROVIDER, prepared_sources},
    synthetic_sources,
};

const RATE: u32 = 48_000;
const HOST_TEMPO: f64 = 132.0;
const TONE: f64 = 880.0;
/// Pre-effect input frames each deck's capture holds.
const CAPTURE_FRAMES: usize = RATE as usize * 4;

fn track_settings(key_lock: bool) -> TrackSettings {
    TrackSettings::builder()
        .controls(
            WarpControls::builder()
                .pitch(if key_lock {
                    Pitch::HELD
                } else {
                    Pitch::default()
                })
                .build(),
        )
        .build()
}

/// Opens every deck's built-in effect fully wet.
async fn open_effects(rig: &ProductHarness) {
    for deck in &rig.decks {
        let control = deck.control().clone();
        rig.host
            .run(move || configure_effect(&control, RouteKnob::MAX))
            .await;
    }
}

fn effect(reverb: bool) -> FxSlot {
    if reverb {
        Arc::new(ReverbConfig::builder().decay(Decay::MIN).build())
    } else {
        Arc::new(delay_config())
    }
}

fn configure_effect(control: &QueueControl<TestPools>, route: RouteKnob) {
    control
        .fx(
            When::Next,
            vec![DeckFxChange::Route {
                unit: 0,
                value: route,
            }],
        )
        .expect("FX batch reaches the deck owner");
}

fn delay_config() -> FeedbackDelayConfig {
    FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(256).expect("delay capacity"))
        .time(DelayTime::checked(48.0).expect("delay frames"))
        .feedback(Feedback::checked(0.5).expect("feedback gain"))
        .high_pass(FeedbackHighPass::MIN)
        .build()
        .expect("initial delay fits its capacity")
}

fn active(snapshot: &DeckSnapshot, speed: f32, pcm: &[f32]) -> Result<(), &'static str> {
    if !speed.is_finite() || (speed - 1.0).abs() <= 0.01 {
        return Err("a unity-speed witness cannot establish active DSP");
    }
    if snapshot
        .fx
        .first()
        .is_none_or(|fx| fx.route.value().is_none_or(|route| route <= 0.0))
    {
        return Err(
            "FX publication and a positive wet target are required before the PCM reference",
        );
    }
    if pcm.is_empty()
        || !pcm.iter().all(|sample| sample.is_finite())
        || !pcm.iter().any(|sample| sample.abs() > 1e-6)
    {
        return Err("active FX must consume actual finite non-silent PCM");
    }
    if snapshot.metrics.underruns() != 0 {
        return Err("a reference capture cannot lose producer PCM");
    }
    if snapshot.metrics.decode_errors() != 0
        || snapshot.metrics.event_overflows() != 0
        || snapshot.metrics.evicted_playing() != 0
    {
        return Err("the combined capture lost a source or native observation");
    }
    Ok(())
}

fn assert_active(rig: &ProductHarness, pcm: &[f32]) {
    for deck in &rig.decks {
        let id = deck.current().expect("sounding item").id;
        let speed = deck
            .track_snapshot(id)
            .expect("actual consumed track snapshot")
            .track
            .speed;
        deck.observe(|observation| {
            let snapshot = observation
                .mixer
                .as_ref()
                .expect("requested actual mixer observation");
            active(snapshot, speed, pcm).expect("combined active-path witness");
            assert!(
                active(snapshot, 1.0, pcm).is_err(),
                "unity-speed negative control"
            );
            assert!(
                active(snapshot, speed, &vec![0.0; pcm.len()]).is_err(),
                "silent-effect negative control"
            );
        });
    }
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::sync2_varispeed_delay(2, false, false)]
#[case::sync2_keylock_reverb(2, true, true)]
#[case::sync4_varispeed_reverb(4, false, true)]
#[case::sync4_keylock_delay(4, true, false)]
async fn active_sync_dsp_and_fx_preserve_the_consumed_rhythm(
    #[case] decks: usize,
    #[case] key_lock: bool,
    #[case] reverb: bool,
) {
    let sources = prepared_sources(CROSS_STYLE_PROVIDER).await;
    let case = SyncCase {
        decks,
        sample_rate: RATE,
        ride: TempoRide::Hold(HOST_TEMPO),
        ..SEQUENTIAL_SYNC
    }
    .gridded();
    let (input_tx, input_rx) = kithara::platform::sync::mpsc::channel();
    let fx = vec![capture_slot(effect(reverb), CAPTURE_FRAMES * 2, input_tx)];
    let (primary, stems, references) = primary_capture(
        ProductHarness::new_with_track(
            case,
            &sources,
            Start::Seconds(3.25),
            Audible::Mix,
            track_settings(key_lock),
            fx,
        )
        .await,
        case,
        key_lock,
        input_rx.try_iter().collect(),
    )
    .await;
    assert_eq!(references.len(), if key_lock { decks } else { 0 });
    let dry_references: Vec<_> = tokio::task::spawn_blocking(move || {
        references
            .into_iter()
            .map(|reference| {
                reference
                    .render()
                    .expect("independent key-lock source replay")
            })
            .collect()
    })
    .await
    .expect("key-lock replay analysis joins");
    let gain = CrossfaderGain::checked(super::control::CONTROL_GAIN).expect("original gain");
    let mix = DeckMixSettings::builder().crossfader(gain).build();
    let wet = pre_effect_reference(&stems, mix, &[effect(reverb)], |control| {
        configure_effect(control, RouteKnob::MAX);
    })
    .await;
    let bypass = pre_effect_reference(&stems, mix, &[], |_| {}).await;
    tokio::task::spawn_blocking(move || {
        assert_eq!(primary.len(), wet.samples.len());
        let pcm = &primary[RATE as usize * 2..];
        let expected = &wet.samples[RATE as usize * 2..];
        let bypass = &bypass.samples[RATE as usize * 2..];
        assert!(
            pcm.iter()
                .zip(expected)
                .all(|(actual, expected)| (actual - expected).abs() <= 1e-6),
            "wet PCM differs from the original owner chain beyond -120 dBFS"
        );
        assert!(
            expected
                .iter()
                .zip(bypass)
                .any(|(wet, dry)| (wet - dry).abs() > 1e-6),
            "disabled FX must fail the wet output oracle"
        );
        assert!(
            expected.iter().any(|sample| sample.abs() > 1e-6),
            "silent output must fail the wet reference"
        );
        let failures = continuity_failures(
            "actual mixed FX output",
            &CochleaReport::measure(pcm, 2, RATE),
            &CochleaReport::measure(expected, 2, RATE),
        );
        assert!(failures.is_empty(), "{failures:#?}");
        if key_lock {
            assert_eq!(dry_references.len(), stems.len());
            for (stem, expected) in stems.iter().zip(&dry_references) {
                let actual = &stem.samples[RATE as usize * 2..];
                KeylockReference::check(actual, expected, RATE, HOST_TEMPO)
                    .expect("key-lock PCM matches exact source, curve and output frame reference");
            }
        }
    })
    .await
    .expect("qualification PCM analysis joins");
}

async fn sine_sources() -> PreparedSources {
    let mut sources = synthetic_sources().await;
    let asset = signal_mp3_sine880_30s();
    sources.paths.fill(
        sources
            .server
            .url(&format!("/signal/{}.mp3", asset.entry().name))
            .to_string(),
    );
    sources
}

fn delay_reference(frequency: f64) -> (f64, f64) {
    let source = kithara_integration_tests::pcm_oracle::prepared(&signal_mp3_sine880_30s())
        .expect("independent decoded sine reference");
    let channels = usize::from(source.channels);
    let rate = usize::try_from(source.sample_rate).expect("reference sample rate");
    let steady = &source.samples[rate * channels..rate * 2 * channels];
    let energy = steady
        .chunks_exact(channels)
        .map(|frame| f64::from(frame[0]).powi(2))
        .sum::<f64>()
        / rate.to_f64().expect("reference frame count");
    let amplitude = (2.0 * energy).sqrt();
    let frames = usize::try_from(RATE).expect("output rate") * 4;
    let input: Vec<f32> = (0..frames)
        .map(|frame| {
            (amplitude
                * (std::f64::consts::TAU * frequency * frame.to_f64().expect("reference frame")
                    / f64::from(RATE))
                .sin())
            .to_f32()
            .expect("finite reference sample")
        })
        .collect();
    let mut left = vec![0.0; frames];
    let mut right = vec![0.0; frames];
    FeedbackDelay::new(
        NonZeroU32::new(RATE).expect("rate"),
        delay_config(),
        &pools(),
    )
    .expect("delay")
    .process([&input, &input], [&mut left, &mut right]);
    let skip = usize::try_from(RATE).expect("output rate") * 2;
    let gain = f64::from(super::control::CONTROL_GAIN);
    (
        goertzel_magnitude(&left[skip..], frequency, RATE) * gain,
        goertzel_magnitude(&input[skip..], frequency, RATE) * gain,
    )
}

fn matches_response(magnitude: f64, reference: f64, other: f64) -> bool {
    magnitude.is_finite()
        && magnitude > 0.0
        && reference.is_finite()
        && reference > 0.0
        && other.is_finite()
        && (magnitude - reference).abs() <= reference * 0.1
        && (magnitude - reference).abs() < (magnitude - other).abs()
}

#[kithara::test]
fn magnitude_admission_rejects_unbounded_gain_and_silent_bypass() {
    let (wet, dry) = delay_reference(TONE);
    assert!(matches_response(wet, wet, dry));
    assert!(matches_response(dry, dry, wet));
    assert!(!matches_response(wet * 1024.0, wet, dry));
    assert!(!matches_response(0.0, wet, dry));
    assert!(!matches_response(0.0, dry, wet));
    assert!(!matches_response(dry * 1024.0, dry, wet));
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::keylock(true)]
#[case::varispeed(false)]
async fn synced_active_delay_keeps_the_requested_pitch_mode(#[case] key_lock: bool) {
    let sources = sine_sources().await;
    let case = SyncCase {
        sample_rate: RATE,
        ride: TempoRide::Hold(HOST_TEMPO),
        ..SEQUENTIAL_SYNC
    }
    .gridded();
    check_pitch_capture(
        ProductHarness::new_with_track(
            case,
            &sources,
            Start::Seconds(0.0),
            Audible::Deck(0),
            track_settings(key_lock),
            vec![effect(false)],
        )
        .await,
        case,
        key_lock,
    )
    .await;
}

fn insert_captures(inputs: &mut [TapProbe]) -> impl Iterator<Item = Vec<f32>> {
    inputs.iter_mut().filter_map(|input| {
        let pcm = input.drain();
        assert_eq!(input.drops(), 0, "pre-effect capture must not lose PCM");
        pcm.iter().any(|&sample| sample != 0.0).then_some(pcm)
    })
}

async fn primary_capture(
    mut rig: ProductHarness,
    case: SyncCase,
    key_lock: bool,
    mut inputs: Vec<TapProbe>,
) -> (Vec<f32>, Vec<Audio>, Vec<KeylockReference>) {
    assert_eq!(
        inputs.len(),
        case.decks + 1,
        "the session rack prepares one capture per deck and one for the shared send"
    );
    rig.request_sync(case).await;
    let frames = CAPTURE_FRAMES;
    open_effects(&rig).await;
    let mut primary = rig.capture_paced(case, RATE as usize).await;
    let pcm = rig.capture_paced(case, RATE as usize * 3).await;
    assert_active(&rig, &pcm);
    primary.extend_from_slice(&pcm);
    let geometry = rig
        .captured_source_geometry(case, frames)
        .expect("the primary execution retains every native source law");
    assert_eq!(geometry.len(), case.decks);
    let (mut events, overflowed) = usdt_trace::recorded();
    assert!(
        !overflowed,
        "the primary input window retains its native observations"
    );
    let mut reports = Vec::new();
    let mut references = Vec::new();
    for (deck, pcm) in insert_captures(&mut inputs).enumerate() {
        assert_eq!(
            pcm.len(),
            frames * 2,
            "pre-effect input covers the exact primary window"
        );
        assert!(pcm.iter().all(|sample| sample.is_finite()));
        let mut saved = artifact::open_tap(
            case,
            CROSS_STYLE_PROVIDER,
            Audible::Deck(deck),
            "pre-effect-input",
        );
        if let Some(saved) = &mut saved {
            saved.evidence("input_domain", serde_json::json!({"role":"actual installed DeckEffect input before gain and master", "deck":deck, "frames":frames, "rate":RATE}));
        }
        let (returned_events, returned_saved) = tokio::task::spawn_blocking(move || {
            if let Some(saved) = &mut saved {
                saved
                    .retain_native("primary-source", &events, overflowed)
                    .expect("retain primary source correspondence for pre-effect input");
            }
            (events, saved)
        })
        .await
        .expect("pre-effect native correspondence artifact joins");
        events = returned_events;
        let mut saved = returned_saved;
        if let Some(saved) = &mut saved {
            saved.push(&pcm);
        }
        if key_lock {
            let reference = rig
                .keylock_reference(
                    case,
                    deck,
                    RATE as usize * 3,
                    track_settings(true).controls(),
                )
                .expect("complete key-lock replay snapshot");
            if let Some(saved) = &mut saved {
                saved.evidence("keylock_reference", reference.evidence());
            }
            if let Some(saved) = &mut saved {
                saved.evidence(
                    "blind_tempo_diagnostic",
                    serde_json::json!(synchronization_failures(
                        "post-keylock peak diagnostic",
                        &[&pcm[RATE as usize * 2..]],
                        2,
                        RATE,
                        HOST_TEMPO
                    )),
                );
            }
            references.push(reference);
        }
        if !key_lock {
            let physical_pcm: Vec<_> = pcm[RATE as usize * 2..]
                .iter()
                .map(|sample| {
                    kithara::signal::sanitize_sample(sample * super::control::CONTROL_GAIN)
                })
                .collect();
            let wrong_source = kithara_integration_tests::pcm_oracle::prepared(
                &CROSS_STYLE_PROVIDER.wrong_control_reference(deck),
            )
            .expect("independent wrong-source payload");
            let physical = rig
                .physical_reference(case, deck, &physical_pcm, &wrong_source, None)
                .await;
            if let Some(saved) = &mut saved {
                saved.evidence(
                    "physical_reference",
                    serde_json::json!({"result":physical.as_ref().map(Vec::len)}),
                );
            }
            physical.expect("varispeed input matches the exact consumed source waveform");
        }
        if let Some(saved) = &mut saved {
            saved.evidence(
                "peak_marker_diagnostic",
                serde_json::json!(marked_synchronization_failures(
                    "authored score markers",
                    &[&pcm[RATE as usize * 2..]],
                    2,
                    RATE,
                    HOST_TEMPO,
                )),
            );
        }
        reports.push(Audio {
            samples: pcm,
            sample_rate: RATE,
            channels: 2,
        });
    }
    let failures = rig.grid_binding_failures(case).await;
    assert!(failures.is_empty(), "{failures:#?}");
    assert_dry_control_rejects_active_admission(&mut rig, case).await;
    assert!(rig.failures.is_empty(), "{:?}", rig.failures);
    ProductHarness::close(rig).await;
    assert!(inputs.iter().all(|input| input.drops() == 0));
    assert_eq!(reports.len(), case.decks, "one active insert per deck");
    (primary, reports, references)
}

async fn assert_dry_control_rejects_active_admission(rig: &mut ProductHarness, case: SyncCase) {
    for deck in &rig.decks {
        let control = deck.control().clone();
        rig.host
            .run(move || {
                control.fx(
                    When::Next,
                    vec![DeckFxChange::Route {
                        unit: 0,
                        value: RouteKnob::DEFAULT,
                    }],
                )
            })
            .await
            .expect("dry control reaches the actual effect");
    }
    let dry = rig.capture_paced(case, RATE as usize).await;
    for deck in &rig.decks {
        let id = deck.current().expect("sounding dry control").id;
        let speed = deck
            .track_snapshot(id)
            .expect("dry track snapshot")
            .track
            .speed;
        deck.observe(|observation| {
            assert!(
                active(
                    observation.mixer.as_ref().expect("actual dry mixer"),
                    speed,
                    &dry
                )
                .is_err(),
                "a real dry FX control must fail active admission"
            );
        });
    }
}

async fn check_pitch_capture(mut rig: ProductHarness, case: SyncCase, key_lock: bool) {
    rig.request_sync(case).await;
    open_effects(&rig).await;
    let _ = rig.capture_paced(case, RATE as usize).await;
    let pcm = rig.capture_paced(case, RATE as usize * 2).await;
    assert_active(&rig, &pcm);
    let left: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    let ratio = HOST_TEMPO / 120.0;
    let frequency = if key_lock { TONE } else { TONE * ratio };
    let wrong = if key_lock { TONE * ratio } else { TONE };
    let expected = goertzel_magnitude(&left, frequency, RATE);
    let wrong = goertzel_magnitude(&left, wrong, RATE);
    assert!(
        expected > 4.0 * wrong,
        "the actual combined output must select its requested pitch mode; expected={expected}, wrong={wrong}"
    );
    let (wet_reference, dry_reference) = delay_reference(frequency);
    assert!(
        matches_response(expected, wet_reference, dry_reference),
        "the actual output must include the delay response; heard={expected}, wet={wet_reference}, dry={dry_reference}"
    );
    for deck in &rig.decks {
        let control = deck.control().clone();
        rig.host
            .run(move || configure_effect(&control, RouteKnob::DEFAULT))
            .await;
    }
    let _ = rig.capture_paced(case, RATE as usize).await;
    let bypass = rig.capture_paced(case, RATE as usize * 2).await;
    let bypass: Vec<f32> = bypass
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect();
    let bypass = goertzel_magnitude(&bypass, frequency, RATE);
    assert!(
        matches_response(bypass, dry_reference, wet_reference),
        "a powered-off effect must preserve the bounded dry response; heard={bypass}, wet={wet_reference}, dry={dry_reference}"
    );
    assert!(rig.failures.is_empty(), "{:?}", rig.failures);
    ProductHarness::close(rig).await;
}
