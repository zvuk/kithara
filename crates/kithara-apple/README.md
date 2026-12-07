<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-apple.svg)](https://crates.io/crates/kithara-apple)
[![docs.rs](https://docs.rs/kithara-apple/badge.svg)](https://docs.rs/kithara-apple)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-apple

Apple platform ABI and safe wrappers shared by Kithara crates.

This crate owns raw AudioToolbox, Accelerate, and Foundation binding surfaces.
Higher-level crates use its typed wrappers or re-exported Apple framework types
instead of declaring local Apple FFI structs, externs, or binding dependencies.
Codec policy remains in `kithara-decode`; resampler algorithms remain in
`kithara-resampler`; HTTP semantics remain in `kithara-net`.

## Usage

Apple decoding starts by opening an `AudioFile` over the caller's byte source,
the way `kithara-decode` hands AudioToolbox its own reader. The example reads a
file from disk, so it is marked `no_run`:

```rust,no_run
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

use kithara_apple::audio_toolbox::{
    AUDIO_FILE_MP3_TYPE, AUDIO_FILE_PROPERTY_DATA_FORMAT, AudioFile, AudioFileCallbacks,
    AudioStreamBasicDescription, OSStatus, PARAM_ERR, SInt64, UInt32,
};

struct Track {
    file: File,
    len: SInt64,
}

impl AudioFileCallbacks for Track {
    fn read_at(&mut self, position: SInt64, buffer: &mut [u8]) -> Result<UInt32, OSStatus> {
        let position = u64::try_from(position).map_err(|_| PARAM_ERR)?;
        self.file.seek(SeekFrom::Start(position)).map_err(|_| PARAM_ERR)?;
        let read = self.file.read(buffer).map_err(|_| PARAM_ERR)?;
        UInt32::try_from(read).map_err(|_| PARAM_ERR)
    }

    fn size(&self) -> SInt64 {
        self.len
    }
}

fn data_format(file: File) -> Result<AudioStreamBasicDescription, OSStatus> {
    let len = file.metadata().map_err(|_| PARAM_ERR)?.len();
    let len = SInt64::try_from(len).map_err(|_| PARAM_ERR)?;
    let audio = AudioFile::open_with_callbacks(Track { file, len }, Some(AUDIO_FILE_MP3_TYPE), true)?;
    audio.get_property(AUDIO_FILE_PROPERTY_DATA_FORMAT)
}

let file = File::open("track.mp3").expect("track.mp3 on disk");
let format = data_format(file).expect("AudioToolbox reads the stream format");
println!("{} Hz, {} channels", format.sample_rate, format.channels_per_frame);
```

The AudioConverter wrapper queries negotiated output channel labels and validates structural
layout/count declarations. Query buffers are reused; native tags and bitmaps are expanded by
AudioFormat. Unsupported or explicitly unknown output layouts remain unavailable to callers.
Unannotated PCM reports `kAudioFormatUnknownFormatError` without a layout payload;
this is unavailable role information. Returned malformed declarations remain errors.

## Integration

[Crate contracts](https://github.com/zvuk/kithara/wiki/kithara-apple).
