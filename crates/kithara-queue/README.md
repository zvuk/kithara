<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-queue.svg)](https://crates.io/crates/kithara-queue)
[![docs.rs](https://docs.rs/kithara-queue/badge.svg)](https://docs.rs/kithara-queue)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-queue

A playlist deck in the style of `AVQueuePlayer`. A `Queue` drives a
`kithara-play` player and preloads upcoming tracks in the background. It
supports ordered or shuffled playback, repeat, and crossfades between tracks.

## Usage

`Host::new` opens a live audio output device and loads remote track URLs, so
this end-to-end snippet is marked `no_run`:

```rust,no_run
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_host::{Host, HostConfig};
use kithara_play::{PlayWorker, PlayWorkerConfig, ResourcePrep};
use kithara_queue::{Queue, QueueConfig, Transition};

#[derive(Pool)]
pub struct AppPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

let pool = || PoolConfig::builder().max_buffers(128).build();
let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024))
    .bytes(pool())
    .samples(pool())
    .build()
    .expect("pool fits");
let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());

let mut host = Host::new(HostConfig::builder(pools).build()).expect("host opens");
let queue = host
    .insert(Queue::new(
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker).build())
            .build(),
    ))
    .expect("deck registered");
queue
    .set_tracks(["https://example.com/a.mp3", "https://example.com/b.m3u8"])
    .expect("valid track URLs");
let first = queue.tracks()[0].id;
queue.select(first, Transition::None).expect("first track selected");
queue.play();
```

`set_tracks` and `append` must run inside a tokio runtime. Without
`should_autoplay(true)` the queue waits for `select` before playing.
`append_at(source, position)` starts a track at a given position.

`replace_source(current_id, source)` prepares another source for the current
track, retaining its identity, metadata, position and play/pause state. The
accepted URL changes when the replacement enters the deck. Preparation failure
keeps the accepted resource. Replacements run in order, and one `QueueCommand::Seek`
can set the last replacement's entry. The shown track rejects `seek` until all replacements settle.
The queue refuses a cut if delivery, fades and minimum play time exceed 20 ms.

`next` starts the prepared automatic successor without waiting for track end.
An accepted manual target remains the cursor for later `next` calls.

`QueueControl::snapshot()` reads the shown track and the session frame together.
The track retains its source position, consumed mark and SYNC observation.
`requested_position` holds the seek preview used by `position_seconds()`.
`seek_command()` binds the seek to the shown item, receiver and segment.
`rate()` returns zero until the mixer confirms playback on the current segment.

`sync_default` sets the intent for later tracks. Each track starts without
confirmed synchronization. With SYNC off, manual speed controls remain active.

For an exact future output frame, use `post(QueueCommand::Next { transition, at: When::At(frame) })`, with `When` from `kithara-command`. The successor must
already be prepared. A late frame or unavailable successor is refused without
changing playback or an accepted transition. An accepted exact start never
shifts to a later frame. `next(transition)` keeps its untimed behavior.

The queue is the one reader of analysis documents. When a track's
`ResourceConfig` carries an `analysis` request, the queue reads it on add. The
read runs under a child of the queue's master cancel through the track's asset
store and downloader. No load or play waits for it, and loads or replays never
read it again.

`TrackEntry::analysis()` reports the state: not requested, loading, ready with
the analysis, or failed. Each change emits `QueueEvent::TrackAnalysisChanged`.
A failed read stays failed and does not affect playback. Removing the track
cancels its read. A replacement source with a new request cancels the old read,
drops its answer, and starts the new read. The same request keeps the current
state.

### Source assembly

Use `TrackSource::Opener` to supply a new lane for each load or replay.
The queue gives each load its own event bus and cancellation token.
The `sources` feature adds URL and file inputs, artifact reads, and prefetch.
The default and `stretch-*` profiles include `sources`.
For native contracts only, disable defaults and select `render-identity`,
`symphonia`, `client-reqwest`, and `tls-rustls`. The render stack requires
a decoder and an HTTP backend.

The [external consumer](tests/fixtures/external-consumer) exercises queue
dispatch, PCM admission and cancellation in a separate workspace.
Run `cargo test --manifest-path crates/kithara-queue/tests/fixtures/external-consumer/Cargo.toml`
from the repository root.

## Key Types

- `Queue` / `QueueConfig` - the deck and its builder: playback order, repeat,
  action at item end, crossfade, preload lead, concurrent loads.
- `QueueControl` - the handle `Host::insert` returns: add and remove tracks,
  `select`, `next`, `previous`, `seek`, `play`, `pause`, rate, volume.
- `TrackSource` - a URL, or a full `ResourceConfig` for headers, DRM keys, or
  format hints.
- `TrackId` - stable identity of a queue entry.
- `CrossfadeSettings` - duration, curve (linear or equal-power), and shape of
  a crossfade.
- `QueueEvent` - queue events, delivered on the same `EventBus` as player,
  audio, and network events.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-queue) for detailed contracts, invariants, and internals.
