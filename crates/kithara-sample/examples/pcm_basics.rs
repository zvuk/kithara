//! Minimal example demonstrating scalar policies, 24-bit packing, and borrowed slices.

use kithara_sample::{
    Bounded, Finite, I24, IntOffset, RatioBound, Sample, SampleSlice, SampleSliceMut,
};

type Unit = Bounded<RatioBound<1>>;

fn float_slice_demo() -> Result<(), Box<dyn std::error::Error>> {
    let mut raw = [0.0_f32; 4];
    let mut dst = SampleSliceMut::<f32, Unit>::try_from_raw_mut(&mut raw)?;
    dst.sanitize_from(&[f32::NAN, -0.0_f32, 0.5, 2.0])?;
    dst.saturating_scale(0.5)?;
    let add = SampleSlice::<f32, Unit>::try_from_raw(&[0.25_f32; 4])?;
    dst.saturating_mul_add(0.5, add)?;
    if let Some(mut head) = dst.subslice_mut(0..2) {
        head.fill_silence()?;
    }
    let _tail = SampleSlice::<f32, Unit>::try_from_raw(&raw)?.subslice(2..4);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let hot = Sample::<f32, Finite>::new(1.5)?;
    let _strict_err = hot.try_into_policy::<Unit>();
    let c = hot.clip_into_policy::<Unit>()?;
    assert_eq!(c.get(), 1.0);
    let _sat = c.saturating_scale(2.0)?.saturating_mul_add(0.5, c)?;
    float_slice_demo()?;
    let mut u8_raw = [128_u8; 2];
    SampleSliceMut::<u8, Bounded<IntOffset<64>>>::try_from_raw_mut(&mut u8_raw)?.fill_silence()?;
    let wire = I24::try_new(-1)?.to_le_bytes();
    assert_eq!(I24::from_le_bytes(wire).get(), -1);
    let mut owned = [Sample::<f32, Finite>::silence()?; 2];
    let _sm = SampleSliceMut::try_from_samples_mut(&mut owned)?;
    let _s = SampleSlice::try_from_samples(&owned)?;
    Ok(())
}
