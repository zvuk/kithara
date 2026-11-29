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

```rust,no_run
use kithara_render::WarpSource;

# fn build_stage<T, S>(
#     source: T,
#     renderer: kithara_warp::WarpRenderer<S>,
#     spec: kithara_signal::AudioSpec,
#     pools: kithara_bufpool::PoolRegion<S>,
#     lane: kithara_render::LaneSetup,
# ) -> WarpSource<T, S>
# where
#     T: kithara_audio::AudioSource<Chunk = kithara_signal::AudioChunk>,
#     S: kithara_bufpool::HasPool<f32>,
# {
let stage = WarpSource::new(source, renderer, spec, pools, lane);
// `stage` is itself an `AudioSource`: the play worker steps it like any
// decoded source and writes what it produces into the output ring.
# stage
# }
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
