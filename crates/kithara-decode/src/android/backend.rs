//! How the platform owner's types reach decode's own vocabulary.

use kithara_android::{AndroidBackendError, OutputChannelMask, media::OutputFormat};
use kithara_signal::{AudioSpec, ChannelLayout, Speakers};

use crate::{
    error::{DecodeError, DecodeResult},
    types::checked_audio_spec,
};

/// Signal spec of a codec or extractor output format.
pub(crate) fn output_spec(output: &OutputFormat) -> DecodeResult<AudioSpec> {
    let layout = match output.channel_mask {
        OutputChannelMask::Absent | OutputChannelMask::Index(_) => {
            ChannelLayout::unspecified(output.channels)
        }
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
            crate::channel_layout::ChannelOrder::from_roles(output.channels, roles)?.layout
        }
    };
    checked_audio_spec(layout, output.sample_rate, "android.codec.output")
}

impl From<AndroidBackendError> for DecodeError {
    fn from(err: AndroidBackendError) -> Self {
        match err {
            AndroidBackendError::Status { operation, status } => Self::BackendStatus {
                code: status,
                op: operation,
            },
            source => Self::backend(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_android::media::AndroidPcmEncoding;
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(platform = android)]
    fn channel_layout_output_format_conformance() {
        let masks = [
            (None, 6, ChannelLayout::unspecified(6)),
            (
                Some(i32::from_ne_bytes(0x8000003fu32.to_ne_bytes())),
                6,
                ChannelLayout::unspecified(6),
            ),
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
            let output = OutputFormat {
                pcm_encoding: AndroidPcmEncoding::Pcm16,
                channels,
                sample_rate: 48_000,
                channel_mask: OutputChannelMask::try_from((mask, channels)).unwrap(),
            };
            assert_eq!(output_spec(&output).unwrap().layout, expected);
        }
    }
}
