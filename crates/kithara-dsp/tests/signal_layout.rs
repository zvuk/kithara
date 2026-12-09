#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use kithara_core_test_fixtures::{channel_signals, negative_pcm_ramp, pcm_ramp, stereo_pair};
use kithara_dsp::{append_interleaved, deinterleave_channels_into_at, interleave_into};
use kithara_signal::{
    AudioSpec, ChannelLayout, FrameCount, InterleavedView, PlanarBuffer, SignalError,
};
use kithara_test_utils::{bufpool::pools_with_budget, kithara};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("48 kHz is non-zero");

fn spec(channels: u16) -> AudioSpec {
    AudioSpec::new(ChannelLayout::unspecified(channels), RATE)
}

fn stereo() -> AudioSpec {
    spec(2)
}

#[kithara::test]
fn interleave_capacity_failure_preserves_the_destination() {
    let pools = pools_with_budget(64 * size_of::<f32>());
    let planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(2)).unwrap();
    let mut output = [-1.0; 3];
    assert_eq!(
        interleave_into(planar.view(), &mut output),
        Err(SignalError::Capacity {
            required_samples: 4,
            available_samples: 3,
        })
    );
    assert_eq!(output, [-1.0; 3]);
}

#[kithara::test]
fn conversion_preserves_nan_payloads_signed_zero_and_infinities() {
    let source = [0.0, -0.0, f32::from_bits(0x7fc0_1234), f32::INFINITY];
    let pools = pools_with_budget(64 * size_of::<f32>());
    let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(0)).unwrap();
    append_interleaved(
        &mut planar,
        InterleavedView::new(&source, stereo(), FrameCount::new(2)).unwrap(),
    )
    .unwrap();
    let mut output = [0.0; 4];
    interleave_into(planar.view(), &mut output).unwrap();
    assert_eq!(output.map(f32::to_bits), source.map(f32::to_bits));
}

#[kithara::test]
#[case::mono(1)]
#[case::stereo(2)]
#[case::three_channels(3)]
#[case::four_channels(4)]
#[case::five_channels(5)]
#[case::six_channels(6)]
#[case::seven_channels(7)]
#[case::eight_channels(8)]
#[case::wide_nine_channels(9)]
fn planar_round_trip(#[case] channels: u16) {
    let channel_signals = channel_signals();
    let frames = FrameCount::new(5);
    let source = &channel_signals[usize::from(channels) - 1];
    let interleaved =
        InterleavedView::new(source, spec(channels), frames).expect("fixture shape is exact");
    let pools = pools_with_budget(128 * size_of::<f32>());
    let mut planar =
        PlanarBuffer::new(&pools, spec(channels), frames).expect("fixture planar storage fits");
    let mut channel_samples = (0..usize::from(channels))
        .map(|_| vec![0.0; frames.get()])
        .collect::<Vec<_>>();
    let mut destinations = channel_samples
        .iter_mut()
        .map(Vec::as_mut_slice)
        .collect::<Vec<_>>();

    deinterleave_channels_into_at(interleaved, &mut destinations, 0)
        .expect("deinterleave succeeds");
    drop(destinations);
    for (channel, samples) in channel_samples.iter().enumerate() {
        planar
            .channel_mut(channel)
            .expect("planar channel exists")
            .copy_from_slice(samples);
    }
    let mut output = vec![f32::NAN; source.len()];
    let output = interleave_into(planar.view(), &mut output).expect("interleave succeeds");

    assert_eq!(output.samples(), source.as_slice());
}

#[kithara::test]
fn caller_channel_destination_is_checked() {
    let source = stereo_pair();
    let view = InterleavedView::new(&source, spec(2), FrameCount::new(2))
        .expect("stereo fixture shape is exact");
    let mut left = [0.0; 2];
    let mut short = [0.0; 1];

    assert_eq!(
        deinterleave_channels_into_at(view, &mut [&mut left], 0),
        Err(SignalError::ChannelCount {
            expected: 2,
            actual: 1,
        })
    );
    assert_eq!(
        deinterleave_channels_into_at(view, &mut [&mut left, &mut short], 0),
        Err(SignalError::ChannelFrames {
            channel: 1,
            expected: 2,
            actual: 1,
        })
    );
}

#[kithara::test]
fn caller_channel_destination_receives_each_channel() {
    let source = stereo_pair();
    let view = InterleavedView::new(&source, spec(2), FrameCount::new(2))
        .expect("stereo fixture shape is exact");
    let mut left = [0.0; 2];
    let mut right = [0.0; 2];

    deinterleave_channels_into_at(view, &mut [&mut left, &mut right], 0)
        .expect("caller channels fit");

    assert_eq!(left, [1.0, 2.0]);
    assert_eq!(right, [3.0, 6.0]);
}

#[kithara::test]
fn offset_deinterleave_preserves_surrounding_frames_and_checks_capacity() {
    let source = stereo_pair();
    let view =
        InterleavedView::new(&source, spec(2), FrameCount::new(2)).expect("stereo fixture shape");
    let mut left = [-1.0; 4];
    let mut right = [-1.0; 4];
    deinterleave_channels_into_at(view, &mut [&mut left, &mut right], 1)
        .expect("destination range fits");
    assert_eq!(left, [-1.0, 1.0, 2.0, -1.0]);
    assert_eq!(right, [-1.0, 3.0, 6.0, -1.0]);
    assert!(matches!(
        deinterleave_channels_into_at(view, &mut [&mut left, &mut right], 3),
        Err(SignalError::Capacity { .. })
    ));
    assert_eq!(left, [-1.0, 1.0, 2.0, -1.0]);
    assert_eq!(right, [-1.0, 3.0, 6.0, -1.0]);
}

#[kithara::test]
fn non_zero_planar_range_interleaves_only_selected_frames() {
    let pcm_ramp = pcm_ramp();
    let pools = pools_with_budget(64 * size_of::<f32>());
    let mut planar =
        PlanarBuffer::new(&pools, spec(2), FrameCount::new(4)).expect("planar storage fits");
    planar
        .channel_mut(0)
        .expect("left channel exists")
        .copy_from_slice(&pcm_ramp[..4]);
    planar
        .channel_mut(1)
        .expect("right channel exists")
        .copy_from_slice(&pcm_ramp[4..8]);
    let mut output = [0.0; 4];

    let interleaved = interleave_into(
        planar.view().range(1..3).expect("range exists"),
        &mut output,
    )
    .expect("output fits");

    assert_eq!(interleaved.samples(), [2.0, 6.0, 3.0, 7.0]);
}

#[kithara::test]
fn zero_frames_leave_three_channel_outputs_untouched() {
    let view = InterleavedView::new(&[], spec(3), FrameCount::new(0)).expect("empty view is valid");
    let mut planes = [[-1.0_f32; 2]; 3];
    let mut destinations: Vec<&mut [f32]> = planes.iter_mut().map(|plane| &mut plane[..]).collect();
    deinterleave_channels_into_at(view, &mut destinations, 2).expect("zero frames fit at the end");
    drop(destinations);
    assert!(
        planes
            .iter()
            .flatten()
            .all(|sample| sample.to_bits() == (-1.0_f32).to_bits())
    );

    let pools = pools_with_budget(128 * size_of::<f32>());
    let planar =
        PlanarBuffer::new(&pools, spec(3), FrameCount::new(3)).expect("planar storage fits");
    let mut output: [f32; 0] = [];
    let written = interleave_into(
        planar.view().range(2..2).expect("empty range is valid"),
        &mut output,
    )
    .expect("nothing to write");
    assert!(written.samples().is_empty());
}

#[kithara::test]
fn offset_deinterleave_of_three_channels_keeps_the_neighbours() {
    let pcm_ramp = pcm_ramp();
    let view = InterleavedView::new(&pcm_ramp[..6], spec(3), FrameCount::new(2))
        .expect("fixture shape is exact");
    let mut planes = [[-1.0_f32; 4]; 3];
    let mut destinations: Vec<&mut [f32]> =
        planes.iter_mut().map(|plane| &mut plane[..3]).collect();
    deinterleave_channels_into_at(view, &mut destinations, 1).expect("two frames fit at offset 1");
    drop(destinations);
    let bits = |values: [f32; 4]| values.map(f32::to_bits);
    assert_eq!(bits(planes[0]), bits([-1.0, 1.0, 4.0, -1.0]));
    assert_eq!(bits(planes[1]), bits([-1.0, 2.0, 5.0, -1.0]));
    assert_eq!(bits(planes[2]), bits([-1.0, 3.0, 6.0, -1.0]));
}

#[kithara::test]
fn a_ranged_view_over_a_wide_stride_interleaves_its_own_frames() {
    let pcm_ramp = pcm_ramp();
    let pools = pools_with_budget(128 * size_of::<f32>());
    let mut planar =
        PlanarBuffer::new(&pools, spec(3), FrameCount::new(6)).expect("planar storage fits");
    planar
        .resize_frames(FrameCount::new(4))
        .expect("shrinking keeps the stride");
    assert!(planar.stride().get() > planar.frames().get());
    for (channel, values) in pcm_ramp.as_chunks::<4>().0.iter().take(3).enumerate() {
        planar
            .channel_mut(channel)
            .expect("channel exists")
            .copy_from_slice(values);
    }
    let mut output = [f32::NAN; 6];
    let written = interleave_into(
        planar.view().range(1..3).expect("range lies inside"),
        &mut output,
    )
    .expect("output fits");
    let expected = [2.0_f32, 6.0, 10.0, 3.0, 7.0, 11.0];
    assert_eq!(
        written
            .samples()
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        expected.map(f32::to_bits),
    );
}

#[kithara::test]
#[case::mono(1)]
#[case::stereo(2)]
#[case::three_channels(3)]
#[case::wide_nine_channels(9)]
#[case::wide_twelve_channels(12)]
fn appended_frames_extend_every_channel_and_interleave_back(#[case] channels: u16) {
    let pcm_ramp = pcm_ramp();
    let negative_pcm_ramp = negative_pcm_ramp();
    let width = usize::from(channels);
    let spec = AudioSpec::new(ChannelLayout::unspecified(channels), RATE);
    let pools = pools_with_budget(1_024 * size_of::<f32>());
    let mut planar =
        PlanarBuffer::new(&pools, spec, FrameCount::new(2)).expect("planar storage fits");
    for channel in 0..width {
        planar
            .channel_mut(channel)
            .expect("channel exists")
            .copy_from_slice(&negative_pcm_ramp[2 * channel..2 * channel + 2]);
    }
    let appended = &pcm_ramp[..5 * width];

    append_interleaved(
        &mut planar,
        InterleavedView::new(appended, spec, FrameCount::new(5)).expect("fixture shape is exact"),
    )
    .expect("the same channel count appends");

    assert_eq!(planar.frames(), FrameCount::new(7));
    for channel in 0..width {
        let mut expected = negative_pcm_ramp[2 * channel..2 * channel + 2].to_vec();
        expected.extend(appended.iter().skip(channel).step_by(width));
        assert_eq!(planar.channel(channel).expect("channel exists"), expected);
    }
    let mut output = vec![f32::NAN; appended.len()];
    let written = interleave_into(
        planar
            .view()
            .range(2..7)
            .expect("appended frames lie inside"),
        &mut output,
    )
    .expect("output fits");
    assert_eq!(written.samples(), appended);
}

#[kithara::test]
fn appending_a_foreign_channel_count_leaves_the_buffer_untouched() {
    let pcm_ramp = pcm_ramp();
    let pools = pools_with_budget(64 * size_of::<f32>());
    let mut planar =
        PlanarBuffer::new(&pools, stereo(), FrameCount::new(1)).expect("planar storage fits");
    let three = InterleavedView::new(
        &pcm_ramp[..6],
        AudioSpec::new(ChannelLayout::unspecified(3), RATE),
        FrameCount::new(2),
    )
    .expect("fixture shape is exact");

    assert_eq!(
        append_interleaved(&mut planar, three),
        Err(SignalError::ChannelCount {
            expected: 2,
            actual: 3,
        })
    );
    assert_eq!(planar.frames(), FrameCount::new(1));
}
