<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-encode.svg)](https://crates.io/crates/kithara-encode)
[![docs.rs](https://docs.rs/kithara-encode/badge.svg)](https://docs.rs/kithara-encode)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-encode

Audio encoding library with a portable continuous PCM/WAV path, optional native encoders, and storage-neutral container writes. `EncoderSession` and `ContainerSession` work on wasm32 without a filesystem; `StreamEncoder` provides native streaming AAC-LC; `EncoderFactory` creates finite packaged tracks and encoded bytes.

## Usage

```rust
use kithara_encode::{ContainerSession, EncodeConfig, EncoderSession};

fn main() -> Result<(), kithara_encode::EncodeError> {
    let config = EncodeConfig::builder()
        .sample_rate(48_000)
        .channels(2)
        .packet_frames(64)
        .build();
    let mut encoder = EncoderSession::new(&config)?;
    let mut container = ContainerSession::new(&config)?;

    let pcm = vec![0.25_f32; 64 * 2];
    for unit in encoder.push(&pcm)? {
        container.push(unit)?;
    }
    for unit in encoder.finish()? {
        container.push(unit)?;
    }
    let finished = container.finish()?;
    assert_eq!(&finished.writes[0].bytes[..4], b"RIFF");
    assert_eq!(finished.final_len, 44 + 64 * 2 * 4);
    Ok(())
}
```

## Key Types

- `EncodeConfig` — `bon` configuration; defaults to PCM/WAV float32.
- `EncoderSession` — portable continuous interleaved-f32 encoder.
- `ContainerSession` / `ContainerWrite` — portable container state and absolute, storage-neutral byte writes.
- `StreamEncoder` — native streaming AAC-LC encoder; interleaved f32 in, access units out.
- `EncoderFactory` — entry point; encodes to complete bytes or to packaged access units.
- `BytesEncodeRequest` / `BytesEncodeTarget` — byte-encoding inputs.
- `PackagedEncodeRequest` — packaged access-unit encoding input.
- `EncodedBytes` / `EncodedTrack` — encoded outputs (complete bytes and packaged access units).

## Integration

Consumes canonical media types from `kithara-stream`. Unsupported codec/container profiles fail explicitly; they are never substituted. The portable PCM/WAV path is available with no native encoder features, while FFmpeg and fdk-aac remain optional native backends. The streaming path feeds live broadcast; the packaged and byte paths generate encoded fixtures and packaged tracks for the integration harness.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-encode) for detailed contracts, invariants, and internals.
