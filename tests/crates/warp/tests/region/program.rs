use std::num::NonZeroU64;

use kithara::{signal::ExponentialApproach, warp::SourceTrajectory};

use super::*;

#[kithara::test]
#[case::constant(0)]
#[case::ramp(1)]
#[case::steps(2)]
#[case::approach(3)]
fn accepted_source_law_matches_rendered_pcm_geometry(#[case] law: usize) {
    let curve = match law {
        0 => SpeedCurve::Constant(1.25),
        1 => SpeedCurve::Ramp {
            to: 1.5,
            frames: NonZeroU64::new(512).expect("ramp duration"),
        },
        2 => SpeedCurve::Steps(Arc::from([(64, 0.75), (256, 1.25)])),
        3 => SpeedCurve::Approach(ExponentialApproach::new(1.0, 1.5, 220.5).expect("approach")),
        _ => unreachable!("four source laws"),
    };
    let expected = |frame: u64| {
        let frame = frame.to_f64().expect("output frame");
        match law {
            0 => 1.25 * frame,
            1 => {
                let ramp = frame.min(512.0);
                ramp + ramp * ramp / 2048.0 + (frame - ramp) * 1.5
            }
            2 => {
                frame.min(64.0)
                    + (frame - 64.0).clamp(0.0, 192.0) * 0.75
                    + (frame - 256.0).max(0.0) * 1.25
            }
            3 => 1.5 * frame + 0.5 * 220.5 * (-frame / 220.5).exp_m1(),
            _ => unreachable!("four source laws"),
        }
    };
    for sample_rate in [8_000, 48_000] {
        for quantum in [1, 97, 128] {
            let spec = AudioSpec::stereo(NonZeroU32::new(sample_rate).expect("rate"));
            let config = WarpConfig::builder()
                .backend(StretchKind::Signalsmith)
                .speed(1.0)
                .render_quantum_frames(NonZero::new(128).expect("quantum"))
                .build();
            let pools = pools();
            let mut renderer = Warp::new((), &config).renderer(spec, pools.clone());
            renderer.set_speed(curve.clone(), 1).expect("accepted law");
            let mut program = SourceTrajectory::new(1.0);
            program.replace(curve.clone()).expect("projected law");
            let samples = vec![0.25; 65_536 * CH];
            let mut input = 0;
            let mut output = 0_u64;
            let mut energy = 0.0;
            while output < 1_024 {
                renderer.prepare_engine_latency(spec).expect("engine");
                let budget = quantum.min(usize::try_from(1_024 - output).expect("remaining"));
                let meta = AudioChunkInfo {
                    spec,
                    frame_offset: input,
                    ..Default::default()
                };
                let frames = renderer
                    .prepare_source_window(meta, 32_768, budget)
                    .expect("checked input window")
                    .get();
                let chunk = renderer
                    .render_quantum(AudioChunk::new(
                        AudioChunkInfo {
                            frames: u32::try_from(frames).expect("input frames"),
                            ..meta
                        },
                        sample_buffer(&pools, &samples[..frames * CH]),
                    ))
                    .continue_value()
                    .expect("prepared shape")
                    .expect("PCM output");
                assert!(chunk.frames() > 0 && chunk.frames() <= budget);
                let span = chunk.meta.source_geometry().expect("PCM geometry");
                for local in [0, u64_of(chunk.frames())] {
                    let frame = output + local;
                    let ratio = span.source_ratio_at(local).expect("consumed boundary");
                    let actual = ratio.0.to_f64().expect("numerator")
                        / ratio.1.get().to_f64().expect("denominator");
                    let projected = program
                        .at_offset(0, spec.sample_rate, frame)
                        .expect("canonical projection");
                    let projected = projected.0.to_f64().expect("numerator")
                        / projected.1.get().to_f64().expect("denominator");
                    assert!((actual - expected(frame)).abs() <= 1e-6);
                    assert!((actual - projected).abs() <= 1e-6);
                }
                assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
                energy += chunk
                    .samples
                    .iter()
                    .map(|sample| f64::from(*sample).powi(2))
                    .sum::<f64>();
                input += u64_of(frames);
                output += u64_of(chunk.frames());
            }
            assert!(energy > 0.0, "the renderer produces a signal");
        }
    }
}
