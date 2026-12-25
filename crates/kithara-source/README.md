<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-source.svg)](https://crates.io/crates/kithara-source)
[![docs.rs](https://docs.rs/kithara-source/badge.svg)](https://docs.rs/kithara-source)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-source

Resolves local files, progressive URLs, and HLS URLs before decoder assembly.
The resolver owns HTTP response inspection and the file reservation handoff.
It retains the initial response so playback does not fetch the prefix twice.

`resolve_source` accepts the file owner's configuration. It returns the selected
protocol, a retained response or playlist, filtered request headers, and the file
reservation. The caller transfers these values to its selected stream.

## Usage

Classification needs no network. `resolve_source` adds the HTTP probe and the
file reservation handoff.

```rust
use kithara_source::{ResourceSrc, SourceProtocol, SourceType};

fn main() -> Result<(), kithara_source::ResolveError> {
    let src = ResourceSrc::parse("https://example.com/live.m3u8")?;
    assert!(matches!(SourceType::detect(&src)?, SourceType::HlsStream(_)));
    assert_eq!(SourceProtocol::initial(&src), Some(SourceProtocol::Hls));
    Ok(())
}
```

Playback contracts and player state stay in `kithara-play`.
