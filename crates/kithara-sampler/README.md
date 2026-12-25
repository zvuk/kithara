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
let pools = Pools::builder(OverallBudget(1 << 20)).samples(PoolConfig::builder().max_buffers(4).build()).build().expect("pool region");
let rate = NonZeroU32::new(48_000).expect("rate");
let mut pcm = PlanarBuffer::new(&pools, AudioSpec::mono(rate), FrameCount::new(4)).expect("pcm");
pcm.channel_mut(0).expect("mono").copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
let clip = Clip::try_new(Arc::new(pcm)).expect("valid clip");
let (mut control, mut engine) = sampler(SamplerConfig::builder().voices(NonZeroUsize::MIN).build());
let applied = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(0), rate, SessionEpoch::new(0), None).expect("ctx");
let (voice, slice) = (control.voice(), clip.slice(1..3).expect("slice"));
control.submit(&applied, When::Next, vec![Command::Bind { slot: SlotId(0), backing: Some(slice.into()) }, Command::Start(Start::new(voice, SlotId(0)))]).expect("submit");
let block = OutputContext::new(SessionFrame::new(0)..SessionFrame::new(4), rate, SessionEpoch::new(0), None).expect("block");
let mut out = [0.0_f32; 4];
engine.render(&block, &mut [out.as_mut_slice()]).expect("render");
assert_eq!(out, [2.0, 3.0, 0.0, 0.0]);
```

Model A bounded horizon: atomic batches apply at exact `SessionFrame` (`applied.end <= frame < applied.end + horizon`), `When::Next` runs before timed batches, equal-frame batches preserve send order, `Command::Cancel` marks `Rejection::Stale`, epoch changes refuse pending timed batches with `Refusal::Epoch`, exhausted capacities refuse without stealing, and `Sampler::render` performs zero heap allocation, blocking, IO, or drops (traces A1..A8 and B1..B15 verify mono [1..=8] at 48 kHz).

## Key Types

| Type | Role |
| --- | --- |
| `Clip` / `Slice` | Shared immutable `PlanarBuffer` and zero-copy `start..end` region |
| `DfdSlice` / `DfdTail` | Resident attack + loop heads paired with a `PlayWorker` / `PcmReceiver` tail |
| `SampleBacking` | Unified RT backing seam (`Resident` and `Dfd`) |
| `Control` / `Sampler` | Bounded-horizon command sender/reclaimer and zero-alloc RT mixer |
| `Adsr` / `VoiceFilter` / `Lfo` / `ModRoute` | Per-voice envelope, SVF/biquad filter, LFO, and bounded modulation |

## Features

- `stream` (default): off-RT `Load` and `DfdLoad` over `kithara-audio`.
- `dfd` (default): `DfdTail` and `DfdDispatcher` over `kithara-render`.

## Integration

External callers (LSQ) and in-process deck slots own musical schedules and refill the horizon from applied `OutputContext` snapshots.
