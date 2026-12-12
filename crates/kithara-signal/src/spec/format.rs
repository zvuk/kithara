use std::num::{NonZeroU32, NonZeroUsize};

use kithara_platform::time::Duration;

use crate::{ChannelLayout, FrameCount, SampleCount, SignalError, time};

/// Core decoded-audio format information.
///
/// `Default` is intentionally absent because a zero sample rate is invalid.
#[derive(Clone, Copy, Debug, derive_more::Display, PartialEq, Eq, Hash)]
#[display("{} Hz, {} channels", sample_rate, self.channels())]
pub struct AudioSpec {
    pub sample_rate: NonZeroU32,
    pub layout: ChannelLayout,
}

impl AudioSpec {
    #[must_use]
    pub const fn new(layout: ChannelLayout, sample_rate: NonZeroU32) -> Self {
        Self {
            sample_rate,
            layout,
        }
    }

    /// Checked non-zero channel count for layout operations.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError::ChannelCountZero`] when `channels` is zero.
    pub fn channel_count(self) -> Result<NonZeroUsize, SignalError> {
        NonZeroUsize::new(usize::from(self.channels())).ok_or(SignalError::ChannelCountZero)
    }

    /// Channel count derived from the complete layout identity.
    #[must_use]
    pub const fn channels(self) -> u16 {
        self.layout.channels()
    }

    /// Convert an absolute frame coordinate to duration without saturation.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when the duration is not representable.
    pub fn duration_for(self, frames: u64) -> Result<Duration, SignalError> {
        time::duration_for(self.sample_rate, frames)
    }

    /// Elapsed time on this spec's frame grid, saturating at zero.
    /// Endpoints within nanosecond precision of whole frames use their frame difference.
    /// Fractional or unrepresentable endpoints retain their time difference.
    #[must_use]
    pub fn elapsed_since(self, origin: Duration, time: Duration) -> Duration {
        time::elapsed_since(self.sample_rate, origin, time)
    }

    /// Convert a timestamp to its nearest absolute frame, rounded half-up.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when the absolute frame is not representable.
    pub fn frame_at(self, timestamp: Duration) -> Result<u64, SignalError> {
        time::frame_at(self.sample_rate, timestamp)
    }

    /// Convert an exact interleaved sample count to complete frames.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] for zero channels or an incomplete frame.
    pub fn frame_count(self, samples: SampleCount) -> Result<FrameCount, SignalError> {
        let channels = self.channel_count()?.get();
        if !samples.get().is_multiple_of(channels) {
            return Err(SignalError::IncompleteFrame {
                channels,
                samples: samples.get(),
            });
        }
        Ok(FrameCount::new(samples.get() / channels))
    }

    /// Convert duration to whole frames without saturation.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when the frame count is not representable.
    pub fn frames_for(self, duration: Duration) -> Result<FrameCount, SignalError> {
        time::frames_for(self.sample_rate, duration).map(FrameCount::new)
    }

    /// One positioned front-center channel.
    #[must_use]
    pub const fn mono(sample_rate: NonZeroU32) -> Self {
        Self::new(ChannelLayout::MONO, sample_rate)
    }

    /// Convert frames to interleaved samples without saturating.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when channels are zero or sample math overflows.
    pub fn sample_count(self, frames: FrameCount) -> Result<SampleCount, SignalError> {
        let channels = self.channel_count()?.get();
        frames
            .get()
            .checked_mul(channels)
            .map(SampleCount::new)
            .ok_or_else(|| SignalError::SampleCountOverflow {
                channels,
                frames: frames.get(),
            })
    }

    /// Positioned front-left and front-right channels.
    #[must_use]
    pub const fn stereo(sample_rate: NonZeroU32) -> Self {
        Self::new(ChannelLayout::STEREO, sample_rate)
    }

    /// Change the sample-rate axis while retaining channel identity and order.
    #[must_use]
    pub const fn with_sample_rate(self, sample_rate: NonZeroU32) -> Self {
        Self {
            sample_rate,
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{consts, rescale_frame_ceil, rescale_frame_round};

    #[kithara::test]
    fn positioned_layouts_have_canonical_pcm_order() {
        use crate::{ChannelLayout, Speakers};
        let order = [
            Speakers::FRONT_LEFT,
            Speakers::FRONT_RIGHT,
            Speakers::FRONT_CENTER,
            Speakers::LFE,
            Speakers::BACK_LEFT,
            Speakers::BACK_RIGHT,
            Speakers::SIDE_LEFT,
            Speakers::SIDE_RIGHT,
        ];
        for indices in [
            &[2][..],
            &[0, 1],
            &[0, 1, 2],
            &[0, 1, 2, 4, 5],
            &[0, 1, 2, 3, 4, 5],
            &[0, 1, 2, 3, 6, 7],
            &[0, 1, 2, 3, 4, 5, 6, 7],
        ] {
            let roles = indices.iter().map(|&index| order[index]);
            let layout = ChannelLayout::from_speakers(roles.clone().rev()).unwrap();
            assert_eq!(usize::from(layout.channels()), indices.len());
            assert_eq!(
                layout.speakers().unwrap().iter().collect::<Vec<_>>(),
                roles.collect::<Vec<_>>()
            );
        }
        assert_eq!(ChannelLayout::MONO.speakers(), Some(Speakers::FRONT_CENTER));
        assert_eq!(
            ChannelLayout::STEREO.speakers(),
            Some(Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)
        );
    }

    #[kithara::test]
    fn malformed_positioned_layouts_are_typed() {
        use crate::{ChannelLayout, Speakers};
        assert_eq!(
            ChannelLayout::try_from(Speakers::empty()),
            Err(SignalError::EmptyChannelLayout)
        );
        assert_eq!(
            ChannelLayout::from_speakers([Speakers::FRONT_LEFT, Speakers::FRONT_LEFT]),
            Err(SignalError::DuplicateSpeaker {
                bits: Speakers::FRONT_LEFT.bits()
            })
        );
        let reserved = Speakers::from_bits_retain(1 << 15);
        assert_eq!(
            ChannelLayout::try_from(Speakers::FRONT_LEFT | reserved),
            Err(SignalError::UnsupportedSpeakerBits { bits: 1 << 15 })
        );
        assert_eq!(
            ChannelLayout::from_speakers([reserved, reserved]),
            Err(SignalError::UnsupportedSpeakerBits { bits: 1 << 15 })
        );
    }

    #[kithara::test]
    fn unspecified_layout_preserves_counts_without_roles() {
        use crate::ChannelLayout;
        for count in [0, 1, 2, 6, 8, u16::MAX] {
            let layout = ChannelLayout::unspecified(count);
            assert_eq!(layout.channels(), count);
            assert_eq!(layout.speakers(), None);
        }
        let zero = AudioSpec::new(ChannelLayout::unspecified(0), consts::INTERLEAVED_RATE);
        assert_eq!(zero.channel_count(), Err(SignalError::ChannelCountZero));
        assert_eq!(
            zero.frame_count(SampleCount::new(0)),
            Err(SignalError::ChannelCountZero)
        );
        assert_eq!(
            zero.sample_count(FrameCount::new(0)),
            Err(SignalError::ChannelCountZero)
        );
        assert_eq!(
            crate::AudioChunkInfo::default().spec.layout,
            ChannelLayout::unspecified(0)
        );
    }

    #[kithara::test]
    fn format_identity_and_rate_change_preserve_layout() {
        use std::collections::HashSet;

        use crate::{ChannelLayout, Speakers};
        let rate = consts::INTERLEAVED_RATE;
        assert_eq!(
            AudioSpec::mono(rate),
            AudioSpec::new(ChannelLayout::MONO, rate)
        );
        assert_eq!(
            AudioSpec::stereo(rate),
            AudioSpec::new(ChannelLayout::STEREO, rate)
        );
        let stereo = AudioSpec::stereo(consts::INTERLEAVED_RATE);
        assert_ne!(
            stereo,
            AudioSpec::new(ChannelLayout::unspecified(2), stereo.sample_rate)
        );
        assert_eq!(
            HashSet::from([
                ChannelLayout::STEREO,
                ChannelLayout::from_speakers([Speakers::FRONT_RIGHT, Speakers::FRONT_LEFT])
                    .unwrap(),
                ChannelLayout::unspecified(2),
            ])
            .len(),
            2
        );
        assert_eq!(
            HashSet::from([
                stereo,
                AudioSpec::new(ChannelLayout::STEREO, stereo.sample_rate),
                AudioSpec::new(ChannelLayout::unspecified(2), stereo.sample_rate),
            ])
            .len(),
            2
        );
        let front =
            Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE;
        let rear =
            ChannelLayout::try_from(front | Speakers::BACK_LEFT | Speakers::BACK_RIGHT).unwrap();
        let side =
            ChannelLayout::try_from(front | Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap();
        assert_ne!(
            AudioSpec::new(rear, stereo.sample_rate),
            AudioSpec::new(side, stereo.sample_rate)
        );
        for layout in [
            ChannelLayout::MONO,
            ChannelLayout::STEREO,
            rear,
            side,
            ChannelLayout::unspecified(6),
        ] {
            let spec = AudioSpec::new(layout, stereo.sample_rate);
            let changed = spec.with_sample_rate(NonZeroU32::MIN);
            assert_eq!(changed.layout, layout);
            assert_eq!(changed.channel_count(), spec.channel_count());
            assert_eq!(changed.sample_rate, NonZeroU32::MIN);
        }
    }

    #[kithara::test]
    fn format_transport_is_compact_copy_data() {
        use crate::Speakers;

        fn copy_value<T: Copy + Eq + std::hash::Hash + std::fmt::Debug>(value: T) {
            let copied = value;
            assert_eq!(copied, value);
        }
        copy_value(Speakers::FRONT_LEFT);
        copy_value(ChannelLayout::STEREO);
        copy_value(AudioSpec::stereo(consts::INTERLEAVED_RATE));
        assert!(size_of::<ChannelLayout>() <= 4);
        assert!(size_of::<AudioSpec>() <= 8);
        assert!(!std::mem::needs_drop::<AudioSpec>());
    }

    #[kithara::test]
    #[case::zero(0, 44_100, 48_000, Some(0))]
    #[case::up(1024, 44_100, 48_000, Some(1115))]
    #[case::down(1024, 48_000, 44_100, Some(941))]
    #[case::tie(1, 2, 1, Some(1))]
    #[case::below_tie(1, 3, 1, Some(0))]
    #[case::maximum(u64::MAX, u32::MAX, u32::MAX, Some(u64::MAX))]
    #[case::overflow(u64::MAX, 1, 2, None)]
    fn frame_rescaling_rounds_without_duration_quantization(
        #[case] frames: u64,
        #[case] source_rate: u32,
        #[case] target_rate: u32,
        #[case] expected: Option<u64>,
    ) {
        assert_eq!(
            rescale_frame_round(
                frames,
                NonZeroU32::new(source_rate).expect("source rate"),
                NonZeroU32::new(target_rate).expect("target rate"),
            ),
            expected,
        );
    }

    #[kithara::test]
    fn checked_shape_and_time_math() {
        let spec = AudioSpec::stereo(consts::INTERLEAVED_RATE);
        let duration = Duration::from_millis(12);

        assert_eq!(
            spec.sample_count(FrameCount::new(576)),
            Ok(SampleCount::new(1_152))
        );
        assert_eq!(
            spec.frame_count(SampleCount::new(1_152)),
            Ok(FrameCount::new(576))
        );
        assert_eq!(spec.duration_for(576), Ok(duration));
        assert_eq!(spec.frames_for(duration), Ok(FrameCount::new(576)));
        assert_eq!(spec.frame_at(duration), Ok(576));
        for (frame, source_rate, target_rate, expected) in [
            (0, 44_100, 48_000, 0),
            (44_100, 44_100, 48_000, 48_000),
            (44_101, 44_100, 48_000, 48_002),
            (3, 191_999, 191_997, 3),
            (95_997, 191_999, 192_001, 95_998),
            (u64::MAX, u32::MAX, u32::MAX, u64::MAX),
        ] {
            assert_eq!(
                rescale_frame_ceil(
                    frame,
                    NonZeroU32::new(source_rate).expect("source rate"),
                    NonZeroU32::new(target_rate).expect("target rate"),
                ),
                Some(expected),
            );
        }
    }

    #[kithara::test]
    fn elapsed_frame_time_matches_the_frame_difference() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("sample rate"));
        let time = |frame| spec.duration_for(frame).expect("frame time");
        for (origin, frame) in [(1_024, 1_025), (1_024, 1_536), (0, 512), (1_105, 45_000)] {
            assert_eq!(
                spec.elapsed_since(time(origin), time(frame)),
                time(frame - origin),
                "frame {frame} after origin {origin}",
            );
        }
        assert_eq!(
            spec.elapsed_since(time(1_024), time(1_536) - Duration::from_nanos(1)),
            time(512),
            "a time one nanosecond short of a frame is that frame's time",
        );
        let between = time(1_536) + Duration::from_nanos(10_000);
        assert_eq!(
            spec.elapsed_since(time(1_024), between),
            between - time(1_024),
            "a time between frames keeps its nanoseconds",
        );
        assert_eq!(spec.elapsed_since(time(512), time(256)), Duration::ZERO);
    }

    #[kithara::test]
    fn elapsed_frame_time_normalizes_endpoints_before_subtracting() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("sample rate"));
        let origin = spec.duration_for(1_024).expect("content origin");
        let raw = Duration::from_secs_f64(2_560.0 / 44_100.0);
        assert_eq!(raw - origin, Duration::from_nanos(34_829_933));
        assert_eq!(
            spec.elapsed_since(origin, raw),
            spec.duration_for(1_536).expect("content frame time")
        );
        for offset in [Duration::from_nanos(5_669), Duration::from_nanos(11_338)] {
            assert_eq!(
                spec.elapsed_since(origin, raw + offset),
                raw + offset - origin,
                "fractional-frame positions must retain their source phase"
            );
        }
    }

    #[kithara::test]
    fn elapsed_frame_time_accepts_floor_and_rounded_endpoints() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("sample rate"));
        let floor = |frame| spec.duration_for(frame).expect("frame time");
        let rounded = |frame: u32| Duration::from_secs_f64(f64::from(frame) / 44_100.0);
        for (origin, end) in [(0, 512), (1_024, 2_560), (1_105, 45_000)] {
            for origin_time in [floor(u64::from(origin)), rounded(origin)] {
                for end_time in [floor(u64::from(end)), rounded(end)] {
                    assert_eq!(
                        spec.elapsed_since(origin_time, end_time),
                        floor(u64::from(end - origin))
                    );
                }
            }
        }
    }

    #[kithara::test]
    fn elapsed_frame_time_keeps_unrepresentable_endpoints_safe() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("sample rate"));
        for (origin, end) in [
            (Duration::ZERO, Duration::MAX),
            (Duration::MAX, Duration::ZERO),
            (Duration::MAX, Duration::MAX),
            (Duration::from_nanos(u64::MAX), Duration::MAX),
        ] {
            assert_eq!(spec.elapsed_since(origin, end), end.saturating_sub(origin));
        }
        let end = spec
            .frame_at(Duration::from_nanos(u64::MAX - 100_000))
            .expect("representable endpoint");
        let origin = end - 1_024;
        assert_eq!(
            spec.elapsed_since(
                spec.duration_for(origin).expect("origin time"),
                spec.duration_for(end).expect("end time")
            ),
            spec.duration_for(1_024).expect("elapsed frame time")
        );
    }

    #[kithara::test]
    fn invalid_shape_is_typed() {
        let zero = AudioSpec::new(ChannelLayout::unspecified(0), consts::INTERLEAVED_RATE);
        assert_eq!(zero.channel_count(), Err(SignalError::ChannelCountZero));

        let stereo = AudioSpec::stereo(consts::INTERLEAVED_RATE);
        assert_eq!(
            stereo.frame_count(SampleCount::new(3)),
            Err(SignalError::IncompleteFrame {
                samples: 3,
                channels: 2,
            })
        );
    }

    #[kithara::test]
    fn count_and_time_overflow_is_typed() {
        assert_eq!(
            rescale_frame_ceil(
                u64::MAX,
                NonZeroU32::MIN,
                NonZeroU32::new(2).expect("target rate"),
            ),
            None,
        );
        let stereo = AudioSpec::stereo(consts::INTERLEAVED_RATE);

        assert_eq!(
            stereo.sample_count(FrameCount::new(usize::MAX)),
            Err(SignalError::SampleCountOverflow {
                frames: usize::MAX,
                channels: 2,
            })
        );
        assert!(matches!(
            stereo.duration_for(u64::MAX),
            Err(SignalError::DurationOverflow { .. })
        ));
        assert!(matches!(
            stereo.frames_for(Duration::MAX),
            Err(SignalError::FrameCountOverflow { .. })
        ));
        assert!(matches!(
            stereo.frame_at(Duration::MAX),
            Err(SignalError::FrameCountOverflow { .. })
        ));
    }
}
