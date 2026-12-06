<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-audio.svg)](https://crates.io/crates/kithara-audio)
[![docs.rs](https://docs.rs/kithara-audio/badge.svg)](https://docs.rs/kithara-audio)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-audio

Decoded-audio source pipeline with decoder lifecycle, decoder-owned sample-rate
conversion, and source readiness. `Audio::prepare` returns an `Audio<S>` that
owns the open source and decoder. Its owning lane drives reads and synchronous
seeks on one thread; the PCM ring and segment tags belong to that lane, not this
crate. Host-rate changes rebuild the decoder without reopening the source.

## Usage

```rust
use kithara_assets::AssetStore;
use kithara_audio::{Audio, AudioConfig, AudioRead, AudioSession, ChunkOutcome, NoResamplerBackend};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{sync::Arc, tokio::{runtime::Builder, task::yield_now}};
use kithara_stream::WorkerWake;

#[derive(Pool)]
struct AppPools { bytes: PoolSlot<u8>, samples: PoolSlot<f32> }
struct NoopWake;
impl WorkerWake for NoopWake { fn defer(&self) {} fn wake(&self) {} }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("kithara-audio-{}.wav", std::process::id()));
    let mut wav = Vec::from(*b"RIFF\x24\x01\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\0\x01\0\0");
    for i in 0..128 { wav.extend_from_slice(&(((i as f32 * 0.2).sin() * 8_000.0) as i16).to_le_bytes()); }
    std::fs::write(&path, &wav)?;

    let cfg = || PoolConfig::builder().max_buffers(64).build();
    let pools = AppPools::builder(OverallBudget(16 * 1024 * 1024)).bytes(cfg()).samples(cfg()).build()?;
    let store = AssetStore::builder(pools.clone()).build();
    let audio_cfg = AudioConfig::<File<AppPools>, NoResamplerBackend>::for_stream(
        FileConfig::for_src(FileSrc::Local(path.clone())).store(store).build(),
    ).build();

    let res: Result<(u32, u16, u64), Box<dyn std::error::Error>> = Builder::new_current_thread().enable_all().build()?.block_on(async move {
        let mut audio = Audio::prepare(audio_cfg, Arc::new(NoopWake), pools).await?;
        let _writer = audio.take_activity_writer();
        let (spec, mut frames) = (audio.spec(), 0_u64);
        loop {
            match audio.next_chunk()? {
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

## Key Types

- `Audio<S>` — open decoded source; the owning lane reads frames, seeks, and
  sets its host sample rate.
- `AudioConfig<T>` — `bon` builder for stream config, decode backend,
  decoder-owned resampling, gapless mode, source readiness, and events.
- `AudioSource` — worker-independent per-track decoded-audio source contract.
- `Activity` / `ActivityWriter` (from `kithara-stream`) — read-only loader
  snapshot and its move-only publisher, transferred once to the owning lane
  through `Audio::take_activity_writer`.
- `ResamplerQuality` / `ResamplerOptions` — sample-rate-conversion config
  threaded into the decoder-owned resampler plan.

## Features

- `symphonia` (default), `apple`, `apple-fused-src`, `android`, `webcodecs`,
  `fdk-aac` — decoders, forwarded to `kithara-decode`.
- `resample-rubato` (default), `resample-glide` — sample-rate converters.
- `client-reqwest` (default), `client-wreq`, `tls-rustls` (default),
  `tls-native` — HTTP and TLS, forwarded to network crates.
- `mock`, `usdt` — test mocks and USDT probes.

## Integration

Sits between `kithara-decode` and the player: it consumes `kithara-stream`
sources and produces decoded chunks whose types come from `kithara-signal`.
Tempo, effects, and output belong to `kithara-play` and below; waveform and
beat analysis to `kithara-analysis`, which reads this crate's decoded source.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-audio) for detailed threading, seek/recreate, and
prepared-source contracts. Source analysis contracts are in
[`kithara-analysis`](https://github.com/zvuk/kithara/wiki/kithara-analysis).
