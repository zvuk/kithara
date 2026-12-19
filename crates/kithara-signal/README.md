<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-signal.svg)](https://crates.io/crates/kithara-signal)
[![docs.rs](https://docs.rs/kithara-signal/badge.svg)](https://docs.rs/kithara-signal)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-signal

Value types for decoded audio, shared by decoders, playback, and analysis.
Covers format (`AudioSpec`, `ChannelLayout`), chunks and timelines, frame and
sample units, sample/time conversion, frame-range coverage, and the session
output axis. `SourceSpan` keeps the exact source-to-output mapping through
nested slices. No I/O, no threads, no DSP dependency, and no backend features.
`kithara-dsp` gives layout conversion operations over these types.

`Chunk<T, P>`, `Planar<T, P>`, `PlanarRef<T, P>`, and `Interleaved<T, P>`
keep the PCM representation and policy. Typed owners use pooled `Sample<T, P>`
carriers. Front trims retain active ranges. New silent regions use the
representation equilibrium. Borrowed ranges do not scan samples or allocate.
`AudioChunk`, `PlanarBuffer`, and `InterleavedView` keep raw float callers available.
Storage types do not select accumulator or filter precision.

## Usage

```rust
use std::{num::NonZeroU32, time::Duration};

use kithara_signal::AudioSpec;

let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("non-zero rate"));
assert_eq!(spec.channel_count().expect("non-zero channels").get(), 2);
assert_eq!(spec.duration_for(48_000).expect("valid rate"), Duration::from_secs(1));
```

Positioned layouts iterate speakers in front-left, front-right, front-center,
LFE, back-left, back-right, side-left, side-right PCM order. Mono is front-center;
stereo is front-left/front-right. `ChannelLayout::unspecified(count)` retains
geometry without claiming roles and compares unequal to a positioned layout.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-signal) for the ownership contract.
