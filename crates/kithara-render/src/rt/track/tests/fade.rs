use std::num::NonZeroU32;

use kithara_test_utils::kithara;
use num_traits::{AsPrimitive, cast};

use crate::{CrossfadeLength::Seconds, CrossfadeSettings, rt::track::fade::TrackFade};

#[kithara::rtsan_forbid_blocking]
fn render_fade_realtime(
    fade: &mut TrackFade,
    context: &kithara_warp::RenderContext<'_>,
    frame: kithara_signal::SessionFrame,
    inputs: &mut [&mut [f32]],
    outputs: &mut [&mut [f32]],
    frames: usize,
) {
    fade.prepare(context, frame);
    fade.mix_range(inputs, outputs, 0..frames);
    fade.advance(frames);
}

#[kithara::test]
fn a_declick_stop_keeps_its_consumed_fraction_when_the_rate_changes() {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let mut fade = TrackFade::default();
    fade.play(rate);
    fade.declick_out(
        CrossfadeSettings {
            duration: Seconds(0.004),
            ..Default::default()
        },
        rate,
    );
    let mut left = [1.0; 6];
    let mut right = left;
    let mut output_left = [0.0; 6];
    let mut output_right = output_left;
    fade.mix_range(
        &mut [&mut left, &mut right],
        &mut [&mut output_left, &mut output_right],
        0..2,
    );
    fade.advance(2);
    fade.update_sample_rate(NonZeroU32::new(2_000).expect("rate"));
    assert_eq!(fade.remaining(), 4);
    fade.mix_range(
        &mut [&mut left, &mut right],
        &mut [&mut output_left, &mut output_right],
        2..6,
    );
    fade.advance(4);
    assert_eq!(output_left, [0.75, 0.5, 0.375, 0.25, 0.125, 0.0]);
    assert_eq!(output_right, output_left);
    assert!(fade.settled());
}

#[kithara::test]
fn a_declick_stop_changes_its_first_frame_and_reaches_silence_on_its_last() {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let mut fade = TrackFade::default();
    fade.play(rate);
    fade.declick_out(
        CrossfadeSettings {
            duration: Seconds(0.004),
            ..Default::default()
        },
        rate,
    );
    let mut left = [1.0; 4];
    let mut right = left;
    let mut output_left = [0.0; 4];
    let mut output_right = output_left;
    fade.mix_range(
        &mut [&mut left, &mut right],
        &mut [&mut output_left, &mut output_right],
        0..4,
    );
    fade.advance(4);
    assert_eq!(output_left, [0.75, 0.5, 0.25, 0.0]);
    assert_eq!(output_right, output_left);
    assert_eq!(fade.remaining(), 0);
    assert!(fade.settled());
}

use crate::CrossfadeCurve;

#[kithara::test]
fn rendered_linear_fade_reaches_both_exact_endpoints() {
    let settings = CrossfadeSettings::new(Seconds(0.004), CrossfadeCurve::Linear, 1.0, 0.5)
        .expect("valid settings");
    let mut fade = TrackFade::default();
    fade.fade_in(
        crate::mock::envelope(settings),
        NonZeroU32::new(1_000).expect("nonzero"),
    );
    let mut input_l = [1.0; 4];
    let mut input_r = [1.0; 4];
    let mut output_l = [0.0; 4];
    let mut output_r = [0.0; 4];
    fade.mix_range(
        &mut [&mut input_l, &mut input_r],
        &mut [&mut output_l, &mut output_r],
        0..4,
    );
    fade.advance(4);
    assert_eq!(output_l[0], 0.0);
    assert_eq!(output_l[3], 1.0);
    assert_eq!(output_l, output_r);
    assert!(fade.settled());
}

/// Frame `i` of a fade over `n` frames sounds `gains(i / (n − 1))` of its input: the incoming
/// gain on the way up from silence, the outgoing one on the way down from full level.
#[kithara::test]
fn a_fade_sounds_its_crossfade_gains_frame_by_frame() {
    const LAW_FRAMES: usize = 16;

    fn sounded(fade: &mut TrackFade) -> [f32; LAW_FRAMES] {
        let mut input_l = [1.0; LAW_FRAMES];
        let mut input_r = [1.0; LAW_FRAMES];
        let mut output_l = [0.0; LAW_FRAMES];
        let mut output_r = [0.0; LAW_FRAMES];
        fade.mix_range(
            &mut [&mut input_l, &mut input_r],
            &mut [&mut output_l, &mut output_r],
            0..LAW_FRAMES,
        );
        fade.advance(LAW_FRAMES);
        output_l
    }

    let sample_rate = NonZeroU32::new(1_000).expect("nonzero");
    let settings = CrossfadeSettings::new(Seconds(0.016), CrossfadeCurve::EqualPower, 0.7, 0.3)
        .expect("valid settings");
    let law = |frame: usize| {
        let frame = cast::<usize, f32>(frame).unwrap_or(f32::MAX);
        let last = cast::<usize, f32>(LAW_FRAMES - 1).unwrap_or(f32::MAX);
        settings.gains(frame / last)
    };
    let mut fade = TrackFade::default();

    fade.fade_in(crate::mock::envelope(settings), sample_rate);
    let rising = sounded(&mut fade);
    fade.fade_out(crate::mock::envelope(settings), sample_rate);
    let falling = sounded(&mut fade);

    for frame in 0..LAW_FRAMES {
        let (out, into) = law(frame);
        assert_eq!(rising[frame], into, "fade-in frame {frame}");
        assert_eq!(falling[frame], out, "fade-out frame {frame}");
    }
}

#[kithara::test]
fn chunked_fades_keep_the_gain_law_through_the_settled_tail() {
    const FADE_FRAMES: usize = 513;
    const RENDER_FRAMES: usize = 772;
    let sample_rate = NonZeroU32::new(1_000).expect("nonzero rate");
    for curve in [CrossfadeCurve::Linear, CrossfadeCurve::EqualPower] {
        for depth in [0.0, 0.7, 1.0] {
            let settings =
                CrossfadeSettings::new(Seconds(0.513), curve, depth, 0.3).expect("valid settings");
            for outgoing in [false, true] {
                let mut fade = TrackFade::default();
                if outgoing {
                    fade.play(sample_rate);
                    fade.fade_out(crate::mock::envelope(settings), sample_rate);
                } else {
                    fade.fade_in(crate::mock::envelope(settings), sample_rate);
                }
                let mut left = [1.0; RENDER_FRAMES];
                let mut right = left;
                let mut output_left = [0.0; RENDER_FRAMES];
                let mut output_right = output_left;
                fade.mix_range(
                    &mut [&mut left, &mut right],
                    &mut [&mut output_left, &mut output_right],
                    0..RENDER_FRAMES,
                );
                for (frame, actual) in output_left.iter().enumerate() {
                    let frame = cast::<usize, f32>(frame).expect("frame fits f32");
                    let last = cast::<usize, f32>(FADE_FRAMES - 1).expect("length fits f32");
                    let (out, into) = settings.gains(frame / last);
                    let expected = if outgoing { out } else { into };
                    assert_eq!(actual.to_bits(), expected.to_bits());
                }
                assert_eq!(output_left, output_right);
            }
        }
    }
}

#[kithara::test]
fn long_fades_keep_the_gain_law_at_curve_edges_and_the_settled_tail() {
    let rate = NonZeroU32::new(1_000).expect("nonzero rate");
    let settings = CrossfadeSettings::new(Seconds(1_000.001), CrossfadeCurve::EqualPower, 0.7, 0.3)
        .expect("valid settings");
    for first in [0, 5, 999_980] {
        for outgoing in [false, true] {
            let mut fade = TrackFade::default();
            if outgoing {
                fade.play(rate);
                fade.fade_out(crate::mock::envelope(settings), rate);
            } else {
                fade.fade_in(crate::mock::envelope(settings), rate);
            }
            fade.advance(first);
            let mut left = [0.25; 33];
            let mut right = [-0.75; 33];
            let mut output_left = [0.125; 33];
            let mut output_right = [-0.25; 33];
            fade.mix_range(
                &mut [&mut left, &mut right],
                &mut [&mut output_left, &mut output_right],
                0..33,
            );
            for (offset, (&left, &right)) in output_left.iter().zip(&output_right).enumerate() {
                let frame = cast::<usize, f32>(first + offset).expect("frame fits f32");
                let (out, into) = settings.gains(frame / 1_000_000.0);
                let gain = if outgoing { out } else { into };
                assert_eq!(left.to_bits(), 0.25_f32.mul_add(gain, 0.125).to_bits());
                assert_eq!(right.to_bits(), (-0.75_f32).mul_add(gain, -0.25).to_bits());
            }
        }
    }
}

#[kithara::test]
fn long_fades_keep_gain_bits_across_block_partitions() {
    const FRAMES: usize = 517;
    let rate = NonZeroU32::new(48_000).expect("nonzero rate");
    for curve in [CrossfadeCurve::Linear, CrossfadeCurve::EqualPower] {
        let settings =
            CrossfadeSettings::new(Seconds(699.050_66), curve, 0.7, 0.5).expect("valid settings");
        for (outgoing, declick) in [(false, false), (true, false), (true, true)] {
            for first in [16_777_215, 16_777_216, 16_777_217] {
                let mut expected = None;
                for block in [1, 7, 128, 256, FRAMES] {
                    let mut fade = TrackFade::default();
                    if outgoing {
                        fade.play(rate);
                        if declick {
                            fade.declick_out(settings, rate);
                        } else {
                            fade.fade_out(crate::mock::envelope(settings), rate);
                        }
                    } else {
                        fade.fade_in(crate::mock::envelope(settings), rate);
                    }
                    assert_eq!(fade.remaining(), 33_554_432);
                    fade.advance(first);
                    let mut left = [1.0; FRAMES];
                    let mut right = [-1.0; FRAMES];
                    let mut output_left = [0.0; FRAMES];
                    let mut output_right = [0.0; FRAMES];
                    for start in (0..FRAMES).step_by(block) {
                        let end = (start + block).min(FRAMES);
                        fade.mix_range(
                            &mut [&mut left, &mut right],
                            &mut [&mut output_left, &mut output_right],
                            start..end,
                        );
                        fade.advance(end - start);
                    }
                    let actual = [
                        output_left.map(f32::to_bits),
                        output_right.map(f32::to_bits),
                    ];
                    if let Some(expected) = &expected {
                        assert_eq!(
                            &actual, expected,
                            "{curve:?}, outgoing={outgoing}, declick={declick}, first={first}, block={block}"
                        );
                    } else {
                        expected = Some(actual);
                    }
                }
            }
        }
    }
}

#[kithara::test]
#[case::musical(true, false)]
#[case::physical(false, false)]
#[case::shaped_musical(true, true)]
fn tempo_spans_preserve_the_admitted_gain_law_across_partitions(
    #[case] musical: bool,
    #[case] shaped: bool,
) {
    use std::num::NonZeroU16;

    use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
    use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
    use kithara_warp::RenderContext;

    let rate = NonZeroU32::new(1_000).expect("rate");
    let mut tempo = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::DEFAULT,
        },
        NonZeroU16::new(4).expect("meter"),
        rate,
    );
    tempo
        .push(SessionFrame::new(2_000), Tempo::new(60.0).expect("tempo"))
        .expect("step");
    let settings = CrossfadeSettings {
        duration: if musical {
            crate::CrossfadeLength::Bars(NonZeroU16::new(2).expect("bars"))
        } else {
            Seconds(5.0)
        },
        curve: if shaped {
            CrossfadeCurve::EqualPower
        } else {
            CrossfadeCurve::Linear
        },
        depth: 0.7,
        position: if shaped { 0.3 } else { 0.5 },
    };
    if musical {
        assert!(settings.admit(SessionFrame::new(0), None).is_none());
        assert!(
            settings
                .admit(SessionFrame::new(i64::MAX), Some(&tempo))
                .is_none()
        );
    }
    let envelope = settings
        .admit(SessionFrame::new(0), Some(&tempo))
        .expect("admitted");
    let anchors = [
        tempo.anchor_at(SessionFrame::new(0)),
        tempo.anchor_at(SessionFrame::new(2_000)),
    ];
    let context = RenderContext::new(
        OutputContext::new(
            SessionFrame::new(0)..SessionFrame::new(10_101),
            rate,
            SessionEpoch::new(0),
            None,
        )
        .expect("output"),
        &anchors,
    )
    .expect("tempo spans");
    let mut takes = Vec::new();
    for block in [127, 513] {
        let mut fade = TrackFade::default();
        fade.fade_in(envelope, rate);
        let mut take = Vec::new();
        let mut at = 0;
        while at < 6_101 {
            let frame = SessionFrame::new(at as i64);
            let boundary = context.next_tempo(frame).map_or(6_101, |frame| {
                usize::try_from(i64::from(frame)).expect("frame")
            });
            let count = block.min(boundary - at).min(6_101 - at);
            let mut left = vec![1.0; count];
            let mut right = left.clone();
            let mut out = vec![0.0; count];
            let mut other = out.clone();
            render_fade_realtime(
                &mut fade,
                &context,
                frame,
                &mut [&mut left, &mut right],
                &mut [&mut out, &mut other],
                count,
            );
            assert_eq!(out, other);
            take.extend(out);
            at += count;
        }
        assert!(fade.settled());
        for (frame, &gain) in take.iter().enumerate() {
            let seconds: f64 = frame.as_();
            let seconds = seconds / 1_000.0;
            let beat = if frame <= 2_000 {
                seconds * 2.0
            } else {
                let elapsed = seconds - 2.0;
                4.0 + elapsed + 0.005 * (1.0 - (-elapsed / 0.005).exp())
            };
            let progress = if musical {
                (beat / 8.0).min(1.0)
            } else {
                (seconds * 1_000.0 / 4_999.0).min(1.0)
            };
            let expected = if shaped && progress > 0.0 && progress < 1.0 {
                let pivot = f64::from(settings.position);
                let u = if progress <= pivot {
                    progress / (2.0 * pivot)
                } else {
                    0.5 + (progress - pivot) / (2.0 * (1.0 - pivot))
                };
                f64::from(settings.depth).mul_add((u * std::f64::consts::FRAC_PI_2).sin() - u, u)
            } else {
                progress
            };
            assert!(
                (f64::from(gain) - expected).abs() < if shaped { 2.0e-7 } else { 1.0e-7 },
                "frame {frame}: {gain} != {expected}"
            );
        }
        takes.push(take);
    }
    assert_eq!(takes[0], takes[1]);
    let end = if musical { 5_995 } else { 4_999 };
    assert!(takes[0][end - 1] < 1.0);
    assert_eq!(takes[0][end], 1.0);
    if musical && !shaped {
        let envelope = settings
            .admit(SessionFrame::new(2_003), Some(&tempo))
            .expect("interval during approach");
        let mut fade = TrackFade::default();
        fade.fade_in(envelope, rate);
        fade.prepare(&context, SessionFrame::new(2_003));
        fade.advance(7_997);
        fade.prepare(&context, SessionFrame::new(10_000));
        let mut left = [1.0; 3];
        let mut right = left;
        let mut out = [0.0; 3];
        let mut other = out;
        fade.mix_range(
            &mut [&mut left, &mut right],
            &mut [&mut out, &mut other],
            0..3,
        );
        assert!(out[0] > 0.99 && out[0] < 1.0);
        assert_eq!(&out[1..], &[1.0, 1.0]);
    }
}

#[kithara::test]
fn a_seconds_crossfade_is_invariant_to_a_tempo_step_inside_its_span() {
    use std::num::NonZeroU16;

    use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
    use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
    use kithara_warp::RenderContext;

    let rate = NonZeroU32::new(1_000).expect("rate");
    let output = OutputContext::new(
        SessionFrame::new(0)..SessionFrame::new(10_101),
        rate,
        SessionEpoch::new(0),
        None,
    )
    .expect("output");
    let settings = CrossfadeSettings {
        duration: Seconds(5.0),
        curve: CrossfadeCurve::Linear,
        depth: 0.7,
        position: 0.5,
    };
    let envelope = crate::mock::envelope(settings);
    let mut takes = Vec::new();
    for step_at in [None, Some(2_000)] {
        let mut tempo = TempoTrajectory::new(
            TempoStep {
                frame: SessionFrame::new(0),
                beat: SessionBeat::default(),
                tempo: Tempo::DEFAULT,
            },
            NonZeroU16::new(4).expect("meter"),
            rate,
        );
        let mut anchors = vec![tempo.anchor_at(SessionFrame::new(0))];
        if let Some(frame) = step_at {
            tempo
                .push(SessionFrame::new(frame), Tempo::new(60.0).expect("tempo"))
                .expect("step");
            anchors.push(tempo.anchor_at(SessionFrame::new(frame)));
        }
        let context = RenderContext::new(output.clone(), &anchors).expect("tempo spans");
        let step = step_at.map(|frame| usize::try_from(frame).expect("frame"));
        if let Some(step) = step {
            assert!(step > 0 && step < 4_999);
        }
        assert_eq!(
            context.next_tempo(SessionFrame::new(0)),
            step_at.map(SessionFrame::new)
        );
        for block in [127, 513] {
            let mut fade = TrackFade::default();
            fade.fade_in(envelope, rate);
            let mut take = Vec::new();
            let mut saw_step = false;
            let mut at = 0;
            while at < 6_101 {
                if step.is_some_and(|step| at == step) {
                    assert!(!fade.settled());
                    saw_step = true;
                }
                let frame = SessionFrame::new(at as i64);
                let boundary = context.next_tempo(frame).map_or(6_101, |frame| {
                    usize::try_from(i64::from(frame)).expect("frame")
                });
                let count = block.min(boundary - at).min(6_101 - at);
                let mut left = vec![1.0; count];
                let mut right = left.clone();
                let mut out = vec![0.0; count];
                let mut other = out.clone();
                render_fade_realtime(
                    &mut fade,
                    &context,
                    frame,
                    &mut [&mut left, &mut right],
                    &mut [&mut out, &mut other],
                    count,
                );
                assert_eq!(out, other);
                take.extend(out);
                at += count;
            }
            assert!(fade.settled());
            if step.is_some() {
                assert!(saw_step);
            }
            for (frame, &gain) in take.iter().enumerate() {
                let seconds: f64 = frame.as_();
                let seconds = seconds / 1_000.0;
                let progress = (seconds * 1_000.0 / 4_999.0).min(1.0);
                assert!(
                    (f64::from(gain) - progress).abs() < 1.0e-7,
                    "frame {frame}: {gain} != {progress}"
                );
            }
            let end = 4_999;
            assert!(take[end - 1] < 1.0);
            assert_eq!(take[end], 1.0);
            takes.push(take);
        }
    }
    assert_eq!(takes.len(), 4);
    for take in &takes[1..] {
        assert_eq!(take, &takes[0]);
    }
}

#[kithara::test]
fn pre_start_tempo_edit_rebases_both_voices_while_mid_fade_edit_keeps_interval() {
    use std::num::NonZeroU16;

    use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
    use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
    use kithara_warp::RenderContext;

    let rate = NonZeroU32::new(1_000).expect("rate");
    let admission_tempo = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::DEFAULT,
        },
        NonZeroU16::new(4).expect("meter"),
        rate,
    );
    let settings = CrossfadeSettings {
        curve: CrossfadeCurve::Linear,
        depth: 1.0,
        duration: crate::CrossfadeLength::Bars(NonZeroU16::new(2).expect("bars")),
        position: 0.5,
    };
    let start = SessionFrame::new(10_000);
    let envelope = settings
        .admit(start, Some(&admission_tempo))
        .expect("admitted");
    assert_eq!(
        envelope.beats(),
        Some((
            SessionBeat::new(20.0).expect("start beat"),
            SessionBeat::new(28.0).expect("end beat"),
        ))
    );

    let mut actual_tempo = admission_tempo;
    actual_tempo
        .push(
            SessionFrame::new(5_000),
            Tempo::new(60.0).expect("pre-start slowdown"),
        )
        .expect("pre-start step");
    actual_tempo
        .push(SessionFrame::new(12_000), Tempo::DEFAULT)
        .expect("mid-fade return");
    let anchors = [
        actual_tempo.anchor_at(SessionFrame::new(5_000)),
        actual_tempo.anchor_at(SessionFrame::new(12_000)),
    ];
    let context = RenderContext::new(
        OutputContext::new(
            SessionFrame::new(10_000)..SessionFrame::new(16_000),
            rate,
            SessionEpoch::new(0),
            None,
        )
        .expect("output"),
        &anchors,
    )
    .expect("context");

    let start_beat = actual_tempo.beat_at(start);
    let total_frames = 5_200;
    let mut takes_in = Vec::new();
    let mut takes_out = Vec::new();
    for block in [127, 513] {
        let mut fade_in = TrackFade::default();
        fade_in.fade_in(envelope, rate);
        let mut fade_out = TrackFade::default();
        fade_out.play(rate);
        fade_out.fade_out(envelope, rate);

        let mut take_in = Vec::new();
        let mut take_out = Vec::new();
        let mut offset = 0;
        while offset < total_frames {
            let frame = SessionFrame::new(10_000 + i64::try_from(offset).expect("offset"));
            fade_in.prepare(&context, frame);
            fade_out.prepare(&context, frame);
            let boundary = context.next_tempo(frame).map_or(total_frames, |next| {
                usize::try_from(i64::from(next) - 10_000).expect("offset")
            });
            let count = block.min(boundary - offset).min(total_frames - offset);

            let mut left_in = vec![1.0; count];
            let mut right_in = left_in.clone();
            let mut out_in = vec![0.0; count];
            let mut other_in = out_in.clone();
            fade_in.mix_range(
                &mut [&mut left_in, &mut right_in],
                &mut [&mut out_in, &mut other_in],
                0..count,
            );
            assert_eq!(out_in, other_in);

            let mut left_out = vec![1.0; count];
            let mut right_out = left_out.clone();
            let mut out_out = vec![0.0; count];
            let mut other_out = out_out.clone();
            fade_out.mix_range(
                &mut [&mut left_out, &mut right_out],
                &mut [&mut out_out, &mut other_out],
                0..count,
            );
            assert_eq!(out_out, other_out);

            take_in.extend(out_in);
            take_out.extend(out_out);
            fade_in.advance(count);
            fade_out.advance(count);
            offset += count;
        }
        assert!(fade_in.settled());
        assert!(fade_out.settled());
        for (frame, (&gain_in, &gain_out)) in take_in.iter().zip(&take_out).enumerate() {
            let session = SessionFrame::new(10_000 + i64::try_from(frame).expect("frame"));
            let progress = ((f64::from(actual_tempo.beat_at(session)) - f64::from(start_beat))
                / 8.0)
                .clamp(0.0, 1.0);
            assert!(
                (f64::from(gain_in) - progress).abs() < 1.0e-6,
                "frame {frame}: incoming {gain_in} != {progress}"
            );
            assert!(
                (f64::from(gain_out) - (1.0 - progress)).abs() < 1.0e-6,
                "frame {frame}: outgoing {gain_out} != {}",
                1.0 - progress
            );
            assert!((gain_in + gain_out - 1.0).abs() < 1.0e-6);
        }
        assert!(
            take_in[1] > 0.0,
            "fade starts at start instead of clamping at 0"
        );
        assert!(take_in[5_002] < 1.0);
        assert_eq!(take_in[5_003], 1.0);
        assert_eq!(take_out[5_003], 0.0);
        takes_in.push(take_in);
        takes_out.push(take_out);
    }
    assert_eq!(takes_in[0], takes_in[1]);
    assert_eq!(takes_out[0], takes_out[1]);
}

#[kithara::test]
fn pre_start_tempo_speedup_rebases_instead_of_cutting() {
    use std::num::NonZeroU16;

    use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
    use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
    use kithara_warp::RenderContext;

    let rate = NonZeroU32::new(1_000).expect("rate");
    let admission_tempo = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::DEFAULT,
        },
        NonZeroU16::new(4).expect("meter"),
        rate,
    );
    let settings = CrossfadeSettings {
        curve: CrossfadeCurve::Linear,
        depth: 1.0,
        duration: crate::CrossfadeLength::Bars(NonZeroU16::new(2).expect("bars")),
        position: 0.5,
    };
    let start = SessionFrame::new(10_000);
    let envelope = settings
        .admit(start, Some(&admission_tempo))
        .expect("admitted");

    let mut fast_tempo = admission_tempo;
    fast_tempo
        .push(
            SessionFrame::new(5_000),
            Tempo::new(240.0).expect("pre-start speedup"),
        )
        .expect("speedup step");
    let fast_anchor = fast_tempo.anchor_at(SessionFrame::new(5_000));
    let fast_anchors = [fast_anchor];
    let fast_context = RenderContext::new(
        OutputContext::new(
            SessionFrame::new(10_000)..SessionFrame::new(12_500),
            rate,
            SessionEpoch::new(1),
            None,
        )
        .expect("output"),
        &fast_anchors,
    )
    .expect("fast context");
    let mut fade = TrackFade::default();
    fade.fade_in(envelope, rate);
    fade.prepare(&fast_context, start);
    let mut left = vec![1.0; 2_100];
    let mut right = left.clone();
    let mut out = vec![0.0; 2_100];
    let mut other = out.clone();
    fade.mix_range(
        &mut [&mut left, &mut right],
        &mut [&mut out, &mut other],
        0..2_100,
    );
    assert_eq!(out[0], 0.0);
    assert!(out[1] > 0.0 && out[1] < 0.01);
    assert!(out[1_999] < 1.0);
    assert_eq!(out[2_000], 1.0);
}
