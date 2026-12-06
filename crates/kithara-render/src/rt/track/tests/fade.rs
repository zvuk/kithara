use std::num::NonZeroU32;

use kithara_test_utils::kithara;
use num_traits::{AsPrimitive, cast};

use crate::{CrossfadeLength::Seconds, CrossfadeSettings, rt::track::fade::TrackFade};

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
            fade.prepare(&context, frame);
            let boundary = context.next_tempo(frame).map_or(6_101, |frame| {
                usize::try_from(i64::from(frame)).expect("frame")
            });
            let count = block.min(boundary - at).min(6_101 - at);
            let mut left = vec![1.0; count];
            let mut right = left.clone();
            let mut out = vec![0.0; count];
            let mut other = out.clone();
            fade.mix_range(
                &mut [&mut left, &mut right],
                &mut [&mut out, &mut other],
                0..count,
            );
            assert_eq!(out, other);
            take.extend(out);
            fade.advance(count);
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
