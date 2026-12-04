use kithara_stream::AudioCodec;

use crate::fmp4::bytes::{Mp4Bytes, descriptor, full_box, mp4_box, mp4_len};

pub(crate) struct CodecDescriptor {
    codec: AudioCodec,
}

impl CodecDescriptor {
    pub(crate) const fn for_codec(codec: AudioCodec) -> Option<Self> {
        match codec {
            AudioCodec::AacLc => Some(Self {
                codec: AudioCodec::AacLc,
            }),
            AudioCodec::AacHe => Some(Self {
                codec: AudioCodec::AacHe,
            }),
            AudioCodec::AacHeV2 => Some(Self {
                codec: AudioCodec::AacHeV2,
            }),
            AudioCodec::Flac => Some(Self {
                codec: AudioCodec::Flac,
            }),
            _ => None,
        }
    }

    pub(crate) fn sample_entry(
        &self,
        sample_rate: u32,
        channels: u16,
        bit_rate: u64,
        codec_config: &[u8],
    ) -> Vec<u8> {
        match self.codec {
            AudioCodec::AacLc => aac_lc_sample_entry(sample_rate, channels, bit_rate),
            AudioCodec::AacHe | AudioCodec::AacHeV2 => {
                aac_he_sample_entry(sample_rate, channels, bit_rate, codec_config)
            }
            AudioCodec::Flac => flac_sample_entry(sample_rate, channels, codec_config),
            _ => unreachable!("unsupported codec descriptor"),
        }
    }
}

fn audio_sample_entry(
    fourcc: [u8; 4],
    sample_rate: u32,
    channels: u16,
    extra: impl FnOnce(&mut Mp4Bytes),
) -> Vec<u8> {
    mp4_box(fourcc, |buf| {
        buf.push_zeroes(6);
        buf.push_u16(1);
        buf.push_zeroes(8);
        buf.push_u16(channels);
        buf.push_u16(16);
        buf.push_u16(0);
        buf.push_u16(0);
        buf.push_u32(sample_rate << 16);
        extra(buf);
    })
}

fn aac_lc_sample_entry(sample_rate: u32, channels: u16, bit_rate: u64) -> Vec<u8> {
    audio_sample_entry(*b"mp4a", sample_rate, channels, |buf| {
        buf.push_bytes(&aac_esds(sample_rate, channels, bit_rate));
    })
}

fn aac_esds(sample_rate: u32, channels: u16, bit_rate: u64) -> Vec<u8> {
    let audio_specific_config = aac_audio_specific_config(sample_rate, channels);
    aac_esds_with_asc(bit_rate, &audio_specific_config)
}

fn aac_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let sample_rate_index = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => panic!("unsupported AAC sample rate {sample_rate}"),
    };
    let audio_object_type = 2u8;
    let Ok(channel_config @ 1..=7) = u8::try_from(channels) else {
        panic!("unsupported AAC channel count {channels}")
    };
    [
        (audio_object_type << 3) | (sample_rate_index >> 1),
        ((sample_rate_index & 0x01) << 7) | (channel_config << 3),
    ]
}

fn aac_he_sample_entry(
    sample_rate: u32,
    channels: u16,
    bit_rate: u64,
    audio_specific_config: &[u8],
) -> Vec<u8> {
    audio_sample_entry(*b"mp4a", sample_rate, channels, |buf| {
        buf.push_bytes(&aac_esds_with_asc(bit_rate, audio_specific_config));
    })
}

fn aac_esds_with_asc(bit_rate: u64, audio_specific_config: &[u8]) -> Vec<u8> {
    let dec_specific = descriptor(0x05, audio_specific_config);

    let bit_rate = u32::try_from(bit_rate).unwrap_or(u32::MAX);

    let mut decoder_config = Mp4Bytes::new();
    decoder_config.push_u8(0x40);
    decoder_config.push_u8(0x15);
    decoder_config.push_u24(0);
    decoder_config.push_u32(bit_rate);
    decoder_config.push_u32(bit_rate);
    decoder_config.push_bytes(&dec_specific);
    let decoder_config = descriptor(0x04, &decoder_config.into_inner());

    let sl_config = descriptor(0x06, &[0x02]);

    let mut es = Mp4Bytes::new();
    es.push_u16(1);
    es.push_u8(0);
    es.push_bytes(&decoder_config);
    es.push_bytes(&sl_config);
    let es_descriptor = descriptor(0x03, &es.into_inner());

    full_box(*b"esds", 0, 0, |buf| {
        buf.push_bytes(&es_descriptor);
    })
}

fn flac_sample_entry(sample_rate: u32, channels: u16, codec_config: &[u8]) -> Vec<u8> {
    audio_sample_entry(*b"fLaC", sample_rate, channels, |buf| {
        buf.push_bytes(&flac_dfla(codec_config));
    })
}

fn flac_dfla(codec_config: &[u8]) -> Vec<u8> {
    full_box(*b"dfLa", 0, 0, |buf| {
        buf.push_u8(0x80);
        buf.push_u24(mp4_len(codec_config.len()));
        buf.push_bytes(codec_config);
    })
}

#[cfg(test)]
mod tests {
    use kithara_stream::AudioCodec;
    use kithara_test_utils::kithara;

    use super::{CodecDescriptor, aac_esds, aac_esds_with_asc};

    // AAC-LC at 44.1 kHz, stereo: object type 2, sample rate index 4, channels 2.
    const LC_44K1_STEREO_ASC: [u8; 2] = [0x12, 0x10];

    // AAC-LC at 48 kHz, stereo: object type 2, sample rate index 3, channels 2.
    const LC_48K_STEREO_ASC: [u8; 2] = [0x11, 0x90];

    // HE-AAC v1 with explicit hierarchical SBR at 44.1 kHz, stereo: a 22.05 kHz
    // AAC-LC core upsampled to 44.1 kHz.
    const HE_44K1_STEREO_ASC: [u8; 4] = [0x2b, 0x92, 0x08, 0x00];

    struct PinnedDescriptor {
        bit_rate: u64,
        audio_specific_config: &'static [u8],
        descriptor: &'static [u8],
    }

    #[kithara::test(native, flash(false))]
    fn flac_descriptor_emits_flac_sample_entry_and_dfla() {
        let codec_config = vec![0x12; 34];
        let descriptor = CodecDescriptor::for_codec(AudioCodec::Flac).expect("flac descriptor");
        let sample_entry = descriptor.sample_entry(48_000, 2, 0, &codec_config);

        assert!(sample_entry.windows(4).any(|window| window == b"fLaC"));
        assert!(sample_entry.windows(4).any(|window| window == b"dfLa"));
        assert!(sample_entry.ends_with(&codec_config));
    }

    #[kithara::test(native)]
    fn the_aac_descriptor_bytes_are_pinned() {
        let cases = [
            PinnedDescriptor {
                bit_rate: 128_000,
                audio_specific_config: &LC_44K1_STEREO_ASC,
                descriptor: &[
                    0x00, 0x00, 0x00, 0x27, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00, 0x00, 0x00, 0x03,
                    0x19, 0x00, 0x01, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01,
                    0xf4, 0x00, 0x00, 0x01, 0xf4, 0x00, 0x05, 0x02, 0x12, 0x10, 0x06, 0x01, 0x02,
                ],
            },
            PinnedDescriptor {
                bit_rate: 64_000,
                audio_specific_config: &HE_44K1_STEREO_ASC,
                descriptor: &[
                    0x00, 0x00, 0x00, 0x29, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00, 0x00, 0x00, 0x03,
                    0x1b, 0x00, 0x01, 0x00, 0x04, 0x13, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x00,
                    0xfa, 0x00, 0x00, 0x00, 0xfa, 0x00, 0x05, 0x04, 0x2b, 0x92, 0x08, 0x00, 0x06,
                    0x01, 0x02,
                ],
            },
            PinnedDescriptor {
                bit_rate: 128_000,
                audio_specific_config: &LC_48K_STEREO_ASC,
                descriptor: &[
                    0x00, 0x00, 0x00, 0x27, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00, 0x00, 0x00, 0x03,
                    0x19, 0x00, 0x01, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01,
                    0xf4, 0x00, 0x00, 0x01, 0xf4, 0x00, 0x05, 0x02, 0x11, 0x90, 0x06, 0x01, 0x02,
                ],
            },
            PinnedDescriptor {
                // A bit rate above the 32-bit field the descriptor declares is
                // clamped to the field's maximum in both declared positions.
                bit_rate: u64::from(u32::MAX) + 1,
                audio_specific_config: &LC_48K_STEREO_ASC,
                descriptor: &[
                    0x00, 0x00, 0x00, 0x27, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00, 0x00, 0x00, 0x03,
                    0x19, 0x00, 0x01, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0xff, 0xff,
                    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x05, 0x02, 0x11, 0x90, 0x06, 0x01, 0x02,
                ],
            },
        ];

        for case in cases {
            let written = aac_esds_with_asc(case.bit_rate, case.audio_specific_config);
            assert_eq!(
                written, case.descriptor,
                "the ESDS descriptor for ASC {:02x?} at {} changed",
                case.audio_specific_config, case.bit_rate
            );
        }
    }

    #[kithara::test(native)]
    fn the_pinned_descriptor_comparison_detects_a_changed_byte() {
        const GOLDEN: &[u8] = &[
            0x00, 0x00, 0x00, 0x27, 0x65, 0x73, 0x64, 0x73, 0x00, 0x00, 0x00, 0x00, 0x03, 0x19,
            0x00, 0x01, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x01, 0xf4, 0x00,
            0x00, 0x01, 0xf4, 0x00, 0x05, 0x02, 0x12, 0x10, 0x06, 0x01, 0x02,
        ];

        assert_eq!(
            aac_esds_with_asc(128_000, &LC_44K1_STEREO_ASC),
            GOLDEN,
            "the writer no longer produces the golden descriptor"
        );

        let mut changed_asc = LC_44K1_STEREO_ASC;
        changed_asc[1] ^= 0x01;
        assert_ne!(
            aac_esds_with_asc(128_000, &changed_asc),
            GOLDEN,
            "a changed AudioSpecificConfig must change the descriptor"
        );

        assert_ne!(
            aac_esds_with_asc(128_001, &LC_44K1_STEREO_ASC),
            GOLDEN,
            "a changed bit rate must change the descriptor"
        );

        let descriptor = CodecDescriptor::for_codec(AudioCodec::AacLc).expect("lc descriptor");
        let sample_entry = descriptor.sample_entry(44_100, 2, 128_000, &[]);
        assert!(
            sample_entry
                .windows(GOLDEN.len())
                .any(|window| window == GOLDEN),
            "the LC sample entry no longer carries the golden descriptor"
        );
        let mut changed_entry = sample_entry.clone();
        let last = changed_entry.len() - 1;
        changed_entry[last] ^= 0x01;
        assert!(
            !changed_entry
                .windows(GOLDEN.len())
                .any(|window| window == GOLDEN),
            "a changed sample entry must not still carry the golden descriptor"
        );
    }

    #[kithara::test(native)]
    fn the_aac_lc_writer_matches_the_shared_writer() {
        for (sample_rate, channels) in [(44_100, 2), (48_000, 2), (48_000, 1), (22_050, 2)] {
            for bit_rate in [0, 64_000, 128_000, u64::from(u32::MAX) + 1] {
                let written = aac_esds(sample_rate, channels, bit_rate);
                let shared = aac_esds_with_asc(
                    bit_rate,
                    &super::aac_audio_specific_config(sample_rate, channels),
                );
                assert_eq!(
                    written, shared,
                    "the AAC-LC descriptor at {sample_rate} Hz and {channels} channels \
                     differs from the shared writer"
                );
            }
        }
    }

    #[kithara::test(native)]
    fn the_aac_lc_sample_entry_carries_the_shared_descriptor() {
        let descriptor = CodecDescriptor::for_codec(AudioCodec::AacLc).expect("lc descriptor");
        let sample_entry = descriptor.sample_entry(44_100, 2, 128_000, &[]);

        assert!(sample_entry.windows(4).any(|window| window == b"mp4a"));
        assert!(
            sample_entry.windows(4).any(|window| window == b"esds"),
            "the LC sample entry carries no esds box"
        );
        let expected = aac_esds(44_100, 2, 128_000);
        assert!(
            sample_entry
                .windows(expected.len())
                .any(|window| window == expected),
            "the LC sample entry does not carry the shared descriptor"
        );
    }
}
