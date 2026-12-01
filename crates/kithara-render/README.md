<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-render.svg)](https://crates.io/crates/kithara-render)
[![docs.rs](https://docs.rs/kithara-render/badge.svg)](https://docs.rs/kithara-render)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-render

The render stages of Kithara playback. On the producer side a decoded audio
source passes through its Warp renderer, one render quantum at a time, before
the result enters the play output ring. On the audio thread a deck mixes its
tracks, then runs EQ, FX units and the prepared Filter before its output fader.
Command batches and prepared parameter programmes execute on session frames;
manual parameter changes revoke only their addressed programme. Enable `mock`
to drive a deck's audio-thread end from a test in place of a `DeckMixer`.

## Usage

```rust
use std::num::NonZeroU32;

use firewheel::{
    StreamInfo, clock::InstantSamples,
    dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
    log::{RealtimeLoggerConfig, realtime_logger},
    mask::{ConnectedMask, ConstantMask, SilenceMask},
    node::{
        AudioNode, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig, NUM_SCRATCH_BUFFERS,
        NodeID, ProcBuffers, ProcExtra, ProcInfo, ProcStore, StreamStatus,
    },
};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_command::{ChannelConfig, LevelInbox, ScopeId, ScopedConfig, ScopedInbox, scoped_channel};
use kithara_platform::time::Duration;
use kithara_render::{
    OfflineDeckError, PlayerNode,
    bridge::{DeckProtocol, SessionInbox},
    rt::{DeckMixerConfig, MixerInputs, StreamShape},
};
use kithara_signal::SessionFrame;

#[derive(Pool)]
struct RenderPools {
    samples: PoolSlot<f32>,
}

struct DeckInbox(ScopedInbox<DeckProtocol, DeckProtocol>);
impl SessionInbox for DeckInbox {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> { self.0.scope(id) }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rate = NonZeroU32::new(48_000).expect("non-zero rate");
    let block = NonZeroU32::new(128).expect("non-zero block");
    let pools = RenderPools::builder(OverallBudget(16 * 1024 * 1024)).samples(PoolConfig::builder().max_buffers(32).build()).build()?;
    let cfg = DeckMixerConfig::default();
    let (mut sender, inbox) = scoped_channel(ScopedConfig::builder().scope(ChannelConfig::builder().targets(cfg.slots().get()).build()).build());
    let (mut ends, inputs) = MixerInputs::new(sender.open(cfg.slots().get())?, cfg);
    let (node, mut offline) = PlayerNode::<RenderPools, DeckInbox>::offline(inputs, pools);
    node.prepare_stream(StreamShape::new(block, rate)).map_err(|e| format!("{e:?}"))?;
    let stream = StreamInfo { sample_rate: rate, max_block_frames: block, ..StreamInfo::default() };
    let mut proc = node.construct_processor(&EmptyConfig, ConstructProcessorContext::new(NodeID::DANGLING, &stream, &mut None)).map_err(|e| format!("{e:?}"))?;
    let (logger, _) = realtime_logger(RealtimeLoggerConfig::default());
    let mut store = ProcStore::with_capacity(1);
    assert!(store.insert(DeckInbox(inbox)).is_ok());

    let prepared = offline.prepare(store.try_get_mut::<DeckInbox>().expect("inbox"), SessionFrame::new(0), 128, rate)?;
    offline.begin_render(prepared)?;
    assert!(matches!(offline.end_render(), Err(OfflineDeckError::MissingMixer)));
    let (mut left, mut right) = ([1.0_f32; 128], [1.0_f32; 128]);
    let mut extra = ProcExtra { logger, store, scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(128), declick_values: DeclickValues::new(block) };
    let info = ProcInfo {
        frames: prepared, sample_rate: rate, in_silence_mask: SilenceMask::default(), out_silence_mask: SilenceMask::default(),
        in_constant_mask: ConstantMask::default(), out_constant_mask: ConstantMask::default(), in_connected_mask: ConnectedMask::default(),
        out_connected_mask: ConnectedMask::default(), total_cpu_seconds_recip: 1.0, process_to_playback_delay: None, did_just_unbypass: false,
        last_marker_instant: InstantSamples(0), sample_rate_recip: f64::from(rate.get()).recip(), clock_samples: InstantSamples(0),
        duration_since_stream_start: Duration::ZERO, stream_status: StreamStatus::empty(), dropped_frames: 0,
    };
    proc.process(&info, ProcBuffers { inputs: &[], outputs: &mut [&mut left[..], &mut right[..]] }, &mut extra);
    offline.end_render()?;
    assert!(left.iter().chain(&right).all(|s| s.abs() <= f32::EPSILON));
    assert_eq!(ends.snapshot.read().slots.len(), cfg.slots().get());
    Ok(())
}
```

## Key Types

<table>

<tr><th>Type</th><th>Role</th></tr>

<tr><td><code>WarpSource</code></td><td>Steps a decoded source through Warp, keeps staged input across seeks and drains, and reports where a lane entering its plan starts decoding</td></tr>

<tr><td><code>rt::DeckMixer</code></td><td>The deck on the audio thread: takes its command batches at their frames and mixes its tracks, crossfades and declicks between them</td></tr>

<tr><td><code>PlayerNode</code></td><td>The Firewheel node that hosts a deck in the output graph</td></tr>

<tr><td><code>OpenedPcm</code></td><td>The worker's off-RT load result: a PCM receiver, initial track metadata and ABR control</td></tr>

<tr><td><code>rt::track::PlayerResource</code></td><td>Owns the PCM receiver and the deck slot's consumption cursor</td></tr>

<tr><td><code>bridge</code></td><td>The deck's channels, protocol, playback atomics, metrics and EQ control plane shared with the control side</td></tr>

<tr><td><code>CrossfadeSettings</code></td><td>The gain envelope of a crossfade between two tracks</td></tr>

</table>

## Features

| Feature | Effect |
| --- | --- |
| `stretch-signalsmith` | Signalsmith time-stretch backend in the Warp renderer |
| `stretch-bungee` | Bungee time-stretch backend in the Warp renderer |
| `stretch-glide` | Glide time-stretch backend in the Warp renderer |
| `mock` | `mock` module driving a deck's audio-thread end from tests |

## Integration

`kithara-play` builds one `WarpSource` per loaded track on its worker and
steps it from the decoder node. It retains metadata and ABR from `OpenedPcm`
off RT and transfers only the boxed receiver to its deck. The deck initializes
the consumption cursor in its preallocated slot and returns the receiver with
any held packet for destruction off RT.
`PlayWorker::load` takes source/decoder `AudioConfig` and producer `TrackConfig`
as separate inputs; buffer and Warp geometry require no source configuration.
`kithara-host` places each deck's `PlayerNode` in the output graph.
The crate depends on the engine layer (`kithara-audio`, `kithara-effects`,
`kithara-warp`, `kithara-output`) and on nothing in the player.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-render) for detailed contracts, invariants, and internals.
