<div align="center">
<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">
</div>
<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-sampler.svg)](https://crates.io/crates/kithara-sampler)
[![docs.rs](https://docs.rs/kithara-sampler/badge.svg)](https://docs.rs/kithara-sampler)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-sampler

Bounded polyphonic sampler voices over shared resident PCM and DFD (`PlayWorker` / `PcmReceiver`) tails, triggered at exact `SessionFrame` boundaries without an internal musical timeline.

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
let (mut control, mut engine) = sampler(SamplerConfig::builder().voices(NonZeroUsize::MIN).build());
let applied = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(0), rate, SessionEpoch::new(0), None).expect("ctx");
let (voice, slice) = (control.voice().expect("generation"), clip.slice(1..3).expect("slice"));
control.submit(&applied, When::Next, vec![Command::Bind { slot: SlotId(0), backing: Some(slice.into()) }, Command::Start(Start::new(voice, SlotId(0)))]).expect("submit");
let block = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(4), rate, SessionEpoch::new(0), None).expect("block");
let mut out = [0.0_f32; 4];
engine.render(&block, &mut [out.as_mut_slice()]).expect("render");
assert_eq!(out, [2.0, 3.0, 0.0, 0.0]);
```

## Bounded horizon

The caller owns the schedule. Refill from each applied `OutputContext`.
Submit timed work in `[applied.end, applied.end + horizon)`.
The control inserts an epoch check in each timed batch.
The mixer rejects late work and refuses a different epoch at execution.
A missed refill leaves active voices running. The sampler never repeats commands.

`When::Next` runs in the next nonempty block's epoch, before timed work.
Equal-frame commands run in submission order. A batch applies in full or returns its resources.
Submit starts once in generation order. Execution times can differ.
To revise pending work, submit `Cancel(seq)` alone with `When::Next`, then submit the revision.
Cancellation marks the pending batch stale. It cannot undo applied work or another cancellation.

With mono PCM `[1,2,3,4,5,6,7,8]`, the slice `2..6` at frame 2 gives `[0,0,3,4,5,6]`.
A stop at frame 4 gives `[0,0,3,4,0,0]`. Reverse playback gives `[0,0,6,5,4,3]`.

## Key Types

| Type | Role |
| --- | --- |
| `Clip` / `Slice` | Shared immutable `PlanarBuffer` and zero-copy `start..end` region |
| `DfdSlice` / `DfdTail` | Resident attack + loop heads paired with a `PlayWorker` / `PcmReceiver` tail |
| `SampleBacking` | Unified RT backing seam (`Resident` and `Dfd`) |
| `Control` / `Sampler` | Bounded-horizon command sender/reclaimer and zero-alloc RT mixer |
| `Adsr` / `VoiceFilter` / `Lfo` / `ModRoute` | Per-voice envelope, SVF/biquad filter, LFO, and bounded modulation |

## Features

- Disable defaults for prepared PCM.
- `stream` enables off-RT loading with Symphonia, Reqwest and Rustls.
- `dfd` (default) adds worker receivers to `stream`.

## Integration

External callers and deck slots must drain `Control::receipts` off the audio thread to recover batch credits.
Each batch holds at most `slots + voices + dfd_streams` commands. Full capacity refuses work without stealing voices.
Drain `reclaim_dfd` after receipts. Pass each lane to `DfdDispatcher::release` and retry returned lanes.

Unbuffered entries support forward playback and loops inside one resident head.
They refuse reverse, scrub and zero rate. Missing tail frames contribute silence while the cursor advances.
At zero rate, `DronePad` currently sustains resident PCM with two overlapping windowed grains.
