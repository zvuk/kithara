<div align="center">

<img src="logo.svg" alt="kithara" width="400">

[![crates.io](https://img.shields.io/crates/v/kithara.svg)](https://crates.io/crates/kithara)
[![docs.rs](https://docs.rs/kithara/badge.svg)](https://docs.rs/kithara)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE-MIT)

</div>

# kithara

A Rust audio engine for streaming players and DJ apps. HLS (`.m3u8`) uses
adaptive bitrate; other URLs stream progressively. Both cache to disk under a
multi-deck player with crossfade, EQ, beat sync, and key-locked tempo.

<p align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/docs/assets/kithara-app.webp" alt="kithara-app: two decks with waveforms, mixer, and library" width="100%">

</p>

<p align="center"><sub><code>kithara-app</code>, the desktop demo built on the engine.</sub></p>

## Features

- **Streaming**: progressive HTTP and HLS VOD with ABR, codec switching, and
  AES-128 segments.
- **Disk cache**: crash-safe writes, LRU eviction, offline playback.
- **Decoding**: MP3, AAC (with HE-AAC), FLAC, ALAC, WAV, Opus, Vorbis through
  Symphonia, Apple AudioToolbox, and Android MediaCodec.
- **DJ playback**: decks, crossfader, 3-band EQ, effects, key-locked tempo,
  BPM/beat analysis, beat sync.
- **Real-time safe**: zero allocation in the audio callback; preallocated pools.
- **Platforms**: macOS, Linux, Windows, iOS, Android (Swift, Kotlin), WASM.

## Run the demo

```bash
cargo run -p kithara-app --release                       # bundled demo playlist
cargo run -p kithara-app --release -- <FILE_OR_URL> ...   # your files or URLs
```

On Linux, install `libasound2-dev` first. Browser build:
`just platform wasm build --package kithara-app`. See
[`kithara-app`](crates/kithara-app/README.md).

## Use as a library

```toml
[dependencies]
kithara = "0.0.1-alpha5"
```

[`kithara`](crates/kithara/README.md) is the entry crate. `Resource` reads
decoded PCM from a file, URL, or HLS stream. Each layer is a separate crate.
Mobile apps use the [Swift package](apple/README.md) or
[Android AAR](android/README.md).

## Status

Pre-release (`0.0.1-alpha`). APIs change between releases; pin an exact version.

## Documentation

- [API reference](https://docs.rs/kithara)
- [Architecture and crate contracts](https://github.com/zvuk/kithara/wiki/kithara)
- [CONTRIBUTING.md](CONTRIBUTING.md)

## MSRV

Rust **1.95**, edition 2024 (`rust-version` in workspace `Cargo.toml`).

## License

Licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
