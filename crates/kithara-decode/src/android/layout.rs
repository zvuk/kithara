use kithara_android::OutputChannelMask;
use kithara_signal::{ChannelLayout, Speakers};
use kithara_stream::AudioCodec;

use crate::DecodeResult;

pub(super) fn output_layout(
    codec: AudioCodec,
    mask: OutputChannelMask,
    channels: u16,
) -> DecodeResult<ChannelLayout> {
    Ok(match mask {
        // FLAC defines its mono/stereo roles even when the platform omits a mask.
        OutputChannelMask::Absent if codec == AudioCodec::Flac => match channels {
            1 => ChannelLayout::MONO,
            2 => ChannelLayout::STEREO,
            _ => ChannelLayout::unspecified(channels),
        },
        OutputChannelMask::Absent | OutputChannelMask::Index(_) => {
            ChannelLayout::unspecified(channels)
        }
        OutputChannelMask::Positional(0x4) if channels == 1 => ChannelLayout::MONO,
        OutputChannelMask::Positional(bits) => {
            // MediaFormat uses AudioFormat CHANNEL_OUT bits; PCM follows increasing bit order.
            let roles = (2..30)
                .filter(|bit| bits & (1 << bit) != 0)
                .map(|bit| match bit {
                    2 => Some(Speakers::FRONT_LEFT),
                    3 => Some(Speakers::FRONT_RIGHT),
                    4 => Some(Speakers::FRONT_CENTER),
                    5 => Some(Speakers::LFE),
                    6 => Some(Speakers::BACK_LEFT),
                    7 => Some(Speakers::BACK_RIGHT),
                    11 => Some(Speakers::SIDE_LEFT),
                    12 => Some(Speakers::SIDE_RIGHT),
                    _ => None,
                });
            crate::channel_layout::ChannelOrder::from_roles(channels, roles)?.layout
        }
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    #[case::flac_mono(AudioCodec::Flac, None, 1, ChannelLayout::MONO)]
    #[case::flac_stereo(AudioCodec::Flac, None, 2, ChannelLayout::STEREO)]
    #[case::aac_unknown(AudioCodec::AacLc, None, 2, ChannelLayout::unspecified(2))]
    #[case::pcm_unknown(AudioCodec::Pcm, None, 2, ChannelLayout::unspecified(2))]
    #[case::flac_multichannel(AudioCodec::Flac, None, 6, ChannelLayout::unspecified(6))]
    #[case::flac_side_pair(AudioCodec::Flac, Some(0x1800), 2, ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap())]
    #[case::flac_index(AudioCodec::Flac, Some(i32::from_ne_bytes(0x80000003u32.to_ne_bytes())), 2, ChannelLayout::unspecified(2))]
    fn channel_layout_flac_assignments_do_not_override_native_masks(
        #[case] codec: AudioCodec,
        #[case] mask: Option<i32>,
        #[case] channels: u16,
        #[case] expected: ChannelLayout,
    ) {
        let mask = OutputChannelMask::try_from((mask, channels)).unwrap();
        assert_eq!(output_layout(codec, mask, channels).unwrap(), expected);
    }

    #[kithara::test]
    fn channel_layout_output_format_conformance() {
        let masks = [
            (None, 6, ChannelLayout::unspecified(6)),
            (
                Some(i32::from_ne_bytes(0x8000003fu32.to_ne_bytes())),
                6,
                ChannelLayout::unspecified(6),
            ),
            (Some(0x4), 1, ChannelLayout::MONO),
            (Some(0x10), 1, ChannelLayout::MONO),
            (Some(0xc), 2, ChannelLayout::STEREO),
            (
                Some(0xfc),
                6,
                ChannelLayout::try_from(
                    Speakers::all() - Speakers::SIDE_LEFT - Speakers::SIDE_RIGHT,
                )
                .unwrap(),
            ),
            (
                Some(0x18fc),
                8,
                ChannelLayout::try_from(Speakers::all()).unwrap(),
            ),
            (
                Some(0x1800),
                2,
                ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap(),
            ),
            (Some(0x20004), 2, ChannelLayout::unspecified(2)),
        ];
        for (mask, channels, expected) in masks {
            assert_eq!(
                output_layout(
                    AudioCodec::Pcm,
                    OutputChannelMask::try_from((mask, channels)).unwrap(),
                    channels
                )
                .unwrap(),
                expected
            );
        }
    }
}
