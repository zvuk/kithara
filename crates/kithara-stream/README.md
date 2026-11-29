<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-stream.svg)](https://crates.io/crates/kithara-stream)
[![docs.rs](https://docs.rs/kithara-stream/badge.svg)](https://docs.rs/kithara-stream)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-stream

Bridges async producers (network) to sync consumers (decoders). Exposes:

- the sync `Source` trait that decoders read through;
- the `Stream<T>` wrapper that gives `Source` a `Read + Seek` shape;
- the canonical media vocabulary: `AudioCodec`, `ContainerFormat`, `MediaInfo`, used by every crate that talks about codecs or containers.

## Usage

```rust,no_run
use kithara_stream::{Stream, StreamType};
# async fn demo<T: StreamType>(config: T::Config) -> Result<(), Box<dyn std::error::Error>> {

// `File<S>` and `Hls<S>` implement `StreamType`.
let stream = Stream::<T>::new(config).await?;
// `stream` implements `Read + Seek` via the underlying `Source`.
# let _ = stream;
# Ok(())
# }
```

## Key Types

- `Source` — sync random-access surface for decoders (`wait_range`, `read_at`, `position`, `len`, `media_info`, `byte_map`, `variant_control`, `abr_handle`).
- `Stream<T>` — `Read + Seek` wrapper around any `T: StreamType`.
- `StreamType` — marker for protocol types (`File`, `Hls`) with associated `Config` and `Events`.
- `AudioCodec` / `ContainerFormat` / `MediaInfo` — canonical media vocabulary, single source of truth.

## Integration

Architectural waist for bytes entering the decoder: protocol crates implement
`StreamType` and `kithara_download::Peer`, while decoder/audio crates consume `Stream<T>`.
`AudioCodec`, `ContainerFormat`, and `MediaInfo` are defined here and re-exported
elsewhere. Download orchestration belongs to `kithara-download`.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-stream) for detailed contracts, invariants, and internals.
