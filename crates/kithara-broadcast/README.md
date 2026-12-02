<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-broadcast.svg)](https://crates.io/crates/kithara-broadcast)
[![docs.rs](https://docs.rs/kithara-broadcast/badge.svg)](https://docs.rs/kithara-broadcast)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-broadcast

Live HLS origin. It encodes master PCM to AAC-LC, frames the access units as ADTS behind the RFC 8216 section 3.4 timestamp tag, rotates segments on the media clock, keeps a sliding playlist window, and serves master playlist, media playlist, and segments over HTTP. Segments live in memory as `bytes::Bytes`.

## Usage

Starting a live HTTP broadcast binds a local listener socket and streams continuously,
so this example is marked `no_run`:

```rust,no_run
use kithara_broadcast::{Broadcast, BroadcastConfig};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_output::LiveOutput;
use kithara_platform::CancelToken;
use kithara_worker::{Worker, WorkerConfig};

fn start_broadcast<S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static>(
    pools: PoolRegion<S>,
    parent: CancelToken,
    frames: usize,
    left: &[f32],
    right: &[f32],
) -> Result<(), Box<dyn std::error::Error>> {
    let worker = Worker::new(WorkerConfig::new());
    let config = BroadcastConfig::builder(worker, pools)
        .cancel(parent)
        .sample_rate(48_000)
        .channels(2)
        .build();
    let (mut output, handle) = Broadcast::start(config)?;
    output.write_stereo(frames, left, right);
    println!("on air at {}", handle.url());
    handle.stop();
    Ok(())
}
```

The packaging core is usable on its own - `Segmenter` and `LiveWindow` take the same config and own no threads:

```rust
use kithara_broadcast::{BroadcastConfig, LiveWindow, Segmenter};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_encode::{StreamBackend, StreamEncoder};
use kithara_platform::time::Duration;
use kithara_worker::{Worker, WorkerConfig};

#[derive(Pool)]
struct BroadcastPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let slot = || PoolConfig::builder().max_buffers(32).build();
    let pools = BroadcastPools::builder(OverallBudget(16 * 1024 * 1024))
        .bytes(slot())
        .samples(slot())
        .build()?;
    let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools)
        .sample_rate(48_000)
        .channels(2)
        .bit_rate(128_000)
        .segment_target(Duration::from_millis(500))
        .build();

    let mut encoder = StreamEncoder::builder()
        .backend(StreamBackend::Fdk)
        .sample_rate(48_000)
        .channels(2)
        .bit_rate(128_000)
        .timescale(48_000)
        .build()?;
    let mut segmenter = Segmenter::new(&config)?;
    let mut window = LiveWindow::new(&config)?;

    let pcm = vec![0.1_f32; 48_000 * 2];
    for unit in encoder.push(&pcm)? {
        if let Some(segment) = segmenter.push(&unit)? {
            window.push(segment);
        }
    }
    for unit in encoder.finish()? {
        if let Some(segment) = segmenter.push(&unit)? {
            window.push(segment);
        }
    }
    if let Some(segment) = segmenter.flush() {
        window.push(segment);
    }
    window.finish();

    let snapshot = window.snapshot();
    assert!(snapshot.is_finished);
    assert!(!snapshot.segments.is_empty());
    assert!(snapshot.playlist.contains("#EXTM3U"));
    assert!(snapshot.playlist.contains("#EXT-X-ENDLIST"));
    assert!(snapshot.segment(0).is_some());
    Ok(())
}
```

## Key Types

- `BroadcastConfig` - the shared runtime, audio, segments, limits, cancellation, and bind address.
- `Broadcast` / `BroadcastHandle` - the live service: URL, status, and the graceful end of the broadcast.
- `BroadcastOutput` - the bounded non-blocking stereo `LiveOutput` installed in the master output group.
- `Segmenter` - ADTS framing plus segment rotation on the media clock.
- `Segment` - one closed segment: sequence number, bytes, duration, discontinuity flag.
- `LiveWindow` - sole owner of the playlist window, its retention, and the playlist text.
- `PlaylistSnapshot` - value view of the stream: playlist text, fetchable segments, end-of-stream flag.

## Integration

Takes access units from `kithara-encode`. The packaging core builds on wasm32;
the encoder, worker intake, and HTTP origin are native-only.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-broadcast) for detailed contracts, invariants, and internals.
