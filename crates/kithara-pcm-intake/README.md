<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-pcm-intake.svg)](https://crates.io/crates/kithara-pcm-intake)
[![docs.rs](https://docs.rs/kithara-pcm-intake/badge.svg)](https://docs.rs/kithara-pcm-intake)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-pcm-intake

Bounded stereo PCM and marker rings for live outputs. The producer queues
format changes and split positions on the same frame timeline.

## Usage

```rust
use std::num::NonZeroU32;

use kithara_pcm_intake::MarkerWriter;
use kithara_signal::AudioSpec;

let (mut writer, mut reader) = MarkerWriter::channel(2, 4);
let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("sample rate"));
writer.try_format(0, spec).expect("format slot");
writer.try_split(2).expect("split slot");
assert_eq!(reader.next(), Some((0, Some(spec))));
assert_eq!(reader.next(), Some((2, None)));
```
