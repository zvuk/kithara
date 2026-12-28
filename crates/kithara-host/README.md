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

- `Host` - the session; `insert`, `remove`, settings, subscriptions.
- `HostConfig` - realtime (device) or, with the `offline` feature, offline
  session: block size, deck limits, limiter, starting settings.
- `HostOwned` - control handle of an inserted deck.
- `HostSettings` - sample rate, session tempo, metronome, master volume, and
  ducking; they change while the session runs.

## Features

- `offline` - render a fixed range of frames without an audio device
  (`kithara_output::OfflineRenderer`).
- `backend-cpal` - native device output through CPAL. Null realtime and offline
  output do not require it; native Device output reports an error without it.

## Integration

Players come from `kithara-play` and `kithara-queue`; `kithara-link` decorates
the Host to keep decks on one tempo. All decks share the Host's buffer-pool
schema.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-host) for detailed contracts, invariants, and internals.

### Resident sampler

Prepare a stereo-capable `Sampler` with resident slots at the output rate.
Call `Host::insert_sampler` before minting voices and with no outstanding work.
The owner checks the negotiated rate after opening the stream.
`SamplerError::Geometry` gives the required rate for a new stereo bank.
Host holds the graph node and returns the only `HostedSampler` producer.
The node feeds the same master chain for offline and device output.

On the browser main thread, use `post_sampler` and await the registration
ticket before use. Send interruption notices with
`Host::send(HostCommand::SamplerInterruption(kind).into())`.
Synchronous registration and notices require a worker on browser output.
The main thread checks the live audio context on submission. Workers receive
readiness through context state events and owner observations. Suspension
closes sampler admission and preserves elapsed beats on the session timeline.

Read `snapshot()` after the first processed block. The applied `OutputContext`
keeps the original frame range, rate, and epoch. Use `trajectory()` and
`revision()` for the latest accepted tempo. `projection_revision()` changes
on acceptance and withdrawal. The trajectory can change before the processor
reaches the change frame.

Use `batch()` to prepare voice commands. `submit_next()` targets the next
block. `submit_at(&snapshot, frame)` rechecks the registration, epoch, tempo
revision, and half-open interval.

Its lower bound includes deck delivery. Its upper bound is the applied end
plus the sampler horizon. An empty interval admits no timed command. Graph
delay shifts master PCM separately. Device presentation latency is outside
this calculation.

Drain `receipts()` off the callback. Keep the `SamplerTarget` from `submit_at`.
Use `target.seq()` to match a receipt on the same producer. Pass the target to
`cancel` before the delivery frontier reaches it.

Replace only after the target receives a stale rejection. Recheck the latest
snapshot before replacement. Report a missed deadline to the application.

`pause()`, `resume()`, and `stop()` request a block transition. Read
`pending()`, `state()`, and `changed_at()` to confirm application. Pause
holds voice cursors. Stop discards voices. Both invalidate pending commands.

Forward platform notices through
`Host::send(HostCommand::SamplerInterruption(kind).into())`. An interruption
or route restart clears voices and pending work. The application decides when
to resume, including after an end notice with a resume hint. An unavailable
output has no admissible clock.

For incompatible PCM, call `Host::remove_sampler` and wait for its ticket.
Use `wait_until` on a native control thread or `wait_until_async` in the
browser. Keep the owner running until the ticket confirms retirement.
Prepare the new bank off the callback, then register it. The new handle
needs a fresh snapshot, voice IDs and scheduling. Removal and Host shutdown
retire the old producer.
