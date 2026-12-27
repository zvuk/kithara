use kithara_signal::{I24, U24};
use kithara_test_utils::kithara;
use symphonia_core::audio::{
    AudioBuffer, AudioMut, AudioSpec, Channels,
    sample::{i24, u24},
};

use super::{copy_typed, output_order};
use crate::mock::{Key, typed_pools};

#[kithara::test]
fn copy_typed_checks_packed_24_bit_carriers() {
    let pools = typed_pools();
    let spec = AudioSpec::new(48_000, Channels::Discrete(1));
    let order = output_order(spec.channels()).unwrap();
    let mut signed = AudioBuffer::<i24>::new(spec.clone(), 2);
    signed.render_uninit(Some(2));
    signed.plane_mut(0).unwrap().copy_from_slice(&[i24(I24::MIN), i24(I24::MAX + 1)]);
    let mut out = pools.get::<Key<I24>>();
    copy_typed(&(&signed).into(), &order, &mut out, false, 0..1).unwrap();
    assert_eq!(out[0].get(), I24::MIN);
    assert!(copy_typed(&(&signed).into(), &order, &mut out, false, 1..2).is_err());

    let mut unsigned = AudioBuffer::<u24>::new(spec, 2);
    unsigned.render_uninit(Some(2));
    unsigned.plane_mut(0).unwrap().copy_from_slice(&[u24(U24::MAX), u24(U24::MAX + 1)]);
    let mut out = pools.get::<Key<U24>>();
    copy_typed(&(&unsigned).into(), &order, &mut out, false, 0..1).unwrap();
    assert_eq!(out[0].get(), U24::MAX);
    assert!(copy_typed(&(&unsigned).into(), &order, &mut out, false, 1..2).is_err());
}
