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
use kithara_command::When;
use kithara_platform::sync::Arc;
use kithara_sampler::{Clip, Command, SamplerConfig, SlotId, Start, sampler};
use kithara_signal::{AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame};
#[derive(Pool)]
struct Pools { samples: PoolSlot<f32> }
let pools = Pools::builder(OverallBudget(1 << 20)).samples(PoolConfig::builder().max_buffers(8).build()).build().expect("pool region");
let rate = NonZeroU32::new(48_000).expect("rate");
let mut pcm = PlanarBuffer::new(&pools, AudioSpec::mono(rate), FrameCount::new(4)).expect("pcm");
pcm.channel_mut(0).expect("mono").copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
let clip = Clip::try_new(Arc::new(pcm)).expect("valid clip");
let (mut control, mut engine) = sampler(SamplerConfig::builder().voices(NonZeroUsize::MIN).build(), &pools).expect("sampler setup");
let applied = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(0), rate, SessionEpoch::new(0), None).expect("ctx");
let (voice, slice) = (control.voice().expect("generation"), clip.slice(1..3).expect("slice"));
control.submit(&applied, When::Next, vec![Command::Bind { slot: SlotId(0), backing: Some(slice.into()) }, Command::Start(Start::new(voice, SlotId(0)))]).expect("submit");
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

Submit starts once in generation order. Execution times can differ.
To revise work, submit `Cancel(seq)` alone with `When::Next`, then its replacement.
Cancellation marks pending work stale and cannot undo applied work or cancellation.

Slice `2..6` from PCM `[1,2,3,4,5,6,7,8]` at frame 2 gives `[0,0,3,4,5,6]`.
Stopping at frame 4 gives `[0,0,3,4,0,0]`. Reverse gives `[0,0,6,5,4,3]`.

## Key Types

| Type | Role |
| --- | --- |
| `Clip` / `Slice` | Shared PCM and zero-copy region |
| `DfdSlice` / `DfdTail` | DFD heads and receiver |
| `SampleBacking` | Backing type |
| `Control` / `Sampler` | Control and RT mixer |
| `Adsr` / `VoiceFilter` / `Lfo` / `ModRoute` | Voice DSP |

## Features

- Disable defaults for prepared PCM.
- `stream` enables loading with Symphonia, Reqwest and Rustls.
- `dfd` (default) adds worker receivers to `stream`.

## Integration

Drain `Control::receipts` off-RT to recover batch credits.
Batches hold at most `slots + voices + dfd_streams` commands. Capacity refusals never steal voices.
Then drain `reclaim_dfd`, call `DfdDispatcher::release` for each lane, and retry returned lanes.

Unbuffered entries support forward playback and loops within one resident head.
They refuse reverse, scrub and zero rate. Missing tail frames emit silence as the cursor advances.
`DronePad` sustains resident PCM at zero rate with the shared `SpectralSustain` kernel.
Configure `max_drone_voices` before construction. Zero capacity builds no FFT plans or spectral buffers.
Each slot uses a 256-frame FFT, a 128-frame hop, and separate channel state.
Scrub commands update the cursor at their target frame. The next spectral hop reads the new window and preserves overlap history.
Rate transitions use a 64-frame equal-power fade. Fade-outs retain their spectral slot until the fade completes.
Sampler construction takes the caller's `PoolRegion` off-RT and returns `SamplerError` if spectral setup or pooled allocation fails.
