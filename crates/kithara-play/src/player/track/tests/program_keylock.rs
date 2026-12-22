use std::num::NonZeroUsize;

use kithara_config::ConfigOwner;

use super::*;

#[kithara::test]
#[kithara::hang_watchdog]
fn key_locked_tempo_change_keeps_source_pitch_on_the_real_renderer() {
    const SAMPLE_RATE: u32 = 8_000;
    const CAPTURE_FRAMES: usize = 2_000;
    const WARMUP_FRAMES: usize = 4_096;
    const TONE_FRAMES: usize = 65_536;

    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(
            TrackSettingsChange::Controls(kithara_warp::WarpControlsChange::Pitch(Pitch::HELD)),
            When::Next,
        ),
    )
    .expect("key lock");
    let controls = lane_commands(&mut inbox);
    track.settle_lane();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(0.8), When::Next),
    )
    .expect("tempo change");
    let accepted = lane_commands(&mut inbox);
    track.settle_lane();
    let [LaneCommand::SetSpeed(law)] = accepted.as_slice() else {
        panic!("the accepted program has one speed law");
    };
    assert!(track.settings.config().controls().pitch().keylock());
    assert_eq!(track.projected().speed(), 0.8);

    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let spec = AudioSpec::stereo(rate);
    let backend = *StretchKind::all()
        .iter()
        .find(|backend| {
            backend
                .capabilities()
                .contains(kithara_warp::WarpCapabilities::KEYLOCK)
        })
        .expect("a key-lock backend is enabled");
    let tone: Vec<f32> = (0..TONE_FRAMES)
        .flat_map(|frame| {
            let phase = frame.to_f32().expect("frame") * std::f32::consts::TAU * 440.0
                / SAMPLE_RATE.to_f32().expect("rate");
            let sample = phase.sin() * 0.5;
            [sample, sample]
        })
        .collect();
    let mut render = |law: SpeedCurve| {
        let config = kithara_warp::WarpConfig::builder()
            .backend(backend)
            .speed(1.0)
            .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
            .build();
        let pools = pools();
        let mut renderer = kithara_warp::Warp::new((), &config).renderer(spec, pools.clone());
        for command in &controls {
            let LaneCommand::Warp(change) = command else {
                panic!("the accepted controls change the renderer");
            };
            renderer.apply(*change);
        }
        renderer.set_speed(law, 1).expect("accepted program law");
        renderer.prepare_engine_latency(spec).expect("service");
        let mut source = 0_u64;
        let mut capture = Vec::new();
        while capture.len() < WARMUP_FRAMES + CAPTURE_FRAMES {
            hang_tick!();
            renderer.prepare_engine_latency(spec).expect("service");
            let remaining = TONE_FRAMES.saturating_sub(usize::try_from(source).expect("source"));
            let frames = renderer
                .prepare_source_window(
                    AudioChunkInfo {
                        spec,
                        frame_offset: source,
                        ..Default::default()
                    },
                    remaining,
                    128,
                )
                .expect("source quantum")
                .get();
            let start = usize::try_from(source).expect("source frame") * 2;
            assert!(start + frames * 2 <= tone.len());
            let samples = &tone[start..start + frames * 2];
            let output = renderer
                .render_quantum(kithara_signal::AudioChunk::new(
                    AudioChunkInfo {
                        spec,
                        frame_offset: source,
                        frames: u32::try_from(frames).expect("frames"),
                        ..Default::default()
                    },
                    kithara_test_utils::bufpool::sample_buffer(&pools, samples),
                ))
                .continue_value()
                .expect("prepared shape")
                .expect("continuous audio");
            capture.extend(output.samples.as_chunks::<2>().0.iter().map(|pair| pair[0]));
            source += u64::try_from(frames).expect("source frames");
            hang_reset!();
        }
        (source, capture)
    };
    let (slow_source, slow) = render(law.clone());
    let (unity_source, unity) = render(SpeedCurve::Constant(1.0));
    assert!(
        slow_source < unity_source,
        "key-locked tempo changes the source consumption"
    );
    for capture in [&slow, &unity] {
        let capture = &capture[WARMUP_FRAMES..WARMUP_FRAMES + CAPTURE_FRAMES];
        let mut sine = 0.0;
        let mut cosine = 0.0;
        let mut energy = 0.0;
        for (frame, sample) in capture.iter().enumerate() {
            let phase = frame.to_f64().expect("frame") * std::f64::consts::TAU * 440.0
                / f64::from(SAMPLE_RATE);
            sine += f64::from(*sample) * phase.sin();
            cosine += f64::from(*sample) * phase.cos();
            energy += f64::from(*sample).powi(2);
        }
        let count = capture.len().to_f64().expect("sample count");
        let amplitude = 2.0 * sine.hypot(cosine) / count;
        let residual = (1.0 - 2.0 * (sine * sine + cosine * cosine) / count / energy)
            .max(0.0)
            .sqrt();
        assert!((0.47..=0.51).contains(&amplitude), "amplitude={amplitude}");
        assert!(residual <= 0.01, "440 Hz residual={residual}");
    }
}
