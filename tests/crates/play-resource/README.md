# kithara-play-resource-tests

Tests player resource lifecycle, downloader, and HLS playback regressions.

Local fixture regressions run by default; live corporate-network cases stay behind the `network-manual` feature.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-resource-tests)'`.

## Usage

```rust
use kithara::play::{ResourceSrc, SourceType};

#[kithara::test(native)]
fn readme_play_resource_example() {
    let hls = ResourceSrc::parse("https://example.test/master.m3u8").expect("valid HLS URL");
    assert!(matches!(
        SourceType::detect(&hls).expect("detect HLS"),
        SourceType::HlsStream(_)
    ));

    let remote = ResourceSrc::parse("https://example.test/track.mp3").expect("valid MP3 URL");
    assert!(matches!(
        SourceType::detect(&remote).expect("detect remote"),
        SourceType::RemoteFile(_)
    ));

    let abs_path = std::env::temp_dir().join("track.flac");
    let local = ResourceSrc::parse(abs_path.to_string_lossy().as_ref()).expect("valid local path");
    assert!(matches!(
        SourceType::detect(&local).expect("detect local"),
        SourceType::LocalFile(_)
    ));
    assert!(ResourceSrc::parse("relative/track.mp3").is_err());
}
```
