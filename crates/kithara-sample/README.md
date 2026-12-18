<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-sample.svg)](https://crates.io/crates/kithara-sample)
[![docs.rs](https://docs.rs/kithara-sample/badge.svg)](https://docs.rs/kithara-sample)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-sample

Scalar PCM representations, type-level range policies, domain math, and borrowed slices (`f32`/`f64`, `i8`..`i64`, `u8`..`u64`, `I24`/`U24`, and safe custom `SampleRepr` types).

```rust
use kithara_sample::{Bounded, Finite, FullScale, I24, RatioBound, Sample, SampleSlice};

let a = Sample::<f32, Finite>::new(0.5)?;
let b = Sample::<f32, Bounded<RatioBound<1>>>::sanitize(f32::NAN)?;
assert_eq!((a.get(), b.get()), (0.5, 0.0));
let view = SampleSlice::<u8, FullScale>::try_from_raw(&[128_u8, 128])?;
assert_eq!(view.first().copied(), Some(Sample::<u8, FullScale>::silence()?));
assert_eq!(I24::from_le_bytes(I24::try_new(-1)?.to_le_bytes()).get(), -1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-sample).
