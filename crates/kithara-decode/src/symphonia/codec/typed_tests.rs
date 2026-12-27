use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot, VecKey};
use kithara_test_utils::kithara;
use symphonia_core::{
    audio::layouts,
    codecs::audio::well_known::{CODEC_ID_PCM_F32LE, CODEC_ID_PCM_F64LE, CODEC_ID_PCM_S16LE},
};

use super::*;

#[derive(Pool)]
struct Pools {
    signed: PoolSlot<VecKey<Sample<i16>, 8>>,
    double: PoolSlot<VecKey<Sample<f64>, 8>>,
}

fn params(codec: AudioCodecId) -> AudioCodecParameters {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(codec)
        .with_sample_rate(48_000)
        .with_channels(layouts::CHANNEL_LAYOUT_STEREO)
        .with_max_frames_per_packet(2);
    params
}

fn info(spec: AudioSpec) -> AudioChunkInfo {
    AudioChunkInfo {
        spec,
        frames: 2,
        end_timestamp: spec.duration_for(2).expect("two frames"),
        variant_index: Some(3),
        ..AudioChunkInfo::default()
    }
}

#[kithara::test]
fn native_packets_keep_integer_codes_and_double_precision() {
    let config = PoolConfig::builder().max_buffers(8).build();
    let pools = Pools::builder(OverallBudget(8192))
        .signed(config)
        .double(config)
        .build()
        .expect("pools");
    let mut signed = TypedDecoder::<i16>::new(&params(CODEC_ID_PCM_S16LE), Admission::Exact)
        .expect("PCM16");
    let codes = [i16::MIN, -1, 0, i16::MAX];
    let bytes = codes.map(i16::to_le_bytes).concat();
    let packet = signed
        .decode(
            &bytes,
            info(signed.spec()),
            pools.get::<VecKey<Sample<i16>, 8>>(),
        )
        .expect("decode");
    assert_eq!(packet.chunk.meta().variant_index, Some(3));
    signed.reset().expect("reset");
    assert!(
        signed
            .decode(
                &bytes[..7],
                info(signed.spec()),
                pools.get::<VecKey<Sample<i16>, 8>>(),
            )
            .is_err()
    );
    for (sample, code) in packet.chunk.samples().expect("samples").iter().zip(codes) {
        assert_eq!(sample.get(), code);
    }

    let mut double = TypedDecoder::<f64>::new(&params(CODEC_ID_PCM_F64LE), Admission::Exact)
        .expect("float64");
    let values = [0.5_f64, 0.5 + f64::EPSILON, -0.5, -0.5 - f64::EPSILON];
    let bytes = values.map(f64::to_le_bytes).concat();
    let packet = double
        .decode(
            &bytes,
            info(double.spec()),
            pools.get::<VecKey<Sample<f64>, 8>>(),
        )
        .expect("decode");
    for (sample, value) in packet.chunk.samples().expect("samples").iter().zip(values) {
        assert_eq!(sample.get().to_bits(), value.to_bits());
    }
}

#[kithara::test]
fn widening_requires_admission_and_keeps_source_precision() {
    let input = params(CODEC_ID_PCM_F32LE);
    assert!(TypedDecoder::<f64>::new(&input, Admission::Exact).is_err());
    let mut decoder = TypedDecoder::<f64>::new(&input, Admission::WidenFloat).expect("widen");
    let pools = Pools::builder(OverallBudget(8192))
        .signed(PoolConfig::builder().max_buffers(8).build())
        .double(PoolConfig::builder().max_buffers(8).build())
        .build()
        .expect("pools");
    let bytes = [0.25_f32; 4].map(f32::to_le_bytes).concat();
    let packet = decoder
        .decode(
            &bytes,
            info(decoder.spec()),
            pools.get::<VecKey<Sample<f64>, 8>>(),
        )
        .expect("decode");
    assert_eq!(packet.format.native_bits, 32);
    assert_eq!(packet.format.output_bits, 64);
    assert_eq!(
        packet.chunk.samples().expect("samples")[0].get().to_bits(),
        0.25_f64.to_bits()
    );
}

#[kithara::test]
fn integer_and_float_entries_require_matching_native_types() {
    use symphonia_core::codecs::audio::well_known::{
        CODEC_ID_PCM_S8, CODEC_ID_PCM_S24LE, CODEC_ID_PCM_S32LE, CODEC_ID_PCM_U8,
        CODEC_ID_PCM_U16LE, CODEC_ID_PCM_U24LE, CODEC_ID_PCM_U32LE,
    };

    fn check<T: SampleRepr>(id: AudioCodecId) {
        let input = params(id);
        let decoder = TypedDecoder::<T>::new(&input, Admission::Exact).expect("native PCM");
        assert_eq!(decoder.format().native_domain, T::DOMAIN);
        assert_eq!(decoder.format().significant_bits, T::BIT_DEPTH);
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
    let decoder = TypedDecoder::<i32>::new(&padded, Admission::Exact).expect("20-bit PCM");
    assert_eq!(decoder.format().significant_bits, 20);
}
