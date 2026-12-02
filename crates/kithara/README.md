<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara.svg)](https://crates.io/crates/kithara)
[![docs.rs](https://docs.rs/kithara/badge.svg)](https://docs.rs/kithara)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara

An audio engine for streaming players and DJ software. Give it a URL: HLS
(`.m3u8`) plays with adaptive bitrate, anything else streams progressively,
and both are cached on disk. On top sits a multi-deck player with crossfade,
EQ, beat sync, and key-locked tempo.

<p align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/docs/assets/kithara-app.webp" alt="kithara-app: two decks with waveforms, mixer, and library" width="100%">

</p>

This is the facade crate: each engine layer is a module behind a feature of
the same name (`kithara::hls`, `kithara::play`, `kithara::queue`, ...).

## Usage

Play a list of tracks on the default audio device (features `queue` and the
defaults). The snippet stays `no_run` because executing it opens an audio output
device and fetches remote URLs. The pool schema derive names the crate that owns
the pool types, so a crate that depends on the facade declares its schema
against `kithara::bufpool`:

```rust,no_run
use kithara::bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara::host::{Host, HostConfig};
use kithara::play::{PlayWorker, PlayWorkerConfig, ResourcePrep};
use kithara::queue::{Queue, QueueConfig};

#[derive(Pool)]
pub struct AppPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // One memory budget for every buffer the engine allocates.
    let pool = || PoolConfig::builder().max_buffers(128).build();
    let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024))
        .bytes(pool())
        .samples(pool())
        .build()?;
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());

    // The Host owns the output device; a Queue is one deck.
    let mut host = Host::new(HostConfig::builder(pools).build())?;
    let deck = host.insert(Queue::new(
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker).build())
            .should_autoplay(true)
            .build(),
    ))?;
    deck.set_tracks([
        "https://example.com/track.mp3",
        "https://example.com/stream/master.m3u8",
    ])?;

    kithara::platform::tokio::signal::ctrl_c().await?;
    Ok(())
}
```

## Features

The defaults give the desktop stack: file and HLS sources, Symphonia decoding,
Rubato resampling, Signalsmith time-stretch, CPAL output, reqwest with rustls.
Commonly added:

- `queue` — playlists and crossfade between tracks (`kithara::queue`).
- `link` — beat sync between decks (`kithara::link`).
- `pack` — verified static-resource archive reader and writer (`kithara::pack`),
  disabled by default and included in `all`.
- `apple` / `android` — hardware decoders; `apple-net` uses `NSURLSession`.
- `fdk-aac` — HE-AAC through libfdk-aac.
- `offline` / `record` — render without an audio device, record the output.
- `all` — every module with one compatible backend set.
- `test` — test and fixture macro exports with the shared test runtime; select
  it explicitly in test consumers.

With `default-features = false`, enable the engine modules you import.
Production instrumentation macros remain available; test and fixture macros
require `test`. The full feature list is in `Cargo.toml`.

Consumers of `#[kithara::test]` also declare `kithara-test-utils` directly: the
generated wrappers use that crate's runtime. Test-only projects can use its
`kithara` macro re-export instead of the engine facade.

## Integration

The modules are separate crates, so a project can depend on one directly:
`kithara-hls` for an HLS client, `kithara-assets` for the cache,
`kithara-decode` for decoding. See [ARCHITECTURE.md](ARCHITECTURE.md) for how
the layers fit and the [crate contracts](https://github.com/zvuk/kithara/wiki/kithara)
on the wiki.
