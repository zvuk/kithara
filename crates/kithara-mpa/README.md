<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-mpa.svg)](https://crates.io/crates/kithara-mpa)
[![docs.rs](https://docs.rs/kithara-mpa/badge.svg)](https://docs.rs/kithara-mpa)
[![License](https://img.shields.io/badge/license-MPL--2.0-blue.svg)](LICENSE)

</div>

# kithara-mpa

MPEG audio (MP1/MP2/MP3) demuxer for Symphonia, forked so a packet read is a
byte-exact transaction over a non-blocking source.

This crate is a fork of `symphonia-bundle-mp3` 0.6.0's `MpaReader` (MPL-2.0,
see `LICENSE`). It carries no decoder: `MpaDecoder` comes from the upstream
crate through Symphonia's codec registry, unchanged.

Only the demuxer is forked. It adds rollback on a transient read. For a
headerless stream whose leading frames differ in bitrate, it publishes no
duration instead of extrapolating one.

Layer III streams without encoder delay metadata retain the decoder's intrinsic
529-frame priming in their timestamps and trim. Coarse seeks use the Xing byte
table for VBR and the audio-byte extent for CBR, then resynchronize and scan
to the target frame. The Info header frame is excluded from the CBR byte/time
mapping. Everything else tracks upstream verbatim so the delta stays reviewable.

## Usage

```rust
use std::io::Cursor;

use kithara_mpa::MpaReader;
use symphonia_core::{
    formats::{FormatOptions, FormatReader},
    io::{MediaSourceStream, MediaSourceStreamOptions},
};

// Minimal MPEG-1 Layer III 128 kbps 44.1 kHz frame (417 bytes).
let mut frame = vec![0_u8; 417];
frame[0] = 0xff;
frame[1] = 0xfb;
frame[2] = 0x90;
let mss = MediaSourceStream::new(Box::new(Cursor::new(frame)), MediaSourceStreamOptions::default());
let reader = MpaReader::try_new(mss, FormatOptions::default()).expect("valid MPEG audio frame");
assert_eq!(reader.tracks().len(), 1);
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-mpa) for the rollback and duration contracts, the fork's exact
delta, and how to rebase it onto a new upstream release.
