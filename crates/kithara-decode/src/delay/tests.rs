use std::num::NonZeroU32;

use kithara_test_utils::kithara;

use super::*;

pub(super) fn head(delay: usize, silence: usize) -> DelayHead {
    let mut state = 0x1234_5678_u32;
    let signal = (0..8_192).map(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (f32::from(u16::try_from(state >> 16).expect("upper noise bits")) / f32::from(u16::MAX)
            - 0.5)
            * 0.5
    });
    DelayHead {
        samples: std::iter::repeat_n(0.0, delay + silence)
            .chain(signal)
            .collect(),
        sample_rate: NonZeroU32::new(48_000).expect("test rate"),
        rebase_frames: 0,
    }
}

#[kithara::test]
#[case::lossless(0, 4_224, 5_000)]
#[case::declared_anchor(1_024, 2_112, 0)]
#[case::negative_lag(2_112, 1_024, 2_000)]
fn encoder_delay_measurement_cancels_content_silence(
    #[case] anchor_delay: usize,
    #[case] playing_delay: usize,
    #[case] silence: usize,
) {
    assert_eq!(
        measure(
            &head(playing_delay, silence),
            &head(anchor_delay, silence),
            u64::try_from(anchor_delay).expect("anchor delay"),
            6_144
        ),
        Ok(u64::try_from(playing_delay).expect("playing delay"))
    );
}

#[kithara::test]
fn encoder_delay_refines_a_pre_echo_onset() {
    let mut playing = head(4_224, 100);
    playing.samples[3_500] = 0.002;
    assert_eq!(measure(&playing, &head(0, 100), 0, 6_144), Ok(4_224));
}

#[kithara::test]
fn encoder_delay_refines_a_long_pre_echo_onset() {
    let mut playing = head(1_536, 0);
    playing.samples[298] = 0.002;
    assert_eq!(measure(&playing, &head(0, 0), 0, 2_112), Ok(1_536));
    assert_eq!(
        measure(
            &playing,
            &head(0, 0),
            0,
            u64::try_from(i64::MAX).expect("max bound"),
        ),
        Ok(1_536)
    );
    let mut anchor = head(2_112, 0);
    anchor.samples[874] = 0.002;
    assert_eq!(measure(&head(1_536, 0), &anchor, 2_112, 2_112), Ok(1_536));
}

#[kithara::test]
fn encoder_delay_rejects_silence_and_over_bound_measurements() {
    let mut playing = head(0, 0);
    playing.samples.fill(0.0);
    assert_eq!(
        measure(&playing, &head(0, 0), 0, 6_144),
        Err(DelayReason::SilentHead)
    );
    assert_eq!(
        measure(&head(3_000, 0), &head(0, 0), 0, 2_112),
        Err(DelayReason::OutsideBound)
    );
}

#[kithara::test]
fn encoder_delay_incomplete_resolution_is_stable_across_later_metadata() {
    let delays = EncoderDelays::default();
    let initial = EncoderDelay {
        frames: 6_144,
        sample_rate: NonZeroU32::new(48_000).expect("test rate"),
        level: DelayLevel::Profile {
            reason: DelayReason::DiscoveryIncomplete {
                variant: 0,
                cause: DiscoveryFailure::MetadataUnavailable,
            },
        },
    };
    assert_eq!(delays.settle(2, initial), initial);
    assert_eq!(
        delays.settle(
            2,
            EncoderDelay {
                frames: 4_224,
                level: DelayLevel::Declared,
                ..initial
            }
        ),
        initial
    );
    assert_eq!(delays.get(2), Some(initial));
}

#[kithara::test]
#[case::playing_rebase(true)]
#[case::anchor_rebase(false)]
fn encoder_delay_measurement_keeps_the_raw_zero_after_codec_rebase(#[case] playing_rebase: bool) {
    let mut playing = head(if playing_rebase { 576 } else { 4_224 }, 500);
    let mut anchor = head(if playing_rebase { 0 } else { 576 }, 500);
    let (anchor_delay, expected) = if playing_rebase {
        playing.rebase_frames = 529;
        (0, 1_105)
    } else {
        anchor.rebase_frames = 529;
        (1_105, 4_224)
    };
    assert_eq!(
        measure(&playing, &anchor, anchor_delay, 6_144),
        Ok(expected)
    );
}
