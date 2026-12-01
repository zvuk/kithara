<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-key.svg)](https://crates.io/crates/kithara-key)
[![docs.rs](https://docs.rs/kithara-key/badge.svg)](https://docs.rs/kithara-key)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-key

Estimates one global musical key, a tonic and a mode, from decoded PCM. The
estimator folds each frame of the source to a pitch-class profile, sums the
profiles over an absolute frame grid and correlates the sum with the 24 key
profiles, so ranges may arrive in any order, with gaps or twice. Its state
round-trips through versioned bytes, and a restored estimator continues where
it stopped.

## Usage

```rust
use std::{f32::consts::TAU, num::NonZeroUsize};

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_key::{KeyEstimator, Mode, MusicalKey, PitchClass};

#[derive(Pool)]
struct KeyPools {
    samples: PoolSlot<f32>,
}

let pools = KeyPools::builder(OverallBudget(16 * 1024 * 1024))
    .samples(PoolConfig::builder().max_buffers(32).build())
    .build()
    .expect("pool fits");
let sample_rate = 44_100;
let channels = NonZeroUsize::new(2).expect("stereo");
let total_frames = 88_200_u64;
let notes = [60_i32, 64, 67];
let partials = [1.0_f32, 0.5, 0.33, 0.25];
let mut interleaved = Vec::with_capacity(usize::try_from(total_frames).expect("fits usize") * channels.get());
for frame in 0..usize::try_from(total_frames).expect("fits usize") {
    let t = frame as f32 / sample_rate as f32;
    let sample = notes.iter().fold(0.0_f32, |acc, &midi| {
        let freq = 440.0 * 2.0_f32.powf((midi - 69) as f32 / 12.0);
        let note_sum = partials.iter().enumerate().fold(0.0_f32, |s, (idx, &amp)| {
            s + amp * (TAU * freq * (idx as f32 + 1.0) * t).sin()
        });
        acc + note_sum
    }) * 0.1;
    interleaved.extend([sample, sample]);
}
let first_frame = 0_u64;

let mut estimator = KeyEstimator::new(sample_rate, &pools).expect("valid sample rate");
estimator.push(&pools, &interleaved, channels, first_frame).expect("valid audio");
estimator.set_end(total_frames).expect("valid end frame");
let estimate = estimator.estimate().expect("tonal chord yields a key estimate");
assert_eq!(
    estimate.key(),
    MusicalKey {
        tonic: PitchClass::C,
        mode: Mode::Major,
    }
);
```

## Key Types

- `MusicalKey` - one of the 24 keys, a tonic and a mode, with semitone transposition and Open Key notation (`1d`..`12d`, `1m`..`12m`).
- `KeyEstimate` - a key and its strength, as the estimator reports it.
- `RawKey` - a key document as received. `MusicalKey` reads and writes JSON
  only through it, and a document of another schema version or with a tonic
  past `11` is refused with `KeyDocumentError`. The tonic counts semitones
  above C, so `9` is A, and the mode is `major` or `minor`:

```json
{ "schema_version": 1, "tonic": 9, "mode": "minor" }
```

## Features

| Feature | Builds |
|---|---|
| (none) | `MusicalKey`, `KeyEstimate` and the key document |
| `dsp` | `KeyEstimator` and `KeyResume`, on `kithara-dsp` |

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-key) for the ownership contract.
