<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-play.svg)](https://crates.io/crates/kithara-play)
[![docs.rs](https://docs.rs/kithara-play/badge.svg)](https://docs.rs/kithara-play)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-play

The player. A `PlayerImpl` holds a playlist of items, controls transport
(play, pause, seek, rate), and hands decoded tracks to its deck. `PlayWorker`
is the shared worker that decodes, resamples, and time-stretches every loaded
track. A player plays once it is inserted into a `kithara-host` Host.

## Usage

```rust
use kithara_assets::AssetStore;
use kithara_audio::{AudioReader, ChunkOutcome};
use kithara_bufpool::{OverallBudget, PoolConfig, PoolSlot};
use kithara_derive::Pool;
use kithara_platform::tokio::{runtime::Builder, task::yield_now};
use kithara_play::{Resource, ResourceConfig, ResourceSrc};
use kithara_worker::Wake;

#[derive(Pool)]
pub struct AppPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("kithara-play-{}.wav", std::process::id()));
    let mut wav = Vec::from(*b"RIFF\x24\x01\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\0\x01\0\0");
    for i in 0..128 {
        wav.extend_from_slice(&(((i as f32 * 0.2).sin() * 8_000.0) as i16).to_le_bytes());
    }
    std::fs::write(&path, &wav)?;

    let cfg = || PoolConfig::builder().max_buffers(128).build();
    let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024)).bytes(cfg()).samples(cfg()).build()?;
    let config: ResourceConfig<AppPools> =
        ResourceConfig::for_src(ResourceSrc::Path(path.clone())).store(AssetStore::builder(pools.clone()).build()).build();
    let res: Result<(u32, u16, u64), Box<dyn std::error::Error>> = Builder::new_current_thread().enable_all().build()?.block_on(async move {
        let mut reader: Box<dyn AudioReader> = Resource::open(config, Wake::default(), pools).await?.into();
        let (spec, mut frames) = (reader.spec(), 0_u64);
        loop {
            match reader.next_chunk()? {
                ChunkOutcome::Chunk(c) => frames += u64::from(c.meta.frames),
                ChunkOutcome::Pending { .. } => yield_now().await,
                ChunkOutcome::Eof { .. } => break,
            }
        }
        Ok((spec.sample_rate.get(), spec.channels(), frames))
    });
    let _ = std::fs::remove_file(&path);
    assert_eq!(res?, (44_100, 2, 64));
    Ok(())
}
```

## Features

- `symphonia` (default), `apple`, `webcodecs`, `fdk-aac` - decoders.
- `resample-rubato` (default), `resample-glide` - resamplers.
- `stretch-signalsmith` (default), `stretch-bungee`, `stretch-glide`,
  `stretch-identity` - time-stretch engines.
- `client-reqwest` (default), `client-wreq`, `tls-rustls` (default),
  `tls-native` - HTTP and TLS.
- `mock` - test helpers in `kithara_play::mock` (also enables the audio, render, and stream mocks).

### Source assembly

The `sources` feature adds file and HLS opening, offline downloads, and DRM policy.
The default and `stretch-*` profiles include `sources`.
For native contracts only, disable defaults and select `render-identity`,
`symphonia`, `client-reqwest`, and `tls-rustls`. The render stack requires
a decoder and an HTTP backend. Use `ResourceLoad::from_opener` to submit
a caller-owned stream. The dispatcher supplies the worker, track settings,
position, lane start, and inbox to the opener.

## Integration

`ResourceConfig` carries source and decoder inputs and per-track buffer
preferences. Its `analysis` field is an `AnalysisSource`: a file path and
format, an HTTP(S) URL with format and explicit isolated headers, or inline
JSON/binary data. `ArtifactFetch::read_analysis` decodes strictly by declared
format without fallback probing and caches URL documents in the track's asset
store keyed by URL and format. A stored document is read without the network,
and a missing one is downloaded once and kept only when it reads. A stored
document that no longer reads is removed so a subsequent read downloads it
again. Concurrent reads share one download.

`ArtifactState` is what a track knows of the document. `ResourcePrep` binds the
worker, session geometry, and Warp policy and creates a `ResourceLoad`; direct
`Resource` readers use source inputs alone. `kithara-queue` owns playlist
progression and crossfades. The output graph and audio device belong to
`kithara-host`; the audio-thread deck belongs to `kithara-render`.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-play) for detailed contracts, invariants, and internals.
