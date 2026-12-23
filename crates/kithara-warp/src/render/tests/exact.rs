use std::num::{NonZeroU64, NonZeroU128, NonZeroUsize};

use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::{AudioChunk, AudioChunkInfo};
use kithara_stretch::StretchKind;
use kithara_sync::SpeedCurve;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{WarpRenderer, chunk, fixtures::LaneFeed, renderer, spec};
use crate::{Pitch, WarpConfig, WarpControls, WarpControlsChange};

#[kithara::test]
#[kithara::hang_watchdog]
fn interrupted_keylock_crossfades_keep_the_current_curve_and_phase() {
    let mut render = |budgets: &[usize]| {
        let mut renderer = renderer(
            &WarpConfig::builder()
                .backend(StretchKind::Signalsmith)
                .controls(WarpControls::builder().pitch(Pitch::HELD).build())
                .speed(0.5)
                .build(),
        );
        let mut source = 0;
        let mut frame = 0;
        while frame < 64 {
            hang_tick!();
            if frame == 7 {
                renderer.apply(WarpControlsChange::Pitch(Pitch::default()));
            }
            if frame == 11 {
                renderer.apply(WarpControlsChange::Pitch(Pitch::HELD));
                renderer
                    .set_speed(
                        SpeedCurve::Ramp {
                            to: 1.0,
                            frames: NonZeroU64::new(8).expect("ramp"),
                        },
                        2,
                    )
                    .expect("replacement curve");
            }
            if frame == 19 {
                let phase = renderer
                    .trajectory
                    .span(0, spec().sample_rate, 1)
                    .expect("completed ramp phase")
                    .source_ratio_at(0)
                    .expect("exact phase");
                assert_eq!(phase, (23, NonZeroU128::new(2).expect("half frame")));
                renderer
                    .prepare_engine_latency(spec())
                    .expect("R6 identity transition");
                assert_eq!(
                    renderer
                        .trajectory
                        .span(0, spec().sample_rate, 1)
                        .expect("identity phase")
                        .source_ratio_at(0),
                    Some((12, NonZeroU128::MIN)),
                    "R6 identity rounds the half-frame tie forward under the tail crossfade"
                );
            }
            let next = if frame < 7 {
                7
            } else if frame < 11 {
                11
            } else {
                64
            };
            let output = mapped_render(
                &mut renderer,
                &mut source,
                budgets[frame % budgets.len()].min(next - frame),
            );
            let identity = frame >= 19;
            assert_positions(&output, frame, |frame| {
                if identity {
                    12.0 + frame_f64(frame - 19)
                } else if frame <= 11 {
                    frame_f64(frame) * 0.5
                } else {
                    let ramp = frame_f64((frame - 11).min(8));
                    5.5 + ramp * 0.5
                        + ramp * ramp / 32.0
                        + frame_f64((frame - 11).saturating_sub(8))
                }
            });
            frame += output.frames();
            if output.frames() > 0 {
                hang_reset!();
            }
        }
    };
    render(&[64]);
    render(&[1, 3, 7, 2, 11]);
}

fn frame_f64(frame: usize) -> f64 {
    f64::from(u32::try_from(frame).expect("test frame count fits u32"))
}

fn duration(source: f64) -> Duration {
    Duration::from_nanos(
        (source * 1_000_000_000.0 / f64::from(spec().sample_rate.get()))
            .floor()
            .to_u64()
            .expect("reference timestamp fits u64"),
    )
}

fn mapped_render(renderer: &mut WarpRenderer, source: &mut u64, budget: usize) -> AudioChunk {
    mapped_signal(renderer, source, budget, |frame| {
        frame.to_f32().expect("test source frame fits f32") / 4096.0
    })
}

#[kithara::test]
#[kithara::hang_watchdog]
#[case::varispeed(StretchKind::Glide; cfg(feature = "stretch-glide"))]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn a_failed_large_mapping_cannot_leak_scratch_into_a_smaller_quantum(#[case] backend: StretchKind) {
    hang_tick!();
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.5)
            .build(),
    );
    let mut source = 0;
    mapped_signal(&mut renderer, &mut source, 128, |_| 0.25);
    hang_reset!();
    renderer.prepare(spec());
    let meta = AudioChunkInfo {
        spec: spec(),
        frame_offset: source,
        ..Default::default()
    };
    let count = renderer
        .prepare_source_window(meta, 4096, 128)
        .expect("fault request")
        .get();
    let prepared = renderer.prepared_quantum.as_mut().expect("cached quantum");
    prepared.source_span =
        kithara_signal::SourceSpan::try_from((0, 1, NonZeroU128::MIN, spec().sample_rate, 1024))
            .expect("large mapping");
    let mut input = chunk(&renderer.pools, &vec![0.25; count * 2]);
    input.meta.frame_offset = source;
    source += count as u64;
    assert!(
        renderer
            .render_quantum(input)
            .continue_value()
            .expect("prepared input")
            .is_none()
    );
    assert!(
        renderer.scratch.as_ref().expect("scratch").is_empty(),
        "failure clears partial PCM"
    );
    hang_reset!();
    renderer.reset();
    let output = mapped_signal(&mut renderer, &mut source, 8, |_| 0.25);
    hang_reset!();
    assert_eq!(output.frames(), 8);
    assert_eq!(output.samples.len(), 16);
    assert_eq!(
        output
            .meta
            .source_span
            .expect("published mapping")
            .output_frames(),
        8
    );
    assert!(output.samples.iter().all(|sample| sample.is_finite()));
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn a_large_drain_limit_is_only_an_upper_bound(#[case] backend: StretchKind) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.5)
            .build(),
    );
    let input = chunk(&renderer.pools, &vec![0.25; 4096 * 2]);
    let mut feed = LaneFeed::default();
    drop(feed.feed(&mut renderer, input));
    drop(feed.end(&mut renderer));
    let capability = renderer
        .engine
        .as_ref()
        .expect("backend")
        .capabilities()
        .max_output_frames();
    let mut quanta = 0;
    while let Some(output) = renderer
        .drain(usize::MAX)
        .expect("an unbounded limit is accepted")
    {
        assert!(output.frames() <= capability);
        assert!(output.frames() > 0);
        quanta += 1;
        assert!(quanta < 128, "terminal drain converges");
        renderer.prepare(spec());
    }
    assert!(quanta > 0, "pending backend PCM is emitted");
    assert!(
        renderer
            .drain(usize::MAX)
            .expect("exhausted drain")
            .is_none()
    );
}

#[kithara::test]
fn unity_after_a_fractional_phase_reads_the_final_interpolation_sample() {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(StretchKind::Glide)
            .speed(0.5)
            .build(),
    );
    let mut source = 0;
    let first = mapped_signal(&mut renderer, &mut source, 1, |frame| {
        frame.to_f32().expect("test source frame fits f32") / 64.0
    });
    let phase = first
        .meta
        .source_span
        .expect("initial mapping")
        .source_ratio_at(1)
        .expect("half frame");
    assert_eq!(
        phase,
        (1, NonZeroU128::new(2).expect("half frame denominator"))
    );
    renderer
        .set_speed(SpeedCurve::Constant(1.0), 1)
        .expect("instant unity");
    let output = mapped_signal(&mut renderer, &mut source, 32, |frame| {
        frame.to_f32().expect("test source frame fits f32") / 64.0
    });
    assert_eq!(output.frames(), 32);
    assert_eq!(
        output
            .meta
            .source_span
            .expect("unity mapping")
            .source_ratio_at(0),
        Some(phase)
    );
    for (frame, samples) in output.samples.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(
            samples,
            &[(frame.to_f32().expect("test frame count fits f32") + 0.5) / 64.0; 2]
        );
    }
}

pub(super) fn mapped_signal(
    renderer: &mut WarpRenderer,
    source: &mut u64,
    budget: usize,
    signal: impl Fn(u64) -> f32,
) -> AudioChunk {
    renderer.prepare(spec());
    renderer
        .prepare_engine_latency(spec())
        .expect("prepared engine");
    let meta = AudioChunkInfo {
        spec: spec(),
        frame_offset: *source,
        visible_origin: Some(Duration::ZERO),
        source_revision: 7,
        timestamp: duration(f64::from(
            u32::try_from(*source).expect("test source frame fits u32"),
        )),
        ..AudioChunkInfo::default()
    };
    let frames = renderer
        .prepare_source_window(meta, 65_536, budget)
        .expect("bounded quantum")
        .get();
    let pools = renderer.pools.clone();
    let samples: Vec<_> = (0..frames)
        .flat_map(|offset| [signal(*source + offset as u64); 2])
        .collect();
    let mut input = chunk(&pools, &samples);
    input.meta = AudioChunkInfo {
        frames: u32::try_from(frames).expect("source size"),
        ..meta
    };
    *source += u64::try_from(frames).expect("source size");
    renderer
        .render_quantum(input)
        .continue_value()
        .expect("prepared input")
        .expect("rendered output")
}

#[kithara::test]
#[case::one(1)]
#[case::two(2)]
#[case::three(3)]
fn small_source_blocks_respect_prepared_frame_limits(#[case] source_block: usize) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(StretchKind::Signalsmith)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .source_block_frames(NonZeroUsize::new(source_block).expect("source block"))
            .speed(0.05)
            .build(),
    );
    let mut source = 0;
    for _ in 0..8 {
        let output = mapped_signal(&mut renderer, &mut source, 1, |_| 0.25);
        assert_eq!(output.frames(), 1);
        assert!(output.samples.iter().all(|sample| sample.is_finite()));
    }
}

#[kithara::test]
fn mapped_varispeed_filters_above_the_output_nyquist() {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(StretchKind::Glide)
            .speed(4.0)
            .build(),
    );
    let mut source = 0;
    let output = mapped_signal(&mut renderer, &mut source, 256, |frame| {
        if frame % 2 == 0 { 1.0 } else { -1.0 }
    });
    assert!(
        output.samples[64..]
            .iter()
            .all(|sample| sample.abs() < 0.05)
    );
    assert_positions(&output, 0, |frame| frame_f64(frame) * 4.0);
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn primed_native_unity_keeps_the_physical_impulse_at_its_source_frame(
    #[case] backend: StretchKind,
) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(1.0)
            .build(),
    );
    let mut source = 0;
    let output = mapped_signal(&mut renderer, &mut source, 1024, |frame| {
        if frame == 512 { 1.0 } else { 0.0 }
    });
    let peak = output
        .samples
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .max_by(|(_, first), (_, second)| first[0].abs().total_cmp(&second[0].abs()))
        .map(|(frame, _)| frame)
        .expect("impulse output");
    assert_eq!(peak, 512);
    assert_positions(&output, 0, frame_f64);
}

fn assert_positions(output: &AudioChunk, at: usize, expected: impl Fn(usize) -> f64) {
    let span = output
        .meta
        .source_span
        .expect("Warp owns the output mapping");
    for offset in 0..=output.frames() {
        assert_eq!(
            span.position_at(offset as u64),
            Some(duration(expected(at + offset))),
            "output boundary {}",
            at + offset
        );
    }
    assert_eq!(output.meta.timestamp, span.position_at(0).expect("start"));
    assert_eq!(
        output.meta.end_timestamp,
        span.position_at(output.frames() as u64).expect("end")
    );
}

#[kithara::test]
#[case::identity(StretchKind::Identity)]
#[case::resample(StretchKind::Glide)]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn every_engine_publishes_its_output_source_mapping(#[case] backend: StretchKind) {
    let config = WarpConfig::builder().backend(backend).speed(1.0).build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    let mut output_frame = 0;
    for budget in [3, 7, 11, 1, 29] {
        let output = mapped_render(&mut renderer, &mut source, budget);
        assert!(output.frames() <= budget);
        assert_eq!(output.meta.visible_origin, Some(Duration::ZERO));
        assert_eq!(output.meta.source_revision, 7);
        assert_positions(&output, output_frame, frame_f64);
        output_frame += output.frames();
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn an_unbounded_output_budget_stays_within_the_resident_shape(#[case] backend: StretchKind) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(4.0)
            .build(),
    );
    let mut source = 0;
    for _ in 0..3 {
        let output = mapped_render(&mut renderer, &mut source, usize::MAX);
        assert!(output.frames() <= renderer.source_block_frames.get());
        assert!(output.samples.iter().all(|sample| sample.is_finite()));
    }
}

#[kithara::test]
fn a_tighter_budget_replans_a_cached_quantum_before_rendering() {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(StretchKind::Glide)
            .speed(0.5)
            .build(),
    );
    renderer.prepare_engine_latency(spec()).expect("engine");
    let meta = AudioChunkInfo {
        spec: spec(),
        ..AudioChunkInfo::default()
    };
    renderer
        .prepare_source_window(meta, 65_536, 64)
        .expect("initial quantum");
    let frames = renderer
        .prepare_source_window(meta, 65_536, 3)
        .expect("new budget")
        .get();
    let pools = renderer.pools.clone();
    let mut input = chunk(&pools, &vec![0.5; frames * 2]);
    input.meta = AudioChunkInfo {
        frames: u32::try_from(frames).expect("frames"),
        ..meta
    };
    let output = renderer
        .render_quantum(input)
        .continue_value()
        .expect("prepared")
        .expect("output");
    assert_eq!(output.frames(), 3);
    assert_positions(&output, 0, |frame| frame_f64(frame) * 0.5);
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn switching_to_keylock_retains_the_full_reprime_history(#[case] backend: StretchKind) {
    let mut renderer = renderer(&WarpConfig::builder().backend(backend).speed(4.0).build());
    let mut source = 0;
    for _ in 0..128 {
        mapped_render(&mut renderer, &mut source, 512);
    }
    renderer.apply(WarpControlsChange::Pitch(Pitch::HELD));
    renderer
        .set_speed(SpeedCurve::Constant(0.05), 65_536)
        .expect("speed");
    renderer.prepare_engine_latency(spec()).expect("engine");
    let capabilities = renderer.engine.as_ref().expect("engine").capabilities();
    let needed = crate::render::renderer::max_prime_history(capabilities)
        .max(capabilities.latency().first() * 3);
    let resident = renderer.residency.as_ref().expect("history");
    assert!(resident.history_frames >= needed);
    let (numerator, denominator) = resident
        .history_position(needed as u64)
        .expect("mapped history");
    assert!(
        numerator / denominator
            >= u128::try_from(resident.start).expect("resident source start is nonnegative")
    );
    let output = mapped_render(&mut renderer, &mut source, 7);
    assert_positions(&output, 0, |frame| {
        262_144.0 + frame_f64(frame) * f64::from(0.05f32)
    });
    assert!(output.samples.iter().all(|sample| sample.is_finite()));
    assert!(output.samples.iter().any(|sample| sample.abs() > 1e-4));
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
fn projected_packet_cache_advances_output_frontier(#[case] backend: StretchKind) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.05)
            .build(),
    );
    let mut source = 0;
    renderer.prepare_engine_latency(spec()).expect("engine");
    let prepared_latency = renderer
        .engine
        .as_ref()
        .expect("engine")
        .capabilities()
        .latency()
        .second()
        .saturating_mul(renderer.projection_stages().expect("stages"));
    let meta = AudioChunkInfo {
        spec: spec(),
        frame_offset: source,
        ..AudioChunkInfo::default()
    };
    renderer
        .prepare_source_window(meta, 64, 5)
        .expect("prepared 5-frame quantum");
    let prepared_frontier = renderer
        .prepared_output_frontier()
        .expect("prepared output frontier")
        .get();
    assert_eq!(
        prepared_frontier,
        prepared_latency + 8,
        "preparing 5 frames at stretch-3 packet 8 must reserve latency + 8"
    );
    assert!(
        renderer
            .validate_speed_at(
                &SpeedCurve::Constant(0.5),
                u64::try_from(prepared_latency + 7).expect("lead"),
            )
            .is_ok(),
        "planning reserves prepared_output_frontier without committing validate_speed_at"
    );

    let output = mapped_render(&mut renderer, &mut source, 5);
    assert_eq!(output.frames(), 5);
    let latency = renderer.engine_latency().get();
    let frontier = renderer
        .prepared_output_frontier()
        .expect("output frontier")
        .get();
    assert_eq!(
        frontier,
        latency + 3,
        "remaining 3 frames of 8-frame stretch-3 packet must advance frontier"
    );
    assert!(
        renderer
            .validate_speed_at(
                &SpeedCurve::Constant(0.5),
                u64::try_from(latency + 2).expect("lead"),
            )
            .is_err(),
        "speed step inside leftover packet cache must be rejected"
    );
    assert!(
        renderer
            .validate_speed_at(
                &SpeedCurve::Constant(0.5),
                u64::try_from(latency + 3).expect("lead"),
            )
            .is_ok(),
        "speed step at leftover packet boundary must be accepted"
    );
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
fn mapped_drain_clears_leftover_packet_cache(#[case] backend: StretchKind) {
    let mut renderer = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.05)
            .build(),
    );
    let meta = AudioChunkInfo {
        spec: spec(),
        frame_offset: 0,
        ..AudioChunkInfo::default()
    };
    renderer.prepare(spec());
    renderer
        .prepare_source_window(meta, 64, 1)
        .expect("quantum");
    renderer
        .prepare_terminal_quantum(1)
        .expect("terminal input");
    let pools = renderer.pools.clone();
    let mut input = chunk(&pools, &[0.25, 0.25]);
    input.meta = AudioChunkInfo { frames: 1, ..meta };
    let first = renderer
        .render_quantum(input)
        .continue_value()
        .expect("input");
    let mut drained = first.map_or(0, |chunk| chunk.frames());
    while drained < 20 {
        renderer.prepare(spec());
        let chunk = renderer
            .drain(20 - drained)
            .expect("drain")
            .expect("remaining mapped tail");
        drained += chunk.frames();
    }
    assert_eq!(drained, 20);
    assert!(
        renderer
            .projection
            .as_ref()
            .expect("projection")
            .has_cached_output(),
        "20 % 8 == 4 leftover cached frames must remain at EOF before terminal drain"
    );
    renderer.prepare(spec());
    assert!(renderer.drain(64).expect("terminal drain").is_none());
    assert!(
        !renderer
            .projection
            .as_ref()
            .expect("projection")
            .has_cached_output(),
        "terminal drain must clear leftover packet cache"
    );
    assert_eq!(
        renderer
            .prepared_output_frontier()
            .expect("frontier after drain")
            .get(),
        0,
        "completed mapped drain must clear leftover packet cache"
    );
    assert!(
        renderer
            .validate_speed_at(&SpeedCurve::Constant(0.5), 0)
            .is_ok(),
        "speed step at 0 after completed drain must be accepted"
    );
}

#[kithara::test]
#[kithara::hang_watchdog]
fn keylock_replacement_is_source_aligned_and_quantum_independent() {
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut render = |budgets: &[usize]| {
        let mut renderer = renderer(&config);
        let mut source = 0;
        mapped_render(&mut renderer, &mut source, 31);
        renderer.apply(WarpControlsChange::Pitch(Pitch::default()));
        renderer
            .prepare_engine_latency(spec())
            .expect("replacement");
        let mut frame = 0;
        let mut samples = Vec::new();
        while frame < 257 {
            hang_tick!();
            let output = mapped_render(
                &mut renderer,
                &mut source,
                budgets[frame % budgets.len()].min(257 - frame),
            );
            assert_positions(&output, 0, |offset| 15.5 + frame_f64(frame + offset) * 0.5);
            frame += output.frames();
            if output.frames() > 0 {
                hang_reset!();
            }
            samples.extend_from_slice(&output.samples);
        }
        samples
    };
    let mut twin = renderer(&config);
    mapped_render(&mut twin, &mut 0, 31);
    let tail = supported_tail(&mut twin);
    let samples = render(&[257]);
    assert_fades_from(samples.as_chunks::<2>().0, &tail);
    assert_eq!(samples, render(&[1, 7, 3, 29]));
}

/// Output a renderer drains once its source stops, cut to the prefix source
/// supports. The prefix is measured before the drain consumes cached output.
pub(super) fn supported_tail(renderer: &mut WarpRenderer) -> Vec<[f32; 2]> {
    let supported = renderer
        .supported_tail_frames()
        .expect("supported tail frames");
    let mut tail = Vec::new();
    loop {
        renderer.prepare(spec());
        let Some(output) = renderer.drain(1).expect("drained tail") else {
            tail.truncate(supported);
            return tail;
        };
        tail.extend_from_slice(output.samples.as_chunks::<2>().0);
    }
}

/// Each output frame departs from the retired tail's source-supported
/// prefix. The bound is the incoming fade weight over that prefix.
pub(super) fn assert_fades_from(output: &[[f32; 2]], tail: &[[f32; 2]]) {
    let peak = output
        .iter()
        .chain(tail)
        .flatten()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
    let fade = tail.len().to_f32().expect("tail length fits f32");
    for (frame, (now, old)) in output.iter().zip(tail).enumerate() {
        let weight = (frame + 1).to_f32().expect("frame fits f32") / fade;
        for (now, old) in now.iter().zip(old) {
            assert!(
                (now - old).abs() <= weight * 2.0 * peak,
                "output frame {frame} is {now}, beyond fade weight {weight} of the drained tail {old}"
            );
        }
    }
}

#[kithara::test]
#[case::resample(StretchKind::Glide)]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn fractional_mapping_continues_through_speed_and_keylock_changes(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    let first = mapped_render(&mut renderer, &mut source, 7);
    assert_eq!(first.frames(), 7);
    assert_positions(&first, 0, |frame| frame_f64(frame) * 0.5);
    renderer
        .set_speed(SpeedCurve::Constant(1.0), 1)
        .expect("speed");
    renderer.apply(WarpControlsChange::Pitch(Pitch::default()));
    let second = mapped_render(&mut renderer, &mut source, 5);
    assert_eq!(second.frames(), 5);
    assert_positions(&second, 0, |frame| 3.5 + frame_f64(frame));
}

fn steps() -> SpeedCurve {
    SpeedCurve::Steps(Arc::from([(0, 0.5), (7, 1.25), (19, 0.75), (31, 1.0)]))
}

fn steps_integral(frame: usize) -> f64 {
    let first = frame_f64(frame.min(7)) * 0.5;
    let second = frame_f64(frame.saturating_sub(7).min(12)) * 1.25;
    let third = frame_f64(frame.saturating_sub(19).min(12)) * 0.75;
    first + second + third + frame_f64(frame.saturating_sub(31))
}

fn ramp_integral(frame: usize) -> f64 {
    let ramp = frame_f64(frame.min(32));
    0.5 * ramp + ramp * ramp / 64.0 + frame_f64(frame.saturating_sub(32)) * 1.5
}

#[kithara::hang_watchdog]
fn curve_output_for(
    backend: StretchKind,
    curve: SpeedCurve,
    budgets: &[usize],
    expected: impl Fn(usize) -> f64,
) -> (Vec<Duration>, Vec<f32>) {
    let identity = match &curve {
        SpeedCurve::Steps(steps) if backend != StretchKind::Glide => steps
            .last()
            .filter(|(_, speed)| *speed == 1.0)
            .map(|(frame, _)| usize::try_from(*frame).expect("identity step")),
        _ => None,
    };
    let config = WarpConfig::builder()
        .backend(backend)
        .maybe_controls(
            ((backend != StretchKind::Glide).then_some(Pitch::HELD))
                .map(|pitch| WarpControls::builder().pitch(pitch).build()),
        )
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    renderer.set_speed(curve, 1).expect("curve");
    let mut source = 0;
    let mut frame = 0;
    let mut positions = Vec::new();
    let mut samples = Vec::new();
    while frame < 64 {
        hang_tick!();
        let budget = budgets[frame % budgets.len()].min(64 - frame);
        let output = mapped_render(&mut renderer, &mut source, budget);
        assert!(output.frames() <= budget);
        let snap = identity
            .filter(|identity| frame >= *identity)
            .map_or(0.0, |identity| {
                expected(identity).round() - expected(identity)
            });
        assert_positions(&output, frame, |boundary| expected(boundary) + snap);
        let mapping = output.meta.source_span.expect("mapping");
        positions.extend(
            (0..output.frames())
                .map(|offset| mapping.position_at(offset as u64).expect("position")),
        );
        samples.extend_from_slice(&output.samples);
        frame += output.frames();
        if output.frames() > 0 {
            hang_reset!();
        }
    }
    assert_eq!(positions.len(), 64);
    (positions, samples)
}

fn curve_output(
    curve: SpeedCurve,
    budgets: &[usize],
    expected: impl Fn(usize) -> f64,
) -> (Vec<Duration>, Vec<f32>) {
    curve_output_for(StretchKind::Glide, curve, budgets, expected)
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn native_curves_are_exact_and_partition_independent(#[case] backend: StretchKind) {
    for (curve, integral) in [
        (steps(), steps_integral as fn(usize) -> f64),
        (
            SpeedCurve::Ramp {
                to: 1.5,
                frames: NonZeroU64::new(32).expect("duration"),
            },
            ramp_integral,
        ),
    ] {
        let whole = curve_output_for(backend, curve.clone(), &[64], integral);
        let split = curve_output_for(backend, curve, &[1, 3, 7, 2, 11], integral);
        assert_eq!(split, whole);
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn native_minimum_speed_keeps_exact_positions(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.05)
        .build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    let mut at = 0;
    for budget in [3, 7, 11, 1, 29] {
        let output = mapped_render(&mut renderer, &mut source, budget);
        assert_positions(&output, at, |frame| frame_f64(frame) * f64::from(0.05_f32));
        assert!(output.samples.iter().all(|sample| sample.is_finite()));
        at += output.frames();
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn native_pitch_cascade_reports_its_full_latency(#[case] backend: StretchKind) {
    let mut single = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.5)
            .build(),
    );
    let baseline = single
        .prepare_engine_latency(spec())
        .expect("single-stage latency")
        .get();
    let mut slow = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(0.05)
            .build(),
    );
    let latency = slow.prepare_engine_latency(spec()).expect("slow latency");
    let expected_stages = match backend {
        StretchKind::Signalsmith => 3,
        StretchKind::Bungee => 2,
        other => panic!("unexpected backend {other:?}"),
    };
    assert_eq!(
        slow.projection_stages().expect("cascade stages"),
        expected_stages
    );
    assert_eq!(latency.get(), baseline * expected_stages);
    assert_eq!(slow.engine_latency(), latency);
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn replacing_a_curve_during_drain_applies_at_the_next_frame(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    let first = mapped_render(&mut renderer, &mut source, 7);
    assert_eq!(first.frames(), 7);
    renderer.prepare(spec());
    let tail = renderer.drain(3).expect("drain").expect("retained source");
    assert_positions(&tail, 7, |frame| frame_f64(frame) * 0.5);
    renderer
        .set_speed(SpeedCurve::Constant(1.0), 2)
        .expect("replacement");
    renderer.prepare_engine_latency(spec()).expect("re-prime");
    let next = renderer.drain(2).expect("drain").expect("retained source");
    assert_eq!(next.frames(), 2);
    assert_eq!(next.meta.render_revision, 2);
    assert_eq!(next.meta.source_span.expect("mapping").render_revision(), 2);
    assert_positions(&next, 0, |frame| 5.0 + frame_f64(frame));
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn repriming_reads_the_published_history_not_the_replacement_curve(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    renderer
        .set_speed(
            SpeedCurve::Ramp {
                to: 1.5,
                frames: NonZeroU64::new(32).expect("duration"),
            },
            1,
        )
        .expect("ramp");
    let mut source = 0;
    let first = mapped_render(&mut renderer, &mut source, 7);
    renderer
        .set_speed(SpeedCurve::Constant(0.75), 2)
        .expect("replacement");
    renderer.prepare_engine_latency(spec()).expect("re-prime");
    let history = renderer.residency.as_ref().expect("source history");
    for before in 0..=7 {
        assert_eq!(
            history.history_position(before),
            first
                .meta
                .source_span
                .expect("mapping")
                .source_ratio_at(7 - before)
        );
    }
}

#[kithara::test]
fn steps_integral_is_exact_and_partition_independent() {
    let whole = curve_output(steps(), &[64], steps_integral);
    let split = curve_output(steps(), &[1, 3, 7, 2, 11], steps_integral);
    assert_eq!(split.0, whole.0);
    assert_eq!(split.1, whole.1);
}

#[kithara::test]
fn ramp_integral_is_exact_and_partition_independent() {
    let curve = SpeedCurve::Ramp {
        to: 1.5,
        frames: NonZeroU64::new(32).expect("duration"),
    };
    let whole = curve_output(curve.clone(), &[64], ramp_integral);
    let split = curve_output(curve, &[1, 3, 7, 2, 11], ramp_integral);
    assert_eq!(split.0, whole.0);
    assert_eq!(split.1, whole.1);
}

#[kithara::test]
#[kithara::hang_watchdog]
fn replacing_a_ramp_preserves_its_exact_current_speed_and_position() {
    let config = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    renderer
        .set_speed(
            SpeedCurve::Ramp {
                to: 1.5,
                frames: NonZeroU64::new(32).expect("duration"),
            },
            1,
        )
        .expect("ramp");
    let mut source = 0;
    let first = mapped_render(&mut renderer, &mut source, 7);
    assert_eq!(first.frames(), 7);
    assert_positions(&first, 0, ramp_integral);
    renderer
        .set_speed(
            SpeedCurve::Ramp {
                to: 1.0,
                frames: NonZeroU64::new(8).expect("duration"),
            },
            2,
        )
        .expect("replacement");
    let mut frame = 0;
    while frame < 12 {
        hang_tick!();
        let output = mapped_render(&mut renderer, &mut source, (12 - frame).min(3));
        assert_positions(&output, frame, |offset| {
            let ramp = frame_f64(offset.min(8));
            4.265_625
                + 0.718_75 * ramp
                + 0.281_25 * ramp * ramp / 16.0
                + frame_f64(offset.saturating_sub(8))
        });
        frame += output.frames();
        if output.frames() > 0 {
            hang_reset!();
        }
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn eof_drain_obeys_each_output_budget_and_keeps_mapping(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    let output = mapped_render(&mut renderer, &mut source, 31);
    assert_eq!(output.frames(), 31);
    assert_eq!(output.meta.visible_origin, Some(Duration::ZERO));
    assert_eq!(output.meta.source_revision, 7);
    assert_positions(&output, 0, |frame| frame_f64(frame) * 0.5);
    renderer.prepare(spec());
    assert!(renderer.drain(0).expect("zero budget").is_none());
    let mut frame = 31;
    for budget in [1, 2, 7, 3].into_iter().cycle().take(32_768) {
        renderer.prepare(spec());
        let Some(output) = renderer.drain(budget).expect("bounded drain") else {
            break;
        };
        assert!(output.frames() <= budget);
        assert_eq!(output.meta.visible_origin, Some(Duration::ZERO));
        assert_eq!(output.meta.source_revision, 7);
        assert_positions(&output, frame, |frame| frame_f64(frame) * 0.5);
        frame += output.frames();
    }
    renderer.prepare(spec());
    assert!(renderer.drain(1).expect("completed drain").is_none());
    assert!(frame > 31);
}

#[kithara::test]
fn resampled_pcm_uses_the_published_fractional_phase() {
    let config = WarpConfig::builder()
        .backend(StretchKind::Glide)
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    let mut source = 0;
    for budget in [7, 3, 1, 11] {
        let output = mapped_render(&mut renderer, &mut source, budget);
        let span = output.meta.source_span.expect("mapping");
        for (frame, &samples) in output.samples.as_chunks::<2>().0.iter().enumerate() {
            let (numerator, denominator) = span.source_ratio_at(frame as u64).expect("position");
            let numerator = u32::try_from(numerator).expect("test phase numerator fits u32");
            let denominator =
                u32::try_from(denominator.get()).expect("test phase denominator fits u32");
            let position = f64::from(numerator) / f64::from(denominator);
            let floor = position
                .floor()
                .to_f32()
                .expect("reference sample fits f32");
            let first = floor / 4096.0;
            let second = (floor + 1.0) / 4096.0;
            let expected = (second - first).mul_add(
                position
                    .fract()
                    .to_f32()
                    .expect("reference fraction fits f32"),
                first,
            );
            assert_eq!(samples, [expected, expected]);
        }
    }
}

/// Retiring a keylocked engine into vinyl varispeed fades the source-supported
/// prefix of its tail into the exact mapped interpolation.
#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn keylock_retirement_crossfades_the_drained_tail_into_exact_mapped_output(
    #[case] backend: StretchKind,
) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let exact = |frame: usize| {
        let position = 3.5 + frame.to_f32().expect("test frame count fits f32");
        let first = position.floor() / 4096.0;
        let second = (position.floor() + 1.0) / 4096.0;
        (second - first).mul_add(0.5, first)
    };
    let mut twin = renderer(&config);
    mapped_render(&mut twin, &mut 0, 7);
    let tail = supported_tail(&mut twin);
    let mut renderer = renderer(&config);
    let mut source = 0;
    mapped_render(&mut renderer, &mut source, 7);
    let latency = renderer.engine_latency().get();
    renderer
        .set_speed(SpeedCurve::Constant(1.0), 2)
        .expect("speed");
    renderer.apply(WarpControlsChange::Pitch(Pitch::default()));
    let mut output = Vec::new();
    while output.len() < tail.len() + latency {
        let quantum = mapped_render(&mut renderer, &mut source, 128);
        assert_positions(&quantum, output.len(), |frame| 3.5 + frame_f64(frame));
        output.extend_from_slice(quantum.samples.as_chunks::<2>().0);
    }
    assert_fades_from(&output, &tail);
    for (frame, &samples) in output.iter().enumerate().skip(tail.len()) {
        assert_eq!(samples, [exact(frame); 2], "output frame {frame}");
    }
}

#[kithara::test]
#[case::resample(StretchKind::Glide)]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn terminal_quantum_and_drain_do_not_map_padding_as_source(#[case] backend: StretchKind) {
    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .speed(0.5)
        .build();
    let mut renderer = renderer(&config);
    renderer.prepare(spec());
    renderer.prepare_engine_latency(spec()).expect("engine");
    let meta = AudioChunkInfo {
        spec: spec(),
        ..AudioChunkInfo::default()
    };
    renderer
        .prepare_source_window(meta, 65_536, 31)
        .expect("quantum");
    renderer
        .prepare_terminal_quantum(3)
        .expect("terminal input");
    let pools = renderer.pools.clone();
    let mut input = chunk(&pools, &[0.1, 0.1, 0.2, 0.2, 0.3, 0.3]);
    input.meta = AudioChunkInfo { frames: 3, ..meta };
    let first = renderer
        .render_quantum(input)
        .continue_value()
        .expect("input");
    let mut frames = 0;
    if let Some(output) = first {
        assert_positions(&output, frames, |frame| frame_f64(frame) * 0.5);
        frames += output.frames();
    }
    for _ in 0..8 {
        renderer.prepare(spec());
        let Some(output) = renderer.drain(1).expect("tail") else {
            break;
        };
        assert_eq!(output.frames(), 1);
        assert_positions(&output, frames, |frame| frame_f64(frame) * 0.5);
        frames += output.frames();
    }
    assert_eq!(frames, 6);
    assert_eq!(
        renderer.rendered_source_end(),
        Some((3, spec().sample_rate))
    );
    assert!(renderer.drain(1).expect("completed").is_none());
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn native_moving_curve_eof_preserves_duration_mapping_and_drain_partitions(
    #[case] backend: StretchKind,
) {
    const CURVE_FRAMES: u64 = 65_536;

    let source_at = |frame| {
        let frame = frame_f64(frame);
        frame * 1.125 + frame * frame / 1_048_576.0
    };
    let render = |short, budget| {
        let config = WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .speed(1.125)
            .build();
        let mut renderer = renderer(&config);
        renderer
            .set_speed(
                SpeedCurve::Ramp {
                    to: 1.25,
                    frames: NonZeroU64::new(CURVE_FRAMES).expect("ramp duration"),
                },
                1,
            )
            .expect("native tempo ramp");
        let latency = renderer
            .prepare_engine_latency(spec())
            .expect("engine")
            .get();
        assert!(renderer.trajectory.requires_quanta());
        let meta = AudioChunkInfo {
            spec: spec(),
            visible_origin: Some(Duration::ZERO),
            source_revision: 7,
            ..Default::default()
        };
        let required = renderer
            .prepare_source_window(meta, 65_536, 128)
            .expect("finite source window")
            .get();
        let source_frames = if short { 3 } else { required };
        if !short {
            assert!(
                source_frames > latency,
                "source extends beyond native latency"
            );
        }
        renderer
            .prepare_terminal_quantum(source_frames)
            .expect("true source EOF");
        let pools = renderer.pools.clone();
        let mut input = chunk(&pools, &vec![0.25; source_frames * 2]);
        input.meta = AudioChunkInfo {
            frames: u32::try_from(source_frames).expect("finite source frames"),
            ..meta
        };
        let first = renderer
            .render_quantum(input)
            .continue_value()
            .expect("terminal quantum")
            .expect("terminal PCM");
        assert!(first.frames() > 0 && first.frames() <= 128);
        assert!(
            renderer
                .projection
                .as_ref()
                .expect("native projection")
                .feed
                .is_some()
        );
        assert_positions(&first, 0, source_at);
        let mut frame = first.frames();
        let mut samples = first.samples.to_vec();
        renderer.prepare(spec());
        assert!(renderer.drain(0).expect("zero drain budget").is_none());
        for _ in 0..=source_frames {
            renderer.prepare(spec());
            let Some(output) = renderer.drain(budget).expect("bounded native drain") else {
                break;
            };
            assert!(output.frames() > 0 && output.frames() <= budget);
            assert_eq!(output.meta.visible_origin, Some(Duration::ZERO));
            assert_eq!(output.meta.source_revision, 7);
            assert_positions(&output, frame, source_at);
            frame += output.frames();
            samples.extend_from_slice(&output.samples);
        }
        let source_end = frame_f64(source_frames);
        let expected = (0..source_frames)
            .take_while(|&frame| source_at(frame) < source_end)
            .count();
        assert_eq!(
            frame, expected,
            "only source-supported output frames survive EOF"
        );
        assert!(frame < usize::try_from(CURVE_FRAMES).expect("ramp duration"));
        assert!(source_at(frame - 1) < source_end && source_at(frame) >= source_end);
        assert!(samples.iter().all(|sample| sample.is_finite()));
        renderer.prepare(spec());
        assert!(renderer.drain(1).expect("exhausted drain").is_none());
        (source_frames, samples)
    };
    for short in [true, false] {
        let reference = render(short, 128);
        for budget in [1, 7] {
            assert_eq!(
                render(short, budget),
                reference,
                "drain budget={budget}, short={short}"
            );
        }
    }
}
