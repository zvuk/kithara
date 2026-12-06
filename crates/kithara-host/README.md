<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-host.svg)](https://crates.io/crates/kithara-host)
[![docs.rs](https://docs.rs/kithara-host/badge.svg)](https://docs.rs/kithara-host)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-host

The output session. A `Host` owns the audio device (or an offline renderer),
the shared output graph that mixes every deck, the session transport, and the
master limiter.

## Usage

`crossfader_gain` evaluates the equal-power deck gain law without opening an
audio device:

```rust
use kithara_host::{CrossfaderBus, crossfader_gain};

assert!((crossfader_gain(CrossfaderBus::A, 0.0).expect("valid") - 1.0).abs() < 1e-6);
assert!((crossfader_gain(CrossfaderBus::B, 1.0).expect("valid") - 1.0).abs() < 1e-6);
assert!(crossfader_gain(CrossfaderBus::A, 1.5).is_err());
```

`Host::new` opens a live audio output session, so the full session setup below
is marked `no_run`:

```rust,no_run
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_host::{Host, HostConfig};
use kithara_queue::{Queue, QueueConfig};

fn start_session<S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static>(
    pools: PoolRegion<S>,
    queue_config: QueueConfig<S>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut host = Host::new(HostConfig::builder(pools).build())?;
    let deck = host.insert(Queue::new(queue_config))?;
    deck.play();
    host.remove(&deck)?;
    Ok(())
}
```

`insert` takes ownership of a fully built player or queue and returns a
`HostOwned` control handle. The audio device opens when the first deck plays.

A limiter lookahead of `L` frames delays the whole output, metronome included:
the first `L` output frames are silent pre-roll.

## Key Types

- `Host` — the session; `insert`, `remove`, settings, subscriptions.
- `HostConfig` — realtime (device) or, with the `offline` feature, offline
  session: block size, deck limits, limiter, starting settings.
- `HostOwned` — control handle of an inserted deck.
- `HostSettings` — sample rate, session tempo, metronome, and ducking; they
  change while the session runs.

## Features

- `offline` — render a fixed range of frames without an audio device
  (`kithara_output::OfflineRenderer`).
- `backend-cpal` — native device output through CPAL. Null realtime and offline
  output do not require it; native Device output reports an error without it.

## Integration

Players come from `kithara-play` and `kithara-queue`; `kithara-link` decorates
the Host to keep decks on one tempo. All decks share the Host's buffer-pool
schema.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-host) for detailed contracts, invariants, and internals.
