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

Exact default-policy PCM pairs use `From`. Lossy pairs need an explicit law.
For integer output, `Truncate` drops the fraction toward zero.
`RoundNearest` rounds ties away from zero for integer output and to even for float output.
The destination policy checks the converted value without clipping.

```rust
use kithara_sample::{RoundNearest, Sample, Truncate};
let code = Sample::<i16>::new(-123)?;
let widen: fn(Sample<i16>) -> Sample<f32> = From::from;
let amplitude = widen(code);
assert_eq!(amplitude.get(), -123.0 / 32768.0);
let narrowed: Sample<i16> = Sample::<i32>::new(-1)?.try_convert(Truncate)?;
assert_eq!(narrowed.get(), 0);
let rounded: Sample<i16> = amplitude.try_convert(RoundNearest)?;
assert_eq!(rounded.get(), -123);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Integer codes through 24 bits convert exactly to `f32`. Codes through 32 bits convert exactly to `f64`.

```compile_fail
use kithara_sample::Sample;
let _: fn(Sample<i32>) -> Sample<f32> = From::from;
```

```compile_fail
use kithara_sample::Sample;
let _: fn(Sample<i64>) -> Sample<f64> = From::from;
```

Narrowing and float-to-integer conversion require an explicit policy.

```compile_fail
use kithara_sample::Sample;
let _: fn(Sample<f64>) -> Sample<f32> = From::from;
```

```compile_fail
use kithara_sample::Sample;
let _: fn(Sample<i32>) -> Sample<i16> = From::from;
```

```compile_fail
use kithara_sample::Sample;
let _: fn(Sample<f32>) -> Sample<i16> = From::from;
```

Use `try_into_policy` to check a tighter bound.

```compile_fail
use kithara_sample::{Bounded, RatioBound, Sample};
let _: fn(Sample<f32>) -> Sample<f32, Bounded<RatioBound<1>>> = From::from;
```

Use caller-owned TPDF only for an intentional reduction to signed PCM16.
Each output consumes two draws. Keep one state across block boundaries.

```rust
use kithara_sample::TpdfDither;
let mut state = TpdfDither::new(0);
let codes: Vec<_> = (0..8).map(|_| state.quantize(0.25 / 32768.0)).collect();
assert_eq!(codes, [1, -1, 0, 0, 0, 0, 0, 0]);
```
