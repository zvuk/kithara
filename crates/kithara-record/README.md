<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-record.svg)](https://crates.io/crates/kithara-record)
[![docs.rs](https://docs.rs/kithara-record/badge.svg)](https://docs.rs/kithara-record)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-record

Storage-neutral recording over Kithara's continuous encoder and container
sessions.

`RecordingCore` converts interleaved `f32` PCM into one independently playable
configured part. `RecordingSink` is the transactional byte boundary: write at an
offset, commit the final length, or abort. The optional `assets` feature
provides `AssetPartSink` for transactional recording into `AssetStore`.

## Usage

```rust
use std::convert::Infallible;

use kithara_record::{RecordingConfig, RecordingCore, RecordingError, RecordingSink};

#[derive(Default)]
struct VecSink(Vec<u8>);

impl RecordingSink for VecSink {
    type Error = Infallible;
    type Output = Vec<u8>;

    fn abort(&mut self) {
        self.0.clear();
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        let end = offset as usize + bytes.len();
        if self.0.len() < end {
            self.0.resize(end, 0);
        }
        self.0[offset as usize..end].copy_from_slice(bytes);
        Ok(())
    }

    fn commit(&mut self, final_len: u64) -> Result<Self::Output, Self::Error> {
        self.0.truncate(final_len as usize);
        Ok(std::mem::take(&mut self.0))
    }
}

fn main() -> Result<(), RecordingError<Infallible>> {
    let config = RecordingConfig::builder().build();
    let mut core = RecordingCore::new(&config, VecSink::default(), Some(64))?;
    core.push(&vec![0.25_f32; 64 * 2])?;
    let wav = core.finish()?;
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(wav.len(), 44 + 64 * 2 * 4);
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-record) for transaction and failure invariants.
