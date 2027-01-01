#![forbid(unsafe_code)]
use kithara_sample::{
    FullScale, Sample, SampleDomain, SampleError, SamplePolicy, SampleRepr, SampleSlice,
    SampleSliceMut,
};

type E = SampleError;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct I20 {
    raw: i32,
}

impl I20 {
    const MAX: i32 = (1 << 19) - 1;
    const MIN: i32 = -(1 << 19);
}

impl SampleRepr for I20 {
    type DefaultPolicy = FullScale;
    type Raw = i32;
    type Storage = Self;
    const ALL_RAW_VALID: bool = false;
    const BIT_DEPTH: u16 = 20;
    const DOMAIN: SampleDomain = SampleDomain::SignedInt;
    const EQUILIBRIUM: Self = Self { raw: 0 };

    fn sanitize_raw(raw: i32) -> Self {
        Self {
            raw: raw.clamp(Self::MIN, Self::MAX),
        }
    }

    fn to_raw(s: Self) -> i32 {
        s.raw
    }

    fn try_from_raw(raw: i32) -> Result<Self, E> {
        let ok = (Self::MIN..=Self::MAX).contains(&raw);
        ok.then_some(Self { raw }).ok_or(E::InvalidRawCarrier)
    }
}

impl SamplePolicy<I20> for FullScale {
    const IS_FULL_SCALE_COMPATIBLE: bool = true;

    fn check(_: I20) -> Result<(), E> {
        Ok(())
    }

    fn clip(s: I20) -> Result<I20, E> {
        Ok(s)
    }

    fn validate() -> Result<(), E> {
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(Sample::<f32>::new(2.0)?.checked_scale(0.5)?.get(), 1.0);
    assert_eq!(Sample::<u8>::silence()?.get(), 128);
    assert_eq!(Sample::<i16>::new(42)?.checked_neg()?.get(), -42);
    assert!(Sample::<I20>::new(I20::MAX + 1).is_err());
    let source = [Sample::<I20>::new(123)?; 3];
    let mut target = [Sample::<I20>::silence()?; 3];
    let mut view = SampleSliceMut::try_from_samples_mut(&mut target)?;
    view.copy_from(SampleSlice::try_from_samples(&source)?)?;
    assert_eq!(view[2].get(), 123);
    view.fill_silence()?;
    assert!(view.iter().all(|s| s.get() == 0));
    for raw in [I20::MIN, I20::MAX] {
        assert_eq!(Sample::<I20>::new(raw)?.get(), raw);
    }
    Ok(())
}
