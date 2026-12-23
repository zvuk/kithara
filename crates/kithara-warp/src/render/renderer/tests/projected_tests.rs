use std::num::{NonZeroU32, NonZeroU128};

use kithara_signal::{AudioChunkInfo, AudioSpec, ExponentialApproach};
use kithara_stretch::StretchKind;
use kithara_test_utils::kithara;

use super::*;
use crate::{
    Pitch, Warp, WarpConfig, WarpControls,
    render::{renderer::residency::SourceResidency, trajectory::SourceTrajectory},
    test_pools::{TestPools, pools},
};

fn renderer() -> WarpRenderer<TestPools> {
    let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    renderer.prepare_engine_latency(spec).expect("prepared DSP");
    let mut resident =
        SourceResidency::prepare(&renderer.pools, None, 32, 32_768, 0, 2).expect("resident source");
    let tone = kithara_test_fixtures::unit_fixtures::warp_native_tone();
    let samples: Vec<_> = tone.iter().copied().cycle().take(65_536).collect();
    resident
        .append(
            AudioChunkInfo {
                spec,
                frames: 32_768,
                ..Default::default()
            },
            &samples,
        )
        .expect("resident PCM");
    resident
        .remember_mapping(
            SourceSpan::try_from((0, 1, NonZeroU128::MIN, spec.sample_rate, 64))
                .expect("committed source history"),
        )
        .expect("retained history");
    renderer.residency = Some(resident);
    renderer
}

fn spans(rate: NonZeroU32) -> [SourceSpan; 4] {
    [
        SourceSpan::try_from((129, 1, NonZeroU128::new(2).expect("phase"), rate, 127))
            .expect("half speed"),
        SourceSpan::try_from((257, 3, NonZeroU128::new(2).expect("phase"), rate, 127))
            .expect("speed above unity"),
        SourceSpan::try_from((8192, 64, 1, NonZeroU128::new(128).expect("ramp"), rate, 127))
            .expect("ramp crossing unity"),
        SourceSpan::approaching(
            257,
            NonZeroU128::new(4).expect("approach phase"),
            ExponentialApproach::new(0.5, 1.5, 24.0).expect("approach across unity"),
            0,
            rate,
            127,
        )
        .expect("approach span"),
    ]
}

fn scalar_positions(
    renderer: &WarpRenderer<TestPools>,
    offset: i64,
    nominal: Option<SourceSpan>,
    frame: u64,
) -> Result<(Option<Fraction>, Option<Fraction>), ElasticError> {
    let resident = renderer
        .residency
        .as_ref()
        .ok_or(ElasticError::PoolCapacity)?;
    let position = match nominal {
        None => resident.history_position(offset.unsigned_abs()),
        Some(nominal) => Some(
            nominal
                .source_ratio_at(frame)
                .ok_or(ElasticError::SampleCountOverflow)?,
        ),
    };
    let next = nominal
        .map(|nominal| {
            nominal
                .source_ratio_at(frame + 1)
                .ok_or(ElasticError::SampleCountOverflow)
        })
        .transpose()?;
    let fraction = |(numerator, denominator)| Fraction {
        numerator,
        denominator,
    };
    Ok((position.map(fraction), next.map(fraction)))
}

#[kithara::test]
fn projected_source_pcm_matches_scalar_geometry_and_history() {
    let mut renderer = renderer();
    let span = spans(renderer.spec.sample_rate)[0];
    for terminal in [None, Some(90)] {
        renderer.terminal_source_end = terminal;
        for nominal in spans(renderer.spec.sample_rate)
            .map(Some)
            .into_iter()
            .chain([None])
        {
            for frames in [0, 1, 7, 127] {
                for offset in [-65_i64, -7, 0, i64::MAX] {
                    renderer
                        .prepare_projection_buffer(frames)
                        .expect("output capacity");
                    renderer.pending_source.as_mut().expect("output").fill(0.0);
                    let mut expected = renderer
                        .pending_source
                        .as_deref()
                        .expect("retained output buffer")
                        .to_vec();
                    let scalar = (|| {
                        for (frame, output) in expected
                            .as_chunks_mut::<2>()
                            .0
                            .iter_mut()
                            .take(frames)
                            .enumerate()
                        {
                            let frame_offset = i64::try_from(frame)
                                .map_err(|_| ElasticError::SampleCountOverflow)?;
                            let (position, next) = scalar_positions(
                                &renderer,
                                offset
                                    .checked_add(frame_offset)
                                    .ok_or(ElasticError::SampleCountOverflow)?,
                                nominal,
                                u64::try_from(frame)
                                    .map_err(|_| ElasticError::SampleCountOverflow)?,
                            )?;
                            sample_projected_frame(
                                renderer.residency.as_ref().expect("resident source"),
                                position,
                                next,
                                span,
                                terminal,
                                output,
                            )?;
                        }
                        Ok::<_, ElasticError>(())
                    })();
                    let actual = renderer.project_source_segment(span, offset, 0..frames, nominal);
                    assert_eq!(actual, scalar, "offset={offset}, frames={frames}");
                    let actual = renderer.pending_source.as_deref().expect("projected PCM");
                    assert_eq!(actual.len(), expected.len());
                    for (actual, expected) in actual.iter().zip(expected) {
                        assert_eq!(actual.to_bits(), expected.to_bits());
                    }
                }
            }
        }
    }
}

fn scalar_projected(
    renderer: &mut WarpRenderer<TestPools>,
    span: SourceSpan,
) -> Result<(), ElasticError> {
    let capabilities = renderer
        .engine
        .as_ref()
        .ok_or(ElasticError::PoolCapacity)?
        .capabilities();
    assert_eq!(
        renderer.native_projection_rates(capabilities, renderer.pitch_controls().keylock())?,
        None
    );
    let channels = usize::from(renderer.spec.channels());
    let stages = renderer.projection_stages()?;
    let lookahead = (capabilities.latency().first() + capabilities.latency().second()) * stages;
    if !renderer.active {
        renderer.prime_projected(span, stages, 0)?;
    }
    let frames = renderer.prepare_projected_output(span, lookahead, channels)?;
    for frame in 0..frames {
        let speed = span_speed(
            span,
            u64::try_from(frame).map_err(|_| ElasticError::SampleCountOverflow)?,
        )?;
        let factors = pitch_factors(speed.recip(), stages);
        renderer.apply_pitch(factors[0])?;
        let input = renderer
            .pending_source
            .as_deref()
            .ok_or(ElasticError::PoolCapacity)?;
        let input = &input[frame * channels..(frame + 1) * channels];
        let scratch = renderer
            .scratch
            .as_mut()
            .ok_or(ElasticError::PoolCapacity)?;
        let output = &mut scratch[frame * channels..(frame + 1) * channels];
        process_projected_frame(
            renderer
                .engine
                .as_mut()
                .ok_or(ElasticError::PoolCapacity)?
                .as_mut(),
            renderer.projection.as_mut(),
            factors,
            stages,
            input,
            output,
            channels,
        )?;
    }
    renderer.clear_pending_source();
    renderer.active = true;
    Ok(())
}

#[kithara::test]
fn projected_dsp_matches_scalar_speeds_across_successive_spans() {
    let mut actual = renderer();
    let mut scalar = renderer();
    for frames in [1, 7, 127] {
        for span in spans(actual.spec.sample_rate) {
            let span = span.for_output_range(0..frames).expect("output extent");
            scalar_projected(&mut scalar, span).expect("scalar DSP");
            actual.render_projected(span).expect("projected DSP");
            let actual = actual.scratch.as_deref().expect("actual PCM");
            let expected = scalar.scratch.as_deref().expect("scalar PCM");
            assert_eq!(actual.len(), expected.len());
            for (actual, expected) in actual.iter().zip(expected) {
                assert_eq!(actual.to_bits(), expected.to_bits(), "span={span:?}");
            }
        }
    }
}

#[kithara::test]
fn affine_speed_keeps_scalar_bits_at_full_width_boundaries() {
    let rate = NonZeroU32::new(44_100).expect("sample rate");
    for (origin, step, denominator, frames) in [
        (0, 0, 1, 17),
        (129, 1, 2, 257),
        (257, 3, 2, 257),
        (u128::MAX / 4, u128::MAX / 1024, u128::MAX / 2, 257),
        (u128::from(u64::MAX) * 1024 - 257, 1, 1024, 257),
        (0, 1, u128::MAX, u64::MAX),
    ] {
        let span = SourceSpan::try_from((
            origin,
            step,
            NonZeroU128::new(denominator).expect("nonzero denominator"),
            rate,
            frames,
        ))
        .expect("validated affine source extent");
        assert!(span.is_affine());
        let speed = span_speed(span, 0).expect("first scalar speed");
        for frame in [0, 1, frames / 2, frames - 1] {
            let scalar = span_speed(span, frame).expect("scalar speed inside the extent");
            assert_eq!(speed.to_bits(), scalar.to_bits(), "{span:?}, {frame}");
        }
        assert_eq!(
            span_speed(span, frames),
            Err(ElasticError::SampleCountOverflow)
        );
    }
}

#[kithara::test]
fn prime_source_history_uses_the_future_cascade_stride() {
    let mut renderer = renderer();
    renderer.trajectory = SourceTrajectory::new(1.0);
    let span = SourceSpan::try_from((64, 1, NonZeroU128::MIN, renderer.spec.sample_rate, 32))
        .expect("continuation of retained history");
    let plan = StagePlan {
        post: 3,
        pre: 3,
        ..StagePlan::default()
    };
    for stages in 1..=3 {
        let step = 1_u64 << stages;
        let mut expected = Vec::new();
        for index in 0..6_u64 {
            let source = 64 + index * step - 3 * step;
            let mut frame = [0.0; 2];
            sample_projected_frame(
                renderer.residency.as_ref().expect("resident source"),
                Some(Fraction {
                    numerator: u128::from(source),
                    denominator: NonZeroU128::MIN,
                }),
                Some(Fraction {
                    numerator: u128::from(source + step),
                    denominator: NonZeroU128::MIN,
                }),
                span,
                None,
                &mut frame,
            )
            .expect("scalar stride sample");
            expected.extend(frame);
        }
        renderer
            .prepare_prime_source(span, plan, stages)
            .expect("cascade prime source");
        assert_eq!(
            renderer.pending_source.as_deref().expect("prime PCM"),
            expected,
            "history and future must share stride {step}"
        );
    }
}

#[kithara::test]
fn production_cascade_prime_history_fits_residency_budget() {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("sample rate"));
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.05)
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools());
    renderer.prepare_engine_latency(spec).expect("prepared DSP");
    let capabilities = renderer
        .engine
        .as_ref()
        .expect("prepared engine")
        .capabilities();
    let (stages, stretch) = renderer.projection_cascade(capabilities).expect("cascade");
    assert_eq!(stretch, 3);
    let plans = stage_plans(capabilities.latency(), stages, stretch);
    let prime_history = plans[0].pre << stretch;
    let resident = renderer.residency.as_ref().expect("residency");
    assert!(
        resident.history_frames >= prime_history,
        "history_frames {} must cover stretch-{stretch} prime history {prime_history}",
        resident.history_frames
    );
}

#[kithara::test]
#[case::source_one(1, 64, (3, 0))]
#[case::source_two(2, 64, (2, 2))]
#[case::source_three(3, 64, (2, 2))]
#[case::output_one(8, 1, (3, 0))]
#[case::output_two(8, 2, (2, 1))]
#[case::output_three(8, 3, (2, 1))]
#[case::full_packet(4, 8, (3, 3))]
fn cascade_respects_prepared_frame_limits(
    #[case] source: usize,
    #[case] output: usize,
    #[case] expected: (usize, usize),
) {
    let config = kithara_stretch::ElasticConfig::builder()
        .backend(StretchKind::Signalsmith)
        .pools(pools())
        .sample_rate(48_000)
        .channels(2)
        .max_source_frames(source)
        .max_output_frames(output)
        .build()
        .expect("prepared shape");
    let capabilities = ElasticCapabilities::from_config(
        &config,
        ElasticLatency::new(1024, 1024),
        StretchKind::Signalsmith.capabilities(),
    );
    let (stages, stretch) = cascade_for(capabilities, (20.0, 20.0), 0.05).expect("cascade");
    let plans = stage_plans(capabilities.latency(), stages, stretch);
    let mut frames = 1;
    for (stage, plan) in plans[..stages].iter().enumerate() {
        let produced = frames * plan.ratio;
        let request = ElasticRequest::new(frames, produced).expect("stage request");
        assert_eq!(
            capabilities.validate(request, frames * 2, produced * 2),
            Ok(()),
            "stage {stage}, source limit {source}, output limit {output}"
        );
        frames = produced;
    }
    assert_eq!((stages, stretch), expected);
}
