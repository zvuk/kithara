use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_signal::{I24, Sample, SampleDomain, SampleRepr, U24};
use kithara_test_utils::kithara;
use symphonia_core::{
    audio::layouts,
    codecs::audio::{AudioCodecId, AudioCodecParameters, well_known as ids},
};

use super::{Admission, TypedDecoder};
use crate::{
    codec::FrameCodec,
    demuxer::{Frame, PacketMetadata},
    mock::{Key, TypedPools, typed_pools},
};

fn params(codec: AudioCodecId) -> AudioCodecParameters {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(codec)
        .with_sample_rate(48_000)
        .with_channels(layouts::CHANNEL_LAYOUT_STEREO);
    params
}

const fn packet(data: &[u8]) -> Frame<'_> {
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
        TypedDecoder::<i16>::new(&params(ids::CODEC_ID_PCM_S16LE), Admission::Exact, None).unwrap();
    let codes = [i16::MIN, -1, 0, i16::MAX];
    let bytes = codes.map(i16::to_le_bytes).concat();
    let frame = packet(&bytes);
    let mut out = typed_pools().get::<Key<i16>>();
    let packet = decoder
        .decode_frame(frame, PacketMetadata::default(), &mut out)
        .unwrap();
    assert_eq!(packet.frames, 2);
    assert_eq!(
        out.iter().copied().map(Sample::get).collect::<Vec<_>>(),
        codes
    );
    let partial = Frame {
        data: &bytes[..7],
        ..frame
    };
    assert!(
        decoder
            .decode_frame(partial, PacketMetadata::default(), &mut out)
            .is_err()
    );
}

#[kithara::test(native)]
fn precision_and_geometry_come_from_the_decoder() {
    let mut flac = params(ids::CODEC_ID_FLAC);
    let data = kithara_test_fixtures::assets::flac_unknown_length_saw_6s().bytes();
    flac.with_extra_data(Box::from(&data[8..42]));
    let decoder = TypedDecoder::<i32>::new(&flac, Admission::Exact, None).unwrap();
    let bits = ((u16::from_be_bytes([data[20], data[21]]) >> 4) & 31) + 1;
    assert_eq!(decoder.format.significant_bits, Some(bits));
    let mp3 = TypedDecoder::<f32>::new(&params(ids::CODEC_ID_MP3), Admission::Exact, None).unwrap();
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
        let mut decoder = TypedDecoder::<T>::new(&input, Admission::Exact, None).unwrap();
        let data = [1; 16];
        let frame = packet(&data[..usize::from(T::BIT_DEPTH / 4)]);
        let mut out = typed_pools().get::<Key<T>>();
        let decoded = decoder
            .decode_frame(frame, PacketMetadata::default(), &mut out)
            .unwrap();
        assert_eq!((decoded.frames, out.len()), (1, 2));
        assert_eq!(decoder.format.native_domain, T::DOMAIN);
        assert_eq!(decoder.format.significant_bits, Some(T::BIT_DEPTH));
        assert!(TypedDecoder::<i64>::new(&input, Admission::WidenFloat, None).is_err());
    }
    check::<i8>(ids::CODEC_ID_PCM_S8);
    check::<i16>(ids::CODEC_ID_PCM_S16LE);
    check::<I24>(ids::CODEC_ID_PCM_S24LE);
    check::<i32>(ids::CODEC_ID_PCM_S32LE);
    check::<u8>(ids::CODEC_ID_PCM_U8);
    check::<u16>(ids::CODEC_ID_PCM_U16LE);
    check::<U24>(ids::CODEC_ID_PCM_U24LE);
    check::<u32>(ids::CODEC_ID_PCM_U32LE);
    check::<f32>(ids::CODEC_ID_PCM_F32LE);
    check::<f64>(ids::CODEC_ID_PCM_F64LE);
    let mut padded = params(ids::CODEC_ID_PCM_S32LE);
    padded
        .with_bits_per_sample(32)
        .with_bits_per_coded_sample(20);
    let decoder = TypedDecoder::<i32>::new(&padded, Admission::Exact, None).unwrap();
    assert_eq!(decoder.format.significant_bits, Some(20));
    assert!(
        TypedDecoder::<f64>::new(&params(ids::CODEC_ID_PCM_F32LE), Admission::Exact, None).is_err()
    );
    let widened = TypedDecoder::<f64>::new(
        &params(ids::CODEC_ID_PCM_F32LE),
        Admission::WidenFloat,
        None,
    )
    .unwrap();
    assert_eq!(
        (
            widened.format.native_domain,
            widened.format.native_bits,
            widened.format.significant_bits,
            widened.format.output_bits,
        ),
        (SampleDomain::Float, 32, Some(32), 64)
    );
    for invalid in [0, 24] {
        let mut s16 = params(ids::CODEC_ID_PCM_S16LE);
        s16.with_bits_per_coded_sample(invalid);
        assert!(TypedDecoder::<i16>::new(&s16, Admission::Exact, None).is_err());
    }
}

#[kithara::test(cfg(feature = "opus"))]
fn opus_entry_preserves_lossy_origin_across_representations() {
    let mut opus = params(ids::CODEC_ID_OPUS);
    opus.with_extra_data(Box::from(
        &b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00"[..],
    ));
    let integer = TypedDecoder::<i16>::new(&opus, Admission::Exact, None).unwrap();
    assert_eq!(
        (
            integer.format.native_domain,
            integer.format.native_bits,
            integer.format.significant_bits,
            integer.format.output_bits,
        ),
        (SampleDomain::SignedInt, 16, None, 16)
    );
    let float = TypedDecoder::<f32>::new(&opus, Admission::Exact, None).unwrap();
    assert_eq!(
        (
            float.format.native_domain,
            float.format.native_bits,
            float.format.significant_bits,
            float.format.output_bits,
        ),
        (SampleDomain::Float, 32, None, 32)
    );
    assert!(TypedDecoder::<f64>::new(&opus, Admission::Exact, None).is_err());
    let widened = TypedDecoder::<f64>::new(&opus, Admission::WidenFloat, None).unwrap();
    assert_eq!(
        (
            widened.format.native_domain,
            widened.format.native_bits,
            widened.format.significant_bits,
            widened.format.output_bits,
        ),
        (SampleDomain::Float, 32, None, 64)
    );
}

#[kithara::test(cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "fdk-aac", feature = "opus")
)))]
#[kithara::hang_watchdog]
fn native_lossy_packets_follow_the_container_clock_through_drain() {
    use kithara_stream::ReaderControl;
    use kithara_test_fixtures::assets;

    use crate::{DecoderChunkOutcome as Output, TypedStream};

    for (bytes, head, codec) in [
        #[cfg(feature = "fdk-aac")]
        (
            assets::signal_profile_m4a_aac_44100_2ch().bytes(),
            1024,
            ids::CODEC_ID_AAC,
        ),
        #[cfg(feature = "opus")]
        (
            assets::signal_profile_opus_libopus_48000_2ch().bytes(),
            312,
            ids::CODEC_ID_OPUS,
        ),
    ] {
        let mut stream = TypedStream::<i16, _>::open(
            std::io::Cursor::new(bytes),
            typed_pools(),
            Admission::Exact,
            None,
            0,
            ReaderControl::new(None),
        )
        .unwrap();
        let spec = stream.spec();
        let visible = spec.duration_for(head).unwrap();
        assert_eq!(stream.profile().gapless().unwrap().leading_frames, head);
        assert_eq!(stream.media_origin(), Some(visible));
        assert_eq!(stream.format().codec, codec);
        assert_eq!(stream.format().significant_bits, None);
        let mut frame = head;
        loop {
            hang_tick!();
            stream.prepare();
            match stream
                .next_chunk(Some(visible), Some(Duration::from_secs(6)))
                .unwrap()
            {
                Output::Chunk(chunk) => {
                    hang_reset!();
                    assert_eq!(spec.frame_at(chunk.meta().timestamp).unwrap(), frame);
                    frame += u64::from(chunk.meta().frames);
                }
                Output::Eof => break,
                _ => kithara_platform::thread::yield_runnable(),
            }
        }
        assert_eq!(frame - head, 6 * u64::from(spec.sample_rate.get()));
    }
}

#[kithara::test]
fn copy_typed_checks_packed_24_bit_carriers() {
    use symphonia_core::audio::{
        AudioBuffer, AudioMut, AudioSpec, Channels,
        sample::{i24, u24},
    };

    use crate::symphonia::layout::{copy_typed, output_order};

    let pools = typed_pools();
    let spec = AudioSpec::new(48_000, Channels::Discrete(1));
    let order = output_order(spec.channels()).unwrap();
    macro_rules! check {
        ($raw:ident, $ty:ident, $valid:expr) => {{
            let mut buf = AudioBuffer::<$raw>::new(spec.clone(), 2);
            buf.render_uninit(Some(2));
            buf.plane_mut(0)
                .unwrap()
                .copy_from_slice(&[$raw($valid), $raw($ty::MAX + 1)]);
            let mut out = pools.get::<Key<$ty>>();
            copy_typed(&(&buf).into(), &order, &mut out, false, 0..1).unwrap();
            assert_eq!(out[0].get(), $valid);
            assert!(copy_typed(&(&buf).into(), &order, &mut out, false, 1..2).is_err());
        }};
    }
    check!(i24, I24, I24::MIN);
    check!(u24, U24, U24::MAX);
}
