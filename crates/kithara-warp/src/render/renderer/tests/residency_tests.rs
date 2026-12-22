use std::num::NonZeroUsize;

use kithara_sync::SpeedCurve;
use kithara_test_utils::kithara;

use super::*;
use crate::{
    Pitch, Warp, WarpControls, WarpControlsChange,
    render::tests::fixtures::LaneFeed,
    test_pools::{TestPools, pools, sample_buffer},
};

fn input(renderer: &WarpRenderer<TestPools>, source: u64, frames: usize) -> AudioChunk {
    AudioChunk::new(
        AudioChunkInfo {
            spec: renderer.spec,
            frame_offset: source,
            frames: u32::try_from(frames).expect("test input frames"),
            ..Default::default()
        },
        sample_buffer(
            &renderer.pools,
            &vec![0.25; frames * usize::from(renderer.spec.channels())],
        ),
    )
}

#[kithara::test]
#[kithara::hang_watchdog]
#[case::default_block(8192; cfg(feature = "stretch-signalsmith"))]
#[case::small_block(128; cfg(feature = "stretch-signalsmith"))]
fn keylock_reprime_retains_projected_source_history(#[case] source_block: usize) {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .speed(4.0)
        .source_block_frames(NonZeroUsize::new(source_block).expect("source block"))
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    let mut source = 0;
    for _ in 0..512 {
        hang_tick!();
        quantum(&mut renderer, &mut source);
        hang_reset!();
    }
    renderer.apply(WarpControlsChange::Pitch(Pitch::HELD));
    renderer
        .set_speed(SpeedCurve::Constant(0.05), 2)
        .expect("speed");
    for _ in 0..4 {
        hang_tick!();
        let output = quantum(&mut renderer, &mut source);
        assert_eq!(output.frames(), 128);
        hang_reset!();
    }
}

fn quantum(renderer: &mut WarpRenderer<TestPools>, source: &mut u64) -> AudioChunk {
    renderer
        .prepare_engine_latency(renderer.spec)
        .expect("renderer service");
    let frames = renderer
        .prepare_source_window(
            AudioChunkInfo {
                spec: renderer.spec,
                frame_offset: *source,
                ..Default::default()
            },
            65_536,
            128,
        )
        .expect("source quantum")
        .get();
    let chunk = input(renderer, *source, frames);
    *source += u64::try_from(frames).expect("source frames");
    let output = renderer
        .render_quantum(chunk)
        .continue_value()
        .expect("prepared input")
        .expect("a resident mapping keeps producing audio");
    assert!(output.samples.iter().any(|sample| sample.abs() > 0.01));
    output
}

#[kithara::test]
#[kithara::hang_watchdog]
#[case::signalsmith_off(StretchKind::Signalsmith, true)]
#[case::signalsmith_on(StretchKind::Signalsmith, false)]
#[case::bungee_off(StretchKind::Bungee, true; cfg(feature = "stretch-bungee"))]
#[case::bungee_on(StretchKind::Bungee, false; cfg(feature = "stretch-bungee"))]
fn retiring_keylock_admits_both_engines_source_packets(
    #[case] backend: StretchKind,
    #[case] keylock: bool,
) {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(backend)
        .maybe_controls(
            (keylock.then_some(Pitch::HELD))
                .map(|pitch| WarpControls::builder().pitch(pitch).build()),
        )
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    let mut source = 0;
    for block in 0..96 {
        hang_tick!();
        if block == 8 {
            renderer
                .set_speed(SpeedCurve::Constant(1.25), 1)
                .expect("speed");
        }
        if block == 32 {
            renderer.apply(WarpControlsChange::Pitch(if keylock {
                Pitch::default()
            } else {
                Pitch::HELD
            }));
        }
        let output = quantum(&mut renderer, &mut source);
        assert_eq!(output.frames(), 128);
        hang_reset!();
    }
}

#[kithara::test]
#[cfg(feature = "stretch-glide")]
fn complete_unity_chunks_advance_the_next_prepared_mapping() {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    let mut source = 0;
    quantum(&mut renderer, &mut source);
    let mut feed = LaneFeed::default();
    for _ in 0..64 {
        let mut chunk = input(&renderer, source, 4096);
        let span = kithara_signal::SourceSpan::new(source, source + 4096, spec.sample_rate, 4096)
            .expect("producer mapping")
            .with_render_revision(7);
        chunk.meta.source_span = Some(span);
        source += 4096;
        let mut published = 0;
        for output in feed.feed(&mut renderer, chunk) {
            assert!(output.samples.iter().all(|sample| *sample == 0.25));
            let frames = u64::try_from(output.frames()).expect("output frames");
            assert_eq!(
                output.meta.source_span,
                span.for_output_range(published..published + frames)
                    .map(|span| span.with_render_revision(output.meta.render_revision)),
                "unity publishes the producer mapping at the renderer's revision"
            );
            published += frames;
        }
        assert_eq!(published, 4096, "a complete unity chunk is rendered whole");
    }
    renderer
        .set_speed(SpeedCurve::Constant(1.25), 1)
        .expect("speed");
    for _ in 0..4 {
        let output = quantum(&mut renderer, &mut source);
        assert_eq!(output.frames(), 128);
    }
}

#[kithara::test]
#[kithara::hang_watchdog]
#[cfg(feature = "stretch-signalsmith")]
fn a_new_source_origin_rebases_the_prepared_unity_mapping() {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    let mut source = 2_806_954;
    for _ in 0..8 {
        hang_tick!();
        quantum(&mut renderer, &mut source);
        hang_reset!();
    }
    source += 1_024;
    let meta = AudioChunkInfo {
        spec,
        frame_offset: source,
        ..Default::default()
    };
    match renderer.prepare_source_window(meta, 65_536, 128) {
        Ok(_) => {}
        Err(crate::WarpRenderError::NeedsService) => {
            renderer
                .prepare_engine_latency(spec)
                .expect("source rebase service");
        }
        Err(error) => panic!("source rebase admission: {error}"),
    }
    let output = quantum(&mut renderer, &mut source);
    assert_eq!(output.frames(), 128);
    assert_eq!(
        output.meta.source_span.expect("rebased mapping").start(),
        meta.frame_offset
    );
}

#[kithara::test]
#[kithara::hang_watchdog]
#[cfg(feature = "stretch-glide")]
#[case::evicted_history(0)]
#[case::unresident_future(1_000_000)]
fn lost_source_history_terminates_until_an_explicit_reset(#[case] start: u64) {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    let mut source = 0;
    quantum(&mut renderer, &mut source);
    let mut feed = LaneFeed::default();
    for _ in 0..64 {
        hang_tick!();
        let chunk = input(&renderer, source, 4096);
        drop(feed.feed(&mut renderer, chunk));
        source += 4096;
        hang_reset!();
    }
    drop(feed.end(&mut renderer));
    renderer
        .set_speed(SpeedCurve::Constant(1.25), 1)
        .expect("speed");
    renderer.prepare_engine_latency(spec).expect("service");
    let meta = AudioChunkInfo {
        spec,
        frame_offset: source,
        ..Default::default()
    };
    let frames = renderer
        .prepare_source_window(meta, 65_536, 128)
        .expect("quantum")
        .get();
    renderer
        .prepared_quantum
        .as_mut()
        .expect("prepared mapping")
        .source_span = kithara_signal::SourceSpan::new(start, start + 160, spec.sample_rate, 128)
        .expect("lost mapping");
    let chunk = input(&renderer, source, frames);
    renderer
        .render_quantum(chunk)
        .continue_value()
        .expect("prepared input");
    assert!(
        renderer.prepare_source_window(meta, 65_536, 128).is_err(),
        "lost history is terminal"
    );
    assert!(
        renderer.drain(128).is_err(),
        "a terminal renderer cannot drain"
    );
    assert!(
        !renderer.accepts_input(),
        "a terminal renderer cannot accept input"
    );
    renderer.reset();
    quantum(&mut renderer, &mut source);
}

#[kithara::test]
fn remember_mapping_trims_oldest_frames_preserving_history_window() {
    use kithara_signal::SourceSpan as Span;

    use crate::render::renderer::residency::SourceResidency as Res;

    let (rate, nz) = (
        NonZeroU32::new(44_100).expect("sr"),
        std::num::NonZeroU128::MIN,
    );
    for history in [0, 32, 100] {
        let mut residency = Res::prepare(&pools(), None, history, 512, 0, 2).expect("residency");
        let (mut expected, mut src) = (Vec::<Span>::new(), 0_u64);
        for (i, frames) in [20_u64, 25, 60, 15, 110, 40, 10].into_iter().enumerate() {
            let spd = if i.is_multiple_of(2) { 1 } else { 3 };
            let span = Span::try_from((src.into(), spd, nz, rate, frames)).expect("span");
            src += u64::try_from(spd).expect("u64") * frames;
            residency.remember_mapping(span).expect("remember");
            if let Some(joined) = expected.last_mut().and_then(|p| p.followed_by(span)) {
                *expected.last_mut().expect("last") = joined;
            } else {
                expected.push(span);
            }
            let (mut rem, mut keep) = (u64::try_from(history).expect("u64"), 0);
            for m in expected.iter_mut().rev() {
                let len = m.output_frames();
                let take = len.min(rem);
                *m = m.for_output_range(len - take..len).expect("slice");
                rem -= take;
                keep += usize::from(take > 0);
            }
            expected.drain(..expected.len() - keep);
            let total: u64 = expected.iter().map(Span::output_frames).sum();
            for off in 0..=total + 5 {
                let (mut left, mut ref_pos) = (off, None);
                for s in expected.iter().rev() {
                    if left <= s.output_frames() {
                        ref_pos = s.source_ratio_at(s.output_frames() - left);
                        break;
                    }
                    left -= s.output_frames();
                }
                assert_eq!(residency.history_position(off), ref_pos);
            }
        }
    }
}

#[kithara::test]
#[cfg(feature = "stretch-glide")]
fn glide_residency_does_not_measure_unrelated_keylock_backends() {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let renderer = Warp::new((), &config).renderer(spec, pools());

    assert_eq!(
        renderer
            .residency
            .as_ref()
            .expect("residency")
            .history_frames,
        32,
        "Glide never switches to keylock and must not inflate residency from keylock backends"
    );
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn residency_measures_only_selected_backend(#[case] backend: StretchKind) {
    let spec = AudioSpec::stereo(NonZeroU32::new(consts::SR).expect("sample rate"));
    let varispeed_config = WarpConfig::builder()
        .backend(backend)
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let varispeed = Warp::new((), &varispeed_config).renderer(spec, pools());
    let keylock_config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
        .build();
    let keylock = Warp::new((), &keylock_config).renderer(spec, pools());
    let capabilities = keylock
        .engine
        .as_ref()
        .expect("selected keylock engine")
        .capabilities();
    let expected = capabilities
        .latency()
        .first()
        .saturating_mul(crate::consts::LEAD_HISTORY_FACTOR)
        .max(max_prime_history(capabilities))
        .max(32);

    assert_eq!(
        varispeed
            .residency
            .as_ref()
            .expect("residency")
            .history_frames,
        expected,
        "{backend} residency must measure only {backend} rather than unrelated backends"
    );
}
