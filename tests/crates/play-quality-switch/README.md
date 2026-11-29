# kithara-play-quality-switch-tests

Tests player quality-switch audio continuity, timeline alignment, and underrun resistance.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-quality-switch-tests)'`.

## Usage

```rust
use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_quality_switch_example() {
    let src = ResourceSrc::parse("https://example.test/master.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
