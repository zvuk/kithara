<div align="center">

<img src="logo.svg" alt="kithara" width="400">

[![crates.io](https://img.shields.io/crates/v/kithara.svg)](https://crates.io/crates/kithara)
[![docs.rs](https://docs.rs/kithara/badge.svg)](https://docs.rs/kithara)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](LICENSE-MIT)

</div>

# kithara

An audio engine in Rust for streaming players and DJ apps. Give it a URL. HLS
(`.m3u8`) plays with adaptive bitrate. Other URLs stream progressively. The
engine caches both on disk. On top sits a multi-deck player with crossfade, EQ,
beat sync, and key-locked tempo.

<p align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/docs/assets/kithara-app.webp" alt="kithara-app: two decks with waveforms, mixer, and library" width="100%">

</p>

<p align="center"><sub><code>kithara-app</code>, the desktop demo built on the engine.</sub></p>

## Features

- **Streaming**: progressive HTTP and HLS VOD with adaptive bitrate, codec
  switching between variants, and AES-128 encrypted segments.
- **Disk cache**: crash-safe writes, LRU eviction, and offline playback of
  cached tracks.
- **Decoding**: MP3, AAC (including HE-AAC), FLAC, ALAC, WAV, Opus, and Vorbis.
  Uses Symphonia, Apple AudioToolbox, and Android MediaCodec.
- **DJ playback**: decks, crossfader, 3-band EQ, deck effects, key-locked tempo,
  beat and BPM analysis, and beat sync.
- **Real-time safe**: zero allocation in the audio callback. Buffers come from a
  preallocated pool.
- **Platforms**: macOS, Linux, Windows, iOS, Android (Swift and Kotlin
  bindings), and browser (WASM).

## Run the demo

```bash
cargo run -p kithara-app --release                       # bundled demo playlist
cargo run -p kithara-app --release -- <FILE_OR_URL> ...   # your files or URLs
```

On Linux, install `libasound2-dev` first. To build the browser target, run
`just platform wasm build --package kithara-app`. See
[`kithara-app`](crates/kithara-app/README.md).

## Use as a library

```toml
[dependencies]
kithara = "0.0.1-alpha5"
```

The [`kithara`](crates/kithara/README.md) crate is the entry point. One
`Resource` type reads decoded PCM from a file, URL, or HLS stream. Each layer is
also its own crate, so you can depend only on HLS, cache, or decode. Mobile apps
use the [Swift package](apple/README.md) or the [Android AAR](android/README.md).

## Project status

Pre-release (`0.0.1-alpha`). The public API changes between releases. Pin an
exact version.

## Documentation

- [API reference](https://docs.rs/kithara) on docs.rs.
- [Architecture and crate contracts](https://github.com/zvuk/kithara/wiki/kithara)
  on the wiki.
- [CONTRIBUTING.md](CONTRIBUTING.md): building, tests, and pull requests.

## Minimum Supported Rust Version

Rust **1.95**, edition 2024 (`rust-version` in the workspace `Cargo.toml`).

## License

Licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
