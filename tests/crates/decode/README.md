# kithara-decode-tests

Integration tests for codec regressions, priming delay, visible duration, MP3 grid clock, fixture decoding, and phase continuity through `kithara::decode`.

Regular and fixture-heavy decoder contracts live in [`tests`](tests); seek and timeline coverage lives in `kithara-decode-seek-tests`, and gapless decoder coverage lives in `kithara-decode-gapless-tests`.

## Usage

```rust
use std::io::Cursor;

use kithara::{
    decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    resampler::NoResamplerBackend,
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};

#[kithara::test(native)]
fn readme_decode_example() {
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
    wav.resize(44 + data_bytes as usize, 0);

    let config: DecoderConfig<NoResamplerBackend, TestPools> =
        DecoderConfig::builder().pools(pools()).build();
    let mut decoder =
        DecoderFactory::create_with_probe(Cursor::new(wav), Some("wav"), config).expect("wav");
    let spec = decoder.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate.get(), 44_100);

    let mut decoded_frames = 0_usize;
    loop {
        match decoder.next_chunk().expect("next chunk") {
            DecoderChunkOutcome::Chunk(chunk) => decoded_frames += chunk.frames(),
            DecoderChunkOutcome::Pending(_) => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    assert_eq!(decoded_frames, 64);
}
```
