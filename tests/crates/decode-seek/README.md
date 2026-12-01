# kithara-decode-seek-tests

Integration tests for decoder seek accuracy, random-seek stress, and decoded timeline invariants through `kithara::decode`.

Run this package's tests with `just test run --lane=decode --narrow='package(kithara-decode-seek-tests)'`.

## Usage

```rust
use std::io::Cursor;

use kithara::{
    decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    platform::time::Duration,
    resampler::NoResamplerBackend,
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};

#[kithara::test(native)]
fn readme_decode_seek_example() {
    let data_bytes = 64_u32 * 4;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&44_100_u32.to_le_bytes());
    wav.extend_from_slice(&(44_100_u32 * 4).to_le_bytes());
    wav.extend_from_slice(&4_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for frame in 0..64_i16 {
        let sample = ((frame + 1) * 128).to_le_bytes();
        wav.extend_from_slice(&sample);
        wav.extend_from_slice(&sample);
    }

    let config: DecoderConfig<NoResamplerBackend, TestPools> =
        DecoderConfig::builder().pools(pools()).build();
    let mut decoder =
        DecoderFactory::create_with_probe(Cursor::new(wav), Some("wav"), config).expect("wav");

    let mut initial = Vec::new();
    loop {
        match decoder.next_chunk().expect("initial chunk") {
            DecoderChunkOutcome::Chunk(chunk) => initial.extend_from_slice(&chunk.samples),
            DecoderChunkOutcome::Pending(_) => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    assert!(!initial.is_empty());

    decoder.seek(Duration::ZERO).expect("seek to start");
    let mut replayed = Vec::new();
    loop {
        match decoder.next_chunk().expect("replayed chunk") {
            DecoderChunkOutcome::Chunk(chunk) => replayed.extend_from_slice(&chunk.samples),
            DecoderChunkOutcome::Pending(_) => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    assert_eq!(replayed, initial);
}
```
