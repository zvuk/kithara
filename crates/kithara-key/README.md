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
use std::num::NonZeroUsize;

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_key::{KeyEstimator, Mode, MusicalKey, PitchClass};

#[derive(Pool)]
struct KeyPools {
    samples: PoolSlot<f32>,
}

# /// Two seconds of a C major triad with four partials per note, stereo.
# fn c_major_chord(sample_rate: u32, frames: u64) -> Vec<f32> {
#     let frames = usize::try_from(frames).expect("fits usize");
#     let mut interleaved = Vec::with_capacity(frames * 2);
#     for frame in 0..frames {
#         let t = frame as f32 / sample_rate as f32;
#         let sample = [60_i32, 64, 67].iter().fold(0.0_f32, |acc, &midi| {
#             let freq = 440.0 * 2.0_f32.powf((midi - 69) as f32 / 12.0);
#             acc + [1.0_f32, 0.5, 0.33, 0.25].iter().enumerate().fold(0.0, |s, (idx, &amp)| {
#                 s + amp * (std::f32::consts::TAU * freq * (idx as f32 + 1.0) * t).sin()
#             })
#         }) * 0.1;
#         interleaved.extend([sample, sample]);
#     }
#     interleaved
# }
let pools = KeyPools::builder(OverallBudget(16 * 1024 * 1024))
    .samples(PoolConfig::builder().max_buffers(32).build())
    .build()
    .expect("pool fits");
let (sample_rate, total_frames) = (44_100, 88_200_u64);
let channels = NonZeroUsize::new(2).expect("stereo");
let interleaved = c_major_chord(sample_rate, total_frames);

let mut estimator = KeyEstimator::new(sample_rate, &pools).expect("valid sample rate");
estimator.push(&pools, &interleaved, channels, 0).expect("valid audio");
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

- `MusicalKey` - one of the 24 keys, a tonic and a mode, with semitone transposition,
  Open Key notation (`1d`..`12d`, `1m`..`12m`) and Camelot notation
  (`1B`..`12B`, `1A`..`12A`). `Display` writes names such as `C major`,
  `F# major` and `A minor`. `from_camelot` and `from_open_key` parse exact,
  case-sensitive codes and return `KeyParseError` for invalid input. These
  conversions need no `dsp` feature.
- `KeyEstimate` - a key and its strength, as the estimator reports it.
- `RawKey` - a key document as received. `MusicalKey` reads and writes JSON
  only through it, and a document of another schema version or with a tonic
  past `11` is refused with `KeyDocumentError`. The tonic counts semitones
  above C, so `9` is A, and the mode is `major` or `minor`:

```json
{ "schema_version": 1, "tonic": 9, "mode": "minor" }
```

```rust
use kithara_key::MusicalKey;

let key = MusicalKey::from_camelot("8A")?;
assert_eq!(key.open_key(), "1m");
assert_eq!(key.to_string(), "A minor");
assert_eq!(MusicalKey::from_open_key("1m")?, key);
assert!(MusicalKey::from_camelot("13B").is_err());
# Ok::<(), kithara_key::KeyParseError>(())
```

Run the notation example with a notation selector and a label, without the DSP
feature:

```sh
cargo run -p kithara-key --no-default-features --example notations -- camelot 8A
cargo run -p kithara-key --no-default-features --example notations -- open-key 1m
```

Both print `A minor: Camelot 8A, Open Key 1m`. Invalid labels, unknown selectors
and missing or extra arguments produce an error and a nonzero exit status.

## Features

| Feature | Builds |
|---|---|
| (none) | `MusicalKey`, `KeyEstimate` and the key document |
| `dsp` | `KeyEstimator` and `KeyResume`, on `kithara-dsp` |

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-key) for the ownership contract.
