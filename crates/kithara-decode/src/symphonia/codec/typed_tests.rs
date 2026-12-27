use kithara_bufpool::HasPool;
use kithara_test_utils::kithara;
use symphonia_core::{
    audio::layouts,
    codecs::audio::well_known::{
        CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64LE, CODEC_ID_PCM_S8,
        CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8,
        CODEC_ID_PCM_U16LE, CODEC_ID_PCM_U24LE, CODEC_ID_PCM_U32LE,
    },
};

use super::*;
use crate::mock::{Key, TypedPools, typed_pools};

fn params(codec: AudioCodecId) -> AudioCodecParameters {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(codec)
        .with_sample_rate(48_000)
        .with_channels(layouts::CHANNEL_LAYOUT_STEREO);
    params
}

fn packet(data: &[u8]) -> Frame<'_> {
    Frame {
        data,
        packet_desc: &[],
        pts: Duration::ZERO,
        duration: Duration::ZERO,
    }
}

#[kithara::test]
fn native_pcm16_checks_framing_and_preserves_codes() {
    let mut decoder =
        TypedDecoder::<i16>::new(&params(CODEC_ID_PCM_S16LE), Admission::Exact).unwrap();
    let codes = [i16::MIN, -1, 0, i16::MAX];
    let bytes = codes.map(i16::to_le_bytes).concat();
    let frame = packet(&bytes);
    let mut out = typed_pools().get::<Key<i16>>();
    let packet = decoder.decode_frame(frame, PacketMetadata::default(), &mut out).unwrap();
    assert_eq!(packet.frames, 2);
    assert_eq!(out.iter().copied().map(Sample::get).collect::<Vec<_>>(), codes);
    let partial = Frame { data: &bytes[..7], ..frame };
    assert!(decoder.decode_frame(partial, PacketMetadata::default(), &mut out).is_err());
}

#[kithara::test(native)]
fn precision_and_geometry_come_from_the_decoder() {
    use symphonia_core::codecs::audio::well_known::{CODEC_ID_FLAC, CODEC_ID_MP3};

    let mut flac = params(CODEC_ID_FLAC);
    let data = kithara_test_fixtures::assets::flac_unknown_length_saw_6s().bytes();
    flac.with_extra_data(Box::from(&data[8..42]));
    let decoder = TypedDecoder::<i32>::new(&flac, Admission::Exact).unwrap();
    let bits = ((u16::from_be_bytes([data[20], data[21]]) >> 4) & 31) + 1;
    assert_eq!(decoder.format.significant_bits, Some(bits));
    let mp3 = TypedDecoder::<f32>::new(&params(CODEC_ID_MP3), Admission::Exact).unwrap();
    assert_eq!(mp3.spec().sample_rate.get(), 48_000);
    assert_eq!(mp3.format.significant_bits, None);
}

#[kithara::test]
fn integer_and_float_entries_require_matching_native_types() {
    fn check<T: SampleRepr>(id: AudioCodecId)
    where
        Sample<T>: Send,
        TypedPools: HasPool<Key<T>>,
    {
        let input = params(id);
        let mut decoder = TypedDecoder::<T>::new(&input, Admission::Exact).unwrap();
        let data = [1; 16];
        let frame = packet(&data[..usize::from(T::BIT_DEPTH / 4)]);
        let mut out = typed_pools().get::<Key<T>>();
        let decoded = decoder.decode_frame(frame, PacketMetadata::default(), &mut out).unwrap();
        assert_eq!((decoded.frames, out.len()), (1, 2));
        assert_eq!(decoder.format.native_domain, T::DOMAIN);
        assert_eq!(decoder.format.significant_bits, Some(T::BIT_DEPTH));
        assert!(TypedDecoder::<i64>::new(&input, Admission::WidenFloat).is_err());
    }
    check::<i8>(CODEC_ID_PCM_S8);
    check::<i16>(CODEC_ID_PCM_S16LE);
    check::<I24>(CODEC_ID_PCM_S24LE);
    check::<i32>(CODEC_ID_PCM_S32LE);
    check::<u8>(CODEC_ID_PCM_U8);
    check::<u16>(CODEC_ID_PCM_U16LE);
    check::<U24>(CODEC_ID_PCM_U24LE);
    check::<u32>(CODEC_ID_PCM_U32LE);
    check::<f32>(CODEC_ID_PCM_F32LE);
    check::<f64>(CODEC_ID_PCM_F64LE);
    let mut padded = params(CODEC_ID_PCM_S32LE);
    padded.with_bits_per_sample(32).with_bits_per_coded_sample(20);
    let decoder = TypedDecoder::<i32>::new(&padded, Admission::Exact).unwrap();
    assert_eq!(decoder.format.significant_bits, Some(20));
}

#[kithara::test(cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac")))]
fn fdk_drains_each_input_interval_once() {
    use kithara_test_fixtures::unit_fixtures::{aac_init, aac_segment};
    use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;

    use crate::{fmp4::parsing::{parse_init, parse_segment_frames}, test_pools::pools};

    let init = parse_init(&aac_init(), &pools()).unwrap();
    let data = aac_segment();
    let packets = parse_segment_frames(&init, &data).unwrap();
    let mut params = params(CODEC_ID_AAC);
    params.with_bits_per_sample(16).with_extra_data(init.config.as_ref().into());
    let mut decoder = TypedDecoder::<i16>::new(&params, Admission::Exact).unwrap();
    assert_eq!(decoder.format.codec, CODEC_ID_AAC);
    assert_eq!(decoder.format.significant_bits, None);
    let mut out = typed_pools().get::<Key<i16>>();
    let mut total = 0;
    let block = decoder.codec.decoder.codec_params().max_frames_per_packet.unwrap();
    for index in 0..16 {
        let duration = decoder.spec().duration_for(block).unwrap();
        let data = if index < 8 {
            let packet = &packets[index];
            &data[packet.offset..packet.offset + packet.size]
        } else {
            &[]
        };
        let pts = decoder.spec().duration_for(u64::try_from(index).unwrap() * block).unwrap();
        let frame = Frame { data, pts, duration, packet_desc: &[] };
        let mut packet = decoder.decode_frame(frame, PacketMetadata::default(), &mut out).unwrap();
        loop {
            if packet.frames > 0 {
                let expected = decoder.spec().duration_for(total).unwrap();
                assert_eq!(decoder.decoded_pts(), Some(expected));
                total += u64::from(packet.frames);
            }
            if !decoder.has_output() {
                break;
            }
            packet = decoder.take_output(&mut out).unwrap();
        }
        if data.is_empty() && packet.frames == 0 {
            break;
        }
    }
    assert_eq!(total, block * 8);
}
