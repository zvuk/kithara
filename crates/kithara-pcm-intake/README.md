<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-pcm-intake.svg)](https://crates.io/crates/kithara-pcm-intake)
[![docs.rs](https://docs.rs/kithara-pcm-intake/badge.svg)](https://docs.rs/kithara-pcm-intake)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-pcm-intake

Bounded stereo PCM intake shared by live outputs. A format ring carries deferred spec boundaries, and `LiveIntakeControl` gates RT writes without blocking the caller.

## Usage

```rust
use std::num::NonZeroU32;

use kithara_pcm_intake::{FormatChange, LiveIntakeControl, ReconfigurePolicy, STEREO_CHANNELS};
use kithara_signal::AudioSpec;
use ringbuf::{HeapRb, traits::Split};

let control = LiveIntakeControl::new();
let (mut formats, _consumer) = HeapRb::<FormatChange>::new(2).split();
let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("sample rate"));
let change = FormatChange { spec, frame: 0 };
assert!(control.reconfigure(&mut formats, change, ReconfigurePolicy::Finish));
assert_eq!(STEREO_CHANNELS, 2);
```

## Key Types

| Type | Role |
| --- | --- |
| `FormatChange` | Deferred spec boundary and the frame it takes effect |
| `FormatQueue` | Peekable consumer of format boundaries beside a PCM ring |
| `ReconfigurePolicy` | Overflow handling when the format ring rejects a push |
| `LiveIntakeControl` | Shared RT flags for accepting, finish, and the write latch |
| `WriteGuard` | Clears the write latch when the producer leaves the write path |

## Features

None.

## Integration

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-pcm-intake) for lifecycle invariants.
