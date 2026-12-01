<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-fdk.svg)](https://crates.io/crates/kithara-fdk)
[![docs.rs](https://docs.rs/kithara-fdk/badge.svg)](https://docs.rs/kithara-fdk)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-fdk

Safe ownership and decoding operations for native FDK AAC, including its delayed
PCM flush. `Decoder` exclusively owns the native handle; callers supply raw AAC
packets and interleaved PCM storage. `StreamInfo` re-exports native metadata.

Codec registration, delay budgets, geometry validation, and Symphonia error
mapping remain in `kithara-decode`.

## Usage

```rust
use kithara_fdk::Decoder;

fn main() -> Result<(), kithara_fdk::Error> {
    // MPEG-4 AudioSpecificConfig for 44.1 kHz stereo AAC-LC and a silent raw CPE access unit.
    let mut decoder = Decoder::new(&[0x12, 0x10])?;
    let packet = [0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];
    decoder.fill(&packet)?;

    let mut pcm = [0_i16; 2048];
    decoder.decode_frame(&mut pcm, false)?;

    let info = decoder.stream_info()?;
    assert_eq!(info.sampleRate, 44_100);
    assert_eq!(info.numChannels, 2);
    assert_eq!(info.frameSize, 1024);
    Ok(())
}
```

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-decode).
