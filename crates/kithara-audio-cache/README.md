<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

[![crates.io](https://img.shields.io/crates/v/kithara-audio-cache.svg)](https://crates.io/crates/kithara-audio-cache)
[![docs.rs](https://docs.rs/kithara-audio-cache/badge.svg)](https://docs.rs/kithara-audio-cache)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-audio-cache

Budgeted immutable audio pages with borrowed realtime views. Off-RT owners materialize PCM into pooled pages and pin windows that callbacks read without allocation.

## Usage

```rust
use std::num::NonZeroU32;
use kithara_audio_cache::{AudioCache, AudioCacheConfig, TrackScope};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_platform::CancelScope;
use kithara_signal::AudioSpec;
#[derive(Pool)]
struct Pools { bytes: PoolSlot<u8>, graph: PoolSlot<f32> }
let scope = CancelScope::new(None);
let (b, g) = (PoolConfig::builder().max_buffers(32).build(), PoolConfig::builder().max_buffers(8).build());
let pools = Pools::builder(OverallBudget(128)).bytes(b).graph(g).build()?;
let mut cache = AudioCache::try_new::<f32>(AudioCacheConfig::new(128, 8), pools, &scope.token())?;
let key = cache.key(TrackScope::new(1), AudioSpec::mono(NonZeroU32::new(48_000).expect("rate")))?;
let audio = cache.materialize(&key, 8, &mut |f, _| Ok(f32::from(u16::try_from(f).unwrap_or(0))))?;
assert_eq!(audio.reader().read_rt(0, 0, &mut [0.; 8])?.frames, 8);
# Ok::<(), Box<dyn std::error::Error>>(())
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-audio-cache).
