<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-sampler.svg)](https://crates.io/crates/kithara-sampler)
[![docs.rs](https://docs.rs/kithara-sampler/badge.svg)](https://docs.rs/kithara-sampler)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-sampler

Shared PCM and DFD voices with exact `SessionFrame` commands.

## Usage

```rust
use std::num::{NonZeroU32, NonZeroUsize};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_platform::sync::Arc;
use kithara_sampler::{Clip, Sampler, SamplerConfig, SlotConfig, SlotId, Start};
use kithara_signal::{AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame};
#[derive(Pool)]
struct Pools { samples: PoolSlot<f32> }
let pools = Pools::builder(OverallBudget(1 << 20)).samples(PoolConfig::builder().max_buffers(8).build()).build().expect("pool region");
let rate = NonZeroU32::new(48_000).expect("rate");
let mut pcm = PlanarBuffer::new(&pools, AudioSpec::mono(rate), FrameCount::new(4)).expect("pcm");
pcm.channel_mut(0).expect("mono").copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
let clip = Clip::try_new(Arc::new(pcm)).expect("valid clip");
let slot = SlotConfig::new(clip.slice(1..3).expect("slice"));
let config = SamplerConfig::builder().voices(NonZeroUsize::MIN).initial_slots(vec![Some(slot)]).build();
let mut engine = Sampler::new(config).expect("sampler setup");
engine.control_mut().trigger_next(Start::new(SlotId(0))).expect("start");
let block = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(4), rate, SessionEpoch::new(0), None).expect("block");
let mut out = [0.0_f32; 4];
engine.render(&block, &mut [out.as_mut_slice()]).expect("render");
assert_eq!(out, [2.0, 3.0, 0.0, 0.0]);
```

### Bounded horizon

The caller owns scheduling and refills from applied `OutputContext`.
Timed work must be in `[applied.end, applied.end + horizon)`. Late frames or epoch changes are refused.
Missed refills keep voices running without replaying commands.

`When::Next` runs before timed work in the next nonempty block's epoch.
Equal-frame batches keep submission order. Batches apply atomically or return their resources.

Use `batch().start(...)` to mint a handle for later commands in the same batch.
Use `submit_next()` for immediate work and `submit_at(&applied, frame)` for timed work.
To revise work, call `cancel(seq)` before submitting its replacement.
Cancellation marks pending work stale and cannot undo applied work or cancellation.

Use `receipt.started(id)` to retain the registration and epoch of an applied start.
Pass that identity to `batch.start_replacing(start, previous)`.
The attack needs a free voice before the named voice can enter release.
An ended voice appears in `receipt.skipped_releases()`. Strict release rejects stale handles.
Other voices on the same slot continue.

Slice `2..6` from PCM `[1,2,3,4,5,6,7,8]` at frame 2 gives `[0,0,3,4,5,6]`.
Stopping at frame 4 gives `[0,0,3,4,0,0]`. Reverse gives `[0,0,6,5,4,3]`.

## Key Types

| Type | Role |
| --- | --- |
| `Clip` / `Slice` | Shared PCM and zero-copy region |
| `DfdSlice` / `DfdTail` | DFD heads and receiver |
| `SampleBacking` | Backing type |
| `SamplerControl` / `SamplerRender` | Control and RT mixer |
| `Adsr` / `VoiceFilter` / `Lfo` / `ModRoute` | Voice DSP |

## Features

- Prepared PCM needs no features.
- `stream` enables audio readers. The caller selects decoder, HTTP and TLS backends.
- `dfd` adds worker receivers to `stream`.

## Integration

Use `Sampler::split` to move only the render half to the callback.
Use `mix_into` for additive output and `render` to clear the block first.
`set_slot` preserves live voices when the backing and range stay the same.
`bind` and `unbind` stop voices on the target slot.

Drain `SamplerControl::receipts` off-RT to recover batch credits.
Batches hold at most `slots + voices + dfd_streams` commands. Capacity refusals never steal voices.
Call `reclaim_dfd` before or after receipts. It keeps unread outcomes. Call `DfdDispatcher::release` for each lane, and retry returned lanes.

Unbuffered entries support forward playback and loops within one resident head.
They refuse reverse, scrub and zero rate. Missing tail frames emit silence as the cursor advances.

`DronePad` uses `SpectralSustain` at zero rate. Use `Sampler::with_drones(config, capacity, &pools)` for spectral voices.
`Sampler::new` allocates no spectral buffers. Set `max_channels` to 1 through 8 (default 2).

Each channel uses a 256-frame FFT with a 128-frame hop.
Scrub updates the cursor at the target frame. The next hop reads the new window and keeps overlap history.
A 64-frame equal-power fade retains the slot until fade-out ends.

### Shared DFD slices

Call `DfdLoad::open_many` off-RT with one reader and a resident frame budget.
Set each start in source time and each loop span in slice frames.
The loader counts overlapping attack and loop frames once and skips gaps.
The returned `DfdClip` holds a `DfdSlice` per request in input order.
Call `step` for nonblocking progress or await `finish()`. Bind each slice to its own slot.

Both head accessors return `Slice` views. Use `region()` to index the shared clip.
For each streamed voice, open a separate receiver on the same asset.
Packet offsets use source frames. The first tail frame follows the attack at
`source_start() + attack_head().region().len()`.

### Session attachment

Prepare resident slots at the output rate and transfer the fresh `Sampler`
to `kithara_host::Host::insert_sampler`. Host owns the render half until
scope retirement. Its `HostedSampler` accepts voice batches against the
session clock. The bank stays fixed for the registration. Prepare a new
bank off the callback after an incompatible rate change.
