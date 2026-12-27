use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_signal::{I24, Sample, U24};
use kithara_test_utils::kithara;
use symphonia_core::audio::{
    Audio, AudioBuffer, AudioMut, AudioSpec, ChannelLabel, Channels, Position,
    sample::{i24, u24},
};

use super::{copy_typed, output_order};
use crate::DecodeError;

fn stereo() -> Channels {
    Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT)
}

fn swapped() -> Channels {
    Channels::Custom(
        vec![
            ChannelLabel::Positioned(Position::FRONT_RIGHT),
            ChannelLabel::Positioned(Position::FRONT_CENTER),
            ChannelLabel::Positioned(Position::FRONT_LEFT),
        ]
        .into_boxed_slice(),
    )
}

fn buffer<S: symphonia_core::audio::sample::Sample>(
    channels: Channels,
    frames: usize,
    samples: &[S],
) -> AudioBuffer<S> {
    let mut buffer = AudioBuffer::new(AudioSpec::new(48_000, channels), frames);
    buffer.render_uninit(Some(frames));
    let count = buffer.num_planes();
    for index in 0..count {
        let plane = buffer.plane_mut(index).expect("native plane");
        for (frame, sample) in plane.iter_mut().enumerate() {
            *sample = samples[frame * count + index];
        }
    }
    buffer
}

#[derive(Pool)]
struct Pools {
    signed: PoolSlot<VecKey<Sample<i16>, 8>>,
    high: PoolSlot<VecKey<Sample<i32>, 8>>,
    single: PoolSlot<VecKey<Sample<f32>, 8>>,
    double: PoolSlot<VecKey<Sample<f64>, 8>>,
    signed24: PoolSlot<VecKey<Sample<I24>, 8>>,
    unsigned24: PoolSlot<VecKey<Sample<U24>, 8>>,
}

fn pools() -> PoolRegion<Pools> {
    let config = PoolConfig::builder().max_buffers(8).build();
    Pools::builder(OverallBudget(16384))
        .signed(config)
        .high(config)
        .single(config)
        .double(config)
        .signed24(config)
        .unsigned24(config)
        .build()
        .expect("PCM pools")
}

#[kithara::test]
fn copy_typed_rejects_representation_mismatch() {
    let pools = pools();
    let decoded = buffer(stereo(), 1, &[1_i16, -2]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut floats = pools.get::<VecKey<Sample<f32>, 8>>();
    assert!(matches!(
        copy_typed(&(&decoded).into(), &order, &mut floats, false),
        Err(DecodeError::InvalidData { .. })
    ));

    let decoded = buffer(stereo(), 1, &[0.25_f32, -0.5]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut wide = pools.get::<VecKey<Sample<f64>, 8>>();
    assert!(matches!(
        copy_typed(&(&decoded).into(), &order, &mut wide, false),
        Err(DecodeError::InvalidData { .. })
    ));

    let decoded = buffer(stereo(), 1, &[0.25_f64, -0.5]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut narrow = pools.get::<VecKey<Sample<f32>, 8>>();
    assert!(matches!(
        copy_typed(&(&decoded).into(), &order, &mut narrow, true),
        Err(DecodeError::InvalidData { .. })
    ));
}

#[kithara::test]
fn copy_typed_keeps_integer_codes_and_canonical_order() {
    let pools = pools();
    let decoded = buffer(stereo(), 2, &[i16::MIN, -1, 0, i16::MAX]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<i16>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, false).unwrap();
    assert_eq!(
        out.iter().map(|sample| sample.get()).collect::<Vec<_>>(),
        vec![i16::MIN, -1, 0, i16::MAX]
    );

    let high = i32::MAX;
    let decoded = buffer(swapped(), 2, &[high, 20, high - 1, -high, -20, 1 - high]);
    let order = output_order(decoded.spec().channels()).unwrap();
    assert!(!order.is_identity());
    let mut out = pools.get::<VecKey<Sample<i32>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, false).unwrap();
    assert_eq!(
        out.iter().map(|sample| sample.get()).collect::<Vec<_>>(),
        vec![high - 1, high, 20, 1 - high, -high, -20]
    );
}

#[kithara::test]
fn copy_typed_preserves_f64_bits_and_widens_f32_only_when_allowed() {
    let pools = pools();
    let values = [0.5_f64, 0.5 + f64::EPSILON, -0.5, -0.5 - f64::EPSILON];
    let decoded = buffer(stereo(), 2, &values);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<f64>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, false).unwrap();
    for (sample, value) in out.iter().zip(values) {
        assert_eq!(sample.get().to_bits(), value.to_bits());
    }

    let decoded = buffer(stereo(), 1, &[0.25_f32, -0.75]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<f64>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, true).unwrap();
    assert_eq!(out[0].get().to_bits(), 0.25_f64.to_bits());
    assert_eq!(out[1].get().to_bits(), (-0.75_f64).to_bits());
}

#[kithara::test]
fn copy_typed_checks_packed_24_bit_carriers() {
    let pools = pools();
    let decoded = buffer(stereo(), 1, &[i24(I24::MIN), i24(I24::MAX)]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<I24>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, false).unwrap();
    assert_eq!(out[0].get(), I24::MIN);
    assert_eq!(out[1].get(), I24::MAX);

    let decoded = buffer(stereo(), 1, &[i24(I24::MAX + 1), i24(0)]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<I24>, 8>>();
    assert!(copy_typed(&(&decoded).into(), &order, &mut out, false).is_err());

    let decoded = buffer(stereo(), 1, &[u24(U24::MAX), u24(0)]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<U24>, 8>>();
    copy_typed(&(&decoded).into(), &order, &mut out, false).unwrap();
    assert_eq!(out[0].get(), U24::MAX);

    let decoded = buffer(stereo(), 1, &[u24(U24::MAX + 1), u24(0)]);
    let order = output_order(decoded.spec().channels()).unwrap();
    let mut out = pools.get::<VecKey<Sample<U24>, 8>>();
    assert!(copy_typed(&(&decoded).into(), &order, &mut out, false).is_err());
}
