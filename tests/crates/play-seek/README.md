# kithara-play-seek-tests

Tests player seeking, middle-of-stream seek recovery, and seek hang regressions.

Fixture seek regressions run by default; live public-network seek hang checks stay behind the `network` feature.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-seek-tests)'`.

## Usage

```rust
use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_seek_example() {
    let src = ResourceSrc::parse("https://example.test/seek.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
